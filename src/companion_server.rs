//! Companion-Link server (`_companion-link._tcp.local.`) and Wayland clipboard
//! broadcaster (`0x0c` BLE Handoff TLV) for Linux -> Mac Universal Clipboard.

use anyhow::{Context, Result};
use mdns_sd::{ServiceDaemon, ServiceInfo};
use std::collections::HashMap;
use std::sync::Arc;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, BufReader};
use tokio::net::TcpListener;
use tokio::sync::Mutex;

use crate::advert::{HandoffBle, HandoffFlags, HandoffPayload};
use crate::clipboard_out;
use crate::companion::{PairVerifyServer, PairingIdentity};
use crate::companion_client::{read_packet, recv_opack, send_opack, write_packet, Pasteboard};
use crate::keystore::HandoffKey;
use crate::opack::Value;
use crate::pasteboard_archive;

const SERVICE_TYPE: &str = "_companion-link._tcp.local.";
/// Largest archive we serve inline; the peer rejects frames over 4 MiB.
const MAX_ARCHIVE_PAYLOAD: usize = 3 * 1024 * 1024;
/// Caps concurrently-authenticating connections so a busy or untrusted LAN
/// cannot exhaust sockets/memory by opening many Pair-Verify sessions at once.
const MAX_ACTIVE_CONNECTIONS: usize = 16;

/// Admit one connection against `limiter`, or `None` if the server is already
/// serving `MAX_ACTIVE_CONNECTIONS` peers. The returned permit must be held
/// for the connection's whole lifetime and dropped when it ends.
fn admit_connection(
    limiter: &Arc<tokio::sync::Semaphore>,
) -> Option<tokio::sync::OwnedSemaphorePermit> {
    limiter.clone().try_acquire_owned().ok()
}

/// Tracks the digest of the representation last written from a Mac pull
/// (`clipboard_out::written_digest`) so Linux -> Mac does not re-broadcast it.
pub type EchoGuard = Arc<Mutex<Option<[u8; 32]>>>;

/// The Continuity key id last seen authenticating a real advert from the Mac
/// (set by the scanner). The keystore holds every key iCloud has ever synced
/// to this Apple ID, not just the one currently live, and a real Mac rejects
/// a Handoff advert sealed under a key it does not currently trust; using
/// whichever key the Mac itself is seen using keeps us on the live one
/// without guessing which array slot that is.
pub type ActiveKeyId = Arc<Mutex<Option<String>>>;

/// Serve one Companion-Link peer over `stream` (`PairVerify M1..M4`, then
/// encrypted `_systemInfo` and `com.apple.handoff.payload-request`).
pub async fn serve_connection<S, F, Fut>(
    mut stream: S,
    identity: PairingIdentity,
    mut get_pasteboard: F,
) -> Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin,
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<Pasteboard>>,
{
    let pairing_id = identity.pairing_id.clone();
    let mut server = PairVerifyServer::new(identity);
    let m1 = read_packet(&mut stream)
        .await
        .context("server: reading PairVerify M1")?;
    let m2 = server
        .process_m1(&m1)
        .context("server: building PairVerify M2")?;
    write_packet(&mut stream, &m2)
        .await
        .context("server: sending PairVerify M2")?;
    let m3 = read_packet(&mut stream)
        .await
        .context("server: reading PairVerify M3")?;
    let (m4, mut channel) = server
        .process_m3(&m3)
        .context("server: verifying PairVerify M3")?;
    write_packet(&mut stream, &m4)
        .await
        .context("server: sending PairVerify M4")?;

    loop {
        let req = match recv_opack(&mut stream, &mut channel).await {
            Ok(v) => v,
            Err(e) => {
                tracing::debug!(error = %e, "companion-link peer closed session");
                break;
            }
        };
        let msg_type = req.get("_t").and_then(Value::as_u64);
        if msg_type != Some(2) {
            continue;
        }
        let xid = req.get("_x").and_then(Value::as_u64).unwrap_or(0);
        let req_id = req.get("_i").and_then(Value::as_str).unwrap_or("");

        let resp = match req_id {
            "_systemInfo" => build_system_info_response(xid, pairing_id.as_deref()),
            "com.apple.handoff.payload-request" => {
                let cmd = req
                    .get("_c")
                    .and_then(|c| c.get("rClientCommand"))
                    .and_then(Value::as_str)
                    .unwrap_or("pbpaste2");
                tracing::info!(cmd, "serving Universal Clipboard payload request to Mac");
                match get_pasteboard()
                    .await
                    .and_then(|pb| pasteboard_archive::encode_wrapper(&pb))
                {
                    Ok(archive) if archive.len() > MAX_ARCHIVE_PAYLOAD => {
                        tracing::warn!(bytes = archive.len(), "clipboard too large to serve");
                        error_response(xid, "Clipboard too large")
                    }
                    Ok(archive) => Value::dict([
                        ("_t", Value::Int(3)),
                        ("_x", Value::Int(xid)),
                        ("_rT", Value::Int(5)),
                        ("_c", Value::dict([("rActPayload", Value::Bytes(archive))])),
                    ]),
                    Err(e) => {
                        tracing::warn!(error = %format!("{e:#}"), "reading clipboard for Mac failed");
                        error_response(xid, "Clipboard read failed")
                    }
                }
            }
            other => {
                tracing::debug!(request_id = other, "unhandled companion-link request");
                error_response(xid, "No request handler")
            }
        };
        send_opack(&mut stream, &mut channel, &resp).await?;
    }
    Ok(())
}

