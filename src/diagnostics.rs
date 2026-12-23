use jiff::Timestamp;
use rmcp::model::JsonObject;
use rmcp::{
    RoleServer,
    service::{RxJsonRpcMessage, TxJsonRpcMessage},
    transport::Transport,
};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, HashMap},
    env,
    fs::{self, File},
    io::{BufRead, BufReader, Write},
    path::{Path, PathBuf},
    sync::{Mutex, OnceLock},
    time::Instant,
};

static LOG: OnceLock<Log> = OnceLock::new();
struct Log {
    folder: PathBuf,
    files: Mutex<Option<(File, Option<File>)>>,
}

pub fn start(profile: &Path) {
    let now = Timestamp::now();
    let hash = format!(
        "{:x}",
        Sha256::digest(profile.as_os_str().as_encoded_bytes())
    );
    let folder = env::temp_dir()
        .join("mcphub-stdio")
        .join("logs")
        .join(&hash[..16]);
    let mode = env::var("MCPHUB_STDIO_LOG").unwrap_or_else(|_| "full".into());
    let stem = format!("{}_{}", std::process::id(), now.strftime("%Y%m%d%H%M%S"));
    let files = (|| {
        if mode == "off" {
            return None;
        }
        fs::create_dir_all(&folder).ok()?;
        let index = File::create_new(folder.join(format!("{stem}.jsonl"))).ok()?;
        let trace = if mode == "full" {
            File::create_new(folder.join(format!("{stem}.trace.jsonl"))).ok()
        } else {
            None
        };
        Some((index, trace))
    })();
    let _ = LOG.set(Log {
        folder,
        files: Mutex::new(files),
    });
    event(
        json!({"event":"startup","version":option_env!("MCPHUB_RELEASE_VERSION").unwrap_or(env!("CARGO_PKG_VERSION"))}),
        || {
            let vars: BTreeMap<_, _> = env::vars_os()
                .map(|(k, v)| {
                    (
                        k.to_string_lossy().into_owned(),
                        v.to_string_lossy().into_owned(),
                    )
                })
                .collect();
            json!({"env":vars,"cwd":env::current_dir().ok(),"args":env::args_os().map(|s|s.to_string_lossy().into_owned()).collect::<Vec<_>>()})
        },
    );
}

fn redact(value: &mut Value) {
    match value {
        Value::Object(map) => {
            for (k, v) in map {
                let name = k.to_ascii_lowercase().replace(['-', '_'], "");
                if [
                    "token",
                    "password",
                    "secret",
                    "key",
                    "cookie",
                    "authorization",
                    "headers",
                    "credential",
                    "passwd",
                    "connectionstring",
                ]
                .iter()
                .any(|s| name.contains(s))
                {
                    *v = json!("[redacted]");
                } else {
                    redact(v)
                }
            }
        }
        Value::Array(a) => a.iter_mut().for_each(redact),
        _ => (),
    }
}

fn append(file: &mut File, data: &Value) {
    if let Ok(mut bytes) = serde_json::to_vec(data) {
        bytes.push(b'\n');
        let _ = file.write_all(&bytes);
    }
}

fn event(mut summary: Value, details: impl FnOnce() -> Value) {
    let Some(log) = LOG.get() else { return };
    let Ok(mut files) = log.files.lock() else {
        return;
    };
    let Some((index, trace)) = files.as_mut() else {
        return;
    };
    summary["time"] = json!(format!("{:.9}", Timestamp::now()));
    summary["pid"] = json!(std::process::id());
    append(index, &summary);
    if let Some(trace) = trace {
        let mut data = details();
        redact(&mut data);
        summary["data"] = data;
        append(trace, &summary);
    }
}

pub fn record(summary: Value) {
    match summary.get("event").and_then(Value::as_str) {
        Some("cache.hit") => crate::dashboard::cache(true),
        Some("cache.miss") => crate::dashboard::cache(false),
        _ => {}
    }
    event(summary, || Value::Null)
}

#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct Query {
    limit: Option<usize>,
    hours: Option<u32>,
    before: Option<String>,
    prefix: Option<String>,
    tool: Option<String>,
}

pub async fn read(query: Query) -> Result<String, String> {
    let log = LOG.get().ok_or("Diagnostics unavailable")?;
    tokio::task::spawn_blocking(move || recent(log, query))
        .await
        .map_err(|_| "Log reader stopped")?
}

