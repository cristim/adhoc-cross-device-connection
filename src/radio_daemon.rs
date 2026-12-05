//! Minimal root-only AWDL radio broker (`/run/ac-dc/radio.sock`) for the user-scoped `ac-dc` daemon.
use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};
use std::{
    future::Future,
    path::{Path, PathBuf},
    pin::Pin,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::{UnixListener, UnixStream},
    sync::Mutex,
};

pub const DEFAULT_SOCKET: &str = "/run/ac-dc/radio.sock";
const RADIO_READY_TIMEOUT: Duration = Duration::from_secs(10);
const RADIO_STOP_GRACE: Duration = Duration::from_secs(1);
const MAX_REQUEST_BYTES: usize = 4096;
const MAX_ACTIVE_CLIENTS: usize = 16;
const IDLE_READ_TIMEOUT: Duration = Duration::from_secs(5);

type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

#[derive(Debug, Deserialize, Serialize)]
pub struct RadioRequest {
    pub op: String,
    #[serde(default)]
    pub seconds: Option<u64>,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct RadioReply {
    pub ok: bool,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lines: Option<Vec<String>>,
}

pub trait RadioChild: Send + Sync {
    fn renew(&mut self) -> BoxFuture<'_, Result<()>>;
    fn stop(&mut self) -> BoxFuture<'_, ()>;
    fn exited(&mut self) -> bool;
}

pub trait RadioBackend: Send + Sync {
    fn spawn_discoverable(&self, seconds: u64) -> BoxFuture<'_, Result<Box<dyn RadioChild>>>;
    fn run_events(&self, seconds: u64) -> BoxFuture<'_, Result<Vec<String>>>;
}

struct ChildProcess {
    child: tokio::process::Child,
}

impl RadioChild for ChildProcess {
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

    fn exited(&mut self) -> bool {
        !matches!(self.child.try_wait(), Ok(None))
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

struct ProdRadioBackend;

impl RadioBackend for ProdRadioBackend {
    fn spawn_discoverable(&self, seconds: u64) -> BoxFuture<'_, Result<Box<dyn RadioChild>>> {
        Box::pin(async move {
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
                    return Ok(Box::new(ChildProcess { child }) as Box<dyn RadioChild>);
                }
                if tokio::time::Instant::now() >= deadline {
                    let mut handle = ChildProcess { child };
                    handle.stop().await;
                    anyhow::bail!("AWDL radio did not become ready within 10 seconds");
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        })
    }

    fn run_events(&self, seconds: u64) -> BoxFuture<'_, Result<Vec<String>>> {
        Box::pin(async move {
            let output = tokio::process::Command::new("/usr/bin/awdlctl")
                .args(["events", "--seconds", &seconds.to_string()])
                .kill_on_drop(true)
                .output()
                .await
                .context("capture AWDL discovery events")?;
            ensure!(
                output.status.success(),
                "awdlctl events failed: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            );
            Ok(String::from_utf8_lossy(&output.stdout)
                .lines()
                .map(String::from)
                .collect())
        })
    }
}

#[cfg(unix)]
fn wheel_gid() -> Option<u32> {
    let name = c"wheel";
    let grp = unsafe { libc::getgrnam(name.as_ptr()) };
    if grp.is_null() {
        None
    } else {
        Some(unsafe { (*grp).gr_gid })
    }
}

pub async fn run(socket: PathBuf) -> Result<()> {
    run_with_backend(socket, Arc::new(ProdRadioBackend)).await
}

async fn run_with_backend(socket: PathBuf, backend: Arc<dyn RadioBackend>) -> Result<()> {
    if let Some(parent) = socket.parent() {
        tokio::fs::create_dir_all(parent).await?;
    }
    let _ = tokio::fs::remove_file(&socket).await;
    let listener =
        UnixListener::bind(&socket).with_context(|| format!("bind {}", socket.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o660))?;
        if unsafe { libc::geteuid() } == 0 {
            if let Some(gid) = wheel_gid() {
                let meta = std::fs::metadata(&socket)?;
                if meta.gid() != gid {
                    let raw = std::ffi::CString::new(socket.as_os_str().as_encoded_bytes())?;
                    let rc = unsafe { libc::chown(raw.as_ptr(), 0, gid) };
                    if rc != 0 {
                        anyhow::bail!(
                            "set radio socket group: {}",
                            std::io::Error::last_os_error()
                        );
                    }
                }
            }
        }
    }

