#!/usr/bin/env bash
# Render the drop-down and its states without touching a live session.
#
# The better part of the work is done by the application itself: `oureq
# --snapshot` renders the real panel offscreen, so the menus, the keys overlay
# and a shaped curve come out of exactly the code the bar runs. The compositor
# pass is there to show the thing the offscreen pass cannot: that the panel is a
# layer surface dropped under the bar item, not a window in the tiling layout.
#
#     tools/preview.sh /tmp/oureq-shots
#
# Optional environment:
#   PREVIEW_RUNTIME   runtime directory for the headless compositor
#   PREVIEW_THEME     an Omarchy theme directory to render against
#   PREVIEW_FONT      a font file to set the panel in
set -euo pipefail

root=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
out=${1:-/tmp/oureq-shots}
runtime=${PREVIEW_RUNTIME:-/tmp/oureq-preview}
binary=$root/target/release/oureq
mkdir -p "$out" "$runtime"
chmod 700 "$runtime"

if [ ! -x "$binary" ]; then
  echo "build first: cargo build --release" >&2
  exit 1
fi

export OUREQ_THEME_DIR=${PREVIEW_THEME:-}
export OUREQ_FONT=${PREVIEW_FONT:-}
[ -z "${OUREQ_THEME_DIR:-}" ] && unset OUREQ_THEME_DIR
[ -z "${OUREQ_FONT:-}" ] && unset OUREQ_FONT

shot() {
  magick "$out/$1.ppm" "$out/$1.png" 2>/dev/null \
    || convert "$out/$1.ppm" "$out/$1.png"
  echo "$out/$1.png"
}

# The panel itself, in every state it can hold.
for view in panel shaped linked hover presets more spotify stereo mid-side keys; do
  "$binary" --snapshot "$out/$view.ppm" --view "$view"
  shot "$view"
done

# The placement: a headless compositor, a window underneath, and the drop-down
# anchored to the top edge.
display=$(ls "$runtime" 2>/dev/null | grep -E '^wayland-[0-9]+$' | head -1 || true)
if [ -z "$display" ]; then
  cat >"$runtime/sway.conf" <<'CONF'
output HEADLESS-1 resolution 1600x1000 position 0 0
bar { mode invisible }
xwayland enable=false
CONF
  XDG_RUNTIME_DIR=$runtime WLR_BACKENDS=headless WLR_RENDERER=pixman \
    WLR_LIBINPUT_NO_DEVICES=1 setsid sway -c "$runtime/sway.conf" \
    >"$runtime/sway.log" 2>&1 &
  for _ in $(seq 100); do
    display=$(ls "$runtime" 2>/dev/null | grep -E '^wayland-[0-9]+$' | head -1 || true)
    [ -n "$display" ] && break
    sleep 0.1
  done
fi
if [ -n "$display" ]; then
  export XDG_RUNTIME_DIR=$runtime
  export WAYLAND_DISPLAY=$display
  export SWAYSOCK=$(ls "$runtime"/sway-ipc.*.sock | head -1)
  export XDG_DATA_HOME=$runtime/data
  setsid foot -T "anything under the panel" sh -c 'sleep 30' >/dev/null 2>&1 || true
  sleep 1
  "$binary" --toggle --at 1200,0,30,28,HEADLESS-1 >/dev/null 2>&1 &
  sleep 1.5
  grim -o HEADLESS-1 "$out/dropdown.png"
  echo "$out/dropdown.png"
  "$binary" --hide
  sleep 0.4
  grim -o HEADLESS-1 "$out/folded.png"
  echo "$out/folded.png"
  "$binary" --quit || true
fi