fn error_response(xid: u64, message: &str) -> Value {
    Value::dict([
        ("_t", Value::Int(3)),
        ("_x", Value::Int(xid)),
        ("_ec", Value::Int(58822)), // -6714 kNotHandledErr
        ("_em", Value::Str(message.into())),
    ])
}

fn build_system_info_response(xid: u64, pairing_id: Option<&str>) -> Value {
    let mut content = vec![
        (
            Value::Str("name".into()),
            Value::Str("ac-dc (Linux)".into()),
        ),
        (Value::Str("model".into()), Value::Str("ac-dc,Linux".into())),
        (
            Value::Str("osVersion".into()),
            Value::Str(env!("CARGO_PKG_VERSION").into()),
        ),
        (Value::Str("_sv".into()), Value::Str("715.2".into())),
        (Value::Str("_bf".into()), Value::Int(0)),
    ];
    if let Some(id) = pairing_id {
        content.push((Value::Str("_i".into()), Value::Str(id.into())));
        content.push((Value::Str("_idsID".into()), Value::Str(id.into())));
        content.push((Value::Str("_spID".into()), Value::Str(id.into())));
    }
    Value::dict([
        ("_t", Value::Int(3)),
        ("_x", Value::Int(xid)),
        ("_c", Value::Dict(content)),
    ])
}

/// Publish `_companion-link._tcp.local.` over LAN mDNS and serve incoming
/// `PairVerify` + `com.apple.handoff.payload-request` connections.
pub async fn run_server(
    identity: PairingIdentity,
    port: u16,
    ble_addr: Option<String>,
) -> Result<()> {
    let listener = TcpListener::bind(("0.0.0.0", port))
        .await
        .with_context(|| format!("binding companion-link server on port {port}"))?;
    let local_port = listener.local_addr()?.port();

    // Cleans up on every exit path (an accept error's `?`, pause dropping this
    // future, a failed or half-done `register`, or the normal shutdown break
    // below): mdns-sd's worker keeps running, and advertising once registered,
    // until explicitly stopped, so the guard must exist before the first
    // fallible step that follows `ServiceDaemon::new`.
    let mut mdns_registration = MdnsRegistration {
        mdns: ServiceDaemon::new().context("starting mDNS daemon for companion-link")?,
        fullname: None,
    };
    let mut props = HashMap::new();
    props.insert("rpMd".into(), "MacBookPro18,3".into());
    props.insert("rpVr".into(), "715.2".into());
    props.insert("rpFl".into(), "0x20000".into());
    props.insert("rpHN".into(), "ac-dc".into());
    // Skip `rpAD` when `device_irk` is unset (all zeros, e.g. SessionPaired
    // identities from `ac-dc pair`).
    if identity.device_irk != [0u8; 16] {
        if let Some(addr_bytes) = ble_addr
            .as_deref()
            .map(|ba| {
                ba.split(':')
                    .filter_map(|b| u8::from_str_radix(b, 16).ok())
                    .collect::<Vec<u8>>()
            })
            .filter(|b| b.len() == 6)
        {
            let hash =
                siphasher::sip::SipHasher::new_with_key(&identity.device_irk).hash(&addr_bytes);
            props.insert("rpAD".into(), hex::encode(&hash.to_be_bytes()[..6]));
        }
    }
    if let Some(ba) = ble_addr {
        props.insert("rpBA".into(), ba);
    }
    tracing::debug!(txt = %txt_summary(&props), "companion-link mDNS TXT record");
    let host_label = "ac-dc.local.";
    let svc_info = ServiceInfo::new(
        SERVICE_TYPE,
        crate::discover::OWN_INSTANCE,
        host_label,
        (),
        local_port,
        Some(props),
    )
    .context("building companion-link mDNS ServiceInfo")?
    .enable_addr_auto();
    let fullname = svc_info.get_fullname().to_string();
    // Set before registering: `register` can enqueue the service and still
    // return an error, and the drop must then unregister it.
    mdns_registration.fullname = Some(fullname.clone());
    mdns_registration
        .mdns
        .register(svc_info)
        .context("registering _companion-link._tcp.local.")?;
    tracing::info!(port = local_port, instance = %fullname, "companion-link server listening");

    let active_connections = Arc::new(tokio::sync::Semaphore::new(MAX_ACTIVE_CONNECTIONS));
    loop {
        tokio::select! {
            accepted = listener.accept() => {
                let (sock, peer_addr) = accepted?;
                let Some(permit) = admit_connection(&active_connections) else {
                    tracing::debug!(%peer_addr, "rejecting companion-link connection: too many active connections");
                    continue;
                };
                sock.set_nodelay(true).ok();
                tracing::debug!(%peer_addr, "accepted companion-link connection");
                let id = identity.clone();
                tokio::spawn(async move {
                    let _permit = permit;
                    if let Err(e) = serve_connection(sock, id, clipboard_out::read_clipboard).await {
                        tracing::debug!(%peer_addr, error = %format!("{e:#}"), "companion-link client ended");
                    }
                });
            }
            _ = crate::shutdown() => return Ok(()),
        }
    }
}

