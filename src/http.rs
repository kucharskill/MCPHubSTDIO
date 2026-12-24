mod sessions;
use crate::dashboard;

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
use rmcp::{
    ErrorData, RoleServer, ServerHandler,
    model::{
        CallToolRequestParams, CallToolResponse, CancelledNotificationParam, DiscoverResult,
        InitializeRequestParams, InitializeResult, ListToolsResult, PaginatedRequestParams,
        ServerConfig,
    },
    service::{NotificationContext, RequestContext},
    transport::streamable_http_server::{
        StreamableHttpServerConfig, StreamableHttpService, session::local::LocalSessionManager,
    },
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    fs::{File, TryLockError},
    io::{self, Write},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::net::TcpListener;
use uuid::Uuid;

#[derive(Serialize, Deserialize)]
struct Owner {
    pid: u32,
    port: u16,
}

pub struct Listener {
    _lock: File,
    socket: TcpListener,
    auth: String,
}

// Keep credentials separate from stderr diagnostics. A detached server may have no stdout.
fn print_token(token: &str) {
    let _ = writeln!(io::stdout().lock(), "{token}");
}

pub fn bind(hub: &Hub, preferred: u16) -> io::Result<Option<Listener>> {
    let dir = &hub.profile.dir;
    // Serialize the short bind/publish step so a concurrent start sees the new address.
    let startup = lock_file(dir, "profile.lock")?;
    startup.lock()?;
    let lock = lock_file(dir, "gateway.lock")?;
    let path = dir.join("runtime.json");
    match lock.try_lock() {
        Ok(()) => {}
        Err(TryLockError::WouldBlock) => {
            let owner: Owner = read_json(&path)?;
            eprintln!(
                "Already running (PID {}) http://127.0.0.1:{}/mcp",
                owner.pid, owner.port
            );
            print_token(&hub.profile.http_token(false)?);
            return Ok(None);
        }
        Err(e) => return Err(e.into()),
    }
    let token = hub.profile.http_token(true)?;
    let preferred = if preferred == hub.profile.port {
        0
    } else {
        preferred
    };
    let socket = match std::net::TcpListener::bind(("127.0.0.1", preferred)) {
        Ok(l) => l,
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::AddrInUse | io::ErrorKind::PermissionDenied
            ) =>
        {
            std::net::TcpListener::bind(("127.0.0.1", 0))?
        }
        Err(e) => return Err(e),
    };
    socket.set_nonblocking(true)?;
    let socket = TcpListener::from_std(socket)?;
    let port = socket.local_addr()?.port();
    write_json(
        &path,
        &Owner {
            pid: std::process::id(),
            port,
        },
    )?;
    print_token(&token);
    Ok(Some(Listener {
        _lock: lock,
        socket,
        auth: format!("Bearer {token}"),
    }))
}

impl Listener {
    pub async fn serve(self, hub: Hub) -> io::Result<()> {
        let port = self.socket.local_addr()?.port();
        let auth = self.auth;
        // An open SSE subscription can stay idle between tool calls for hours.
        // Keep the session until the client sends DELETE or the listener exits.
        let mut sessions = LocalSessionManager::default();
        sessions.session_config.keep_alive = None;
        let mut config = StreamableHttpServerConfig::default().with_json_response(true);
        let store = Arc::new(sessions::Store::open(&hub.profile.dir, &auth)?);
        config.session_store = Some(store.clone());
        #[cfg(windows)]
        let monitor = hub.clone();
        let panel = hub.clone();
        let service = StreamableHttpService::new(
            move || {
                Ok(Logged(
                    Gateway {
                        hub: hub.clone(),
                        session: Uuid::new_v4(),
                    },
                    store.clone(),
                ))
            },
            Arc::new(sessions),
            config,
        );
        let app = Router::new()
            .route_service("/mcp", service)
            .layer(middleware::from_fn(move |req: Request, next: Next| {
                let valid = req
                    .headers()
                    .get(header::AUTHORIZATION)
                    .is_some_and(|h| h.as_bytes() == auth.as_bytes());
                async move {
                    let method = req.method().clone();
                    let path = if req.uri().path() == "/mcp" {
                        "/mcp"
                    } else {
                        "<other>"
                    };
                    let session = req.headers().get("mcp-session-id").cloned();
                    let response = if req.headers().contains_key(header::ORIGIN) {
                        Err(StatusCode::FORBIDDEN)
                    } else if !valid {
                        Err(StatusCode::UNAUTHORIZED)
                    } else {
                        Ok(next.run(req).await)
                    };
                    let status = response.as_ref().map_or_else(|s| *s, |r| r.status());
                    let assigned = response
                        .as_ref()
                        .ok()
                        .and_then(|r| r.headers().get("mcp-session-id"));
                    if dashboard::active() {
                        if !status.is_success() {
                            dashboard::event(&format!("HTTP {}", status.as_u16()), true)
                        } else if method == axum::http::Method::DELETE {
                            dashboard::event("disconnect", false)
                        } else if method == axum::http::Method::GET {
                            dashboard::event("GET /mcp (SSE)", false)
                        }
                    } else if !status.is_success()
                        || method != axum::http::Method::POST
                        || assigned.is_some()
                    {
                        let tag = session
                            .as_ref()
                            .or(assigned)
                            .map(|id| {
                                let digest = Sha256::digest(id.as_bytes());
                                format!(
                                    "{:02x}{:02x}{:02x}{:02x}",
                                    digest[0], digest[1], digest[2], digest[3]
                                )
                            })
                            .unwrap_or_else(|| "-".into());
                        let verb = match method.as_str() {
                            "GET" | "POST" | "DELETE" | "HEAD" | "OPTIONS" => method.as_str(),
                            _ => "<other>",
                        };
                        eprintln!(
                            "{} HTTP {} {verb} {path} session={tag}",
                            now(),
                            status.as_u16()
                        );
                    }
                    response
                }
            }));
        let exit = dashboard::start(port, panel);
        if !dashboard::active() {
            eprintln!("{} START http://127.0.0.1:{port}/mcp", now());
        }
        #[cfg(windows)]
        tokio::spawn(async move {
            loop {
                let hub = monitor.clone();
                let _ = tokio::task::spawn_blocking(move || dashboard::sample(&hub)).await;
                tokio::time::sleep(Duration::from_secs(30)).await;
            }
        });
        let server = axum::serve(self.socket, app).into_future();
        tokio::pin!(server);
        if let Some(exit) = exit {
            tokio::select! {result=&mut server=>return result,Ok(())=exit=>return Ok(())}
        }
        server.await
    }
}

