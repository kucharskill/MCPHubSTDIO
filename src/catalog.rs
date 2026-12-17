use crate::{
    hub::Hub,
    profile::{lock_file, read_json, write_json},
};
use reqwest::Method;
use rmcp::{
    ClientHandler,
    model::{ProtocolVersion, Tool},
    service::ServiceError,
    service::{ClientLifecycleMode, ClientServiceExt, RoleClient, RunningService},
    transport::streamable_http_client::{
        StreamableHttpClientTransport, StreamableHttpClientTransportConfig,
    },
};
use serde::{Deserialize, Serialize};
use std::{
    fs,
    path::Path,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::time::{Instant, sleep, timeout};
use uuid::Uuid;

const CACHE_WAIT: Duration = Duration::from_millis(300);
const REFRESH_MAX_AGE: Duration = Duration::from_secs(600);
pub const HTTP_TIMEOUT: Duration = Duration::from_secs(120);

pub struct Client;
impl ClientHandler for Client {}

pub async fn connect(
    hub: &Hub,
    session: Uuid,
    server: &str,
) -> Result<RunningService<RoleClient, Client>, String> {
    let config = StreamableHttpClientTransportConfig::with_uri(hub.url(&format!("/mcp/{server}")))
        .auth_header(hub.profile.token())
        .custom_headers(
            [(
                reqwest::header::HeaderName::from_static("x-mcphub-state-id"),
                reqwest::header::HeaderValue::from_str(&session.to_string())
                    .expect("valid UUID header"),
            )]
            .into(),
        );
    let transport = StreamableHttpClientTransport::with_client(hub.http.clone(), config);
    Client
        .serve_with_lifecycle(
            transport,
            ClientLifecycleMode::Discover {
                preferred_versions: vec![ProtocolVersion::LATEST],
            },
        )
        .await
        .map_err(|_| "MCPHub could not discover the selected server endpoint".into())
}

#[derive(Deserialize, Serialize)]
struct Entry {
    updated: u64,
    catalog: Catalog,
}

#[derive(Deserialize, Serialize)]
pub struct Catalog {
    pub tools: Vec<Tool>,
    ttl_ms: Option<u64>,
}

pub fn snapshot(hub: &Hub, key: &str) -> Option<Vec<Tool>> {
    let path = hub.profile.dir.join("catalog").join(format!("{key}.json"));
    read_json::<Entry>(&path)
        .ok()
        .map(|entry| entry.catalog.tools)
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

fn fresh(entry: &Entry) -> bool {
    let cap = REFRESH_MAX_AGE.as_millis() as u64;
    now()
        .checked_sub(entry.updated)
        .is_some_and(|age| age < entry.catalog.ttl_ms.unwrap_or(cap).min(cap))
}

const DISABLED: &str = "Integration disabled. Inform the user and check the configuration.";
const AUTH: &str = "Authentication required. Ask the user to sign in.";
const FAILED: &str =
    "Integration failed to start. Inform the user and check the integration configuration.";
const UNAVAILABLE: &str =
    "The tool catalog is temporarily unavailable. Inform the user and retry later.";

enum Poll {
    Ready,
    Starting,
    Retry,
}

async fn catalog_state(
    hub: &Hub,
    server: &str,
    check_failure_at: &mut Instant,
) -> Result<Poll, String> {
    let response = hub
        .api(
            Method::GET,
            &format!("/api/servers/{server}"),
            None,
            HTTP_TIMEOUT,
        )
        .await?;
    let data = &response["data"];
    if data["config"]["enabled"] == false {
        return Err(DISABLED.into());
    }
    match data["status"].as_str() {
        Some("oauth_required") => Err(AUTH.into()),
        Some("failed" | "error") => Err(FAILED.into()),
        Some("connected") if data["tools"].as_array().is_some_and(Vec::is_empty) => Ok(Poll::Ready),
        Some("connecting" | "starting") => Ok(Poll::Starting),
        Some("disconnected") => {
            // On-demand startup also reports disconnected. Only the collection endpoint
            // exposes the last startup error. Never forward its raw diagnostics.
            if Instant::now() >= *check_failure_at {
                *check_failure_at = Instant::now() + Duration::from_secs(10);
                let all = hub
                    .api(Method::GET, "/api/servers", None, HTTP_TIMEOUT)
                    .await?;
                if all["data"].as_array().is_some_and(|entries| {
                    entries.iter().any(|entry| {
                        entry["name"] == server
                            && entry["status"] == "disconnected"
                            && entry["error"].as_str().is_some_and(|e| !e.is_empty())
                    })
                }) {
                    return Err(FAILED.into());
                }
            }
            if data["config"]["startOnDemand"] == true
                || data["config"]["options"]["startOnDemand"] == true
            {
                Ok(Poll::Starting)
            } else {
                Ok(Poll::Retry)
            }
        }
        _ => Ok(Poll::Retry),
    }
}

async fn fetch_catalog(hub: &Hub, session: Uuid, server: &str) -> Result<Option<Catalog>, String> {
    let Ok(client) = connect(hub, session, server).await else {
        return Ok(None);
    };
    let mut delay = Duration::from_millis(500);
    let mut check_failure_at = Instant::now();
    loop {
        let merged = match client.list_all_tools_with_max_pages(64).await {
            Ok(merged) => merged,
            Err(
                ServiceError::TransportClosed
                | ServiceError::TransportSend(_)
                | ServiceError::Timeout { .. },
            ) => return Ok(None),
            Err(_) => {
                return Err(
                    "MCPHub could not list tools. Inform the user and check the integration."
                        .into(),
                );
            }
        };
        if merged.items.is_empty() {
            match catalog_state(hub, server, &mut check_failure_at).await? {
                Poll::Retry => return Ok(None),
                Poll::Starting => {
                    sleep(delay).await;
                    delay = (delay * 2).min(Duration::from_secs(5));
                    continue;
                }
                Poll::Ready => {}
            }
        }
        return Ok(Some(Catalog {
            tools: merged.items,
            ttl_ms: merged.ttl_ms,
        }));
    }
}

async fn live(hub: &Hub, session: Uuid, server: &str) -> Result<Catalog, String> {
    hub.ready().await?;
    timeout(HTTP_TIMEOUT, async {
        for delay in [0, 1, 3] {
            if delay > 0 {
                sleep(Duration::from_secs(delay)).await;
            }
            if let Some(catalog) = fetch_catalog(hub, session, server).await? {
                return Ok(catalog);
            }
        }
        Err(UNAVAILABLE.to_owned())
    })
    .await
    .map_err(|_| UNAVAILABLE.to_owned())?
}

pub async fn reload(hub: &Hub, session: Uuid, server: &str) -> Result<Vec<Tool>, String> {
    hub.ready().await?;
    let mut config = hub
        .profile
        .servers()
        .map_err(|e| e.to_string())?
        .remove(server)
        .ok_or("The requested MCP is missing or disabled")?;
    if config["startOnDemand"] == true
        && config["command"].is_string()
        && (config["type"].is_null() || config["type"] == "stdio")
    {
        // MCPHub restores the previous tool snapshot on a plain on-demand
        // reconnect. Change the launch fingerprint so it discovers tools again.
        if !config["env"].is_null() && !config["env"].is_object() {
            return Err("Invalid integration environment".into());
        }
        config["env"]["MCPHUB_RELOAD_ID"] = serde_json::json!(Uuid::new_v4().to_string());
        hub.api(
            Method::PUT,
            &format!("/api/servers/{server}"),
            Some(serde_json::json!({"config":config})),
            HTTP_TIMEOUT,
        )
        .await?;
    } else {
        hub.api(
            Method::POST,
            &format!("/api/servers/{server}/reload"),
            Some(serde_json::json!({})),
            HTTP_TIMEOUT,
        )
        .await?;
    }
    verify_change(hub, session, server, "reloaded").await
}

async fn refresh(
    hub: &Hub,
    session: Uuid,
    server: &str,
    key: &str,
    path: &Path,
    previous: Option<u64>,
) -> Result<Vec<Tool>, String> {
    let dir = path.parent().expect("catalog cache directory");
    fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    let lock = lock_file(dir, &format!("{key}.lock")).map_err(|e| e.to_string())?;
    timeout(HTTP_TIMEOUT + HTTP_TIMEOUT, async {
        loop {
            match lock.try_lock() {
                Ok(()) => return Ok::<(), String>(()),
                Err(std::fs::TryLockError::WouldBlock) => {
                    sleep(Duration::from_millis(150)).await;
                }
                Err(error) => return Err(error.to_string()),
            }
        }
    })
    .await
    .map_err(|_| "Another starter is still refreshing this catalog".to_owned())??;
    if let Ok(entry) = read_json::<Entry>(path)
        && previous.is_none_or(|previous| entry.updated > previous)
    {
        return Ok(entry.catalog.tools);
    }
    let catalog = match live(hub, session, server).await {
        Err(error) if error == FAILED && hub.reserve_auto_reload(server).await => {
            return reload(hub, session, server).await;
        }
        result => result?,
    };
    if hub.profile.catalog_key(server).as_deref().ok() != Some(key) {
        return Err("The server configuration changed while fetching its catalog".into());
    }
    let entry = Entry {
        updated: now(),
        catalog,
    };
    let _ = write_json(path, &entry);
    Ok(entry.catalog.tools)
}

pub async fn get(
    hub: Hub,
    session: Uuid,
    server: String,
) -> Result<(Vec<Tool>, &'static str), String> {
    let key = hub
        .profile
        .catalog_key(&server)
        .map_err(|e| e.to_string())?;
    let path = hub.profile.dir.join("catalog").join(format!("{key}.json"));
    let cached = read_json::<Entry>(&path).ok();
    let hit = cached.as_ref().filter(|e| hub.verified() && fresh(e));
    crate::diagnostics::record(
        serde_json::json!({"event":if hit.is_some() {"cache.hit"}else{"cache.miss"},"server":server,"key":key,"ageMs":cached.as_ref().map(|e|now().saturating_sub(e.updated)),"ttlMs":cached.as_ref().and_then(|e|e.catalog.ttl_ms).unwrap_or(u64::MAX).min(REFRESH_MAX_AGE.as_millis() as u64)}),
    );
    if let Some(entry) = hit {
        return Ok((entry.catalog.tools.clone(), "cache"));
    }
    let previous = cached.as_ref().map(|entry| entry.updated);
    let mut refresh =
        tokio::spawn(async move { refresh(&hub, session, &server, &key, &path, previous).await });
    if let Some(entry) = cached {
        return match timeout(CACHE_WAIT, &mut refresh).await {
            Ok(Ok(Ok(tools))) => Ok((tools, "live")),
            Ok(Ok(Err(e))) if matches!(e.as_str(), AUTH | FAILED | DISABLED) => Err(e),
            _ => Ok((entry.catalog.tools, "last_known")),
        };
    }
    refresh
        .await
        .map_err(|_| "Tool catalog refresh stopped".to_owned())?
        .map(|tools| (tools, "live"))
}

pub async fn verify_change(
    hub: &Hub,
    session: Uuid,
    server: &str,
    status: &str,
) -> Result<Vec<Tool>, String> {
    let key = hub.profile.catalog_key(server).map_err(|e| e.to_string())?;
    let catalog = live(hub, session, server)
        .await
        .map_err(|error| format!("{server} was {status}, but live verification failed: {error}"))?;
    let dir = hub.profile.dir.join("catalog");
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let entry = Entry {
        updated: now(),
        catalog,
    };
    write_json(&dir.join(format!("{key}.json")), &entry).map_err(|e| e.to_string())?;
    Ok(entry.catalog.tools)
}
