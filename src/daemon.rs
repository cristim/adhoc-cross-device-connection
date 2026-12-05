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

pub async fn run(socket: PathBuf) -> Result<()> {
    if let Some(parent) = socket.parent() {
        tokio::fs::create_dir_all(parent).await?;
    }
    let _ = tokio::fs::remove_file(&socket).await;
    let listener =
        UnixListener::bind(&socket).with_context(|| format!("bind {}", socket.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o660))?;
        let raw = std::ffi::CString::new(socket.as_os_str().as_encoded_bytes())?;
        // The desktop user is granted access through the local administrators
        // group used by this installation; the daemon itself remains root.
        let rc = unsafe { libc::chown(raw.as_ptr(), 0, 998) };
        if rc != 0 {
            anyhow::bail!(
                "set daemon socket group: {}",
                std::io::Error::last_os_error()
            );
        }
    }
    let state = Arc::new(Mutex::new(State {
        phase: "idle".into(),
        task: None,
        pending: None,
        last_error: None,
        send_progress: None,
    }));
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

fn status_reply(s: &State) -> Reply {
    let data = if let Some(p) = s.pending.as_ref() {
        Some(serde_json::json!({"sender": p.sender, "items": p.items}))
    } else if s.phase == "sending" {
        s.send_progress
            .map(|(sent, total)| serde_json::json!({"sent": sent, "total": total}))
    } else {
        None
    };
    let message = if s.phase == "error" {
        s.last_error.clone().unwrap_or_else(|| s.phase.clone())
    } else {
        s.phase.clone()
    };
    Reply {
        ok: true,
        state: s.phase.clone(),
        message,
        data,
    }
}

async fn handle(stream: UnixStream, state: Arc<Mutex<State>>) -> Result<()> {
    let (read, mut write) = stream.into_split();
    let mut line = String::new();
    BufReader::new(read).read_line(&mut line).await?;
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
    let reply = match request.op.as_str() {
        "status" => {
            let s = state.lock().await;
            status_reply(&s)
        }
        "receive" => start_receive(state.clone(), request).await,
        "stop" => stop(state.clone()).await,
        "approve" => decide(state.clone(), true).await,
        "reject" => decide(state.clone(), false).await,
        "send" => start_send(state.clone(), request).await,
        "peers" => discover(state.clone()).await,
        _ => Reply {
            ok: false,
            state: "idle".into(),
            message: "unknown operation".into(),
            data: None,
        },
    };
    write
        .write_all(serde_json::to_string(&reply)?.as_bytes())
        .await?;
    write.write_all(b"\n").await?;
    Ok(())
}

async fn start_receive(state: Arc<Mutex<State>>, request: Request) -> Reply {
    start_receive_with_identity(state, request, std::path::Path::new(IDENTITY)).await
}

async fn start_receive_with_identity(
    state: Arc<Mutex<State>>,
    request: Request,
    identity_dir: &std::path::Path,
) -> Reply {
    let directory = request
        .directory
        .unwrap_or_else(|| PathBuf::from(DIRECTORY));
    let name = request.name.unwrap_or_else(|| "Omarchy".into());
    let seconds = request.seconds.unwrap_or(600);
    let ble_wake = request.ble_wake.unwrap_or(true);
    let once = request.once.unwrap_or(false);
    let contacts_only = request.contacts_only.unwrap_or(false);
    let visibility = if contacts_only {
        airdrop::VisibilityMode::ContactsOnly
    } else {
        airdrop::VisibilityMode::Everyone
    };
    let mut s = state.lock().await;
    if !airdrop::RECEIVE_SECONDS.contains(&seconds) {
        return Reply {
            ok: false,
            state: s.phase.clone(),
            message: airdrop::receive_seconds_error(),
            data: None,
        };
    }
    if contacts_only {
        match airdrop::has_apple_record(identity_dir) {
            Ok(true) => {}
            Ok(false) => {
                return Reply {
                    ok: false,
                    state: s.phase.clone(),
                    message:
                        "Contacts Only mode requires validation_record.cms in identity directory"
                            .into(),
                    data: None,
                };
            }
            Err(e) => {
                return Reply {
                    ok: false,
                    state: s.phase.clone(),
                    message: format!("invalid identity for Contacts Only: {e:#}"),
                    data: None,
                };
            }
        }
    }
    if s.task.as_ref().is_some_and(|t| !t.is_finished()) {
        return Reply {
            ok: true,
            state: s.phase.clone(),
            message: "already receiving".into(),
            data: None,
        };
    }
    s.phase = "starting".into();
    s.last_error = None;
    s.send_progress = None;
    let task_state = state.clone();
    s.task = Some(tokio::spawn(async move {
        let result = async {
            let mut radio = start_radio(seconds).await?;
            {
                task_state.lock().await.phase = "receiving".into();
            }
            let (approval_tx, mut approval_rx) = tokio::sync::mpsc::channel(8);
            let receive = airdrop::run(airdrop::Config {
                radio_managed: true,
                ble_wake,
                approval: Some(approval_tx),
                iface: "awdl0".into(),
                directory,
                identity: PathBuf::from(IDENTITY),
                name,
                port: 8771,
                seconds,
                once,
                notify: true,
                open_destination: false,
                visibility,
            });
            tokio::pin!(receive);
            let result = loop {
                tokio::select! {
                    result = &mut receive => break result,
                    Some(incoming) = approval_rx.recv() => {
                        let mut s = task_state.lock().await;
                        s.pending = Some(Pending { sender: incoming.sender, items: incoming.items, decision: incoming.decision });
                    }
                }
            };
            let _ = radio.kill().await;
            result
        }
        .await;
        let mut s = task_state.lock().await;
        s.phase = if result.is_ok() { "idle" } else { "error" }.into();
        s.task = None;
        if let Err(e) = result {
            tracing::error!(error=%e, "Airdrop-compatible receiver stopped");
            s.last_error = Some(format!("{e:#}"));
        }
    }));
    Reply {
        ok: true,
        state: s.phase.clone(),
        message: "receive window starting".into(),
        data: None,
    }
}

