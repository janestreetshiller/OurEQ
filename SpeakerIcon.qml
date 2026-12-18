import QtQuick
import QtQuick.Shapes

// A speaker with three waves on a 24-unit grid. Every wave is always part of
// the geometry, so the icon keeps one size and position in the bar; the level
// only decides how many are lit, one per third of the output volume.
Shape {
  id: speaker

  property color ink: "white"
  // Output volume, 0..1; PipeWire can report more than 1.
  property real level: 0
  property bool muted: false
  property int duration: 140

  readonly property int waves: muted || level <= 0 ? 0 : Math.min(3, Math.ceil(level * 3 - 1e-6))
  readonly property real dim: 0.22
  property real wave1: muted ? 0 : waves >= 1 ? 1 : dim
  property real wave2: muted ? 0 : waves >= 2 ? 1 : dim
  property real wave3: muted ? 0 : waves >= 3 ? 1 : dim
  property real cross: muted ? 1 : 0

  function inkAt(opacity) { return Qt.rgba(ink.r, ink.g, ink.b, ink.a * opacity) }

  width: 24
  height: 24
  preferredRendererType: Shape.CurveRenderer

  Behavior on wave1 { NumberAnimation { duration: speaker.duration; easing.type: Easing.OutCubic } }
  Behavior on wave2 { NumberAnimation { duration: speaker.duration; easing.type: Easing.OutCubic } }
  Behavior on wave3 { NumberAnimation { duration: speaker.duration; easing.type: Easing.OutCubic } }
  Behavior on cross { NumberAnimation { duration: speaker.duration; easing.type: Easing.OutCubic } }

  ShapePath {
    fillColor: speaker.ink
    strokeColor: speaker.ink
    strokeWidth: 1
    joinStyle: ShapePath.RoundJoin
    startX: 2.25; startY: 9
    PathLine { x: 6; y: 9 }
    PathLine { x: 10.25; y: 4.5 }
    PathLine { x: 10.25; y: 19.5 }
    PathLine { x: 6; y: 15 }
    PathLine { x: 2.25; y: 15 }
    PathLine { x: 2.25; y: 9 }
  }
  ShapePath {
    fillColor: "transparent"
    strokeColor: speaker.inkAt(speaker.wave1)
    strokeWidth: 1.7
    capStyle: ShapePath.RoundCap
    PathAngleArc { centerX: 10.6; centerY: 12; radiusX: 3.8; radiusY: 3.8; startAngle: -46; sweepAngle: 92; moveToStart: true }
  }
  ShapePath {
    fillColor: "transparent"
    strokeColor: speaker.inkAt(speaker.wave2)
    strokeWidth: 1.7
    capStyle: ShapePath.RoundCap
    PathAngleArc { centerX: 10.6; centerY: 12; radiusX: 6.6; radiusY: 6.6; startAngle: -46; sweepAngle: 92; moveToStart: true }
  }
  ShapePath {
    fillColor: "transparent"
    strokeColor: speaker.inkAt(speaker.wave3)
    strokeWidth: 1.7
    capStyle: ShapePath.RoundCap
    PathAngleArc { centerX: 10.6; centerY: 12; radiusX: 9.4; radiusY: 9.4; startAngle: -46; sweepAngle: 92; moveToStart: true }
  }
  // A transparent path leaves the shape's bounds, so the cross ends exactly
  // where the outer wave does: muting never rescales or shifts the icon.
  ShapePath {
    fillColor: "transparent"
    strokeColor: speaker.inkAt(speaker.cross)
    strokeWidth: 1.7
    capStyle: ShapePath.RoundCap
    startX: 14; startY: 9
    PathLine { x: 20; y: 15 }
    PathMove { x: 20; y: 9 }
    PathLine { x: 14; y: 15 }
  }
}
