import QtQuick
import Quickshell
import Quickshell.Io
import Quickshell.Services.Mpris
import qs.Commons
import qs.Ui
import "root:/plugins/services/media/MediaModel.js" as Media

Column {
  id: card
  required property var host
  readonly property color foreground: host.foreground
  readonly property string fontFamily: host.fontFamily
  property string preferred: ""
  spacing: Style.space(5)

  // Selection is a control target, not a playback or queue transfer.
  readonly property var providers: {
    if (!host.opened) return []
    const players = Mpris.players.values.filter(player => Media.playerCanControl(player))
      .sort((a, b) => a.dbusName.localeCompare(b.dbusName))
      .map(player => ({ key: player.dbusName, player: player }))
    if (host.state.spotify_active === true) players.unshift({ key: "soloist" })
    return players
  }
  readonly property var current: providers.find(provider => provider.key === preferred)
    || providers.find(provider => provider.player ? provider.player.isPlaying : host.state.spotify_playing === true)
    || providers[0] || null
  readonly property bool soloist: current?.key === "soloist"
  readonly property var player: current?.player ?? null
  readonly property bool playing: soloist ? host.state.spotify_playing === true : player?.isPlaying === true
  readonly property var song: soloist ? host.state.spotify_song : null
  readonly property string title: soloist ? (song?.title ?? "") : (player?.trackTitle ?? "")
  readonly property string artist: soloist ? (song?.artist ?? "") : (player?.trackArtist ?? "")
  readonly property string artwork: soloist ? (song?.artwork ?? "") : (player?.trackArtUrl ?? "")
  readonly property string musicError: soloist ? (host.state.spotify_error ?? "") : ""
  readonly property string trackUri: {
    if (!host.opened) return ""
    if (soloist) return song?.uri ?? ""
    if (player?.dbusName !== "org.mpris.MediaPlayer2.spotify") return ""
    const url = player.metadata?.["xesam:url"]
    if (typeof url !== "string") return ""
    const match = /^(?:spotify:track:|https:\/\/open\.spotify\.com\/track\/)([A-Za-z0-9]{22})$/.exec(url)
    return match && match[0] === url ? "spotify:track:" + match[1] : ""
  }
  property int trackRevision: 0
  property bool statusPending: false
  property var accountRequest: null
  property var saved: null
  property string accountError: ""
  property bool connectNeeded: false
  readonly property bool canSetSaved: trackUri !== "" && saved !== null && !accountRequest && accountError === ""

  onTrackUriChanged: {
    ++trackRevision
    saved = null
    accountError = ""
    connectNeeded = false
    statusPending = trackUri !== ""
    if (statusPending) Qt.callLater(querySaved)
  }
  Component.onCompleted: {
    if (trackUri) {
      statusPending = true
      Qt.callLater(querySaved)
    }
  }

  function querySaved() {
    if (!statusPending || accountRequest || !trackUri) return
    statusPending = false
    startAccount("saved-status")
  }

  function startAccount(action) {
    const uri = trackUri
    accountRequest = { uri, action, revision: trackRevision }
    accountProcess.command = ["oureq-spotify", action, uri]
    accountProcess.running = true
  }

  function finishAccount(text, started, success) {
    const request = accountRequest
    if (!request) return
    accountRequest = null
    // A -> B -> A still needs a fresh read. Never apply a previous selection's
    // reply or turn its in-flight mutation into a mutation of the new track.
    if (request.revision !== trackRevision || request.uri !== trackUri) {
      if (statusPending) Qt.callLater(querySaved)
      return
    }
    let result = null
    try { result = JSON.parse(text) } catch (_) {}
    if (success && result?.ok === true && result.uri === request.uri && typeof result.saved === "boolean"
        && (request.action === "saved-status" || result.saved === (request.action === "like"))) {
      saved = result.saved
      return
    }
    const mutation = request.action !== "saved-status"
    const rejected = result?.ok === false
    connectNeeded = rejected && result.connectNeeded === true
    const detail = rejected ? (typeof result.error === "string" ? result.error : result.error?.message) : ""
    const message = !started ? "OurEQ’s Spotify account helper isn’t installed."
      : typeof detail === "string" && detail.trim() ? detail.trim()
      : mutation ? "Spotify did not confirm the change." : "Could not check Spotify Liked Songs."
    const uncertain = started && mutation && (!rejected || result.mutationMayHaveApplied !== false)
    accountError = uncertain ? message + " Reopen this card to check whether it applied." : message
  }

  Process {
    id: accountProcess
    stdout: StdioCollector { id: accountOutput }
    onExited: (exitCode, exitStatus) => card.finishAccount(accountOutput.text, true, exitCode === 0 && exitStatus === 0)
    // Failed-to-start has no exited signal.
    onRunningChanged: if (!running && card.accountRequest) card.finishAccount("", false, false)
  }

  Row {
    id: songRow
    visible: !!card.current
    width: parent.width
    spacing: Style.space(9)
    Item {
      width: Style.space(64)
      height: width
      anchors.verticalCenter: parent.verticalCenter
      Rectangle { anchors.fill: parent; color: card.foreground; opacity: 0.08 }
      Image {
        id: cover
        anchors.fill: parent
        source: card.host.opened ? card.artwork : ""
        sourceSize.width: width * 2
        sourceSize.height: height * 2
        asynchronous: true
        fillMode: Image.PreserveAspectCrop
        clip: true
        visible: status === Image.Ready
      }
      MusicLabel {
        anchors.centerIn: parent
        visible: !cover.visible
        text: "♪"
        font.pixelSize: Style.font.subtitle
        opacity: 0.68
      }
    }
    Column {
      anchors.verticalCenter: parent.verticalCenter
      width: Math.max(0, songRow.width - Style.space(64) - songRow.spacing
        - (heartButton.visible ? heartButton.width + songRow.spacing : 0))
      MusicLabel {
        width: parent.width
        text: card.title || "Nothing playing"
        font.pixelSize: Style.font.subtitle
        font.bold: true
      }
      MusicLabel {
        width: parent.width
        visible: text !== ""
        text: card.artist
        opacity: 0.72
      }
    }
    PanelActionButton {
      id: heartButton
      anchors.verticalCenter: parent.verticalCenter
      visible: card.trackUri !== "" && (card.saved !== null || card.accountError === "")
      enabled: card.canSetSaved
      size: Style.space(38)
      foreground: card.foreground
      fontFamily: card.fontFamily
      hasCursor: card.host.cursor === heartButton
      iconText: card.saved === null ? "…" : card.saved ? "\uF004" : "\uF08A"
      tooltipText: card.saved === null ? "Checking Spotify Liked Songs"
        : card.saved ? "Remove from Spotify Liked Songs" : "Save to Spotify Liked Songs"
      Accessible.id: "spotify-liked-track"
      Accessible.role: Accessible.Button
      Accessible.name: tooltipText
      Accessible.onPressAction: activate()
      function activate() {
        if (card.canSetSaved) card.startAccount(card.saved ? "unlike" : "like")
      }
      onClicked: activate()
      onHovered: hovered => { if (hovered) card.host.pointCursor(heartButton) }
    }
  }

  Row {
    id: connection
    visible: card.musicError !== "" || card.accountError !== ""
    width: parent.width
    spacing: Style.space(4)
    MusicLabel {
      id: connectionNote
      width: Math.max(0, connection.width - (connectButton.visible ? connectButton.width + connection.spacing : 0))
      text: card.musicError !== "" ? card.musicError : card.accountError
      opacity: 0.72
      anchors.verticalCenter: parent.verticalCenter
    }
    Button {
      id: connectButton
      visible: card.connectNeeded
      text: "Connect"
      tooltipText: "Link your Spotify account to save songs"
      foreground: card.foreground
      fontFamily: card.fontFamily
      anchors.verticalCenter: parent.verticalCenter
      hasCursor: card.host.cursor === connectButton
      Accessible.id: "spotify-account-connect"
      Accessible.role: Accessible.Button
      Accessible.name: tooltipText
      Accessible.onPressAction: activate()
      function activate() {
        if (!visible) return
        card.host.close()
        Quickshell.execDetached(["oureq-spotify", "--connect"])
      }
      onClicked: activate()
      onHovered: hovered => { if (hovered) card.host.pointCursor(connectButton) }
    }
  }
  property var cursorItems: [heartButton, connectButton]

  component MusicLabel: Text {
    textFormat: Text.PlainText
    font.family: card.fontFamily
    font.pixelSize: Style.font.body
    color: card.foreground
    elide: Text.ElideRight
  }
}
