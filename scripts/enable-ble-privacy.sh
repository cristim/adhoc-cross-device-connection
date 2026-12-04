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

# Same data dir as the CLI: an absolute XDG_DATA_HOME, else ~/.local/share.
case "${XDG_DATA_HOME:-}" in
    /*) data_home="$XDG_DATA_HOME" ;;
    *) data_home="$HOME/.local/share" ;;
esac
RPIDENTITY="${1:-$data_home/ac-dc/rpidentity.json}"
if [ ! -f "$RPIDENTITY" ]; then
    echo "error: rpidentity.json not found at $RPIDENTITY" >&2
    echo "  (run 'ac-dc pair' first, or pass its path as the first argument)" >&2
    exit 1
fi

# Read dirk inside the elevated helper so the secret key never appears in sudo's
# command arguments or sudo audit logs, and restore adapter power on error.
sudo bash -c '
set -euo pipefail
rpidentity="$1"
dirk=$(python3 -c "import json,sys; print(json.load(open(sys.argv[1]))[\"dirk\"])" "$rpidentity")
if [ "${#dirk}" -ne 32 ]; then
    echo "error: dirk in $rpidentity is not 32 hex chars (got ${#dirk})" >&2
    exit 1
fi
if [ "$dirk" = "00000000000000000000000000000000" ]; then
    echo "error: dirk in $rpidentity is the all-zero placeholder written by ac-dc pair" >&2
    echo "  (this needs a nonzero dIRK that is already synced to the Mac)" >&2
    exit 1
fi
echo "Read dirk (${#dirk} hex chars) from $rpidentity, not printing it."
powered_off=0
cleanup() {
    local rc=$?
    if [ "$powered_off" -eq 1 ]; then
        btmgmt power on >/dev/null 2>&1 || true
    fi
    exit "$rc"
}
trap cleanup EXIT
btmgmt power off
powered_off=1
btmgmt privacy on "$dirk"
btmgmt power on
powered_off=0
' _ "$RPIDENTITY"

echo
echo "=== current adapter settings ==="
btmgmt info | grep "current settings"
