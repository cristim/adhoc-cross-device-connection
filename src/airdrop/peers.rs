use anyhow::{Context, Result};
use std::{collections::BTreeMap, net::SocketAddr, path::Path, time::Duration};
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct Peer {
    pub name: String,
    pub instance: String,
    pub address: SocketAddr,
}
/// `awdlctl` writes the service records it decoded from AWDL management frames
/// here, refreshing the file while a discoverable window runs.
const FIRMWARE_PEERS: &str = "/run/brcmfmac-awdl/airdrop-peers.json";
/// Records older than this are refused, so a stale file cannot resurrect a peer
/// that has since gone away.
const FIRMWARE_MAX_AGE: u64 = 30;

/// Endpoints from one `awdlctl` service-record file, empty when the file is older
/// than [`FIRMWARE_MAX_AGE`]. `now` is unix seconds.
fn firmware_peers(bytes: &[u8], now: u64, iface: &str) -> Result<Vec<(SocketAddr, String)>> {
    let Ok(value) = serde_json::from_slice::<serde_json::Value>(bytes) else {
        return Ok(Vec::new());
    };
    if !value["timestamp"]
        .as_u64()
        .is_some_and(|t| t <= now && now - t <= FIRMWARE_MAX_AGE)
    {
        return Ok(Vec::new());
    }
    let mut found = Vec::new();
    for p in value["peers"].as_array().into_iter().flatten() {
        let (Some(host), Some(port)) = (
            p["host"].as_str(),
            p["port"].as_u64().filter(|n| *n > 0 && *n <= 65535),
        ) else {
            continue;
        };
        let Ok(ip) = host.parse::<std::net::Ipv6Addr>() else {
            continue;
        };
        if !ip.is_unicast_link_local() {
            continue;
        }
        let mut a = crate::discover::scope_address(ip.into(), iface)?;
        a.set_port(port as u16);
        found.push((
            a,
            p["instance"]
                .as_str()
                .unwrap_or("Airdrop-compatible")
                .into(),
        ));
    }
    Ok(found)
}

