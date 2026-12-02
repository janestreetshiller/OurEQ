#!/usr/bin/env bash
# Install OurEQ for the current user from an unpacked release directory.
#
#   ./install.sh                 install OurEQ and the native Omarchy audio integration
#   ./install.sh --no-bar        install without shell integration or autostart
#   PREFIX=/usr/local ./install.sh
#
# Nothing is written outside the user's own directories unless PREFIX says so.
set -euo pipefail

here=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
prefix=${PREFIX:-$HOME/.local}
config=${XDG_CONFIG_HOME:-$HOME/.config}
with_bar=1
[ "${1:-}" = "--no-bar" ] && with_bar=0

bin="$prefix/bin"
share="$prefix/share"

install -d "$bin" "$share/applications" "$share/icons/hicolor/256x256/apps"
install -m755 "$here/oureq" "$bin/oureq"
install -m755 "$here/oureq-open" "$bin/oureq-open"
install -m755 "$here/oureq-media" "$bin/oureq-media"
install -m755 "$here/oureq-ouros" "$bin/oureq-ouros"
install -m755 "$here/oureq-spotify" "$bin/oureq-spotify"
if [ -x "$here/ouros-spotify-account" ]; then
  install -m755 "$here/ouros-spotify-account" "$bin/ouros-spotify-account"
fi
install -m755 "$here/oureq-volume" "$bin/oureq-volume"
install -m644 "$here/oureq.desktop" "$share/applications/oureq.desktop"
install -m644 "$here/oureq.png" "$share/icons/hicolor/256x256/apps/oureq.png"

if [ "$with_bar" = 1 ]; then
  plugin="$config/omarchy/plugins/oureq.bar"
  install -d "$plugin"
  install -m644 "$here/plugin/oureq.bar/"*.qml "$plugin/"
  install -m644 "$here/plugin/oureq.bar/manifest.json" "$plugin/manifest.json"

  shell="$config/omarchy/shell.json"
  source="$shell"
  if [ ! -f "$source" ]; then
    source="${OMARCHY_PATH:-/usr/share/omarchy}/config/omarchy/shell.json"
  fi
  if [ -f "$source" ] && jq -e 'any(.bar.layout[]?[]?; .id == "omarchy.audio" or .id == "oureq.bar")' "$source" >/dev/null; then
    # Keep one audio and media control in the stock Audio slot.
    updated=$(mktemp "$config/omarchy/.shell-oureq.XXXXXX")
    trap 'rm -f -- "$updated"' EXIT
    jq 'any(.bar.layout[]?[]?; .id == "omarchy.audio") as $has_stock |
      .bar.layout |= with_entries(.value |= map(
        select(.id != "omarchy.media" and .id != "omarchy.microphone") |
        if .id == "omarchy.audio" then .id = "oureq.bar"
        elif $has_stock and .id == "oureq.bar" then empty
        else . end
      ))' "$source" >"$updated"
    chmod --reference="$source" "$updated"
    mv -f -- "$updated" "$shell"
    trap - EXIT
  elif command -v omarchy >/dev/null 2>&1 &&
       ! { [ -f "$shell" ] && jq -e 'any(.bar.layout[]?[]?; .id == "oureq.bar")' "$shell" >/dev/null; }; then
    omarchy-shell -q shell rescanPlugins
    omarchy plugin enable oureq.bar
  fi
  if command -v omarchy-shell >/dev/null 2>&1; then
    omarchy-shell -q shell rescanPlugins
  fi

  bindings="$config/hypr/bindings.lua"
  if [ -f "$bindings" ]; then
    install -m644 "$here/omarchy-bindings.lua" "$config/hypr/oureq.lua"
    if ! grep -Fxq 'require("hypr.oureq")' "$bindings"; then
      printf '\nrequire("hypr.oureq")\n' >>"$bindings"
    fi
  fi

  units="$config/systemd/user"
  install -d "$units"
  install -m644 "$here/oureq.service" "$units/oureq.service"
  systemctl --user enable oureq.service
fi

if command -v soloist >/dev/null 2>&1 || [ -x "$HOME/.local/bin/soloist" ]; then
  spotify="Soloist is installed: link it from the panel's ⋯ menu (Link Spotify…)."
else
  spotify="Optional: install Soloist for headless Spotify, then link it from the ⋯ menu."
fi

cat <<MESSAGE
OurEQ is installed.

  Omarchy audio      Volume, output, per-app EQ and Spotify
  Equalizer editor   oureq-open
  Command line       oureq --status | --volume 65 | --bypass | --quit
  $spotify

The graphical session starts OurEQ. To start it in this session, run
systemctl --user start oureq.service after quitting any manually launched copy.
MESSAGE
