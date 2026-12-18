#!/usr/bin/env python3
"""Real PCM control acceptance on private PipeWire, never the desktop server.

Usage: python3 tests/native_controls.py /absolute/path/to/oureq
"""
import json
import math
import socket
import sys
import time

from native_audio import Lab, wait_for


def request(lab, message):
    with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as client:
        client.settimeout(5)
        client.connect(str(lab.root / "runtime/oureq.sock"))
        client.sendall(message.encode())
        client.shutdown(socket.SHUT_WR)
        chunks = []
        while chunk := client.recv(4096):
            chunks.append(chunk)
        return b"".join(chunks).decode()


def main():
    assert len(sys.argv) == 2, __doc__
    lab = Lab(sys.argv[1])
    try:
        lab.start()
        command = lab.command
        settings = lambda: lab.state()["settings"]
        command("--level", "-6")
        command("--eq", "on")
        command("--limiter", "off")
        command("--reverb", "0", "1", "0.5")
        command("--solo", "off")
        for index in range(1, 7):
            command("--band-kind", str(index), "peaking")
            command("--band", str(index), "1000", "0", "1")
        lab.feed("controls-tone", 0.025, 0.025, frequency=1000)
        time.sleep(0.4)
        reference = lab.measure()[0]
        expected = 0.025 / math.sqrt(2) * 10 ** (-6 / 20)
        assert all(abs(value / expected - 1) < 0.08 for value in reference), reference

        def response():
            # Allow the actual processing ramp, not just the status writer, to settle.
            time.sleep(0.12)
            rms, peak = lab.measure()
            assert math.isfinite(peak) and peak < 0.5, (rms, peak)
            assert all(value > 0 for value in rms), rms
            db = [20 * math.log10(value / base) for value, base in zip(rms, reference)]
            assert abs(db[0] - db[1]) < 0.2, db
            return db[0]

        def near(actual, expected, tolerance=0.8):
            assert abs(actual - expected) < tolerance, (actual, expected)

        # Gain, center frequency and Q each have independently audible effects.
        command("--band", "2", "1000", "9", "1")
        near(response(), 9)
        command("--band", "2", "1000", "-9", "1")
        near(response(), -9)
        command("--band", "2", "4000", "9", "1")
        assert response() < 1.5
        command("--band", "2", "1400", "9", "0.3")
        broad = response()
        command("--band", "2", "1400", "9", "8")
        narrow = response()
        assert broad > narrow + 5, (broad, narrow)

        # Shelves affect opposite sides of the same test tone.
        for kind, boosted_cutoff, flat_cutoff in [
            ("low_shelf", "4000", "250"), ("high_shelf", "250", "4000")
        ]:
            assert request(lab, f"band-kind 2 {kind}") == "ok"
            command("--band", "2", boosted_cutoff, "9", "0.7")
            near(response(), 9, 1.2)
            command("--band", "2", flat_cutoff, "9", "0.7")
            near(response(), 0, 1.2)

        # At an octave into the stopband every extra section must attenuate PCM,
        # rather than merely changing the label or persisted slope number.
        for kind, cutoff, pass_cutoff in [
            ("low_pass", "500", "4000"), ("high_pass", "2000", "250")
        ]:
            command("--band-kind", "2", kind)
            assert settings()["bands"][1]["gain_db"] == 0
            command("--band", "2", cutoff, "0", "0.70710678")
            previous = 0
            for slope in (12, 24, 36, 48):
                assert request(lab, f"band-slope 2 {slope}") == "ok"
                measured = response()
                print(f"PCM {kind} cutoff {cutoff} Hz, 1 kHz tone, {slope} dB/oct: {measured:.2f} dB")
                assert measured < previous - 8, (kind, slope, previous, measured)
                previous = measured
            command("--band", "2", pass_cutoff, "0", "0.70710678")
            near(response(), 0, 1.0)

        # Solo must remove another audible node, and off must restore it.
        command("--band-kind", "2", "peaking")
        command("--band", "2", "1000", "6", "1")
        command("--band", "3", "1000", "-9", "1")
        both = response()
        print(f"PCM solo: B2 +6 and B3 -9 at 1 kHz, no solo {both:.2f} dB")
        near(both, -3)
        assert request(lab, "solo 2") == "ok"
        assert settings()["solo"] == 1
        soloed = response()
        print(f"PCM solo: solo 2 {soloed:.2f} dB")
        near(soloed, 6)
        command("--solo", "3")
        near(response(), -9)
        command("--solo", "off")
        assert settings()["solo"] is None
        released = response()
        print(f"PCM solo: released {released:.2f} dB")
        near(released, -3)

        # Every invalid request leaves both live and persisted settings unchanged.
        before = settings()
        saved = (lab.root / "data/oureq/session.json").read_bytes()
        invalid = [
            "band-kind 0 peaking", "band-kind 7 low_pass", "band-kind 2 unknown",
            "band-kind 2", "band-kind 2 low_pass extra", "band-slope 2 24",
            "band-slope 7 12", "band-slope 2 NaN", "band-slope 2 256",
            "solo 0", "solo 7", "solo NaN", "solo off extra",
            "band 2 NaN 0 1", "band 2 1000 inf 1", "band 2 1000 0 -1",
            "band 2 19 0 1", "band 2 1000 19 1", "reverb 0.5 NaN 0.5",
            "bypass invalid",
        ]
        for message in invalid:
            assert request(lab, message).startswith("error "), message
            assert settings() == before, message
            assert (lab.root / "data/oureq/session.json").read_bytes() == saved, message
        near(response(), -3)
        command("--band-kind", "2", "low_pass")
        command("--band", "2", "500", "0", "0.70710678")
        before = settings()
        for slope in ("0", "18", "49", "-12", "12.5", "12 extra"):
            result = lab.run(lab.binary, "--band-slope", "2", slope, check=False)
            assert result.returncode != 0, slope
            assert settings() == before, slope
        assert request(lab, "band 2 500 1 1").startswith("error ")
        assert settings() == before

        # Edits preserve Master and bypass, even while temporarily inaudible.
        command("--eq", "off")
        command("--band-slope", "2", "36")
        command("--solo", "2")
        assert settings()["level_db"] == -6
        assert settings()["bypass"] is True
        near(response(), 0)
        assert request(lab, "bypass off") == "ok"
        assert settings()["bypass"] is False
        filtered = response()
        assert filtered < -30, filtered

        # Restart from persisted settings and measure the restored audio, not just JSON.
        before = settings()
        persisted = json.loads((lab.root / "data/oureq/session.json").read_text())
        assert persisted["settings"] == before
        command("--quit")
        lab.engine.wait(timeout=20)
        wait_for("old control socket removed", lambda: not (lab.root / "runtime/oureq.sock").exists())
        lab.engine = lab.spawn("engine-restarted", lab.binary, "--headless")
        wait_for("restored controls", lambda: lab.state().get("engine") is True
                 and lab.state().get("settings") == before)
        time.sleep(0.4)
        near(response(), filtered, 1.0)
        command("--solo", "off")
        near(response(), filtered - 9, 1.0)

        # Below ceiling the limiter must be transparent, not a fake level switch.
        for index in (2, 3):
            command("--band-kind", str(index), "peaking")
            command("--band", str(index), "1000", "0", "1")
        near(response(), 0)
        command("--limiter", "on")
        near(response(), 0)

        # Sum three individually sub-full-scale sources on the private master.
        # Their DC signals cannot cancel from independently scheduled start phases.
        # Master remains -6 dB; the sum still exceeds its output ceiling.
        for index in range(3):
            lab.feed(f"limiter-hot-{index}", 0.9, 0.9, frequency=0)
        time.sleep(0.4)
        limited, limited_peak = lab.measure()
        assert limited_peak <= 1.00001, (limited, limited_peak)
        assert all(0.9 < value <= 1.00001 for value in limited), limited
        command("--limiter", "off")
        time.sleep(0.12)
        unlimited, unlimited_peak = lab.measure()
        assert unlimited_peak > 1.25, (unlimited, unlimited_peak)
        assert all(value > 1.25 for value in unlimited), unlimited
        assert all(on < off * 0.8 for on, off in zip(limited, unlimited))
        command("--limiter", "on")
        time.sleep(0.12)
        restored, restored_peak = lab.measure()
        assert restored_peak <= 1.00001, (restored, restored_peak)
        assert all(abs(after - before) < 0.03 for after, before in zip(restored, limited))
        assert settings()["level_db"] == -6
        assert settings()["bypass"] is False
        print("PASS: native frequency/gain/Q, kinds, slopes, solo, bypass, limiter, atomic errors and restart PCM")
    finally:
        lab.close()


if __name__ == "__main__":
    main()
