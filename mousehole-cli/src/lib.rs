//! The `mousehole cli` command: controls a running daemon from a terminal, and helps to open the
//! firewall.

use std::{path::PathBuf, time::Duration};
use thiserror::Error;

use mousehole_ipc::{
    ClientConfig, ClientHandle, ClientState, ConnectionError, FrontendEvent, FrontendRequest,
    IpcError,
};

mod args;
mod daemon;
mod doctor;

pub use args::CliArgs;
use args::{AcceptFilesCommand, CliSubcommand, Client, DaemonCommand, ShelfCommand};
use daemon::Daemon;

/// How long to wait for files to be sent. The daemon continues after that, so this only limits
/// how long a large or stalled transfer keeps the terminal busy.
const SEND_TIMEOUT: Duration = Duration::from_secs(60);

#[derive(Debug, Error)]
pub enum CliError {
    #[error(
        "could not reach the Mousehole service ({0}). Start Mousehole, or run `mousehole daemon`"
    )]
    ServiceNotRunning(#[from] ConnectionError),
    #[error("error communicating with the Mousehole service: {0}")]
    Ipc(#[from] IpcError),
    #[error("the Mousehole service did not answer")]
    NoResponse,
    #[error("there is no client with id {0}. `mousehole cli list` shows all clients")]
    NoSuchClient(ClientHandle),
    #[error("there is no entry with id {0} on the shelf. `mousehole cli shelf list` shows all")]
    NoSuchShelfItem(u64),
    #[error(
        "no files with batch {batch} from {fingerprint} are waiting. They are deleted if nobody \
         accepts them in time. `mousehole cli accept-files list` shows all"
    )]
    NoSuchFileOffer { fingerprint: String, batch: u64 },
    #[error(
        "that is the fingerprint of this computer. Enter the one that \
         `mousehole cli fingerprint` shows on the other computer"
    )]
    OwnFingerprint,
    #[error("no computer with the fingerprint {0} is authorized")]
    NotAuthorized(String),
    #[error("cannot send `{path}`: {source}")]
    InvalidPath {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("send failed: {0}")]
    SendFailed(String),
}

pub async fn run(args: CliArgs) -> Result<(), CliError> {
    match args.command {
        CliSubcommand::Daemon(command) => execute(command).await,
        CliSubcommand::Doctor { apply, port } => {
            doctor::run(apply, port);
            Ok(())
        }
    }
}

