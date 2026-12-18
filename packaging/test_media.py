"""Exercise media routing without a desktop session or real players."""

import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest


GET_OWNER = (
    "busctl --user --timeout=3 --json=short call org.freedesktop.DBus "
    "/org/freedesktop/DBus org.freedesktop.DBus GetNameOwner s org.mpris.MediaPlayer2.spotify"
)
GET_STATUS = (
    "busctl --user --timeout=3 --json=short get-property :1.42 "
    "/org/mpris/MediaPlayer2 org.mpris.MediaPlayer2.Player PlaybackStatus"
)
SPOTIFY_CALL = (
    "busctl --user --timeout=3 call :1.42 /org/mpris/MediaPlayer2 "
    "org.mpris.MediaPlayer2.Player"
)


class MediaTests(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        root = Path(temp.name)
        self.wrapper = root / "share/ouros/audio/ouros-audio"
        self.wrapper.parent.mkdir(parents=True)
        shutil.copyfile(Path(__file__).with_name("ouros-audio"), self.wrapper)
        self.trace = root / "calls"
        bin_dir = root / "bin"
        bin_dir.mkdir()
        self.env = {
            "PATH": f"{bin_dir}:{os.defpath}",
            "XDG_RUNTIME_DIR": str(root),
            "CALLS": str(self.trace),
        }
        self.stub(bin_dir, "oureq", 'exit "${CONTROLLER_STATUS:-4}"')
        self.stub(bin_dir, "omarchy-shell", 'exit "${SHELL_STATUS:-0}"')
        self.stub(bin_dir, "soloist", """
if [[ $* == 'ctl now --json' ]]; then
    printf '{"is_active":true,"status":"playing"}\\n'
else
    exit "${SOLOIST_STATUS:-0}"
fi
""")
        self.stub(bin_dir, "busctl", f"""
case "busctl $*" in
    '{GET_OWNER}')
        [[ -n ${{SPOTIFY_STATE:-}} ]] || exit 1
        printf '{{"type":"s","data":[":1.42"]}}\\n'
        ;;
    '{GET_STATUS}')
        [[ $SPOTIFY_STATE != Gone ]] || exit 1
        printf '{{"type":"s","data":"%s"}}\\n' "$SPOTIFY_STATE"
        ;;
    '{SPOTIFY_CALL} '*) exit "${{SPOTIFY_STATUS:-0}}" ;;
    *) exit 99 ;;
esac
""")

    @staticmethod
    def stub(directory, name, body):
        path = directory / name
        path.write_text(f'''#!/bin/bash
printf '%s %s\\n' "${{0##*/}}" "$*" >> "$CALLS"
{body}
''')
        path.chmod(0o755)

    def check_media(self, verb, expected, status=0, **env):
        self.trace.unlink(missing_ok=True)
        result = subprocess.run(
            ["/bin/bash", self.wrapper, "media", verb],
            env=self.env | env, capture_output=True, text=True, timeout=5,
        )
        self.assertEqual(result.returncode, status, result.stderr)
        self.assertEqual(self.trace.read_text().splitlines(), [f"oureq --media {verb}", *expected])

    def test_other_players_get_stock_actions_when_spotify_is_absent(self):
        for verb, action in (("play", "play"), ("pause", "pause"), ("play-pause", "playPause"),
                             ("next", "next"), ("previous", "previous")):
            with self.subTest(verb=verb):
                self.check_media(verb, [GET_OWNER, f"omarchy-shell media {action}"])

    def test_inactive_or_disappeared_spotify_does_not_intercept_other_players(self):
        for state in ("Paused", "Stopped", "Gone"):
            with self.subTest(state=state):
                self.check_media("play-pause", [GET_OWNER, GET_STATUS, "omarchy-shell media playPause"],
                                 SPOTIFY_STATE=state)

    def test_playing_spotify_keeps_priority_without_retries(self):
        for status in (0, 1):
            with self.subTest(status=status):
                self.check_media("previous", [GET_OWNER, GET_STATUS, f"{SPOTIFY_CALL} Previous"],
                                 status=status, SPOTIFY_STATE="Playing", SPOTIFY_STATUS=str(status))

    def test_controller_handled_or_uncertain_delivery_does_not_fall_through(self):
        for status in (0, 1):
            with self.subTest(status=status):
                self.check_media("next", [], status=status, CONTROLLER_STATUS=str(status),
                                 SPOTIFY_STATE="Playing")

    def test_active_soloist_still_works_without_the_controller_and_is_not_retried(self):
        self.check_media("play-pause", ["soloist ctl now --json", "soloist ctl pause"],
                         CONTROLLER_STATUS="3", SPOTIFY_STATE="Playing")
        self.check_media("previous", ["soloist ctl now --json", "soloist ctl prev"],
                         status=124, CONTROLLER_STATUS="3", SOLOIST_STATUS="124")

    def test_shell_failure_does_not_trigger_a_retry(self):
        self.check_media("next", [GET_OWNER, "omarchy-shell media next"], status=1, SHELL_STATUS="1")


if __name__ == "__main__":
    unittest.main()
