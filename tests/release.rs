//! The device has to come back, in every way the process can end.
//!
//! Legacy recovery tests use stand-in `pactl`, `parec` and `pacat` (see
//! `tests/support/`). Native output switching uses a private PipeWire server
//! with isolated null outputs; it never connects to the desktop audio server.

#![cfg(target_os = "linux")]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

const DEVICE: &str = "alsa_output.fake_speakers";

struct Lab {
    directory: PathBuf,
    child: Option<Child>,
    soloist: Option<(Arc<AtomicBool>, std::thread::JoinHandle<()>)>,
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
        for tool in ["pactl", "parec", "pacat", "soloist"] {
            let target = directory.join("bin").join(tool);
            fs::copy(support.join(tool), &target).unwrap();
            let mut permissions = fs::metadata(&target).unwrap().permissions();
            permissions.set_mode(0o755);
            fs::set_permissions(&target, permissions).unwrap();
        }
        let lab = Self {
            directory,
            child: None,
            soloist: None,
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

    fn published(&self) -> serde_json::Value {
        fs::read_to_string(self.path("runtime/oureq.state"))
            .ok()
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or(serde_json::Value::Null)
    }

    fn pactl(&self, arguments: &[&str]) {
        let output = Command::new(self.path("bin/pactl"))
            .env("LAB", &self.directory)
            .args(arguments)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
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
            .env_remove("OMARCHY_PATH")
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
        if self.path("soloist.volume").exists() && self.soloist.is_none() {
            self.start_soloist();
        }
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

    fn without_native_graph(&self) {
        let graph = self.path("bin/pw-dump");
        fs::write(&graph, "#!/bin/sh\nexit 1\n").unwrap();
        let mut permissions = fs::metadata(&graph).unwrap().permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(&graph, permissions).unwrap();
    }

    fn start_soloist(&mut self) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let directory = self.path("data/soloist");
        fs::create_dir_all(&directory).unwrap();
        fs::write(directory.join("ws.addr"), "127.0.0.1").unwrap();
        fs::write(directory.join("ws.port"), listener.local_addr().unwrap().port().to_string()).unwrap();
        let lab = self.directory.clone();
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = Arc::clone(&stop);
        let worker = std::thread::spawn(move || {
            use std::io::Write;
            use tungstenite::Message;
            let mut socket = None;
            let mut volume = None;
            while !stopped.load(Ordering::Relaxed) {
                if socket.is_none() {
                    match listener.accept() {
                        Ok((stream, _)) => {
                            stream.set_read_timeout(Some(Duration::from_millis(50))).unwrap();
                            stream.set_write_timeout(Some(Duration::from_millis(100))).unwrap();
                            let mut log = fs::OpenOptions::new().create(true).append(true)
                                .open(lab.join("soloist.log")).unwrap();
                            writeln!(log, "ws connected").unwrap();
                            let mut connected = tungstenite::accept(stream).unwrap();
                            connected.send(Message::Text(serde_json::json!({
                                "type": "auth_state", "logged_in": true, "is_active": true
                            }).to_string().into())).unwrap();
                            socket = Some(connected);
                            volume = None;
                        }
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                            std::thread::sleep(Duration::from_millis(10));
                            continue;
                        }
                        Err(error) => panic!("fake Soloist listener: {error}"),
                    }
                }
                let Some(current) = fs::read_to_string(lab.join("soloist.volume"))
                    .ok().and_then(|value| value.trim().parse::<u8>().ok()) else {
                    std::thread::sleep(Duration::from_millis(5));
                    continue;
                };
                let connected = socket.as_mut().unwrap();
                if volume != Some(current) {
                    let event = if volume.is_none() {
                        serde_json::json!({
                            "type": "playback_state", "status": "playing",
                            "is_active": true, "volume": current,
                            "item": {"uri": "spotify:track:regression", "decorations": {
                                "identity": {"name": "Regression track"}
                            }}
                        })
                    } else {
                        serde_json::json!({"type": "volume_changed", "volume": current})
                    };
                    if connected.send(Message::Text(event.to_string().into())).is_err() {
                        socket = None;
                        continue;
                    }
                    volume = Some(current);
                }
                match connected.read() {
                    Ok(Message::Text(text)) => {
                        let event: serde_json::Value = serde_json::from_str(&text).unwrap();
                        let name = event["command"].as_str().unwrap();
                        let mut log = fs::OpenOptions::new().create(true).append(true)
                            .open(lab.join("soloist.log")).unwrap();
                        writeln!(log, "ws {name}").unwrap();
                        assert!(matches!(name, "get_state" | "get_auth_state"),
                            "observation sent a control command: {name}");
                        if name == "get_auth_state" {
                            connected.send(Message::Text(serde_json::json!({
                                "type": "auth_state", "logged_in": true, "is_active": true
                            }).to_string().into())).unwrap();
                        } else {
                            volume = None;
                        }
                    }
                    Ok(Message::Close(_)) => socket = None,
                    Ok(_) => {}
                    Err(tungstenite::Error::Io(error)) if matches!(error.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => {}
                    Err(_) => socket = None,
                }
            }
        });
        self.soloist = Some((stop, worker));
    }

    fn app_log(&self) -> String {
        fs::read_to_string(self.path("app.log")).unwrap_or_default()
    }

    /// Ready to take control messages: the socket is bound after the engine and
    /// its watchdog are up.
    fn wait_until_listening(&self) {
        let socket = self.path("runtime/oureq.sock");
        let deadline = Instant::now() + Duration::from_secs(20);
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
        let deadline = Instant::now() + Duration::from_secs(30);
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
        let deadline = Instant::now() + Duration::from_secs(20);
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
        if let Some((stop, worker)) = self.soloist.take() {
            stop.store(true, Ordering::Relaxed);
            worker.join().unwrap();
        }
        fs::remove_dir_all(&self.directory).ok();
    }
}

#[test]
#[ignore = "legacy stand-in pactl graph; native coverage is in tests/native_*.py"]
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
#[ignore = "legacy stand-in pactl graph; native coverage is in tests/native_*.py"]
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
#[ignore = "legacy stand-in pactl graph; native coverage is in tests/native_*.py"]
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
fn agent_eq_commands_share_settings_and_reject_invalid_edits_atomically() {
    let mut lab = Lab::new("agent-eq-controls");
    lab.start();
    lab.wait_until_listening();
    lab.wait_for("published equalizer settings", |lab| lab.published()["settings"].is_object());
    let status = || {
        let result = lab.run(&["--status"]);
        assert!(result.status.success());
        serde_json::from_slice::<serde_json::Value>(&result.stdout).unwrap()["settings"].clone()
    };
    let initial = status();
    for args in [
        vec!["--band", "2", "1234", "-3.5", "2.5"],
        vec!["--level", "-2.5"],
        vec!["--limiter", "off"],
        vec!["--analyze", "input"],
        vec!["--eq", "off"],
    ] {
        let result = lab.run(&args);
        assert!(result.status.success(), "{args:?}: {result:?}");
    }
    let edited = status();
    let mut expected_band = initial["bands"][1].clone();
    expected_band["freq"] = serde_json::json!(1234.0);
    expected_band["gain_db"] = serde_json::json!(-3.5);
    expected_band["q"] = serde_json::json!(2.5);
    assert_eq!(edited["bands"][1], expected_band);
    assert_eq!(edited["bands"][0], initial["bands"][0]);
    assert_eq!(edited["level_db"], -2.5);
    assert_eq!(edited["limiter"], false);
    assert_eq!(edited["bypass"], true);
    assert_eq!(edited["analyze"], "pre");
    for args in [
        vec!["--band", "0", "1000", "0", "1"],
        vec!["--band", "7", "1000", "0", "1"],
        vec!["--band", "2", "19", "0", "1"],
        vec!["--band", "2", "20001", "0", "1"],
        vec!["--band", "2", "1000", "19", "1"],
        vec!["--band", "2", "1000", "0", "NaN"],
        vec!["--band", "1", "1000", "0", "2"],
        vec!["--band", "2", "inf", "0", "1"],
        vec!["--band", "2", "1000", "0"],
        vec!["--level", "0.1"],
        vec!["--level", "-60.1"],
        vec!["--level", "NaN"],
        vec!["--limiter", "maybe"],
        vec!["--eq", "maybe"],
        vec!["--analyze", "maybe"],
        vec!["--analyze"],
        vec!["--band-kind", "0", "peaking"],
        vec!["--band-kind", "7", "low_pass"],
        vec!["--band-kind", "2", "not_a_filter"],
        vec!["--band-kind", "2"],
        vec!["--band-slope", "2", "24"],
        vec!["--band-slope", "7", "12"],
        vec!["--solo", "0"],
        vec!["--solo", "7"],
        vec!["--solo", "NaN"],
        vec!["--solo", "off", "extra"],
    ] {
        assert!(!lab.run(&args).status.success(), "{args:?} was accepted");
        assert_eq!(status(), edited, "{args:?} changed settings");
    }
    for args in [
        vec!["--band", "2", "20", "-18", "0.2"],
        vec!["--band", "3", "20000", "18", "18"],
        vec!["--level", "-60"],
        vec!["--level", "0"],
        vec!["--limiter", "on"],
        vec!["--analyze", "output"],
        vec!["--eq", "on"],
    ] {
        assert!(lab.run(&args).status.success(), "{args:?}");
    }
    let bounds = status();
    assert_eq!(bounds["bands"][1]["freq"], 20.0);
    assert_eq!(bounds["bands"][1]["gain_db"], -18.0);
    assert_eq!(bounds["bands"][2]["freq"], 20000.0);
    assert_eq!(bounds["bands"][2]["q"], 18.0);
    assert_eq!(bounds["level_db"], 0.0);
    assert_eq!(bounds["limiter"], true);
    assert_eq!(bounds["bypass"], false);
    assert_eq!(bounds["analyze"], "post");
    assert_eq!(lab.field(&format!("vol.{DEVICE}")), "31");
    assert!(!lab.log().contains(&format!("set-sink-volume {DEVICE}")));
    for kind in ["low_shelf", "peaking", "high_shelf", "low_pass", "high_pass"] {
        assert!(lab.run(&["--band-kind", "2", kind]).status.success());
        let settings = status();
        assert_eq!(settings["bands"][1]["kind"], kind);
        assert_eq!(settings["level_db"], bounds["level_db"]);
        assert_eq!(settings["bypass"], bounds["bypass"]);
        if kind.ends_with("_pass") {
            assert_eq!(settings["bands"][1]["gain_db"], 0.0);
            for slope in ["12", "24", "36", "48"] {
                assert!(lab.run(&["--band-slope", "2", slope]).status.success());
                assert_eq!(status()["bands"][1]["slope_db_oct"], slope.parse::<u8>().unwrap());
            }
            let before = status();
            for slope in ["0", "18", "49", "256", "-12", "NaN", "12.5"] {
                assert!(!lab.run(&["--band-slope", "2", slope]).status.success());
                assert_eq!(status(), before);
            }
        }
    }
    assert!(lab.run(&["--solo", "2"]).status.success());
    assert_eq!(status()["solo"], 1);
    assert!(lab.run(&["--solo", "off"]).status.success());
    assert!(status()["solo"].is_null());
    lab.quit();
}

#[test]
#[ignore = "legacy stand-in pactl graph; native coverage is in tests/native_*.py"]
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
#[ignore = "legacy stand-in pactl graph; native coverage is in tests/native_*.py"]
fn a_muted_device_stays_silent_through_the_hand_over() {
    let mut lab = Lab::new("muted-device");
    // The owner left the device muted at 31%.
    lab.write_state(&format!(
        "default={DEVICE}\nsinks={DEVICE}\nmodule=0\nvol.{DEVICE}=31\nmute.{DEVICE}=yes\n"
    ));
    lab.start();
    lab.wait_for("the equalizer sink", Lab::engaged);
    // The physical output retains the mute; the private sink is routing only.
    lab.wait_until_listening();
    assert_eq!(lab.field("mute.ouros_eq"), "no");
    assert_eq!(lab.field(&format!("mute.{DEVICE}")), "yes");
    assert_eq!(lab.field(&format!("vol.{DEVICE}")), "31");
    assert!(
        !lab.log().contains(&format!("set-sink-volume {DEVICE}")),
        "the device level was written: {:?}",
        lab.log()
    );
    lab.quit();
    lab.wait_for("the output to be restored", Lab::released);
    assert_eq!(lab.field(&format!("mute.{DEVICE}")), "yes");
    assert!(
        !lab.log().contains(&format!("set-sink-mute {DEVICE} 0")),
        "startup or quit cleared the physical mute: {:?}",
        lab.log()
    );
}

#[test]
#[ignore = "legacy stand-in pactl graph; native coverage is in tests/native_*.py"]
fn a_mute_survives_the_hand_back() {
    let mut lab = Lab::new("mute");
    lab.start();
    lab.wait_for("the equalizer sink", Lab::engaged);
    lab.wait_until_listening();
    // A legacy/default-sink mute is also a safety barrier at hand-back.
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
#[ignore = "legacy stand-in pactl graph; native coverage is in tests/native_*.py"]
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
#[ignore = "legacy stand-in pactl graph; native coverage is in tests/native_*.py"]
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

#[test]
#[ignore = "legacy stand-in pactl graph; native coverage is in tests/native_*.py"]
fn unified_output_identity_is_visible_to_omarchy() {
    let mut lab = Lab::new("downstream-identity");
    lab.start();
    lab.wait_until_listening();
    lab.wait_for("the named physical playback stream", |lab| {
        fs::read_to_string(lab.path("pacat.log"))
            .unwrap_or_default()
            .contains("--property=node.name=ouros_eq.output")
    });
    let log = fs::read_to_string(lab.path("pacat.log")).unwrap();
    assert!(log.contains(&format!("--device={DEVICE}")));
    assert!(log.contains("--property=node.dont-reconnect=true"));
    for tool in ["parec", "pacat"] {
        let arguments = fs::read_to_string(lab.path(&format!("{tool}.log"))).unwrap();
        for pin in ["node.dont-move=true", "node.dont-fallback=true", "state.restore-target=false", "state.restore-props=false"] {
            assert!(arguments.contains(&format!("--property={pin}")), "{arguments}");
        }
        assert!(arguments.contains("--volume=65536"));
    }
    assert!(!lab.log().contains("set-sink-volume"));
    assert!(!lab.log().contains("set-sink-mute"));
}

#[test]
fn unified_headless_polling_reads_physical_changes_without_writing_gain() {
    let mut lab = Lab::new("headless-physical");
    lab.write_state(&format!(
        "default={DEVICE}\nsinks={DEVICE} ouros_eq\nmodule=1\nvol.{DEVICE}=31\nmute.{DEVICE}=no\nvol.ouros_eq=100\nmute.ouros_eq=no\n"
    ));
    lab.start();
    lab.wait_until_listening();
    for percent in [17, 72, 31] {
        lab.pactl(&["set-sink-volume", DEVICE, &format!("{percent}%")]);
        lab.wait_for("the physical level in published status", |lab| {
            lab.published()["volume"].as_f64().is_some_and(|level| {
                (level - percent as f64 / 100.0).abs() < 0.001
            })
        });
    }
    lab.pactl(&["set-sink-mute", DEVICE, "1"]);
    lab.wait_for("the physical mute in published status", |lab| {
        lab.published()["muted"] == true
    });
    assert_eq!(
        lab.log().lines().filter(|line| line.contains("set-sink-volume")).count(),
        3,
        "polling must never transfer or multiply a gain"
    );
    assert_eq!(lab.field("vol.ouros_eq"), "100");
}

#[test]
fn unified_level_requests_preserve_an_explicit_physical_mute() {
    let mut lab = Lab::new("muted-level-request");
    lab.write_state(&format!(
        "default={DEVICE}\nsinks={DEVICE}\nmodule=0\nvol.{DEVICE}=31\nmute.{DEVICE}=yes\n"
    ));
    lab.start();
    lab.wait_until_listening();
    assert!(lab.run(&["--volume", "40"]).status.success());
    lab.wait_for("the requested level while muted", |lab| {
        lab.field(&format!("vol.{DEVICE}")) == "40"
    });
    lab.quit();
    lab.wait_for("the muted output to be restored", Lab::released);
    assert_eq!(lab.field(&format!("mute.{DEVICE}")), "yes");
    assert!(!lab.log().contains(&format!("set-sink-mute {DEVICE} 0")));
}

#[test]
#[ignore = "legacy stand-in pactl graph; native coverage is in tests/native_*.py"]
fn unified_unplug_mutes_a_fallback_before_routing_without_writing_levels() {
    let mut lab = Lab::new("unplug");
    lab.start();
    lab.wait_until_listening();
    let fallback = "alsa_output.fallback";
    lab.write_state(&format!(
        "default=ouros_eq\nsinks={fallback} ouros_eq\nmodule=1\nvol.{fallback}=67\nmute.{fallback}=no\nvol.ouros_eq=100\nmute.ouros_eq=no\n"
    ));
    lab.wait_for("the disconnected output to be released", |lab| {
        lab.field("default") == fallback && lab.field("module") == "0"
    });
    assert_eq!(lab.field(&format!("vol.{fallback}")), "67");
    assert_eq!(lab.field(&format!("mute.{fallback}")), "yes");
    let log = lab.log();
    assert!(!log.contains("set-sink-volume"), "{log}");
    let muted = log.find(&format!("set-sink-mute {fallback} 1")).unwrap();
    let routed = log.find(&format!("set-default-sink {fallback}")).unwrap();
    assert!(muted < routed, "fallback was routed before it was muted: {log}");
}

#[test]
#[ignore = "legacy stand-in pactl graph; native coverage is in tests/native_*.py"]
fn unified_headless_spotify_events_never_lower_or_pin_the_source() {
    let mut lab = Lab::new("spotify-observation");
    fs::write(lab.path("soloist.volume"), "30").unwrap();
    lab.start();
    lab.wait_until_listening();
    lab.wait_for("the separately reported Spotify source level", |lab| {
        lab.published()["spotify"] == true && lab.published()["spotify_volume"] == 30
    });
    fs::write(lab.path("soloist.volume"), "60").unwrap();
    lab.wait_for("the changed source level", |lab| {
        lab.published()["spotify_volume"] == 60
    });
    assert_eq!(lab.field(&format!("vol.{DEVICE}")), "31");
    assert_eq!(lab.field("vol.ouros_eq"), "100");
    assert!(!lab.log().contains("set-sink-volume"));
    assert!(!lab.log().contains("set-sink-mute"));
    let log = fs::read_to_string(lab.path("soloist.log")).unwrap();
    assert_eq!(log.lines().filter(|line| *line == "ws connected").count(), 1,
        "source observation did not keep one persistent connection: {log}");
    assert!(!log.contains("ctl volume"), "observation wrote the source: {log}");
    assert!(!log.contains("set_volume"), "observation wrote the source: {log}");
}

#[test]
fn unified_one_shot_volume_resolves_a_stranded_virtual_default_to_the_device() {
    let lab = Lab::new("one-shot-physical");
    let other = "alsa_output.other";
    fs::create_dir_all(lab.path("data/oureq")).unwrap();
    fs::write(lab.path("data/oureq/session.json"),
        serde_json::json!({"target": DEVICE, "settings": {"trim_db": -6.0}}).to_string()).unwrap();
    lab.write_state(&format!(
        "default=ouros_eq\nsinks={DEVICE} ouros_eq {other}\nmodule=1\nvol.{DEVICE}=31\nmute.{DEVICE}=yes\nvol.{other}=67\nmute.{other}=no\nvol.ouros_eq=100\nmute.ouros_eq=no\n"
    ));
    assert!(lab.run(&["--volume", "42"]).status.success());
    assert_eq!(lab.field(&format!("vol.{DEVICE}")), "42");
    assert_eq!(lab.field(&format!("mute.{DEVICE}")), "yes");
    assert_eq!(lab.field(&format!("vol.{other}")), "67");
    assert_eq!(lab.field("vol.ouros_eq"), "100");
    assert!(!lab.log().contains("set-sink-volume ouros_eq"));
}

#[test]
fn unified_headless_source_status_remains_current_without_an_audio_engine() {
    let mut lab = Lab::new("source-without-engine");
    lab.write_state(&format!(
        "default={DEVICE}\nsinks={DEVICE}\nmodule=0\nmute.{DEVICE}=yes\n"
    ));
    fs::write(lab.path("soloist.volume"), "23").unwrap();
    lab.start();
    lab.wait_until_listening();
    lab.wait_for("source status without a readable output", |lab| {
        lab.published()["engine"] == false && lab.published()["spotify_volume"] == 23
    });
    assert!(!lab.engaged());
    assert!(!lab.log().contains("set-sink-volume"));
    assert!(!lab.log().contains("set-sink-mute"));
}

#[test]
#[ignore = "legacy stand-in pactl graph; native coverage is in tests/native_*.py"]
fn a_source_preference_follows_the_app_and_the_selected_output() {
    let mut lab = Lab::new("source-route");
    let second = "alsa_output.usb_second";
    let raw = "alsa_output.platform-sound.RawSpeakers";
    lab.write_state(&format!(
        "default={DEVICE}\nsinks={DEVICE} {second} {raw}\nmodule=0\n\
         vol.{DEVICE}=31\nmute.{DEVICE}=yes\nvol.{second}=67\nmute.{second}=no\n\
         stream.44={DEVICE}|107|Music App|com.example.Music|||music\n\
         stream.45={DEVICE}|108|Video||video||\n\
         stream.46={raw}|109|Asahi||helper|effect_output.j314-convolver|\n"
    ));
    lab.start();
    lab.wait_until_listening();
    lab.wait_for("both application streams wet", |lab| {
        lab.field("stream.44").starts_with("ouros_eq|")
            && lab.field("stream.45").starts_with("ouros_eq|")
            && lab.published()["sources"].as_array().is_some_and(|sources| sources.len() == 2)
    });
    let published = lab.published();
    assert_eq!(published["output"], DEVICE);
    assert_eq!(published["sources"][0], serde_json::json!({
        "id": 107, "name": "Music App", "excluded": false
    }));
    assert_eq!(lab.field("stream.46").split('|').next(), Some(raw));
    assert!(!lab.run(&["--source-eq", "109", "off"]).status.success());
    assert!(!lab.run(&["--set-output", raw]).status.success());
    assert!(lab.run(&["--source-eq", "107", "off"]).status.success());
    assert!(lab.field("stream.44").starts_with("ouros_eq.master|"));
    assert_eq!(lab.published()["sources"][0]["excluded"], true);

    assert!(lab.run(&["--set-output", second]).status.success());
    assert!(lab.field("stream.44").starts_with("ouros_eq.master|"));
    assert!(lab.field("stream.45").starts_with("ouros_eq|"));
    assert_eq!(lab.published()["output"], second);
    assert_eq!(lab.field(&format!("vol.{DEVICE}")), "31");
    assert_eq!(lab.field(&format!("mute.{DEVICE}")), "yes");
    assert_eq!(lab.field(&format!("vol.{second}")), "67");
    assert_eq!(lab.field(&format!("mute.{second}")), "no");

    let file = fs::OpenOptions::new().append(true).open(lab.path("state")).unwrap();
    use std::io::Write;
    (&file).write_all(b"stream.55=ouros_eq|300|New label|com.example.Music|||music\n").unwrap();
    lab.wait_for("a new stream to inherit the dry route", |lab| {
        lab.field("stream.55").starts_with("ouros_eq.master|")
            && lab.published()["sources"][2]["excluded"] == true
    });
    lab.quit();
    let mut child = lab.child.take().unwrap();
    assert!(child.wait().unwrap().success());
    lab.start();
    lab.wait_until_listening();
    lab.wait_for("the source preference to survive process restart", |lab| {
        lab.published()["output"] == second && lab.published()["sources"][2]["excluded"] == true
    });
    assert!(!lab.log().contains("move-sink-input 46"));
    assert!(lab.run(&["--source-eq", "300", "on"]).status.success());
    assert!(lab.field("stream.44").starts_with("ouros_eq|"));
    assert!(lab.field("stream.55").starts_with("ouros_eq|"));
}

#[test]
fn switching_outputs_keeps_each_devices_curve_and_master() {
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/native_outputs.py");
    let output = Command::new("python3")
        .arg("-B")
        .arg(script)
        .arg(env!("CARGO_BIN_EXE_oureq"))
        .output()
        .expect("python3 runs the isolated native output-switch regression");
    assert!(
        output.status.success(),
        "native output-switch regression failed ({:?})\nstdout:\n{}\nstderr:\n{}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
}

#[test]
#[ignore = "legacy stand-in pactl graph; native coverage is in tests/native_*.py"]
fn capture_on_a_hardware_monitor_never_takes_over_playback() {
    let mut lab = Lab::new("unsafe-capture");
    lab.write_state(&format!(
        "default={DEVICE}\nsinks={DEVICE}\nmodule=0\nvol.{DEVICE}=31\nmute.{DEVICE}=no\n\
         capture.link={DEVICE}\nstream.44={DEVICE}|107|Music App|com.example.Music|||music\n"
    ));
    lab.start();
    lab.wait_until_listening();
    assert_eq!(lab.field("default"), DEVICE);
    assert!(lab.field("stream.44").starts_with(&format!("{DEVICE}|")));
    assert!(lab.app_log().contains("refused an unexpected audio link"));
    assert!(!lab.log().contains("set-default-sink ouros_eq"));
}

#[test]
#[ignore = "legacy stand-in pactl graph; native coverage is in tests/native_*.py"]
fn the_owner_recovers_after_server_churn_without_setting_the_same_master_gain() {
    let mut lab = Lab::new("server-restart");
    lab.write_state("default=auto_null\nsinks=auto_null\nmodule=0\nvol.auto_null=100\n");
    lab.start();
    lab.wait_until_listening();
    assert_eq!(lab.published()["engine"], false);
    lab.write_state(&format!(
        "default={DEVICE}\nsinks={DEVICE}\nmodule=0\nvol.{DEVICE}=31\nmute.{DEVICE}=yes\n"
    ));
    lab.wait_for("audio to arrive after the owner", Lab::engaged);
    let playback = fs::read_to_string(lab.path("playback.endpoint")).unwrap();
    lab.write_state(&format!(
        "default={DEVICE}\nsinks={DEVICE}\nmodule=0\nindex.{DEVICE}=17\n\
         vol.{DEVICE}=31\nmute.{DEVICE}=yes\nstream.44={DEVICE}|107|Music App|||music|music\n"
    ));
    lab.wait_for("fresh playback to take over", |lab| {
        lab.engaged() && lab.field("stream.44").starts_with("ouros_eq|")
            && fs::read_to_string(lab.path("playback.endpoint")).is_ok_and(|next| next != playback)
    });
    let log = lab.log();
    assert!(!log.contains("set-sink-volume"), "{log}");
    assert!(!log.contains("set-sink-mute"), "{log}");
    assert_eq!(lab.field(&format!("vol.{DEVICE}")), "31");
    assert_eq!(lab.field(&format!("mute.{DEVICE}")), "yes");
    assert!(lab.run(&["--mute-toggle"]).status.success());
    assert_eq!(lab.field(&format!("mute.{DEVICE}")), "no");
    assert_eq!(lab.published()["muted"], false);
}

#[test]
fn rapid_master_requests_keep_the_last_target_and_never_jump_more_than_two_percent() {
    let mut lab = Lab::new("rapid-volume");
    lab.start();
    lab.wait_until_listening();
    for percent in ["90", "5", "82", "48"] {
        assert!(lab.run(&["--volume", percent]).status.success());
    }
    let step = lab.run(&["--volume-step", "1"]);
    assert!(step.status.success(), "{step:?}");
    assert_eq!(std::str::from_utf8(&step.stdout).unwrap().trim(), "49%");
    lab.wait_for("the latest target", |lab| lab.field(&format!("vol.{DEVICE}")) == "49");
    let mut previous = 31u32;
    for value in lab.log().lines().filter_map(|line| {
        line.strip_prefix(&format!("pactl set-sink-volume {DEVICE} "))
            .and_then(|value| value.trim_end_matches('%').parse::<u32>().ok())
    }) {
        assert!(value.abs_diff(previous) <= 2, "{previous}% jumped to {value}%");
        previous = value;
    }
}

#[test]
fn persistent_controls_do_not_block_other_clients_or_need_a_panel() {
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::UnixStream;

    let mut lab = Lab::new("stream-controls");
    lab.start();
    lab.wait_until_listening();
    let socket = lab.path("runtime/oureq.sock");
    let mut stalled = UnixStream::connect(&socket).unwrap();
    stalled.write_all(b"stre").unwrap();

    let connect = || {
        let mut stream = UnixStream::connect(&socket).unwrap();
        stream.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        stream.write_all(b"stream\n").unwrap();
        let mut client = BufReader::new(stream);
        let mut initial = String::new();
        client.read_line(&mut initial).unwrap();
        assert_eq!(initial, "panel-open 0\n");
        client
    };
    let mut panel = connect();
    let mut bar = connect();
    panel.get_mut().write_all(b"1 volume 70\n2 volume 44\n3 volume-step 1\n").unwrap();
    let mut reply = String::new();
    panel.read_line(&mut reply).unwrap();
    assert_eq!(reply, "3 ok 45 0\n");

    let legacy = lab.run(&["--volume-step", "1"]);
    assert!(legacy.status.success(), "{legacy:?}");
    assert_eq!(legacy.stdout, b"46%\n");
    bar.get_mut().write_all(b"1 mute-toggle\n2 set-output missing\n").unwrap();
    reply.clear();
    bar.read_line(&mut reply).unwrap();
    assert_eq!(reply, "1 ok 46 1\n");
    reply.clear();
    bar.read_line(&mut reply).unwrap();
    assert!(reply.starts_with("2 error "), "{reply:?}");

    panel.get_mut().write_all(b"4 bypass on\n5 bypass on\n").unwrap();
    for id in 4..=5 {
        reply.clear();
        panel.read_line(&mut reply).unwrap();
        assert_eq!(reply, format!("{id} ok\n"));
    }
    assert_eq!(lab.published()["bypass"], true, "setting bypass twice must not toggle it back");
    panel.get_mut().write_all(b"6 bypass off\n").unwrap();
    reply.clear();
    panel.read_line(&mut reply).unwrap();
    assert_eq!(reply, "6 ok\n");
    assert_eq!(lab.published()["bypass"], false);

    lab.wait_for("the final level and mute without a visual loop", |lab| {
        lab.field(&format!("vol.{DEVICE}")) == "46"
            && lab.field(&format!("mute.{DEVICE}")) == "yes"
            && lab.published()["open"] == false
            && lab.published()["muted"] == true
    });
    lab.quit();
    lab.wait_for("the physical route hand-back", Lab::released);
}

#[test]
fn offline_hardware_keys_tap_clamp_and_mute_only_the_physical_output() {
    use std::io::Write;
    use std::os::unix::net::UnixListener;

    let lab = Lab::new("offline-hardware-taps");
    lab.write_state(&format!(
        "default=ouros_eq\nsinks={DEVICE} ouros_eq\nmodule=1\nvol.{DEVICE}=97\nmute.{DEVICE}=no\nvol.ouros_eq=100\nmute.ouros_eq=no\n"
    ));
    let mut bridge = lab.command().arg("--key-input").stdin(Stdio::piped()).spawn().unwrap();
    let mut keys = bridge.stdin.take().unwrap();
    keys.write_all(b"press down\nrelease down\n").unwrap();
    let level = |lab: &Lab| lab.field(&format!("vol.{DEVICE}"));
    lab.wait_for("one ordinary offline tap", |lab| level(lab) == "96");
    let socket = lab.path("runtime/oureq.sock");
    drop(UnixListener::bind(&socket).unwrap()); // A stale socket refuses connections.
    keys.write_all(b"mute\npress down 5\npress down\nrelease down\n").unwrap();
    lab.wait_for("mute and one Shift tap despite a duplicate edge", |lab| {
        level(lab) == "91" && lab.field(&format!("mute.{DEVICE}")) == "yes"
    });
    keys.write_all(b"press up 5\nrelease up\npress up 5\nrelease up\n").unwrap();
    lab.wait_for("ordered shifted taps clamp at 100%", |lab| level(lab) == "100");
    lab.pactl(&["set-sink-volume", DEVICE, "3%"]);
    keys.write_all(b"press down 5\nrelease down\n").unwrap();
    drop(keys);
    assert!(bridge.wait().unwrap().success());
    assert_eq!(level(&lab), "0", "the last tap finishes at the lower bound even at EOF");
    assert_eq!(lab.field(&format!("mute.{DEVICE}")), "yes", "volume never unmutes");
    assert_eq!(lab.field("default"), "ouros_eq");
    assert_eq!(lab.field("sinks"), format!("{DEVICE} ouros_eq"));
    assert_eq!(lab.field("module"), "1");
    assert_eq!(lab.field("vol.ouros_eq"), "100");
    assert_eq!(lab.field("mute.ouros_eq"), "no");
    assert!(!lab.path("runtime/oureq.state").exists(), "the keys did not start the service");
    assert!(!lab.log().lines().any(|line| line.starts_with("pactl set-default-sink ")
        || line.starts_with("pactl unload-module ") || line.starts_with("pactl load-module ")));
}

#[test]
fn offline_hardware_keys_hold_release_and_handoff_to_the_service() {
    use std::io::Write;

    let mut lab = Lab::new("offline-hardware-handoff");
    lab.without_native_graph();
    let mut bridge = lab.command().arg("--key-input").stdin(Stdio::piped()).spawn().unwrap();
    let mut keys = bridge.stdin.take().unwrap();
    let level = |lab: &Lab| lab.field(&format!("vol.{DEVICE}")).parse::<u8>().unwrap();
    keys.write_all(b"press up 5\n").unwrap();
    lab.wait_for("a shifted offline hold, not just its first tap", |lab| level(lab) >= 41);
    keys.write_all(b"press down\nrelease up\n").unwrap();
    lab.wait_for("the old up release not stopping the newer down hold", |lab| level(lab) <= 38);
    keys.write_all(b"release down\n").unwrap();
    std::thread::sleep(Duration::from_millis(120));
    let released = level(&lab);
    std::thread::sleep(Duration::from_millis(160));
    assert_eq!(level(&lab), released, "offline release stops repeating");

    keys.write_all(b"press up\n").unwrap();
    lab.wait_for("another active offline hold", |lab| level(lab) >= released + 2);
    lab.start();
    lab.wait_until_listening();
    let handed_off = level(&lab);
    keys.write_all(b"press up 5\n").unwrap();
    std::thread::sleep(Duration::from_millis(360));
    assert_eq!(level(&lab), handed_off, "held presses never repeat into the new owner");
    let target = handed_off.saturating_sub(5);
    keys.write_all(b"release up\npress down 5\nrelease down\n").unwrap();
    lab.wait_for("the next fresh edge reaching the running owner", |lab| {
        level(lab) == target && lab.published()["volume"].as_f64()
            .is_some_and(|volume| (volume * 100.0).round() == f64::from(target))
    });
    drop(keys);
    assert!(bridge.wait().unwrap().success());
    lab.quit();
}

#[test]
fn hardware_keys_finish_queued_taps_even_when_the_bridge_disconnects() {
    use std::io::{Read, Write};
    use std::net::Shutdown;
    use std::os::fd::AsRawFd;
    use std::os::unix::net::UnixStream;

    let mut lab = Lab::new("hardware-queued-disconnect");
    lab.without_native_graph();
    lab.start();
    lab.wait_until_listening();

    // Block the mixer until the socket reader has consumed the frames and EOF.
    let mixer = fs::File::create(lab.path("pactl.lock")).unwrap();
    assert_eq!(unsafe { libc::flock(mixer.as_raw_fd(), libc::LOCK_EX) }, 0);
    let mut keys = UnixStream::connect(lab.path("runtime/oureq.sock")).unwrap();
    keys.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    keys.write_all(b"keys\nmute\npress up 5\nrelease up\npress down\n").unwrap();
    keys.shutdown(Shutdown::Write).unwrap();
    let mut byte = [0];
    assert_eq!(keys.read(&mut byte).unwrap(), 0);
    drop(mixer);

    lab.wait_for("all accepted taps after disconnection", |lab| {
        lab.field(&format!("vol.{DEVICE}")) == "35"
            && lab.field(&format!("mute.{DEVICE}")) == "yes"
    });
    std::thread::sleep(Duration::from_millis(350));
    assert_eq!(lab.field(&format!("vol.{DEVICE}")), "35", "EOF withdrew the down hold");
    lab.quit();
}

#[test]
fn hardware_keys_do_not_replay_an_unacknowledged_press() {
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::UnixListener;

    let lab = Lab::new("hardware-disconnect");
    let socket = lab.path("runtime/oureq.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    listener.set_nonblocking(true).unwrap();
    let mut bridge = lab.command().arg("--key-input").stdin(Stdio::piped()).spawn().unwrap();
    let mut keys = bridge.stdin.take().unwrap();
    keys.write_all(b"press up 5\n").unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    let stream = loop {
        match listener.accept() {
            Ok((stream, _)) => break stream,
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                assert!(Instant::now() < deadline, "the key bridge did not connect");
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(error) => panic!("accepting key bridge: {error}"),
        }
    };
    stream.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    let mut input = BufReader::new(stream);
    let mut frame = String::new();
    input.read_line(&mut frame).unwrap();
    assert_eq!(frame, "keys\n");
    frame.clear();
    input.read_line(&mut frame).unwrap();
    assert_eq!(frame, "press up 5\n");
    drop(input);
    drop(listener);
    keys.write_all(b"press up\nrelease up\npress down\nrelease down\n").unwrap();
    drop(keys);
    assert!(bridge.wait().unwrap().success());
    assert_eq!(lab.field(&format!("vol.{DEVICE}")), "30", "only the fresh offline tap applies");
}

#[test]
fn hardware_keys_work_when_native_graph_discovery_fails() {
    use std::io::Write;
    let mut lab = Lab::new("hardware-no-graph");
    lab.without_native_graph();
    lab.start();
    lab.wait_until_listening();
    let mut bridge = lab.command().arg("--key-input").stdin(Stdio::piped()).spawn().unwrap();
    let mut keys = bridge.stdin.take().unwrap();
    keys.write_all(b"press up\nrelease up\n").unwrap();
    lab.wait_for("physical level without a processing graph", |lab| {
        lab.field(&format!("vol.{DEVICE}")) == "32"
    });
    assert_eq!(lab.published()["engine"], false);
    assert!(lab.published()["error"].as_str().is_some());
    assert_eq!(lab.field("default"), DEVICE);
    keys.write_all(b"press down\nrelease down\n").unwrap();
    lab.wait_for("physical down key without a processing graph", |lab| {
        lab.field(&format!("vol.{DEVICE}")) == "31"
    });
    drop(keys);
    assert!(bridge.wait().unwrap().success());
    lab.quit();
}

#[test]
fn hardware_keys_shift_taps_accumulate_clamp_and_ramp_without_unmuting() {
    use std::io::Write;
    let mut lab = Lab::new("hardware-shift");
    lab.write_state(&format!(
        "default={DEVICE}\nsinks={DEVICE}\nmodule=0\nvol.{DEVICE}=31\nmute.{DEVICE}=yes\n"
    ));
    lab.start();
    lab.wait_until_listening();
    let mut bridge = lab.command().arg("--key-input").stdin(Stdio::piped()).spawn().unwrap();
    let mut keys = bridge.stdin.take().unwrap();
    // Queue taps before the five-percent walks finish: each adds to the target.
    keys.write_all(b"press up 5\nrelease up\n".repeat(5).as_slice()).unwrap();
    keys.write_all(b"press down\nrelease down\n").unwrap();
    lab.wait_for("five shifted taps minus one ordinary tap", |lab| {
        lab.field(&format!("vol.{DEVICE}")) == "55"
    });
    // The release has no modifier: releasing Shift first must not leave a hold.
    keys.write_all(b"press down 5\nrelease down\n").unwrap();
    lab.wait_for("a shifted down tap", |lab| lab.field(&format!("vol.{DEVICE}")) == "50");
    std::thread::sleep(Duration::from_millis(350));
    assert_eq!(lab.field(&format!("vol.{DEVICE}")), "50");
    keys.write_all(b"press up 5\nrelease up\n".repeat(12).as_slice()).unwrap();
    lab.wait_for("the upper bound", |lab| lab.field(&format!("vol.{DEVICE}")) == "100");
    keys.write_all(b"press down 5\nrelease down\n".repeat(22).as_slice()).unwrap();
    lab.wait_for("the lower bound", |lab| lab.field(&format!("vol.{DEVICE}")) == "0");
    // Auto-repeat presses (even with a changed modifier) cannot add extra taps.
    keys.write_all(b"press up 5\npress up\npress up 5\nrelease up\n").unwrap();
    lab.wait_for("one physical press despite repeat edges", |lab| {
        lab.field(&format!("vol.{DEVICE}")) == "5"
    });
    std::thread::sleep(Duration::from_millis(350));
    assert_eq!(lab.field(&format!("vol.{DEVICE}")), "5");
    keys.write_all(b"press up 5\n").unwrap();
    lab.wait_for("a shifted hold repeating", |lab| {
        lab.field(&format!("vol.{DEVICE}")).parse::<u8>().is_ok_and(|value| value >= 15)
    });
    keys.write_all(b"release up\n").unwrap();
    std::thread::sleep(Duration::from_millis(150));
    let released = lab.field(&format!("vol.{DEVICE}"));
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(lab.field(&format!("vol.{DEVICE}")), released);
    assert_eq!(lab.field(&format!("mute.{DEVICE}")), "yes");
    let mut previous = 31u32;
    for value in lab.log().lines().filter_map(|line| {
        line.strip_prefix(&format!("pactl set-sink-volume {DEVICE} "))
            .and_then(|value| value.trim_end_matches('%').parse::<u32>().ok())
    }) {
        assert!(value <= 100);
        assert!(value.abs_diff(previous) <= 2, "{previous}% jumped to {value}%");
        previous = value;
    }
    drop(keys);
    assert!(bridge.wait().unwrap().success());
    lab.quit();
}

#[test]
fn hardware_keys_tap_once_and_withdraw_the_right_hold() {
    use std::io::{self, BufRead, BufReader, Write};
    use std::os::unix::net::UnixStream;

    let mut lab = Lab::new("hardware-keys");
    lab.start();
    lab.wait_until_listening();
    let mut stream = UnixStream::connect(lab.path("runtime/oureq.sock")).unwrap();
    stream.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    stream.write_all(b"stream\n1 watch off\n").unwrap();
    let mut panel = BufReader::new(stream);
    let mut frame = String::new();
    panel.read_line(&mut frame).unwrap();
    assert_eq!(frame, "panel-open 0\n");
    frame.clear();
    panel.read_line(&mut frame).unwrap();
    assert_eq!(frame, "1 ok\n");

    let mut bridge = lab.command().arg("--key-input").stdin(Stdio::piped()).spawn().unwrap();
    let mut keys = bridge.stdin.take().unwrap();
    keys.write_all(b"press up\nrelease up\n").unwrap();
    frame.clear();
    panel.read_line(&mut frame).unwrap();
    assert_eq!(frame, "key-volume 32 0\n");
    let level = || lab.field(&format!("vol.{DEVICE}")).parse::<u8>().unwrap();
    assert_eq!(level(), 32);

    panel.get_ref().set_read_timeout(Some(Duration::from_millis(380))).unwrap();
    frame.clear();
    let error = panel.read_line(&mut frame).unwrap_err();
    assert!(matches!(error.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut));
    assert_eq!(level(), 32);
    panel.get_ref().set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    let mut await_level = |accept: &dyn Fn(u8) -> bool| {
        let limit = Instant::now() + Duration::from_secs(2);
        loop {
            assert!(Instant::now() < limit);
            frame.clear();
            assert!(panel.read_line(&mut frame).unwrap() != 0);
            let mut fields = frame.split_whitespace();
            assert_eq!(fields.next(), Some("key-volume"), "{frame:?}");
            let percent = fields.next().unwrap().parse::<u8>().unwrap();
            assert_eq!(fields.next(), Some("0"));
            if accept(percent) { return; }
        }
    };

    keys.write_all(b"press up\n").unwrap();
    await_level(&|percent| percent >= 34); // At least one step with no repeated presses.
    keys.write_all(b"press down\nrelease up\n").unwrap();
    await_level(&|percent| percent <= 31); // The old up release cannot cancel the newer down hold.
    keys.write_all(b"release down\n").unwrap();
    let stays_put = || {
        std::thread::sleep(Duration::from_millis(130)); // Leave one in-flight mixer write time to finish.
        let previous = level();
        std::thread::sleep(Duration::from_millis(180));
        assert_eq!(level(), previous);
        previous
    };
    let released = stays_put();

    keys.write_all(b"press up\n").unwrap();
    await_level(&|percent| percent >= released + 2);
    drop(keys);
    assert!(bridge.wait().unwrap().success());
    let disconnected = stays_put();
    assert!(disconnected > released);
    lab.quit();
}

#[test]
#[ignore = "legacy stand-in pactl graph; native coverage is in tests/native_*.py"]
fn spectrum_watch_measures_capture_and_clears_when_capture_stalls() {
    use std::ffi::CString;
    use std::io::{self, BufRead, BufReader, Write};
    use std::os::unix::{fs::OpenOptionsExt, net::UnixStream};

    let mut lab = Lab::new("spectrum-watch");
    let fifo = lab.path("capture.pcm");
    let name = CString::new(fifo.as_os_str().as_encoded_bytes()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
    let mut pcm = fs::OpenOptions::new().read(true).write(true)
        .custom_flags(libc::O_NONBLOCK).open(fifo).unwrap();
    lab.start();
    lab.wait_for("live capture", Lab::engaged);
    lab.wait_until_listening();

    let mut stream = UnixStream::connect(lab.path("runtime/oureq.sock")).unwrap();
    stream.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    stream.write_all(b"stream\n1 watch on\n").unwrap();
    let mut client = BufReader::new(stream);
    let mut line = String::new();
    client.read_line(&mut line).unwrap();
    assert_eq!(line, "panel-open 0\n");
    line.clear();
    client.read_line(&mut line).unwrap();
    assert_eq!(line, "1 ok\n");

    fn spectrum(client: &mut BufReader<UnixStream>, line: &mut String) -> Vec<u8> {
        line.clear();
        assert!(client.read_line(line).unwrap() != 0);
        let measurements = line.strip_prefix("spectrum ").unwrap_or_else(|| panic!("{line:?}"));
        let values: Vec<u8> = measurements.split_whitespace()
            .map(|value| value.parse::<u8>().unwrap()).collect();
        assert!(!values.is_empty() && values.iter().all(|&value| value <= 100));
        values
    }

    let idle = spectrum(&mut client, &mut line);
    assert_eq!(idle, vec![0u8; idle.len()]);
    std::thread::scope(|scope| {
        scope.spawn(|| {
            let mut block = [0u8; 480 * 2 * 4];
            let mut frame = 0;
            for _ in 0..36 {
                for stereo in block.as_chunks_mut::<8>().0 {
                    let phase = std::f32::consts::TAU * frame as f32 * 1_000.0 / 44_100.0;
                    let sample = (phase.sin() * 0.25).to_le_bytes();
                    stereo[..4].copy_from_slice(&sample);
                    stereo[4..].copy_from_slice(&sample);
                    frame += 1;
                }
                match pcm.write(&block) {
                    Ok(count) => assert_eq!(count, block.len()),
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
                    Err(error) => panic!("write PCM: {error}"),
                }
                std::thread::sleep(Duration::from_millis(11));
            }
        });
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            assert!(Instant::now() < deadline, "a 1 kHz tone never registered");
            let bands = spectrum(&mut client, &mut line);
            // ISO third-octave centers starting at 20 Hz: bin 17 is the
            // 1 kHz center on the full grid the analyzer publishes.
            if bands[17] > 55 {
                assert_eq!(bands.iter().position(|&value| value == bands[17]), Some(17));
                assert!(bands[17] > bands[13] + 30, "{bands:?}");
                break;
            }
        }
    });
    let deadline = Instant::now() + Duration::from_secs(2);
    while spectrum(&mut client, &mut line) != vec![0u8; idle.len()] {
        assert!(Instant::now() < deadline, "the last tone persisted without new capture");
    }
    client.get_mut().write_all(b"2 watch off\n").unwrap();
    loop {
        line.clear();
        assert!(client.read_line(&mut line).unwrap() != 0);
        if line == "2 ok\n" { break; }
        assert!(line.starts_with("spectrum "));
    }
    client.get_ref().set_read_timeout(Some(Duration::from_millis(170))).unwrap();
    line.clear();
    let error = client.read_line(&mut line).unwrap_err();
    assert!(matches!(error.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut));
    lab.quit();
}