fn now() -> jiff::fmt::strtime::Display<'static> {
    jiff::Timestamp::now().strftime("%H:%M:%SZ")
}

struct Logged(Gateway, Arc<sessions::Store>);
static SEQUENCE: AtomicU64 = AtomicU64::new(1);

fn safe(name: &str) -> &str {
    if name.len() <= 160
        && name
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"/._-".contains(&c))
    {
        name
    } else {
        "?"
    }
}

type Context = RequestContext<RoleServer>;
impl ServerHandler for Logged {
    fn get_info(&self) -> ServerConfig {
        self.0.get_info()
    }
    async fn initialize(
        &self,
        params: InitializeRequestParams,
        ctx: Context,
    ) -> Result<InitializeResult, ErrorData> {
        if !dashboard::active() {
            eprintln!("{} initialize", now());
        }
        let op = dashboard::begin("initialize");
        let result = self.0.initialize(params, ctx).await;
        op.end(result.is_err());
        result
    }
    async fn discover(&self, ctx: Context) -> Result<DiscoverResult, ErrorData> {
        if !dashboard::active() {
            eprintln!("{} server/discover", now());
        }
        let op = dashboard::begin("server/discover");
        let result = self.0.discover(ctx).await;
        op.end(result.is_err());
        result
    }
    async fn ping(&self, ctx: Context) -> Result<(), ErrorData> {
        if !dashboard::active() {
            eprintln!("{} ping", now());
        }
        let op = dashboard::begin("ping");
        let result = self.0.ping(ctx).await;
        op.end(result.is_err());
        result
    }
    async fn on_cancelled(
        &self,
        n: CancelledNotificationParam,
        ctx: NotificationContext<RoleServer>,
    ) {
        if dashboard::active() {
            dashboard::event("notifications/cancelled", false)
        } else {
            eprintln!("{} notifications/cancelled", now());
        }
        self.0.on_cancelled(n, ctx).await
    }
    async fn list_tools(
        &self,
        p: Option<PaginatedRequestParams>,
        ctx: Context,
    ) -> Result<ListToolsResult, ErrorData> {
        if !dashboard::active() {
            eprintln!("{} tools/list", now());
        }
        let op = dashboard::begin("tools/list");
        let result = self.0.list_tools(p, ctx).await;
        op.end(result.is_err());
        result
    }
    async fn call_tool(
        &self,
        params: CallToolRequestParams,
        context: Context,
    ) -> Result<CallToolResponse, ErrorData> {
        let id = SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let start = Instant::now();
        let label = {
            let name = params.name.as_ref();
            let target = match name {
                "call" => "tool",
                "get_tools" => "prefix",
                _ => "server",
            };
            let target = params
                .arguments
                .as_ref()
                .and_then(|a| a.get(target))
                .and_then(|v| v.as_str())
                .map(safe)
                .unwrap_or("");
            format!("{} {}", safe(name), target).trim_end().to_owned()
        };
        let op = dashboard::begin(
            label
                .strip_prefix("call ")
                .unwrap_or_else(|| safe(params.name.as_ref())),
        );
        if !dashboard::active() {
            eprintln!("{} #{id} BEGIN {label}", now());
        }
        // Only session-based requests have an ID validated by rmcp. Reuse it
        // as the upstream state handle, including after a session restore.
        let session = context
            .protocol_version()
            .filter(|v| v.has_initialize())
            .and_then(|_| context.extensions.get::<axum::http::request::Parts>())
            .and_then(|p| p.headers.get("mcp-session-id"))
            .and_then(|id| id.to_str().ok())
            .and_then(|id| Uuid::parse_str(id).ok());
        let gateway = Gateway {
            hub: self.0.hub.clone(),
            session: session.unwrap_or(self.0.session),
        };
        let result = gateway.call_tool(params, context).await;
        if let Some(id) = session {
            self.1.touch(&id.to_string()).await;
        }
        let state = match &result {
            Err(_) => "ERROR",
            Ok(CallToolResponse::Complete(r)) if r.is_error == Some(true) => "ERROR",
            _ => "OK",
        };
        op.end(state == "ERROR");
        if !dashboard::active() {
            eprintln!(
                "{} #{id} {state} {label} {}ms",
                now(),
                start.elapsed().as_millis()
            );
        }
        result
    }
}
