# Known issues

Pre-existing issues noticed in passing, not yet fixed.

## A poisoned `sessions.approved` mutex silently drops a connection with no HTTP response

`src/airdrop/mod.rs`, `connection`: `.lock().unwrap()` on the approved-sessions
mutex panics the connection task if a prior panic elsewhere already poisoned
it, closing the socket with no response. Found while verifying PR #10's fix
for #18 (every other rejection path there now answers with 400/413/415/507).
Orthogonal to that fix; not blocking.

## Clipboard advert state: stale echo guard and cached advert (CodeRabbit 6174181947)

`src/companion_server.rs` `run_clipboard_broadcaster` has three open edge
cases. After a Mac pull replaces our advertised selection, the echo
`continue` leaves the old advert and `last_activity` in place, so a
keepalive can re-send the old hash. The empty-board branch stops the advert
but does not clear `echo_guard` (created in `src/orchestrate.rs`), so the
next local copy of the pulled content is suppressed. When reading a new
selection fails, the old advert stays cached and the keepalive reseals and
rebroadcasts it. The `(mime, digest)` pull dedupe in `src/orchestrate.rs` is
deliberate: the advert counter was observed to rotate on timer
re-broadcasts and no copy-generation field was seen in the advert, so a fix
needs a design pass, not a tweak. Linux -> Mac delivery is a confirmed negative
anyway (below), which limits the impact.

## Daemon default paths still fall back to `/tmp` when `HOME` is unset

`src/daemon.rs` `default_directory()` and `default_identity()` fall back to
`/tmp` when `HOME` is unset, unlike `keystore::default_data_dir`, which now
errors. `default_identity()` also accepts a relative `XDG_DATA_HOME` and
`default_directory()` a relative `XDG_DOWNLOAD_DIR`. The AirDrop TLS
identity is a private key. The daemon runs in `ac-dc-user.service`, where
the user manager provides `HOME`, so the fallback is not reached in the
shipped setup; running it as root uses a fixed identity path. Fix by
returning a `Result` from both and failing the receive request.

## `receive-key` pairs with the public PIN after the key transfer

`ac-dc pair` now takes the PairSetup PIN from a terminal prompt or
`--pin-file`, and the public PIN only with `--public-pin`. The automatic
pairing that `receive-key` runs after the BLE key transfer (`src/main.rs`,
`Cmd::ReceiveKey`) still sends the public PIN, because it has no terminal
and no peer to ask. The peer key it stores is therefore not authenticated:
another device on the LAN that answers the Companion-Link connection first
can substitute its own key. A fix needs the PIN to be carried into that flow (if a Mac
displays one), or a confirmation of the peer key fingerprint (the
`peer_key_sha256_prefix` that `pair` prints) by the user before the identity
file is written.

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
can discover and read our TXT record correctly (`rpBA=<this-host-ble-pubaddr>`
answered to a direct unicast query). But a `tcpdump` capture spanning a full
test cycle shows the paired Mac (`<mac-lan-ip>`, the one we already
exchange Pair-Verify with for the working direction) never once queries for
or connects to our service after the advert fires.

A third real bug was found and fixed the same way: `run_clipboard_broadcaster`
always sealed the outbound advert with `keys[0]` -- an arbitrary entry in the
6-key array exported from the keychain, not necessarily the one the Mac is
currently using. Confirmed wrong: every real advert *received* from the Mac
this session decrypted under key id `<mac-active-key-id>`, while every advert *we
sent* used `<our-sent-key-id>` -- a different key entirely. Fixed by having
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
rather than BLE pairing per se. (Note: `sudo log config --mode "private_data:on"`
was later tested on macOS 26.1 and rejected with `log: Invalid Modes`; see the
`Enable-Private-Data` configuration profile update below.)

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

