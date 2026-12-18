#!/usr/bin/env python3
"""Measure real reverb output: python3 tests/native_reverb.py /path/to/oureq."""
import array
import json
import math
import os
import select
import subprocess
import sys
import threading
import time

from native_audio import DEVICE, Lab

RATE = 48_000


def measure(binary, mix, decay, tone):
    # A fresh graph per case prevents a previous long tail contaminating it.
    lab = Lab(binary)
    try:
        lab.start()
        lab.command("--reverb", str(mix), str(decay), str(tone))
        capture = lab.spawn("capture", "parec", "--raw", "--format=float32le",
                            "--rate=48000", "--channels=2", "--latency-msec=20",
                            "--device=" + DEVICE + ".monitor", stdout=subprocess.PIPE)
        source = lab.spawn("probe", "pacat", "--playback", "--raw", "--format=float32le",
                           "--rate=48000", "--channels=2", "--latency-msec=20",
                           "--device=ouros_eq", "--property=application.name=ReverbProbe",
                           stdin=subprocess.PIPE)
        samples = array.array("f", [0.0]) * (int(RATE * .6) * 2)
        for frame in range(int(RATE * .02)):
            value = .15 * (math.sin(math.tau * 400 * frame / RATE)
                           + math.sin(math.tau * 8000 * frame / RATE))
            samples.extend((value, value * .5))
        samples.extend(array.array("f", [0.0]) * (RATE * 2))
        if sys.byteorder != "little":
            samples.byteswap()

        def send():
            try:
                source.stdin.write(samples.tobytes())
                source.stdin.flush()
            except BrokenPipeError:
                pass
            finally:
                try:
                    source.stdin.close()
                except BrokenPipeError:
                    pass

        thread = threading.Thread(target=send, daemon=True)
        lab.feeders.append(thread)
        thread.start()
        raw = bytearray()
        wanted = int(RATE * 1.4) * 8
        deadline = time.monotonic() + 4
        while len(raw) < wanted and time.monotonic() < deadline:
            ready, _, _ = select.select([capture.stdout], [], [], .2)
            if ready:
                chunk = os.read(capture.stdout.fileno(), wanted - len(raw))
                if not chunk:
                    break
                raw.extend(chunk)
        assert len(raw) == wanted, (len(raw), wanted)
        capture.terminate()
        capture.wait(timeout=2)
        source.terminate()
        source.wait(timeout=2)
        thread.join(timeout=2)
        pcm = array.array("f")
        pcm.frombytes(raw)
        if sys.byteorder != "little":
            pcm.byteswap()
        mono = pcm[::2]
        onset = next((index for index, value in enumerate(mono) if abs(value) > 1e-5), None)
        assert onset is not None, "Native reverb path produced no signal"

        def window(start, end):
            block = mono[onset + int(start * RATE):onset + int(end * RATE)]
            assert len(block) == int(end * RATE) - int(start * RATE)
            return block

        def rms(block):
            return math.sqrt(sum(value * value for value in block) / len(block))

        tail = window(.15, .35)
        high = [tail[index] - tail[index - 1] for index in range(1, len(tail))]
        return {"tail_rms": rms(tail), "late_rms": rms(window(.4, .6)), "high_rms": rms(high)}
    finally:
        lab.close()


def main():
    assert len(sys.argv) == 2, __doc__
    cases = [("dry", 0, 1, .5), ("wet", .7, 1, .5),
             ("short", 1, .2, .5), ("long", 1, 4, .5),
             ("dark", 1, 4, 0), ("bright", 1, 4, 1)]
    results = {}
    for name, mix, decay, tone in cases:
        results[name] = measure(sys.argv[1], mix, decay, tone)
        print(json.dumps({"case": name, **results[name]}), flush=True)
    assert results["dry"]["tail_rms"] < 1e-8, results
    assert results["wet"]["tail_rms"] > 1e-4, results
    assert results["long"]["late_rms"] > max(1e-4, results["short"]["late_rms"] * 10), results
    assert results["bright"]["high_rms"] > results["dark"]["high_rms"] * 1.5, results
    print("PASS: Mix adds real wet output; Decay changes tail length; Tone changes high-frequency tail energy")


if __name__ == "__main__":
    main()
