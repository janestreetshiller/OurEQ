import QtQuick
import QtQuick.Controls as Controls
import Quickshell
import Quickshell.Io
import Quickshell.Services.Pipewire
import qs.Commons
import qs.Commons as Commons
import qs.Ui
import "root:/plugins/panels/audio/Model.js" as Audio

// Omarchy's audio entry hard-codes its content and mixer actions. Use the
// same native panel base, controls and device model, with OurEQ as the mixer.
Panel {
  id: root
  moduleName: "oureq.bar"
  ipcTarget: moduleName

  readonly property color foreground: bar ? bar.foreground : Commons.Color.foreground
  readonly property string fontFamily: bar ? bar.fontFamily : Style.font.family
  readonly property string runtimeDirectory: Quickshell.env("XDG_RUNTIME_DIR") || "/tmp"
  readonly property bool mixerReady: mixer.item?.connected === true && !mixerRetry.running
  readonly property int spectrumBandCount: 31
  readonly property var state: {
    try { return JSON.parse(stateView.text() || "{}") }
    catch (error) { return ({}) }
  }
  property bool engineOpen: false
  // Claim the shell slot synchronously, not on the controller's 400 ms
  // state tick. Ignore stale state while a requested transition is in flight.
  property int pendingOpen: -1
  function syncEngineOpen(open) {
    if (pendingOpen >= 0 && open !== (pendingOpen === 1)) return
    engineOpen = open
    pendingOpen = -1
    if (engineOpen) {
      if (!root.opened) {
        root.controller.show()
        root.bar?.requestPopout(root)
      }
    } else {
      root.controller.hide()
      root.bar?.releasePopout(root)
    }
  }

  function open() {
    pendingOpen = 1
    root.controller.show()
    root.bar?.requestPopout(root)
    runEngine("--show")
  }
  function close() {
    pendingOpen = 0
    root.controller.hide()
    root.bar?.releasePopout(root)
    runEngine("--hide")
  }
  function toggle() { opened ? close() : open() }
  function closeForPopoutSwitch() { close() }
  function openEqualizer() { toggle() }
  readonly property var nodes: Pipewire.nodes.values
  readonly property var defaultSink: Pipewire.defaultAudioSink
  readonly property var input: Pipewire.defaultAudioSource
  readonly property string outputName: (state.engine === true || defaultSink?.name === "ouros_eq") && state.output
    ? state.output : defaultSink && !internalNode(defaultSink.name) ? defaultSink.name : ""
  readonly property real displayedVolume: pendingPercent < 0 ? outputVolume : pendingPercent / 100
  readonly property var output: nodes.find(node => node && node.name === outputName) || null
  readonly property real outputVolume: output?.audio?.volume ?? (outputName ? (state.volume ?? 0) : 0)
  readonly property bool outputMuted: output?.audio?.muted ?? (outputName !== "" && state.muted === true)
  readonly property bool inputKnown: !!input && (!UntypedInput.active || UntypedInput.known)
  readonly property real inputVolume: UntypedInput.active ? UntypedInput.volume : (input?.audio?.volume ?? 0)
  readonly property bool inputMuted: UntypedInput.active ? UntypedInput.muted : (input?.audio?.muted ?? false)
  readonly property var peakInput: UntypedInput.active ? null : input
  property bool ourosAvailable: false
  property bool devicesExpanded: false
  property var sinkAvailability: ({})
  property var sourceAvailability: ({})
  property int pendingPercent: -1
  property int queuedPercent: -1
  property double mixerRequestId: 0
  property double volumeRequestId: 0
  property double osdRequestId: 0
  property double spectrumWatchId: 0
  property bool spectrumWatching: false
  property var spectrumFrame: null
  property var outputDevices: []
  property var inputDevices: []
  property Item cursor: null
  property real wheelAccumulator: 0

  signal mixerRejected(real requestId)
  signal masterVolumeReset()

  readonly property var devices: {
    if (!opened || !devicesExpanded) return []
    const names = nodes.map(node => node?.name)
    return nodes.filter(node => node && !node.isStream && !internalNode(node.name)
      && (node.name === outputName || node === input || !AudioNodes.platformHides(node.name, names))
      && (node.isSink || node === input || Audio.isAudioSource(node) || Audio.isUntypedSource(node, sourceAvailability)))
  }

  function internalNode(name) {
    return name === "ouros_eq" || name.startsWith("ouros_eq.") || name === "quickshell"
  }

  function setMasterVolume(value) {
    const percent = Math.round(value * 100)
    if (!mixerReady || pendingPercent === percent) return
    pendingPercent = percent
    queuedPercent = percent
    if (!volumeTick.running) {
      volumeTick.start()
      flushVolume()
    }
  }

  // Send the first drag value immediately and hold just the latest trailing value.
  function flushVolume() {
    if (queuedPercent < 0) return false
    const percent = queuedPercent
    queuedPercent = -1
    const requestId = writeMixer("volume " + percent)
    if (!requestId) return false
    volumeRequestId = requestId
    volumeSettled.restart()
    return true
  }

  function finishVolume() {
    volumeTick.stop()
    flushVolume()
  }

  function resetMasterVolume() {
    volumeTick.stop()
    volumeSettled.stop()
    queuedPercent = -1
    pendingPercent = -1
    volumeRequestId = 0
    masterVolumeReset()
  }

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
    // Keep any trailing absolute level ahead of a relative step or device change.
    finishVolume()
    return writeMixer(command, showOsd === true && !opened)
  }

  function clearSpectrum() {
    spectrumExpiry.stop()
    spectrumFrame = null
  }

  function watchSpectrum(enabled) {
    spectrumWatching = false
    clearSpectrum()
    spectrumWatchId = writeMixer(enabled ? "watch on" : "watch off")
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
    bar.shell.summon("omarchy.osd", JSON.stringify({icon, value: percent, duration: 1800}))
  }

  function mixerDisconnected() {
    if (mixerRetry.running) return
    mixerRetry.start()
    osdRequestId = 0
    spectrumWatchId = 0
    spectrumWatching = false
    clearSpectrum()
    wheelAccumulator = 0
    resetMasterVolume()
  }

  function mixerReply(line) {
    if (line.startsWith("panel-open ")) {
      syncEngineOpen(line === "panel-open 1")
      return
    }
    const fields = line.split(" ")
    if (fields[0] === "spectrum") {
      if (!opened || !spectrumWatching) return
      if (fields.length === spectrumBandCount + 1 && fields.some((band, i) => i > 0 && band !== "0")) {
        spectrumFrame = fields
        spectrumExpiry.restart()
      } else {
        clearSpectrum()
      }
      return
    }
    if (fields[0] === "key-volume") {
      showVolumeOsd(Number(fields[1]), fields[2] === "1", true)
      return
    }
    const requestId = Number(fields[0])
    if (requestId === spectrumWatchId) {
      spectrumWatchId = 0
      spectrumWatching = fields[1] === "ok" && opened
    }
    const showOsd = requestId === osdRequestId
    if (showOsd) osdRequestId = 0
    if (fields[1] === "error") {
      if (requestId === volumeRequestId) resetMasterVolume()
      mixerRejected(requestId)
      console.warn("OurEQ mixer: " + fields.slice(2).join(" "))
    } else if (fields[1] === "ok" && fields.length === 4 && showOsd) {
      showVolumeOsd(Number(fields[2]), fields[3] === "1", false)
    }
  }
  function speakerIcon(volume) {
    if (!outputName || outputMuted || volume === 0) return ""
    if (Audio.isHeadphones(output)) return "󰋋"
    return volume >= 0.67 ? "" : volume >= 0.34 ? "" : ""
  }

  function stepOutput(steps, showOsd) {
    if (!outputName || steps === 0) return
    audioCommand("volume-step " + steps, showOsd)
    pendingPercent = -1
  }

  function setInputVolume(level) {
    const value = Math.max(0, Math.min(1, level))
    if (UntypedInput.active) UntypedInput.setVolume(value)
    else if (input?.audio) input.audio.volume = value
  }

  function muteInput() {
    if (UntypedInput.active) UntypedInput.setMuted(!inputMuted)
    else if (input?.audio) input.audio.muted = !inputMuted
  }

  function selectInput(node) {
    if (!node) return
    if (node.audio) Pipewire.preferredDefaultAudioSource = node
    Quickshell.execDetached(["omarchy-audio-input-set-default", String(node.id), node.name])
  }

  function runEngine(mode) {
    const command = ["oureq-open", mode]
    const window = barButton.QsWindow.window
    if (window?.screen) {
      const thickness = typeof bar.barSizeFor === "function"
        ? bar.barSizeFor(window.screen.name) : bar.barSize
      command.push("--at", [0, 0, Math.round(barButton.width),
        Math.round(thickness), window.screen.name, Style.gapsOut,
        Style.duration(180), window.screen.width, window.screen.height].join(","))
    }
    if (mixerReady) {
      writeMixer(mode === "--hide" ? "hide" : "show" + (command.length > 2 ? " at=" + command[3] : ""))
      return
    }
    Quickshell.execDetached(command)
  }

  function findNode(row) {
    return devices.find(node => node.id === row.id && node.name === row.name) || null
  }

  function deviceSnapshot(previous, candidates) {
    const next = Audio.rowSnapshot(candidates)
    return next.length === previous.length && next.every((row, i) =>
      row.id === previous[i].id && row.name === previous[i].name) ? previous : next
  }

  function refreshDevices() {
    outputDevices = deviceSnapshot(outputDevices, devices.filter(node => node.isSink
      && (node.name === outputName || sinkAvailability[node.name] !== false)))
    inputDevices = deviceSnapshot(inputDevices, devices.filter(node => !node.isSink))
  }

  // Keep delegates in place as the daemon republishes levels and source state.
  function refreshSources() {
    const sources = state.sources || []
    let size = 0
    for (const source of sources) {
      let existing = size
      while (existing < sourceModel.count && (sourceModel.get(existing).streamId !== source.id
        || sourceModel.get(existing).sourceLabel !== source.name)) ++existing
      if (existing === sourceModel.count) {
        sourceModel.insert(size, {streamId: source.id, sourceLabel: source.name, excluded: source.excluded})
      } else {
        if (existing !== size) sourceModel.move(existing, size, 1)
        if (sourceModel.get(size).excluded !== source.excluded)
          sourceModel.setProperty(size, "excluded", source.excluded)
      }
      ++size
    }
    if (sourceModel.count > size) sourceModel.remove(size, sourceModel.count - size)
  }

  function pointCursor(item) {
    if (!item || !item.enabled) return
    cursor = item
  }

  onCursorChanged: {
    const scroll = popup.loadedContent?.scroll
    const flick = scroll?.contentItem
    if (!cursor || !flick) return
    const y = cursor.mapToItem(flick.contentItem, 0, 0).y
    if (y < flick.contentY) flick.contentY = y
    else if (y + cursor.height > flick.contentY + flick.height)
      flick.contentY = y + cursor.height - flick.height
  }

  onOpenedChanged: {
    cursor = null
    // The custom editor reads the same analyzer directly; don't stream a
    // second, invisible visualization into the stock card.
    if (opened) {
      ourosProbe.running = true
      refreshSources()
      const scroll = popup.loadedContent?.scroll
      if (scroll) scroll.contentItem.contentY = 0
    } else {
      devicesExpanded = false
      sourceModel.clear()
    }
  }
  onStateChanged: {
    if (!mixerReady) syncEngineOpen(state.open === true)
    if (opened) refreshSources()
  }
  onDevicesExpandedChanged: {
    if (devicesExpanded) refreshDevices()
    else {
      deviceRefresh.stop()
      outputDevices = []
      inputDevices = []
    }
  }
  onDevicesChanged: if (opened && devicesExpanded) deviceRefresh.restart()
  onOutputNameChanged: {
    resetMasterVolume()
    clearSpectrum()
  }
  onOutputVolumeChanged: {
    if (queuedPercent < 0 && pendingPercent === Math.round(outputVolume * 100)) {
      volumeSettled.stop()
      pendingPercent = -1
    }
  }
  onSinkAvailabilityChanged: if (opened && devicesExpanded) deviceRefresh.restart()

  implicitWidth: barButton.implicitWidth
  implicitHeight: barButton.implicitHeight

  FileView {
    id: stateView
    path: root.runtimeDirectory + "/oureq.state"
    watchChanges: true
    printErrors: false
    onFileChanged: reload()
  }

  Loader {
    id: mixer
    sourceComponent: Socket {
      path: root.runtimeDirectory + "/oureq.sock"
      onConnectionStateChanged: {
        if (connected) {
          write("stream\n")
          flush()
          if (root.opened) root.watchSpectrum(true)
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
    interval: 1000
    onTriggered: {
      // Recreate the socket so even a failed initial connect starts cleanly.
      mixer.active = false
      mixer.active = true
    }
  }
  Timer {
    id: volumeTick
    interval: 35
    repeat: true
    onTriggered: if (!root.flushVolume()) stop()
  }
  Timer { id: volumeSettled; interval: 450; onTriggered: root.pendingPercent = -1 }
  Timer { id: spectrumExpiry; interval: 250; onTriggered: root.clearSpectrum() }

  Process {
    id: ourosProbe
    command: ["oureq-ouros", "--available"]
    onExited: exitCode => { root.ourosAvailable = exitCode === 0 }
  }

  ListModel { id: sourceModel }
  PwObjectTracker { objects: root.opened && root.devicesExpanded ? root.devices : root.output ? [root.output] : [] }
  PwNodePeakMonitor {
    id: inputPeak
    node: root.peakInput
    enabled: root.opened && root.devicesExpanded && !!root.peakInput
  }

  Process {
    id: sinkProbe
    command: ["omarchy-audio-sink-availability"]
    stdout: StdioCollector { onStreamFinished: root.sinkAvailability = Audio.parseSinkAvailability(text) }
  }
  Process {
    id: sourceProbe
    command: ["omarchy-audio-sink-availability", "sources"]
    stdout: StdioCollector { onStreamFinished: root.sourceAvailability = Audio.parseSinkAvailability(text) }
  }
  Timer {
    interval: 5000
    running: root.opened && root.devicesExpanded
    repeat: true
    triggeredOnStart: true
    onTriggered: {
      sinkProbe.running = true
      sourceProbe.running = true
    }
  }
  Timer { id: deviceRefresh; interval: 75; onTriggered: root.refreshDevices() }

  BarIconButton {
    id: barButton
    anchors.fill: parent
    bar: root.bar
    text: root.speakerIcon(root.displayedVolume)
    tooltipText: Commons.I18n.t("audio.title") + " · " + (root.outputMuted
      ? Commons.I18n.t("audio.level.muted") : Commons.I18n.formatNumber(Math.round(root.displayedVolume * 100)) + "%")
    onPressed: function(button) {
      if (button !== Qt.RightButton) root.openEqualizer()
      else if (root.outputName) root.audioCommand("mute-toggle", true)
    }
    onWheelMoved: function(delta) {
      if (!root.mixerReady) return
      if (!root.outputName) return
      const wheel = Util.wheelSteps(root.wheelAccumulator, delta)
      root.wheelAccumulator = wheel.remainder
      root.stepOutput(wheel.steps, true)
    }
  }

  KeyboardPanel {
    id: popup
    anchorItem: barButton
    owner: root
    bar: root.bar
    open: false
    focusTarget: loadedContent
    contentWidth: fittedContentWidth(Style.space(460))
    contentHeight: fittedContentHeight(loadedContentHeight, Style.space(560))

    content: PanelKeyCatcher {
      anchors.fill: parent
      implicitHeight: panelColumn.implicitHeight
      property alias scroll: scrollArea

      onCloseRequested: root.close()
      onTabRequested: direction => root.switchPanel(direction)
      onActivateRequested: if (root.cursor?.visible && root.cursor.enabled) root.cursor.activate()
      onTextKey: text => {
        if (text.toLowerCase() === "m" && root.cursor?.mute) root.cursor.mute()
      }
      onMoveRequested: (dx, dy) => {
        if (dx && root.cursor?.adjust) root.cursor.adjust(dx)
        if (!dy) return
        const rows = []
        const children = panelColumn.children
        function add(item) {
          if (item.visible && item.enabled && typeof item.activate === "function") rows.push(item)
        }
        for (let i = 0; i < children.length; ++i) {
          const item = children[i]
          if (item.cursorItems) item.cursorItems.forEach(add)
          else add(item)
        }
        const current = rows.indexOf(root.cursor)
        const next = current < 0 ? rows.indexOf(masterSlider) : Math.max(0, Math.min(rows.length - 1, current + dy))
        root.pointCursor(rows[next < 0 ? 0 : next])
      }

      Controls.ScrollView {
        id: scrollArea
        anchors.fill: parent
        clip: true
        Controls.ScrollBar.horizontal.policy: Controls.ScrollBar.AlwaysOff
        Controls.ScrollBar.vertical.policy: panelColumn.implicitHeight > height
          ? Controls.ScrollBar.AsNeeded : Controls.ScrollBar.AlwaysOff
        Binding {
          target: scrollArea.contentItem
          property: "interactive"
          value: panelColumn.implicitHeight > scrollArea.height
        }

        Column {
          id: panelColumn
          width: scrollArea.availableWidth
          spacing: Style.space(6)

          Row {
            id: hero
            width: parent.width
            enabled: !!root.outputName
            function activate() { root.audioCommand("mute-toggle") }
            function mute() { activate() }

            Label {
              id: heroIcon
              text: root.speakerIcon(root.displayedVolume)
              font.pixelSize: Style.font.display
              width: Math.max(implicitWidth, Style.space(46))
              horizontalAlignment: Text.AlignHCenter
              opacity: root.outputMuted ? 0.5 : 1
              anchors.verticalCenter: parent.verticalCenter
            }
            Label {
              text: Commons.I18n.t("audio.title")
              width: Math.max(0, hero.width - muteSwitch.width - heroIcon.width - outputPercent.width)
              font.pixelSize: Style.font.title
              font.bold: true
              anchors.verticalCenter: parent.verticalCenter
            }
            Label {
              id: outputPercent
              text: masterSlider.percentText
              rightPadding: Style.space(20)
              opacity: root.outputMuted ? 0.55 : 1
              font.pixelSize: Style.font.subtitle
              font.bold: true
              anchors.verticalCenter: parent.verticalCenter
            }
            ToggleSwitch {
              id: muteSwitch
              Accessible.id: "output-sound"
              Accessible.role: Accessible.CheckBox
              Accessible.name: "Output sound"
              Accessible.checked: checked
              Accessible.onPressAction: hero.activate()
              Accessible.onToggleAction: hero.activate()
              checked: !!root.outputName && !root.outputMuted
              hasCursor: root.cursor === hero
              foreground: root.foreground
              anchors.verticalCenter: parent.verticalCenter
              onHovered: hovered => { if (hovered) root.pointCursor(hero) }
              onToggled: hero.activate()
              PanelToolTip {
                visible: muteSwitch.containsMouse
                text: root.outputMuted ? "Unmute output" : "Mute output"
                fontFamily: root.fontFamily
              }
            }
          }

          Separator { }
          VolumeRow { id: masterSlider; enabled: !!root.outputName; inputControl: false }
          Item {
            id: spectrumRow
            width: parent.width
            readonly property real gap: Style.space(6)
            readonly property bool stacked: width < eqPower.implicitWidth + editLabel.implicitWidth + Style.space(75)
            implicitHeight: stacked ? editEq.height + eqPower.height
              : Math.max(editEq.height, eqPower.height)
            readonly property var cursorItems: [editEq, eqPower]

            EqControl {
              id: editEq
              objectName: "oureq-edit-eq"
              width: spectrumRow.stacked ? parent.width : Math.max(0, parent.width - eqPower.width - spectrumRow.gap)
              anchors.verticalCenter: spectrumRow.stacked ? undefined : parent.verticalCenter
              Accessible.id: objectName
              Accessible.role: Accessible.Button
              Accessible.name: editLabel.text
              Accessible.onPressAction: activate()
              onClicked: root.openEqualizer()

              Label {
                id: editLabel
                anchors.right: parent.right
                anchors.rightMargin: Style.space(8)
                anchors.verticalCenter: parent.verticalCenter
                width: Math.max(0, Math.min(implicitWidth, parent.width - Style.space(8)))
                elide: Text.ElideRight
                text: "Edit EQ"
                font.pixelSize: Style.font.bodySmall
              }
              Rectangle {
                objectName: "oureq-spectrum-strip"
                x: Style.space(8)
                width: Math.max(0, editLabel.x - x - spectrumRow.gap)
                height: Style.space(20)
                anchors.verticalCenter: parent.verticalCenter
                color: Util.alpha(root.foreground, 0.055)
                border.color: Util.alpha(root.foreground, 0.13)
                border.width: 1

                Item {
                  anchors.fill: parent
                  anchors.margins: Style.space(2)
                  Repeater {
                    model: root.spectrumBandCount
                    Rectangle {
                      required property int index
                      readonly property real bandWidth: parent.width / root.spectrumBandCount
                      x: Math.round(index * bandWidth)
                      width: Math.max(0, Math.round((index + 1) * bandWidth) - x
                        - Math.min(Style.space(2), Math.floor(bandWidth / 4)))
                      height: root.spectrumFrame ? Math.round(parent.height * root.spectrumFrame[index + 1] / 100) : 0
                      y: parent.height - height
                      color: Util.alpha(root.foreground, 0.58)
                    }
                  }
                }
              }
            }

            EqControl {
              id: eqPower
              objectName: "oureq-global-eq"
              readonly property bool checked: root.state.bypass === false
              implicitWidth: eqContent.implicitWidth + Style.space(16)
              width: Math.min(parent.width, implicitWidth)
              anchors.right: parent.right
              anchors.top: spectrumRow.stacked ? editEq.bottom : undefined
              anchors.verticalCenter: spectrumRow.stacked ? undefined : parent.verticalCenter
              enabled: root.mixerReady && typeof root.state.bypass === "boolean"
              opacity: enabled ? 1 : 0.6
              Accessible.id: objectName
              Accessible.role: Accessible.CheckBox
              Accessible.name: "Equalizer"
              Accessible.checked: checked
              Accessible.onPressAction: activate()
              Accessible.onToggleAction: activate()
              onClicked: root.audioCommand("bypass " + (checked ? "on" : "off"))

              Row {
                id: eqContent
                anchors.centerIn: parent
                spacing: spectrumRow.gap
                Label {
                  text: "EQ"
                  font.pixelSize: Style.font.bodySmall
                  anchors.verticalCenter: parent.verticalCenter
                }
                ToggleSwitch {
                  trackHeight: Style.space(15)
                  checked: eqPower.checked
                  foreground: root.foreground
                  interactive: false
                  anchors.verticalCenter: parent.verticalCenter
                }
              }
            }
          }
          CursorButton {
            id: devicesButton
            width: parent.width
            leftAlign: true
            text: root.output ? Audio.nodeLabel(root.output, Commons.I18n.t) : "Devices"
            iconText: root.devicesExpanded ? "▾" : "▸"
            tooltipText: root.devicesExpanded ? "Hide devices" : "Output and microphone"
            Accessible.id: "audio-devices"
            Accessible.role: Accessible.Button
            Accessible.name: tooltipText
            Accessible.onPressAction: activate()
            onClicked: root.devicesExpanded = !root.devicesExpanded
          }
          Repeater {
            model: root.outputDevices
            DeviceRow {
              required property var modelData
              readonly property var node: root.findNode(modelData)
              enabled: !!node
              text: Audio.nodeLabel(node, Commons.I18n.t)
              iconText: Audio.sinkGlyph(node)
              selected: modelData.name === root.outputName
              onClicked: if (!selected) root.audioCommand("set-output " + modelData.name)
            }
          }

          Separator { visible: root.devicesExpanded && (!!root.input || root.inputDevices.length > 0) }
          VolumeRow { inputControl: true; visible: root.devicesExpanded && (!!root.input || root.inputDevices.length > 0); enabled: root.inputKnown }
          Repeater {
            model: root.inputDevices
            DeviceRow {
              required property var modelData
              readonly property var node: root.findNode(modelData)
              enabled: !!node
              text: Audio.nodeLabel(node, Commons.I18n.t)
              iconText: Audio.sourceGlyph(node)
              selected: !!root.input && modelData.id === root.input.id
              onClicked: if (!selected) root.selectInput(node)
            }
          }

          Separator { visible: sourceModel.count > 0 }
          Repeater {
            model: sourceModel
            Toggle {
              id: sourceRow
              required property double streamId
              required property string sourceLabel
              required property bool excluded
              objectName: "oureq-source-" + streamId
              Accessible.id: objectName
              Accessible.role: Accessible.CheckBox
              Accessible.name: "Equalization for " + sourceLabel
              Accessible.checked: checked
              Accessible.onPressAction: activate()
              Accessible.onToggleAction: activate()
              label: sourceLabel
              property var pending: null
              property double pendingRequest: 0
              function clearPending() {
                pending = null
                pendingRequest = 0
                settle.stop()
              }
              function activate() { clicked() }
              width: panelColumn.width
              implicitHeight: Math.max(Style.space(34), Style.spacing.controlHeight)
              foreground: root.foreground
              fontFamily: root.fontFamily
              titleSize: Style.font.body
              checked: pending === null ? !excluded : pending
              hasCursor: root.cursor === sourceRow
              onHovered: hovered => { if (hovered) root.pointCursor(sourceRow) }
              onClicked: {
                if (pending !== null) return
                const requestId = root.audioCommand("source-eq " + streamId + (excluded ? " on" : " off"))
                if (requestId) {
                  pending = excluded
                  pendingRequest = requestId
                  settle.restart()
                }
              }
              onExcludedChanged: if (pending === !excluded) clearPending()
              Timer { id: settle; interval: 1200; onTriggered: sourceRow.clearPending() }
              Connections {
                target: root
                function onMixerRejected(requestId) {
                  if (requestId === sourceRow.pendingRequest) sourceRow.clearPending()
                }
                function onMixerReadyChanged() {
                  if (!root.mixerReady && sourceRow.pendingRequest) sourceRow.clearPending()
                }
              }
            }
          }

          Separator { }
          NowPlaying { width: parent.width; host: root }
        }
      }
    }
  }

  component Label: Text {
    textFormat: Text.PlainText
    color: root.foreground
    font.family: root.fontFamily
    font.pixelSize: Style.font.body
  }
  component Separator: PanelSeparator { foreground: root.foreground }
  component EqControl: CursorSurface {
    id: control
    signal clicked()
    function activate() { if (enabled) clicked() }
    implicitHeight: Math.max(Style.space(30), Style.spacing.controlHeight)
    foreground: root.foreground
    hasCursor: root.cursor === control
    HoverHandler {
      cursorShape: Qt.PointingHandCursor
      onHoveredChanged: if (hovered) root.pointCursor(control)
    }
    TapHandler { onTapped: control.activate() }
  }
  component CursorButton: Button {
    id: control
    foreground: root.foreground
    fontFamily: root.fontFamily
    hasCursor: root.cursor === control
    function activate() { clicked() }
    onHovered: hovered => { if (hovered) root.pointCursor(control) }
  }
  component DeviceRow: CursorButton {
    width: parent.width
    leftAlign: true
  }
  component VolumeRow: CursorSurface {
    id: volumeRow
    required property bool inputControl
    readonly property bool muted: inputControl ? root.inputMuted : root.outputMuted
    readonly property real level: inputControl ? root.inputVolume : root.displayedVolume
    readonly property real preview: slider.dragging ? slider.liveValue : level
    readonly property string percentText: enabled ? Commons.I18n.formatNumber(Math.round(preview * 100)) + "%" : "–"
    function activate() { mute() }
    function mute() { if (inputControl) root.muteInput(); else root.audioCommand("mute-toggle") }
    function adjust(step) { if (inputControl) root.setInputVolume(level + step * 0.05); else root.stepOutput(step) }

    width: parent.width
    implicitHeight: contents.implicitHeight + Style.spacing.controlGap
    foreground: root.foreground
    hasCursor: root.cursor === volumeRow
    outline: true

    Column {
      id: contents
      anchors.fill: parent
      anchors.margins: Style.space(4)
      Row {
        visible: volumeRow.inputControl
        width: parent.width
        Label {
          text: Commons.I18n.t("audio.input")
          width: Math.max(0, parent.width - percent.width)
          font.bold: true
        }
        Label {
          id: percent
          text: volumeRow.percentText
          opacity: volumeRow.muted ? 0.55 : 1
          font.bold: true
        }
      }
      PanelSlider {
        objectName: volumeRow.inputControl ? "input-volume" : "output-volume"
        Accessible.id: objectName
        Accessible.role: Accessible.Slider
        Accessible.name: volumeRow.inputControl ? "Input volume" : "Output volume"
        Accessible.description: volumeRow.percentText
        Accessible.onIncreaseAction: volumeRow.adjust(1)
        Accessible.onDecreaseAction: volumeRow.adjust(-1)
        implicitHeight: volumeRow.inputControl ? Math.max(Style.space(22), knobSize + Style.spacing.md) : Style.space(46)
        knobSize: volumeRow.inputControl ? Math.max(14, Math.round(Style.spacing.controlHeight * 0.38)) : Style.space(20)
        trackHeight: volumeRow.inputControl ? Math.max(4, Math.round(Style.spacing.controlHeight * 0.11)) : Style.space(8)
        step: volumeRow.inputControl ? 0.05 : 0.01
        id: slider
        width: parent.width
        bar: root.bar
        value: volumeRow.level
        enabled: volumeRow.inputControl || root.mixerReady
        opacity: volumeRow.muted ? 0.5 : 1
        visible: !volumeRow.inputControl || !!root.input
        onMoved: function(value) {
          if (volumeRow.inputControl) root.setInputVolume(value)
          else root.setMasterVolume(value)
        }
        onReleased: if (!volumeRow.inputControl) root.finishVolume()
        onRightClicked: volumeRow.mute()
      }
      Connections {
        target: root
        enabled: !volumeRow.inputControl
        function onMasterVolumeReset() {
          slider.dragging = false
          slider.liveValue = volumeRow.level
        }
      }
      Rectangle {
        visible: volumeRow.inputControl && !!root.peakInput
        width: parent.width
        height: Style.space(4)
        color: Util.alpha(root.foreground, 0.18)
        opacity: volumeRow.muted ? 0.35 : 1
        Rectangle { width: parent.width * Math.min(1, inputPeak.peak); height: parent.height; color: root.foreground }
      }
    }
    HoverHandler { onHoveredChanged: if (hovered) root.pointCursor(volumeRow) }
  }
}
