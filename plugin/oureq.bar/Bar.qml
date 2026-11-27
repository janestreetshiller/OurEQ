import QtQuick
import Quickshell
import Quickshell.Io
import qs.Commons
import qs.Ui

// The equalizer lives in the bar as three faders. Clicking it drops the panel
// down under the item; clicking again (or the panel's own click-away) folds it
// back. Right-click bypasses without opening anything. The mark follows the
// state the panel publishes, so a bypass reads without opening it.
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

  readonly property color foreground: (root.bar && root.bar.barForeground)
    ? root.bar.barForeground
    : "#f5f5f7"
  readonly property color markColor: (root.shaping || root.open)
    ? foreground
    : Qt.darker(foreground, 1.7)
  readonly property bool open: state.open === true
  readonly property bool running: state.engine === true
  readonly property bool bypassed: state.bypass === true
  readonly property bool shaping: running && !bypassed
  // Open and shaping read as the bar's foreground; a bypassed or stopped
  // equalizer sits back the way a dimmed bar mark does.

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

  BarIconButton {
    id: button
    anchors.fill: parent
    bar: root.bar
    tooltipText: "OurEQ — " + (root.bypassed ? "bypassed" : root.shaping ? "on" : "off")
    iconComponent: Component {
      Item {
        implicitWidth: 15
        implicitHeight: 15

        // Three faders: a low shelf, a peak and a high shelf, which is exactly
        // what the panel draws.
        Rectangle { x: 2.5; y: 2; width: 1; height: 11; color: root.markColor; opacity: root.shaping ? 0.55 : 0.4 }
        Rectangle { x: 7; y: 2; width: 1; height: 11; color: root.markColor; opacity: root.shaping ? 0.55 : 0.4 }
        Rectangle { x: 11.5; y: 2; width: 1; height: 11; color: root.markColor; opacity: root.shaping ? 0.55 : 0.4 }
        Rectangle { x: 1; y: 9; width: 4; height: 2; color: root.markColor }
        Rectangle { x: 5.5; y: 4; width: 4; height: 2; color: root.markColor }
        Rectangle { x: 10; y: 7; width: 4; height: 2; color: root.markColor }
      }
    }
    onPressed: function(buttonCode) {
      if (buttonCode === Qt.RightButton) root.bypass()
      else root.toggle()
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
