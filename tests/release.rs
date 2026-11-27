//! The device has to come back, in every way the process can end.
//!
//! Each test runs the real binary against stand-in `pactl`, `parec` and `pacat`
//! (see `tests/support/`), so an audio server never has to exist: what matters
//! is the sequence of requests OurEQ sends and whether the default output is
//! left pointing at a sink that is about to disappear.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

const DEVICE: &str = "alsa_output.fake_speakers";

struct Lab {
    directory: PathBuf,
    child: Option<Child>,
}

impl Lab {
    fn new(name: &str) -> Self {
        let directory =
            std::env::temp_dir().join(format!("oureq-release-{}-{name}", std::process::id()));
        fs::remove_dir_all(&directory).ok();
        for part in ["bin", "runtime", "data"] {
            fs::create_dir_all(directory.join(part)).unwrap();
        }
        let support = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/support");
        for tool in ["pactl", "parec", "pacat"] {
            let target = directory.join("bin").join(tool);
            fs::copy(support.join(tool), &target).unwrap();
            let mut permissions = fs::metadata(&target).unwrap().permissions();
            permissions.set_mode(0o755);
            fs::set_permissions(&target, permissions).unwrap();
        }
        let lab = Self {
            directory,
            child: None,
        };
        lab.write_state(&format!(
            "default={DEVICE}\nsinks={DEVICE}\nmodule=0\nvol.{DEVICE}=31\nmute.{DEVICE}=no\n"
        ));
        lab
    }

    fn path(&self, name: &str) -> PathBuf {
        self.directory.join(name)
    }

    fn write_state(&self, body: &str) {
        fs::write(self.path("state"), body).unwrap();
    }

    fn state(&self) -> String {
        fs::read_to_string(self.path("state")).unwrap_or_default()
    }

    fn field(&self, key: &str) -> String {
        self.state()
            .lines()
            .find_map(|line| line.strip_prefix(&format!("{key}=")))
            .unwrap_or_default()
            .to_string()
    }

    fn log(&self) -> String {
        fs::read_to_string(self.path("pactl.log")).unwrap_or_default()
    }

    fn command(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_oureq"));
        command
            .env(
                "PATH",
                format!(
                    "{}:{}",
                    self.path("bin").display(),
                    std::env::var("PATH").unwrap_or_default()
                ),
            )
            .env("LAB", &self.directory)
            .env("XDG_RUNTIME_DIR", self.path("runtime"))
            .env("XDG_DATA_HOME", self.path("data"))
            .env("HOME", self.directory.clone())
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        command
    }

    fn run(&self, arguments: &[&str]) -> Output {
        self.command().args(arguments).output().unwrap()
    }

