//! Privileged, single-owner Airdrop-compatible protocol service for the Omarchy widget, GPUI, and CLI.
use crate::airdrop;
pub use crate::ipc::{
    ActiveTransfer, DaemonSnapshot, PeerSummary, PendingTransfer, RadioState, ReceiveMode, Reply,
    Request, TransferDirection, WindowState,
};
use anyhow::{Context, Result};
use std::{
    future::Future,
    path::{Path, PathBuf},
    pin::Pin,
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::{UnixListener, UnixStream},
    sync::{mpsc, watch, Mutex},
};

/// How long `start_radio` waits for awdlctl to report the radio ready.
const RADIO_READY_TIMEOUT: Duration = Duration::from_secs(10);
/// How long `discover` waits for the peer browse before giving up on it. `browse`
/// can spend up to 8s mDNS + 5s `own_link_local` probe + 8s initial `/Discover`
/// probe + 8s firmware polling + 8s `awdlctl events` + 8s fallback `/Discover`
/// probe (~45.5s worst case), so 52s covers the full chain with slack.
const BROWSE_TIMEOUT: Duration = Duration::from_secs(52);
/// Grace period after SIGTERM before SIGKILL when stopping `awdlctl`.
const RADIO_STOP_GRACE: Duration = Duration::from_secs(1);
/// Maximum window `awdlctl discoverable --seconds` accepts per lease.
const MAX_RADIO_WINDOW_SECONDS: u64 = 3600;

const SOCKET: &str = "/run/ac-dc/control.sock";
const ROOT_IDENTITY: &str = "/var/lib/ac-dc/airdrop";

fn default_directory() -> PathBuf {
    if let Some(dl) = std::env::var_os("XDG_DOWNLOAD_DIR").filter(|v| !v.is_empty()) {
        return PathBuf::from(dl).join("Adhoc");
    }
    std::env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/tmp"))
        .join("Downloads/Adhoc")
}

fn default_identity() -> PathBuf {
    #[cfg(unix)]
    if unsafe { libc::geteuid() } == 0 {
        return PathBuf::from(ROOT_IDENTITY);
    }
    let data_home = std::env::var_os("XDG_DATA_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            std::env::var_os("HOME")
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from("/tmp"))
                .join(".local/share")
        });
    data_home.join("ac-dc/airdrop")
}

type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

pub trait RadioHandle: Send + Sync {
    fn renew(&mut self) -> BoxFuture<'_, Result<()>>;
    fn stop(&mut self) -> BoxFuture<'_, ()>;
}

pub trait ServiceOps: Send + Sync {
    fn start_radio(&self, seconds: u64) -> BoxFuture<'_, Result<Box<dyn RadioHandle>>>;
    /// Broadcast the AirDrop wake beacon for `seconds`; a sleeping iPhone keeps
    /// AWDL down until it sees one.
    fn wake(&self, _seconds: u64) -> BoxFuture<'_, ()> {
        Box::pin(async {})
    }
    fn run_airdrop(&self, cfg: airdrop::Config) -> BoxFuture<'_, Result<()>>;
    fn browse_peers<'a>(
        &'a self,
        iface: &'a str,
        identity: &'a Path,
    ) -> BoxFuture<'a, Result<Vec<airdrop::peers::Peer>>>;
    #[allow(clippy::too_many_arguments)]
    fn send_transfer<'a>(
        &'a self,
        host: &'a str,
        port: u16,
        identity: &'a Path,
        name: &'a str,
        files: Vec<PathBuf>,
        links: Vec<String>,
        progress: watch::Sender<(u64, u64)>,
    ) -> BoxFuture<'a, Result<String>>;
    fn always_window_seconds(&self) -> u64 {
        MAX_RADIO_WINDOW_SECONDS
    }
}

struct ChildRadioHandle {
    child: tokio::process::Child,
}

impl RadioHandle for ChildRadioHandle {
    fn renew(&mut self) -> BoxFuture<'_, Result<()>> {
        Box::pin(async move {
            #[cfg(unix)]
            if let Some(pid) = self.child.id() {
                let rc = unsafe { libc::kill(pid as libc::pid_t, libc::SIGUSR1) };
                if rc != 0 {
                    anyhow::bail!("SIGUSR1 awdlctl: {}", std::io::Error::last_os_error());
                }
            }
            Ok(())
        })
    }

    fn stop(&mut self) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            #[cfg(unix)]
            if let Some(pid) = self.child.id() {
                unsafe {
                    libc::kill(pid as libc::pid_t, libc::SIGTERM);
                }
                if tokio::time::timeout(RADIO_STOP_GRACE, self.child.wait())
                    .await
                    .is_ok()
                {
                    return;
                }
            }
            let _ = self.child.kill().await;
            let _ = self.child.wait().await;
        })
    }
}

struct RemoteRadioHandle {
    client: crate::radio_daemon::RemoteRadioClient,
}

impl RadioHandle for RemoteRadioHandle {
    fn renew(&mut self) -> BoxFuture<'_, Result<()>> {
        Box::pin(self.client.renew())
    }
    fn stop(&mut self) -> BoxFuture<'_, ()> {
        Box::pin(self.client.stop())
    }
}

struct ProdServiceOps;

impl ServiceOps for ProdServiceOps {
    fn start_radio(&self, seconds: u64) -> BoxFuture<'_, Result<Box<dyn RadioHandle>>> {
        Box::pin(async move {
            #[cfg(unix)]
            if unsafe { libc::geteuid() } != 0 {
                let client = crate::radio_daemon::RemoteRadioClient::connect_and_start(
                    Path::new(crate::radio_daemon::DEFAULT_SOCKET),
                    seconds,
                )
                .await?;
                return Ok(Box::new(RemoteRadioHandle { client }) as Box<dyn RadioHandle>);
            }
            let mut child = tokio::process::Command::new("/usr/bin/awdlctl")
                .args(["discoverable", "--seconds", &seconds.to_string()])
                .stderr(std::process::Stdio::piped())
                .kill_on_drop(true)
                .spawn()
                .context("start AWDL radio")?;
            let deadline = tokio::time::Instant::now() + RADIO_READY_TIMEOUT;
            loop {
                if let Some(status) = child.try_wait().context("check awdlctl startup")? {
                    let mut stderr = String::new();
                    if let Some(mut pipe) = child.stderr.take() {
                        use tokio::io::AsyncReadExt;
                        let _ = pipe.read_to_string(&mut stderr).await;
                    }
                    let detail = stderr.trim();
                    anyhow::bail!(
                        "awdlctl exited while starting AWDL radio ({status}){}",
                        if detail.is_empty() {
                            String::new()
                        } else {
                            format!(": {detail}")
                        }
                    );
                }
                if crate::health::radio()
                    .await
                    .ok()
                    .is_some_and(|r| r["ready"] == true && r["interface"] == "awdl0")
                {
                    return Ok(Box::new(ChildRadioHandle { child }) as Box<dyn RadioHandle>);
                }
                if tokio::time::Instant::now() >= deadline {
                    let mut handle = ChildRadioHandle { child };
                    handle.stop().await;
                    anyhow::bail!("AWDL radio did not become ready within 10 seconds");
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        })
    }

    fn wake(&self, seconds: u64) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            if let Err(e) =
                crate::advertise::broadcast(crate::advertise::airdrop_wake(), seconds, 100).await
            {
                tracing::warn!(error=%e, "AirDrop wake broadcast failed");
            }
        })
    }

    fn run_airdrop(&self, cfg: airdrop::Config) -> BoxFuture<'_, Result<()>> {
        Box::pin(airdrop::run(cfg))
    }

    fn browse_peers<'a>(
        &'a self,
        iface: &'a str,
        identity: &'a Path,
    ) -> BoxFuture<'a, Result<Vec<airdrop::peers::Peer>>> {
        Box::pin(airdrop::peers::browse(iface, identity, 8))
    }

    fn send_transfer<'a>(
        &'a self,
        host: &'a str,
        port: u16,
        identity: &'a Path,
        name: &'a str,
        files: Vec<PathBuf>,
        links: Vec<String>,
        progress: watch::Sender<(u64, u64)>,
    ) -> BoxFuture<'a, Result<String>> {
        Box::pin(async move {
            let address = crate::discover::socket_target(host, port).await?;
            let client = airdrop::send::Client::new(address, identity)?;
            let receiver = client.discover().await?;
            client
                .transfer_with_progress(name, files, links, Some(progress))
                .await?;
            Ok(receiver)
        })
    }
}

struct Pending {
    id: u64,
    sender: String,
    items: Vec<String>,
    decision: tokio::sync::oneshot::Sender<bool>,
}

#[derive(Clone)]
struct DaemonConfig {
    default_directory: PathBuf,
    identity: PathBuf,
    auto_clipboard: bool,
}

impl Default for DaemonConfig {
    fn default() -> Self {
        Self {
            default_directory: default_directory(),
            identity: default_identity(),
            auto_clipboard: false,
        }
    }
}

struct State {
    receive_task: Option<tokio::task::JoinHandle<()>>,
    receive_cancel: Option<watch::Sender<bool>>,
    receive_run: u64,
    /// Bumped by every Stop. A receive that was admitted and is still running
    /// its off-lock precheck compares it afterwards and gives up if a Stop
    /// replied in between, so it cannot start after that Stop.
    stop_epoch: u64,
    receive_stopping: bool,
    send_task: Option<tokio::task::JoinHandle<()>>,
    send_cancel: Option<watch::Sender<bool>>,
    send_run: u64,
    send_stopping: bool,
    send_progress_task: Option<tokio::task::AbortHandle>,
    clipboard_task: Option<tokio::task::JoinHandle<()>>,
    clipboard_reporter: Option<tokio::task::JoinHandle<()>>,
    /// Identifies the current clipboard-sync run. `abort()` only requests
    /// cancellation and can race a task already queued on this state's lock,
    /// so a stale run's update is rejected by comparing against this under
    /// the same lock, instead of relying on abort alone.
    clipboard_run: u64,
    radio_starting: bool,
    pending: Option<Pending>,
    next_pending_id: u64,
    snapshot: DaemonSnapshot,
    tx: watch::Sender<DaemonSnapshot>,
    _tx_rx: watch::Receiver<DaemonSnapshot>,
    radio_ready_tx: watch::Sender<bool>,
    _radio_ready_rx: watch::Receiver<bool>,
    ops: Arc<dyn ServiceOps>,
    cfg: DaemonConfig,
}

