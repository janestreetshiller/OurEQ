#!/usr/bin/env bash
# Remove OurEQ and restore Omarchy's stock Audio control.
#
#   bash uninstall.sh
#   PREFIX=/some/prefix bash uninstall.sh
#
# Saved EQ presets and profiles under ~/.local/share/oureq are kept.
set -euo pipefail

prefix=${PREFIX:-$HOME/.local}
audio="$prefix/share/ouros/audio"
config=${XDG_CONFIG_HOME:-$HOME/.config}

restored=0
if [ -f "$audio/setup.py" ]; then
  if [ -n "${HYPRLAND_INSTANCE_SIGNATURE:-}" ] && command -v hyprctl >/dev/null 2>&1 \
      && command -v omarchy-restart-shell >/dev/null 2>&1; then
    PYTHONDONTWRITEBYTECODE=1 python3 "$audio/setup.py" disable
    restored=1
  fi
fi

if [ "$restored" = "0" ]; then
  if command -v systemctl >/dev/null 2>&1; then
    systemctl --user disable --now oureq.service >/dev/null 2>&1 || true
  fi
  echo "OurEQ: stop and remove the managed bindings from a logged-in desktop session if needed:" >&2
  echo "  bash $audio/uninstall.sh" >&2
fi

rm -f -- "$prefix/bin/oureq"
for file in setup.py ouros-audio omarchy-bindings.lua oureq.service IBMPlexSans-LICENSE.txt uninstall.sh; do
  rm -f -- "$audio/$file"
done
widget="$config/omarchy/plugins/oureq.bar"
for file in manifest.json Bar.qml SpeakerIcon.qml; do
  rm -f -- "$audio/oureq.bar/$file"
  # A marketplace install is a git clone; `omarchy plugin remove` owns it.
  [ -d "$widget/.git" ] || rm -f -- "$widget/$file"
done
rmdir -- "$widget" "$audio/oureq.bar" "$audio" 2>/dev/null || true

echo "OurEQ is removed. Saved presets and profiles were kept."
if [ -d "$widget/.git" ]; then
  echo "Remove the bar widget too with: omarchy plugin remove oureq.bar"
fi
