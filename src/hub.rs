use crate::profile::{Profile, lock_file};
use reqwest::{Client, Method, StatusCode};
use serde_json::Value;
use std::{
    collections::HashMap,
    env,
    fs::OpenOptions,
    io,
    process::{Child, Command, Stdio},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::{
    sync::Mutex,
    time::{Instant, sleep},
};

// MCPHub uses Node timers, which take positive signed 32-bit milliseconds.
pub fn timeout_ms(name: &str, default: u32) -> u32 {
    env::var(name)
        .ok()
        .and_then(|value| value.parse::<u32>().ok())
        .filter(|ms| (1..=i32::MAX as u32).contains(ms))
        .unwrap_or(default)
}

const STARTUP: Duration = Duration::from_secs(120);
const POLL: Duration = Duration::from_millis(250);

#[derive(Clone)]
pub struct Hub {
    pub profile: Arc<Profile>,
    pub http: Client,
    startup: Arc<Mutex<()>>,
    auto_reloads: Arc<Mutex<HashMap<String, Instant>>>,
    verified: Arc<AtomicBool>,
}

enum Probe {
    Offline,
    Starting,
    Ready,
}

impl Hub {
    pub fn new(profile: Profile) -> Result<Self, reqwest::Error> {
        let http = Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(2))
            .build()?;
        Ok(Self {
            http,
            profile: Arc::new(profile),
            startup: Arc::new(Mutex::new(())),
            auto_reloads: Default::default(),
            verified: Arc::new(AtomicBool::new(false)),
        })
    }

    pub async fn reserve_auto_reload(&self, server: &str) -> bool {
        let mut attempts = self.auto_reloads.lock().await;
        reserve_reload(&mut attempts, server, Instant::now())
    }

    pub fn url(&self, path: &str) -> String {
        format!("http://127.0.0.1:{}{path}", self.profile.port)
    }

    pub fn verified(&self) -> bool {
        self.verified.load(Ordering::Relaxed)
    }

    async fn probe(&self) -> Result<Probe, String> {
        let response = match self
            .http
            .get(self.url("/readyz"))
            .timeout(Duration::from_secs(3))
            .send()
            .await
        {
            Ok(response) => response,
            Err(error) if error.is_connect() => return Ok(Probe::Offline),
            Err(_) => return Err("The hub readiness endpoint did not respond".into()),
        };
        let status = response.status();
        if status == StatusCode::SERVICE_UNAVAILABLE {
            return Ok(Probe::Starting);
        }
        let body = response.json::<Value>().await.ok();
        if !status.is_success() || body.as_ref().and_then(|v| v["status"].as_str()) != Some("ready")
        {
            return Err("The configured port is occupied by a different service".into());
        }
        self.api(Method::GET, "/api/servers", None, Duration::from_secs(5))
            .await
            .map_err(|error| format!("The running hub did not accept this profile: {error}"))?;
        self.verified.store(true, Ordering::Relaxed);
        Ok(Probe::Ready)
    }

    pub async fn ready(&self) -> Result<(), String> {
        let _startup = self.startup.lock().await;
        let mut launcher = match self.probe().await? {
            Probe::Ready => return Ok(()),
            Probe::Starting => None,
            Probe::Offline => Some(self.spawn_launcher().map_err(|e| e.to_string())?),
        };
        let deadline = Instant::now() + STARTUP;
        while Instant::now() < deadline {
            sleep(POLL).await;
            if matches!(self.probe().await?, Probe::Ready) {
                return Ok(());
            }
            if let Some(child) = &mut launcher
                && let Some(status) = child.try_wait().map_err(|e| e.to_string())?
            {
                if !status.success() {
                    return Err(
                        "MCPHub could not start. See hub.log in the profile directory.".into(),
                    );
                }
                launcher = None;
            }
        }
        Err(
            "MCPHub did not become ready in 120 seconds. See hub.log in the profile directory."
                .into(),
        )
    }

    fn spawn_launcher(&self) -> io::Result<Child> {
        let mut command = Command::new(env::current_exe()?);
        command
            .args([
                "--launch-hub",
                "--port",
                &self.profile.port.to_string(),
                "--profile-dir",
            ])
            .arg(&self.profile.dir);
        self.log_process(&mut command)?;
        detached(&mut command);
        command.spawn()
    }

    fn log_process(&self, command: &mut Command) -> io::Result<()> {
        let log = OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.profile.dir.join("hub.log"))?;
        command
            .stdin(Stdio::null())
            .stdout(Stdio::from(log.try_clone()?))
            .stderr(Stdio::from(log));
        Ok(())
    }

    // The short-lived launcher holds the election lock even when the original stdio client exits.
    pub async fn launch(&self) -> Result<(), String> {
        let lock = lock_file(&self.profile.dir, "hub.lock").map_err(|e| e.to_string())?;
        match lock.try_lock() {
            Ok(()) => {}
            Err(std::fs::TryLockError::WouldBlock) => return Ok(()),
            Err(error) => return Err(error.to_string()),
        }
        if !matches!(self.probe().await?, Probe::Offline) {
            return Ok(());
        }
        let mut command = Command::new(if cfg!(windows) { "npx.cmd" } else { "npx" });
        command
            .args(["-y", "--prefer-online", "@samanhappy/mcphub@latest"])
            .current_dir(&self.profile.dir)
            .env("PORT", self.profile.port.to_string())
            .env("MCPHUB_HOST", "127.0.0.1")
            .env("MCPHUB_SETTING_PATH", self.profile.settings_path())
            .env("JWT_SECRET", self.profile.jwt_secret())
            .env("ADMIN_PASSWORD", self.profile.admin_password())
            .env("USE_DB", "false")
            .env("STARTUP_CONNECT_CONCURRENCY", "1")
            .env("DISABLE_WEB", "true")
            .env(
                "DEFAULT_REQUEST_TIMEOUT",
                timeout_ms("DEFAULT_REQUEST_TIMEOUT", 7_200_000).to_string(),
            )
            .env_remove("BASE_PATH");
        self.log_process(&mut command).map_err(|e| e.to_string())?;
        detached(&mut command);
        let mut child = command
            .spawn()
            .map_err(|e| format!("Could not launch npx: {e}"))?;
        let deadline = Instant::now() + STARTUP;
        loop {
            if child.try_wait().map_err(|e| e.to_string())?.is_some() {
                return Err("npx exited before MCPHub became ready".into());
            }
            match self.probe().await {
                Ok(Probe::Ready) => return Ok(()),
                Ok(_) if Instant::now() < deadline => sleep(POLL).await,
                result => {
                    // Closing just the elected launcher would let a later cold start race a live npx.
                    // Keep the lock until the running process exits if readiness cannot be verified.
                    eprintln!(
                        "MCPHub launch: {}",
                        result.err().unwrap_or_else(|| "readiness timed out".into())
                    );
                    let _ = tokio::task::spawn_blocking(move || child.wait()).await;
                    return Err("MCPHub stopped without becoming ready".into());
                }
            }
        }
    }

    pub async fn api(
        &self,
        method: Method,
        path: &str,
        body: Option<Value>,
        limit: Duration,
    ) -> Result<Value, String> {
        let mut request = self
            .http
            .request(method, self.url(path))
            .bearer_auth(self.profile.token())
            .timeout(limit);
        if let Some(body) = body {
            request = request.json(&body);
        }
        let response = request
            .send()
            .await
            .map_err(|_| "MCPHub HTTP request failed".to_owned())?;
        if !response.status().is_success() {
            return Err(format!(
                "MCPHub returned HTTP {}",
                response.status().as_u16()
            ));
        }
        let response: Value = response
            .json()
            .await
            .map_err(|_| "Invalid MCPHub API response".to_owned())?;
        if response["success"] != true {
            return Err("MCPHub rejected the request".into());
        }
        Ok(response)
    }
}

#[cfg(windows)]
fn detached(command: &mut Command) {
    use std::os::windows::process::CommandExt;
    command.creation_flags(0x0800_0000 | 0x0000_0200); // CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP
}

#[cfg(unix)]
fn detached(command: &mut Command) {
    use std::os::unix::process::CommandExt;
    command.process_group(0);
}

fn reserve_reload(attempts: &mut HashMap<String, Instant>, server: &str, now: Instant) -> bool {
    attempts.retain(|_, last| now.duration_since(*last) < Duration::from_secs(600));
    if attempts.contains_key(server) {
        return false;
    }
    attempts.insert(server.to_owned(), now);
    true
}

#[test]
fn retry_window_is_per_integration_and_does_not_slide() {
    let mut attempts = HashMap::new();
    let now = Instant::now();
    assert!(reserve_reload(&mut attempts, "a", now));
    assert!(reserve_reload(&mut attempts, "b", now));
    assert!(!reserve_reload(
        &mut attempts,
        "a",
        now + Duration::from_secs(599)
    ));
    assert!(reserve_reload(
        &mut attempts,
        "a",
        now + Duration::from_secs(600)
    ));
}