fn recent(log: &Log, q: Query) -> Result<String, String> {
    let limit = q.limit.unwrap_or(10);
    if !(1..=100).contains(&limit) || q.hours.is_some_and(|h| !(1..=24).contains(&h)) {
        return Err("Use limit 1..100 and hours 1..24".into());
    }
    let cutoff = q
        .hours
        .map(|h| Timestamp::now().as_second() - i64::from(h) * 3600);
    let mut rows = BTreeMap::new();
    let mut dirs = vec![log.folder.clone()];
    while let Some(dir) = dirs.pop() {
        if !dir.exists() {
            continue;
        }
        for file in fs::read_dir(&dir).map_err(|e| e.to_string())?.flatten() {
            if file.file_type().is_ok_and(|t| t.is_dir()) {
                if !file.path().is_symlink() {
                    dirs.push(file.path())
                }
                continue;
            }
            let name = file.file_name().to_string_lossy().into_owned();
            let Some((pid, date)) = name.strip_suffix(".jsonl").and_then(|s| s.split_once('_'))
            else {
                continue;
            };
            if pid.parse::<u32>().is_err()
                || date.len() != 14
                || !date.bytes().all(|c| c.is_ascii_digit())
                || !file.file_type().is_ok_and(|t| t.is_file())
            {
                continue;
            }
            let path = file.path();
            let name = path
                .strip_prefix(&log.folder)
                .unwrap_or(&path)
                .to_string_lossy();
            let Ok(f) = File::open(&path) else {
                continue;
            };
            if let Some(min) = cutoff
                && f.metadata()
                    .and_then(|m| m.modified())
                    .is_ok_and(|t| Timestamp::try_from(t).is_ok_and(|ts| ts.as_second() < min))
            {
                continue;
            }
            for (i, line) in BufReader::new(f).lines().map_while(Result::ok).enumerate() {
                let Ok(mut row) = serde_json::from_str::<Value>(&line) else {
                    continue;
                };
                if !q.matches(&row) {
                    continue;
                }
                let Some(time) = row["time"].as_str() else {
                    continue;
                };
                let Ok(ts) = time.parse::<Timestamp>() else {
                    continue;
                };
                if cutoff.is_some_and(|min| ts.as_second() < min) {
                    continue;
                }
                let key = format!("{time}/{name}/{i:020}");
                if q.before.as_ref().is_some_and(|before| key >= *before) {
                    continue;
                }
                row["file"] = json!(name);
                rows.insert(key, row);
                if rows.len() > limit + 1 {
                    rows.pop_first();
                }
            }
        }
    }
    let next = if rows.len() > limit {
        rows.pop_first();
        rows.keys().next().cloned()
    } else {
        None
    };
    let files = log.files.lock().map_err(|_| "Log unavailable")?;
    Ok(json!({"folder":log.folder,"enabled":files.is_some(),"full":files.as_ref().is_some_and(|(_,t)|t.is_some()),"events":rows.into_values().rev().collect::<Vec<_>>(),"nextBefore":next}).to_string())
}

#[derive(Default)]
struct ByteCount(usize);
impl Write for ByteCount {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0 += buf.len();
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}
fn size(message: &impl serde::Serialize) -> usize {
    let mut n = ByteCount::default();
    let _ = serde_json::to_writer(&mut n, message);
    n.0
}

impl Query {
    fn matches(&self, row: &Value) -> bool {
        fn strings(v: &Value) -> impl Iterator<Item = &str> {
            v.as_str()
                .into_iter()
                .chain(v.as_array().into_iter().flatten().filter_map(Value::as_str))
        }
        let names = || strings(&row["tool"]).chain(strings(&row["tools"]));
        self.tool
            .as_ref()
            .is_none_or(|t| names().any(|name| name == t))
            && self.prefix.as_ref().is_none_or(|p| {
                row["server"] == *p
                    || strings(&row["prefix"]).any(|s| s == p)
                    || names()
                        .any(|name| name.split_once('.').is_some_and(|(prefix, _)| prefix == p))
            })
    }
}
pub struct Logged<T>(T, HashMap<String, (Instant, String, JsonObject)>);
impl<T> Logged<T> {
    pub fn new(inner: T) -> Self {
        Self(inner, HashMap::new())
    }
}

impl<T: Transport<RoleServer>> Transport<RoleServer> for Logged<T> {
    type Error = T::Error;
    async fn receive(&mut self) -> Option<RxJsonRpcMessage<RoleServer>> {
        let message = self.0.receive().await?;
        if let Ok(v) = serde_json::to_value(&message) {
            let id = &v["id"];
            let method = &v["method"];
            let args = &v["params"]["arguments"];
            let name = v.pointer("/params/name").unwrap_or(method);
            let label = if name == "call" {
                args.get("tool").unwrap_or(name)
            } else {
                name
            }
            .as_str()
            .unwrap_or("")
            .to_owned();
            let mut tags = JsonObject::new();
            for field in ["prefix", "server", "tools"] {
                if let Some(value) = args.get(field) {
                    tags.insert(field.into(), value.clone());
                }
            }
            if method.is_string() && !id.is_null() {
                self.1.insert(
                    id.to_string(),
                    (Instant::now(), label.clone(), tags.clone()),
                );
            }
            if method == "notifications/cancelled" {
                self.1.remove(&v["params"]["requestId"].to_string());
            }
            if label != "logs" {
                let mut row = json!({"event":if id.is_null(){"notification"}else{"request"},"id":id,"method":method,"tool":label,"requestBytes":size(&message)});
                row.as_object_mut().unwrap().extend(tags);
                event(row, || v);
            }
        }
        Some(message)
    }
    fn send(
        &mut self,
        message: TxJsonRpcMessage<RoleServer>,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send + 'static {
        use rmcp::model::{JsonRpcMessage as Msg, ServerResult};
        let (id, failed) = match &message {
            Msg::Response(r) => (
                Some(&r.id),
                matches!(&r.result,ServerResult::CallToolResult(t) if t.is_error==Some(true)),
            ),
            Msg::Error(e) => (e.id.as_ref(), true),
            _ => (None, false),
        };
        let pending = id.and_then(|id| self.1.remove(&json!(id).to_string()));
        let label = pending.as_ref().map(|(_, label, _)| label.as_str());
        if label != Some("logs") {
            let mut row = json!({"event":if id.is_some()||failed{"response"}else{"outgoing"},
                "id":id,"tool":label,"durationMs":pending.as_ref().map(|(t,_,_)|t.elapsed().as_millis()),
                "responseBytes":size(&message),"isError":failed});
            if let Some((_, _, tags)) = pending {
                row.as_object_mut().unwrap().extend(tags);
            }
            event(row, || serde_json::to_value(&message).unwrap_or_default());
        }
        self.0.send(message)
    }
    async fn close(&mut self) -> Result<(), Self::Error> {
        self.0.close().await
    }
}
