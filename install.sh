#!/usr/bin/env bash
# Install OurEQ and enable Omarchy's Audio integration in one step.
#
#   bash install.sh                  install for the current user
#   PREFIX=/some/prefix bash install.sh
#
# Run it as your desktop user in an Omarchy terminal. Nothing is written
# outside $PREFIX and Omarchy's own per-user configuration.
set -euo pipefail

VERSION="1.9.0"
REPO="janestreetshiller/OurEQ"
prefix=${PREFIX:-$HOME/.local}
here=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd -P)

# --ask: started by the bar widget right after a marketplace install. Asks
# once; a "no" is remembered so the widget never asks again.
if [ "${1:-}" = "--ask" ]; then
  shift
  declined="${XDG_STATE_HOME:-$HOME/.local/state}/oureq/setup-declined"
  echo "OurEQ adds an equalizer to Omarchy's Audio control."
  echo "Setup downloads the verified OurEQ $VERSION release and replaces the"
  echo "stock Audio widget with OurEQ (undo any time with its uninstaller)."
  echo
  if ! gum confirm "Finish setting up OurEQ now?"; then
    mkdir -p -- "$(dirname -- "$declined")"
    : >"$declined"
    echo "Skipped. Run it later with: bash $here/install.sh"
    exit 0
  fi
  rm -f -- "$declined"
fi

# Running from a source checkout: fetch the matching verified release first.
if [ ! -x "$here/bin/oureq" ] || [ ! -f "$here/share/ouros/audio/setup.py" ]; then
  if [ "${OUREQ_BOOTSTRAP:-0}" = "1" ]; then
    echo "OurEQ: release files are missing from $here" >&2
    exit 1
  fi
  arch=$(uname -m)
  case "$arch" in
    x86_64|aarch64) ;;
    *) echo "OurEQ: no release package for architecture $arch" >&2; exit 1 ;;
  esac
  for tool in curl sha256sum tar; do
    command -v "$tool" >/dev/null 2>&1 || { echo "OurEQ: missing $tool" >&2; exit 1; }
  done
  tmp=$(mktemp -d "${TMPDIR:-/tmp}/oureq-install.XXXXXX")
  trap 'rm -rf -- "$tmp"' EXIT
  base="${OUREQ_RELEASE_BASE:-https://github.com/$REPO/releases/download/v$VERSION}"
  name="oureq-$VERSION-$arch"
  echo "Downloading OurEQ $VERSION for $arch…"
  curl -fsSL --retry 3 --connect-timeout 15 "$base/$name.tar.gz" -o "$tmp/$name.tar.gz"
  curl -fsSL --retry 3 --connect-timeout 15 "$base/$name.tar.gz.sha256" -o "$tmp/$name.tar.gz.sha256"
  (cd "$tmp" && sha256sum -c "$name.tar.gz.sha256")
  tar -xzf "$tmp/$name.tar.gz" -C "$tmp"
  OUREQ_BOOTSTRAP=1 exec "$tmp/$name/install.sh" "$@"
fi

[ "$(uname -s)" = "Linux" ] || { echo "OurEQ supports Linux/Omarchy only." >&2; exit 1; }
[ "$(id -u)" -ne 0 ] || { echo "Run OurEQ setup as your desktop user, not root." >&2; exit 1; }
for tool in python3 systemctl hyprctl omarchy-restart-shell; do
  command -v "$tool" >/dev/null 2>&1 || { echo "OurEQ: missing $tool — is this an Omarchy desktop?" >&2; exit 1; }
done
if [ -z "${HYPRLAND_INSTANCE_SIGNATURE:-}" ]; then
  echo "OurEQ: run this from a terminal inside your logged-in Omarchy desktop session." >&2
  exit 1
fi

install -d "$prefix/bin" "$prefix/share/ouros/audio/oureq.bar"
install -m755 "$here/bin/oureq" "$prefix/bin/oureq"
for file in setup.py ouros-audio omarchy-bindings.lua oureq.service IBMPlexSans-LICENSE.txt; do
  install -m644 "$here/share/ouros/audio/$file" "$prefix/share/ouros/audio/$file"
done
chmod 755 "$prefix/share/ouros/audio/ouros-audio"
for file in manifest.json Bar.qml SpeakerIcon.qml; do
  install -m644 "$here/share/ouros/audio/oureq.bar/$file" "$prefix/share/ouros/audio/oureq.bar/$file"
done
install -m755 "$here/uninstall.sh" "$prefix/share/ouros/audio/uninstall.sh"

PYTHONDONTWRITEBYTECODE=1 python3 "$prefix/share/ouros/audio/setup.py" enable

echo
echo "OurEQ $VERSION is installed and running."
echo "  Audio card:   click the speaker in the Omarchy bar (or Super+Ctrl+A)"
echo "  Equalizer:    $prefix/bin/oureq --show"
echo "  Status:       $prefix/bin/oureq --status"
echo "  Remove:       bash $prefix/share/ouros/audio/uninstall.sh"
