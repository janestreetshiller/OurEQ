#!/usr/bin/env python3
"""Capture EQ edits and measure steady-signal distortion on private PipeWire."""
import array
import math
import os
import select
import subprocess
import sys
import threading
import time

from native_audio import DEVICE, Lab, RATE, wait_for


def distortion(samples, frequency):
    # Integer cycles: fit the fundamental, measuring all remaining energy
    # (harmonics, noise, dropouts), rather than just output RMS.
    tail = samples[-RATE // 5:]
    phases = [math.tau * frequency * index / RATE for index in range(len(tail))]
    a = 2 * sum(value * math.sin(phase) for value, phase in zip(tail, phases)) / len(tail)
    b = 2 * sum(value * math.cos(phase) for value, phase in zip(tail, phases)) / len(tail)
    amplitude = math.hypot(a, b)
    assert amplitude > 1e-5, "The output lost the probe's fundamental"
    noise = math.sqrt(sum((value - a * math.sin(phase) - b * math.cos(phase)) ** 2
                         for value, phase in zip(tail, phases)) / len(tail))
    return amplitude, noise / (amplitude / math.sqrt(2))


def main():
    assert len(sys.argv) == 2, "Usage: native_quality.py /path/to/oureq"
    lab = Lab(sys.argv[1])
    try:
        lab.start()
        lab.command("--level", "0")
        lab.command("--band", "2", "105", "18", "1")
        source = lab.feed("quality-probe", .1, .05, frequency=105)
        wait_for("steady probe signal", lambda: lab.state().get("level", 0) > .05)
        capture = lab.spawn("quality-capture", "parec", "--raw", "--format=float32le",
                            "--rate=48000", "--channels=2", "--latency-msec=20",
                            "--device=" + DEVICE + ".monitor", stdout=subprocess.PIPE)
        errors, finished = [], []

        def edit():
            try:
                time.sleep(.2)
                for frequency, gain in [(105, 0), (105, 18), (105, 0),
                                        (300, 18), (80, 18), (105, 0)]:
                    lab.command("--band", "2", str(frequency), str(gain), "1")
                    time.sleep(.1)
            except BaseException as error:
                errors.append(error)
            finally:
                finished.append(time.monotonic())

        editor = threading.Thread(target=edit, daemon=True)
        editor.start()
        raw = bytearray()
        deadline = time.monotonic() + 8
        while time.monotonic() < deadline:
            if finished and time.monotonic() - finished[0] > .5:
                break
            ready, _, _ = select.select([capture.stdout], [], [], .05)
            if ready:
                chunk = os.read(capture.stdout.fileno(), 32768)
                assert chunk, "Native audio capture ended during EQ edits"
                raw.extend(chunk)
        editor.join(timeout=1)
        assert not editor.is_alive(), "EQ edits did not complete"
        if errors:
            raise errors[0]
        capture.terminate()
        capture.wait(timeout=2)
        pcm = array.array("f")
        pcm.frombytes(raw[:len(raw) // 8 * 8])
        if sys.byteorder != "little":
            pcm.byteswap()
        left, right = pcm[::2], pcm[1::2]
        assert len(left) > RATE // 2
        # Pulse capture may prepend one zero-filled quantum when attaching to
        # already-playing audio. Ignore capture preroll, not any EQ edit:
        # the first command is deliberately delayed until 200ms.
        edge = max(range(RATE // 10, len(left)),
                   key=lambda index: abs(left[index] - left[index - 1]))
        step = abs(left[edge] - left[edge - 1])
        assert step < .025, (f"EQ edit introduced a discontinuity: {step} full scale "
                            f"at {edge / RATE:.6f}s: {list(left[max(0, edge - 4):edge + 4])}; "
                            f"engine={lab.state().get('engine')}, error={lab.state().get('error')}")
        stereo_error = max(abs(a * .5 - b) for a, b in zip(left, right))
        assert stereo_error < 1e-6, f"Channel gain/order changed during edits: {stereo_error}"
        amplitude, thdn = distortion(left, 105)
        assert abs(amplitude / .1 - 1) < .01, f"Flat EQ changed the requested gain: {amplitude}"
        assert thdn < 1e-4, f"Steady native signal distortion/noise: {thdn}"
        print(f"PASS: native EQ edits peak step={step:.7f}, stereo error={stereo_error:.2g}, "
              f"steady THD+N={20 * math.log10(max(thdn, 1e-20)):.1f} dB")
        source.terminate()
        source.wait(timeout=2)

        # Measure the rendered response, not just whether the controller saved
        # the edit. Shelves provide half their gain at the center frequency.
        source = lab.feed("six-band-probe", .08, .04)
        wait_for("six-band probe signal", lambda: lab.state().get("level", 0) > .04)
        flat, _ = lab.measure()
        responses = []
        for band, expected_gain in enumerate((6, 12, 12, 12, 12, 6), 1):
            lab.command("--band", str(band), "1000", "12", "1")
            filtered, _ = lab.measure()
            gains = [20 * math.log10(actual / baseline)
                     for actual, baseline in zip(filtered, flat)]
            assert all(abs(gain - expected_gain) < .25 for gain in gains), (band, gains)
            responses.append(f"{gains[0]:.2f}")
            lab.command("--band", str(band), "1000", "0", "1")
        print("PASS: captured each of six native band gains (dB): " + ", ".join(responses))
        source.terminate()
        source.wait(timeout=2)

        lab.command("--band", "2", "20", "18", "1")
        lab.feed("limiter-quality", .2, .1, frequency=20)
        time.sleep(1)
        capture = lab.spawn("limiter-capture", "parec", "--raw", "--format=float32le",
                            "--rate=48000", "--channels=2", "--latency-msec=20",
                            "--device=" + DEVICE + ".monitor", stdout=subprocess.PIPE)
        raw = bytearray()
        wanted = RATE // 2 * 8
        deadline = time.monotonic() + 3
        while len(raw) < wanted and time.monotonic() < deadline:
            ready, _, _ = select.select([capture.stdout], [], [], .05)
            if ready:
                chunk = os.read(capture.stdout.fileno(), wanted - len(raw))
                assert chunk, "Native limiter capture ended"
                raw.extend(chunk)
        assert len(raw) == wanted, "Native limiter capture stalled"
        capture.terminate()
        capture.wait(timeout=2)
        pcm = array.array("f")
        pcm.frombytes(raw)
        if sys.byteorder != "little":
            pcm.byteswap()
        amplitude, thdn = distortion(pcm[::2], 20)
        assert .99 < amplitude <= 1.001, f"Limiter changed its ceiling: {amplitude}"
        assert thdn < 1e-4, f"Native limiter added bass distortion: {thdn}"
        assert max(abs(value) for value in pcm) <= 1.0 + 1e-6
        print(f"PASS: native overloaded bass THD+N={20 * math.log10(max(thdn, 1e-20)):.1f} dB, "
              f"ceiling={amplitude:.6f}")
    finally:
        lab.close()


if __name__ == "__main__":
    main()
