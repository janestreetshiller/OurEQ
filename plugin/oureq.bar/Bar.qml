import QtQuick
import Quickshell
import Quickshell.Io
import qs.Commons
import qs.Ui

// OurEQ lives in the bar as three faders. Clicking drops the panel down under
// the item; clicking again folds it. Right-click bypasses without opening
// anything. The mark takes its colour from the bar button itself, so it reads
// like every other mark on the bar and dims when the equalizer is off.
BarWidget {
  id: root
  moduleName: "oureq.bar"

  readonly property string statePath: (Quickshell.env("XDG_RUNTIME_DIR") || "/tmp") + "/oureq.state"
  readonly property var state: {
    try {
      return JSON.parse(stateView.text() || "{}")
    } catch (error) {
      return ({})
    }
  }

  readonly property bool open: state.open === true
  readonly property bool running: state.engine === true
  readonly property bool bypassed: state.bypass === true
  readonly property bool shaping: running && !bypassed
  readonly property int volumePercent: Math.round((state.volume === undefined ? 1 : state.volume) * 100)

  implicitWidth: button.implicitWidth
  implicitHeight: button.implicitHeight

  function anchorOf() {
    var window = button.QsWindow.window
    if (!window || !window.screen) return null
    var point = window.contentItem.mapFromItem(button, 0, 0)
    if (root.bar && typeof root.bar.windowScreenPoint === "function") {
      point = root.bar.windowScreenPoint(point, window)
    }
    return [Math.round(point.x), Math.round(point.y),
      Math.round(button.width), Math.round(button.height),
      String(window.screen.name || "")]
  }

  function toggle() {
    var anchor = anchorOf()
    var command = ["oureq-open", "--toggle"]
    if (anchor) command = command.concat(["--at", anchor.join(",")])
    Quickshell.execDetached(command)
  }

  function bypass() {
    Quickshell.execDetached(["oureq-open", "--bypass"])
  }

  // The wheel is the mixer: five points a notch, the same volume the panel's
  // fader and the system's own keys move.
  function nudgeVolume(delta) {
    // A relative step: the application measures it against the live mixer, so
    // a stale state file can never turn one notch into a jump.
    Quickshell.execDetached(["oureq-open", "--volume-step", delta > 0 ? "5" : "-5"])
  }

  BarIconButton {
    id: button
    anchors.fill: parent
    bar: root.bar
    tooltipText: "OurEQ — " + (root.bypassed ? "bypassed" : root.shaping ? "on" : "off")
      + (root.running ? " · " + root.volumePercent + "%" : "")
    iconComponent: Component {
      Item {
        implicitWidth: 16
        implicitHeight: 16

        // Three faders: a low shelf, a peak and a high shelf, which is what
        // the panel draws. The handles sit at the heights the response has.
        Rectangle { x: 2; y: 2; width: 1.5; height: 12; radius: 0.75; color: button.foreground; opacity: 0.5 }
        Rectangle { x: 7.25; y: 2; width: 1.5; height: 12; radius: 0.75; color: button.foreground; opacity: 0.5 }
        Rectangle { x: 12.5; y: 2; width: 1.5; height: 12; radius: 0.75; color: button.foreground; opacity: 0.5 }
        Rectangle { x: 0.5; y: 10; width: 4.5; height: 2.5; radius: 1.25; color: button.foreground }
        Rectangle { x: 5.75; y: 5; width: 4.5; height: 2.5; radius: 1.25; color: button.foreground }
        Rectangle { x: 11; y: 7.5; width: 4.5; height: 2.5; radius: 1.25; color: button.foreground }
      }
    }
    opacity: root.shaping || root.open ? 1.0 : 0.55
    onPressed: function(buttonCode) {
      if (buttonCode === Qt.RightButton) root.bypass()
      else root.toggle()
    }
    onWheelMoved: function(delta) {
      root.nudgeVolume(delta)
    }
  }

  FileView {
    id: stateView
    path: root.statePath
    watchChanges: true
    printErrors: false
    onFileChanged: reload()
  }
}
