import QtQuick 6.11
import QtQuick.Controls
import QtQuick.Layouts
import Quickshell
import Quickshell.Io
import qs.Commons
import qs.Ui

// Event-driven AirDrop-compatible bar panel backed by `ac-dc ctl subscribe`.
// Zero polling timers: the user daemon owns receive windows, radio state, and transfers.
Panel {
  id: root
  moduleName: "org.omarchy.adhoccrossdeviceconnection"
  manageIpc: false

  implicitWidth: button.implicitWidth
  implicitHeight: button.implicitHeight

  readonly property string homeDir: Quickshell.env("HOME") || "/tmp"

  function resolveDir(raw) {
    var s = String(raw === undefined || raw === null ? "" : raw).trim()
    if (s.length === 0) return root.homeDir + "/Downloads/Adhoc"
    if (s === "~") return root.homeDir
    if (s.indexOf("~/") === 0) return root.homeDir + s.substring(1)
    return s
  }

  function parseMinutes() {
    var n = parseInt(setting("defaultWindowMinutes", 10), 10)
    if (isNaN(n)) return 10
    return Math.max(1, Math.min(60, n))
  }

  function parseDiskPercent(raw) {
    var n = parseInt(raw, 10)
    return isNaN(n) ? 30 : n
  }

  property bool popupOpen: false
  property bool settingsOpen: false

  property string phase: "offline"
  property var windowState: null
  property var radioState: ({ ready: false, visible: null, reason: "" })
  property var pendingTransfer: null
  property var activeTransfer: null
  property var peers: []
  property var clipboardState: null
  property string lastError: ""

  property string selectedMode: "timed"   // "timed" | "once" | "always"
  property int selectedMinutes: parseMinutes()
  property int selectedPeer: -1
  property var selectedFiles: []
  property string linkText: ""

  property string transferName: String(setting("name", "Omarchy"))
  property string receivePath: resolveDir(setting("directory", ""))
  property bool bleWake: Boolean(setting("bleWake", true))
  property bool contactsOnly: Boolean(setting("contactsOnly", false))
  // Scope of the window the daemon is running now; contactsOnly stays the
  // user's choice for the next window, whoever started the current one.
  property bool activeContactsOnly: false
  // True once a recipient was auto-selected or chosen; a later list never
  // auto-selects again, so a vanished selection always needs a new choice.
  property bool peerSelected: false
  property bool copyToClipboard: Boolean(setting("copyToClipboard", true))
  property string maxDiskPercentText: String(parseDiskPercent(setting("maxDiskPercent", 30)))
  property string settingsError: ""

  // daemon.rs recompute_phase() reports "sending" whenever a send task is running,
  // even while a receive window (windowState) is also open, so phase alone cannot
  // tell Stop apart from Receive during a concurrent send.
  readonly property bool receiving: root.windowState !== null && root.phase !== "offline"
  readonly property bool sending: phase === "sending"
  readonly property bool busy: actionProc.running || peersProc.running

  function font(size) { return root.bar ? root.bar.fontFamily : Style.font.family }
  function close() { root.popupOpen = false }
  function togglePopup() { root.popupOpen = !root.popupOpen }

  function sanitizeText(raw, maxLen) {
    var s = String(raw === undefined || raw === null ? "" : raw)
      .replace(/[\u0000-\u001F\u007F]/g, " ")
      .trim()
    return s.length > maxLen ? s.slice(0, maxLen) : s
  }

  function formatSeconds(sec) {
    var s = Math.max(0, Number(sec) || 0)
    var m = Math.floor(s / 60)
    var r = s % 60
    return m + ":" + (r < 10 ? "0" : "") + r
  }

  function statusSummary() {
    if (root.lastError.length > 0) return root.lastError
    if (root.phase === "offline") return "Daemon unavailable"
    if (root.phase === "starting") return "Starting AWDL radio…"
    if (root.phase === "receiving") {
      var scope = root.activeContactsOnly ? "Contacts Only" : "Everyone"
      if (root.radioState.visible === true) return "Visible (" + scope + ")"
      if (root.radioState.visible === false) return "Receiver up (not advertising)"
      return "Receiving (" + scope + ")"
    }
    if (root.phase === "sending") return "Transfer in progress…"
    return "Ready"
  }

  function receiveButtonLabel() {
    if (!root.receiving) {
      if (root.selectedMode === "once") return "Receive once"
      if (root.selectedMode === "always") return "Receive always"
      return "Receive " + root.selectedMinutes + " min"
    }
    if (root.windowState && root.windowState.mode === "once") return "Stop · Once"
    if (root.windowState && root.windowState.mode === "always") return "Stop · Always"
    if (root.windowState && root.windowState.remaining_seconds !== undefined && root.windowState.remaining_seconds !== null) {
      return "Stop · " + root.formatSeconds(root.windowState.remaining_seconds)
    }
    return "Stop receive"
  }

  function applySnapshot(line) {
    if (!line || line.length > 65536) return
    try {
      var snap = JSON.parse(line)
      if (!snap || typeof snap !== "object") return
      root.phase = root.sanitizeText(snap.phase || "idle", 32)
      root.windowState = snap.window || null
      root.radioState = snap.radio || ({ ready: false, visible: null, reason: "" })
      if (snap.contacts_only !== undefined) {
        root.activeContactsOnly = Boolean(snap.contacts_only)
      }
      if (snap.pending && typeof snap.pending === "object") {
        var items = Array.isArray(snap.pending.items) ? snap.pending.items.slice(0, 16) : []
        root.pendingTransfer = {
          id: Number(snap.pending.id) || 0,
          sender: root.sanitizeText(snap.pending.sender || "Unknown", 128),
          items: items.map(function(i) { return root.sanitizeText(i, 128) })
        }
      } else {
        root.pendingTransfer = null
      }
      root.activeTransfer = snap.active_transfer || null
      if (Array.isArray(snap.peers)) {
        var prevAddr = (root.selectedPeer >= 0 && root.peers.length > root.selectedPeer)
          ? String(root.peers[root.selectedPeer].address || "") : ""
        var list = snap.peers.slice(0, 32).map(function(p) {
          return {
            name: root.sanitizeText(p.name || "Unknown", 128),
            instance: root.sanitizeText(p.instance || "", 128),
            address: root.sanitizeText(p.address || "", 128)
          }
        })
        root.peers = list
        root.selectedPeer = -1
        for (var idx = 0; idx < list.length; idx++) {
          if (list[idx].address === prevAddr) { root.selectedPeer = idx; break }
        }
        // Auto-select only the very first list; if the chosen device vanished,
        // the user must choose again so prepared files never go to another device.
        if (root.selectedPeer < 0 && !root.peerSelected && list.length > 0) root.selectedPeer = 0
        if (root.selectedPeer >= 0) root.peerSelected = true
      }
      root.clipboardState = snap.clipboard || null
      root.lastError = snap.last_error ? root.sanitizeText(snap.last_error, 200) : ""
    } catch (e) {
      // Ignore malformed line on stream.
    }
  }

  function runCtl(args) {
    if (actionProc.running) return
    actionProc.gotJson = false
    actionProc.command = ["/usr/bin/ac-dc", "ctl"].concat(args)
    actionProc.running = true
  }

  function toggleReceive() {
    if (root.receiving) {
      root.runCtl(["stop"])
      return
    }
    // The saved quota, not the draft in the settings field, which may be invalid.
    var pct = parseDiskPercent(setting("maxDiskPercent", 30))
    if (pct < 1 || pct > 90) pct = 30
    var args = [
      "receive",
      "--mode", root.selectedMode,
      "--name", root.transferName.trim() || "Omarchy",
      "--directory", root.resolveDir(root.receivePath),
      "--ble-wake", root.bleWake ? "true" : "false",
      "--copy-clipboard", root.copyToClipboard ? "true" : "false",
      "--max-disk-percent", String(pct)
    ]
    if (root.contactsOnly) {
      args.push("--contacts-only")
    }
    if (root.selectedMode === "timed") {
      args.push("--seconds", String(root.selectedMinutes * 60))
    }
    root.runCtl(args)
  }

  // orchestrate.rs reports a recoverable pull failure as state "error" with
  // available: true (the watcher keeps running); only a terminal failure or an
  // explicit pause sets available: false / state "paused" (daemon.rs).
  function clipboardPaused() {
    var cs = root.clipboardState
    if (!cs) return false
    if (cs.state === "paused" || cs.state === "stopped") return true
    return cs.state === "error" && cs.available === false
  }

  function reportCtlFailure(exitCode, gotJson, stderrText) {
    if (exitCode === 0 || gotJson) return
    var detail = root.sanitizeText(String(stderrText || "").trim(), 200)
    root.lastError = detail.length > 0
      ? ("ac-dc ctl failed: " + detail)
      : ("ac-dc ctl exited with status " + exitCode)
  }