impl State {
    fn new(ops: Arc<dyn ServiceOps>, cfg: DaemonConfig) -> Arc<Mutex<Self>> {
        let snapshot = DaemonSnapshot::default();
        let (tx, _tx_rx) = watch::channel(snapshot.clone());
        let (radio_ready_tx, _radio_ready_rx) = watch::channel(false);
        Arc::new(Mutex::new(Self {
            receive_task: None,
            receive_cancel: None,
            receive_run: 0,
            stop_epoch: 0,
            receive_stopping: false,
            send_task: None,
            send_cancel: None,
            send_run: 0,
            send_stopping: false,
            send_progress_task: None,
            clipboard_task: None,
            clipboard_reporter: None,
            clipboard_run: 0,
            radio_starting: false,
            pending: None,
            // Seed the high bits randomly per daemon instance (within JS's
            // 53-bit Number.MAX_SAFE_INTEGER) so an approval card from before a
            // daemon restart cannot match a new transfer's ID after restart.
            next_pending_id: ((rand::random::<u32>() as u64).max(1)) << 20,
            snapshot,
            tx,
            _tx_rx,
            radio_ready_tx,
            _radio_ready_rx,
            ops,
            cfg,
        }))
    }

    fn alloc_pending_id(&mut self) -> u64 {
        self.next_pending_id += 1;
        self.next_pending_id
    }

    fn recompute_phase(&mut self) {
        let receiving = self.receive_task.as_ref().is_some_and(|t| !t.is_finished());
        let sending = self.send_task.as_ref().is_some_and(|t| !t.is_finished());
        self.snapshot.phase = if sending {
            "sending"
        } else if receiving && self.radio_starting {
            "starting"
        } else if receiving {
            "receiving"
        } else if self.snapshot.last_error.is_some() {
            "error"
        } else {
            "idle"
        }
        .into();
    }

    fn publish(&mut self) {
        self.recompute_phase();
        self.snapshot.pending = self.pending.as_ref().map(|p| PendingTransfer {
            id: p.id,
            sender: p.sender.clone(),
            items: truncate_pending_items(&p.items),
            total_items: p.items.len(),
        });
        let _ = self.tx.send(self.snapshot.clone());
    }
}

/// Panel.qml drops an entire snapshot line over 65536 chars, so a sender that
/// lists hundreds of long item names must not blow that budget; the panel
/// already only displays the first 16 entries anyway.
const MAX_PENDING_ITEMS: usize = 16;
const MAX_PENDING_ITEM_CHARS: usize = 128;

fn truncate_pending_items(items: &[String]) -> Vec<String> {
    items
        .iter()
        .take(MAX_PENDING_ITEMS)
        .map(|s| s.chars().take(MAX_PENDING_ITEM_CHARS).collect())
        .collect()
}

fn now_ms_plus(seconds: u64) -> Option<u64> {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).ok()?;
    now.checked_add(Duration::from_secs(seconds))
        .map(|d| d.as_millis() as u64)
}

fn ok_reply(state: &State, message: impl Into<String>, data: Option<serde_json::Value>) -> Reply {
    Reply {
        ok: true,
        state: state.snapshot.phase.clone(),
        message: message.into(),
        data,
        snapshot: Some(state.snapshot.clone()),
    }
}

fn err_reply(state: &State, message: impl Into<String>) -> Reply {
    Reply {
        ok: false,
        state: state.snapshot.phase.clone(),
        message: message.into(),
        data: None,
        snapshot: Some(state.snapshot.clone()),
    }
}

pub async fn run(socket: PathBuf) -> Result<()> {
    let cfg = DaemonConfig {
        auto_clipboard: true,
        ..DaemonConfig::default()
    };
    run_with_ops(socket, Arc::new(ProdServiceOps), cfg).await
}

async fn run_with_ops(socket: PathBuf, ops: Arc<dyn ServiceOps>, cfg: DaemonConfig) -> Result<()> {
    // A custom `--socket` can point under a directory that already exists
    // (e.g. `/tmp`) and is shared with every other user and process; only a
    // directory the daemon itself creates here is ours to lock down.
    let mut created_parent_dir = false;
    if let Some(parent) = socket.parent() {
        created_parent_dir = !parent.exists();
        tokio::fs::create_dir_all(parent).await?;
    }
    let _ = tokio::fs::remove_file(&socket).await;
    let listener =
        UnixListener::bind(&socket).with_context(|| format!("bind {}", socket.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let is_root = unsafe { libc::geteuid() } == 0;
        if created_parent_dir {
            if let Some(parent) = socket.parent() {
                let dir_mode = if is_root { 0o750 } else { 0o700 };
                let _ = std::fs::set_permissions(parent, std::fs::Permissions::from_mode(dir_mode));
            }
        }
        let sock_mode = if is_root { 0o660 } else { 0o600 };
        std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(sock_mode))?;
        if is_root {
            let grp = unsafe { libc::getgrnam(c"wheel".as_ptr()) };
            if !grp.is_null() {
                let gid = unsafe { (*grp).gr_gid };
                let meta = std::fs::metadata(&socket)?;
                if meta.gid() != gid {
                    let raw = std::ffi::CString::new(socket.as_os_str().as_encoded_bytes())?;
                    let rc = unsafe { libc::chown(raw.as_ptr(), 0, gid) };
                    if rc != 0 {
                        anyhow::bail!(
                            "set daemon socket group: {}",
                            std::io::Error::last_os_error()
                        );
                    }
                }
            }
        }
    }
    let auto_clip = cfg.auto_clipboard;
    let state = State::new(ops, cfg);
    if auto_clip {
        spawn_auto_clipboard(state.clone());
    }
    tracing::info!(path=%socket.display(), "ac-dc daemon listening");
    loop {
        let (stream, _) = listener.accept().await?;
        tracing::debug!("accepted daemon control connection");
        let state = state.clone();
        tokio::spawn(async move {
            if let Err(e) = handle(stream, state).await {
                tracing::debug!(error=%e, "daemon client disconnected");
            }
        });
    }
}

/// Starts clipboard sync in the background at daemon startup. Awaiting it
/// inline would keep the daemon from reaching `accept()` while the credential
/// lookup touches a slow home directory, leaving Status and Stop unanswered.
/// The run-id checks inside `start_clipboard_sync` still let a `clipboard_stop`
/// invalidate a lookup that is in flight.
fn spawn_auto_clipboard(state: Arc<Mutex<State>>) -> tokio::task::JoinHandle<()> {
    // Admit at the run current now, before the task is scheduled: a
    // `clipboard_stop` that is handled first bumps the run and must win.
    // The lock is free here (no handler runs before accept); `None` only
    // falls back to reading the run inside the task.
    let admitted_run = state.try_lock().ok().map(|s| s.clipboard_run);
    tokio::spawn(async move {
        let reply = start_clipboard_sync_with(state, admitted_run, || async {}).await;
        if !reply.ok {
            tracing::debug!(message = %reply.message, "automatic clipboard start skipped");
        }
    })
}

async fn handle(stream: UnixStream, state: Arc<Mutex<State>>) -> Result<()> {
    let (read, mut write) = stream.into_split();
    let mut reader = BufReader::new(read);
    let mut line = String::new();
    reader.read_line(&mut line).await?;
    let request: Request = serde_json::from_str(line.trim()).context("invalid daemon request")?;
    tracing::debug!(
        op = %request.op,
        host = ?request.host,
        port = ?request.port,
        name = ?request.name,
        directory = ?request.directory,
        files = request.files.len(),
        links = request.links.len(),
        "daemon request"
    );

    if request.op == "subscribe" {
        return handle_subscribe(reader, write, state).await;
    }

    let reply = match request.op.as_str() {
        "status" => {
            let s = state.lock().await;
            let pending = s
                .pending
                .as_ref()
                .map(|p| serde_json::json!({"sender": p.sender, "items": p.items}));
            ok_reply(&s, s.snapshot.phase.clone(), pending)
        }
        "receive" => start_receive(state.clone(), request).await,
        "stop" => stop(state.clone()).await,
        "cancel" => cancel_send(state.clone()).await,
        "approve" => decide(state.clone(), true, request.id).await,
        "reject" => decide(state.clone(), false, request.id).await,
        "send" => start_send(state.clone(), request).await,
        "peers" => discover(state.clone()).await,
        "clipboard_report" => report_clipboard(state.clone(), request).await,
        "clipboard_start" => start_clipboard_sync(state.clone()).await,
        "clipboard_stop" => stop_clipboard_sync(state.clone()).await,
        _ => {
            let s = state.lock().await;
            err_reply(&s, "unknown operation")
        }
    };
    write
        .write_all(serde_json::to_string(&reply)?.as_bytes())
        .await?;
    write.write_all(b"\n").await?;
    Ok(())
}

async fn handle_subscribe(
    mut reader: BufReader<tokio::net::unix::OwnedReadHalf>,
    mut write: tokio::net::unix::OwnedWriteHalf,
    state: Arc<Mutex<State>>,
) -> Result<()> {
    let mut rx = {
        let s = state.lock().await;
        s.tx.subscribe()
    };
    let initial = rx.borrow_and_update().clone();
    write
        .write_all(serde_json::to_string(&initial)?.as_bytes())
        .await?;
    write.write_all(b"\n").await?;

    let mut eof_buf = String::new();
    loop {
        tokio::select! {
            changed = rx.changed() => {
                if changed.is_err() {
                    break;
                }
                let snap = rx.borrow_and_update().clone();
                if write.write_all(serde_json::to_string(&snap)?.as_bytes()).await.is_err()
                    || write.write_all(b"\n").await.is_err()
                {
                    break;
                }
            }
            read_res = reader.read_line(&mut eof_buf) => {
                match read_res {
                    Ok(0) | Err(_) => break,
                    Ok(_) => eof_buf.clear(),
                }
            }
        }
    }
    Ok(())
}

fn resolve_receive_mode(request: &Request) -> ReceiveMode {
    if let Some(mode) = request.mode {
        return mode;
    }
    if request.once == Some(true) {
        ReceiveMode::Once
    } else {
        ReceiveMode::Timed
    }
}

