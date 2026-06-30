use clap::{Args, Parser, Subcommand};
use futures::StreamExt;

use std::{net::IpAddr, path::PathBuf, time::Duration};
use thiserror::Error;

use lan_mouse_ipc::{
    ClientHandle, ConnectionError, FrontendEvent, FrontendRequest, IpcError, Position,
    connect_async,
};

#[derive(Debug, Error)]
pub enum CliError {
    /// is the service running?
    #[error("could not connect: `{0}` - is the service running?")]
    ServiceNotRunning(#[from] ConnectionError),
    #[error("error communicating with service: {0}")]
    Ipc(#[from] IpcError),
    #[error("cannot send `{path}`: {source}")]
    InvalidPath {
        path: std::path::PathBuf,
        source: std::io::Error,
    },
}

#[derive(Parser, Clone, Debug, PartialEq, Eq)]
#[command(name = "lan-mouse-cli", about = "LanMouse CLI interface")]
pub struct CliArgs {
    #[command(subcommand)]
    command: CliSubcommand,
}

#[derive(Args, Clone, Debug, PartialEq, Eq)]
struct Client {
    #[arg(long)]
    hostname: Option<String>,
    #[arg(long)]
    port: Option<u16>,
    #[arg(long)]
    ips: Option<Vec<IpAddr>>,
    #[arg(long)]
    enter_hook: Option<String>,
}

#[derive(Clone, Subcommand, Debug, PartialEq, Eq)]
enum CliSubcommand {
    /// add a new client
    AddClient(Client),
    /// remove an existing client
    RemoveClient { id: ClientHandle },
    /// activate a client
    Activate { id: ClientHandle },
    /// deactivate a client
    Deactivate { id: ClientHandle },
    /// list configured clients
    List,
    /// change hostname
    SetHost {
        id: ClientHandle,
        host: Option<String>,
    },
    /// change port
    SetPort { id: ClientHandle, port: u16 },
    /// set position
    SetPosition { id: ClientHandle, pos: Position },
    /// set ips
    SetIps { id: ClientHandle, ips: Vec<IpAddr> },
    /// re-enable capture
    EnableCapture,
    /// re-enable emulation
    EnableEmulation,
    /// authorize a public key
    AuthorizeKey {
        description: String,
        sha256_fingerprint: String,
    },
    /// deauthorize a public key
    RemoveAuthorizedKey { sha256_fingerprint: String },
    /// save configuration to file
    SaveConfig,
    /// send one or more files to every connected peer
    SendFiles {
        /// paths of the files to send
        #[arg(required = true)]
        paths: Vec<PathBuf>,
    },
    /// manage the shared clipboard shelf
    #[command(subcommand)]
    Shelf(ShelfCommand),
}

#[derive(Clone, Subcommand, Debug, PartialEq, Eq)]
enum ShelfCommand {
    /// push the current clipboard contents onto the shelf (and to peers)
    Push,
    /// list the current shelf entries
    List,
    /// place a shelf entry onto the local clipboard
    Apply { id: u64 },
    /// remove a shelf entry
    Remove { id: u64 },
    /// pin a shelf entry so it survives capacity eviction
    Pin { id: u64 },
    /// unpin a shelf entry
    Unpin { id: u64 },
    /// remove all non-pinned shelf entries
    Clear,
}

pub async fn run(args: CliArgs) -> Result<(), CliError> {
    execute(args.command).await?;
    Ok(())
}

async fn execute(cmd: CliSubcommand) -> Result<(), CliError> {
    let (mut rx, mut tx) = connect_async(Some(Duration::from_millis(500))).await?;
    match cmd {
        CliSubcommand::AddClient(Client {
            hostname,
            port,
            ips,
            enter_hook,
        }) => {
            tx.request(FrontendRequest::Create).await?;
            while let Some(e) = rx.next().await {
                if let FrontendEvent::Created(handle, _, _) = e? {
                    if let Some(hostname) = hostname {
                        tx.request(FrontendRequest::UpdateHostname(handle, Some(hostname)))
                            .await?;
                    }
                    if let Some(port) = port {
                        tx.request(FrontendRequest::UpdatePort(handle, port))
                            .await?;
                    }
                    if let Some(ips) = ips {
                        tx.request(FrontendRequest::UpdateFixIps(handle, ips))
                            .await?;
                    }
                    if let Some(enter_hook) = enter_hook {
                        tx.request(FrontendRequest::UpdateEnterHook(handle, Some(enter_hook)))
                            .await?;
                    }
                    break;
                }
            }
        }
        CliSubcommand::RemoveClient { id } => tx.request(FrontendRequest::Delete(id)).await?,
        CliSubcommand::Activate { id } => tx.request(FrontendRequest::Activate(id, true)).await?,
        CliSubcommand::Deactivate { id } => {
            tx.request(FrontendRequest::Activate(id, false)).await?
        }
        CliSubcommand::List => {
            tx.request(FrontendRequest::Enumerate()).await?;
            while let Some(e) = rx.next().await {
                if let FrontendEvent::Enumerate(clients) = e? {
                    for (handle, config, state) in clients {
                        let host = config.hostname.unwrap_or("unknown".to_owned());
                        let port = config.port;
                        let pos = config.pos;
                        let active = state.active;
                        let ips = state.ips;
                        println!(
                            "id {handle}: {host}:{port} ({pos}) active: {active}, ips: {ips:?}"
                        );
                    }
                    break;
                }
            }
        }
        CliSubcommand::SetHost { id, host } => {
            tx.request(FrontendRequest::UpdateHostname(id, host))
                .await?
        }
        CliSubcommand::SetPort { id, port } => {
            tx.request(FrontendRequest::UpdatePort(id, port)).await?
        }
        CliSubcommand::SetPosition { id, pos } => {
            tx.request(FrontendRequest::UpdatePosition(id, pos)).await?
        }
        CliSubcommand::SetIps { id, ips } => {
            tx.request(FrontendRequest::UpdateFixIps(id, ips)).await?
        }
        CliSubcommand::EnableCapture => tx.request(FrontendRequest::EnableCapture).await?,
        CliSubcommand::EnableEmulation => tx.request(FrontendRequest::EnableEmulation).await?,
        CliSubcommand::AuthorizeKey {
            description,
            sha256_fingerprint,
        } => {
            tx.request(FrontendRequest::AuthorizeKey(
                description,
                sha256_fingerprint,
            ))
            .await?
        }
        CliSubcommand::RemoveAuthorizedKey { sha256_fingerprint } => {
            tx.request(FrontendRequest::RemoveAuthorizedKey(sha256_fingerprint))
                .await?
        }
        CliSubcommand::SaveConfig => tx.request(FrontendRequest::SaveConfiguration).await?,
        CliSubcommand::SendFiles { paths } => {
            // resolve to absolute paths so the daemon reads them regardless of
            // its working directory. Fail fast on a path that doesn't resolve
            // (typo / missing file) instead of silently sending the unresolved
            // path and having it quietly skipped daemon-side.
            let paths = paths
                .into_iter()
                .map(|p| {
                    std::fs::canonicalize(&p)
                        .map_err(|source| CliError::InvalidPath { path: p, source })
                })
                .collect::<Result<Vec<_>, _>>()?;
            tx.request(FrontendRequest::SendFiles(paths)).await?
        }
        CliSubcommand::Shelf(sub) => match sub {
            ShelfCommand::Push => tx.request(FrontendRequest::ShelfPush).await?,
            ShelfCommand::Apply { id } => tx.request(FrontendRequest::ShelfApply(id)).await?,
            ShelfCommand::Remove { id } => tx.request(FrontendRequest::ShelfRemove(id)).await?,
            ShelfCommand::Pin { id } => tx.request(FrontendRequest::ShelfPin(id, true)).await?,
            ShelfCommand::Unpin { id } => tx.request(FrontendRequest::ShelfPin(id, false)).await?,
            ShelfCommand::Clear => tx.request(FrontendRequest::ShelfClear).await?,
            ShelfCommand::List => {
                // the daemon emits the current shelf as part of its on-connect
                // welcome sync, so just read until that snapshot arrives.
                while let Some(e) = rx.next().await {
                    if let FrontendEvent::ShelfUpdated(items) = e? {
                        if items.is_empty() {
                            println!("shelf is empty");
                        }
                        for item in items {
                            let pin = if item.pinned { " [pinned]" } else { "" };
                            println!("id {}: ({}){pin} {}", item.id, item.kind, item.preview);
                        }
                        break;
                    }
                }
            }
        },
    }
    Ok(())
}
