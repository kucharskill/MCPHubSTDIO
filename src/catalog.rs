use crate::{
    hub::Hub,
    profile::{lock_file, read_json, write_json},
};
use reqwest::Method;
use rmcp::{
    ClientHandler,
    model::{ProtocolVersion, Tool},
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
use tokio::time::{sleep, timeout};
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

pub async fn live(hub: &Hub, session: Uuid, server: &str) -> Result<Catalog, String> {
    hub.ready().await?;
    timeout(HTTP_TIMEOUT, async {
        let client = connect(hub, session, server).await?;
        loop {
            let merged = client
                .list_all_tools_with_max_pages(64)
                .await
                .map_err(|_| "MCPHub could not list tools for the selected server".to_owned())?;
            if !merged.items.is_empty() {
                return Ok(Catalog {
                    tools: merged.items,
                    ttl_ms: merged.ttl_ms,
                });
            }
            // An empty projection is also returned while MCPHub primes a new on-demand server.
            let status = hub
                .api(
                    Method::GET,
                    &format!("/api/servers/{server}"),
                    None,
                    HTTP_TIMEOUT,
                )
                .await?;
            match status["data"]["status"].as_str() {
                Some("oauth_required") => return Err("The backend requires OAuth".into()),
                Some("connected")
                    if status["data"]["tools"]
                        .as_array()
                        .is_some_and(Vec::is_empty) =>
                {
                    return Ok(Catalog {
                        tools: merged.items,
                        ttl_ms: merged.ttl_ms,
                    });
                }
                _ => sleep(Duration::from_millis(500)).await,
            }
        }
    })
    .await
    .map_err(|_| "Timed out waiting for the server tool catalog".to_owned())?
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
    let catalog = live(hub, session, server).await?;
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
    if hub.verified()
        && let Some(entry) = &cached
        && fresh(entry)
    {
        return Ok((entry.catalog.tools.clone(), "cache"));
    }
    let previous = cached.as_ref().map(|entry| entry.updated);
    let mut refresh =
        tokio::spawn(async move { refresh(&hub, session, &server, &key, &path, previous).await });
    if let Some(entry) = cached {
        return match timeout(CACHE_WAIT, &mut refresh).await {
            Ok(Ok(Ok(tools))) => Ok((tools, "live")),
            _ => Ok((entry.catalog.tools, "last_known")),
        };
    }
    refresh
        .await
        .map_err(|_| "Tool catalog refresh stopped".to_owned())?
        .map(|tools| (tools, "live"))
}

pub fn store(hub: &Hub, server: &str, catalog: Catalog) -> Result<(), String> {
    let key = hub.profile.catalog_key(server).map_err(|e| e.to_string())?;
    let dir = hub.profile.dir.join("catalog");
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    write_json(
        &dir.join(format!("{key}.json")),
        &Entry {
            updated: now(),
            catalog,
        },
    )
    .map_err(|e| e.to_string())
}