Reported (not independently verified here) by a parallel Claude session
working the iPhone side of this project on a different host ("<this-host>"): the
Nearby Info auth tag derivation and the type-12 scan-filter format are
still undocumented anywhere either session has found (seemoo-lab
`handoff-ble-viewer`, the USENIX 2021 Stute et al. paper, and furiousMAC's
Continuity notes cover framing, not the tag). Separately, none of this
project's 6 exported keys decrypt real iPhone Handoff adverts captured on
<this-host> (status `0x08`, counter high byte `0x17`) -- the iPhone's current key
is not in this Mac's exported keychain, a gap distinct from the Mac-side
one above. Also reported: on <this-host>, LAN discovery of the Mac's
`_companion-link._tcp` and Pair-Verify (signature verification) succeed,
but the `_systemInfo` read times out after that -- on this machine the
same exchange succeeds reliably (confirmed today), so this is likely
environment-specific to <this-host> (firewall/mDNS reachability) rather than a
`companion_client` bug, but not independently confirmed.

A sixth bug: `run_clipboard_broadcaster`'s advert window re-arms only on a
local copy, for a bounded duration (the "do not expire as quickly" fix
upsized this from 20s to 3600s) -- not continuously, unlike a real Apple
device's persistent presence advert. A long idle stretch between test
copies meant the advert silently expired (`ActiveInstances` back to 0,
confirmed via `busctl`) and stayed dead for roughly four hours before this
was noticed, making that whole window's "no connection" result
uninformative rather than a real negative result. It recurred a second
time (~20 minutes dead) once re-armed, confirming it was not a one-off.

Fixed properly rather than just re-armed again: `run_clipboard_broadcaster`
now also holds a 1800s keepalive timer (`tokio::select!` between the
`wl-paste` line stream and the timer) that re-seals and re-broadcasts the
last activity hash under a fresh counter if no new copy has landed in that
window -- matching the real device's own behavior of re-broadcasting
presence on a timer regardless of copy events. Verified: rebuilt, full
test suite green (203 passed), daemon restarted, advert re-armed and
`ActiveInstances` confirmed back to 1.

Analyzed the Nearby Info (0x10) TLV's structure empirically across 1022
real captures (207 BLE addresses) logged by `scan.rs`'s `raw_hex` field
over this session. The 6-byte body splits as `[state byte][flags
byte][3-byte tag][postauth byte]`:

- `flags` is `0x1d` in 800/803 len-6 samples -- a fixed configuration
  value, not identity material.
- The 3-byte tag is **session-static**: identical across every sample
  from one BLE address, including one device whose tag held constant
  across 91 distinct Handoff counter values over a 16-minute span. It
  only changes when the device's own BLE address rotates to a new
  privacy epoch.
- The tag does **not** change when Handoff status flips from idle
  (`0x00`) to clipboard-available (`0x08`) -- checked 12 devices with
  samples in both states, tag identical in every case. It is unrelated to
  clipboard activity; it is a per-session presence/identity token.
- `state` and `postauth` vary only among a handful of near-identical
  values even within one session (e.g. one device cycled 3 variants over
  13 minutes) -- small enumerated status flags, not cryptographic
  entropy.

This sharpens (without confirming) the leading hypothesis above: our
appended Nearby Info TLV is one real tag, borrowed verbatim from one
specific device's one specific past BLE-address session, pasted onto
every advert we send indefinitely under our own, unrelated BLE address.
Given the tag is clearly scoped to a sender's specific address epoch, a
borrowed tag from an unrelated device's unrelated session is likely to
read as "wrong sender" to any check that validates it against the
advertiser's identity -- independent of the TLV's freshness or
well-formedness. The actual derivation (what key or input produces the
3-byte tag) remains unknown; this only narrows what's wrong with the
current test-only workaround, not how to fix it properly.

A seventh, independent, more fundamental gap: this host's Bluetooth adapter
was advertising under its permanent, fixed **public** address
(`<this-host-ble-pubaddr>`) for the entire session. Every one of the 207 real
Apple-device addresses captured today was instead a rotating **random
private** address, changing roughly every 15 minutes -- standard Apple
Continuity behavior. Address type (public vs. random) is a 1-bit field
present in every BLE advertisement's header, independent of TLV content or
crypto; if `bluetoothd`'s Continuity-advert classifier filters on it (real
Apple devices never advertise Handoff/Nearby-Info from a public address),
our advert would fail that check regardless of everything else being
correct. `btmgmt info` showed the controller supports `privacy` mode
(rotating RPA generation) but it was off (only `ll-privacy`, the hardware
RPA-*resolution* offload, was enabled). Enabled it with the user's
confirmation: `sudo btmgmt power off && sudo btmgmt privacy on && sudo
btmgmt power on` -- confirmed `privacy` now in `current settings`. The
already-running daemon kept working across the external power-cycle with no
restart needed (BlueZ's D-Bus layer/`bluetoothd` is independent of the
controller reset) and produced a fresh advert immediately after. Not yet
independently confirmed whether our outgoing advertisement's address is now
actually random (a single radio can't receive its own transmission to
self-check; asked the Mac-side session to confirm what address type it now
observes). This also reframes `macos/RPIDENTITY.md`'s `dIRK` field (synced
so a same-account peer can resolve a *rotating* address back to a known
identity): with a fixed public address there was nothing to resolve in the
first place, so that mechanism was moot until this fix, independent of
whether the synced `dIRK` itself is wired up correctly.

