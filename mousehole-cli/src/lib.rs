use clap::{Args, Parser, Subcommand, ValueEnum};
use futures::StreamExt;

use std::{
    net::{IpAddr, SocketAddr, TcpStream},
    path::PathBuf,
    time::Duration,
};
use thiserror::Error;

/// First-run connectivity setup helpers. The command-generation logic
/// lives in `mousehole-ipc` so both the CLI (`doctor`) and the GTK frontend's
/// "Fix connectivity" helper source the exact same commands; re-exported here
/// so existing `firewall::` paths in this crate keep working.
pub use mousehole_ipc::firewall;

use mousehole_ipc::{
    ClientHandle, ConnectionError, FrontendEvent, FrontendRequest, IpcError, Position,
    connect_async,
};

/// Upper bound on how long the CLI waits for the daemon's delivery `Pong`. The
/// daemon echoes a `Ping` near-instantly (it does not depend on any transfer),
/// so this only protects against a hung/dead daemon, letting the CLI exit
/// instead of blocking forever.
const DAEMON_RESPONSE_TIMEOUT: Duration = Duration::from_secs(2);

/// Upper bound on how long `send-files` waits for the transfer *outcome*
/// (`FilesSent`/`FilesSendFailed`) after delivery has already been proven. The
/// transfer time is unbounded (large files / slow peers) and a peer can stall
/// mid-stream, so the wait must be bounded: on timeout the send has been
/// guaranteed-delivered to the daemon (it continues in the background), we just
/// stop blocking the CLI. Generous so ordinary transfers still report inline.
const SEND_FILES_OUTCOME_TIMEOUT: Duration = Duration::from_secs(60);

/// Produce a per-invocation nonce for the delivery `Ping`/`Pong` round-trip.
/// `Pong` is broadcast to *every* frontend, so the value only needs to be
/// unlikely to collide with another concurrently-running CLI within the same
/// brief window — wall-clock nanos mixed with the pid is more than enough (no
/// crypto-randomness dependency needed).
fn delivery_nonce() -> u64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    nanos ^ ((std::process::id() as u64) << 32)
}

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
    #[error("send failed: {0}")]
    SendFailed(String),
}

