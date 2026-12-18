"""Isolated activation regressions; no desktop session or external commands needed."""

import importlib.util
import json
from pathlib import Path
import re
import stat
import subprocess
import tempfile
import unittest
from unittest.mock import patch


PACKAGING = Path(__file__).absolute().parent
SPEC = importlib.util.spec_from_file_location("oureq_setup", PACKAGING / "setup.py")
setup = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(setup)


class Desktop:
    def __init__(self, enabled=False, active=False, failure=None, key_socket_active=False, key_active=False):
        self.enabled = enabled
        self.active = active
        self.failure = failure
        self.key_socket_active = key_socket_active
        self.key_active = key_active
        self.key_restarted = False

    def run(self, args, **kwargs):
        args = tuple(args)
        if args == self.failure:
            self.failure = None
            raise subprocess.CalledProcessError(1, args, stderr="activation rejected")
        output = ""
        code = 0
        if args[:2] == ("systemctl", "--user"):
            action = args[2] if args[2] != "--no-block" else args[3]
            if action == "is-active":
                active = self.key_active if args[-1] == setup.KEY_UNIT else self.active
                code = 0 if active else 3
            elif action == "is-enabled":
                code = 0 if self.enabled else 1
            elif action == "enable":
                self.enabled = True
            elif action == "disable":
                self.enabled = False
                if "--now" in args:
                    self.active = False
            elif action == "restart":
                if args[-1] == setup.KEY_UNIT:
                    self.key_restarted = True
                else:
                    self.active = True
            elif action == "stop":
                if args[-1] == setup.UNIT:
                    self.active = False
                if setup.KEY_SOCKET in args:
                    self.key_socket_active = False
            elif action not in ("show", "daemon-reload"):
                raise AssertionError(args)
        elif args == ("hyprctl", "-j", "configerrors"):
            output = "[]"
        elif args == ("hyprctl", "reload"):
            if setup.MARKER.encode() in self.keys.read_bytes():
                self.key_socket_active = True
        elif args != ("omarchy-restart-shell",):
            raise AssertionError(args)
        return subprocess.CompletedProcess(args, code, output, "")