async fn start_receive(state: Arc<Mutex<State>>, request: Request) -> Reply {
    start_receive_with(state, request, || async {}).await
}

/// `between` runs after the off-lock precheck and before the state lock is
/// retaken; tests use it to land a Stop in that window.
async fn start_receive_with<F, Fut>(state: Arc<Mutex<State>>, request: Request, between: F) -> Reply
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    let mode = resolve_receive_mode(&request);
    let seconds = request.seconds.unwrap_or(600);
    let ble_wake = request.ble_wake.unwrap_or(true);
    let contacts_only = request.contacts_only.unwrap_or(false);
    let max_disk_percent = request
        .max_disk_percent
        .unwrap_or(airdrop::DEFAULT_MAX_DISK_PERCENT);
    let copy_to_clipboard = request.copy_to_clipboard.unwrap_or(true);
    let (identity, admitted_epoch) = {
        let s = state.lock().await;
        (s.cfg.identity.clone(), s.stop_epoch)
    };
    // The identity and contacts reads touch the user's home directory, so they
    // run off the async executor and outside the State lock; a slow disk must
    // not stall status, stop and cancel. The state rechecks below still run
    // under the lock before a window is installed.
    let precheck = tokio::task::spawn_blocking({
        let identity = identity.clone();
        move || -> Result<(), String> {
            airdrop::validate_max_disk_percent(max_disk_percent).map_err(|e| format!("{e:#}"))?;
            if contacts_only {
                match airdrop::has_apple_record(&identity) {
                    Ok(true) => {}
                    Ok(false) => {
                        return Err(
                            "Contacts Only mode requires validation_record.cms in identity directory"
                                .into(),
                        );
                    }
                    Err(e) => return Err(format!("check Apple identity: {e:#}")),
                }
                match crate::contacts::default_path()
                    .and_then(|p| crate::contacts::TrustedSenders::load(&p))
                {
                    Ok(senders) if !senders.is_empty() => {}
                    Ok(_) => {
                        return Err(
                            "Contacts Only mode requires at least one trusted sender (ac-dc contacts add <email-or-phone>)"
                                .into(),
                        );
                    }
                    Err(e) => return Err(format!("load trusted contacts: {e:#}")),
                }
            }
            Ok(())
        }
    })
    .await
    .unwrap_or_else(|e| Err(format!("receive precheck failed: {e}")));
    between().await;
    let mut s = state.lock().await;
    if let Err(message) = precheck {
        return err_reply(&s, message);
    }
    if s.stop_epoch != admitted_epoch {
        return err_reply(&s, "receive was stopped before it started; retry");
    }
    let directory = request
        .directory
        .unwrap_or_else(|| s.cfg.default_directory.clone());
    let name = request.name.unwrap_or_else(|| "Omarchy".into());
    if mode != ReceiveMode::Always && !airdrop::RECEIVE_SECONDS.contains(&seconds) {
        return err_reply(&s, airdrop::receive_seconds_error());
    }
    if s.receive_stopping {
        return err_reply(&s, "receive window is stopping; retry shortly");
    }
    if s.receive_task.as_ref().is_some_and(|t| !t.is_finished()) {
        return ok_reply(&s, "already receiving", None);
    }

    s.radio_starting = true;
    let _ = s.radio_ready_tx.send(false);
    s.snapshot.contacts_only = contacts_only;
    s.snapshot.last_error = None;
    s.snapshot.radio = RadioState {
        ready: false,
        visible: None,
        reason: None,
    };
    s.snapshot.window = Some(match mode {
        ReceiveMode::Timed => WindowState {
            mode,
            remaining_seconds: Some(seconds),
            expires_at_ms: now_ms_plus(seconds),
        },
        ReceiveMode::Once | ReceiveMode::Always => WindowState {
            mode,
            remaining_seconds: None,
            expires_at_ms: None,
        },
    });

    let ops = s.ops.clone();
    let task_state = state.clone();
    s.receive_run += 1;
    let my_run = s.receive_run;
    let (cancel_tx, mut cancel_rx) = watch::channel(false);
    s.receive_cancel = Some(cancel_tx);
    s.receive_task = Some(tokio::spawn(async move {
        let lease_seconds = if mode == ReceiveMode::Always {
            ops.always_window_seconds()
        } else {
            seconds
        };
        let result = async {
            let mut radio = tokio::select! {
                _ = wait_cancelled(&mut cancel_rx) => return Ok(()),
                res = ops.start_radio(lease_seconds) => res?,
            };
            if *cancel_rx.borrow() {
                radio.stop().await;
                return Ok(());
            }
            {
                let mut st = task_state.lock().await;
                if st.receive_run != my_run {
                    drop(st);
                    radio.stop().await;
                    return Ok(());
                }
                st.radio_starting = false;
                st.snapshot.radio = RadioState {
                    ready: true,
                    visible: Some(true),
                    reason: None,
                };
                let _ = st.radio_ready_tx.send(true);
                st.publish();
            }

            let run_result = run_receive_loop(
                &*ops,
                &mut *radio,
                task_state.clone(),
                my_run,
                &mut cancel_rx,
                mode,
                lease_seconds,
                ble_wake,
                contacts_only,
                max_disk_percent,
                copy_to_clipboard,
                directory,
                identity,
                name,
            )
            .await;

            radio.stop().await;
            run_result
        }
        .await;

        let mut st = task_state.lock().await;
        if st.receive_run != my_run {
            return;
        }
        st.radio_starting = false;
        let _ = st.radio_ready_tx.send(false);
        st.pending = None;
        st.receive_task = None;
        st.receive_cancel = None;
        st.snapshot.contacts_only = false;
        st.snapshot.window = None;
        st.snapshot.radio = RadioState {
            ready: false,
            visible: None,
            reason: result.as_ref().err().map(|e| format!("{e:#}")),
        };
        if let Err(e) = result {
            let msg = format!("{e:#}");
            tracing::error!(error=%msg, "Airdrop-compatible receiver stopped");
            st.snapshot.last_error = Some(msg);
        }
        st.publish();
    }));

    s.publish();
    ok_reply(&s, "receive window starting", None)
}

#[allow(clippy::too_many_arguments)]
async fn run_receive_loop(
    ops: &dyn ServiceOps,
    radio: &mut dyn RadioHandle,
    task_state: Arc<Mutex<State>>,
    my_run: u64,
    cancel_rx: &mut watch::Receiver<bool>,
    mode: ReceiveMode,
    lease_seconds: u64,
    ble_wake: bool,
    contacts_only: bool,
    max_disk_percent: u8,
    copy_to_clipboard: bool,
    directory: PathBuf,
    identity: PathBuf,
    name: String,
) -> Result<()> {
    let mut tick = tokio::time::interval(Duration::from_secs(1));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    tick.tick().await;

    loop {
        if *cancel_rx.borrow() {
            return Ok(());
        }
        let (approval_tx, mut approval_rx) = mpsc::channel(8);
        let receive = ops.run_airdrop(airdrop::Config {
            radio_managed: true,
            ble_wake,
            approval: Some(approval_tx),
            iface: "awdl0".into(),
            directory: directory.clone(),
            identity: identity.clone(),
            name: name.clone(),
            port: 8771,
            seconds: lease_seconds,
            once: mode == ReceiveMode::Once,
            notify: true,
            open_destination: false,
            visibility: if contacts_only {
                airdrop::VisibilityMode::ContactsOnly
            } else {
                airdrop::VisibilityMode::Everyone
            },
            max_disk_percent,
            copy_to_clipboard,
        });
        tokio::pin!(receive);

        let iter_res = loop {
            tokio::select! {
                _ = wait_cancelled(cancel_rx) => return Ok(()),
                result = &mut receive => break result,
                Some(incoming) = approval_rx.recv() => {
                    let mut st = task_state.lock().await;
                    if st.receive_run != my_run {
                        return Ok(());
                    }
                    let id = st.alloc_pending_id();
                    st.pending = Some(Pending {
                        id,
                        sender: incoming.sender,
                        items: incoming.items,
                        decision: incoming.decision,
                    });
                    st.publish();
                }
                _ = tick.tick(), if mode == ReceiveMode::Timed => {
                    let mut st = task_state.lock().await;
                    if st.receive_run != my_run {
                        return Ok(());
                    }
                    if let Some(w) = st.snapshot.window.as_mut() {
                        if let Some(rem) = w.remaining_seconds.as_mut() {
                            *rem = rem.saturating_sub(1);
                        }
                    }
                    st.publish();
                }
            }
        };

        // Whatever ended this cycle (the sender's own deadline passing with
        // no decision, the transfer completing, or an error), any approval
        // card shown for it is no longer actionable; the UI must stop
        // offering an action that cannot succeed.
        {
            let mut st = task_state.lock().await;
            if st.receive_run != my_run {
                return Ok(());
            }
            if st.pending.is_some() {
                st.pending = None;
                st.publish();
            }
        }

        iter_res?;
        if mode != ReceiveMode::Always {
            return Ok(());
        }
        tokio::select! {
            _ = wait_cancelled(cancel_rx) => return Ok(()),
            res = radio.renew() => res?,
        }
    }
}

async fn wait_cancelled(rx: &mut watch::Receiver<bool>) {
    while !*rx.borrow_and_update() {
        if rx.changed().await.is_err() {
            return;
        }
    }
}

/// Bounded teardown wait so `radio.stop().await` finishes before replying
/// without exceeding `CTL_TIMEOUT` (5s).
const TEARDOWN_WAIT: Duration = Duration::from_secs(3);

async fn stop(state: Arc<Mutex<State>>) -> Reply {
    let (cancel, task) = {
        let mut s = state.lock().await;
        s.stop_epoch += 1;
        s.receive_run += 1;
        let cancel = s.receive_cancel.take();
        let task = s.receive_task.take();
        s.radio_starting = false;
        let _ = s.radio_ready_tx.send(false);
        s.pending = None;
        let Some(task) = task else {
            // Complete idle cleanup under the first lock so a queued `receive`
            // cannot start in between and have its state wiped afterwards.
            s.snapshot.contacts_only = false;
            s.snapshot.window = None;
            s.snapshot.last_error = None;
            s.snapshot.radio = RadioState {
                ready: false,
                visible: None,
                reason: None,
            };
            s.publish();
            return ok_reply(&s, "stopped", None);
        };
        s.receive_stopping = true;
        (cancel, task)
    };
    if let Some(cancel) = cancel {
        let _ = cancel.send(true);
    }
    let mut task = task;
    if tokio::time::timeout(TEARDOWN_WAIT, &mut task)
        .await
        .is_err()
    {
        task.abort();
        let _ = task.await;
    }
    let mut s = state.lock().await;
    s.receive_stopping = false;
    s.pending = None;
    s.snapshot.contacts_only = false;
    s.snapshot.window = None;
    s.snapshot.last_error = None;
    s.snapshot.radio = RadioState {
        ready: false,
        visible: None,
        reason: None,
    };
    s.publish();
    ok_reply(&s, "stopped", None)
}