#[derive(Parser, Clone, Debug, PartialEq, Eq)]
#[command(name = "mousehole cli", about = "Mousehole CLI interface")]
pub struct CliArgs {
    #[command(subcommand)]
    command: CliSubcommand,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
enum ClipboardSyncArg {
    /// broadcast every local clipboard change to peers
    Auto,
    /// only send the clipboard on an explicit `sync-clipboard`
    Manual,
}

impl ClipboardSyncArg {
    fn is_auto(self) -> bool {
        matches!(self, ClipboardSyncArg::Auto)
    }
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
    #[arg(long)]
    leave_hook: Option<String>,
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
    /// suspend edge switching (the local edges stop capturing input)
    Suspend,
    /// resume edge switching after a `suspend`
    Resume,
    /// lock every connected machine (and the local one) at once
    LockAll,
    /// send the files currently on the OS clipboard ("copy files to send")
    SendClipboardFiles {
        /// only send to this client (default: every connected peer)
        #[arg(long)]
        to: Option<ClientHandle>,
    },
    /// set automatic vs on-demand clipboard sync to peers
    ClipboardSync {
        /// `auto` broadcasts every change; `manual` only sends on `sync-clipboard`
        mode: ClipboardSyncArg,
    },
    /// send the current clipboard contents to peers now (on-demand sync)
    SyncClipboard,
    /// manage the shared clipboard shelf
    #[command(subcommand)]
    Shelf(ShelfCommand),
    /// list / accept / decline held incoming file offers (`accept_files =
    /// "prompt"`). Lets a headless daemon-only host answer offers that would
    /// otherwise time out with no GTK frontend to prompt.
    ///
    /// `accept`/`decline` are fire-and-forget: they confirm the daemon *read*
    /// the request, not that it acted on it. Answering an offer that already
    /// expired (TTL) or was answered elsewhere is a no-op the daemon only logs;
    /// re-run `list` to confirm the current state.
    #[command(subcommand)]
    AcceptFiles(AcceptFilesCommand),
    /// check first-run connectivity prerequisites and print the firewall /
    /// `.local` setup commands for this OS. Does not require a running
    /// daemon.
    Doctor {
        /// run the host-OS firewall commands instead of only printing them
        /// (needs administrator / sudo privileges).
        #[arg(long)]
        apply: bool,
        /// the port to open rules for. Defaults to 4242; set this to match a
        /// non-default `port` in your config (doctor can't query the daemon,
        /// so it can't discover a custom port on its own).
        #[arg(long)]
        port: Option<u16>,
    },
}

#[derive(Clone, Subcommand, Debug, PartialEq, Eq)]
enum AcceptFilesCommand {
    /// list the file offers currently held awaiting a decision
    List,
    /// accept a held offer, writing its files to the received-files directory
    Accept {
        /// the sending peer's SHA-256 fingerprint (as shown by `list`)
        fingerprint: String,
        /// the offer's batch id (as shown by `list`)
        batch: u64,
    },
    /// decline a held offer, discarding it (nothing is written to disk)
    Decline {
        /// the sending peer's SHA-256 fingerprint (as shown by `list`)
        fingerprint: String,
        /// the offer's batch id (as shown by `list`)
        batch: u64,
    },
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
    // `doctor` is a setup helper: it must work *before* the daemon is reachable
    // (a blocked firewall is exactly why it isn't), so handle it without opening
    // the IPC connection that every other subcommand needs.
    if let CliSubcommand::Doctor { apply, port } = args.command {
        return run_doctor(apply, port);
    }
    execute(args.command).await?;
    Ok(())
}

/// Print the connectivity checklist for this OS: whether a daemon is
/// already listening locally, and the platform-appropriate firewall / `.local`
/// setup commands. With `apply`, also runs the host-OS firewall commands.
fn run_doctor(apply: bool, port: Option<u16>) -> Result<(), CliError> {
    let port = port.unwrap_or(firewall::DEFAULT_PORT);
    let exe = std::env::current_exe()
        .ok()
        .and_then(|p| p.to_str().map(str::to_string))
        .unwrap_or_else(|| "mousehole".to_string());

    println!("Mousehole connectivity check");
    println!("  port: {port} (TCP + UDP; the input and data planes share it)");
    match local_daemon_listening(port) {
        true => println!("  local daemon: a process is listening on 127.0.0.1:{port}"),
        false => println!(
            "  local daemon: nothing is listening on 127.0.0.1:{port} \
             (start the daemon, or it may be bound to a specific interface)"
        ),
    }

    let Some(os) = firewall::host_os() else {
        println!(
            "\nNo tailored firewall guidance for this platform; ensure inbound \
             TCP+UDP on port {port} is permitted."
        );
        return Ok(());
    };
    println!("\nDetected OS: {os}");
    let suggestions = firewall::suggestions(os, &exe, port);

    // Applying the firewall rules needs administrator rights on Windows; if we
    // aren't elevated the netsh calls fail with access-denied and print only an
    // exit code. Detect that up front and tell the user exactly how to re-run,
    // rather than emitting a wall of opaque failures.
    let apply = if apply && os == firewall::TargetOs::Windows && !windows_is_elevated() {
        println!(
            "\n--apply needs administrator rights, but this shell is not \
             elevated.\n  Right-click your terminal (or Start → type the app) \
             and choose \"Run as administrator\", then re-run:\n    {} doctor \
             --apply{}\n  Printing the commands instead so you can run them in \
             an elevated prompt:\n",
            exe,
            match port {
                p if p == firewall::DEFAULT_PORT => String::new(),
                p => format!(" --port {p}"),
            },
        );
        false
    } else {
        apply
    };

    if apply {
        println!("Applying firewall commands (skipping manual checks/probes):\n");
    } else {
        println!(
            "Run these to allow Mousehole through the firewall \
             (re-run with --apply to execute the firewall commands):\n"
        );
    }

    for s in &suggestions {
        let admin = if s.needs_admin { " [needs admin]" } else { "" };
        println!("  # {}{admin}", s.description);
        println!("  {}\n", s.shell());
        if apply && s.needs_admin {
            apply_command(s);
        }
    }
    Ok(())
}

/// Whether the current process has the privileges needed to modify firewall
/// rules. Only Windows needs a runtime check (the macOS/Linux commands wrap
/// themselves in `sudo`, which prompts as needed); everywhere else this is
/// trivially true. On Windows we probe with `net session`, which succeeds only
/// from an elevated context — a dependency-free elevation test.
fn windows_is_elevated() -> bool {
    if !cfg!(target_os = "windows") {
        return true;
    }
    match std::process::Command::new("net").arg("session").output() {
        Ok(out) => out.status.success(),
        // if we can't even spawn the probe, assume elevated and let the real
        // command surface any failure rather than blocking on a false negative.
        Err(_) => true,
    }
}

/// Best-effort check for a daemon already accepting connections on the loopback
/// data/input port, so `doctor` can tell the user whether the service is up.
fn local_daemon_listening(port: u16) -> bool {
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    TcpStream::connect_timeout(&addr, Duration::from_millis(300)).is_ok()
}

/// Execute a single firewall [`Suggestion`] on the host OS, reporting the
/// outcome. Failures are printed rather than returned so one failing command
/// (e.g. a rule that already exists) doesn't abort the rest.
fn apply_command(s: &firewall::Suggestion) {
    let Some((program, rest)) = s.command.split_first() else {
        return;
    };
    match std::process::Command::new(program).args(rest).status() {
        Ok(status) if status.success() => println!("  -> ok\n"),
        Ok(status) => println!("  -> command exited with {status}\n"),
        Err(e) => println!("  -> could not run ({e}); run it manually\n"),
    }
}

async fn execute(cmd: CliSubcommand) -> Result<(), CliError> {
    let (mut rx, mut tx) = connect_async(Some(Duration::from_millis(500))).await?;
    match cmd {
        CliSubcommand::AddClient(Client {
            hostname,
            port,
            ips,
            enter_hook,
            leave_hook,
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
                    if let Some(leave_hook) = leave_hook {
                        tx.request(FrontendRequest::UpdateLeaveHook(handle, Some(leave_hook)))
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
            // `list` is read-only: it just needs *a* current snapshot, which
            // the first `Enumerate` (the daemon's on-connect welcome sync, or
            // the reply to the request above) provides. There's no state change
            // to guarantee delivery of, so skip the trailing `ensure_delivered`.
            return Ok(());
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
            tx.request(FrontendRequest::SendFiles(paths)).await?;
            return await_send_outcome(&mut rx, &mut tx).await;
        }
        CliSubcommand::Suspend => {
            tx.request(FrontendRequest::SetSwitchingEnabled(false))
                .await?
        }
        CliSubcommand::Resume => {
            tx.request(FrontendRequest::SetSwitchingEnabled(true))
                .await?
        }
        CliSubcommand::LockAll => tx.request(FrontendRequest::LockAll).await?,
        CliSubcommand::SendClipboardFiles { to } => {
            // the daemon reads the clipboard (it owns the session's clipboard
            // helpers), so the CLI just triggers it.
            let request = match to {
                Some(handle) => FrontendRequest::SendClipboardFilesTo(handle),
                None => FrontendRequest::SendClipboardFiles,
            };
            tx.request(request).await?;
            // Report the outcome like `send-files`: the daemon reads the
            // clipboard asynchronously and emits `FilesSent`/`FilesSendFailed`
            // (an empty/unsupported clipboard is reported as the latter). Fall
            // through to plain `ensure_delivered` would prove only that the
            // request was read, so an empty clipboard / dead peer / success
            // would all look like a silent exit.
            return await_send_outcome(&mut rx, &mut tx).await;
        }
        CliSubcommand::ClipboardSync { mode } => {
            tx.request(FrontendRequest::SetClipboardAutoSync(mode.is_auto()))
                .await?
        }
        CliSubcommand::SyncClipboard => tx.request(FrontendRequest::SyncClipboard).await?,
        CliSubcommand::Shelf(sub) => match sub {
            ShelfCommand::Push => tx.request(FrontendRequest::ShelfPush).await?,
            ShelfCommand::Apply { id } => tx.request(FrontendRequest::ShelfApply(id)).await?,
            ShelfCommand::Remove { id } => tx.request(FrontendRequest::ShelfRemove(id)).await?,
            ShelfCommand::Pin { id } => tx.request(FrontendRequest::ShelfPin(id, true)).await?,
            ShelfCommand::Unpin { id } => tx.request(FrontendRequest::ShelfPin(id, false)).await?,
            ShelfCommand::Clear => tx.request(FrontendRequest::ShelfClear).await?,
            ShelfCommand::List => {
                // the daemon emits the current shelf as part of its on-connect
                // welcome sync, so just read until that snapshot arrives. Like
                // `Enumerate`, this already waits on a daemon reply, so there's
                // no fire-and-forget request to guarantee — skip `ensure_delivered`.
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
                return Ok(());
            }
        },
        CliSubcommand::AcceptFiles(sub) => match sub {
            AcceptFilesCommand::List => {
                tx.request(FrontendRequest::ListFileOffers).await?;
                return list_file_offers(&mut rx).await;
            }
            AcceptFilesCommand::Accept { fingerprint, batch } => {
                tx.request(FrontendRequest::RespondToFileOffer {
                    fingerprint,
                    batch,
                    accept: true,
                })
                .await?
            }
            AcceptFilesCommand::Decline { fingerprint, batch } => {
                tx.request(FrontendRequest::RespondToFileOffer {
                    fingerprint,
                    batch,
                    accept: false,
                })
                .await?
            }
        },
        // `doctor` never reaches here: `run` intercepts it before we open the
        // IPC connection, since its whole purpose is to work when the daemon
        // isn't reachable.
        CliSubcommand::Doctor { .. } => {
            unreachable!("doctor is handled in run() before connecting to the daemon")
        }
    }
    // Ensure the daemon has consumed our request before we exit and tear down
    // the IPC socket. Requests are fire-and-forget writes; on Windows the IPC is
    // a TCP loopback connection and closing it immediately after the write can
    // discard bytes the daemon has not read yet, so the request is silently
    // dropped.
    ensure_delivered(&mut rx, &mut tx).await?;
    Ok(())
}

/// Prove the daemon has read every request issued on this connection so far,
/// so the CLI doesn't exit (tearing down the IPC socket) before its fire-and-
/// forget request is read — on Windows the IPC is a TCP loopback and closing it
/// with unread bytes pending silently drops them.
///
/// The proof is a correlation-id round-trip: we send `Ping(nonce)` and wait for
/// the matching `Pong(nonce)`. Because the daemon reads this connection's stream
/// strictly in order, observing *our* `Pong` guarantees the earlier request was
/// already read. This is robust to the broadcast event model — events (incl.
/// `Pong`) are delivered to every frontend, but a foreign `Pong` carries a
/// different nonce and is ignored, so an unrelated GTK/CLI/internal event can no
/// longer be miscredited as our delivery (the flaw of the old `Enumerate`
/// counter). The timeout only guards against a hung/dead daemon.
async fn ensure_delivered(
    rx: &mut mousehole_ipc::AsyncFrontendEventReader,
    tx: &mut mousehole_ipc::AsyncFrontendRequestWriter,
) -> Result<(), CliError> {
    let nonce = delivery_nonce();
    tx.request(FrontendRequest::Ping(nonce)).await?;
    match tokio::time::timeout(DAEMON_RESPONSE_TIMEOUT, await_pong(rx, nonce)).await {
        Ok(res) => res,
        Err(_) => {
            // No Pong within the window means the daemon is hung or far older
            // than this CLI. The request was still written (and is buffered by a
            // Unix socket), so we proceed rather than fail the mutating one-shot,
            // but surface it at warn so a genuinely dead daemon isn't silent.
            log::warn!(
                "daemon did not acknowledge the request within {DAEMON_RESPONSE_TIMEOUT:?}; \
                 proceeding (it may not have been processed)"
            );
            Ok(())
        }
    }
}

/// Read events until our own `Pong(nonce)` is seen (ignoring all others) or the
/// connection ends. Returns `Ok(())` either way — the caller bounds the wait.
async fn await_pong(
    rx: &mut mousehole_ipc::AsyncFrontendEventReader,
    nonce: u64,
) -> Result<(), CliError> {
    while let Some(e) = rx.next().await {
        if matches!(e?, FrontendEvent::Pong(n) if n == nonce) {
            return Ok(());
        }
    }
    Ok(())
}

/// Print the daemon's snapshot of held file offers (the reply to a prior
/// `ListFileOffers` request). We simply read until the `FileOffers` snapshot
/// arrives, like `shelf list` waits for `ShelfUpdated`: unlike a mutating
/// one-shot there is no fire-and-forget delivery to prove — the reply *is* what
/// we're waiting for. A `Ping`/`Pong` probe can't be used here because
/// `ListFileOffers` round-trips through the async share-manager task while
/// `Pong` is echoed synchronously, so the `Pong` would race ahead of the
/// snapshot. The timeout only guards against a hung / too-old daemon that never
/// answers.
async fn list_file_offers(
    rx: &mut mousehole_ipc::AsyncFrontendEventReader,
) -> Result<(), CliError> {
    let offers = match tokio::time::timeout(DAEMON_RESPONSE_TIMEOUT, async {
        while let Some(e) = rx.next().await {
            if let FrontendEvent::FileOffers(o) = e? {
                return Ok::<_, CliError>(Some(o));
            }
        }
        Ok(None)
    })
    .await
    {
        // propagate a real IPC failure rather than misreporting it as an old
        // daemon below; a plain timeout just yields `None`.
        Ok(res) => res?,
        Err(_) => None,
    };

    match offers {
        None => {
            // No snapshot before the daemon acknowledged: it is an older build
            // without `ListFileOffers`, or it never answered. Distinguish so the
            // user isn't misled into thinking there are simply no offers.
            log::warn!(
                "daemon did not return a file-offer snapshot (older daemon, or no response); \
                 no offers listed"
            );
        }
        Some(offers) if offers.is_empty() => println!("no pending file offers"),
        Some(offers) => {
            for o in offers {
                println!(
                    "batch {} from {}: {} file(s), {} bytes: {}",
                    o.batch,
                    o.fingerprint,
                    o.files.len(),
                    o.total_bytes,
                    o.files.join(", "),
                );
            }
        }
    }
    Ok(())
}

/// Block on a `send-files` until (a) the daemon has provably read the send
/// request and (b) — best effort — the transfer outcome is known.
///
/// Delivery (a) is the hard guarantee and is proven *only* by our own
/// `Pong(nonce)`; we never treat a `FilesSent`/`FilesSendFailed` as delivery,
/// since those broadcast events carry no correlation id and could belong to a
/// concurrent send from another frontend. Once delivery is proven the transfer
/// runs daemon-side independent of this CLI, so we then wait — bounded by
/// [`SEND_FILES_OUTCOME_TIMEOUT`], because the transfer time is unbounded and a
/// peer can stall mid-stream — to report the outcome inline. On timeout the
/// send is *not* a failure (it was delivered and continues in the background).
///
/// Cross-talk caveat: the reported outcome can, under multiple concurrent
/// frontends, reflect another frontend's send (no per-send id on the outcome
/// events yet — a follow-up). This never affects the delivery guarantee.
async fn await_send_outcome(
    rx: &mut mousehole_ipc::AsyncFrontendEventReader,
    tx: &mut mousehole_ipc::AsyncFrontendRequestWriter,
) -> Result<(), CliError> {
    let nonce = delivery_nonce();
    tx.request(FrontendRequest::Ping(nonce)).await?;
    // Phase 1: prove *our* SendFiles request was read (bounded). Delivery is
    // proven *only* by our own `Pong(nonce)` — a transfer outcome
    // (`FilesSent`/`FilesSendFailed`) is a broadcast with no correlation id, so
    // it may belong to a concurrent frontend's send and does NOT prove our
    // request was read. An outcome for our own send can, however, race ahead of
    // the `Pong` (a no-peer send fails immediately and the daemon's `select!`
    // may broadcast `FilesSendFailed` before it reads the Ping), so we remember
    // the first outcome we see but keep draining until the `Pong` arrives —
    // never exiting (and tearing down the socket) while our SendFiles might
    // still be unread on the wire (the Windows data-loss bug).
    let mut outcome: Option<Result<usize, String>> = None;
    let proven = tokio::time::timeout(DAEMON_RESPONSE_TIMEOUT, async {
        while let Some(e) = rx.next().await {
            match e? {
                FrontendEvent::Pong(n) if n == nonce => return Ok::<bool, CliError>(true),
                FrontendEvent::FilesSent { count } => {
                    outcome.get_or_insert(Ok(count));
                }
                FrontendEvent::FilesSendFailed(reason) => {
                    outcome.get_or_insert(Err(reason));
                }
                _ => {}
            }
        }
        // connection ended before our Pong
        Ok(false)
    })
    .await;
    match proven {
        Ok(Ok(true)) => {}
        Ok(Ok(false)) => {
            return Err(CliError::SendFailed(
                "daemon closed the connection before acknowledging the send".into(),
            ));
        }
        Ok(Err(e)) => return Err(e),
        Err(_) => {
            // No `Pong` within the window: our request was not provably read,
            // even if we observed a (possibly foreign) transfer outcome. Report
            // failure rather than falsely claiming delivery.
            return Err(CliError::SendFailed(
                "daemon did not acknowledge the send request".into(),
            ));
        }
    }
    // Phase 2: delivery proven. Report an outcome that already arrived alongside
    // the `Pong`; otherwise wait (bounded) for the transfer to finish.
    let outcome = match outcome {
        Some(o) => Some(o),
        None => wait_for_send_outcome(rx).await?,
    };
    match outcome {
        Some(Ok(count)) => {
            println!("sent {count} file(s)");
            Ok(())
        }
        Some(Err(reason)) => Err(CliError::SendFailed(reason)),
        None => {
            // delivery proven but no outcome inside the window (large/slow/stalled
            // transfer or the connection ended) — the daemon still owns the send,
            // so it continues in the background; this is not a failure.
            println!("send accepted; transfer continues in the background");
            Ok(())
        }
    }
}

/// Wait (bounded by [`SEND_FILES_OUTCOME_TIMEOUT`]) for the transfer outcome
/// after delivery has already been proven. `None` means no outcome arrived in
/// the window (timeout or the connection ended) — the send continues in the
/// background daemon-side, so the caller treats it as accepted, not failed.
async fn wait_for_send_outcome(
    rx: &mut mousehole_ipc::AsyncFrontendEventReader,
) -> Result<Option<Result<usize, String>>, CliError> {
    let outcome = async {
        while let Some(e) = rx.next().await {
            match e? {
                FrontendEvent::FilesSent { count } => return Ok::<_, CliError>(Some(Ok(count))),
                FrontendEvent::FilesSendFailed(reason) => return Ok(Some(Err(reason))),
                _ => {}
            }
        }
        Ok(None)
    };
    match tokio::time::timeout(SEND_FILES_OUTCOME_TIMEOUT, outcome).await {
        Ok(res) => res,
        Err(_) => Ok(None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    fn parse(args: &[&str]) -> CliSubcommand {
        CliArgs::try_parse_from(args).unwrap().command
    }

    #[test]
    fn parses_accept_files_list() {
        assert_eq!(
            parse(&["mousehole-cli", "accept-files", "list"]),
            CliSubcommand::AcceptFiles(AcceptFilesCommand::List)
        );
    }

    #[test]
    fn parses_accept_files_accept_and_decline() {
        assert_eq!(
            parse(&["mousehole-cli", "accept-files", "accept", "ab:cd", "7"]),
            CliSubcommand::AcceptFiles(AcceptFilesCommand::Accept {
                fingerprint: "ab:cd".into(),
                batch: 7,
            })
        );
        assert_eq!(
            parse(&["mousehole-cli", "accept-files", "decline", "ab:cd", "9"]),
            CliSubcommand::AcceptFiles(AcceptFilesCommand::Decline {
                fingerprint: "ab:cd".into(),
                batch: 9,
            })
        );
    }

    #[test]
    fn accept_files_requires_fingerprint_and_batch() {
        // missing the batch id must be a parse error, not a silent default
        assert!(
            CliArgs::try_parse_from(["mousehole-cli", "accept-files", "accept", "ab:cd"]).is_err()
        );
    }
}
