#!/usr/bin/env python3
"""Private output-switch regression: python3 tests/native_outputs.py /path/to/oureq."""
from contextlib import contextmanager
import json
import os
import shutil
import subprocess
import sys

from native_audio import DEVICE, Lab, wait_for

SECOND = "alsa_output.oureq_test_second"
MASTER = "ouros_eq.master"
FILTERS = {"ouros_eq.output", "ouros_eq.master.output"}


def install_probes(lab):
    """Forward real audio tools, with one explicitly armed link failure."""
    tools = {name: shutil.which(name) for name in ("pactl", "pw-link")}
    directory = lab.root / "bin"
    directory.mkdir()
    script = f"""#!{sys.executable}
import json
import os
import subprocess
from pathlib import Path
import sys

root = Path({str(lab.root)!r})
tools = {tools!r}
name = Path(sys.argv[0]).name
args = sys.argv[1:]
if name == "pw-link":
    try:
        (root / "fail-next-link").unlink()
    except FileNotFoundError:
        pass
    else:
        (root / "link-failure-fired").write_text(json.dumps(args))
        print("Injected one-shot output attachment failure", file=sys.stderr)
        sys.exit(1)
if name == "pactl" and args == ["--format=json", "list", "sinks"] and (root / "jack-unplugged").exists():
    sinks = json.loads(subprocess.check_output([tools[name], *args]))
    for sink in sinks:
        if sink["name"] == {SECOND!r}:
            sink["ports"] = [{{"availability": "not available"}}]
    print(json.dumps(sinks))
    sys.exit(0)
if name == "pactl" and (root / "trace-handoff").exists():
    if args and args[0] in ("move-sink-input", "set-default-sink"):
        fd = os.open(root / "routing.log", os.O_WRONLY | os.O_CREAT | os.O_APPEND, 0o600)
        try:
            os.write(fd, (json.dumps(args) + "\\n").encode())
        finally:
            os.close(fd)
os.execv(tools[name], [tools[name], *args])
"""
    for name in tools:
        path = directory / name
        path.write_text(script)
        path.chmod(0o755)
    lab.env["PATH"] = str(directory) + os.pathsep + lab.env.get("PATH", "")


@contextmanager
def handoff(lab):
    """Watch only the switch, excluding intentional startup/shutdown hand-back."""
    sinks = json.loads(lab.pactl("--format=json", "list", "sinks"))
    physical = {DEVICE, SECOND}
    physical.update(str(sink["index"]) for sink in sinks if sink["name"] in physical)
    log = lab.root / "routing.log"
    log.write_text("")
    marker = lab.root / "trace-handoff"
    marker.touch()
    try:
        yield
    finally:
        marker.unlink()
    for line in log.read_text().splitlines():
        args = json.loads(line)
        assert args[-1] not in physical, f"Handoff exposed unattenuated hardware: {args}"


def device_levels(lab):
    sinks = json.loads(lab.pactl("--format=json", "list", "sinks"))
    return {sink["name"]: (sink["volume"], sink["mute"])
            for sink in sinks if sink["name"] in (DEVICE, SECOND)}


def route(lab, target):
    """Require both stereo stages, not merely a published destination string."""
    objects = json.loads(lab.run("pw-dump", "--no-colors").stdout)
    nodes = {int(obj["id"]): obj for obj in objects
             if obj["type"] == "PipeWire:Interface:Node"}
    names = {ident: obj["info"]["props"].get("node.name") for ident, obj in nodes.items()}
    ports = {int(obj["id"]): obj for obj in objects
             if obj["type"] == "PipeWire:Interface:Port"}
    edges, links = [], []
    for obj in objects:
        if obj["type"] != "PipeWire:Interface:Link":
            continue
        info = obj["info"]
        source = names.get(int(info["output-node-id"]))
        destination = names.get(int(info["input-node-id"]))
        if source not in FILTERS and destination not in FILTERS:
            continue
        if info["state"] not in ("paused", "active"):
            return None
        output_port, input_port = int(info["output-port-id"]), int(info["input-port-id"])
        if output_port not in ports or input_port not in ports:
            return None
        edges.append((source, destination,
                      ports[output_port]["info"]["props"].get("audio.channel"),
                      ports[input_port]["info"]["props"].get("audio.channel")))
        links.append((int(obj["id"]), output_port, input_port))
    expected = [(source, destination, channel, channel)
                for source, destination in [("ouros_eq", "ouros_eq.output"),
                                            ("ouros_eq.output", MASTER),
                                            (MASTER, "ouros_eq.master.output"),
                                            ("ouros_eq.master.output", target)]
                for channel in ("FL", "FR")]
    if sorted(edges) != sorted(expected):
        return None
    # Serials distinguish a torn-down/recreated graph even if IDs were recycled.
    identity = sorted((ident, nodes[ident]["info"]["props"]["object.serial"])
                      for ident, name in names.items() if name in FILTERS)
    return identity, sorted(links)


