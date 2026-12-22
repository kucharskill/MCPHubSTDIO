use crate::{
    hub::Hub,
    profile::{lock_file, read_json, write_json},
    tools::Gateway,
};
use axum::{
    Router,
    extract::Request,
    http::{StatusCode, header},
    middleware::{self, Next},
};
use rmcp::transport::streamable_http_server::{
    StreamableHttpServerConfig, StreamableHttpService, session::local::LocalSessionManager,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    fs::{File, TryLockError},
    io,
    sync::Arc,
    time::Duration,
};
use tokio::{net::TcpListener, task::JoinHandle};
use uuid::Uuid;

// A stale listener address must never receive the MCP bearer token.
fn wake_key(hub: &Hub, pid: u32) -> String {
    format!(
        "{:x}",
        Sha256::digest(format!("wake/{pid}/{}", hub.profile.http_token))
    )
}

pub async fn wake_owner(hub: &Hub) -> bool {
    let Some(o) = owner(hub) else { return false };
    if o.pid == std::process::id() {
        return false;
    }
    hub.http
        .post(format!("http://127.0.0.1:{}/wake", o.port))
        .header("x-launcher-wake", wake_key(hub, o.pid))
        .timeout(Duration::from_secs(2))
        .send()
        .await
        .is_ok_and(|r| r.status() == StatusCode::ACCEPTED)
}

#[derive(Serialize, Deserialize)]
struct Owner {
    pid: u32,
    port: u16,
}

fn owner(hub: &Hub) -> Option<Owner> {
    read_json(&hub.profile.dir.join("runtime.json")).ok()
}

fn acquire(lock: &File) -> io::Result<bool> {
    match lock.try_lock() {
        Ok(()) => Ok(true),
        Err(TryLockError::WouldBlock) => Ok(false),
        Err(e) => Err(e.into()),
    }
}

pub fn start(hub: Hub, preferred: u16) -> io::Result<JoinHandle<io::Result<()>>> {
    let lock = lock_file(&hub.profile.dir, "gateway.lock")?;
    let first = acquire(&lock)?;
    Ok(tokio::spawn(async move {
        if !first {
            loop {
                tokio::time::sleep(Duration::from_millis(500)).await;
                if acquire(&lock)? {
                    break;
                }
            }
        }
        let port = if first {
            preferred
        } else {
            owner(&hub).map_or(preferred, |o| o.port)
        };
        let listener =
            match TcpListener::bind(("127.0.0.1", if port == hub.profile.port { 0 } else { port }))
                .await
            {
                Ok(l) => l,
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::AddrInUse | io::ErrorKind::PermissionDenied
                    ) =>
                {
                    TcpListener::bind(("127.0.0.1", 0)).await?
                }
                Err(e) => return Err(e),
            };
        let port = listener.local_addr()?.port();
        let path = hub.profile.dir.join("runtime.json");
        let auth = format!("Bearer {}", hub.profile.http_token);
        let wake = hub.clone();
        let wake_token = wake_key(&hub, std::process::id());
        let service = StreamableHttpService::new(
            move || {
                Ok(Gateway {
                    hub: hub.clone(),
                    session: Uuid::new_v4(),
                })
            },
            Arc::new(LocalSessionManager::default()),
            StreamableHttpServerConfig::default().with_json_response(true),
        );
        let app = Router::new()
            .route_service("/mcp", service)
            .layer(middleware::from_fn(move |req: Request, next: Next| {
                let valid = req
                    .headers()
                    .get(header::AUTHORIZATION)
                    .is_some_and(|h| h.as_bytes() == auth.as_bytes());
                async move {
                    if req.headers().contains_key(header::ORIGIN) {
                        return Err(StatusCode::FORBIDDEN);
                    }
                    if !valid {
                        return Err(StatusCode::UNAUTHORIZED);
                    }
                    Ok(next.run(req).await)
                }
            }))
            .route(
                "/wake",
                axum::routing::post(move |headers: axum::http::HeaderMap| async move {
                    if headers.contains_key(header::ORIGIN)
                        || !headers
                            .get("x-launcher-wake")
                            .is_some_and(|h| h.as_bytes() == wake_token.as_bytes())
                    {
                        return StatusCode::FORBIDDEN;
                    }
                    tokio::spawn(async move {
                        let _ = wake.ensure_ready().await;
                    });
                    StatusCode::ACCEPTED
                }),
            );
        write_json(
            &path,
            &Owner {
                pid: std::process::id(),
                port,
            },
        )?;
        eprintln!("Launcher MCP http://127.0.0.1:{port}/mcp");
        let result = axum::serve(listener, app).await;
        drop(lock);
        result
    }))
}