/// Unregisters and shuts down the mDNS worker on drop, so the service cannot
/// outlive `run_server` no matter which path it exits through.
struct MdnsRegistration {
    mdns: ServiceDaemon,
    /// Set once a registration may have been enqueued; `None` before that.
    fullname: Option<String>,
}

impl Drop for MdnsRegistration {
    fn drop(&mut self) {
        if let Some(fullname) = &self.fullname {
            let _ = self.mdns.unregister(fullname);
        }
        let _ = self.mdns.shutdown();
    }
}

/// TXT keys a real Apple device publishes; `absent=` lists the ones we omit so
/// a Mac-side comparison shows what is missing. Identifying values are never logged.
const APPLE_TXT_KEYS: [&str; 6] = ["rpAD", "rpBA", "rpHA", "rpHI", "rpMac", "rpHN"];

/// One-line view of a companion-link TXT record: plain values for the fields
/// we set, only the length for device-identifying ones (`rpBA`, `rpAD`).
fn txt_summary(props: &HashMap<String, String>) -> String {
    let mut keys: Vec<_> = props.keys().collect();
    keys.sort();
    let mut parts: Vec<String> = keys
        .into_iter()
        .map(|k| match k.as_str() {
            "rpBA" | "rpAD" => format!("{k}=<len {}>", props[k].len()),
            _ => format!("{k}={}", props[k]),
        })
        .collect();
    let missing: Vec<&str> = APPLE_TXT_KEYS
        .into_iter()
        .filter(|k| !props.contains_key(*k))
        .collect();
    parts.push(format!("absent=[{}]", missing.join(",")));
    parts.join(" ")
}

/// Aborts the wrapped task when dropped, so a stale or leaked advert cannot outlive its watcher.
struct AbortOnDrop(tokio::task::JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Checks `digest` against the digest recorded for the last successful Mac
/// pull, consuming that record once its suppression window has passed: a
/// non-matching digest proves the local clipboard moved on, so a later
/// coincidental repeat of the old digest (e.g. the user re-copying the same
/// item later) must broadcast normally instead of staying suppressed.
async fn is_echo_of_last_pull(echo_guard: &EchoGuard, digest: &[u8; 32]) -> bool {
    let mut guard = echo_guard.lock().await;
    if guard.as_ref() == Some(digest) {
        return true;
    }
    *guard = None;
    false
}

/// `0x08` (clipboard available) | `0x10` (pasteboard version, seen set on
/// real captured Mac adverts; ours only ever sent `0x08` before this).
const HANDOFF_FLAGS: u8 = 0x08 | 0x10;

/// Seals one Handoff BLE TLV for `activity_hash` under `key` at `counter`.
fn seal_handoff_tlv(key: &HandoffKey, activity_hash: [u8; 7], counter: u16) -> Result<Vec<u8>> {
    let payload = HandoffPayload {
        status: 0x00,
        activity_hash,
        flags: HandoffFlags::from_byte(HANDOFF_FLAGS),
    };
    HandoffBle::seal(&key.key, counter.to_le_bytes(), &payload)
}

/// Logs `tlv` and (re)spawns the BLE broadcast task, replacing (and thereby
/// aborting) whatever advert `adv_task` was holding.
fn log_and_broadcast(
    adv_task: &mut Option<AbortOnDrop>,
    key_index: usize,
    key_id: String,
    keys_total: usize,
    counter: u16,
    tlv: Vec<u8>,
) {
    *adv_task = None;
    tracing::debug!(
        key_index,
        keys_total,
        status = format_args!("{:#04x}", tlv[2]),
        flags = format_args!("{HANDOFF_FLAGS:#04x}"),
        counter,
        tlv_len = tlv.len(),
        tlv_hex = %hex::encode(&tlv),
        "0x0c advert content"
    );
    *adv_task = Some(AbortOnDrop(tokio::spawn(async move {
        tracing::info!(key = %key_id, counter, "broadcasting 0x0c Universal Clipboard BLE advert");
        if let Err(e) = crate::advertise::broadcast(tlv, 3600, 100).await {
            tracing::warn!(error = %format!("{e:#}"), "BLE 0x0c broadcast failed");
        }
    })));
}

/// Spawns `wl-paste --watch printf changed\n`, returning the child (so its
/// liveness can be checked and it can be killed on respawn) and a line
/// reader over its stdout.
fn spawn_wl_paste_watch() -> Result<(
    tokio::process::Child,
    tokio::io::Lines<BufReader<tokio::process::ChildStdout>>,
)> {
    let mut child = tokio::process::Command::new("wl-paste")
        .args(["--watch", "printf", "changed\\n"])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true)
