use crate::profile::{read_json, write_json};
use rmcp::transport::streamable_http_server::session::{
    SessionState, SessionStore, SessionStoreError,
};
use sha2::{Digest, Sha256};
use std::{
    fs, io,
    path::{Path, PathBuf},
    time::{Duration, SystemTime},
};
use tokio::task::spawn_blocking;

const RETENTION: Duration = Duration::from_secs(24 * 60 * 60);
const TOUCH_INTERVAL: Duration = Duration::from_secs(10 * 60);

pub(super) struct Store {
    dir: PathBuf,
    scope: Sha256,
}

fn expired(metadata: &fs::Metadata) -> bool {
    metadata
        .modified()
        .ok()
        .and_then(|t| t.elapsed().ok())
        .is_none_or(|age| age >= RETENTION)
}

impl Store {
    pub fn open(profile: &Path, auth: &str) -> io::Result<Self> {
        let dir = profile.join("http-sessions");
        fs::create_dir_all(&dir)?;
        for entry in fs::read_dir(&dir)?.flatten() {
            if entry
                .file_name()
                .to_str()
                .and_then(|n| n.strip_suffix(".json"))
                .is_some_and(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()))
                && entry.metadata().is_ok_and(|m| m.is_file() && expired(&m))
            {
                let _ = fs::remove_file(entry.path());
            }
        }
        Ok(Self {
            dir,
            scope: Sha256::new().chain_update(auth).chain_update([0]),
        })
    }

    fn path(&self, id: &str) -> PathBuf {
        let key = self.scope.clone().chain_update(id).finalize();
        self.dir.join(format!("{key:x}.json"))
    }

    // Only completed tool calls count. Never recreate a record after DELETE.
    pub async fn touch(&self, id: &str) {
        let path = self.path(id);
        let update = spawn_blocking(move || -> io::Result<()> {
            static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
            let _guard = LOCK.lock().unwrap_or_else(|e| e.into_inner());
            let modified = fs::metadata(&path)?.modified()?;
            if modified.elapsed().is_ok_and(|age| age >= TOUCH_INTERVAL) {
                fs::OpenOptions::new()
                    .write(true)
                    .open(path)?
                    .set_modified(SystemTime::now())?;
            }
            Ok(())
        })
        .await;
        if !matches!(update, Ok(Ok(()))) {
            if crate::dashboard::active() {
                crate::dashboard::event("session/update", true)
            } else {
                eprintln!("Could not refresh HTTP session timestamp");
            }
        }
    }
}

#[async_trait::async_trait]
impl SessionStore for Store {
    async fn load(&self, id: &str) -> Result<Option<SessionState>, SessionStoreError> {
        let path = self.path(id);
        Ok(spawn_blocking(move || {
            if !fs::metadata(&path).is_ok_and(|m| m.is_file() && !expired(&m)) {
                return None;
            }
            read_json(&path).ok()
        })
        .await?)
    }

    async fn store(&self, id: &str, state: &SessionState) -> Result<(), SessionStoreError> {
        let path = self.path(id);
        let mut state = state.clone();
        // Request metadata is transient and can contain client-specific secrets.
        state.initialize_params.meta = None;
        spawn_blocking(move || write_json(&path, &state)).await??;
        Ok(())
    }

    async fn delete(&self, id: &str) -> Result<(), SessionStoreError> {
        let path = self.path(id);
        match spawn_blocking(move || fs::remove_file(path)).await? {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e.into()),
        }
    }
}
