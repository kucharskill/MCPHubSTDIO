mod catalog;
mod cli;
mod dashboard;
mod diagnostics;
mod http;
mod hub;
#[cfg(windows)]
mod install_cleanup;
mod profile;
mod tools;
#[cfg(windows)]
mod update;

use hub::Hub;
use profile::Profile;
use rmcp::ServiceExt;
use std::{env, io, path::PathBuf};
use tools::Gateway;
use uuid::Uuid;

#[derive(Default)]
struct Options {
    profile_dir: Option<PathBuf>,
    port: Option<u16>,
    launch_hub: bool,
    restart_hub: bool,
    http_only: bool,
    http_port: Option<u16>,
}

fn options() -> Result<Option<Options>, Box<dyn std::error::Error>> {
    let mut options = Options::default();
    let mut args = env::args_os().skip(1);
    while let Some(arg) = args.next() {
        match arg.to_str() {
            Some("--help" | "-h") => {
                println!(
                    "Usage: mcphub-stdio [--profile-dir PATH] [--port PORT] [--http-port PORT] [--http-only | --restart-hub]\n--restart-hub interrupts all MCP operations and clears tool catalogs."
                );
                return Ok(None);
            }
            Some("--version" | "-V") => {
                println!(
                    "mcphub-stdio {}",
                    option_env!("MCPHUB_RELEASE_VERSION").unwrap_or(env!("CARGO_PKG_VERSION"))
                );
                return Ok(None);
            }
            Some("--profile-dir") => {
                options.profile_dir =
                    Some(args.next().ok_or("--profile-dir requires a path")?.into())
            }
            Some("--http-only") => options.http_only = true,
            Some("--port" | "--http-port") => {
                let port = args
                    .next()
                    .and_then(|value| value.to_str()?.parse::<u16>().ok())
                    .filter(|port| *port != 0)
                    .ok_or("Port must be a number between 1 and 65535")?;
                if arg == "--port" {
                    options.port = Some(port);
                } else {
                    options.http_port = Some(port);
                }
            }
            Some("--restart-hub") => options.restart_hub = true,
            Some("--launch-hub") => options.launch_hub = true,
            _ => return Err("Unknown argument. See --help.".into()),
        }
    }
    if options.restart_hub
        && (options.launch_hub || options.http_only || options.http_port.is_some())
    {
        return Err("--restart-hub cannot be combined with server modes".into());
    }
    Ok(Some(options))
}

async fn run() -> Result<(), Box<dyn std::error::Error>> {
    let Some(options) = options()? else {
        return Ok(());
    };
    let dir = match options.profile_dir {
        Some(dir) => dir,
        None => profile::default_dir()?,
    };
    let profile = Profile::open(dir, options.port.unwrap_or(profile::DEFAULT_PORT))?;
    let hub = Hub::new(profile)?;
    if options.restart_hub {
        #[cfg(windows)]
        {
            // A detached npx must not keep the caller's redirected pipes open.
            use std::os::windows::io::AsRawHandle;
            use windows_sys::Win32::Foundation::{HANDLE_FLAG_INHERIT, SetHandleInformation};
            for handle in [
                io::stdin().as_raw_handle(),
                io::stdout().as_raw_handle(),
                io::stderr().as_raw_handle(),
            ] {
                if !handle.is_null()
                    && handle != windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE
                {
                    unsafe {
                        SetHandleInformation(handle, HANDLE_FLAG_INHERIT, 0);
                    }
                }
            }
        }
        println!("{}", hub.restart().await.map_err(io::Error::other)?);
        return Ok(());
    }
    if options.launch_hub {
        hub.launch().await.map_err(io::Error::other)?;
        return Ok(());
    }
    let listener = if options.http_only {
        let Some(listener) = http::bind(&hub, options.http_port.unwrap_or(31322))? else {
            return Ok(());
        };
        Some(listener)
    } else {
        None
    };
    #[cfg(windows)]
    let _update = update::start();
    diagnostics::start(&hub.profile.dir);
    let background = hub.clone();
    tokio::spawn(async move {
        if let Err(error) = background.ready().await {
            if dashboard::active() {
                dashboard::event("hub/start", true)
            } else {
                eprintln!("MCPHub startup: {error}");
            }
        }
    });
    if let Some(listener) = listener {
        return Ok(listener.serve(hub).await?);
    }
    let gateway = Gateway {
        hub,
        session: Uuid::new_v4(),
    };
    let io = rmcp::transport::async_rw::AsyncRwTransport::new_server(
        tokio::io::stdin(),
        tokio::io::stdout(),
    );
    if env::var("MCPHUB_STDIO_LOG").as_deref() == Ok("off") {
        gateway.serve(io).await?.waiting().await?;
    } else {
        gateway
            .serve(diagnostics::Logged::new(io))
            .await?
            .waiting()
            .await?;
    }
    Ok(())
}

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let result = run().await;
    diagnostics::record(serde_json::json!({"event":"shutdown","error":result.is_err()}));
    if let Err(error) = result {
        eprintln!("mcphub-stdio: {error}");
        std::process::exit(1);
    }
}
