# Known issues

Pre-existing issues noticed in passing, not yet fixed.

## A poisoned `sessions.approved` mutex silently drops a connection with no HTTP response

`src/airdrop/mod.rs`, `connection`: `.lock().unwrap()` on the approved-sessions
mutex panics the connection task if a prior panic elsewhere already poisoned
it, closing the socket with no response. Found while verifying PR #10's fix
for #18 (every other rejection path there now answers with 400/413/415/507).
Orthogonal to that fix; not blocking.

## Linux -> Mac Universal Clipboard: the Mac never acts on our BLE advert

`src/companion_server.rs`'s `run_clipboard_broadcaster` broadcasts a real
0x0c Handoff BLE advert on every local copy, and `run_server` publishes a
correct `_companion-link._tcp` mDNS service (now including `rpBA`, see
below). Live testing on real hardware (one Linux box, one Mac on the same
Wi-Fi LAN) shows the Mac never reacts to it at all, even with the advert
left running for a full hour: no mDNS query for our service, no connection
attempt, nothing. Mac -> Linux (the reverse direction) works correctly.

Two real bugs were found and fixed along the way, both confirmed correct on
the wire via `tcpdump`, neither of which closed the gap:

- The host's own firewall (`ufw`, default-deny inbound) was dropping inbound
  mDNS (`UDP/5353`), so no peer could discover our service at all. Fixed by
  adding `sudo ufw allow 5353/udp`. Needs documenting as a setup requirement
  (`docs/`), not just a local workaround.
- `src/orchestrate.rs` called `companion_server::run_server(.., None)` for
  the `ble_addr` parameter, so our TXT record never published `rpBA` (our
  Bluetooth address) -- the field a real Mac's own companion-link TXT record
  always carries, used to correlate a BLE advert with the LAN service that
  sent it. Fixed in `src/advertise.rs` (`local_address()`) and
  `src/orchestrate.rs` (passes it through now).

After both fixes, `avahi-browse`/`tcpdump` confirm a third device on the LAN
can discover and read our TXT record correctly (`rpBA=A0:78:17:9E:B9:AB`
answered to a direct unicast query). But a `tcpdump` capture spanning a full
test cycle shows the paired Mac (`192.168.178.21`, the one we already
exchange Pair-Verify with for the working direction) never once queries for
or connects to our service after the advert fires.

A third real bug was found and fixed the same way: `run_clipboard_broadcaster`
always sealed the outbound advert with `keys[0]` -- an arbitrary entry in the
6-key array exported from the keychain, not necessarily the one the Mac is
currently using. Confirmed wrong: every real advert *received* from the Mac
this session decrypted under key id `63A4B2AF-...`, while every advert *we
sent* used `03C01914-...` -- a different key entirely. Fixed by having
`src/orchestrate.rs` record the key id of the last real Mac advert and
`run_clipboard_broadcaster` seal with that one instead (`ActiveKeyId` in
`src/companion_server.rs`). Also added the `0x10` "pasteboard version" flag
bit (seen set on 2 of 3 real captured Mac adverts; ours only ever sent
`0x08`), per the seemoo-lab `handoff-ble-viewer` reference this project's own
`docs/clipboard-research.md` already cites.

None of the three fixes closed the gap. Root cause, confirmed directly from
the Mac's own `log stream` (`bluetooth`, `sharing`, `sharingd`,
`useractivityd` subsystems, captured with help from a Claude session running
on the Mac) across two live tests, the second with the corrected key:

- `bluetoothd` (`CBStackBLEScanner`) *does* receive our advert, byte-for-byte
  correct (`AMfD <4c 00 0c 0e 08 ...>` matched our sent TLV exactly both
  times), and logs "Device found new" for it.
- The advert is never forwarded to `sharingd`: in a 2-minute window with 296
  `didDiscoverType` events, every one was type 1 (NearbyInfo); zero were
  type 12 (Handoff). No "Received Handoff payload request", no
  `SFBLEDevice`, no auth-tag/identity line, for any of our adverts.
- The Mac's own sender path is independently confirmed working in the same
  capture (`useractivityd` logging a real local clipboard change and
  advertising it via `sharingd`), so the gap is specifically on the receive
  side for our adverts, not the Mac's Continuity stack in general.

What is NOT established (corrected after an initial overreach): the capture
also shows "Unable to locate device ... in 'paired devices' / 'other
devices' cache" logged for *every* unknown BLE address, including devices
unrelated to our advert -- so this is routine bookkeeping bluetoothd does for
any new peer, not evidence that pairing/bonding status is the actual gate.
Equally consistent with the log: the type-12 scan filter (a 22-byte payload,
masked as `<private>` at `--info` level) simply not matching our advert's
shape; failed authentication inside the Handoff stack (which logs nothing at
`--info`); or a rule keyed to the advertiser being a known Apple-ID device
rather than BLE pairing per se. Telling these apart needs a capture with
`sudo log config --mode "private_data:on"` on the Mac to read the unmasked
scan-filter bytes and any sharingd auth lines -- not done; needs Cristi's own
decision since it requires his sudo on his machine, and the capture may show
more identifying log content once unmasked.

Either way, closing this gap is a different, likely harder problem than the
mDNS/TXT/key bugs above, and separate from AWDL (still itself unvalidated for
Mac->Linux AirDrop-over-AWDL on this BCM4378 chip, see
`~/src/brcmfmac-awdl`).

A fourth structural difference was found after the above: `src/scan.rs`'s
`HandoffBle::parse()` (via `src/advert.rs`) stops at the first `0x0c` TLV it
finds, so `raw_hex` in the "handoff advert" debug log only ever showed 16
bytes. Raising that log to print the *whole* manufacturer-data payload (not
just the parsed Handoff TLV) showed real Mac adverts are 24 bytes on the
wire: our 16-byte Handoff TLV followed by an 8-byte Nearby Info (`0x10`) TLV
that we never sent at all. Whether mere presence of a well-formed Nearby Info
TLV (its auth tag's derivation is undocumented; a real captured one was
appended verbatim as a one-off test, not a sound permanent design) is what
gates `sharingd`'s type-12 dispatch is an open hypothesis, not confirmed.

Testing that combination (`Type::Peripheral` + `discoverable:true` +
appended Nearby Info TLV, growing our advert to 24 bytes) surfaced a fifth,
independent bug: adding a TX Power feature (`system_includes:
[Feature::TxPower]`, tried to match another observed real-device field) on
top of the 24-byte TLV made BlueZ reject the advertisement outright
(`Failed to register advertisement`), because legacy BLE advertising data is
capped at 31 bytes and Flags(3B) + TxPower(3B) + ManufacturerData(4+24=28B)
= 34B. This was silent in the sense that it logged a single `WARN` at
startup and then nothing -- the daemon ran for ~2 hours believing it was
broadcasting when it was not, which is what the zero-adverts-received
symptom on the Mac side actually reflected during that window, not Mac sleep
as first assumed. Fixed by dropping the `TxPower` feature (3+28=31B, fits
exactly); `src/advertise.rs` now has a comment explaining the budget. Real
devices evidently source TX Power from somewhere other than packing it into
the same legacy PDU as a full-size manufacturer TLV (extended advertising,
most likely) -- not reproduced here.

With that fixed, `Type::Peripheral` + `discoverable:true` + the 24-byte
TLV (Handoff + borrowed Nearby Info bytes) is broadcasting correctly again
(confirmed via the `BLE advertisement registered` log line). Whether this
actually changes `sharingd`'s behavior on the Mac side is the next thing to
confirm -- not yet known as of this writing.