Update: confirmed by live retest (user tried a Linux->Mac paste after the
privacy-mode change and after the stale-watcher fix below) -- Mac->Linux
still works, Linux->Mac still produces zero `accepted companion-link
connection` events. Enabling `privacy` mode is still worth keeping (it's a
genuine, now-fixed structural mismatch with real devices), but it is not,
on its own, the gate. Whether our outgoing advertisement's address type
actually changed to random was never independently confirmed either way
(no reply yet from the Mac-side capture). With this candidate no longer
viable as a sole explanation, the Nearby Info tag mismatch (see above) is
the strongest remaining locally-fixable hypothesis; the Apple-ID-roster
hypothesis remains the strongest not-locally-fixable one. Both are
unconfirmed.

Found while verifying the above: an eighth, unrelated bug. Every daemon
restart this session used `pkill -9`, and `tokio::process::Command`'s
`kill_on_drop(true)` on the `wl-paste --watch` child never fires on
`SIGKILL` -- Rust destructors don't run when a process is killed outright --
so each restart leaked its old `wl-paste --watch printf changed\n` child,
orphaned to the session's reaper. 13 accumulated by the end of this session.
Separately and more seriously: the daemon launched after the privacy-mode
change had **zero** live children at all (confirmed via `/proc/<pid>/stat`
parent scan) despite `run_clipboard_broadcaster`'s keepalive timer still
firing on schedule -- a real local copy during that window produced no
broadcast at all. Root cause not fully isolated (the `wl-paste` pipe
apparently went stale without the reader side observing EOF, which
shouldn't be possible if the child truly exited; not reproduced a second
time). Attempted graceful shutdown via `SIGTERM`/`SIGINT` first instead of
`-9` this time, since `main.rs::shutdown()` does register handlers for
both -- neither actually ended the process, a separate, unverified bug
(the signal is caught, per the registered handler suppressing the default
action, but whatever resolves from it doesn't appear to be wired to end
the whole daemon's `main()`, only, at most, some inner subsystem). Worked
around by killing the stale daemon and all 13 leaked `wl-paste` zombies by
exact PID, then restarting clean; confirmed the fresh daemon has exactly
one live `wl-paste` child and reacts correctly to a test copy. Neither the
shutdown-signal handling nor the stale-pipe mechanism is understood well
enough yet to fix properly -- both need follow-up, independent of the
Handoff investigation.

Attempted to derive the Nearby Info tag's construction empirically: paired
60 real (Continuity key, BLE address, Nearby-Info-tag) tuples from this
session's captures (cases where our own Handoff decrypt already confirmed
which of our 6 keys matched) and tried `gcm::seal_truncated` (this
project's own, already-correct AES-GCM primitives) across 280 candidate
recipes -- 8 IV candidates (address bytes, reversed, combined with the
state byte, the Handoff counter, etc.), 7 AAD candidates (state, flags,
postauth, status, address, empty), 5 plaintext candidates (empty, state,
zero-padding, address) -- against all 60 samples. Zero matches. This is a
genuine negative result (16,800 trials, ~0 false-negative risk for a
construction this simple if it existed in this search space), not a
partial attempt abandoned early. It does not rule out the shared
Continuity key being involved via a construction outside this search
space (a different MAC scheme such as CMAC/HMAC, or inputs not tried), nor
does it rule in or out a different, unexported key (e.g. a per-device
secret we don't have). It does meaningfully lower confidence that the tag
is trivially derivable from material already in hand.

Major update from the Mac side: a parallel Claude session got unmasked
`sharingd` logs via a `SystemLogging` configuration profile (`Enable-
Private-Data`; `log config --mode "private_data:on"` itself is rejected on
Catalina+ -- `log: Invalid Modes`, confirmed on this macOS 26.1). Its
`SDNearbyAgentCore` logs two outcomes for incoming Nearby Info (0x10)
adverts: `"NearbyInfo received activity level: 0x.. after decryption"` for
devices it can resolve, and `"Unable to decrypt activity level with
authTag yes identity no"` for devices it cannot -- confirming the 0x10
TLV's authTag gates on resolving the advertiser's *identity* first, before
any decryption is attempted. Our own Linux->Mac test in that same window
produced **neither** log line at all (not even the "identity no" rejection
a complete stranger's device gets), meaning we were being filtered even
earlier than an unknown device -- consistent with our rotating random BLE
address not being a genuine Resolvable Private Address tied to anything
the Mac could even attempt to resolve.

Root cause identified and fixed: `btmgmt privacy on` (no argument) makes
BlueZ generate the rotating address from an arbitrary, auto-generated
local IRK -- unrelated to the IRK (`dIRK`) we already synced to the Mac
via our injected `RPIdentity-SameAccountDevice` item. `btmgmt privacy
<on/off> [irk]` takes an explicit 32-hex-char IRK argument; re-ran with our
actual `dirk` value from `rpidentity.json` (`sudo btmgmt power off && sudo
btmgmt privacy on <dirk> && sudo btmgmt power on`), confirmed `privacy`
still in `current settings`, re-armed the advert (same recurring stale-
`wl-paste`-watcher issue as the ninth bug below hit again here too), and
confirmed a fresh broadcast fires correctly. Our rotating address should
now actually be derived from the same IRK the Mac has on file for us.
Fresh test fired at 2026-11-22T01:10:17Z; asked the Mac session to check
whether `SDNearbyAgentCore` now logs anything for it (ideally the
"after decryption" success line) rather than nothing. Not yet confirmed.

Ninth bug, same symptom as the eighth (zero live `wl-paste` children while
the daemon and its keepalive timer keep running) but now observed twice
more, both times shortly after a `btmgmt power off/on` cycle. Timing
suggests a correlation with the adapter power-cycle, but the mechanism is
not understood (Wayland clipboard watching has no direct relationship to
Bluetooth) and it may simply be that enough idle time passes around these
power-cycle tests for something else entirely (compositor-side) to kill
the watcher. Still unresolved; worked around each time by killing the
daemon and restarting clean.

Fixed properly rather than worked around again: `run_clipboard_broadcaster`
now respawns `wl-paste --watch` in two independent ways instead of ending
the whole function on EOF -- (1) a closed stdout pipe (the child exiting
normally) respawns immediately instead of `break`ing out of the loop, and
(2) the keepalive tick (already firing every 1800s) also calls
`child.try_wait()` and respawns if the child is no longer running, which
is the path that actually matters for the "zero live children, no EOF
ever observed" symptom above -- the root mechanism there is still not
understood, so this is deliberately a liveness check and respawn, not a
fix for whatever is killing the child. `spawn_wl_paste_watch()` factors out
the spawn so both paths share it. Verified: 203 tests pass, daemon
restarted, a clean test copy broadcasts correctly.

Also codified `scripts/enable-ble-privacy.sh`: reads `dirk` from
`rpidentity.json` and runs the `btmgmt power off / privacy on <dirk> /
power on` sequence from the dIRK-identity-resolution fix above, so it is a
documented, repeatable setup step instead of an ad-hoc command that would
otherwise be forgotten (BlueZ's `btmgmt` has no persistent storage, so
this needs re-running after every reboot).

A tenth bug, found via a parallel Claude session's own independent testing
on this same host: `orchestrate.rs` called `companion_server::run_server
(server_identity, 0, ble_addr)` -- port 0, i.e. "ask the OS for any free
ephemeral port" -- every single time, all session (confirmed in logs: 34561,
40113, 46669, 36221, all different). This host's `ufw` (default-deny
incoming) has a rule allowing only `43007/tcp`, added specifically for
"ac-dc companion-link server" (per its own comment) at some point before
this session. Since the actual bound port was never 43007, **every
Linux->Mac connection attempt all session could have been silently
dropped by our own firewall before reaching our TCP listener**, regardless
of whether the Mac ever decided to try connecting -- independent of, and
potentially explaining, every other result in this file. Fixed: pinned to
a `COMPANION_LINK_PORT: u16 = 43007` constant in `orchestrate.rs`. Verified:
203 tests pass, daemon restarted, `companion-link server listening
port=43007` confirmed in the log. Also found and safely resolved in the
same pass: a second, independent `ac-dc auto` process (not started by this
session) had been running in parallel for a couple of minutes, started by
the user for a manual Mac->Linux verification at the other Claude
session's request -- it exited on its own once that test concluded, but
its own `wl-paste --watch` child's lifecycle was the reason freshly-killed
zombies kept reappearing while this was being diagnosed. No longer running;
not a bug in `ac-dc` itself.

Result of the combined test (port 43007 + dIRK-derived privacy address +
correct key + Nearby Info TLV, the most complete attempt this session):
confirmed negative. The Mac-side session checked rapportd/sharingd logs
directly for the exact window of our 2026-11-22T01:24:55Z advert and found
zero lines mentioning <this-host>'s IP at all -- no connection attempt, no
Pair-Verify, nothing. So the port fix, while independently real and worth
keeping (every prior attempt really was unreachable), was not by itself
the remaining gate either; combined with everything else fixed, the Mac
still shows no sign of reacting to our BLE advert at the radio/bluetoothd
level. Our own side cannot see the actual on-air rotating address our
advert uses (BlueZ only exposes the adapter's permanent public identity
address via D-Bus, not the live RPA), so cross-referencing by address from
our side isn't possible; content-based grep (the TLV hex, company id
0x004c) was offered instead as of the next test
(2026-11-22T01:27:17.748939Z, tlv_hex
<tlv-hex, 24 bytes: 16B handoff + 8B borrowed nearby-info>), result not yet known.