async fn stop(state: Arc<Mutex<State>>) -> Reply {
    let mut s = state.lock().await;
    if let Some(task) = s.task.take() {
        task.abort();
    }
    s.phase = "idle".into();
    s.pending = None;
    s.last_error = None;
    s.send_progress = None;
    Reply {
        ok: true,
        state: "idle".into(),
        message: "stopped".into(),
        data: None,
    }
}

async fn decide(state: Arc<Mutex<State>>, accepted: bool) -> Reply {
    let mut s = state.lock().await;
    let Some(pending) = s.pending.take() else {
        return Reply {
            ok: false,
            state: s.phase.clone(),
            message: "no transfer is waiting for approval".into(),
            data: None,
        };
    };
    let _ = pending.decision.send(accepted);
    Reply {
        ok: true,
        state: s.phase.clone(),
        message: if accepted {
            "transfer approved"
        } else {
            "transfer rejected"
        }
        .into(),
        data: None,
    }
}

/// How long the radio stays up for one discovery pass. It has to outlast
/// everything `discover` does after spawning it -- readiness polling, one probe,
/// and the whole browse -- or the radio and the wake expire mid-search, which is
/// exactly what a picked 30s did. Derived, not chosen.
const DISCOVER_SECONDS: u64 = DISCOVER_WORST_CASE.as_secs();

async fn discover(state: Arc<Mutex<State>>) -> Reply {
    let radio = {
        let s = state.lock().await;
        if s.task.as_ref().is_some_and(|t| !t.is_finished()) {
            if s.phase == "sending" {
                return Reply {
                    ok: false,
                    state: s.phase.clone(),
                    message: "cannot browse peers while sending".into(),
                    data: None,
                };
            }
            None
        } else {
            Some(match start_radio(DISCOVER_SECONDS).await {
                Ok(child) => child,
                Err(e) => {
                    return Reply {
                        ok: false,
                        state: state.lock().await.phase.clone(),
                        message: format!("start radio: {e:#}"),
                        data: None,
                    }
                }
            })
        }
    };
    // A sleeping iPhone keeps AWDL down until it sees an AirDrop wake beacon, and
    // the only other caller of this is the receive path. Without it here, no
    // sequence exists that wakes a phone and then sends to it: receiving holds the
    // daemon's single slot, so the send is refused while the wake is running.
    let wake = tokio::spawn(crate::advertise::broadcast(
        crate::advertise::airdrop_wake(),
        DISCOVER_SECONDS,
        100,
    ));
    let result = tokio::time::timeout(
        BROWSE_TIMEOUT,
        airdrop::peers::browse("awdl0", &PathBuf::from(IDENTITY), 8),
    )
    .await;
    wake.abort();
    if let Some(mut child) = radio {
        let _ = child.kill().await;
    }
    match result {
        Ok(Ok(peers)) => Reply {
            ok: true,
            state: state.lock().await.phase.clone(),
            message: format!("{} recipient(s)", peers.len()),
            data: Some(serde_json::to_value(peers).unwrap_or_default()),
        },
        Ok(Err(e)) => Reply {
            ok: false,
            state: state.lock().await.phase.clone(),
            message: format!("{e:#}"),
            data: None,
        },
        Err(e) => Reply {
            ok: false,
            state: state.lock().await.phase.clone(),
            message: format!("{e:#}"),
            data: None,
        },
    }
}