async fn execute(command: DaemonCommand) -> Result<(), CliError> {
    let mut daemon = Daemon::connect().await?;
    let request = match command {
        DaemonCommand::List => return list_clients(&mut daemon).await,
        DaemonCommand::AddClient(client) => return add_client(&mut daemon, client).await,
        DaemonCommand::RemoveClient { id } => {
            FrontendRequest::Delete(daemon.existing_client(id).await?)
        }
        DaemonCommand::Activate { id } => {
            FrontendRequest::Activate(daemon.existing_client(id).await?, true)
        }
        DaemonCommand::Deactivate { id } => {
            FrontendRequest::Activate(daemon.existing_client(id).await?, false)
        }
        DaemonCommand::SetHost { id, host } => {
            FrontendRequest::UpdateHostname(daemon.existing_client(id).await?, host)
        }
        DaemonCommand::SetPort { id, port } => {
            FrontendRequest::UpdatePort(daemon.existing_client(id).await?, port)
        }
        DaemonCommand::SetPosition { id, pos } => {
            FrontendRequest::UpdatePosition(daemon.existing_client(id).await?, pos)
        }
        DaemonCommand::SetPointerSpeed { percent, id } => {
            let client = match id {
                Some(id) => Some(daemon.existing_client(id).await?),
                None => None,
            };
            FrontendRequest::SetPointerSpeed(client, percent)
        }
        DaemonCommand::SetShortcuts {
            scheme,
            shared_desk_map,
        } => {
            // The other settings stay as they are.
            let mut settings = daemon
                .reply(|event| match event {
                    FrontendEvent::Shortcuts(settings) => Some(settings),
                    _ => None,
                })
                .await?;
            if let Some(scheme) = scheme {
                settings.choose_scheme(scheme.into());
            }
            settings.shared_desk_map = shared_desk_map.unwrap_or(settings.shared_desk_map);
            FrontendRequest::SetShortcuts(settings)
        }
        DaemonCommand::SetKeyboard {
            from,
            modifiers,
            system_shortcuts,
        } => {
            // The other settings stay as they are.
            let mut settings = daemon
                .reply(|event| match event {
                    FrontendEvent::Keyboard(settings) => Some(settings),
                    _ => None,
                })
                .await?;
            let mac = from.map_or(cfg!(target_os = "macos"), |f| f == args::KeyboardKind::Mac);
            let direction = settings.from_keyboard_mut(mac);
            direction.modifiers = modifiers.map_or(direction.modifiers, Into::into);
            direction.system_shortcuts = system_shortcuts.unwrap_or(direction.system_shortcuts);
            FrontendRequest::SetKeyboard(settings)
        }
        DaemonCommand::SetIps { id, ips } => {
            FrontendRequest::UpdateFixIps(daemon.existing_client(id).await?, ips)
        }
        DaemonCommand::EnableCapture => FrontendRequest::EnableCapture,
        DaemonCommand::EnableEmulation => FrontendRequest::EnableEmulation,
        DaemonCommand::Fingerprint => {
            println!("{}", daemon.own_fingerprint().await?);
            return Ok(());
        }
        DaemonCommand::AuthorizeKey {
            description,
            sha256_fingerprint,
        } => {
            if sha256_fingerprint == daemon.own_fingerprint().await? {
                return Err(CliError::OwnFingerprint);
            }
            FrontendRequest::AuthorizeKey(description, sha256_fingerprint)
        }
        DaemonCommand::RemoveAuthorizedKey { sha256_fingerprint } => {
            // part of the state the daemon sends on every new connection
            let authorized = daemon
                .reply(|event| match event {
                    FrontendEvent::AuthorizedUpdated(keys) => Some(keys),
                    _ => None,
                })
                .await?;
            if !authorized.contains_key(&sha256_fingerprint) {
                return Err(CliError::NotAuthorized(sha256_fingerprint));
            }
            FrontendRequest::RemoveAuthorizedKey(sha256_fingerprint)
        }
        DaemonCommand::SaveConfig => FrontendRequest::SaveConfiguration,
        DaemonCommand::SendFiles { paths } => {
            let request = FrontendRequest::SendFiles(absolute_paths(paths)?);
            return send_files(&mut daemon, request).await;
        }
        DaemonCommand::SendClipboardFiles { to } => {
            let request = match to {
                Some(id) => {
                    FrontendRequest::SendClipboardFilesTo(daemon.existing_client(id).await?)
                }
                None => FrontendRequest::SendClipboardFiles,
            };
            return send_files(&mut daemon, request).await;
        }
        DaemonCommand::Suspend => FrontendRequest::SetSwitchingEnabled(false),
        DaemonCommand::Resume => FrontendRequest::SetSwitchingEnabled(true),
        DaemonCommand::LockAll => FrontendRequest::LockAll,
        DaemonCommand::ClipboardSync { mode } => {
            FrontendRequest::SetClipboardAutoSync(mode.is_auto())
        }
        DaemonCommand::SyncClipboard => FrontendRequest::SyncClipboard,
        DaemonCommand::Shelf(command) => match command {
            ShelfCommand::List => return list_shelf(&mut daemon).await,
            ShelfCommand::Push => FrontendRequest::ShelfPush,
            ShelfCommand::Apply { id } => {
                FrontendRequest::ShelfApply(daemon.existing_shelf_item(id).await?)
            }
            ShelfCommand::Remove { id } => {
                FrontendRequest::ShelfRemove(daemon.existing_shelf_item(id).await?)
            }
            ShelfCommand::Pin { id } => {
                FrontendRequest::ShelfPin(daemon.existing_shelf_item(id).await?, true)
            }
            ShelfCommand::Unpin { id } => {
                FrontendRequest::ShelfPin(daemon.existing_shelf_item(id).await?, false)
            }
            ShelfCommand::Clear => FrontendRequest::ShelfClear,
        },
        DaemonCommand::AcceptFiles(command) => match command {
            AcceptFilesCommand::List => return list_file_offers(&mut daemon).await,
            AcceptFilesCommand::Accept { fingerprint, batch } => {
                answer_file_offer(&mut daemon, fingerprint, batch, true).await?
            }
            AcceptFilesCommand::Decline { fingerprint, batch } => {
                answer_file_offer(&mut daemon, fingerprint, batch, false).await?
            }
        },
    };
    daemon.send(request).await?;
    daemon.finish().await
}

async fn list_clients(daemon: &mut Daemon) -> Result<(), CliError> {
    let clients = daemon.clients().await?;
    if clients.is_empty() {
        println!("no clients, add one with `mousehole cli add-client`");
    }
    for (id, config, state) in &clients {
        println!("{}", describe_client(*id, config, state));
    }
    Ok(())
}

fn describe_client(id: ClientHandle, config: &ClientConfig, state: &ClientState) -> String {
    let host = config.hostname.as_deref().unwrap_or("unknown");
    let (port, pos) = (config.port, config.slot.name());
    let active = if state.active { "active" } else { "inactive" };
    let connected = if state.data_connected {
        "connected"
    } else {
        "not connected"
    };
    let mut ips: Vec<_> = state.ips.iter().collect();
    ips.sort();
    let ips: Vec<_> = ips.iter().map(ToString::to_string).collect();
    let ips = if ips.is_empty() {
        "none".to_string()
    } else {
        ips.join(", ")
    };
    let speed = config.pointer_speed;
    format!(
        "id {id}: {host}:{port} ({pos}), {active}, {connected}, pointer speed: {speed}%, \
         addresses: {ips}"
    )
}