Separately: a parallel Claude session appended a 7th key to this
machine's `keys.json` (the previously-missing iPhone Continuity key,
exported from the Mac's own keychain), backed up the original as
`keys.json.bak-20261122`. Confirmed intact. This retracts the earlier
"iPhone key not in the exported keychain" note above -- the Nov 19 export
just missed that one item. Not yet picked up by the currently-running
daemon (keys load once at startup); irrelevant to the Mac-direction work
in this file either way.

Major finding, from the Mac-side session's unmasked `rapportd`/`sharingd`
logs: the Mac DID receive our BLE advert 30 times (`AdvD <<borrowed-nearby-info-tag>>`
matches our Nearby Info TLV's own bytes exactly) and separately, our
`_companion-link._tcp` service, but rejected both for the same underlying
reason -- `bluetoothd`/`sharingd`: "Unable to decrypt activity level with
authTag yes identity no"; `rapportd`: "Ignoring device with no
DeviceAuthTag" (our TXT record had no `rpAD` field). Browsing this LAN's
own mDNS directly (`avahi-browse -r _companion-link._tcp`) captured the
real Mac's own TXT record for comparison: `rpAD=<mac-rpad>` alongside
`rpBA=<mac-rpba>`, plus two fields we've never published,
`rpHA=<mac-rpha>` and `rpHI=<mac-rphi>` -- all 6 bytes/12 hex chars,
no colons, confirming the field format even without the real derivation.

Implemented and tested `rpAD` (test-only, clearly flagged as a guess, per
this file's own earlier `docs/clipboard-research.md` §4 warning: "Do not
guess SipHash input packing, truncation or key conversion; capture a known
pair and add a vector" -- no such real pair is available since we lack
the Mac's own dIRK, so this is explicitly an unvalidated guess, not a
confirmed fix): `rpAD = SipHasher::new_with_key(&our_dirk).hash(&rpBA
bytes)`, truncated to 6 bytes to match the real-device field width.
Verified via local `avahi-browse` (no Mac interaction needed) that it
publishes correctly: `rpAD=<our-rpad>`. Whether it is *correct* --
whether this specific SipHash variant/key/truncation matches what rapportd
expects -- is unconfirmed; the Mac-side session has not yet reported
whether "Ignoring device with no DeviceAuthTag" stops appearing for us.

Stronger evidence for the Apple-ID-roster hypothesis, now mechanistically
specific rather than speculative: a parallel Claude session compared
Pair-Verify completion logs for the iPhone (a genuine same-account device)
against ours, both as TCP clients dialing the Mac's companion-link server.
iPhone: `"PairVerifyVerify success: SameAccountDevice ... Type
SameAccountDevice, IDS, AccountAltDSID ..."`. Us: `"PairVerifyVerify
success: SessionPaired ... Type SessionPaired"`, no `AccountAltDSID` --
our signature verifies (the crypto is correct), but the Mac classifies us
into a lesser trust tier entirely, and this is the likely root gate for
both the BLE "identity no" and Bonjour "no DeviceAuthTag" rejections, not
just a side effect of them. Checked what we actually present in Pair-
Verify M3 (`src/companion.rs::PairVerifyClient::process_m2`): an optional
`IDENTITY_ID` TLV holding `identity.pairing_id` (ours: a UUID we generated
locally ourselves, per `macos/RPIDENTITY.md`'s "approach (b)" --
self-minted, never issued by Apple) plus our Ed25519 signature. Nothing in
what we send claims or proves "same-account" status beyond presenting a
self-chosen UUID; if the Mac's classification requires that identifier to
resolve against a real IDS/account-linked registration (server-side
Apple infrastructure, not just a locally-synced public key), a
self-invented UUID can never satisfy it, independent of how correct our
crypto, TXT fields, or BLE advert shape are. Not fixable locally if so;
not yet proven either way, but now a specific, checkable claim rather than
a vague one.

**Operational note, important**: every time this daemon runs and scans
for real adverts, it automatically attempts a Mac->Linux pull whenever it
sees a genuine Mac clipboard-available advert -- this is not something
triggered per-test, it happens passively and continuously. The Mac-side
session reported this churns the iPhone's own active connection to the
Mac ("Replacing stale connection with new: <iPhone device id>...", the
iPhone reconnecting ~120ms later every time). Stopped the daemon for this
reason once this was reported; going forward, only run it for the minimum
time needed per test rather than leaving it running continuously, to
avoid disrupting the user's iPhone connectivity while this investigation
continues.

Latest retest (2026-11-24, after a session restart following a host-wide
`systemd-oomd` kill; daemon and all fixes above unchanged), run via a
real Mac reachable over Remote Control, owner approving each step:

- `dns-sd -B _companion-link._tcp local.` lists an `ac-dc` instance: our
  mDNS service is still discoverable.
- A 60s `rapportd` debug capture during a live advert shows **zero**
  lines mentioning our service, a skip, a reject, an identity/IRK, or an
  error -- an improvement over the earlier "Ignoring device with no
  DeviceAuthTag" rejection (rpAD is no longer triggering that specific
  complaint), but still not an acceptance; rapportd is simply silent
  about us now.
