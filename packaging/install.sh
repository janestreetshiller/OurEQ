#!/usr/bin/env bash
# Install OurEQ for the current user from an unpacked release directory.
#
#   ./install.sh                 install binary, panel, icon and bar widget
#   ./install.sh --no-bar        leave the bar widget alone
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
install -m644 "$here/oureq.desktop" "$share/applications/oureq.desktop"
install -m644 "$here/oureq.png" "$share/icons/hicolor/256x256/apps/oureq.png"

if [ "$with_bar" = 1 ]; then
  plugin="$config/omarchy/plugins/oureq.bar"
  install -d "$plugin"
  install -m644 "$here/plugin/oureq.bar/Bar.qml" "$plugin/Bar.qml"
  install -m644 "$here/plugin/oureq.bar/manifest.json" "$plugin/manifest.json"
  # An older release installed the same widget under a different directory and
  # the same manifest id; two copies of one id confuse the shell's registry.
  stale="$config/omarchy/plugins/our-eq.bar"
  if [ -f "$stale/manifest.json" ] && grep -q '"oureq.bar"' "$stale/manifest.json"; then
    rm -rf "$stale"
  fi
  if command -v omarchy >/dev/null 2>&1; then
    OMARCHY_PATH=${OMARCHY_PATH:-/usr/share/omarchy} \
      omarchy plugin enable oureq.bar --section right >/dev/null 2>&1 || true
  fi
fi

if command -v soloist >/dev/null 2>&1 || [ -x "$HOME/.local/bin/soloist" ]; then
  spotify="Soloist is installed: link it from the panel's ⋯ menu (Link Spotify…)."
else
  spotify="Optional: install Soloist for headless Spotify, then link it from the ⋯ menu."
fi

cat <<MESSAGE
OurEQ is installed.

  Open the panel      oureq-open
  Command line        oureq --status | --volume 65 | --bypass | --quit
  $spotify

The first launch takes the output through the equalizer. Quitting hands it
back at the level the mixer was set to.
MESSAGE