class ActivationTests(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        self.config = self.root / "config"
        self.current = self.root / "current"
        self.release = self.make_release("release-one")
        self.current.symlink_to(self.release, target_is_directory=True)
        self.assets = self.current / "share/ouros/audio"
        self.shell = self.config / "omarchy/shell.json"
        self.keys = self.config / "hypr/bindings.lua"
        self.unit = self.config / "systemd/user" / setup.UNIT
        self.user_keys = b'-- Personal bindings\nbind("SUPER", "Return", "terminal")\n\n\n'
        self.document = {
            "theme": {"font": "Personal Font", "scale": 1.25},
            "bar": {"layout": {
                "left": [{"id": "workspaces"}],
                "center": [{"id": "clock"}],
                "centerEnd": [{"id": "weather"}],
                "right": [{"id": "network"}, {"id": setup.STOCK, "custom": True},
                          {"id": "battery"}],
            }},
        }
        self.put(self.shell, (json.dumps(self.document) + "\n").encode())
        self.put(self.keys, self.user_keys)

    def put(self, path, data):
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_bytes(data)

    def make_release(self, name):
        release = self.root / name
        assets = release / "share/ouros/audio"
        for filename in (setup.UNIT, "omarchy-bindings.lua", "ouros-audio"):
            self.put(assets / filename, (PACKAGING / filename).read_bytes())
        for filename in ("manifest.json", "Bar.qml"):
            self.put(assets / setup.PLUGIN / filename, (name + filename).encode())
        engine = release / "bin/oureq"
        self.put(engine, name.encode())
        engine.chmod(0o755)
        return release

    def activate(self, desktop, enable=True, *, refresh=False):
        desktop.keys = self.keys
        with patch.object(setup.subprocess, "run", side_effect=desktop.run):
            setup.activate(self.config, self.assets, enable, refresh=refresh)

    def snapshot(self):
        return {path.relative_to(self.config):
                (path.read_bytes(), stat.S_IMODE(path.stat().st_mode))
                for path in self.config.rglob("*") if path.is_file()}

    def test_repeated_enable_preserves_slot_and_personal_configuration(self):
        desktop = Desktop()
        self.activate(desktop)
        first = self.snapshot()
        self.activate(desktop)
        self.assertEqual(self.snapshot(), first)
        expected = json.loads(json.dumps(self.document))
        del expected["bar"]["layout"]["right"][1]
        expected["bar"]["layout"]["centerEnd"].insert(
            0, {"id": setup.PLUGIN, "custom": True, setup.RETURN: ["right", 1]})
        self.assertEqual(json.loads(self.shell.read_bytes()), expected)
        self.assertEqual((self.config / "omarchy/plugins" / setup.PLUGIN / "Bar.qml").read_bytes(),
                         (self.assets / setup.PLUGIN / "Bar.qml").read_bytes())
        self.assertEqual(setup.bindings(self.keys.read_bytes(), self.assets, False), self.user_keys)
        self.assertTrue(desktop.enabled)
        self.assertTrue(desktop.active)
        self.assertTrue(desktop.key_socket_active)
        self.activate(desktop, False)
        self.assertEqual(json.loads(self.shell.read_bytes()), self.document)
        self.assertEqual(self.keys.read_bytes(), self.user_keys)
        self.assertFalse(desktop.enabled)
        self.assertFalse(desktop.active)
        self.assertFalse(desktop.key_socket_active)

    def test_marketplace_clone_widget_is_left_to_git(self):
        # `omarchy plugin add` places the widget (a git clone) beside the stock
        # Audio entry; setup must take the slot without touching the clone.
        widget = self.config / "omarchy/plugins" / setup.PLUGIN
        self.put(widget / ".git/HEAD", b"ref: refs/heads/master\n")
        self.put(widget / "Bar.qml", b"marketplace widget")
        self.put(widget / "README.md", b"repository readme")
        self.document["bar"]["layout"]["left"].append({"id": setup.PLUGIN})
        self.put(self.shell, json.dumps(self.document).encode())
        desktop = Desktop()
        self.activate(desktop)
        self.assertEqual((widget / "Bar.qml").read_bytes(), b"marketplace widget")
        self.assertEqual((widget / "README.md").read_bytes(), b"repository readme")
        ids = [item["id"] for row in json.loads(self.shell.read_bytes())["bar"]["layout"].values() for item in row]
        self.assertEqual(ids.count(setup.PLUGIN), 1)
        self.assertNotIn(setup.STOCK, ids)
        self.assertTrue(desktop.active)

    def test_old_eq_only_layout_keeps_the_single_slot(self):
        layout = self.document["bar"]["layout"]
        layout["right"][1]["id"] = setup.PLUGIN
        self.document["disabledPlugins"] = [setup.STOCK, "another.plugin"]
        self.document["cloneSourceRestores"] = [setup.PLUGIN, "another.clone"]
        self.put(self.shell, (json.dumps(self.document) + "\n").encode())
        desktop = Desktop()
        self.activate(desktop)
        migrated = json.loads(self.shell.read_bytes())
        self.assertEqual(migrated["bar"]["layout"]["right"], [
            {"id": "network"}, {"id": setup.PLUGIN, "custom": True}, {"id": "battery"},
        ])
        self.assertEqual(migrated["disabledPlugins"], ["another.plugin"])
        self.assertEqual(migrated["cloneSourceRestores"], ["another.clone"])
        self.activate(desktop, False)
        self.assertEqual(json.loads(self.shell.read_bytes())["bar"]["layout"]["right"], [
            {"id": "network"}, {"id": setup.STOCK, "custom": True}, {"id": "battery"},
        ])

    def test_split_layout_collapses_to_the_existing_eq_slot(self):
        layout = self.document["bar"]["layout"]
        layout["center"].append({"id": setup.PLUGIN, "custom": "eq"})
        self.put(self.shell, (json.dumps(self.document) + "\n").encode())
        desktop = Desktop()
        self.activate(desktop)
        result = json.loads(self.shell.read_bytes())["bar"]["layout"]
        self.assertEqual(result["center"], [{"id": "clock"}, {"id": setup.PLUGIN, "custom": "eq"}])
        self.assertEqual(result["right"], [{"id": "network"}, {"id": "battery"}])
        self.activate(desktop, False)
        result = json.loads(self.shell.read_bytes())["bar"]["layout"]
        self.assertEqual(result["center"], [{"id": "clock"}, {"id": setup.STOCK, "custom": "eq"}])
        self.assertEqual(result["right"], [{"id": "network"}, {"id": "battery"}])

    def test_managed_paths_follow_current_release_without_reactivation(self):
        self.activate(Desktop())
        before = self.snapshot()
        exec_start = next(line.removeprefix("ExecStart=") for line in self.unit.read_text().splitlines()
                          if line.startswith("ExecStart="))
        engine = Path(json.JSONDecoder().raw_decode(exec_start)[0])
        match = re.search(r'assert\(loadfile\((".*?")\)\)\((".*?"), (".*?")\)', self.keys.read_text())
        self.assertIsNotNone(match)
        binding = Path(json.loads(match[1]))
        binding_engine = Path(json.loads(match[2]))
        launcher = Path(json.loads(match[3]))
        self.assertEqual(engine, self.current / "bin/oureq")
        self.assertEqual(binding_engine, engine)
        self.assertEqual(binding, self.assets / "omarchy-bindings.lua")
        self.assertEqual(launcher, self.assets / "ouros-audio")
        second = self.make_release("release-two")
        self.put(second / "share/ouros/audio/omarchy-bindings.lua", b"-- new release bindings\n")
        self.current.unlink()
        self.current.symlink_to(second, target_is_directory=True)
        self.assertEqual(engine.read_bytes(), b"release-two")
        self.assertEqual(binding_engine.resolve(), second / "bin/oureq")
        self.assertEqual(launcher.resolve(), second / "share/ouros/audio/ouros-audio")
        self.assertEqual(binding.read_bytes(), b"-- new release bindings\n")
        self.assertEqual(self.snapshot(), before)

    def test_release_refresh_updates_the_widget_and_keeps_existing_preferences(self):
        second = self.make_release("release-two")
        initial = self.snapshot()
        self.activate(Desktop(), refresh=True)
        self.assertEqual(self.snapshot(), initial, "Updater enabled audio without consent")
        self.activate(Desktop())
        widget = self.config / "omarchy/plugins" / setup.PLUGIN
        self.put(widget / "Retired.qml", b"a file an older release shipped")
        before = self.snapshot()
        self.current.unlink()
        self.current.symlink_to(second, target_is_directory=True)
        for failure in (("omarchy-restart-shell",), ("systemctl", "--user", "restart", setup.KEY_UNIT)):
            desktop = Desktop(enabled=True, active=True, failure=failure, key_active=True)
            with self.assertRaises(subprocess.CalledProcessError):
                self.activate(desktop, refresh=True)
            self.assertEqual(self.snapshot(), before)
            self.assertTrue(desktop.enabled and desktop.active)

        desktop = Desktop(enabled=False, active=False, key_active=True)
        self.activate(desktop, refresh=True)
        self.assertFalse(desktop.enabled or desktop.active)
        self.assertTrue(desktop.key_restarted)
        for filename in ("manifest.json", "Bar.qml"):
            self.assertEqual((widget / filename).read_bytes(), (self.assets / setup.PLUGIN / filename).read_bytes())
        self.assertFalse((widget / "Retired.qml").exists())
        for path in (self.shell, self.keys, self.unit):
            self.assertEqual(self.snapshot()[path.relative_to(self.config)], before[path.relative_to(self.config)])

    def test_failed_activation_restores_files_modes_and_service_state(self):
        for enable in (True, False):
            for enabled in (False, True):
                for active in (False, True):
                    for failure in (("hyprctl", "reload"), ("omarchy-restart-shell",),
                                    ("systemctl", "--user", "restart", setup.UNIT)):
                        if not enable and failure[0] == "systemctl":
                            continue
                        with self.subTest(enable=enable, enabled=enabled, active=active, failure=failure):
                            self.activate(Desktop())
                            self.keys.chmod(0o600)
                            widget = self.config / "omarchy/plugins" / setup.PLUGIN
                            self.put(widget / "Bar.qml", b"previous owned widget")
                            self.put(widget / "Retired.qml", b"a file an older release shipped")
                            before = self.snapshot()
                            desktop = Desktop(enabled, active, failure, key_socket_active=True)
                            with self.assertRaises(subprocess.CalledProcessError):
                                self.activate(desktop, enable)
                            self.assertEqual(self.snapshot(), before)
                            self.assertEqual((desktop.enabled, desktop.active), (enabled, active))
                            self.assertTrue(desktop.key_socket_active)

    def test_failed_first_enable_removes_new_owned_files(self):
        before = self.snapshot()
        desktop = Desktop(failure=("omarchy-restart-shell",))
        with self.assertRaises(subprocess.CalledProcessError):
            self.activate(desktop)
        self.assertEqual(self.snapshot(), before)
        self.assertFalse(desktop.enabled)
        self.assertFalse(desktop.active)
        self.assertFalse(desktop.key_socket_active)


if __name__ == "__main__":
    unittest.main()
