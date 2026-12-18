import QtQuick
import Quickshell
import Quickshell.Io
import Quickshell.Hyprland
import Quickshell.Services.Pipewire
import qs.Commons
import qs.Commons as Commons
import qs.Ui
import "root:/plugins/panels/audio/Model.js" as Audio
import "root:/plugins/panels/audio" as StockAudio

// The bar entry for Ouros Audio. The OurEQ engine draws the editor in its own
// layer anchored to this button; while the engine is offline, Omarchy's stock
// Audio widget stands in this slot so the bar never loses its volume control.
Panel {
  id: root
  moduleName: "oureq.bar"
  implicitWidth: root.mixerReady ? barButton.implicitWidth : (nativeAudio.item ? nativeAudio.item.implicitWidth : barButton.implicitWidth)
  implicitHeight: root.mixerReady ? barButton.implicitHeight : (nativeAudio.item ? nativeAudio.item.implicitHeight : barButton.implicitHeight)

  readonly property color foreground: bar ? bar.foreground : Commons.Color.foreground
  readonly property string runtimeDirectory: Quickshell.env("XDG_RUNTIME_DIR") || "/tmp"
  readonly property var anchorWindow: barButton.QsWindow.window
  readonly property string barPos: bar ? bar.position : "top"
  readonly property real barThickness: {
    if (!bar) return 26
    const scr = anchorWindow ? anchorWindow.screen : null
    return typeof bar.barSizeFor === "function" && scr ? bar.barSizeFor(scr.name) : bar.barSize
  }
  readonly property point anchorScreenPos: {
    const _ = anchorWatcher.transform
    if (!anchorWindow || !anchorWindow.contentItem) return Qt.point(0, 0)
    return barButton.mapToItem(anchorWindow.contentItem, 0, 0)
  }
  // The socket may be connecting; only the Rust controller's greeting makes it ready.
  property bool mixerReady: false
  readonly property string screenName: barButton.QsWindow.window?.screen?.name ?? ""
  readonly property var state: {
    try { return JSON.parse(stateView.text() || "{}") }
    catch (error) { return ({}) }
  }
  // One Rust editor broadcasts its state to every monitor's widget. Only the
  // initiating widget (or the focused one for an external open) can claim it.
  property bool editorVisible: false
  property int pendingOpen: -1

  readonly property var nodes: Pipewire.nodes.values
  // Match the physical sink the Rust mixer will actually command, even when
  // the EQ pipeline is inactive. PipeWire's default can be a processing sink.
  readonly property string outputName: mixerReady ? state.output ?? "" : ""
  readonly property var output: nodes.find(node => node && node.name === outputName) || null
  readonly property real outputVolume: output?.audio?.volume ?? (outputName ? (state.volume ?? 0) : 0)
  readonly property bool outputMuted: output?.audio?.muted ?? (outputName !== "" && state.muted === true)
  readonly property bool headphones: !!output && Audio.isHeadphones(output)
  property double mixerRequestId: 0
  property double osdRequestId: 0
  property real wheelAccumulator: 0
  // An absent engine is retried with backoff; its state file appearing or
  // changing brings the retry forward, so a restarted engine reconnects at once.
  property int mixerRetryDelay: 1000
  property bool engineStartRequested: false

  function releaseEditor() {
    panelTransition.stop()
    pendingOpen = -1
    root.controller.hide()
    root.bar?.releasePopout(root)
  }

  function syncEngineOpen(open) {
    editorVisible = open
    if (!bar || (pendingOpen >= 0 && open !== (pendingOpen === 1))) return
    if (!open) {
      if (opened || pendingOpen >= 0) releaseEditor()
      return
    }
    const widgets = bar.moduleWidgets(moduleName)
    const active = bar.activePopout
    const focused = Hyprland.focusedMonitor?.name
    const owner = widgets.includes(active) ? active
      : widgets.find(widget => widget.screenName === focused) ?? widgets[0]
    if (owner !== root) return
    panelTransition.stop()
    pendingOpen = -1
    if (!opened) {
      root.controller.show()
      bar.requestPopout(root)
    }
  }

  function open() {
    if (!mixerReady) {
      nativeAudio.item?.open()
      return
    }
    const active = bar?.activePopout
    if (active && active !== root && bar.moduleWidgets(moduleName).includes(active))
      active.releaseEditor()
    if (!editorVisible) {
      pendingOpen = 1
      panelTransition.restart()
    }
    root.controller.show()
    bar?.requestPopout(root)
    showEditor()
  }

  function close() {
    if (!mixerReady) {
      nativeAudio.item?.close()
      return
    }
    releaseEditor()
    if (!writeMixer("hide")) return
    pendingOpen = 0
    panelTransition.restart()
  }
  function toggle() { opened ? close() : open() }
  function closeForPopoutSwitch() { close() }
  function openEqualizer() { toggle() }

  function writeMixer(command, showOsd) {
    if (!mixerReady) return 0
    const requestId = ++mixerRequestId
    if (showOsd) osdRequestId = requestId
    const socket = mixer.item
    socket.write(requestId + " " + command + "\n")
    socket.flush()
    return mixerReady ? requestId : 0
  }

  function audioCommand(command, showOsd) {
    return writeMixer(command, showOsd === true && !opened)
  }

  function stepOutput(steps, showOsd) {
    if (steps !== 0) audioCommand("volume-step " + steps, showOsd)
  }

  function showVolumeOsd(percent, muted, fromKey) {
    if (opened || !bar?.shell) return
    const widgets = bar.moduleWidgets(moduleName)
    if (widgets.some(widget => widget.opened)) return
    // Each monitor's widget receives the same key notice; summon the OSD once.
    const primary = fromKey ? widgets.find(widget => widget.mixerReady) : null
    if (primary && primary !== root) return
    const icon = muted || percent === 0 ? "volume-muted"
      : percent <= 33 ? "volume-low" : percent <= 66 ? "volume-medium" : "volume-high"
    // Omarchy's scoped shell explicitly grants this OSD to audio clones.
    // Keep it in-process: waiting on omarchy-shell here would wait on ourselves.
    bar.shell.summon("omarchy.osd", JSON.stringify({icon, value: percent, duration: 1800}))
  }

  function showMediaOsd(icon, message) {
    if (!bar?.shell) return
    const widgets = bar.moduleWidgets(moduleName)
    const primary = widgets.find(widget => widget.mixerReady)
    if (primary && primary !== root) return
    bar.shell.summon("omarchy.osd", JSON.stringify({icon: icon || "media", message: message || "", duration: 1800}))
  }

  function mixerDisconnected() {
    const showFallback = mixerReady && opened
    if (mixerReady) releaseEditor()
    mixerReady = false
    if (mixerRetry.running) return
    mixerRetry.start()
    osdRequestId = 0
    wheelAccumulator = 0
    editorVisible = false
    if (showFallback) nativeAudio.item?.open()
  }

  function reconnectSoon() {
    if (mixerReady || mixerRetryDelay <= 1000) return
    mixerRetryDelay = 1000
    mixerRetry.restart()
  }

  // A session stop can leave the enabled engine down while the bar lives on.
  // Ask systemd once per outage, from one monitor's widget; a disabled or
  // deliberately removed engine is never started.
  function requestEngineStart() {
    if (engineStartRequested || !bar) return
    const widgets = bar.moduleWidgets(moduleName)
    if (widgets.length > 0 && widgets[0] !== root) return
    engineStartRequested = true
    Quickshell.execDetached(["sh", "-c",
      "systemctl --user --quiet is-enabled oureq.service && exec systemctl --user --no-block start oureq.service"])
  }

  function mixerReply(line) {
    if (line.startsWith("panel-open ")) {
      const handoff = !mixerReady && nativeAudio.item?.opened === true
      if (handoff) nativeAudio.item.close()
      mixerReady = true
      mixerRetryDelay = 1000
      engineStartRequested = false
      const engineOpen = line === "panel-open 1"
      syncEngineOpen(engineOpen)
      if (handoff && !engineOpen) root.open()
      return
    }
    const fields = line.split(" ")
    if (fields[0] === "key-volume") {
      showVolumeOsd(Number(fields[1]), fields[2] === "1", true)
      return
    }
    if (fields[0] === "key-media") {
      showMediaOsd(fields[1], fields.slice(2).join(" "))
      return
    }
    const requestId = Number(fields[0])
    const showOsd = requestId === osdRequestId
    if (showOsd) osdRequestId = 0
    if (fields[1] === "error") {
      console.warn("OurEQ mixer: " + fields.slice(2).join(" "))
    } else if (fields[1] === "ok" && fields.length === 4 && showOsd) {
      showVolumeOsd(Number(fields[2]), fields[3] === "1", false)
    }
  }

  function showEditor() {
    const screen = anchorWindow?.screen
    const pos = anchorScreenPos
    const anchor = screen
      ? [Math.round(pos.x), Math.round(pos.y), Math.round(barButton.width), Math.round(barButton.height),
          screen.name, Style.gapsOut, 0, Math.round(screen.width), Math.round(screen.height),
          barPos, Math.round(barThickness)].join(",")
      : ""
    writeMixer(anchor ? "show at=" + anchor : "show")
  }

  function launchMiniMeters() {
    Quickshell.execDetached([
      "bash", "-c",
      "if pgrep -f MiniMeters >/dev/null 2>&1; then hyprctl dispatch focuswindow 'class:^(?i)minimeters' >/dev/null 2>&1 || true; elif [ -x \"$HOME/.local/opt/MiniMeters.AppImage\" ]; then setsid -f \"$HOME/.local/opt/MiniMeters.AppImage\" >/dev/null 2>&1; else gtk-launch minimeters >/dev/null 2>&1; fi"
    ])
  }

  onBarPosChanged: if (opened && editorVisible) showEditor()
  onBarThicknessChanged: if (opened && editorVisible) showEditor()
  onAnchorScreenPosChanged: if (opened && editorVisible) showEditor()

  FileView {
    id: stateView
    path: root.runtimeDirectory + "/oureq.state"
    watchChanges: true
    printErrors: false
    onFileChanged: {
      reload()
      root.reconnectSoon()
    }
  }

  Loader {
    id: mixer
    sourceComponent: Socket {
      path: root.runtimeDirectory + "/oureq.sock"
      onConnectionStateChanged: {
        if (connected) {
          write("stream\n")
          flush()
        } else {
          root.mixerDisconnected()
        }
      }
      onError: root.mixerDisconnected()
      parser: SplitParser { onRead: line => root.mixerReply(line) }
    }
    onLoaded: item.connected = true
  }
  Timer {
    id: mixerRetry
    interval: root.mixerRetryDelay
    onTriggered: {
      if (root.mixerRetryDelay >= 2000) root.requestEngineStart()
      root.mixerRetryDelay = Math.min(30000, root.mixerRetryDelay * 2)
      // Recreate the socket so even a failed initial connect starts cleanly.
      mixer.active = false
      mixer.active = true
    }
  }
  // Added from the marketplace without the engine: open the setup prompt
  // once, from one monitor's widget. Installed (any oureq.service), already
  // prompting, or declined before means nothing happens.
  Timer {
    interval: 3000
    running: true
    onTriggered: {
      const widgets = root.bar ? root.bar.moduleWidgets(root.moduleName) : []
      if (widgets.length > 0 && widgets[0] !== root) return
      const dir = decodeURIComponent(String(Qt.resolvedUrl(".")).replace(/^file:\/\//, "")).replace(/\/$/, "")
      Quickshell.execDetached(["bash", "-c",
        "systemctl --user cat oureq.service >/dev/null 2>&1 && exit 0; " +
        "[ -e \"${XDG_STATE_HOME:-$HOME/.local/state}/oureq/setup-declined\" ] && exit 0; " +
        "[ -f \"$1/install.sh\" ] || exit 0; " +
        "pgrep -f -- '[i]nstall[.]sh --ask' >/dev/null && exit 0; " +
        "exec omarchy-launch-floating-terminal-with-presentation \"$(printf 'bash %q --ask' \"$1/install.sh\")\"",
        "oureq-setup", dir])
    }
  }
  Timer {
    id: panelTransition
    interval: 1000
    onTriggered: {
      if (root.pendingOpen === 1) root.releaseEditor()
      else root.pendingOpen = -1
    }
  }

  PwObjectTracker { objects: root.output ? [root.output] : [] }

  // Mount the actual Omarchy widget in this slot only while Rust is offline.
  Loader {
    id: nativeAudio
    anchors.fill: parent
    active: !root.mixerReady
    sourceComponent: StockAudio.Panel {
      bar: root.bar
      moduleName: root.moduleName
      settings: root.settings
      manageIpc: false
      function switchPanel(direction) { return root.switchPanel(direction) }
    }
  }

  Connections {
    target: nativeAudio.item
    function onOpenedChanged() {
      if (nativeAudio.item.opened) root.controller.show()
      else root.controller.hide()
    }
  }

  TransformWatcher {
    id: anchorWatcher
    a: root.anchorWindow ? root.anchorWindow.contentItem : null
    b: barButton
  }

  Component {
    id: speakerIcon
    SpeakerIcon {
      ink: root.foreground
      level: root.outputVolume
      muted: root.outputMuted || !root.outputName
      duration: Style.duration(140)
    }
  }

  BarIconButton {
    id: barButton
    anchors.fill: parent
    visible: root.mixerReady
    bar: root.bar
    opacity: root.outputMuted ? 0.58 : 1.0
    Behavior on opacity { NumberAnimation { duration: Style.duration(140); easing.type: Easing.OutCubic } }
    // Headphones keep their own glyph; speakers draw their level.
    text: root.headphones ? "󰋋" : ""
    iconComponent: root.headphones ? null : speakerIcon
    // The open editor already shows all of this; a tooltip would sit on it.
    tooltipText: {
      if (root.opened || root.editorVisible) return ""
      const level = root.outputMuted || !root.outputName
        ? Commons.I18n.t("audio.level.muted")
        : Commons.I18n.formatNumber(Math.round(root.outputVolume * 100)) + "%"
      const eq = root.state.bypass === false
        ? (root.state.preset ? "EQ · " + root.state.preset : "EQ on")
        : "EQ off"
      const trim = typeof root.state.level_db === "number" && root.state.level_db < -0.05
        ? " · Trim " + Commons.I18n.formatNumber(root.state.level_db, 1) + " dB"
        : ""
      const lines = ["OurEQ · " + level, eq + trim]
      const song = root.state.spotify_song
      if (root.state.spotify_active === true && song && song.title) {
        const title = String(song.title).slice(0, 80)
        const artist = song.artist ? " — " + String(song.artist).slice(0, 60) : ""
        lines.push((root.state.spotify_playing === true ? "▶ " : "⏸ ") + title + artist)
      }
      return lines.join("\n")
    }
    onPressed: function(button) {
      if (button === Qt.RightButton) root.audioCommand("mute-toggle", true)
      else if (button === Qt.MiddleButton) root.launchMiniMeters()
      else root.openEqualizer()
    }
    onWheelMoved: function(delta) {
      const wheel = Util.wheelSteps(root.wheelAccumulator, delta)
      root.wheelAccumulator = wheel.remainder
      root.stepOutput(wheel.steps * 5, true)
    }

    // EQ status light, clear of the icon's ink at its top-right corner:
    // accent while the equalizer is engaged, urgent while the output clips.
    Rectangle {
      readonly property bool clipping: root.state.clipping === true
      readonly property bool eqActive: root.state.bypass === false
      readonly property real inkWidth: root.headphones ? barButton.glyphPaintedWidth : barButton.componentPaintedWidth
      readonly property real inkHeight: root.headphones ? barButton.glyphPaintedHeight : barButton.componentPaintedHeight
      visible: root.mixerReady && !root.outputMuted && (eqActive || clipping)
      width: Math.max(3, Math.round(Style.space(3.5)))
      height: width
      radius: width / 2
      antialiasing: true
      x: Math.round(parent.width / 2 + inkWidth / 2 + Style.space(0.5))
      y: Math.round(parent.height / 2 - inkHeight / 2 - Style.space(0.5))
      color: clipping ? Commons.Color.urgent : Commons.Color.accent
      Behavior on color { ColorAnimation { duration: Style.duration(140); easing.type: Easing.OutCubic } }
    }
  }
}