def assert_selected(lab, target, settings, levels):
    wait_for("native stereo route to " + target, lambda: route(lab, target))
    wait_for("published output and profile", lambda: (
        lab.state().get("engine") is True
        and lab.state().get("output") == target
        and lab.state().get("settings") == settings))
    assert lab.pactl("get-default-sink").strip() == "ouros_eq"
    assert device_levels(lab) == levels, device_levels(lab)


def select_output(lab, target, settings, levels):
    with handoff(lab):
        lab.command("--set-output", target)
        assert_selected(lab, target, settings, levels)


def assert_rejected_atomically(lab, target, current, settings, levels):
    assert_selected(lab, current, settings, levels)
    before = lab.state()
    stable = {key: before[key] for key in ("output", "settings", "engine", "volume", "muted")}
    persisted = {name: (lab.root / "data/oureq" / name).read_bytes()
                 for name in ("session.json", "profiles.json")}
    graph = route(lab, current)
    result = lab.run(lab.binary, "--set-output", target, check=False)
    assert result.returncode != 0, f"Accepted unavailable output {target}"
    assert "not connected" in result.stderr.lower(), result.stderr
    after = lab.state()
    assert {key: after[key] for key in stable} == stable, (before, after)
    assert route(lab, current) == graph, "Rejected selection rebuilt or changed the playing graph"
    assert {name: (lab.root / "data/oureq" / name).read_bytes()
            for name in persisted} == persisted, "Rejected selection changed saved profiles/session"
    assert_selected(lab, current, settings, levels)


def assert_attachment_rollback(lab, target, current, settings, levels):
    assert_selected(lab, current, settings, levels)
    before = lab.state()
    stable = {key: before[key] for key in ("output", "settings", "engine", "volume", "muted")}
    persisted = {name: (lab.root / "data/oureq" / name).read_bytes()
                 for name in ("session.json", "profiles.json")}
    reference, _ = lab.measure()
    assert min(reference) > 1e-5, reference
    with handoff(lab):
        marker = lab.root / "fail-next-link"
        marker.touch()
        result = lab.run(lab.binary, "--set-output", target, check=False)
        assert result.returncode != 0, "Accepted an output whose native attachment failed"
        assert not marker.exists(), "Switch never attempted a native link"
        assert (lab.root / "link-failure-fired").exists(), "Link failure was not injected"
        # Rollback may recreate native filters; only preflight rejection requires
        # exact graph identity. The restored route must carry real stereo audio.
        assert_selected(lab, current, settings, levels)
        after = lab.state()
        assert {key: after[key] for key in stable} == stable, (before, after)
        assert {name: (lab.root / "data/oureq" / name).read_bytes()
                for name in persisted} == persisted, "Failed attachment changed saved profiles/session"
        resumed, _ = lab.measure()
        for actual, expected in zip(resumed, reference):
            assert abs(actual / expected - 1) < 0.05, (reference, resumed)


def add_second(lab):
    module = lab.pactl("load-module", "module-null-sink", "sink_name=" + SECOND,
                       "format=float32le", "rate=48000", "channels=2",
                       "channel_map=front-left,front-right").strip()
    lab.pactl("set-sink-volume", SECOND, "67%")
    lab.pactl("set-sink-mute", SECOND, "1")
    return module