    /// Start the audio path without a panel: the same engine, guard, control
    /// socket and recovery the drop-down runs, then wait.
    fn start(&mut self) {
        let log = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.path("app.log"))
            .unwrap();
        let errors = log.try_clone().unwrap();
        let child = self
            .command()
            .arg("--headless")
            .stdout(Stdio::from(log))
            .stderr(Stdio::from(errors))
            .spawn()
            .expect("the equalizer starts");
        self.child = Some(child);
    }

    fn app_log(&self) -> String {
        fs::read_to_string(self.path("app.log")).unwrap_or_default()
    }

    /// Ready to take control messages: the socket is bound after the engine and
    /// its watchdog are up.
    fn wait_until_listening(&self) {
        let socket = self.path("runtime/oureq.sock");
        let deadline = Instant::now() + Duration::from_secs(5);
        while !socket.exists() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(socket.exists(), "the control socket never appeared");
    }

    fn quit(&self) {
        self.wait_until_listening();
        let output = self.run(&["--quit"]);
        assert!(
            output.status.success(),
            "quit failed: {:?}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    fn wait_for(&self, what: &str, check: impl Fn(&Lab) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            if check(self) {
                return;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        panic!(
            "timed out waiting for {what}; state={:?} log={:?}",
            self.state(),
            self.log()
        );
    }

    fn engaged(&self) -> bool {
        self.field("default") == "ouros_eq" && self.field("sinks").contains("ouros_eq")
    }

    fn released(&self) -> bool {
        self.field("default") == DEVICE && !self.field("sinks").contains("ouros_eq")
    }

    /// A normal run, so a session file exists with this device as the target.
    /// Waits for the process to be gone, because a live control socket makes the
    /// next launch hand its arguments to the old instance instead of starting.
    fn prime(&mut self) {
        self.start();
        self.wait_for("the equalizer sink", Lab::engaged);
        self.quit();
        self.wait_for("the output to be restored", Lab::released);
        if let Some(mut child) = self.child.take() {
            let _ = child.wait();
        }
        let socket = self.path("runtime/oureq.sock");
        let deadline = Instant::now() + Duration::from_secs(5);
        while socket.exists() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

impl Drop for Lab {
    fn drop(&mut self) {
        if let Some(child) = &mut self.child {
            let _ = child.kill();
            let _ = child.wait();
        }
        fs::remove_dir_all(&self.directory).ok();
    }
}

#[test]
fn a_quit_puts_the_output_back() {
    let mut lab = Lab::new("quit");
    lab.start();
    lab.wait_for("the equalizer sink", Lab::engaged);
    lab.quit();
    lab.wait_for("the output to be restored", Lab::released);
    assert!(
        lab.log().contains(&format!("set-default-sink {DEVICE}")),
        "the default was never pointed back: {:?}",
        lab.log()
    );
    assert!(
        lab.log().contains("unload-module 42"),
        "the sink was left behind: {:?}",
        lab.log()
    );
}

#[test]
fn a_killed_process_still_restores_the_output() {
    let mut lab = Lab::new("killed");
    lab.start();
    lab.wait_for("the equalizer sink", Lab::engaged);
    lab.wait_until_listening();

    // SIGKILL: no signal handler, no destructors — only the watchdog is left.
    if let Some(child) = &mut lab.child {
        child.kill().unwrap();
        let _ = child.wait();
    }
    lab.wait_for("the watchdog to restore the output", Lab::released);
}

#[test]
fn the_device_keeps_its_own_level() {
    let mut lab = Lab::new("mixer");
    lab.start();
    lab.wait_for("the equalizer sink", Lab::engaged);
    // The hand-over does not touch the device level at all; the equalizer sink
    // is the pass-through at unity.
    lab.wait_for("the mixer at unity", |lab| lab.field("vol.ouros_eq") == "100");
    assert_eq!(lab.field(&format!("vol.{DEVICE}")), "31");
    assert!(
        !lab.log().contains(&format!("set-sink-volume {DEVICE}")),
        "the device level was written: {:?}",
        lab.log()
    );
    // The fake device reports 44.1 kHz; the equalizer sink follows it rather
    // than forcing a conversion.
    assert!(
        lab.log().contains("rate=44100"),
        "the equalizer sink did not take the device rate: {:?}",
        lab.log()
    );

    lab.wait_until_listening();
    let output = lab.run(&["--volume", "65"]);
    assert!(
        output.status.success(),
        "volume failed: {:?}",
        String::from_utf8_lossy(&output.stderr)
    );
    // The fader controls the physical device, which is the whole point: its
    // level is the one the owner hears.
    lab.wait_for("the device at 65%", |lab| {
        lab.field(&format!("vol.{DEVICE}")) == "65"
    });

    lab.quit();
    lab.wait_for("the output to be restored", Lab::released);
    assert_eq!(lab.field(&format!("vol.{DEVICE}")), "65");
    assert_eq!(lab.field(&format!("mute.{DEVICE}")), "no");
}

#[test]
fn an_unreadable_device_level_stops_the_takeover() {
    let mut lab = Lab::new("unreadable");
    // No volume line for the device: `pactl get-sink-volume` fails, the way a
    // device that just went away behaves. OurEQ must not guess.
    lab.write_state(&format!("default={DEVICE}\nsinks={DEVICE}\nmodule=0\nmute.{DEVICE}=no\n"));
    lab.start();
    std::thread::sleep(Duration::from_millis(700));
    assert!(
        !lab.engaged(),
        "the equalizer took a device it could not measure: {:?}",
        lab.state()
    );
    assert_eq!(lab.field("default"), DEVICE);
    assert!(
        !lab.log().contains("set-sink-volume"),
        "a volume was written without a measured level: {:?}",
        lab.log()
    );
    if let Some(mut child) = lab.child.take() {
        let _ = child.kill();
        let _ = child.wait();
    }
}

#[test]
fn a_volume_step_never_uses_a_stale_level() {
    let mut lab = Lab::new("step");
    lab.start();
    lab.wait_for("the equalizer sink", Lab::engaged);
    lab.wait_until_listening();
    // One notch down from the device's own 31% is 26%, not a jump computed
    // from a state file that still says something else.
    let output = lab.run(&["--volume-step", "-5"]);
    assert!(output.status.success());
    lab.wait_for("the stepped level", |lab| {
        lab.field(&format!("vol.{DEVICE}")) == "26"
    });
    assert_eq!(lab.field("vol.ouros_eq"), "100");
}

#[test]
fn a_muted_device_stays_silent_through_the_hand_over() {
    let mut lab = Lab::new("muted-device");
    // The owner left the device muted at 31%.
    lab.write_state(&format!(
        "default={DEVICE}\nsinks={DEVICE}\nmodule=0\nvol.{DEVICE}=31\nmute.{DEVICE}=yes\n"
    ));
    lab.start();
    lab.wait_for("the equalizer sink", Lab::engaged);
    // The mixer takes the mute and the device is unmuted underneath it: the
    // output is still silent, and nothing was made louder.
    lab.wait_for("the muted mixer", |lab| lab.field("mute.ouros_eq") == "yes");
    assert_eq!(lab.field(&format!("mute.{DEVICE}")), "no");
    assert_eq!(lab.field(&format!("vol.{DEVICE}")), "31");
    assert!(
        !lab.log().contains(&format!("set-sink-volume {DEVICE}")),
        "the device level was written: {:?}",
        lab.log()
    );
    lab.quit();
    lab.wait_for("the output to be restored", Lab::released);
    assert_eq!(lab.field(&format!("mute.{DEVICE}")), "yes");
}

#[test]
fn a_mute_survives_the_hand_back() {
    let mut lab = Lab::new("mute");
    lab.start();
    lab.wait_for("the equalizer sink", Lab::engaged);
    lab.wait_until_listening();
    // Mute the mixer the way the panel does, then quit.
    Command::new(lab.path("bin").join("pactl"))
        .env("LAB", &lab.directory)
        .args(["set-sink-mute", "ouros_eq", "1"])
        .output()
        .unwrap();
    assert_eq!(lab.field("mute.ouros_eq"), "yes");
    lab.quit();
    lab.wait_for("the output to be restored", Lab::released);
    assert_eq!(
        lab.field(&format!("mute.{DEVICE}")),
        "yes",
        "quitting must not unmute into sound"
    );
}

#[test]
fn restore_cleans_up_a_session_that_died() {
    let mut lab = Lab::new("restore");
    lab.prime();
    // What a killed run leaves behind: the private sink is the default.
    lab.write_state(&format!(
        "default=ouros_eq\nsinks={DEVICE} ouros_eq\nmodule=1\nvol.{DEVICE}=31\nmute.{DEVICE}=no\n"
    ));
    let output = lab.run(&["--restore"]);
    assert!(output.status.success());
    let printed = String::from_utf8_lossy(&output.stdout);
    assert!(printed.contains(DEVICE), "restore said {printed:?}");
    assert_eq!(lab.field("default"), DEVICE);
    assert_eq!(lab.field("module"), "0");
    assert!(!lab.field("sinks").contains("ouros_eq"));
}

#[test]
fn launching_after_a_dead_session_recovers_first() {
    let mut lab = Lab::new("recover");
    lab.prime();
    fs::remove_file(lab.path("pactl.log")).ok();
    lab.write_state(&format!(
        "default=ouros_eq\nsinks={DEVICE} ouros_eq\nmodule=1\nvol.{DEVICE}=31\nmute.{DEVICE}=no\n"
    ));
    lab.start();
    lab.wait_for("the new sink to be installed", |lab| {
        lab.log().contains("load-module module-null-sink")
    });
    lab.wait_until_listening();
    let log = lab.log();
    let recovery = log
        .find(&format!("set-default-sink {DEVICE}"))
        .unwrap_or_else(|| panic!("recovery ran at launch; log={log:?} state={:?} app={:?}", lab.state(), lab.app_log()));
    let install = log
        .find("load-module module-null-sink")
        .expect("the sink was installed");
    assert!(
        recovery < install,
        "the output still pointed at the dead sink when the new one was installed: {log:?}"
    );
    lab.quit();
    lab.wait_for("the output to be restored", Lab::released);
}
