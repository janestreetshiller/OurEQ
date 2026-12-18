#!/usr/bin/env python3
"""Exercise the native master on private PipeWire sockets, never the desktop server.

Usage: python3 tests/native_audio.py /absolute/path/to/oureq
"""
import array
import json
import math
import os
from pathlib import Path
import select
import shutil
import subprocess
import sys
import tempfile
import threading
import time

RATE = 48000
DEVICE = "alsa_output.oureq_test"


def wait_for(description, predicate, seconds=30):
    deadline = time.monotonic() + seconds
    while time.monotonic() < deadline:
        value = predicate()
        if value:
            return value
        time.sleep(0.04)
    raise AssertionError(f"Timed out waiting for {description}")


class Lab:
    def __init__(self, binary):
        self.binary = str(Path(binary).resolve(strict=True))
        self.directory = tempfile.TemporaryDirectory(prefix="oureq-native-")
        self.root = Path(self.directory.name)
        self.children = []
        self.logs = []
        self.feeders = []
        self.stop = threading.Event()
        for name in ["runtime", "data/oureq", "config", "cache"]:
            (self.root / name).mkdir(parents=True, exist_ok=True)
        self.env = os.environ.copy()
        self.env.update(HOME=str(self.root), XDG_RUNTIME_DIR=str(self.root / "runtime"),
                        XDG_DATA_HOME=str(self.root / "data"), XDG_CONFIG_HOME=str(self.root / "config"),
                        XDG_CACHE_HOME=str(self.root / "cache"), PIPEWIRE_REMOTE="pipewire-0",
                        PIPEWIRE_RUNTIME_DIR=str(self.root / "runtime"),
                        PULSE_SERVER="unix:" + str(self.root / "runtime/pulse/native"))
        self.env.pop("WAYLAND_DISPLAY", None)
        self.env.pop("DISPLAY", None)
        self.engine = None

    def spawn(self, name, *command, **kwargs):
        log = open(self.root / (name + ".log"), "wb")
        self.logs.append(log)
        child = subprocess.Popen(command, env=self.env, stdin=kwargs.pop("stdin", subprocess.DEVNULL),
                                 stdout=kwargs.pop("stdout", log), stderr=log, **kwargs)
        self.children.append(child)
        return child

    def run(self, *command, check=True):
        return subprocess.run(command, env=self.env, capture_output=True, text=True,
                              timeout=30, check=check)

    def pactl(self, *args):
        return self.run("pactl", *args).stdout

    def state(self):
        try:
            return json.loads((self.root / "runtime/oureq.state").read_text())
        except (FileNotFoundError, json.JSONDecodeError):
            return {}

    def command(self, *args):
        return self.run(self.binary, *args)

    def start(self):
        bus = self.spawn("dbus", "dbus-daemon", "--session", "--nofork", "--print-address=1",
                         stdout=subprocess.PIPE)
        ready, _, _ = select.select([bus.stdout], [], [], 3)
        assert ready, "Private D-Bus did not start"
        self.env["DBUS_SESSION_BUS_ADDRESS"] = bus.stdout.readline().decode().strip()
        self.spawn("pipewire", "pipewire")
        wait_for("private PipeWire", lambda: (self.root / "runtime/pipewire-0").exists())
        self.spawn("pulse", "pipewire-pulse")
        wait_for("private PulseAudio socket", lambda: (self.root / "runtime/pulse/native").exists())
        # Policy only: this instance cannot enumerate or claim real audio hardware.
        self.spawn("policy", "wireplumber", "--profile=policy")
        self.pactl("load-module", "module-null-sink", "sink_name=" + DEVICE,
                   "format=float32le", "rate=48000", "channels=2", "channel_map=front-left,front-right")
        wait_for("policy selecting the isolated output",
                 lambda: self.pactl("get-default-sink").strip() == DEVICE)
        self.pactl("set-sink-volume", DEVICE, "100%")
        self.pactl("set-sink-mute", DEVICE, "0")
        legacy = {"target": DEVICE, "device_volume": 1.0,
                  "settings": {"trim_db": -6.0, "limiter": True}}
        (self.root / "data/oureq/session.json").write_text(json.dumps(legacy))
        self.engine = self.spawn("engine", self.binary, "--headless")
        wait_for("native engine", lambda: self.state().get("engine") is True)
        assert self.state()["settings"]["level_db"] == -6.0, self.state()
        assert "ouros_eq.master" in self.pactl("list", "short", "sinks")

    def feed(self, name, left, right, frequency=1000):
        child = self.spawn(name, "pacat", "--playback", "--raw", "--format=float32le",
                           "--rate=48000", "--channels=2", "--latency-msec=20", "--device=ouros_eq",
                           "--property=application.name=" + name,
                           "--property=application.id=md.ouros.test." + name,
                           "--property=node.name=" + name, stdin=subprocess.PIPE)
        samples = array.array("f")
        # Repeat complete periods; a fixed 100ms packet reverses phase at
        # boundaries for tones such as 105Hz and manufactures distortion.
        period = RATE // math.gcd(RATE, frequency) if frequency else 1
        frames = ((RATE // 10 + period - 1) // period) * period
        for frame in range(frames):
            wave = math.sin(2 * math.pi * frequency * frame / RATE) if frequency else 1.0
            samples.extend((left * wave, right * wave))
        if sys.byteorder != "little":
            samples.byteswap()
        block = samples.tobytes()
        def send():
            try:
                while not self.stop.is_set():
                    child.stdin.write(block)
                    child.stdin.flush()
            except (BrokenPipeError, OSError, ValueError):
                pass
            finally:
                try:
                    child.stdin.close()
                except BrokenPipeError:
                    pass
        thread = threading.Thread(target=send, daemon=True)
        thread.start()
        self.feeders.append(thread)
        return child

    def measure(self):
        capture = self.spawn("capture", "parec", "--raw", "--format=float32le", "--rate=48000",
                             "--channels=2", "--latency-msec=20", "--device=" + DEVICE + ".monitor",
                             stdout=subprocess.PIPE)
        expected = RATE * 2 * 4 // 2
        raw = bytearray()
        deadline = time.monotonic() + 4
        while len(raw) < expected and time.monotonic() < deadline:
            ready, _, _ = select.select([capture.stdout], [], [], 0.2)
            if ready:
                chunk = os.read(capture.stdout.fileno(), expected - len(raw))
                if not chunk:
                    break
                raw.extend(chunk)
        capture.terminate()
        capture.wait(timeout=2)
        assert len(raw) == expected, f"Captured {len(raw)} of {expected} PCM bytes"
        samples = array.array("f")
        samples.frombytes(raw)
        if sys.byteorder != "little":
            samples.byteswap()
        # Discard connection warm-up; evaluate the final quarter-second.
        samples = samples[len(samples) // 2:]
        channels = (samples[0::2], samples[1::2])
        rms = [math.sqrt(sum(x*x for x in ch) / len(ch)) for ch in channels]
        peak = max(abs(x) for x in samples)
        return rms, peak

    def close(self):
        self.stop.set()
        for child in reversed(self.children):
            if child.poll() is None:
                child.terminate()
        for child in reversed(self.children):
            try:
                child.wait(timeout=2)
            except subprocess.TimeoutExpired:
                child.kill()
                child.wait()
        for thread in self.feeders:
            thread.join(timeout=1)
        for child in self.children:
            if child.stdout is not None:
                child.stdout.close()
        for log in self.logs:
            log.close()
        self.directory.cleanup()


def main():
    assert len(sys.argv) == 2, __doc__
    for tool in ["pipewire", "pipewire-pulse", "wireplumber", "pactl", "pacat", "parec", "dbus-daemon"]:
        assert shutil.which(tool), f"Required tool missing: {tool}"
    lab = Lab(sys.argv[1])
    try:
        lab.start()
        lab.feed("native-test-a", 0.2, -0.1)
        wait_for("test stream", lambda: lab.state().get("sources"))
        wait_for("summed output signal", lambda: lab.state().get("level", 0) > 0.09)
        wet, _ = lab.measure()
        expected = 0.2 * 10 ** (-6 / 20) / math.sqrt(2)
        assert abs(wet[0] - expected) < 0.006, (wet, expected)
        assert abs(wet[1] / wet[0] - 0.5) < 0.02, wet
        lab.command("--eq", "off")
        dry, _ = lab.measure()
        assert abs(dry[0] - wet[0]) < 0.003, (wet, dry)
        lab.command("--level", "-60")
        _, silent = lab.measure()
        assert silent < 1e-7, silent
        for invalid in ["0.1", "-60.1", "NaN", "inf"]:
            assert lab.run(lab.binary, "--level", invalid, check=False).returncode != 0
            assert lab.state()["settings"]["level_db"] == -60
        lab.command("--level", "-12")
        quiet, _ = lab.measure()
        assert abs(quiet[0] / wet[0] - 10 ** (-6 / 20)) < 0.03, (quiet, wet)
        source = next(s for s in lab.state()["sources"] if s["name"] == "native-test-a")
        lab.command("--source-eq", str(source["id"]), "off")
        excluded, _ = lab.measure()
        assert abs(excluded[0] - quiet[0]) < 0.003, (excluded, quiet)
        lab.command("--level", "0")
        lab.feed("native-test-b", 0.9, -0.45, frequency=0)
        lab.feed("native-test-c", 0.9, -0.45, frequency=0)
        wait_for("combined streams", lambda: len(lab.state().get("sources", [])) >= 3)
        _, peak = lab.measure()
        assert peak <= 1.00001, peak
        assert lab.state().get("limiting_db", 0) > 0, lab.state()
        assert "100%" in lab.pactl("get-sink-volume", DEVICE)
        assert lab.pactl("get-sink-mute", DEVICE).strip() == "Mute: no"
        lab.command("--level", "-12")
        lab.command("--reverb", "0.2", "1.5", "0.4")
        reverb = lab.state()["settings"]["reverb"]
        assert abs(reverb["mix"] - 0.2) < 1e-6 and abs(reverb["tone"] - 0.4) < 1e-6
        for values in [("1.1", "1.5", "0.4"), ("0.2", "0.1", "0.4"),
                       ("0.2", "1.5", "NaN"), ("0.2", "1.5")]:
            assert lab.run(lab.binary, "--reverb", *values, check=False).returncode != 0
            assert lab.state()["settings"]["reverb"] == reverb
        lab.command("--quit")
        lab.engine.wait(timeout=20)
        assert lab.pactl("get-default-sink").strip() == DEVICE
        wait_for("private sinks to unload", lambda: "ouros_eq" not in lab.pactl("list", "short", "sinks"))
        lab.engine = lab.spawn("restart", lab.binary, "--headless")
        wait_for("restarted native engine", lambda: lab.state().get("engine") is True)
        assert lab.state()["settings"]["level_db"] == -12, lab.state()
        assert lab.state()["settings"]["reverb"] == reverb
        print("PASS: native master migration, stereo, bypass, floor, bounds, excluded sources, combined limiter, device preservation, restoration and restart")
    except BaseException as error:
        if isinstance(error, subprocess.CalledProcessError):
            print(error.stderr, file=sys.stderr)
        for log in lab.root.glob("*.log"):
            text = log.read_text(errors="replace")
            if text:
                print(f"--- {log.name} ---\n{text[-10000:]}", file=sys.stderr)
        raise
    finally:
        lab.close()


if __name__ == "__main__":
    main()
