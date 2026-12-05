mod catalog;
mod hub;
mod profile;
mod tools;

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
    allow_admin: bool,
    launch_hub: bool,
}

fn options() -> Result<Option<Options>, Box<dyn std::error::Error>> {
    let mut options = Options::default();
    let mut args = env::args_os().skip(1);
    while let Some(arg) = args.next() {
        match arg.to_str() {
            Some("--help" | "-h") => {
                println!("Usage: mcphub-stdio [--profile-dir PATH] [--port PORT] [--allow-admin]");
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
            Some("--port") => {
                let port = args
                    .next()
                    .and_then(|value| value.to_str()?.parse::<u16>().ok())
                    .filter(|port| *port != 0)
                    .ok_or("--port requires a number between 1 and 65535")?;
                options.port = Some(port);
            }
            Some("--allow-admin") => options.allow_admin = true,
            Some("--launch-hub") => options.launch_hub = true,
            _ => return Err("Unknown argument. See --help.".into()),
        }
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
    if options.launch_hub {
        hub.launch().await.map_err(io::Error::other)?;
        return Ok(());
    }
    let background = hub.clone();
    tokio::spawn(async move {
        if let Err(error) = background.ready().await {
            eprintln!("MCPHub startup: {error}");
        }
    });
    Gateway {
        hub,
        session: Uuid::new_v4(),
        allow_admin: options.allow_admin,
    }
    .serve(rmcp::transport::stdio())
    .await?
    .waiting()
    .await?;
    Ok(())
}

#[tokio::main(flavor = "current_thread")]
async fn main() {
    if let Err(error) = run().await {
        eprintln!("mcphub-stdio: {error}");
        std::process::exit(1);
    }
}
