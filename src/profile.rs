use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    env, fs,
    fs::{File, OpenOptions},
    io::{self, Write},
    path::{Path, PathBuf},
};
use uuid::Uuid;

pub const DEFAULT_PORT: u16 = 31321;

#[derive(Deserialize, Serialize)]
struct Credentials {
    port: u16,
    token: String,
    jwt_secret: String,
    admin_password: String,
}

pub struct Profile {
    pub dir: PathBuf,
    pub port: u16,
    credentials: Credentials,
}

pub fn default_dir() -> io::Result<PathBuf> {
    let base = env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .or_else(|| env::var_os("XDG_DATA_HOME").map(PathBuf::from))
        .or_else(|| env::var_os("HOME").map(|home| PathBuf::from(home).join(".local/share")))
        .ok_or_else(|| io::Error::other("Set --profile-dir to a writable directory"))?;
    Ok(base.join("MCPHubSTDIO"))
}

pub fn lock_file(dir: &Path, name: &str) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(dir.join(name))
}

fn secret() -> String {
    format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple())
}

pub fn read_json<T: serde::de::DeserializeOwned>(path: &Path) -> io::Result<T> {
    serde_json::from_slice(&fs::read(path)?).map_err(io::Error::other)
}

pub fn write_json(path: &Path, value: &impl Serialize) -> io::Result<()> {
    // The temporary file is on the same volume; a reader never sees partial JSON.
    let staged = path.with_extension(format!("{}.tmp", Uuid::new_v4().simple()));
    let result = (|| {
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&staged)?;
        serde_json::to_writer_pretty(&mut file, value)?;
        file.write_all(b"\n")?;
        file.sync_all()?;
        drop(file);
        fs::rename(&staged, path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(staged);
    }
    result
}

impl Profile {
    pub fn open(dir: PathBuf, port: u16) -> io::Result<Self> {
        fs::create_dir_all(&dir)?;
        let dir = dir.canonicalize()?;
        let lock = lock_file(&dir, "profile.lock")?;
        lock.lock()?;
        let credentials_path = dir.join("credentials.json");
        let credentials = match read_json(&credentials_path) {
            Ok(value) => value,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                if dir.join("mcp_settings.json").exists() {
                    return Err(io::Error::other(
                        "Existing hub settings require the original profile credentials",
                    ));
                }
                let credentials = Credentials {
                    port,
                    token: format!("mcphub_{}", secret()),
                    jwt_secret: secret(),
                    admin_password: format!("Aa1!{}", secret()),
                };
                write_json(&credentials_path, &credentials)?;
                credentials
            }
            Err(error) => return Err(error),
        };
        if credentials.port != port {
            return Err(io::Error::other(format!(
                "This profile already uses port {}. Pass that port or select a different profile directory.",
                credentials.port
            )));
        }
        let profile = Self {
            dir,
            port,
            credentials,
        };
        if !profile.settings_path().exists() {
            let token_hash = format!("{:x}", Sha256::digest(profile.token().as_bytes()));
            write_json(
                &profile.settings_path(),
                &json!({
                    "mcpServers": {},
                    "users": [],
                    "bearerKeys": [{
                        "id": Uuid::new_v4().to_string(),
                        "name": "MCPHubSTDIO",
                        "tokenHash": token_hash,
                        "kind": "system",
                        "enabled": true,
                        "accessType": "all"
                    }],
                    "systemConfig": {"routing": {"enableBearerAuth": true}}
                }),
            )?;
        }
        Ok(profile)
    }

    pub fn http_token(&self, create: bool) -> io::Result<String> {
        let path = self.dir.join("http-token.json");
        let http_token: String = match read_json(&path) {
            Ok(value) => value,
            Err(e) if create && e.kind() == io::ErrorKind::NotFound => {
                let value = secret();
                write_json(&path, &value)?;
                value
            }
            Err(e) => return Err(e),
        };
        if http_token.len() != 64 || !http_token.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(io::Error::other("Invalid launcher HTTP token"));
        }
        Ok(http_token)
    }

    pub fn settings_path(&self) -> PathBuf {
        self.dir.join("mcp_settings.json")
    }

    pub fn token(&self) -> &str {
        &self.credentials.token
    }

    pub fn admin_password(&self) -> &str {
        &self.credentials.admin_password
    }

    pub fn jwt_secret(&self) -> &str {
        &self.credentials.jwt_secret
    }

    pub fn servers(&self) -> io::Result<BTreeMap<String, Value>> {
        #[derive(Deserialize)]
        struct Settings {
            #[serde(rename = "mcpServers")]
            servers: BTreeMap<String, Value>,
        }
        let mut servers = read_json::<Settings>(&self.settings_path())?.servers;
        servers.retain(|_, v| v.is_object() && v["enabled"] != false);
        Ok(servers)
    }

    pub fn source(&self, alias: &str) -> io::Result<Option<Value>> {
        match read_json::<BTreeMap<String, Value>>(&self.dir.join("sources.json")) {
            Ok(entries) => Ok(entries.get(alias).cloned()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    }

    pub fn catalog_key(&self, server: &str) -> io::Result<String> {
        let config = self
            .servers()?
            .remove(server)
            .ok_or_else(|| io::Error::other("The requested MCP is missing or disabled"))?;
        catalog_key(server, config)
    }
}

fn catalog_key(server: &str, mut config: Value) -> io::Result<String> {
    if let Some(fields) = config.as_object_mut() {
        fields.remove("instructions");
    }
    if let Some(options) = config.get_mut("options").and_then(Value::as_object_mut) {
        options.remove("timeout");
        options.remove("maxTotalTimeout");
        if options.is_empty() {
            config.as_object_mut().unwrap().remove("options");
        }
    }
    let mut hash = Sha256::new();
    hash.update(b"catalog-v1\0");
    hash.update(server.as_bytes());
    hash.update([0]);
    hash.update(serde_json::to_vec(&config)?);
    Ok(format!("{:x}", hash.finalize()))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn timeouts_and_instructions_preserve_the_catalog() {
        let key = |config| catalog_key("echo", config).unwrap();
        let base = key(json!({"command":"echo"}));
        assert_eq!(
            base,
            key(json!({"command":"echo","options":{"timeout":1500,"maxTotalTimeout":5000}}))
        );
        assert_eq!(
            base,
            key(json!({"command":"echo","instructions":"Use echo once."}))
        );
        assert_ne!(base, key(json!({"command":"changed"})));
        assert_ne!(
            base,
            key(json!({"command":"echo","options":{"startOnDemand":true}}))
        );
    }
}