async fn add_client(daemon: &mut Daemon, client: Client) -> Result<(), CliError> {
    daemon.send(FrontendRequest::Create).await?;
    let id = daemon
        .reply(|event| match event {
            FrontendEvent::Created(id, _, _) => Some(id),
            _ => None,
        })
        .await?;
    let settings = [
        client
            .hostname
            .map(|host| FrontendRequest::UpdateHostname(id, Some(host))),
        client
            .port
            .map(|port| FrontendRequest::UpdatePort(id, port)),
        client.ips.map(|ips| FrontendRequest::UpdateFixIps(id, ips)),
        client
            .enter_hook
            .map(|cmd| FrontendRequest::UpdateEnterHook(id, Some(cmd))),
        client
            .leave_hook
            .map(|cmd| FrontendRequest::UpdateLeaveHook(id, Some(cmd))),
    ];
    for request in settings.into_iter().flatten() {
        daemon.send(request).await?;
    }
    daemon.finish().await?;
    println!("added client {id}");
    Ok(())
}

async fn list_shelf(daemon: &mut Daemon) -> Result<(), CliError> {
    let items = daemon.shelf().await?;
    if items.is_empty() {
        println!("the shelf is empty");
    }
    for item in items {
        let pin = if item.pinned { " [pinned]" } else { "" };
        println!("id {}: ({}){pin} {}", item.id, item.kind, item.preview);
    }
    Ok(())
}

async fn list_file_offers(daemon: &mut Daemon) -> Result<(), CliError> {
    let offers = daemon.file_offers().await?;
    if offers.is_empty() {
        println!("no files are waiting to be accepted");
    }
    for offer in offers {
        println!(
            "batch {} from {}: {} file(s), {} bytes: {}",
            offer.batch,
            offer.fingerprint,
            offer.files.len(),
            offer.total_bytes,
            offer.files.join(", "),
        );
    }
    Ok(())
}

/// The request for an answer, if the files are still waiting for one.
async fn answer_file_offer(
    daemon: &mut Daemon,
    fingerprint: String,
    batch: u64,
    accept: bool,
) -> Result<FrontendRequest, CliError> {
    let offers = daemon.file_offers().await?;
    if !offers
        .iter()
        .any(|o| o.fingerprint == fingerprint && o.batch == batch)
    {
        return Err(CliError::NoSuchFileOffer { fingerprint, batch });
    }
    Ok(FrontendRequest::RespondToFileOffer {
        fingerprint,
        batch,
        accept,
    })
}

/// Makes paths absolute, because the daemon runs in another folder. Fails if one does not exist.
fn absolute_paths(paths: Vec<PathBuf>) -> Result<Vec<PathBuf>, CliError> {
    paths
        .into_iter()
        .map(|path| {
            std::fs::canonicalize(&path).map_err(|source| CliError::InvalidPath { path, source })
        })
        .collect()
}

/// Sends files and reports the result.
async fn send_files(daemon: &mut Daemon, request: FrontendRequest) -> Result<(), CliError> {
    daemon.send(request).await?;

    // The result can arrive before the daemon confirms that it has read the request, for example
    // if no computer is connected. It does not replace that confirmation, because it may belong
    // to files that another frontend is sending at the same time.
    let mut result = None;
    daemon
        .wait_until_read(|event| {
            if result.is_none() {
                result = send_result(event);
            }
        })
        .await?;
    if result.is_none() {
        result = daemon.wait_for(SEND_TIMEOUT, send_result).await?;
    }

    match result {
        Some(Ok((count, skipped))) => {
            println!("sent {count} file(s), the other computer shows whether they arrived");
            if let Some(skipped) = skipped {
                println!("not sent: {skipped}");
            }
        }
        Some(Err(reason)) => return Err(CliError::SendFailed(reason)),
        None => println!("still sending, Mousehole continues in the background"),
    }
    Ok(())
}

/// The number of files sent and those that were left out, or why sending failed.
fn send_result(event: FrontendEvent) -> Option<Result<(usize, Option<String>), String>> {
    match event {
        FrontendEvent::FilesSent { count, skipped } => Some(Ok((count, skipped))),
        FrontendEvent::FilesSendFailed(reason) => Some(Err(reason)),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn describes_a_client() {
        let config = ClientConfig {
            hostname: Some("laptop".into()),
            ..Default::default()
        };
        let mut state = ClientState::default();
        assert_eq!(
            describe_client(0, &config, &state),
            "id 0: laptop:4242 (left), inactive, not connected, pointer speed: 100%, addresses: none"
        );
        state.active = true;
        state.data_connected = true;
        state.ips = ["10.0.0.3", "fe80::1", "10.0.0.2"]
            .map(|ip| ip.parse().unwrap())
            .into();
        assert_eq!(
            describe_client(0, &config, &state),
            "id 0: laptop:4242 (left), active, connected, pointer speed: 100%, \
             addresses: 10.0.0.2, 10.0.0.3, fe80::1"
        );
    }
}
