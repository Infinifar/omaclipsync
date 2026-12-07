import QtQuick
import Quickshell
import Quickshell.Io
import qs.Commons as Commons

Item {
  id: root
  property var shell: null
  property var status: ({ state: "starting", enabled: false })
  property var config: ({})
  property bool configReady: false
  property var history: []
  property int historyOffset: 0
  property int historyTotal: 0
  property string errorCode: ""
  property bool ready: false
  property bool automaticBusy: false
  property bool stopped: false
  property bool shuttingDown: false
  property bool failureScheduled: false
  property int failures: 0
  property int nextId: 0
  property var pending: ({})
  property string pendingOsd: ""
  property bool reflectingWidgetSettings: false
  readonly property bool busy: {
    if (automaticBusy) return true
    for (let key in pending) if (pending[key] === "push" || pending[key] === "pull") return true
    return false
  }
  signal replied(int id, string method, bool ok, var result, string error)
  signal iconVisibilityRequested(bool visible)
  signal widgetSettingsRequested(var request)
  Commons.Translations { id: strings; directory: Qt.resolvedUrl("i18n") }

  function notifySuccess(outcome) {
    if (!ready) return
    if (outcome !== "uploaded" && outcome !== "downloaded" && outcome !== "stored") return
    notify(strings.t(outcome === "uploaded" ? "notify_pushed" : "notify_received"))
  }
  function notify(message) {
    Quickshell.execDetached(["omarchy", "notification", "send", "--app-name", "Omaclipsync", "--icon", "io.github.infinifar.omaclipsync", "--glyph", "󰅍", "--urgency", "normal", strings.t("title"), message])
  }
  function showDirectionOsd(direction, enabled) {
    const keys = {push: "direction_push", receive: "direction_receive", both: "direction_both"}
    const label = keys[direction] ? strings.t(keys[direction]) : strings.t("error_generic")
    const message = enabled === false ? strings.t("direction_paused").arg(label) : label
    pendingOsd = JSON.stringify({icon: "󰅍", message: message, duration: 1200})
    runOsd()
  }
  function runOsd() {
    if (osdProcess.running || !pendingOsd) return
    const rootPath = Quickshell.env("OMARCHY_PATH")
    osdProcess.command = [rootPath ? rootPath + "/bin/omarchy-shell" : "omarchy-shell", "-q", "osd", "show", pendingOsd]
    pendingOsd = ""
    osdProcess.running = true
  }

  function daemonPath() {
    return decodeURIComponent(String(Qt.resolvedUrl("bin/syncclipd")).replace(/^file:\/\//, ""))
  }
  function request(method, params) {
    if (!process.running || (method !== "hello" && !ready) || Object.keys(pending).length >= 64) return false
    var id = ++nextId
    var map = Object.assign({}, pending); map[id] = method; pending = map
    process.write(JSON.stringify({id: id, method: method, params: params || {}}) + "\n")
    return id
  }
  function receive(line) {
    var message
    try { message = JSON.parse(line) } catch (e) { return }
    if (message.event === "activity" && message.data) { automaticBusy = message.data.active === true; return }
    if (message.event === "sync_success" && message.data) { notifySuccess(message.data.outcome); return }
    if (message.event === "status" && message.data && typeof message.data === "object") {
      let oldRevision = status.configRevision
      status = message.data
      if (ready && message.data.configRevision !== oldRevision) { request("get_config"); request("history") }
      return
    }
    if (typeof message.id !== "number") return
    var method = pending[message.id]
    if (!method) return
    var map = Object.assign({}, pending); delete map[message.id]; pending = map
    var result = message.result || ({})
    if (method === "hello") {
      if (message.ok !== true || result.protocol !== 1) {
        if (message.ok === true) stopped = true
        failed()
        process.running = false
        return
      }
      ready = true; handshake.stop(); stable.restart()
      request("get_config"); request("status")
    } else if (message.ok === true) {
      errorCode = ""
      if (method === "get_config") { config = result; configReady = true }
      if (method === "status" || method === "set_config" || method === "toggle" || method === "set_password" || method === "set_direction" || method === "cycle_direction") status = result
      if (method === "history") { history = result.entries || []; historyOffset = Number(result.offset || 0); historyTotal = Number(result.total || 0) }
      if (method === "clear_history") { history = []; historyOffset = 0; historyTotal = 0; request("history") }
      if (method === "set_config") { request("get_config"); request("history") }
      if (method === "set_direction" || method === "cycle_direction" || method === "forget_pairing") request("get_config")
      if (method === "forget_pairing") request("status")
      if (method === "cycle_direction") showDirectionOsd(result.direction, result.enabled)
    } else {
      errorCode = String(message.error || "unknown")
      if (method === "set_config" || method === "toggle" || method === "set_direction" || method === "cycle_direction" || method === "set_password") {
        // A durable selection can be saved even when its application is blocked.
        request("status"); request("get_config")
      }
      if (method === "cycle_direction") showDirectionOsd("error", true)
    }
    replied(message.id, method, message.ok === true, result, String(message.error || ""))
  }
  function failed() {
    if (shuttingDown || failureScheduled) return
    ready = false; automaticBusy = false; configReady = false; handshake.stop(); stable.stop(); pending = ({})
    status = ({state: stopped ? "daemon_incompatible" : "daemon_stopped", enabled: false})
    if (stopped) return
    failures = Math.min(failures + 1, 6); failureScheduled = true
    restart.interval = Math.min(30000, Math.pow(2, failures - 1) * 1000)
    restart.restart()
  }
  function launch() {
    if (shuttingDown || stopped) return
    if (process.running) { restart.restart(); return }
    failureScheduled = false
    process.running = true
    handshake.restart()
  }
  function reloadHistory(offset) { request("history", {offset: Math.max(0, Number(offset || 0))}) }
  function push() { return request("push") }
  function pull(force) { return request("pull", {force: force === true}) }
  function rePair() { return request("re_pair", {confirm: true}) }
  function toggleSync() { return request("toggle") }
  function setDirection(direction) { return request("set_direction", {direction: direction}) }
  function widgetSettings(config, showIcon) {
    // A widget owns the live bar entry. Settings can also save daemon config
    // when no bar widget is present.
    var result = {available: false, saved: true, showIcon: true, config: config, requestedVisibility: showIcon}
    reflectingWidgetSettings = !!config
    try {
      widgetSettingsRequested(result)
    } finally {
      reflectingWidgetSettings = false
    }
    return result
  }

  function summonView(view) {
    return shell && shell.summon("io.github.infinifar.omaclipsync", JSON.stringify({view: view})) ? "opened" : "unavailable"
  }
  Component.onCompleted: launch()
  Component.onDestruction: { shuttingDown = true; restart.stop(); handshake.stop(); if (process.running) process.write('{"id":0,"method":"shutdown"}\n') }

  Commons.ShellIpc {
    target: "io.github.infinifar.omaclipsync"
    function open(): string { return root.summonView("main") }
    function showIcon(): string { root.iconVisibilityRequested(true); return "queued" }
    function hideIcon(): string { root.iconVisibilityRequested(false); return "queued" }
    function pull(): string { return root.pull(false) ? "queued" : "unavailable" }
    function pullForce(): string { return root.pull(true) ? "queued" : "unavailable" }
    function push(): string { return root.push() ? "queued" : "unavailable" }
    function toggle(): string { return root.toggleSync() ? "queued" : "unavailable" }
    function cycleDirection(): string {
      if (root.request("cycle_direction")) return "queued"
      root.showDirectionOsd("error", true)
      return "unavailable"
    }
    function forgetPairingUnconfirmed(): string { return root.request("forget_pairing", {confirmRemoteRevocationUnconfirmed: true}) ? "queued; remote revocation UNCONFIRMED" : "unavailable" }
    function status(): string { return JSON.stringify(root.status) }
    function openHistory(): string { return root.summonView("history") }
  }
  Process {
    id: process
    command: [root.daemonPath()]
    stdinEnabled: true
    onStarted: { root.request("hello") }
    onExited: { root.failed() }
    stdout: SplitParser { onRead: function(data) { root.receive(data) } }
    stderr: SplitParser { onRead: function(data) {} }
  }
  Process { id: osdProcess; onExited: { if (root.pendingOsd) root.runOsd() } }
  Timer { id: handshake; interval: 15000; onTriggered: { if (!root.ready) { root.failed(); process.running = false } } }
  Timer { id: restart; onTriggered: root.launch() }
  Timer { id: stable; interval: 60000; onTriggered: root.failures = 0 }
}
