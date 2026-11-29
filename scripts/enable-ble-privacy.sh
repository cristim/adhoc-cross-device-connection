#!/bin/bash
# enable-ble-privacy.sh — run once (and after every reboot; BlueZ's `btmgmt`
# has no storage, so this does not persist) to make this adapter's outgoing
# BLE advertisements use a rotating Resolvable Private Address derived from
# OUR OWN dIRK, instead of either a fixed public address or an arbitrary
# auto-generated one.
#
# Why this matters: a real Mac's sharingd only attempts to decrypt a Nearby
# Info (0x10) advert's auth tag after resolving the advertiser's address to
# a known identity ("NearbyInfo received activity level ... after
# decryption" vs. "Unable to decrypt activity level with authTag yes
# identity no" for an unresolvable one) -- confirmed from unmasked sharingd
# logs on a real Mac. `btmgmt privacy on` with no argument asks BlueZ to
# rotate addresses, but generates its own arbitrary local IRK, unrelated to
# the `dIRK` we already synced to the Mac via our injected
# RPIdentity-SameAccountDevice item (see macos/RPIDENTITY.md). Without this
# fix, our rotating address can never resolve to anything the Mac has on
# file for us.
#
# Requires: rpidentity.json already generated (ac-dc pair / macos/export-
# rpidentity.sh), and sudo (btmgmt needs root).
set -euo pipefail

RPIDENTITY="${1:-$HOME/.local/share/ac-dc/rpidentity.json}"
if [ ! -f "$RPIDENTITY" ]; then
    echo "error: rpidentity.json not found at $RPIDENTITY" >&2
    echo "  (run 'ac-dc pair' first, or pass its path as the first argument)" >&2
    exit 1
fi

DIRK=$(python3 -c "import json,sys; print(json.load(open(sys.argv[1]))['dirk'])" "$RPIDENTITY")
if [ "${#DIRK}" -ne 32 ]; then
    echo "error: dirk in $RPIDENTITY is not 32 hex chars (got ${#DIRK})" >&2
    exit 1
fi
echo "Read dirk (${#DIRK} hex chars) from $RPIDENTITY, not printing it."

sudo btmgmt power off
sudo btmgmt privacy on "$DIRK"
sudo btmgmt power on

echo
echo "=== current adapter settings ==="
btmgmt info | grep "current settings"
