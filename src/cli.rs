use crate::{
    diagnostics::record,
    profile::{Profile, read_json, write_json},
    tools::{server_name, tool},
};
use process_wrap::tokio::*;
use rmcp::model::{CallToolResponse, CallToolResult, ContentBlock, JsonObject, Tool};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    env, fs, io,
    path::{Path, PathBuf},
    process::Stdio,
    time::{Duration, Instant},
};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};

const MAX_TIMEOUT_MS: u64 = 7_400_000;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Entry {
    pub description: String,
    commands: BTreeMap<String, Operation>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Operation {
    description: String,
    command: String,
    #[serde(default)]
    args: Vec<String>,
    cwd: Option<PathBuf>,
    #[serde(default)]
    env: BTreeMap<String, String>,
    timeout_ms: Option<u64>,
    #[serde(default)]
    native: bool,
    #[serde(default)]
    include_command_line: bool,
    cache_ttl_sec: Option<u64>,
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase", deny_unknown_fields)]
struct Input {
    args: Option<Vec<String>>,
    cwd: Option<PathBuf>,
    env: BTreeMap<String, String>,
    stdin: Option<String>,
    timeout_ms: Option<u64>,
}

pub fn registry(profile: &Profile) -> Result<BTreeMap<String, Entry>, String> {
    let mut entries: BTreeMap<String, Entry> =
        match read_json(&profile.dir.join("cli_settings.json")) {
            Ok(v) => v,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(BTreeMap::new()),
            Err(e) => return Err(format!("Invalid cli_settings.json: {e}")),
        };
    let settings: Value = read_json(&profile.settings_path()).map_err(|e| e.to_string())?;
    if !settings["mcpServers"].is_object() {
        return Err("Invalid MCP settings".into());
    }
    entries.retain(|name, _| settings["mcpServers"].get(name).is_none());
    for (prefix, entry) in &entries {
        server_name(prefix)?;
        if entry.description.trim().is_empty() || entry.commands.is_empty() {
            return Err(format!("Invalid CLI definition for {prefix}"));
        }
        for (name, op) in &entry.commands {
            if op.description.trim().is_empty() || op.command.trim().is_empty() {
                return Err(format!(
                    "Missing description or executable for {prefix}.{name}"
                ));
            }
            if op.native && op.cache_ttl_sec.unwrap_or_default() > 0 {
                return Err(format!("Native commands cannot be cached: {prefix}.{name}"));
            }
            server_name(name)?;
        }
    }
    Ok(entries)
}

impl Entry {
    pub fn tools(&self) -> Vec<Tool> {
        let props = json!({
            "cwd":{"type":"string","description":"Absolute working directory"},
            "env":{"type":"object","additionalProperties":{"type":"string"}},
            "stdin":{"type":"string"},
            "timeoutMs":{"type":"integer","minimum":1,"maximum":MAX_TIMEOUT_MS}
        });
        self.commands
            .iter()
            .map(|(name, op)| {
                let mut fields = props.clone();
                fields["timeoutMs"]["default"] = json!(op.timeout_ms.unwrap_or(MAX_TIMEOUT_MS));
                let required: &[&str] = if op.native {
                    fields["args"] = json!({"type":"array","items":{"type":"string"}});
                    &["args"]
                } else {
                    &[]
                };
                tool(name.clone(), &op.description, fields, required)
            })
            .collect()
    }

    pub async fn run(
        &self,
        profile: &Profile,
        full: &str,
        name: &str,
        arguments: JsonObject,
    ) -> Result<CallToolResponse, String> {
        let input: Input = serde_json::from_value(Value::Object(arguments))
            .map_err(|e| format!("Invalid CLI arguments: {e}"))?;
        let op = self.commands.get(name).ok_or("Unknown CLI operation")?;
        match (op.native, input.args.is_some()) {
            (true, false) => return Err(format!("{full} requires args")),
            (false, true) => return Err(format!("{full} takes fixed arguments")),
            _ => (),
        }
        let args = &op.args;
        let all_args = || args.iter().chain(input.args.iter().flatten());
        let response = |mut result: Value| {
            if op.include_command_line {
                let line = std::iter::once(&op.command)
                    .chain(all_args())
                    .map(|s| display_arg(s))
                    .collect::<Vec<_>>()
                    .join(" ");
                result["commandLine"] = Value::String(line);
            }
            reply(result)
        };
        let ttl = op.cache_ttl_sec.unwrap_or_default();
        let cwd = input
            .cwd
            .as_ref()
            .or(op.cwd.as_ref())
            .cloned()
            .or_else(|| env::current_dir().ok())
            .ok_or("No working directory")?;
        if !cwd.is_absolute() || !cwd.is_dir() {
            return Err("cwd must be an existing absolute directory".into());
        }
        let timeout = input.timeout_ms.or(op.timeout_ms).unwrap_or(MAX_TIMEOUT_MS);
        if !(1..=MAX_TIMEOUT_MS).contains(&timeout) {
            return Err("timeoutMs must be 1..7400000".into());
        }
        record(json!({"event":"cli.resolve","tool":full,"ttlSec":ttl,"timeoutMs":timeout}));
        let mut cache = None;
        if ttl > 0 {
            let key = format!(
                "{:x}",
                Sha256::digest(
                    serde_json::to_vec(&(
                        full,
                        &op.command,
                        args,
                        &cwd,
                        &op.env,
                        &input.env,
                        &input.stdin
                    ))
                    .map_err(|e| e.to_string())?
                )
            );
            let path = profile.dir.join("cli-cache").join(format!("{key}.json"));
            let age = fs::metadata(&path)
                .and_then(|m| m.modified())
                .ok()
                .and_then(|t| t.elapsed().ok())
                .map(|d| d.as_secs());
            let hit = age
                .filter(|a| *a < ttl)
                .and_then(|_| read_json::<Value>(&path).ok())
                .filter(|v| v["exitCode"] == 0);
            record(
                json!({"event":if hit.is_some(){"cache.hit"}else{"cache.miss"},"tool":full,"key":key,"ageSec":age,"ttlSec":ttl}),
            );
            if let Some(result) = hit {
                return Ok(response(result));
            }
            cache = Some(path);
        }
        let (exe, base) = executable(&op.command)?;
        let mut command = CommandWrap::with_new(exe, |c| {
            c.args(base)
                .args(all_args())
                .current_dir(cwd)
                .envs(&op.env)
                .envs(&input.env)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
        });
        command.wrap(KillOnDrop);
        #[cfg(windows)]
        command.wrap(CreationFlags(0x08000000)).wrap(JobObject);
        #[cfg(unix)]
        command.wrap(ProcessGroup::leader());
        let start = Instant::now();
        let mut child = command
            .spawn()
            .map_err(|e| format!("Could not start {full}: {e}"))?;
        let pid = child.id();
        record(json!({"event":"cli.start","tool":full,"childPid":pid}));
        let stdin = child.stdin().take().ok_or("Missing stdin")?;
        let out = child.stdout().take().ok_or("Missing stdout")?;
        let err = child.stderr().take().ok_or("Missing stderr")?;
        let work = async {
            let write = async move {
                let mut pipe = stdin;
                if let Some(text) = input.stdin {
                    pipe.write_all(text.as_bytes()).await?;
                }
                Ok::<_, io::Error>(())
            };
            tokio::try_join!(write, read(out), read(err), child.wait())
        };
        let result = tokio::time::timeout(Duration::from_millis(timeout), work)
            .await
            .unwrap_or_else(|_| Err(io::Error::new(io::ErrorKind::TimedOut, "CLI timed out")));
        let (_, stdout, stderr, status) = match result {
            Ok(data) => data,
            Err(e) => {
                let _ = child.start_kill();
                let _ = child.wait().await;
                record(
                    json!({"event":"cli.exit","tool":full,"childPid":pid,"durationMs":start.elapsed().as_millis(),"error":e.to_string()}),
                );
                return Err(format!("{full}: {e}"));
            }
        };
        record(
            json!({"event":"cli.exit","tool":full,"childPid":pid,"durationMs":start.elapsed().as_millis(),"exitCode":status.code(),"stdoutBytes":stdout.len(),"stderrBytes":stderr.len()}),
        );
        let result = json!({"exitCode":status.code(),"stdout":String::from_utf8_lossy(&stdout),"stderr":String::from_utf8_lossy(&stderr)});
        if status.success()
            && let Some(path) = cache
            && let Some(dir) = path.parent()
            && let Err(e) = fs::create_dir_all(dir).and_then(|_| write_json(&path, &result))
        {
            record(json!({"event":"cache.error","tool":full,"error":e.to_string()}));
        }
        Ok(response(result))
    }
}

fn display_arg(arg: &str) -> String {
    if !arg.is_empty()
        && arg
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_./:@+".contains(&b))
    {
        arg.to_owned()
    } else {
        format!("'{}'", arg.replace('\'', "''"))
    }
}

fn reply(result: Value) -> CallToolResponse {
    let content = vec![ContentBlock::text(result.to_string())];
    CallToolResponse::Complete(if result["exitCode"] == 0 {
        CallToolResult::success(content)
    } else {
        CallToolResult::error(content)
    })
}

async fn read(pipe: impl AsyncRead + Unpin) -> io::Result<Vec<u8>> {
    const LIMIT: u64 = 4 * 1024 * 1024;
    let mut buf = Vec::new();
    pipe.take(LIMIT + 1).read_to_end(&mut buf).await?;
    if buf.len() as u64 > LIMIT {
        return Err(io::Error::other("CLI output exceeded 4 MiB per stream"));
    }
    Ok(buf)
}

fn executable(command: &str) -> Result<(PathBuf, Vec<PathBuf>), String> {
    let path = Path::new(command);
    #[cfg(windows)]
    if command.eq_ignore_ascii_case("npx") || command.eq_ignore_ascii_case("npx.cmd") {
        for dir in
            env::split_paths(&env::var_os("PATH").unwrap_or_default()).filter(|p| p.is_absolute())
        {
            let js = dir.join("node_modules/npm/bin/npx-cli.js");
            if js.is_file() && dir.join("node.exe").is_file() {
                return Ok((dir.join("node.exe"), vec![js]));
            }
        }
        return Err("Cannot find Node.js with bundled npx on PATH".into());
    }
    if path
        .extension()
        .is_some_and(|s| ["cmd", "bat"].iter().any(|e| s.eq_ignore_ascii_case(e)))
    {
        return Err("Use an executable or node with a script path".into());
    }
    Ok((path.to_owned(), vec![]))
}