async fn cancel_send(state: Arc<Mutex<State>>) -> Reply {
    let (cancel, task) = {
        let mut s = state.lock().await;
        s.send_run += 1;
        let cancel = s.send_cancel.take();
        let task = s.send_task.take();
        if let Some(progress) = s.send_progress_task.take() {
            progress.abort();
        }
        let Some(task) = task else {
            // Complete idle cleanup under the first lock so a queued `send`
            // cannot start in between and lose its `active_transfer`.
            s.snapshot.active_transfer = None;
            s.publish();
            return ok_reply(&s, "send cancelled", None);
        };
        s.send_stopping = true;
        (cancel, task)
    };
    if let Some(cancel) = cancel {
        let _ = cancel.send(true);
    }
    let mut task = task;
    if tokio::time::timeout(TEARDOWN_WAIT, &mut task)
        .await
        .is_err()
    {
        task.abort();
        let _ = task.await;
    }
    let mut s = state.lock().await;
    s.send_stopping = false;
    s.snapshot.active_transfer = None;
    s.publish();
    ok_reply(&s, "send cancelled", None)
}

async fn decide(state: Arc<Mutex<State>>, accepted: bool, id: Option<u64>) -> Reply {
    let mut s = state.lock().await;
    match (&s.pending, id) {
        (None, _) => return err_reply(&s, "no transfer is waiting for approval"),
        (Some(p), Some(want)) if p.id != want => {
            return err_reply(&s, "a different transfer is now pending");
        }
        _ => {}
    }
    let pending = s.pending.take().expect("checked above");
    if pending.decision.send(accepted).is_err() {
        s.publish();
        return err_reply(&s, "transfer request expired");
    }
    s.publish();
    ok_reply(
        &s,
        if accepted {
            "transfer approved"
        } else {
            "transfer rejected"
        },
        None,
    )
}

async fn wait_for_active_radio(state: &Arc<Mutex<State>>) -> Result<bool> {
    let (has_receive, mut ready_rx) = {
        let s = state.lock().await;
        let has = s.receive_task.as_ref().is_some_and(|t| !t.is_finished());
        (has, s.radio_ready_tx.subscribe())
    };
    if !has_receive {
        return Ok(false);
    }
    if *ready_rx.borrow() {
        return Ok(true);
    }
    let _ = tokio::time::timeout(RADIO_READY_TIMEOUT, ready_rx.wait_for(|v| *v)).await;
    let ready = *ready_rx.borrow();
    Ok(ready)
}

/// How long the radio and the wake stay up for one discovery pass. It has to
/// outlast everything `discover` does after spawning it (readiness polling, one
/// probe, the whole browse) or they expire mid-search. Derived, not chosen.
const DISCOVER_SECONDS: u64 = DISCOVER_WORST_CASE.as_secs();

async fn discover(state: Arc<Mutex<State>>) -> Reply {
    let (ops, identity) = {
        let s = state.lock().await;
        if s.receive_stopping {
            return err_reply(&s, "receive window is stopping; retry shortly");
        }
        (s.ops.clone(), s.cfg.identity.clone())
    };
    let reused_radio = wait_for_active_radio(&state).await.unwrap_or(false);
    let mut owned_radio = if reused_radio {
        None
    } else {
        match ops.start_radio(DISCOVER_SECONDS).await {
            Ok(handle) => Some(handle),
            Err(e) => {
                let s = state.lock().await;
                return err_reply(&s, format!("start radio: {e:#}"));
            }
        }
    };

    let wake_ops = ops.clone();
    let wake = tokio::spawn(async move { wake_ops.wake(DISCOVER_SECONDS).await });
    let result = tokio::time::timeout(BROWSE_TIMEOUT, ops.browse_peers("awdl0", &identity)).await;
    wake.abort();
    if let Some(mut handle) = owned_radio.take() {
        handle.stop().await;
    }

    let mut s = state.lock().await;
    match result {
        Ok(Ok(peers)) => {
            s.snapshot.peers = peers
                .iter()
                .map(|p| PeerSummary {
                    name: p.name.clone(),
                    instance: p.instance.clone(),
                    address: p.address.to_string(),
                })
                .collect();
            s.publish();
            ok_reply(
                &s,
                format!("{} recipient(s)", peers.len()),
                Some(serde_json::to_value(peers).unwrap_or_default()),
            )
        }
        Ok(Err(e)) => err_reply(&s, format!("{e:#}")),
        Err(e) => err_reply(&s, format!("{e:#}")),
    }
}

async fn start_send(state: Arc<Mutex<State>>, request: Request) -> Reply {
    let host = match request.host {
        Some(v) => v,
        None => {
            let s = state.lock().await;
            return err_reply(&s, "send requires host");
        }
    };
    let port = request.port.unwrap_or(8770);
    let name = request.name.unwrap_or_else(|| "Linux".into());
    let files = request.files;
    let links = request.links;

    let mut s = state.lock().await;
    if s.send_stopping {
        return err_reply(&s, "previous send is stopping; retry shortly");
    }
    if s.send_task.as_ref().is_some_and(|t| !t.is_finished()) {
        return err_reply(&s, "another send is already active");
    }

    let ops = s.ops.clone();
    let identity = s.cfg.identity.clone();
    s.snapshot.last_error = None;
    s.snapshot.active_transfer = Some(ActiveTransfer {
        direction: TransferDirection::Send,
        target: host.clone(),
        sent_bytes: 0,
        total_bytes: None,
    });

    let task_state = state.clone();
    s.send_run += 1;
    let my_run = s.send_run;
    let (cancel_tx, mut cancel_rx) = watch::channel(false);
    s.send_cancel = Some(cancel_tx);
    s.send_task = Some(tokio::spawn(async move {
        let reused_radio = tokio::select! {
            _ = wait_cancelled(&mut cancel_rx) => return,
            r = wait_for_active_radio(&task_state) => r.unwrap_or(false),
        };
        let mut send_recorded = false;
        let result: Result<bool> = async {
            let mut owned_radio = if reused_radio {
                None
            } else {
                Some(tokio::select! {
                    _ = wait_cancelled(&mut cancel_rx) => return Ok(false),
                    res = ops.start_radio(600) => res?,
                })
            };
            if *cancel_rx.borrow() {
                if let Some(mut handle) = owned_radio.take() {
                    handle.stop().await;
                }
                return Ok(false);
            }
            let (prog_tx, mut prog_rx) = watch::channel((0u64, 0u64));
            let prog_state = task_state.clone();
            let prog_task = tokio::spawn(async move {
                while prog_rx.changed().await.is_ok() {
                    let (sent, total) = *prog_rx.borrow_and_update();
                    let mut st = prog_state.lock().await;
                    if st.send_run != my_run {
                        break;
                    }
                    if let Some(active) = st.snapshot.active_transfer.as_mut() {
                        active.sent_bytes = sent;
                        active.total_bytes = Some(total);
                    }
                    st.publish();
                }
            });
            {
                let mut st = task_state.lock().await;
                if st.send_run != my_run {
                    prog_task.abort();
                    drop(st);
                    if let Some(mut handle) = owned_radio.take() {
                        handle.stop().await;
                    }
                    return Ok(false);
                }
                st.send_progress_task = Some(prog_task.abort_handle());
            }
            let send_res = tokio::select! {
                _ = wait_cancelled(&mut cancel_rx) => {
                    prog_task.abort();
                    Ok(false)
                }
                res = ops.send_transfer(&host, port, &identity, &name, files, links, prog_tx) => {
                    res.map(|_| true)
                }
            };
            let _ = prog_task.await;
            // Record a completed send before the radio teardown is awaited: a
            // Cancel that lands during teardown invalidates this run and the
            // success would otherwise be dropped although the peer got the data.
            if matches!(send_res, Ok(true)) {
                let mut st = task_state.lock().await;
                if st.send_run == my_run {
                    // Clear active_transfer in the same critical section: a
                    // publish during the teardown below must never show the
                    // raised counter next to a still-active transfer.
                    st.snapshot.last_send_succeeded += 1;
                    st.snapshot.active_transfer = None;
                    // Publish now: `subscribe` reads the last published value,
                    // not `snapshot`, and teardown below can take a while.
                    st.publish();
                    send_recorded = true;
                }
            }
            if let Some(mut handle) = owned_radio.take() {
                handle.stop().await;
            }
            send_res
        }
        .await;

        let mut st = task_state.lock().await;
        if st.send_run != my_run {
            return;
        }
        st.snapshot.active_transfer = None;
        st.send_task = None;
        st.send_cancel = None;
        st.send_progress_task = None;
        match result {
            Ok(true) => {
                if !send_recorded {
                    st.snapshot.last_send_succeeded += 1;
                }
            }
            Ok(false) => {}
            Err(e) => {
                let msg = format!("{e:#}");
                tracing::error!(error=%msg, "Airdrop-compatible send failed");
                st.snapshot.last_error = Some(msg);
            }
        }
        st.publish();
    }));

    s.publish();
    ok_reply(&s, "send started", None)
}

async fn report_clipboard(state: Arc<Mutex<State>>, request: Request) -> Reply {
    let mut s = state.lock().await;
    s.snapshot.clipboard = request.clipboard;
    s.publish();
    ok_reply(&s, "clipboard status updated", None)
}

/// Publishes `status` for the clipboard-sync run identified by `run_id`, or
/// drops it and reports `false` if a stop or a later run has already moved
/// `State::clipboard_run` past it. Used by the reporter task so a status that
/// was already dequeued cannot overwrite a newer run's or a stop's state just
/// because it wins the race to acquire the lock after `abort()` is requested.
async fn apply_clipboard_status(
    state: &Arc<Mutex<State>>,
    run_id: u64,
    status: crate::ipc::ClipboardStatus,
) -> bool {
    let mut st = state.lock().await;
    if st.clipboard_run != run_id {
        return false;
    }
    st.snapshot.clipboard = Some(status);
    st.publish();
    true
}

