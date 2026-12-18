"""Activate the bundled Audio plugin in the user's existing Omarchy session."""

import fcntl
import json
import os
from pathlib import Path
import re
import signal
import stat
import subprocess
import sys
import tempfile


PLUGIN = "oureq.bar"
STOCK = "omarchy.audio"
UNIT = "oureq.service"
KEY_SOCKET = "oureq-volume-keys.socket"
KEY_UNIT = "oureq-volume-keys.service"
LEGACY_KEY_UNIT = "oureq-key-input.service"
# A first enable seats Audio beside the clock and remembers the stock slot,
# so disabling returns Omarchy's widget exactly where it was.
CENTRAL = "centerEnd"
RETURN = "ourosAudioReturn"
MARKER = "-- BEGIN Ouros Audio\n"
END = "-- END Ouros Audio\n"
LEGACY = 'require("hypr.oureq")'


def run(*args):
    return subprocess.run(args, check=True, capture_output=True, text=True, timeout=20).stdout


def existing(path):
    if path.is_symlink():
        raise ValueError(f"Not replacing a linked configuration file: {path}")
    try:
        return path.read_bytes(), stat.S_IMODE(path.stat().st_mode)
    except FileNotFoundError:
        return None, 0o644


def write(path, data, mode):
    if data is None:
        path.unlink(missing_ok=True)
        return
    path.parent.mkdir(parents=True, exist_ok=True)
    fd, name = tempfile.mkstemp(prefix=".ouros-audio-", dir=path.parent)
    try:
        with os.fdopen(fd, "wb") as out:
            os.fchmod(out.fileno(), mode)
            out.write(data)
        os.replace(name, path)
    finally:
        Path(name).unlink(missing_ok=True)


def layout(content, enable):
    document = json.loads(content)
    sections = document["bar"]["layout"]
    slots = {STOCK: [], PLUGIN: []}
    for name, row in sections.items():
        for index, item in enumerate(row):
            if item.get("id") in slots:
                slots[item["id"]].append((name, index))
    stock, eq = slots[STOCK], slots[PLUGIN]
    if len(stock) > 1 or len(eq) > 1 or not (stock or eq):
        raise ValueError("Ouros Audio needs a unique Audio widget placement in the Omarchy bar.")
    wanted, other = (eq, stock) if enable else (stock, eq)
    changed = bool(other)
    if other:
        name, index = other[0]
        entry = sections[name].pop(index)
        if not wanted and enable:
            entry["id"] = PLUGIN
            entry[RETURN] = [name, index]
            sections.setdefault(CENTRAL, []).insert(0, entry)
        elif not wanted:
            entry["id"] = STOCK
            back = entry.pop(RETURN, None)
            if (isinstance(back, list) and len(back) == 2 and back[0] in sections
                    and isinstance(back[1], int) and back[1] >= 0):
                name, index = back[0], min(back[1], len(sections[back[0]]))
            sections[name].insert(index, entry)
    for key, widget in (("disabledPlugins", STOCK), ("cloneSourceRestores", PLUGIN)):
        entries = document.get(key, [])
        if widget in entries:
            document[key] = [entry for entry in entries if entry != widget]
            changed = True
    return (json.dumps(document, ensure_ascii=False, indent=2) + "\n").encode() if changed else content


def bindings(content, assets, enable):
    text = content.decode()
    blocks = re.findall(re.escape(MARKER) + r".*?" + re.escape(END), text, re.S)
    if len(blocks) != text.count(MARKER) or len(blocks) > 1:
        raise ValueError("The managed Ouros Audio bindings were modified.")
    if blocks:
        quoted = r'"(?:[^"\\]|\\.)*"'
        expected = re.fullmatch(re.escape(MARKER) +
            rf'assert\(loadfile\({quoted}\)\)\({quoted}(?:, {quoted})?\)\n' +
            re.escape(END), blocks[0])
        if not expected:
            raise ValueError("The managed Ouros Audio bindings were modified.")
        text = text.replace(blocks[0], "", 1)
    if enable:
        text = "".join(line for line in text.splitlines(keepends=True) if line.strip() != LEGACY)
        asset = json.dumps(str(assets / "omarchy-bindings.lua"), ensure_ascii=False)
        engine = json.dumps(str(assets.parents[2] / "bin/oureq"), ensure_ascii=False)
        launcher = json.dumps(str(assets / "ouros-audio"), ensure_ascii=False)
        separator = "" if not text or text.endswith("\n") else "\n"
        text += f"{separator}{MARKER}assert(loadfile({asset}))({engine}, {launcher})\n{END}"
    return text.encode()


def retire_legacy_key_reader():
    executable = Path.home() / ".local/bin/oureq"
    for process in Path("/proc").iterdir():
        if not process.name.isdecimal():
            continue
        try:
            if (process.stat().st_uid == os.geteuid()
                    and (process / "cmdline").read_bytes().split(b"\0") == [b"oureq", b"--key-input", b""]
                    and str((process / "exe").readlink()).removesuffix(" (deleted)") == str(executable)):
                os.kill(int(process.name), signal.SIGKILL)
        except (FileNotFoundError, PermissionError, ProcessLookupError):
            continue


def stop_key_input(*units):
    subprocess.run(["systemctl", "--user", "--no-block", "stop", *units],
                   check=False, capture_output=True, timeout=20)