def main():
    assert len(sys.argv) == 2, __doc__
    for tool in ("pipewire", "pipewire-pulse", "wireplumber", "pactl", "pacat", "parec",
                 "pw-dump", "pw-link", "timeout", "dbus-daemon"):
        assert shutil.which(tool), f"Required tool missing: {tool}"
    lab = Lab(sys.argv[1])
    try:
        install_probes(lab)
        lab.start()
        lab.pactl("set-sink-volume", DEVICE, "31%")
        lab.pactl("set-sink-mute", DEVICE, "0")
        levels = device_levels(lab)
        assert set(levels) == {DEVICE}, levels
        initial = lab.state()["settings"]

        # Both the curve and the master differ; level alone cannot pass this test.
        lab.command("--band", "2", "1000", "-3", "1.5")
        lab.command("--level", "-9")
        first = lab.state()["settings"]
        assert first["bands"][1]["freq"] == 1000
        assert first["bands"][1]["gain_db"] == -3
        assert first["bands"][1]["q"] == 1.5
        assert first["level_db"] == -9
        assert_selected(lab, DEVICE, first, levels)
        lab.feed("native-output-switch", 0.2, -0.1)
        wait_for("live application source", lambda: lab.state().get("sources"))
        reference, _ = lab.measure()
        assert reference[0] > 1e-5, reference
        # A lost filter link on the same device must not route live streams
        # around both the EQ and the final attenuator while the graph repairs.
        previous = route(lab, DEVICE)
        assert previous, "No native route before link removal"
        with handoff(lab):
            lab.run("pw-link", "-d", str(previous[1][0][0]))
            # The graph heartbeat is 30 seconds; link removal is not a pactl
            # event, so the periodic safety check repairs this route.
            wait_for("repair of the native route",
                     lambda: (current := route(lab, DEVICE)) and current != previous,
                     seconds=35)
            assert_selected(lab, DEVICE, first, levels)
        repaired, _ = lab.measure()
        for actual, expected in zip(repaired, reference):
            assert abs(actual / expected - 1) < 0.05, (reference, repaired)

        # A new output is adopted without a menu click or a new system default,
        # and applications stay on OurEQ while it rebuilds the stereo path.
        with handoff(lab):
            module = add_second(lab)
            levels = device_levels(lab)
            assert set(levels) == {DEVICE, SECOND}, levels
            wait_for("automatic switch to new device", lambda: lab.state().get("output") == SECOND)
            fresh = lab.state()["settings"]
            assert fresh["bands"] == initial["bands"], (initial, fresh)
            assert fresh["level_db"] == 0, fresh
            assert_selected(lab, SECOND, fresh, levels)
        lab.command("--band", "2", "2400", "4", "0.75")
        lab.command("--level", "-4")
        second = lab.state()["settings"]
        assert second["bands"][1]["freq"] == 2400
        assert second["bands"][1]["gain_db"] == 4
        assert second["bands"][1]["q"] == 0.75
        assert second["level_db"] == -4
        assert_selected(lab, SECOND, second, levels)

        for target, settings in [(DEVICE, first), (SECOND, second), (DEVICE, first)]:
            select_output(lab, target, settings, levels)
        resumed, _ = lab.measure()
        for actual, expected in zip(resumed, reference):
            assert abs(actual / expected - 1) < 0.05, (reference, resumed)
        select_output(lab, SECOND, second, levels)

        # A fresh process must load both profiles, not just an in-memory cache.
        lab.command("--quit")
        assert lab.engine.wait(timeout=20) == 0
        wait_for("private route release", lambda: "ouros_eq" not in lab.pactl("list", "short", "sinks"))
        assert lab.pactl("get-default-sink").strip() == SECOND
        assert device_levels(lab) == levels
        (lab.root / "runtime/oureq.state").unlink(missing_ok=True)
        lab.engine = lab.spawn("restart", lab.binary, "--headless")
        assert_selected(lab, SECOND, second, levels)
        select_output(lab, DEVICE, first, levels)
        assert_attachment_rollback(lab, SECOND, DEVICE, first, levels)
        # A jack can become unavailable without its sink disappearing.
        select_output(lab, SECOND, second, levels)
        jack = lab.root / "jack-unplugged"
        with handoff(lab):
            jack.touch()
            assert_selected(lab, DEVICE, first, levels)
        assert_rejected_atomically(lab, SECOND, DEVICE, first, levels)
        with handoff(lab):
            jack.unlink()
            assert_selected(lab, SECOND, second, levels)
        assert_rejected_atomically(lab, "alsa_output.never_connected", SECOND, second, levels)
        remaining = {DEVICE: levels[DEVICE]}
        with handoff(lab):
            lab.pactl("unload-module", module)
            assert_selected(lab, DEVICE, first, remaining)
        resumed, _ = lab.measure()
        for actual, expected in zip(resumed, reference):
            assert abs(actual / expected - 1) < 0.05, (reference, resumed)
        assert_rejected_atomically(lab, SECOND, DEVICE, first, remaining)

        # Reconnecting the same device must still find its saved curve/master.
        with handoff(lab):
            add_second(lab)
            assert_selected(lab, SECOND, second, levels)
        select_output(lab, DEVICE, first, levels)
        lab.command("--quit")
        assert lab.engine.wait(timeout=20) == 0
        wait_for("final route release", lambda: "ouros_eq" not in lab.pactl("list", "short", "sinks"))
        assert lab.pactl("get-default-sink").strip() == DEVICE
        assert device_levels(lab) == levels
        print("PASS: native stereo output switching, per-device curves/master, live signal, restart, "
              "link repair, atomic rejection, rollback, automatic hotplug, unchanged device gain/mute")
    except BaseException as error:
        if isinstance(error, subprocess.CalledProcessError):
            print(error.stderr, file=sys.stderr)
        print("Published state:", json.dumps(lab.state()), file=sys.stderr)
        for log in lab.root.glob("*.log"):
            text = log.read_text(errors="replace")
            if text:
                print(f"--- {log.name} ---\n{text[-10000:]}", file=sys.stderr)
        raise
    finally:
        lab.close()


if __name__ == "__main__":
    main()