async fn start_clipboard_sync(state: Arc<Mutex<State>>) -> Reply {
    start_clipboard_sync_with(state, None, || async {}).await
}

/// `admitted_run` is the clipboard run the caller was admitted at; `None` reads
/// it when the start first takes the lock. `between` runs after the credential
/// lookup and before the state lock is retaken; tests use it to land a Stop in
/// that window.
async fn start_clipboard_sync_with<F, Fut>(
    state: Arc<Mutex<State>>,
    admitted_run: Option<u64>,
    between: F,
) -> Reply
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    // A running task wins over the credential check: a repeat start must not
    // overwrite a healthy clipboard status with "unpaired".
    let admitted_run = {
        let s = state.lock().await;
        if s.clipboard_task.as_ref().is_some_and(|t| !t.is_finished()) {
            return ok_reply(&s, "clipboard sync already running", None);
        }
        admitted_run.unwrap_or(s.clipboard_run)
    };

    // Path resolution and the existence checks touch the home directory, so
    // they run off the executor and outside the State lock.
    let located = tokio::task::spawn_blocking(|| -> Result<(PathBuf, PathBuf, bool)> {
        let keys =
            crate::keystore::resolve_path(None, crate::keystore::default_keys_path, "keys.json")?;
        let identity = crate::keystore::resolve_path(
            None,
            crate::keystore::default_rpidentity_path,
            "rpidentity.json",
        )?;
        let present = keys.exists() && identity.exists();
        Ok((keys, identity, present))
    })
    .await
    .unwrap_or_else(|e| Err(anyhow::anyhow!("credential lookup failed: {e}")));
    between().await;

    let mut s = state.lock().await;
    if s.clipboard_task.as_ref().is_some_and(|t| !t.is_finished()) {
        return ok_reply(&s, "clipboard sync already running", None);
    }
    if s.clipboard_run != admitted_run {
        return err_reply(&s, "clipboard sync changed while starting; retry");
    }
    let (keys, identity) = match located {
        Ok((keys, identity, true)) => (keys, identity),
        Ok((_, _, false)) => {
            s.snapshot.clipboard = Some(crate::ipc::ClipboardStatus {
                available: false,
                state: "unpaired".into(),
                last_item_kind: None,
                last_error: Some("Run ac-dc receive-key & ac-dc pair".into()),
            });
            s.publish();
            return err_reply(&s, "clipboard sync requires keys.json and rpidentity.json");
        }
        Err(e) => {
            s.snapshot.clipboard = Some(crate::ipc::ClipboardStatus {
                available: false,
                state: "error".into(),
                last_item_kind: None,
                last_error: Some(format!("{e:#}")),
            });
            s.publish();
            return err_reply(&s, format!("clipboard sync credential paths: {e:#}"));
        }
    };

    s.clipboard_run += 1;
    let my_run = s.clipboard_run;

    let (status_tx, mut status_rx) = tokio::sync::mpsc::unbounded_channel();
    let reporter_state = state.clone();
    let reporter_task = tokio::spawn(async move {
        while let Some(status) = status_rx.recv().await {
            if !apply_clipboard_status(&reporter_state, my_run, status).await {
                // A stop or a later run already invalidated this run; an
                // abort() queued behind the state lock does not guarantee
                // this update never lands, so the run id must gate it too.
                break;
            }
        }
    });
    s.clipboard_reporter = Some(reporter_task);

    let task_state = state.clone();
    s.clipboard_task = Some(tokio::spawn(async move {
        let res = crate::orchestrate::run_with_reporter(
            crate::orchestrate::AutoConfig {
                keys,
                identity_path: identity,
                instance: None,
                host: None,
                port: None,
                loopback: false,
                notify: true,
            },
            Some(status_tx),
        )
        .await;
        finish_clipboard_sync(&task_state, my_run, res).await;
    }));
    ok_reply(&s, "clipboard sync started", None)
}

/// Reports the clipboard watcher's own exit, including a clean `Ok(())` (for
/// example the broadcaster finishing without error), so the panel never keeps
/// showing a stale "watching"/"listening" status after the task is gone.
/// Skips entirely if `run_id` is no longer the current run: a stop or a
/// later run already owns `clipboard_task`/`snapshot.clipboard`, and this
/// stale run must not clear or overwrite either.
async fn finish_clipboard_sync(state: &Arc<Mutex<State>>, run_id: u64, res: Result<()>) {
    let mut st = state.lock().await;
    if st.clipboard_run != run_id {
        return;
    }
    st.clipboard_task = None;
    st.snapshot.clipboard = Some(match res {
        Ok(()) => crate::ipc::ClipboardStatus {
            available: false,
            state: "stopped".into(),
            last_item_kind: None,
            last_error: None,
        },
        Err(e) => {
            let msg = format!("{e:#}");
            tracing::warn!(error=%msg, "clipboard auto-sync stopped");
            crate::ipc::ClipboardStatus {
                available: false,
                state: "error".into(),
                last_item_kind: None,
                last_error: Some(msg),
            }
        }
    });
    st.publish();
}

async fn stop_clipboard_sync(state: Arc<Mutex<State>>) -> Reply {
    let mut s = state.lock().await;
    // Invalidate the run before publishing "paused": `abort()` only requests
    // cancellation and can race a reporter update already queued on this
    // same lock, so the run id (checked under the lock) is what actually
    // stops a stale update from overwriting "paused" afterward.
    s.clipboard_run += 1;
    if let Some(task) = s.clipboard_task.take() {
        task.abort();
    }
    if let Some(task) = s.clipboard_reporter.take() {
        task.abort();
    }
    if let Some(c) = s.snapshot.clipboard.as_mut() {
        c.state = "paused".into();
    }
    s.publish();
    ok_reply(&s, "clipboard sync paused", None)
}

/// Most handlers answer from state they already hold, so a request still
/// outstanding after this long is one the daemon will never answer. The UI awaits
/// `ctl` in its single engine loop, where an indefinite wait also blocks stop,
/// approve and quit.
const CTL_TIMEOUT: Duration = Duration::from_secs(5);

/// The work `discover` does before it replies, and therefore what a `peers`
/// request has to be allowed to wait for. The readiness loop checks its deadline
/// only after awaiting a probe, so a probe starting just inside
/// `RADIO_READY_TIMEOUT` still runs for up to `health::PROBE_TIMEOUT` more.
const DISCOVER_WORST_CASE: Duration = RADIO_READY_TIMEOUT
    .saturating_add(crate::health::PROBE_TIMEOUT)
    .saturating_add(BROWSE_TIMEOUT);

/// `peers` is the exception: `discover` works before it replies, so its deadline
/// covers that work plus the slack every other operation gets.
fn ctl_timeout(op: &str) -> Duration {
    match op {
        "peers" => DISCOVER_WORST_CASE + CTL_TIMEOUT,
        _ => CTL_TIMEOUT,
    }
}

pub async fn ctl(socket: PathBuf, request: Request) -> Result<Reply> {
    tokio::time::timeout(ctl_timeout(&request.op), async move {
        tracing::debug!(socket=%socket.display(), op=%request.op, "connecting to daemon");
        let mut stream = UnixStream::connect(socket)
            .await
            .context("connect ac-dc daemon")?;
        stream
            .write_all(serde_json::to_string(&request)?.as_bytes())
            .await?;
        stream.write_all(b"\n").await?;
        let mut line = String::new();
        BufReader::new(stream).read_line(&mut line).await?;
        tracing::debug!(response=%line.trim(), "daemon response received");
        serde_json::from_str(&line).context("parse daemon response")
    })
    .await
    .context("ac-dc daemon did not respond")?
}

/// Stream `DaemonSnapshot` JSON lines to stdout until EOF, BrokenPipe, or signal.
pub async fn ctl_subscribe(socket: PathBuf) -> Result<()> {
    let mut stream = UnixStream::connect(&socket)
        .await
        .with_context(|| format!("connect ac-dc daemon at {}", socket.display()))?;
    stream
        .write_all(serde_json::to_string(&request("subscribe"))?.as_bytes())
        .await?;
    stream.write_all(b"\n").await?;
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    let shutdown = crate::shutdown();
    tokio::pin!(shutdown);
    loop {
        line.clear();
        tokio::select! {
            _ = &mut shutdown => break,
            res = reader.read_line(&mut line) => {
                match res {
                    Ok(0) => break,
                    Ok(_) => {
                        use std::io::Write;
                        let mut out = std::io::stdout().lock();
                        if let Err(e) = out.write_all(line.as_bytes()).and_then(|_| out.flush()) {
                            if e.kind() == std::io::ErrorKind::BrokenPipe {
                                break;
                            }
                            return Err(e.into());
                        }
                    }
                    Err(e) => return Err(e.into()),
                }
            }
        }
    }
    Ok(())
}

pub fn default_socket() -> PathBuf {
    if let Some(runtime_dir) = std::env::var_os("XDG_RUNTIME_DIR").filter(|v| !v.is_empty()) {
        return PathBuf::from(runtime_dir).join("ac-dc/control.sock");
    }
    PathBuf::from(SOCKET)
}

