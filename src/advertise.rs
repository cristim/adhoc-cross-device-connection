//! Bounded BlueZ advertisement registration. No raw HCI ownership or implicit key/nonce use.
use anyhow::{ensure, Result};
use std::{collections::BTreeMap, time::Duration};
pub fn validate(data: &[u8]) -> Result<()> {
    ensure!(
        data.len() >= 2 && data.len() <= 24,
        "Apple manufacturer TLV must fit a legacy BLE advertisement"
    );
    let mut off = 0;
    while off < data.len() {
        ensure!(data.len() - off >= 2, "truncated advertisement TLV");
        let n = data[off + 1] as usize;
        ensure!(off + 2 + n <= data.len(), "truncated advertisement payload");
        off += 2 + n;
    }
    Ok(())
}
pub fn airdrop_wake() -> Vec<u8> {
    let mut out = vec![5, 18, 0x40, 0, 0, 0, 0, 0, 0, 0, 3];
    out.extend([0; 9]);
    out
}
/// This BlueZ adapter's own address, published in the companion-link TXT
/// record's `rpBA` field so a peer that just received our Handoff BLE advert
/// can correlate it with this LAN service, the same way a real Apple device does.
pub async fn local_address() -> Result<String> {
    let session = bluer::Session::new().await?;
    let adapter = session.default_adapter().await?;
    Ok(adapter.address().await?.to_string())
}

pub async fn broadcast(data: Vec<u8>, seconds: u64, interval_ms: u64) -> Result<()> {
    validate(&data)?;
    ensure!(
        (1..=3600).contains(&seconds),
        "duration must be 1..3600 seconds"
    );
    ensure!(
        (100..=1000).contains(&interval_ms),
        "interval must be 100..1000 ms"
    );
    let session = bluer::Session::new().await?;
    let adapter = session.default_adapter().await?;
    ensure!(
        adapter.is_powered().await?,
        "Bluetooth adapter is powered off"
    );
    let tlv_len = data.len();
    // Every real nearby Apple device we can see (via the BlueZ `Device1`
    // `AdvertisingFlags` property, confirmed Apple via ManufacturerData
    // company id 0x004c) advertises flags 0x1A: LE General Discoverable
    // Mode plus BR/EDR dual-mode bits. `Type::Broadcast` with no
    // `discoverable` (required by bluer's own API: that property must not
    // be set for `Broadcast`) produces a minimal flags byte without the
    // General Discoverable bit -- a real, visible difference from what
    // every actual Apple device on this network sends.
    //
    // Legacy BLE advertising data is capped at 31 bytes: Flags AD (3 bytes,
    // from `discoverable`) + Manufacturer Data AD (4 + tlv_len bytes) already
    // uses all 31 once tlv_len is 24 (Handoff + Nearby Info). Adding a TX
    // Power AD on top (3 more bytes) pushed registration over the limit and
    // made BlueZ reject it outright (`Failed to register advertisement`,
    // confirmed in a live daemon run) -- real devices must be reporting
    // TxPower from a separate source (e.g. extended advertising), not
    // packing it into the same legacy PDU as a full-size manufacturer TLV.
    let advertisement = bluer::adv::Advertisement {
        advertisement_type: bluer::adv::Type::Peripheral,
        discoverable: Some(true),
        manufacturer_data: BTreeMap::from([(0x004c, data)]),
        timeout: Some(Duration::from_secs(seconds)),
        min_interval: Some(Duration::from_millis(interval_ms)),
        max_interval: Some(Duration::from_millis(interval_ms)),
        ..Default::default()
    };
    let handle = adapter.advertise(advertisement).await?;
    tracing::info!(adapter=%adapter.name(),seconds,interval_ms,tlv_len,"BLE advertisement registered");
    tokio::select! {_=tokio::time::sleep(Duration::from_secs(seconds))=>{},_=crate::shutdown()=>{}}
    drop(handle);
    tokio::time::sleep(Duration::from_millis(100)).await;
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rejects_truncated_tlv() {
        assert!(validate(&[5, 18, 0]).is_err());
        assert!(validate(&[5]).is_err());
        assert!(validate(&airdrop_wake()).is_ok());
        assert_eq!(airdrop_wake().len(), 20);
    }
}