    let lease: LeaseSlot = Arc::new(Mutex::new(None));
    let clients = Arc::new(tokio::sync::Semaphore::new(MAX_ACTIVE_CLIENTS));
    tracing::info!(path = %socket.display(), "ac-dc radio daemon listening");
    loop {
        let (stream, _) = listener.accept().await?;
        let Ok(permit) = clients.clone().try_acquire_owned() else {
            tracing::warn!("rejecting radio broker client: too many active connections");
            continue;
        };
        let backend = backend.clone();
        let lease = lease.clone();
        tokio::spawn(async move {
            let _permit = permit;
            if let Err(e) = handle_client(stream, backend, lease).await {
                tracing::debug!(error = %e, "radio client disconnected");
            }
        });
    }
}

struct Lease {
    id: u64,
    child: Box<dyn RadioChild>,
}

type LeaseSlot = Arc<Mutex<Option<Lease>>>;

static NEXT_LEASE_ID: AtomicU64 = AtomicU64::new(1);

async fn drop_exited_lease(slot: &mut Option<Lease>) {
    if slot.as_mut().is_some_and(|l| l.child.exited()) {
        if let Some(mut dead) = slot.take() {
            dead.child.stop().await;
        }
    }
}

async fn release_lease(lease: &LeaseSlot, owned: &mut Option<u64>) {
    let Some(id) = owned.take() else { return };
    let mut guard = lease.lock().await;
    if guard.as_ref().is_some_and(|l| l.id == id) {
        if let Some(mut l) = guard.take() {
            l.child.stop().await;
        }
    }
}

async fn handle_client(
    stream: UnixStream,
    backend: Arc<dyn RadioBackend>,
    lease: LeaseSlot,
) -> Result<()> {
    let mut owned = None;
    let result = serve_client(stream, backend, &lease, &mut owned).await;
    release_lease(&lease, &mut owned).await;
    result
}

async fn read_bounded_line<R: tokio::io::AsyncBufRead + Unpin>(
    reader: &mut R,
    max_bytes: usize,
) -> Result<Option<String>> {
    let mut buf = Vec::new();
    loop {
        let chunk = reader.fill_buf().await?;
        if chunk.is_empty() {
            if buf.is_empty() {
                return Ok(None);
            }
            break;
        }
        if let Some(pos) = chunk.iter().position(|&b| b == b'\n') {
            ensure!(
                buf.len() + pos < max_bytes,
                "radio daemon request exceeds {max_bytes} bytes"
            );
            buf.extend_from_slice(&chunk[..=pos]);
            reader.consume(pos + 1);
            break;
        }
        ensure!(
            buf.len() + chunk.len() <= max_bytes,
            "radio daemon request exceeds {max_bytes} bytes"
        );
        buf.extend_from_slice(chunk);
        let len = chunk.len();
        reader.consume(len);
    }
    Ok(Some(
        String::from_utf8(buf).context("radio daemon request is not valid UTF-8")?,
    ))
}

async fn serve_client(
    stream: UnixStream,
    backend: Arc<dyn RadioBackend>,
    lease: &LeaseSlot,
    owned: &mut Option<u64>,
) -> Result<()> {
    let (read, mut write) = stream.into_split();
    let mut reader = BufReader::new(read);

    loop {
        // Lease owners legitimately stay idle between `start` and `renew`/`stop`,
        // but we wake periodically to verify the lease is still live and owned
        // so exited or replaced leases release their client slot promptly.
        if let Some(id) = *owned {
            loop {
                match tokio::time::timeout(IDLE_READ_TIMEOUT, reader.fill_buf()).await {
                    Ok(Ok([])) => return Ok(()),
                    Ok(Ok(_)) => break,
                    Ok(Err(e)) => return Err(e.into()),
                    Err(_) => {
                        let mut guard = lease.lock().await;
                        drop_exited_lease(&mut guard).await;
                        if !guard.as_ref().is_some_and(|l| l.id == id) {
                            *owned = None;
                            return Ok(());
                        }
                    }
                }
            }
        }
        let Some(line) = tokio::time::timeout(
            IDLE_READ_TIMEOUT,
            read_bounded_line(&mut reader, MAX_REQUEST_BYTES),
        )
        .await
        .context("radio daemon request read timed out")??
        else {
            return Ok(());
        };
        let req: RadioRequest =
            serde_json::from_str(line.trim()).context("invalid radio daemon request")?;
        let reply = match req.op.as_str() {
            "start" => {
                let seconds = req.seconds.unwrap_or(600).clamp(1, 3600);
                let mut guard = lease.lock().await;
                drop_exited_lease(&mut guard).await;
                if guard.is_some() {
                    RadioReply {
                        ok: false,
                        message: "radio lease already active".into(),
                        lines: None,
                    }
                } else {
                    match backend.spawn_discoverable(seconds).await {
                        Ok(child) => {
                            let id = NEXT_LEASE_ID.fetch_add(1, Ordering::Relaxed);
                            *guard = Some(Lease { id, child });
                            *owned = Some(id);
                            RadioReply {
                                ok: true,
                                message: "radio ready".into(),
                                lines: None,
                            }
                        }
                        Err(e) => RadioReply {
                            ok: false,
                            message: format!("{e:#}"),
                            lines: None,
                        },
                    }
                }
            }
            "renew" => {
                let mut guard = lease.lock().await;
                drop_exited_lease(&mut guard).await;
                match guard.as_mut() {
                    Some(l) if Some(l.id) == *owned => match l.child.renew().await {
                        Ok(()) => RadioReply {
                            ok: true,
                            message: "radio renewed".into(),
                            lines: None,
