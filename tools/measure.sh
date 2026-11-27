#!/usr/bin/env bash
# Prove the shape by capture, not by ear: play a tone into the equalizer sink,
# capture what reaches a private probe sink, and report the level.
#
# Runs with the panel folded (--hidden), so what is measured is the audio path
# on its own. Leaves the machine as it found it.
#
#   tools/measure.sh
set -euo pipefail
root=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
binary=${MEASURE_BINARY:-$root/target/release/oureq}
runtime=${MEASURE_RUNTIME:-/tmp/oureq-measure}
probe=oureq_probe
export XDG_RUNTIME_DIR=$runtime
export XDG_DATA_HOME=$runtime/data
# Changing the runtime directory hides the session's PulseAudio socket; keep
# talking to the server that is already running.
if [ -z "${PULSE_SERVER:-}" ] && [ -S "/run/user/$(id -u)/pulse/native" ]; then
  export PULSE_SERVER="unix:/run/user/$(id -u)/pulse/native"
fi
mkdir -p "$runtime" "$XDG_DATA_HOME"

pkill -x oureq 2>/dev/null || true
sleep 0.3
original_default=$(pactl get-default-sink)
# With a compositor around, the panel runs folded the way the owner leaves it;
# without one, the audio path runs on its own.
if [ -n "${WAYLAND_DISPLAY:-}" ]; then
  app_mode=(--hidden)
else
  app_mode=(--headless)
fi
cleanup() {
  pkill -x oureq 2>/dev/null || true
  pactl set-default-sink "$original_default" 2>/dev/null || true
  for id in $(pactl list short modules | awk -v p="sink_name=$probe" '$0 ~ p {print $1}'); do
    pactl unload-module "$id" 2>/dev/null || true
  done
}
trap cleanup EXIT

if ! pactl list short sinks | grep -q "$probe"; then
  pactl load-module module-null-sink sink_name=$probe \
    sink_properties=device.description=OurEQProbe format=float32le rate=48000 channels=2 >/dev/null
fi
pactl set-default-sink "$probe"

python3 - "$runtime/tone.raw" <<'PY'
import math, struct, sys
rate = 48000
frames = rate * 3
with open(sys.argv[1], "wb") as out:
    for i in range(frames):
        value = 0.1 * math.sin(2 * math.pi * 1000.0 * i / rate)
        out.write(struct.pack("<ff", value, value))
PY

# A session file the app will load: target the probe, a peaking node at 1 kHz.
"$binary" --headless >/dev/null 2>&1 &
for _ in $(seq 80); do [ -S "$runtime/oureq.sock" ] && break; sleep 0.05; done
"$binary" --quit >/dev/null 2>&1 || true
pkill -x oureq 2>/dev/null || true
sleep 0.3

session="$XDG_DATA_HOME/oureq/session.json"
python3 - "$session" "$probe" <<'PY'
import json, sys
path, target = sys.argv[1], sys.argv[2]
with open(path) as handle:
    body = json.load(handle)
body["target"] = target
settings = body["settings"]
settings["automation"] = None
settings["bypass"] = False
settings["auto_gain"] = False
settings["limiter"] = False
settings["trim_db"] = 0.0
for band in settings["bands"]:
    band["gain_db"] = 0.0
settings["bands"][3]["freq"] = 1000.0
settings["bands"][3]["q"] = 2.0
with open(path, "w") as handle:
    json.dump(body, handle)
PY

measure() {
  local gain=$1 toggle_bypass=$2 label=$3
  python3 - "$session" "$gain" <<'PY'
import json, sys
path, gain = sys.argv[1], float(sys.argv[2])
with open(path) as handle:
    body = json.load(handle)
body["settings"]["bands"][3]["gain_db"] = gain
body["settings"]["bypass"] = False
with open(path, "w") as handle:
    json.dump(body, handle)
PY
  rm -f "$runtime/oureq.state"
  "$binary" "${app_mode[@]}" >>"$runtime/app.log" 2>&1 &
  for _ in $(seq 100); do
    grep -q '"engine":true' "$runtime/oureq.state" 2>/dev/null && break
    sleep 0.05
  done
  if ! grep -q '"engine":true' "$runtime/oureq.state" 2>/dev/null; then
    echo "the equalizer did not start: $(tail -3 "$runtime/app.log")" >&2
    exit 1
  fi
  if [ "$(pactl get-default-sink)" != "ouros_eq" ]; then
    echo "the equalizer did not take the output" >&2
    exit 1
  fi
  if [ "$toggle_bypass" = "toggle" ]; then
    "$binary" --bypass
    sleep 0.3
  fi
  sleep 0.3
  parec --device=$probe.monitor --format=float32le --rate=48000 --channels=2 \
    --latency-msec=30 --raw >"$runtime/capture-$label.raw" 2>/dev/null &
  capture=$!
  sleep 0.35
  pacat --playback --device=ouros_eq --format=float32le --rate=48000 --channels=2 \
    --raw <"$runtime/tone.raw" 2>/dev/null &
  playback=$!
  sleep 1.1
  kill "$playback" 2>/dev/null || true
  kill "$capture" 2>/dev/null || true
  wait "$capture" 2>/dev/null || true
  "$binary" --quit >/dev/null 2>&1 || true
  pkill -x oureq 2>/dev/null || true
  sleep 0.4
}

measure 0 no dry
measure 6 no boost
measure -6 no cut
measure 6 toggle bypassed

python3 - "$runtime" <<'PY'
import math, struct, sys, pathlib
root = pathlib.Path(sys.argv[1])
def level(name):
    data = (root / f"capture-{name}.raw").read_bytes()
    samples = struct.unpack(f"<{len(data)//4}f", data)
    mono = samples[len(samples)//4: len(samples)*3//4]
    if not mono:
        return float("nan")
    return math.sqrt(sum(v*v for v in mono) / len(mono))
reference = level("dry")
for name, label in [("dry", "flat"), ("boost", "+6 dB at 1 kHz"), ("cut", "-6 dB at 1 kHz"), ("bypassed", "bypassed")]:
    value = level(name)
    db = 20 * math.log10(value / reference) if reference > 0 and value > 0 else float("nan")
    print(f"{label:22} {db:+7.2f} dB")
PY