pub fn request(op: impl Into<String>) -> Request {
    Request {
        op: op.into(),
        ..Default::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    struct MockRadio {
        stopped: Arc<AtomicBool>,
        renewed: Arc<AtomicUsize>,
    }

    impl RadioHandle for MockRadio {
        fn renew(&mut self) -> BoxFuture<'_, Result<()>> {
            Box::pin(async move {
                self.renewed.fetch_add(1, Ordering::SeqCst);
                Ok(())
            })
        }
        fn stop(&mut self) -> BoxFuture<'_, ()> {
            Box::pin(async move {
                self.stopped.store(true, Ordering::SeqCst);
            })
        }
    }

    struct MockOps {
        radio_starts: AtomicUsize,
        radio_stopped: Arc<AtomicBool>,
        radio_renewed: Arc<AtomicUsize>,
        airdrop_runs: AtomicUsize,
        always_secs: u64,
        trigger_approval: bool,
        approval_expires_unanswered: bool,
    }

    impl MockOps {
        fn new() -> Self {
            Self {
                radio_starts: AtomicUsize::new(0),
                radio_stopped: Arc::new(AtomicBool::new(false)),
                radio_renewed: Arc::new(AtomicUsize::new(0)),
                airdrop_runs: AtomicUsize::new(0),
                always_secs: 2,
                trigger_approval: false,
                approval_expires_unanswered: false,
            }
        }
    }

    impl ServiceOps for MockOps {
        fn start_radio(&self, _seconds: u64) -> BoxFuture<'_, Result<Box<dyn RadioHandle>>> {
            self.radio_starts.fetch_add(1, Ordering::SeqCst);
            let stopped = self.radio_stopped.clone();
            let renewed = self.radio_renewed.clone();
            Box::pin(
                async move { Ok(Box::new(MockRadio { stopped, renewed }) as Box<dyn RadioHandle>) },
            )
        }
        fn run_airdrop(&self, cfg: airdrop::Config) -> BoxFuture<'_, Result<()>> {
            let run_idx = self.airdrop_runs.fetch_add(1, Ordering::SeqCst);
            let trigger_approval = self.trigger_approval;
            let approval_expires_unanswered = self.approval_expires_unanswered;
            Box::pin(async move {
                if trigger_approval && run_idx == 0 {
                    if let Some(tx) = cfg.approval {
                        let (dtx, drx) = tokio::sync::oneshot::channel();
                        let _ = tx
                            .send(airdrop::Incoming {
                                sender: "Test Mac".into(),
                                items: vec!["photo.jpg".into()],
                                decision: dtx,
                            })
                            .await;
                        if approval_expires_unanswered {
                            // Models the sender's own deadline passing with
                            // no decision ever made: drop `drx` and end this
                            // cycle without anyone calling `decide()`. The
                            // short sleep gives `run_receive_loop`'s select!
                            // a chance to actually process the approval
                            // message before `receive` resolves; without it,
                            // tokio's random tie-break between an already-
                            // ready `receive` and the channel recv can skip
                            // the approval branch entirely.
                            tokio::time::sleep(Duration::from_millis(50)).await;
                            return Ok(());
                        }
                        let accepted = drx.await.unwrap_or(false);
                        if accepted && cfg.once {
                            return Ok(());
                        }
                    }
                }
                tokio::time::sleep(Duration::from_millis(80)).await;
                Ok(())
            })
        }
        fn browse_peers<'a>(
            &'a self,
            _iface: &'a str,
            _identity: &'a Path,
        ) -> BoxFuture<'a, Result<Vec<airdrop::peers::Peer>>> {
            Box::pin(async move {
                Ok(vec![airdrop::peers::Peer {
                    name: "iPhone".into(),
                    instance: "abc._airdrop._tcp.local.".into(),
                    address: "[fe80::1]:8770".parse().unwrap(),
                }])
            })
        }
        fn send_transfer<'a>(
            &'a self,
            _host: &'a str,
            _port: u16,
            _identity: &'a Path,
            _name: &'a str,
            _files: Vec<PathBuf>,
            _links: Vec<String>,
            progress: watch::Sender<(u64, u64)>,
        ) -> BoxFuture<'a, Result<String>> {
            Box::pin(async move {
                let _ = progress.send((50, 100));
                tokio::time::sleep(Duration::from_millis(20)).await;
                let _ = progress.send((100, 100));
                Ok("iPhone".into())
            })
        }
        fn always_window_seconds(&self) -> u64 {
            self.always_secs
        }
    }

    fn test_state(ops: Arc<dyn ServiceOps>) -> Arc<Mutex<State>> {
        State::new(
            ops,
            DaemonConfig {
                default_directory: PathBuf::from("/tmp"),
                identity: PathBuf::from("/tmp"),
                auto_clipboard: false,
            },
        )
    }

    #[test]
    fn publish_truncates_a_pending_snapshot_under_the_panel_display_limit() {
        let state = test_state(Arc::new(MockOps::new()));
        let (tx, _rx) = tokio::sync::oneshot::channel();
        let mut s = state.try_lock().unwrap();
        s.pending = Some(Pending {
            id: 1,
            sender: "Test Mac".into(),
            items: (0..350).map(|i| "x".repeat(200) + &i.to_string()).collect(),
            decision: tx,
        });
        s.publish();
        let pending = s.snapshot.pending.as_ref().expect("pending snapshot");
        assert_eq!(pending.total_items, 350);
        assert!(
            pending.items.len() <= MAX_PENDING_ITEMS,
            "{} items were not truncated",
            pending.items.len()
        );
        let json = serde_json::to_string(&s.snapshot).unwrap();
        assert!(
            json.len() < 65536,
            "snapshot is {} bytes, still over the panel's display limit",
            json.len()
        );
    }

    #[tokio::test]
    async fn decide_reports_expired_when_the_receive_loop_already_gave_up() {
        let state = test_state(Arc::new(MockOps::new()));
        let (tx, rx) = tokio::sync::oneshot::channel();
        drop(rx);
        {
            let mut s = state.lock().await;
            s.pending = Some(Pending {
                id: 1,
                sender: "Test Mac".into(),
                items: vec!["photo.jpg".into()],
                decision: tx,
            });
        }

        let reply = decide(state.clone(), true, None).await;

        assert!(!reply.ok, "expired decision was reported as accepted");
        assert!(
            reply.message.contains("expired"),
            "unexpected message: {}",
            reply.message
        );
        let s = state.lock().await;
        assert!(s.pending.is_none());
    }

    #[tokio::test]
    async fn decide_rejects_a_stale_pending_id_without_touching_the_current_one() {
        let state = test_state(Arc::new(MockOps::new()));
        let (tx1, rx1) = tokio::sync::oneshot::channel();
        let (tx2, mut rx2) = tokio::sync::oneshot::channel();
        let stale_id = {
            let mut s = state.lock().await;
            let id1 = s.alloc_pending_id();
            s.pending = Some(Pending {
                id: id1,
                sender: "Mac A".into(),
                items: vec!["a.jpg".into()],
                decision: tx1,
            });
            // A second Ask overwrites the first pending, dropping its oneshot,
            // exactly as today's receive loop already does.
            let id2 = s.alloc_pending_id();
            s.pending = Some(Pending {
                id: id2,
                sender: "Mac B".into(),
                items: vec!["b.jpg".into()],
                decision: tx2,
            });
            id1
        };
        drop(rx1);

        let reply = decide(state.clone(), true, Some(stale_id)).await;

        assert!(!reply.ok, "stale id was accepted");
        assert!(
            reply.message.contains("different transfer"),
            "unexpected message: {}",
            reply.message
        );
        assert!(
            rx2.try_recv().is_err(),
            "the current pending's oneshot was resolved by a stale decision"
        );
        let s = state.lock().await;
        assert!(
            s.pending.is_some(),
            "the current pending was cleared by a stale decision"
        );
    }

    #[tokio::test]
    async fn decide_accepts_the_current_id_or_no_id_at_all() {
        let mut seen_ids = Vec::new();
        for use_id in [false, true] {
            let state = test_state(Arc::new(MockOps::new()));
            let (tx, rx) = tokio::sync::oneshot::channel();
            let id = {
                let mut s = state.lock().await;
                let id = s.alloc_pending_id();
                assert!(id > 0 && id < (1u64 << 53), "unexpected pending id {id}");
                s.pending = Some(Pending {
                    id,
                    sender: "Test Mac".into(),
                    items: vec!["photo.jpg".into()],
                    decision: tx,
                });
                id
            };
            seen_ids.push(id);

            let reply = decide(state.clone(), true, use_id.then_some(id)).await;

            assert!(reply.ok, "use_id={use_id} was rejected: {}", reply.message);
            assert_eq!(rx.await, Ok(true));
            let s = state.lock().await;
            assert!(s.pending.is_none());
        }
        assert_ne!(
            seen_ids[0], seen_ids[1],
            "independent daemon states must not collide on pending approval IDs"
        );
    }

    #[tokio::test]
    async fn stop_clipboard_sync_aborts_the_reporter_so_late_reports_do_not_undo_pause() {
        let state = test_state(Arc::new(MockOps::new()));
        let (status_tx, mut status_rx) = tokio::sync::mpsc::unbounded_channel();
        let reporter_state = state.clone();
        let reporter = tokio::spawn(async move {
            while let Some(status) = status_rx.recv().await {
                let mut st = reporter_state.lock().await;
                st.snapshot.clipboard = Some(status);
                st.publish();
            }
        });
        {
            let mut s = state.lock().await;
            s.snapshot.clipboard = Some(crate::ipc::ClipboardStatus {
                available: true,
                state: "listening".into(),
                last_item_kind: None,
                last_error: None,
            });
            s.clipboard_task = Some(tokio::spawn(async {}));
            s.clipboard_reporter = Some(reporter);
        }

        let reply = stop_clipboard_sync(state.clone()).await;
        assert!(reply.ok);
        tokio::time::sleep(Duration::from_millis(20)).await;

        // A clipboard status that was already in flight when stop was requested.
        let _ = status_tx.send(crate::ipc::ClipboardStatus {
            available: true,
            state: "listening".into(),
            last_item_kind: None,
            last_error: None,
        });
        tokio::time::sleep(Duration::from_millis(20)).await;

        let s = state.lock().await;
        assert_eq!(
            s.snapshot.clipboard.as_ref().map(|c| c.state.as_str()),
            Some("paused"),
            "a late reporter message undid the pause"
        );
    }

    #[tokio::test]
    async fn finish_clipboard_sync_publishes_stopped_on_a_clean_exit() {
        let state = test_state(Arc::new(MockOps::new()));
        {
            let mut s = state.lock().await;
            s.snapshot.clipboard = Some(crate::ipc::ClipboardStatus {
                available: true,
                state: "listening".into(),
                last_item_kind: None,
                last_error: None,
            });
            s.clipboard_task = Some(tokio::spawn(async {}));
        }

        finish_clipboard_sync(&state, 0, Ok(())).await;

        let s = state.lock().await;
        let status = s.snapshot.clipboard.as_ref().expect("clipboard status");
        assert_eq!(status.state, "stopped");
        assert!(!status.available);
        assert!(s.clipboard_task.is_none());
    }

    #[tokio::test]
    async fn apply_clipboard_status_drops_a_stale_run_without_overwriting_state() {
        let state = test_state(Arc::new(MockOps::new()));
        {
            let mut s = state.lock().await;
            s.clipboard_run = 1;
            s.snapshot.clipboard = Some(crate::ipc::ClipboardStatus {
                available: false,
                state: "paused".into(),
                last_item_kind: None,
                last_error: None,
            });
        }

        let stale = crate::ipc::ClipboardStatus {
            available: true,
            state: "watching".into(),
            last_item_kind: None,
            last_error: None,
        };
        let applied = apply_clipboard_status(&state, 0, stale).await;

        assert!(!applied, "a status from a superseded run must be dropped");
        let s = state.lock().await;
        assert_eq!(
            s.snapshot.clipboard.as_ref().unwrap().state,
            "paused",
            "a stale run must not overwrite the current run's state"
        );
    }

    #[tokio::test]
    async fn finish_clipboard_sync_ignores_a_stale_run() {
        let state = test_state(Arc::new(MockOps::new()));
        {
            let mut s = state.lock().await;
            s.clipboard_run = 2;
            s.snapshot.clipboard = Some(crate::ipc::ClipboardStatus {
                available: true,
                state: "watching".into(),
                last_item_kind: None,
                last_error: None,
            });
            s.clipboard_task = Some(tokio::spawn(async {}));
        }

        // Models a task finishing (e.g. with an error) after it was already
        // superseded by a newer run; it must not clear the new run's task
        // handle or overwrite its status.
        finish_clipboard_sync(&state, 1, Err(anyhow::anyhow!("stale failure"))).await;

        let s = state.lock().await;
        assert_eq!(s.snapshot.clipboard.as_ref().unwrap().state, "watching");
        assert!(s.clipboard_task.is_some());
    }

    struct CapturingOps {
        captured_first: Mutex<Option<watch::Sender<(u64, u64)>>>,
        call_count: AtomicUsize,
    }

    struct NoRadio;
    impl RadioHandle for NoRadio {
        fn renew(&mut self) -> BoxFuture<'_, Result<()>> {
            Box::pin(async { Ok(()) })
        }
        fn stop(&mut self) -> BoxFuture<'_, ()> {
            Box::pin(async {})
        }
    }

    impl ServiceOps for CapturingOps {
        fn start_radio(&self, _seconds: u64) -> BoxFuture<'_, Result<Box<dyn RadioHandle>>> {
            Box::pin(async { Ok(Box::new(NoRadio) as Box<dyn RadioHandle>) })
        }
        fn run_airdrop(&self, _cfg: airdrop::Config) -> BoxFuture<'_, Result<()>> {
            Box::pin(async { Ok(()) })
        }
        fn browse_peers<'a>(
            &'a self,
            _iface: &'a str,
            _identity: &'a Path,
        ) -> BoxFuture<'a, Result<Vec<airdrop::peers::Peer>>> {
            Box::pin(async { Ok(vec![]) })
        }
        fn send_transfer<'a>(
            &'a self,
            _host: &'a str,
            _port: u16,
            _identity: &'a Path,
            _name: &'a str,
            _files: Vec<PathBuf>,
            _links: Vec<String>,
            progress: watch::Sender<(u64, u64)>,
        ) -> BoxFuture<'a, Result<String>> {
            Box::pin(async move {
                let first = self.call_count.fetch_add(1, Ordering::SeqCst) == 0;
                if first {
                    *self.captured_first.lock().await = Some(progress);
                }
                std::future::pending::<()>().await;
                #[allow(unreachable_code)]
                Ok(String::new())
            })
        }
    }

    #[tokio::test]
    async fn cancel_send_stops_stale_progress_from_corrupting_the_replacement_send() {
        let ops = Arc::new(CapturingOps {
            captured_first: Mutex::new(None),
            call_count: AtomicUsize::new(0),
        });
        let state = test_state(ops.clone());

        let mut req1 = request("send");
        req1.host = Some("fe80::1%awdl0".into());
        assert!(start_send(state.clone(), req1).await.ok);

        let progress_tx = loop {
            if let Some(tx) = ops.captured_first.lock().await.clone() {
                break tx;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        };

        assert!(cancel_send(state.clone()).await.ok);
        {
            let s = state.lock().await;
            assert!(s.snapshot.active_transfer.is_none());
        }

        let mut req2 = request("send");
        req2.host = Some("fe80::2%awdl0".into());
        assert!(start_send(state.clone(), req2).await.ok);
        tokio::time::sleep(Duration::from_millis(20)).await;
        {
            let s = state.lock().await;
            let active = s
                .snapshot
                .active_transfer
                .as_ref()
                .expect("replacement send has no active_transfer");
            assert_eq!(active.target, "fe80::2%awdl0");
            assert_eq!(active.sent_bytes, 0);
        }

        // A progress update from the cancelled first send racing in now must
        // not overwrite the replacement send's byte counts.
        let _ = progress_tx.send((999, 999));
        tokio::time::sleep(Duration::from_millis(50)).await;

        let s = state.lock().await;
        let active = s
            .snapshot
            .active_transfer
            .as_ref()
            .expect("replacement send's active_transfer vanished");
        assert_eq!(active.target, "fe80::2%awdl0");
        assert_eq!(
            active.sent_bytes, 0,
            "stale progress from the cancelled send corrupted the replacement send"
        );
    }

    struct SlowStopRadio {
        stop_started: Arc<tokio::sync::Notify>,
        release: Arc<tokio::sync::Notify>,
    }
    impl RadioHandle for SlowStopRadio {
        fn renew(&mut self) -> BoxFuture<'_, Result<()>> {
            Box::pin(async { Ok(()) })
        }
        fn stop(&mut self) -> BoxFuture<'_, ()> {
            Box::pin(async move {
                self.stop_started.notify_one();
                self.release.notified().await;
            })
        }
    }

    struct SlowStopOps {
        stop_started: Arc<tokio::sync::Notify>,
        release: Arc<tokio::sync::Notify>,
    }
    impl ServiceOps for SlowStopOps {
        fn start_radio(&self, _seconds: u64) -> BoxFuture<'_, Result<Box<dyn RadioHandle>>> {
            Box::pin(async {
                Ok(Box::new(SlowStopRadio {
                    stop_started: self.stop_started.clone(),
                    release: self.release.clone(),
                }) as Box<dyn RadioHandle>)
            })
        }
        fn run_airdrop(&self, _cfg: airdrop::Config) -> BoxFuture<'_, Result<()>> {
            Box::pin(async { Ok(()) })
        }
        fn browse_peers<'a>(
            &'a self,
            _iface: &'a str,
            _identity: &'a Path,
        ) -> BoxFuture<'a, Result<Vec<airdrop::peers::Peer>>> {
            Box::pin(async { Ok(vec![]) })
        }
        fn send_transfer<'a>(
            &'a self,
            _host: &'a str,
            _port: u16,
            _identity: &'a Path,
            _name: &'a str,
            _files: Vec<PathBuf>,
            _links: Vec<String>,
            _progress: watch::Sender<(u64, u64)>,
        ) -> BoxFuture<'a, Result<String>> {
            Box::pin(async { Ok(String::new()) })
        }
    }

    #[tokio::test]
    async fn a_completed_send_survives_a_cancel_during_radio_teardown() {
        let stop_started = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let state = test_state(Arc::new(SlowStopOps {
            stop_started: stop_started.clone(),
            release: release.clone(),
        }));

        let mut req = request("send");
        req.host = Some("fe80::1%awdl0".into());
        assert!(start_send(state.clone(), req).await.ok);

        // The transfer has finished and the task is now inside radio teardown.
        stop_started.notified().await;
        {
            // The published snapshot (what `subscribe` serves) must already be
            // consistent during teardown: success counted, transfer not active.
            let s = state.lock().await;
            assert_eq!(s.snapshot.last_send_succeeded, 1);
            assert!(s.snapshot.active_transfer.is_none());
            let published = s.tx.subscribe();
            let seen = published.borrow();
            assert_eq!(seen.last_send_succeeded, 1);
            assert!(seen.active_transfer.is_none());
        }
        let cancel = tokio::spawn(cancel_send(state.clone()));
        tokio::time::sleep(Duration::from_millis(50)).await;
        release.notify_one();
        assert!(cancel.await.unwrap().ok);

        let s = state.lock().await;
        assert_eq!(
            s.snapshot.last_send_succeeded, 1,
            "a send that completed before Cancel was reported as not succeeded"
        );
        assert!(s.snapshot.active_transfer.is_none());
    }

    #[tokio::test]
    async fn a_stop_during_the_receive_precheck_prevents_the_receive_from_starting() {
        let state = test_state(Arc::new(MockOps::new()));
        let stopper = state.clone();
        let reply = start_receive_with(state.clone(), request("receive"), move || async move {
            // The Stop lands while the receive is between admission and install.
            assert!(stop(stopper).await.ok);
        })
        .await;
        assert!(!reply.ok, "a receive admitted before a Stop started anyway");
        assert!(reply.message.contains("stopped before it started"));
        assert!(state.lock().await.receive_task.is_none());

        // A receive admitted after the Stop still starts.
        let reply = start_receive(state.clone(), request("receive")).await;
        assert!(reply.ok, "{}", reply.message);
    }

    #[tokio::test]
    async fn an_automatic_start_admitted_before_a_stop_does_not_override_it() {
        let state = test_state(Arc::new(MockOps::new()));
        // The automatic start is admitted at the current run, then a Stop is
        // handled before the start task first takes the lock.
        let admitted = Some(state.lock().await.clipboard_run);
        stop_clipboard_sync(state.clone()).await;
        let reply = start_clipboard_sync_with(state.clone(), admitted, || async {}).await;
        assert!(!reply.ok);
        assert!(reply.message.contains("changed while starting"));
        assert!(state.lock().await.clipboard_task.is_none());
    }

    #[tokio::test]
    async fn a_stop_during_the_clipboard_credential_lookup_prevents_the_start() {
        let state = test_state(Arc::new(MockOps::new()));
        let stopper = state.clone();
        let reply = start_clipboard_sync_with(state.clone(), None, move || async move {
            stop_clipboard_sync(stopper).await;
        })
        .await;
        assert!(!reply.ok);
        assert!(reply.message.contains("changed while starting"));
        assert!(state.lock().await.clipboard_task.is_none());
    }

    #[tokio::test]
    async fn start_receive_rejects_a_window_outside_the_allowed_range() {
        for seconds in [0, 3601] {
            let state = test_state(Arc::new(MockOps::new()));
            let mut req = request("receive");
            req.seconds = Some(seconds);

            let reply = start_receive(state.clone(), req).await;

            assert!(!reply.ok, "{seconds}s was accepted");
            assert!(
                reply.message.contains("1..3600"),
                "unexpected message: {}",
                reply.message
            );
            let s = state.lock().await;
            assert!(
                s.receive_task.is_none(),
                "{seconds}s started a receive task"
            );
            assert_eq!(s.snapshot.phase, "idle");
        }
    }

    #[tokio::test]
    async fn subscribe_streams_receive_approval_and_once_completion() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("control.sock");
        let mut ops = MockOps::new();
        ops.trigger_approval = true;
        let ops = Arc::new(ops);

        let srv_sock = socket.clone();
        let srv_ops = ops.clone();
        let server = tokio::spawn(async move {
            let _ = run_with_ops(srv_sock, srv_ops, DaemonConfig::default()).await;
        });
        for _ in 0..50 {
            if socket.exists() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        let mut sub = UnixStream::connect(&socket).await.unwrap();
        sub.write_all(b"{\"op\":\"subscribe\"}\n").await.unwrap();
        let mut reader = BufReader::new(sub);
        let mut line = String::new();
        reader.read_line(&mut line).await.unwrap();
        let initial: DaemonSnapshot = serde_json::from_str(&line).unwrap();
        assert_eq!(initial.phase, "idle");

        let mut req = request("receive");
        req.mode = Some(ReceiveMode::Once);
        let reply = ctl(socket.clone(), req).await.unwrap();
        assert!(reply.ok);

        let mut saw_pending = false;
        let mut saw_idle_after = false;
        let mut approved = false;
        for _ in 0..30 {
            line.clear();
            tokio::time::timeout(Duration::from_secs(2), reader.read_line(&mut line))
                .await
                .unwrap()
                .unwrap();
            let snap: DaemonSnapshot = serde_json::from_str(&line).unwrap();
            if snap.pending.is_some() && !approved {
                saw_pending = true;
                approved = true;
                let r = ctl(socket.clone(), request("approve")).await.unwrap();
                assert!(r.ok);
            }
            if approved && snap.phase == "idle" && snap.pending.is_none() {
                saw_idle_after = true;
                break;
            }
        }
        assert!(
            saw_pending,
            "never saw pending approval in subscribe stream"
        );
        assert!(
            saw_idle_after,
            "never returned to idle with cleared pending"
        );
        assert!(ops.radio_stopped.load(Ordering::SeqCst));
        server.abort();
    }

    #[tokio::test]
    async fn daemon_does_not_chmod_a_pre_existing_custom_socket_parent() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        // Simulates a `--socket` pointed under a directory that already
        // exists and is shared with others (e.g. `/tmp`).
        let shared = dir.path().join("shared");
        std::fs::create_dir_all(&shared).unwrap();
        std::fs::set_permissions(&shared, std::fs::Permissions::from_mode(0o755)).unwrap();
        let socket = shared.join("control.sock");

        let srv_sock = socket.clone();
        let server = tokio::spawn(async move {
            let _ = run_with_ops(srv_sock, Arc::new(MockOps::new()), DaemonConfig::default()).await;
        });
        for _ in 0..50 {
            if socket.exists() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(socket.exists(), "daemon never created its control socket");
        let mode = std::fs::metadata(&shared).unwrap().permissions().mode() & 0o777;
        assert_eq!(
            mode, 0o755,
            "a pre-existing socket parent must not be re-chmod'd"
        );
        server.abort();
    }

    #[tokio::test]
    async fn daemon_locks_down_a_parent_dir_it_creates_itself() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let fresh = dir.path().join("fresh").join("nested");
        let socket = fresh.join("control.sock");

        let srv_sock = socket.clone();
        let server = tokio::spawn(async move {
            let _ = run_with_ops(srv_sock, Arc::new(MockOps::new()), DaemonConfig::default()).await;
        });
        for _ in 0..50 {
            if socket.exists() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(socket.exists(), "daemon never created its control socket");
        let mode = std::fs::metadata(&fresh).unwrap().permissions().mode() & 0o777;
        let expected = if unsafe { libc::geteuid() } == 0 {
            0o750
        } else {
            0o700
        };
        assert_eq!(
            mode, expected,
            "a parent dir the daemon creates itself must match its uid permissions policy"
        );
        server.abort();
    }

    #[tokio::test]
    async fn pending_approval_is_cleared_once_its_receive_cycle_ends_unanswered() {
        let mut ops = MockOps::new();
        ops.trigger_approval = true;
        ops.approval_expires_unanswered = true;
        let ops = Arc::new(ops);
        let state = test_state(ops.clone());

        let mut req = request("receive");
        req.mode = Some(ReceiveMode::Once);
        assert!(start_receive(state.clone(), req).await.ok);

        let mut saw_pending = false;
        for _ in 0..50 {
            if state.lock().await.pending.is_some() {
                saw_pending = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(saw_pending, "never saw the approval card appear");

        let mut cleared = false;
        for _ in 0..50 {
            if state.lock().await.pending.is_none() {
                cleared = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(
            cleared,
            "the approval card must not outlive the sender's own deadline, \
             even though decide() was never called"
        );
    }

    #[tokio::test]
    async fn peers_and_send_reuse_active_receive_radio() {
        let ops = Arc::new(MockOps::new());
        let state = test_state(ops.clone());

        let mut recv_req = request("receive");
        recv_req.mode = Some(ReceiveMode::Always);
        assert!(start_receive(state.clone(), recv_req).await.ok);
        tokio::time::sleep(Duration::from_millis(20)).await;

        let peers_reply = discover(state.clone()).await;
        assert!(peers_reply.ok);
        assert_eq!(ops.radio_starts.load(Ordering::SeqCst), 1);

        let mut send_req = request("send");
        send_req.host = Some("fe80::1%awdl0".into());
        assert!(start_send(state.clone(), send_req).await.ok);
        tokio::time::sleep(Duration::from_millis(40)).await;
        assert_eq!(ops.radio_starts.load(Ordering::SeqCst), 1);

        let stop_reply = stop(state.clone()).await;
        assert!(stop_reply.ok);
        assert_eq!(stop_reply.state, "idle");
    }

    #[tokio::test]
    async fn always_mode_renews_radio_across_windows() {
        let ops = Arc::new(MockOps::new());
        let state = test_state(ops.clone());
        let mut req = request("receive");
        req.mode = Some(ReceiveMode::Always);
        assert!(start_receive(state.clone(), req).await.ok);

        for _ in 0..30 {
            if ops.radio_renewed.load(Ordering::SeqCst) >= 1 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(ops.radio_renewed.load(Ordering::SeqCst) >= 1);
        let _ = stop(state.clone()).await;
    }

    #[tokio::test]
    async fn start_receive_rejects_invalid_disk_percent_and_missing_contacts_identity() {
        let state = test_state(Arc::new(MockOps::new()));
        for pct in [0, 91] {
            let mut req = request("receive");
            req.max_disk_percent = Some(pct);
            let reply = start_receive(state.clone(), req).await;
            assert!(!reply.ok, "max_disk_percent={pct} was accepted");
        }

        let mut req = request("receive");
        req.contacts_only = Some(true);
        let reply = start_receive(state.clone(), req).await;
        assert!(
            !reply.ok,
            "contacts_only without validation_record.cms was accepted"
        );
    }

    #[tokio::test]
    async fn clipboard_report_updates_snapshot_and_broadcasts() {
        let ops = Arc::new(MockOps::new());
        let state = test_state(ops);
        let mut rx = state.lock().await.tx.subscribe();

        let mut req = request("clipboard_report");
        req.clipboard = Some(crate::ipc::ClipboardStatus {
            available: true,
            state: "listening".into(),
            last_item_kind: Some("public.utf8-plain-text".into()),
            last_error: None,
        });
        let reply = report_clipboard(state.clone(), req).await;
        assert!(reply.ok);
        rx.changed().await.unwrap();
        let snap = rx.borrow().clone();
        assert_eq!(
            snap.clipboard.as_ref().map(|c| c.state.as_str()),
            Some("listening")
        );
    }

    #[test]
    fn peers_outlasts_the_radio_and_browse_it_waits_on() {
        // The readiness loop can overrun its own deadline by one probe, so the
        // probe budget counts too; leaving it out is what made 35s too tight.
        let work = RADIO_READY_TIMEOUT + crate::health::PROBE_TIMEOUT + BROWSE_TIMEOUT;
        assert!(
            ctl_timeout("peers") > work,
            "peers deadline {:?} does not cover {:?}",
            ctl_timeout("peers"),
            work
        );
        assert_eq!(ctl_timeout("status"), CTL_TIMEOUT);
        assert_eq!(ctl_timeout("receive"), CTL_TIMEOUT);
    }

    // `start_paused` lets the runtime jump the CTL_TIMEOUT deadline as soon as
    // both sides are idle, so this costs no wall-clock time.
    #[tokio::test(start_paused = true)]
    async fn ctl_gives_up_when_the_daemon_accepts_but_never_answers() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("control.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let mute = tokio::spawn(async move {
            let _connection = listener.accept().await.unwrap();
            std::future::pending::<()>().await;
        });

        let error = tokio::time::timeout(CTL_TIMEOUT * 4, ctl(socket, request("status")))
            .await
            .expect("ctl ignored its own deadline")
            .unwrap_err();

        assert!(
            error.to_string().contains("did not respond"),
            "unexpected error: {error:#}"
        );
        mute.abort();
    }

    #[tokio::test]
    async fn stop_waits_for_radio_teardown_before_replying() {
        let ops = Arc::new(MockOps::new());
        let state = test_state(ops.clone());

        let mut req = request("receive");
        req.mode = Some(ReceiveMode::Always);
        assert!(start_receive(state.clone(), req).await.ok);
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(!ops.radio_stopped.load(Ordering::SeqCst));

        let reply = stop(state.clone()).await;
        assert!(reply.ok);
        assert!(
            ops.radio_stopped.load(Ordering::SeqCst),
            "stop replied before radio.stop() completed"
        );
    }
}