def activate(config, assets, enable, *, refresh=False):
    shell = config / "omarchy/shell.json"
    keys = config / "hypr/bindings.lua"
    unit = config / "systemd/user" / UNIT
    widget = config / "omarchy/plugins" / PLUGIN
    engine = assets.parents[2] / "bin/oureq"
    old = {path: existing(path) for path in (shell, keys, unit)}
    keys_before = old[keys][0]
    unit_before = old[unit][0]
    owned = bool(unit_before and b"Description=Ouros Audio plugin\n" in unit_before)
    if refresh and not owned:
        return
    if enable and not os.access(engine, os.X_OK):
        raise ValueError("The Ouros bundle is missing its Audio engine.")
    if keys_before is None:
        raise ValueError("Ouros Audio requires the Omarchy bindings.lua file.")
    shell_default = Path(os.getenv("OMARCHY_PATH", "/usr/share/omarchy")) / "config/omarchy/shell.json"
    layout_before = old[shell][0] or shell_default.read_bytes()
    legacy = bool(unit_before and b"ExecStart=/usr/bin/env oureq --hidden --integrated\n" in unit_before)
    if unit_before and not (owned or (enable and legacy)):
        raise ValueError("An unmanaged OurEQ service already exists; no configuration was replaced.")
    if run("systemctl", "--user", "show", "--property=DropInPaths", "--value", UNIT).strip():
        raise ValueError("The OurEQ service has overrides; refusing to change its ownership.")
    if not enable and not owned:
        return
    unit_path = json.dumps(str(engine).replace("%", "%%").replace("$", "$$"), ensure_ascii=False)
    changes = {
        shell: layout(layout_before, enable),
        keys: bindings(keys_before, assets, enable),
        unit: ((assets / UNIT).read_text().replace("@OUROS_AUDIO_BIN@", unit_path).encode()
               if enable else None),
    }
    # A widget folder installed through `omarchy plugin add` is a git clone
    # that `omarchy plugin update` owns; leave its files to git.
    if enable and not (widget / ".git").exists():
        # The widget folder mirrors the release: files a release no longer
        # ships are removed, and restored with the rest on failure.
        bundled = {path.name for path in (assets / PLUGIN).iterdir() if path.is_file()}
        installed = {path.name for path in widget.iterdir() if path.is_file()} if widget.is_dir() else set()
        for name in sorted(bundled | installed):
            path = widget / name
            old[path] = existing(path)
            changes[path] = (assets / PLUGIN / name).read_bytes() if name in bundled else None
    was_active = subprocess.run(["systemctl", "--user", "is-active", "--quiet", UNIT]).returncode == 0
    was_enabled = subprocess.run(["systemctl", "--user", "is-enabled", "--quiet", UNIT]).returncode == 0
    errors = set(json.loads(run("hyprctl", "-j", "configerrors")))
    try:
        if not enable:
            run("systemctl", "--user", "disable", "--now", UNIT)
        for path, data in changes.items():
            if old[path][0] != data:
                write(path, data, old[path][1])
        run("systemctl", "--user", "daemon-reload")
        if enable and not refresh:
            run("systemctl", "--user", "enable", UNIT)
        if enable and (not refresh or was_active):
            run("systemctl", "--user", "restart", UNIT)
        run("hyprctl", "reload")
        added = set(json.loads(run("hyprctl", "-j", "configerrors"))) - errors
        if added:
            raise ValueError("Hyprland rejected the Audio bindings: " + "; ".join(sorted(added)))
        # Omarchy deliberately disables Quickshell's file watcher. A rescan
        # alone can keep a stale component instance after updating the plugin.
        run("omarchy-restart-shell")
        if refresh and subprocess.run(["systemctl", "--user", "is-active", "--quiet", KEY_UNIT]).returncode == 0:
            run("systemctl", "--user", "restart", KEY_UNIT)
        if enable and legacy:
            retire_legacy_key_reader()
        if not enable:
            stop_key_input(KEY_SOCKET, LEGACY_KEY_UNIT)
    except (OSError, ValueError, subprocess.SubprocessError):
        if enable and not refresh and not was_enabled:
            subprocess.run(["systemctl", "--user", "disable", "--now", UNIT], check=False)
        for path, (data, mode) in old.items():
            write(path, data, mode)
        run("systemctl", "--user", "daemon-reload")
        if was_enabled:
            run("systemctl", "--user", "enable", UNIT)
        if was_active:
            run("systemctl", "--user", "restart", UNIT)
        else:
            run("systemctl", "--user", "stop", UNIT)
        run("hyprctl", "reload")
        if enable and MARKER.encode() not in keys_before:
            stop_key_input(KEY_SOCKET)
        run("omarchy-restart-shell")
        raise


def main():
    if sys.argv[1:] not in (["enable"], ["disable"], ["refresh"]):
        raise ValueError("Use ouros audio enable or ouros audio disable.")
    if os.geteuid() == 0 or not os.getenv("HYPRLAND_INSTANCE_SIGNATURE"):
        raise ValueError("Run Ouros Audio setup as your desktop user inside Omarchy.")
    assets = Path(__file__).absolute().parent
    config = Path(os.getenv("XDG_CONFIG_HOME") or Path.home() / ".config")
    with (Path(os.environ["XDG_RUNTIME_DIR"]) / "ouros-audio-setup.lock").open("a") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX)
        mode = sys.argv[1]
        activate(config, assets, mode != "disable", refresh=mode == "refresh")
    if mode != "refresh":
        print("Ouros Audio is enabled in the Omarchy Audio menu." if mode == "enable" else "Restored Omarchy's Audio menu.")


if __name__ == "__main__":
    try:
        main()
    except (KeyError, OSError, ValueError, subprocess.SubprocessError) as error:
        print(f"ouros audio: {getattr(error, 'stderr', None) or error}", file=sys.stderr)
        sys.exit(1)
