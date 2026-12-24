use super::{Hub, Probe};
use crate::profile::{lock_file, read_json};
use serde_json::{Value, json};
use std::{fs, io, path::Path};

fn invalidate(dir: &Path) -> io::Result<()> {
    // Only the hub's capability snapshot and this launcher's catalog entries.
    let remove = |path: &Path| match fs::remove_file(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result,
    };
    remove(&dir.join("mcp_settings.json.capabilities.json"))?;
    let catalog = dir.join("catalog");
    if !catalog.try_exists()? {
        return Ok(());
    }
    if catalog.canonicalize()? != dir.join("catalog") {
        return Err(io::Error::other("Unexpected catalog link"));
    }
    for item in fs::read_dir(catalog)? {
        let item = item?;
        if item.file_type()?.is_file()
            && item
                .file_name()
                .to_str()
                .and_then(|n| n.strip_suffix(".json"))
                .is_some_and(|k| k.len() == 64 && k.bytes().all(|b| b.is_ascii_hexdigit()))
        {
            remove(&item.path())?;
        }
    }
    Ok(())
}

impl Hub {
    pub async fn restart(&self) -> Result<Value, String> {
        let lock = lock_file(&self.profile.dir, "restart.lock").map_err(|e| e.to_string())?;
        lock.try_lock()
            .map_err(|_| "Another MCPHub restart is in progress")?;
        // Finish a committed restart even if the requesting MCP client disconnects.
        let hub = self.clone();
        tokio::spawn(async move {
            let _guard = lock;
            hub.restart_locked().await
        })
        .await
        .map_err(|_| "MCPHub restart interrupted")?
    }

    async fn restart_locked(&self) -> Result<Value, String> {
        let _startup = self.startup.lock().await;
        let election = lock_file(&self.profile.dir, "hub.lock").map_err(|e| e.to_string())?;
        // A ready reply can beat the short-lived launcher's final probe and unlock.
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            match election.try_lock() {
                Ok(()) => break,
                Err(fs::TryLockError::WouldBlock) if tokio::time::Instant::now() < deadline => {
                    tokio::time::sleep(super::POLL).await
                }
                Err(fs::TryLockError::WouldBlock) => {
                    return Err("MCPHub is already starting".into());
                }
                Err(e) => return Err(e.to_string()),
            }
        }
        let old_port =
            read_json::<u16>(&self.profile.dir.join("hub-port.json")).unwrap_or(self.profile.port);
        let previous = self.stop_verified(old_port).await?;
        self.verified.store(false, super::Ordering::Relaxed);
        let cleared = invalidate(&self.profile.dir);
        drop(election);
        self.ensure_ready()
            .await
            .map_err(|e| format!("MCPHub restart failed: {e}"))?;
        cleared.map_err(|e| format!("MCPHub is ready, but catalog cleanup failed: {e}"))?;
        Ok(
            json!({"status":if previous.is_some(){"restarted"}else{"started"},"port":self.current_port(),"previousPid":previous,"catalogsInvalidated":true}),
        )
    }

    #[cfg(windows)]
    async fn stop_verified(&self, port: u16) -> Result<Option<u32>, String> {
        use crate::dashboard::processes::listener;
        use std::os::windows::io::{FromRawHandle, OwnedHandle};
        use windows_sys::Win32::System::Threading::{
            OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
        };

        let Some(pid) = listener(port) else {
            if matches!(self.probe().await?, Probe::Offline) {
                return Ok(None);
            }
            return Err("Cannot verify the MCPHub listener. No process stopped.".into());
        };
        // Pin the process object through identity checks and tree termination.
        let raw = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
        if raw.is_null() {
            return Err("Cannot inspect the MCPHub process".into());
        }
        let _handle = unsafe { OwnedHandle::from_raw_handle(raw) };
        if !matches!(self.probe().await?, Probe::Ready)
            || self.current_port() != port
            || listener(port) != Some(pid)
        {
            return Err("Cannot verify the running MCPHub for this profile".into());
        }
        let system = std::path::PathBuf::from(
            std::env::var_os("SystemRoot").ok_or("Missing Windows directory")?,
        )
        .join("System32");
        let mut command =
            tokio::process::Command::new(system.join(r"WindowsPowerShell\v1.0\powershell.exe"));
        let check = format!(
            r#"$ErrorActionPreference='Stop'
$p=Get-CimInstance Win32_Process -Filter 'ProcessId={pid}'
if ($p.Name -ne 'node.exe' -or $p.CommandLine -notmatch '[\\/]@samanhappy[\\/]mcphub[\\/]bin[\\/]cli\.js"?\s*$') {{exit 1}}
"#
        );
        let checked = command
            .args(["-NoProfile", "-NonInteractive", "-Command", &check])
            .creation_flags(0x08000000)
            .kill_on_drop(true)
            .output();
        let ok = tokio::time::timeout(std::time::Duration::from_secs(10), checked)
            .await
            .is_ok_and(|r| r.is_ok_and(|o| o.status.success()));
        if !ok || listener(port) != Some(pid) {
            return Err("Expected the profile's Node.js MCPHub process. Nothing stopped.".into());
        }
        let output = tokio::process::Command::new(system.join("taskkill.exe"))
            .args(["/pid", &pid.to_string(), "/t", "/f"])
            .creation_flags(0x08000000)
            .output()
            .await
            .map_err(|e| e.to_string())?;
        if !output.status.success() || listener(port) == Some(pid) {
            return Err("Could not confirm termination of the MCPHub process tree".into());
        }
        Ok(Some(pid))
    }
    #[cfg(not(windows))]
    async fn stop_verified(&self, _port: u16) -> Result<Option<u32>, String> {
        Err("Full MCPHub restart requires Windows".into())
    }
}