- A 60s `sharingd` debug capture shows real Handoff/Nearby activity,
  including one `"NearbyInfo received activity level ... after
  decryption"` line (the success path for resolving an advertiser's
  identity before decrypting, see the dIRK/rpAD discussion above) for
  one of 4 devices in a rescan timer -- the first time either success or
  the explicit "identity no" rejection has appeared in any capture for
  this investigation; previously we got neither line at all, meaning we
  were filtered earlier than an unknown device. Whether the resolved
  device is actually this Linux host could not be determined from the
  log (no correlating identifier the Mac session could read out).
  Separately confirmed: the advert logged at that same timestamp was
  sharingd announcing the Mac's own outgoing clipboard, not a reaction
  to ours.
- Definitive test: Cmd+V on the Mac did paste `test123`, but from the
  owner's iPhone's own Universal Clipboard content, not from this
  host's advert. Confirms the Mac's Universal Clipboard stack is
  healthy in general; does not show our advert being delivered.

Net result: still a confirmed negative for Linux -> Mac delivery, but
with one new, unexplained positive-adjacent signal (the NearbyInfo
decrypt success among 4 devices) that didn't appear in any earlier
capture. Worth a follow-up capture that can correlate which of those 4
devices resolved, if the Mac-side tooling can do so without printing a
raw address.