/// Poll `path` until it holds fresh records or `deadline` passes. `awdlctl` writes
/// the file only once it has decoded service records, so the first read routinely
/// comes too early; a single read made discovery succeed or fail by timing.
async fn firmware_peers_within(
    path: &std::path::Path,
    iface: &str,
    deadline: tokio::time::Instant,
    own_ip: Option<std::net::IpAddr>,
    own_id: Option<&str>,
    skip: &std::collections::BTreeSet<SocketAddr>,
) -> Result<Vec<(SocketAddr, String)>> {
    loop {
        if let Ok(bytes) = tokio::fs::read(path).await {
            let mut found: BTreeMap<SocketAddr, String> =
                firmware_peers(&bytes, unix_now()?, iface)?
                    .into_iter()
                    .collect();
            drop_own(&mut found, own_ip, own_id);
            found.retain(|addr, _| !skip.contains(addr));
            if !found.is_empty() {
                return Ok(found.into_iter().collect());
            }
        }
        if tokio::time::Instant::now() >= deadline {
            return Ok(Vec::new());
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

fn unix_now() -> Result<u64> {
    Ok(std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .as_secs())
}

struct Browse(mdns_sd::ServiceDaemon);
impl Drop for Browse {
    fn drop(&mut self) {
        let _ = self.0.shutdown();
    }
}
const MAX_INSTANCE_LEN: usize = 128;

pub(crate) fn sanitize_instance(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .filter(|c| !c.is_control())
        .take(MAX_INSTANCE_LEN)
        .collect();
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        "Airdrop-compatible".to_string()
    } else {
        trimmed.to_string()
    }
}

pub async fn browse(iface: &str, identity: &Path, seconds: u64) -> Result<Vec<Peer>> {
    super::identity(identity).context("load Pair-Verify identity")?;
    let d = Browse(mdns_sd::ServiceDaemon::new().context("create mDNS browser")?);
    d.0.disable_interface(mdns_sd::IfKind::All)
        .context("disable mDNS interfaces")?;
    d.0.enable_interface(iface)
        .with_context(|| format!("enable mDNS on {iface}"))?;
    let rx =
        d.0.browse("_airdrop._tcp.local.")
            .context("browse _airdrop._tcp.local")?;
    let end = tokio::time::Instant::now() + Duration::from_secs(seconds);
    let mut candidates = BTreeMap::new();
    while let Ok(Ok(event)) = tokio::time::timeout_at(end, rx.recv_async()).await {
        if let mdns_sd::ServiceEvent::ServiceResolved(info) = event {
            for ip in info.get_addresses() {
                if !matches!(ip,std::net::IpAddr::V6(v) if v.is_unicast_link_local()) {
                    continue;
                }
                let mut address = crate::discover::scope_address(*ip, iface)?;
                address.set_port(info.get_port());
                candidates.insert(address, info.get_fullname().to_string());
            }
        }
    }
    // Fast path: probe mDNS + any already-fresh firmware records first.
    let own_ip = own_link_local().await;
    let own_id = super::service_id(identity).ok();
    if let Ok(bytes) = tokio::fs::read(FIRMWARE_PEERS).await {
        candidates.extend(firmware_peers(&bytes, unix_now()?, iface)?);
    }
    drop_own(&mut candidates, own_ip, own_id.as_deref());
    let mut probed = std::collections::BTreeSet::new();
    let initial_batch = take_probe_batch(&candidates, &mut probed);
    let mut peers = probe_candidates(initial_batch, identity).await;

    // If no initial candidate answered `/Discover`, poll firmware records first
    // and probe any newly discovered endpoints; only skip the AWDL event
    // capture if at least one late firmware candidate actually answers.
    if peers.is_empty() {
        // Start from the mDNS candidates that were not dispatched yet (more
        // than MAX_PROBES were found), so overflow endpoints get their round.
        let mut late_fw = candidates;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(seconds);
        late_fw.extend(
            firmware_peers_within(
                std::path::Path::new(FIRMWARE_PEERS),
                iface,
                deadline,
                own_ip,
                own_id.as_deref(),
                &probed,
            )
            .await?,
        );
        drop_own(&mut late_fw, own_ip, own_id.as_deref());
        let fw_batch = take_probe_batch(&late_fw, &mut probed);
        if !fw_batch.is_empty() {
            peers.extend(probe_candidates(fw_batch, identity).await);
        }
        if peers.is_empty() {
            let mut event_candidates = BTreeMap::new();
            let lines = if unsafe { libc::geteuid() } == 0 {
                let output = tokio::process::Command::new("/usr/bin/awdlctl")
                    .args(["events", "--seconds", &seconds.to_string()])
                    .output()
                    .await
                    .context("capture AWDL discovery events")?;
                if output.status.success() {
                    String::from_utf8_lossy(&output.stdout)
                        .lines()
                        .map(String::from)
                        .collect()
                } else {
                    tracing::debug!(status = ?output.status, "AWDL event fallback unavailable");
                    Vec::new()
                }
            } else {
                events_via_broker(Path::new(crate::radio_daemon::DEFAULT_SOCKET), seconds).await?
            };
            for line in lines {
                let Ok(event) = serde_json::from_str::<serde_json::Value>(&line) else {
                    continue;
                };
                let Some(host) = event["host"].as_str() else {
                    continue;
                };
                let Ok(ip) = host
                    .split('%')
                    .next()
                    .unwrap_or(host)
                    .parse::<std::net::Ipv6Addr>()
                else {
                    continue;
                };
                if !ip.is_unicast_link_local() {
                    continue;
                }
                for service in event["frame"]["services"].as_array().into_iter().flatten() {
                    if service["name"]
                        .as_str()
                        .is_none_or(|name| !name.ends_with("._airdrop._tcp.local"))
                    {
                        continue;
                    }
                    let Some(port) = service["port"].as_u64().filter(|p| *p > 0 && *p <= 65535)
                    else {
                        continue;
                    };
                    let mut address = crate::discover::scope_address(ip.into(), iface)?;
                    address.set_port(port as u16);
                    event_candidates.insert(
                        address,
                        service["name"]
                            .as_str()
                            .unwrap_or("Airdrop-compatible")
                            .into(),
                    );
                }
            }
            drop_own(&mut event_candidates, own_ip, own_id.as_deref());
            let ev_batch = take_probe_batch(&event_candidates, &mut probed);
            tracing::debug!(
                count = ev_batch.len(),
                "AWDL event fallback yielded candidates"
            );
            peers.extend(probe_candidates(ev_batch, identity).await);
        }
    }
    peers.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(peers)
}

const MAX_PROBES: usize = 32;

/// Select up to [`MAX_PROBES`] unprobed endpoints and mark only those
/// dispatched addresses in `probed`, leaving overflow candidates eligible for
/// later fallback rounds.
fn take_probe_batch(
    candidates: &BTreeMap<SocketAddr, String>,
    probed: &mut std::collections::BTreeSet<SocketAddr>,
) -> BTreeMap<SocketAddr, String> {
    let mut batch = BTreeMap::new();
    for (address, instance) in candidates {
        if batch.len() >= MAX_PROBES {
            break;
        }
        if probed.insert(*address) {
            batch.insert(*address, instance.clone());
        }
    }
    batch
}

async fn probe_candidates(candidates: BTreeMap<SocketAddr, String>, identity: &Path) -> Vec<Peer> {
    let mut work = tokio::task::JoinSet::new();
    for (address, instance) in candidates.into_iter().take(MAX_PROBES) {
        let id = identity.to_owned();
        work.spawn(async move {
            let name = tokio::time::timeout(
                Duration::from_secs(8),
                super::send::Client::new(address, &id)?.discover(),
            )
            .await??;
            Ok::<_, anyhow::Error>(Peer {
                name,
                instance: sanitize_instance(&instance),
                address,
            })
        });
    }
    let mut peers = Vec::new();
    while let Some(result) = work.join_next().await {
        match result {
            Ok(Ok(peer)) => peers.push(peer),
            Ok(Err(error)) => {
                tracing::debug!(error=%format!("{error:#}"),"Airdrop-compatible candidate unavailable")
            }
            Err(error) => tracing::warn!(%error,"Airdrop-compatible discovery task failed"),
        }
    }
    peers
}

async fn own_link_local() -> Option<std::net::IpAddr> {
    let state = crate::health::radio().await.ok()?;
    state["link_local"].as_str()?.parse().ok()
}

fn drop_own(
    candidates: &mut BTreeMap<SocketAddr, String>,
    own_ip: Option<std::net::IpAddr>,
    own_id: Option<&str>,
) {
    if let Some(own) = own_ip {
        candidates.retain(|address, _| address.ip() != own);
    }
    if let Some(id) = own_id {
        candidates.retain(|_, inst| !is_own_instance(inst, id));
    }
}

async fn events_via_broker(socket: &Path, seconds: u64) -> Result<Vec<String>> {
    crate::radio_daemon::fetch_events(socket, seconds)
        .await
        .context("AWDL event fallback via radio daemon")
}

fn is_own_instance(instance: &str, own_id: &str) -> bool {
    instance == own_id || instance.starts_with(&format!("{own_id}."))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_instance_strips_controls_and_bounds_length() {
        assert_eq!(sanitize_instance("  \x00\n\t  "), "Airdrop-compatible");
        assert_eq!(sanitize_instance("Mac\nBook\tPro"), "MacBookPro");
        let long = "a".repeat(300);
        assert_eq!(sanitize_instance(&long).len(), MAX_INSTANCE_LEN);
    }

    #[test]
    fn own_announcement_alone_leaves_no_candidates() {
        let own_addr: SocketAddr = "[fe80::1%2]:8771".parse().unwrap();
        let peer_addr: SocketAddr = "[fe80::2%2]:8771".parse().unwrap();
        let mut by_ip = BTreeMap::from([(own_addr, "whatever".to_string())]);
        drop_own(&mut by_ip, Some(own_addr.ip()), None);
        assert!(by_ip.is_empty());
        let mut by_id = BTreeMap::from([(peer_addr, "aabbccddeeff._airdrop._tcp.local.".into())]);
        drop_own(&mut by_id, None, Some("aabbccddeeff"));
        assert!(by_id.is_empty());
        let mut other = BTreeMap::from([(peer_addr, "112233445566._airdrop._tcp.local.".into())]);
        drop_own(&mut other, Some(own_addr.ip()), Some("aabbccddeeff"));
        assert_eq!(other.len(), 1);
    }

    #[test]
    fn take_probe_batch_records_only_dispatched_endpoints() {
        let mut candidates = BTreeMap::new();
        for i in 1u16..=35 {
            let addr: SocketAddr = format!("[fe80::{i:x}%2]:8771").parse().unwrap();
            candidates.insert(addr, format!("peer-{i}"));
        }
        let mut probed = std::collections::BTreeSet::new();
        let first = take_probe_batch(&candidates, &mut probed);
        assert_eq!(first.len(), MAX_PROBES);
        assert_eq!(probed.len(), MAX_PROBES);
        // The 3 overflow endpoints remain unprobed and are picked up on a later round.
        let second = take_probe_batch(&candidates, &mut probed);
        assert_eq!(second.len(), 3);
        assert_eq!(probed.len(), 35);
    }

    #[tokio::test]
    async fn broker_failure_is_an_error_not_an_empty_list() {
        let dir = tempfile::tempdir().unwrap();
        let err = events_via_broker(&dir.path().join("absent.sock"), 1)
            .await
            .unwrap_err();
        assert!(format!("{err:#}").contains("AWDL event fallback via radio daemon"));
    }

    #[test]
    fn filters_own_service_id_instances() {
        let own = "aabbccddeeff";
        assert!(super::is_own_instance(own, own));
        assert!(super::is_own_instance(
            "aabbccddeeff._airdrop._tcp.local.",
            own
        ));
        assert!(!super::is_own_instance(
            "112233445566._airdrop._tcp.local.",
            own
        ));
    }

    fn file(timestamp: u64) -> Vec<u8> {
        format!(
            r#"{{"peers":[{{"host":"fe80::c897:44ff:fe50:6963","instance":"a._airdrop._tcp.local","port":8770}}],"timestamp":{timestamp}}}"#
        )
        .into_bytes()
    }

    // `lo` stands in for awdl0: scope_address only needs an interface that exists.
    const IFACE: &str = "lo";

    // The race the single read lost: the file is stale when discovery first looks
    // and only becomes fresh afterwards. Pre-fix this returned no peers.
    #[tokio::test]
    async fn a_file_that_turns_fresh_after_the_first_read_is_still_picked_up() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("airdrop-peers.json");
        std::fs::write(&path, file(unix_now().unwrap() - FIRMWARE_MAX_AGE - 60)).unwrap();

        let writer = {
            let path = path.clone();
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(700)).await;
                std::fs::write(&path, file(unix_now().unwrap())).unwrap();
            })
        };

        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        let skip = std::collections::BTreeSet::new();
        let found = firmware_peers_within(&path, IFACE, deadline, None, None, &skip)
            .await
            .unwrap();
        writer.await.unwrap();

        assert_eq!(found.len(), 1, "the refreshed file was never picked up");
        assert_eq!(found[0].0.port(), 8770);
    }

    #[tokio::test]
    async fn a_file_that_never_refreshes_gives_up_at_the_deadline() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("airdrop-peers.json");
        std::fs::write(&path, file(unix_now().unwrap() - FIRMWARE_MAX_AGE - 60)).unwrap();
        let deadline = tokio::time::Instant::now() + Duration::from_millis(600);
        let skip = std::collections::BTreeSet::new();
        assert!(
            firmware_peers_within(&path, IFACE, deadline, None, None, &skip)
                .await
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn a_fresh_service_record_file_yields_its_peer() {
        let now = 1_789_944_322;
        let found = firmware_peers(&file(now - 5), now, IFACE).unwrap();
        assert_eq!(found.len(), 1, "fresh file was not accepted");
        assert_eq!(found[0].0.port(), 8770);
        assert_eq!(found[0].1, "a._airdrop._tcp.local");
    }

    #[test]
    fn a_stale_file_cannot_resurrect_a_peer_that_has_gone() {
        let now = 1_789_944_322;
        let stale = now - FIRMWARE_MAX_AGE - 1;
        assert!(firmware_peers(&file(stale), now, IFACE).unwrap().is_empty());
    }

    #[test]
    fn a_timestamp_from_the_future_is_refused() {
        let now = 1_789_944_322;
        assert!(firmware_peers(&file(now + 60), now, IFACE)
            .unwrap()
            .is_empty());
    }

    #[test]
    fn malformed_or_routable_records_are_skipped_without_failing() {
        let now = 1_789_944_322;
        assert!(firmware_peers(b"not json", now, IFACE).unwrap().is_empty());
        let routable = format!(
            r#"{{"peers":[{{"host":"2001:db8::1","instance":"a","port":8770}}],"timestamp":{now}}}"#
        );
        assert!(firmware_peers(routable.as_bytes(), now, IFACE)
            .unwrap()
            .is_empty());
        let zero_port = format!(
            r#"{{"peers":[{{"host":"fe80::1","instance":"a","port":0}}],"timestamp":{now}}}"#
        );
        assert!(firmware_peers(zero_port.as_bytes(), now, IFACE)
            .unwrap()
            .is_empty());
    }
}