async fn start_send(state: Arc<Mutex<State>>, request: Request) -> Reply {
    let host = match request.host {
        Some(v) => v,
        None => {
            return Reply {
                ok: false,
                state: "idle".into(),
                message: "send requires host".into(),
                data: None,
            }
        }
    };
    let port = request.port.unwrap_or(8770);
    let name = request.name.unwrap_or_else(|| "Linux".into());
    let files = request.files;
    let links = request.links;
    let task_state = state.clone();
    {
        let mut s = state.lock().await;
        if s.task.as_ref().is_some_and(|t| !t.is_finished()) {
            return Reply {
                ok: false,
                state: s.phase.clone(),
                message: "another operation is active".into(),
                data: None,
            };
        }
        s.phase = "sending".into();
        s.last_error = None;
        s.send_progress = Some((0, 0));
        s.task = Some(tokio::spawn(async move {
            let result = async {
                let mut radio = start_radio(600).await?;
                let address = crate::discover::socket_target(&host, port).await?;
                let client = airdrop::send::Client::new(address, &PathBuf::from(IDENTITY))?;
                let receiver = client.discover().await?;
                let (ptx, mut prx) = tokio::sync::watch::channel((0u64, 0u64));
                let progress_state = task_state.clone();
                let pump = tokio::spawn(async move {
                    while prx.changed().await.is_ok() {
                        let val = *prx.borrow_and_update();
                        progress_state.lock().await.send_progress = Some(val);
                    }
                });
                let xfer = client
                    .transfer_with_progress(&name, files, links, Some(ptx))
                    .await;
                pump.abort();
                xfer?;
                let _ = radio.kill().await;
                Ok::<String, anyhow::Error>(receiver)
            }
            .await;
            let mut s = task_state.lock().await;
            s.phase = if result.is_ok() { "idle" } else { "error" }.into();
            s.send_progress = None;
            s.task = None;
            if let Err(e) = result {
                tracing::error!(error=%e, "Airdrop-compatible send failed");
                s.last_error = Some(format!("{e:#}"));
            }
        }));
    }
    Reply {
        ok: true,
        state: "sending".into(),
        message: "send started".into(),
        data: None,
    }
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

pub fn default_socket() -> PathBuf {
    PathBuf::from(SOCKET)
}

pub fn request(op: impl Into<String>) -> Request {
    Request {
        op: op.into(),
        host: None,
        port: None,
        name: None,
        directory: None,
        files: Vec::new(),
        links: Vec::new(),
        seconds: None,
        ble_wake: None,
        once: None,
        contacts_only: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn idle_state() -> Arc<Mutex<State>> {
        Arc::new(Mutex::new(State {
            phase: "idle".into(),
            task: None,
            pending: None,
            last_error: None,
            send_progress: None,
        }))
    }

    #[tokio::test]
    async fn start_receive_rejects_contacts_only_without_record() {
        let dir = tempfile::tempdir().unwrap();
        let state = idle_state();
        let mut req = request("receive");
        req.contacts_only = Some(true);
        let reply = start_receive_with_identity(state.clone(), req, dir.path()).await;
        assert!(!reply.ok);
        assert!(
            reply.message.contains("validation_record.cms"),
            "unexpected message: {}",
            reply.message
        );
        let s = state.lock().await;
        assert!(s.task.is_none());
        assert_eq!(s.phase, "idle");
    }

    #[tokio::test]
    async fn status_surfaces_last_error_and_send_progress() {
        let state = idle_state();
        {
            let mut s = state.lock().await;
            s.phase = "error".into();
            s.last_error = Some("peer timed out".into());
        }
        let err_reply = status_reply(&*state.lock().await);
        assert_eq!(err_reply.message, "peer timed out");
        assert!(err_reply.data.is_none());

        {
            let mut s = state.lock().await;
            s.phase = "sending".into();
            s.last_error = None;
            s.send_progress = Some((512, 1024));
        }
        let prog_reply = status_reply(&*state.lock().await);
        assert_eq!(prog_reply.message, "sending");
        assert_eq!(
            prog_reply.data,
            Some(serde_json::json!({"sent": 512, "total": 1024}))
        );
    }

    #[tokio::test]
    async fn discover_rejects_when_sending() {
        let state = idle_state();
        {
            let mut s = state.lock().await;
            s.phase = "sending".into();
            s.task = Some(tokio::spawn(async {
                tokio::time::sleep(Duration::from_secs(60)).await;
            }));
        }
        let reply = discover(state.clone()).await;
        assert!(!reply.ok);
        assert!(reply.message.contains("while sending"));
        let task = state.lock().await.task.take();
        if let Some(t) = task {
            t.abort();
        }
    }

    #[tokio::test]
    async fn start_receive_rejects_a_window_outside_the_allowed_range() {
        for seconds in [0, 3601] {
            let state = idle_state();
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
            assert!(s.task.is_none(), "{seconds}s started a receive task");
            assert_eq!(s.phase, "idle");
        }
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
        // The radio and the wake must outlast the search they exist for.
        assert!(
            Duration::from_secs(DISCOVER_SECONDS)
                >= RADIO_READY_TIMEOUT + crate::health::PROBE_TIMEOUT + BROWSE_TIMEOUT,
            "radio window {DISCOVER_SECONDS}s expires before readiness plus the browse"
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
}
