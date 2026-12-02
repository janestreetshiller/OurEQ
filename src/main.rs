//! OurEQ: a menu bar drop-down equalizer for this machine's output.
//!
//! The application owns the audio path (private sink, `parec`, DSP, `pacat`)
//! and the drop-down panel. Folding the panel is not quitting: the audio keeps
//! running while the panel is up, and quitting puts the output back.

mod audio;
mod controller;
mod control_socket;
mod dsp;
mod paint;
mod shell;
mod soloist;
mod spotify_gate;
mod theme;
mod ui;

use shell::{Anchor, Control};
use std::io::{self, BufRead, Read, Write};
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::time::Duration;

fn main() {
    let arguments: Vec<String> = std::env::args().skip(1).collect();
    let flag = |name: &str| arguments.iter().any(|argument| argument == name);

    if flag("--guard") {
        if let Some(fd) = argument_value(&arguments, "--guard").and_then(|fd| fd.parse().ok()) {
            guard(fd);
        }
        return;
    }
    if flag("--key-input") {
        key_input().unwrap_or_else(|error| fail(&error.to_string(), 1));
        return;
    }
    if flag("--restore") {
        let Some(_lock) = InstanceLock::acquire() else {
            fail("Quit the running OurEQ instance before restoring its routing.", 1);
        };
        let device = audio::force_restore();
        println!("output restored to {device}");
        return;
    }
    if let Some(path) = argument_value(&arguments, "--snapshot") {
        let view = argument_value(&arguments, "--view").unwrap_or_else(|| "panel".into());
        let settings = audio::load_settings();
        if let Err(error) = ui::snapshot(settings, &view, std::path::Path::new(&path)) {
            eprintln!("oureq: {error}");
            std::process::exit(1);
        }
        return;
    }
    if flag("--status") {
        let state = audio::read_state();
        println!("{state}");
        return;
    }
    if flag("--bench") {
        let frames = argument_value(&arguments, "--bench")
            .or_else(|| argument_value(&arguments, "--frames"))
            .and_then(|value| value.parse::<u32>().ok())
            .unwrap_or(240);
        let settings = audio::load_settings();
        match ui::benchmark(settings, frames, 2.0) {
            Ok((ms, fps)) => {
                println!("panel 2x: {ms:.2} ms/frame, {fps:.0} fps");
            }
            Err(error) => {
                eprintln!("oureq: {error}");
                std::process::exit(1);
            }
        }
        return;
    }

    if let Some(index) = arguments.iter().position(|arg| arg == "--media") {
        let Some(verb) = arguments.get(index + 1).filter(|verb| soloist::Media::parse(verb).is_some())
            .filter(|_| arguments.len() == index + 2)
        else {
            fail("--media needs play, pause, play-pause, next or previous", 2);
        };
        let mut stream = match UnixStream::connect(audio::control_socket_path()) {
            Ok(stream) => stream,
            Err(error) if matches!(error.kind(), io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused) =>
                std::process::exit(3),
            Err(error) => fail(&error.to_string(), 1),
        };
        let mut reply = String::new();
        stream.set_read_timeout(Some(Duration::from_secs(1)))
            .and_then(|()| stream.write_all(format!("media {verb}").as_bytes()))
            .and_then(|()| stream.shutdown(std::net::Shutdown::Write))
            .and_then(|()| stream.read_to_string(&mut reply))
            .unwrap_or_else(|error| fail(&error.to_string(), 1));
        match reply.as_str() {
            "ok" => return,
            "inactive" => std::process::exit(4),
            error => fail(error.strip_prefix("error ").unwrap_or("No media acknowledgement from OurEQ."), 1),
        }
    }

    if flag("--mute-toggle") {
        checked_command("mute-toggle", || {
            audio::Mixer::default_sink().ok_or("No physical output is available.")?
                .toggle_mute()?;
            Ok(None)
        });
        return;
    }

    if let Some(target) = argument_value(&arguments, "--set-output") {
        if target.is_empty() || target.contains(char::is_whitespace) {
            fail("--set-output needs a sink name", 2);
        }
        checked_command(&format!("set-output {target}"), || {
            audio::set_default_output(&target)?;
            Ok(None)
        });
        return;
    } else if flag("--set-output") {
        fail("--set-output needs a sink name", 2);
    }

    if let Some(index) = arguments.iter().position(|arg| arg == "--source-eq") {
        let serial = arguments.get(index + 1).and_then(|value| value.parse::<u64>().ok());
        let state = arguments.get(index + 2).map(String::as_str);
        let (Some(serial), Some(state @ ("on" | "off"))) = (serial, state) else {
            fail("--source-eq needs an audio source ID and on or off", 2);
        };
        checked_command(&format!("source-eq {serial} {state}"), || {
            Err("OurEQ is not running".into())
        });
        return;
    }

    for (flag, verb, count, usage) in [
        ("--band", "band", 4, "--band needs INDEX FREQ GAIN Q (band index is 1-based)"),
        ("--eq", "eq", 1, "--eq needs on or off"),
        ("--trim", "trim", 1, "--trim needs a dB value from -18 to 18"),
        ("--limiter", "limiter", 1, "--limiter needs on or off"),
    ] {
        if let Some(index) = arguments.iter().position(|arg| arg == flag) {
            if arguments.len() != index + count + 1 {
                fail(usage, 2);
            }
            let message = format!("{verb} {}", arguments[index + 1..].join(" "));
            checked_command(&message, || Err("OurEQ is not running".into()));
            return;
        }
    }

    if let Some(value) = argument_value(&arguments, "--volume-step") {
        let percent = value.trim().parse::<f32>().ok()
            .filter(|percent| percent.is_finite())
            .unwrap_or_else(|| fail("--volume-step needs a percentage, for example -5", 2))
            .clamp(-100.0, 100.0);
        let target = checked_command(&format!("volume-step {percent}"), || {
            audio::step_output_volume_blocking(percent).map(Some)
        });
        if let Some(target) = target {
            println!("{target}%");
        }
        return;
    } else if flag("--volume-step") {
        fail("--volume-step needs a percentage, for example -5", 2);
    }

    if let Some(value) = argument_value(&arguments, "--volume") {
        let percent = value.trim().trim_end_matches('%').parse::<f32>().ok()
            .filter(|percent| percent.is_finite())
            .unwrap_or_else(|| fail("--volume needs a percentage, 0 to 100", 2))
            .clamp(0.0, 100.0);
        let message = format!("volume {}", percent.round() as u8);
        match UnixStream::connect(audio::control_socket_path()) {
            Ok(mut stream) => {
                let result = stream.set_read_timeout(Some(Duration::from_secs(4)))
                    .and_then(|()| stream.write_all(message.as_bytes()))
                    .and_then(|()| stream.shutdown(std::net::Shutdown::Write))
                    .and_then(|()| {
                        let mut reply = String::new();
                        stream.read_to_string(&mut reply)?;
                        if let Some(error) = reply.strip_prefix("error ") {
                            return Err(std::io::Error::other(error.to_owned()));
                        }
                        Ok(())
                    });
                result.unwrap_or_else(|error| fail(&error.to_string(), 1));
            }
            Err(error) if matches!(error.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused) => {
                let Some(_lock) = InstanceLock::acquire() else {
                    fail("OurEQ is starting up; try again shortly.", 1);
                };
                audio::set_output_volume_blocking(percent / 100.0)
                    .unwrap_or_else(|error| fail(&error, 1));
            }
            Err(error) => fail(&error.to_string(), 1),
        }
        println!("volume {:.0}%", percent);
        return;
    } else if flag("--volume") {
        fail("--volume needs a percentage, 0 to 100", 2);
    }

    let anchor = argument_value(&arguments, "--at").and_then(|value| Anchor::parse(&value));
    if flag("--toggle") || flag("--show") || flag("--hide") || flag("--quit") || flag("--bypass")
    {
        let message = if flag("--quit") {
            "quit".to_string()
        } else if flag("--bypass") {
            "bypass".to_string()
        } else if flag("--hide") {
            "hide".to_string()
        } else if flag("--show") {
            match &anchor {
                Some(anchor) => format!("show at={}", encode_anchor(anchor)),
                None => "show".to_string(),
            }
        } else {
            match &anchor {
                Some(anchor) => format!("toggle at={}", encode_anchor(anchor)),
                None => "toggle".to_string(),
            }
        };
        if (flag("--show") || (flag("--toggle") && anchor.is_some())) && !running() {
            start(anchor, false, &message, flag("--integrated"));
            return;
        }
        match audio::ask_running_instance(&message) {
            Ok(()) => return,
            Err(error) => {
                eprintln!("{error}");
                std::process::exit(1);
            }
        }
    }

    if running() {
        eprintln!("OurEQ is already running");
        std::process::exit(1);
    }
    let message = match &anchor {
        Some(anchor) => format!("toggle at={}", encode_anchor(anchor)),
        None => "toggle".to_owned(),
    };
    start(anchor, flag("--hidden"), &message, flag("--integrated"));
}

/// The compositor writes both edges to one persistent pipe. A disconnected
/// controller invalidates the gesture; never replay it into the next engine.
fn key_input() -> io::Result<()> {
    let mut stream: Option<UnixStream> = None;
    let mut stdin = io::stdin().lock();
    let mut edge = String::new();
    loop {
        edge.clear();
        if stdin.read_line(&mut edge)? == 0 { break; }
        let start = matches!(edge.as_str(),
            "press up\n" | "press down\n" | "press up 5\n" | "press down 5\n" | "mute\n");
        if !start && !matches!(edge.as_str(), "release up\n" | "release down\n") { continue; }
        // The server sends nothing on this pipe. Readability means peer EOF
        // (or an error), so the first new press can reconnect after a restart.
        if let Some(connection) = &stream {
            let mut fd = libc::pollfd { fd: connection.as_raw_fd(), events: libc::POLLIN, revents: 0 };
            if unsafe { libc::poll(&mut fd, 1, 0) } > 0 {
                stream = None;
            }
        }
        if stream.is_none() && start {
            let open = || -> io::Result<UnixStream> {
                let mut stream = UnixStream::connect(audio::control_socket_path())?;
                stream.set_write_timeout(Some(Duration::from_millis(50)))?;
                stream.write_all(b"keys\n")?;
                Ok(stream)
            };
            match open() {
                Ok(connection) => stream = Some(connection),
                Err(error) => eprintln!("oureq: volume-key controller: {error}"),
            }
        }
        if let Some(connection) = &mut stream && connection.write_all(edge.as_bytes()).is_err() {
            stream = None;
        }
    }
    Ok(())
}

fn fail(message: &str, status: i32) -> ! {
    eprintln!("oureq: {message}");
    std::process::exit(status);
}

fn checked_command(message: &str, fallback: impl FnOnce() -> Result<Option<u8>, String>) -> Option<u8> {
    let result = match UnixStream::connect(audio::control_socket_path()) {
        Ok(mut stream) => checked_request(&mut stream, message),
        Err(error) if matches!(error.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused) => {
            match InstanceLock::acquire() {
                Some(_lock) => fallback(),
                None => Err("OurEQ is starting up; try again shortly.".into()),
            }
        }
        Err(error) => Err(error.to_string()),
    };
    result.unwrap_or_else(|error| fail(&error, 1))
}

fn checked_request(stream: &mut UnixStream, message: &str) -> Result<Option<u8>, String> {
    let timeout = Some(Duration::from_secs(4));
    let mut reply = String::new();
    stream.set_read_timeout(timeout)
        .and_then(|()| stream.set_write_timeout(timeout))
        .and_then(|()| stream.write_all(message.as_bytes()))
        .and_then(|()| stream.shutdown(std::net::Shutdown::Write))
        .and_then(|()| stream.read_to_string(&mut reply))
        .map_err(|error| format!("No reply from OurEQ: {error}"))?;
    let reply = reply.trim_end();
    if reply == "ok" {
        Ok(None)
    } else if let Some(target) = reply.strip_prefix("ok ") {
        target.parse().map(Some).map_err(|_| "Invalid reply from OurEQ.".into())
    } else {
        Err(reply.strip_prefix("error ").unwrap_or("No reply from OurEQ.").into())
    }
}

/// Held for the life of the process, so a second launch that races the first
/// hands its arguments over instead of starting a second engine. The file is
/// never read again; holding it is the lock.
struct InstanceLock(std::fs::File);

impl InstanceLock {
    fn path() -> std::path::PathBuf {
        audio::runtime_directory().join("oureq.lock")
    }

    fn acquire() -> Option<Self> {
        let file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(Self::path())
            .ok()?;
        let locked = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0;
        if locked { Some(Self(file)) } else { None }
    }
}

fn start(anchor: Option<Anchor>, hidden: bool, message: &str, integrated: bool) {
    // Another process may already own the engine, whether or not it knows about
    // the lock: hand the command over rather than starting a second one.
    if audio::ask_running_instance(message).is_ok() {
        return;
    }
    // A held lock means a live owner or its watchdog restoring the old graph.
    // Wait instead of racing either for the device.
    let mut lock = InstanceLock::acquire();
    let mut waited = 0;
    while lock.is_none() {
        if audio::ask_running_instance(message).is_ok() {
            return;
        }
        if waited >= 40 {
            fail("Could not reach the running OurEQ instance.", 1);
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
        waited += 1;
        lock = InstanceLock::acquire();
    }
    let lock = lock.expect("acquired instance lock");
    audio::install_cleanup();
    let control = Control::new().unwrap_or_else(|error| fail(&error.to_string(), 1));
    let mut guard = Guard::spawn(&lock).unwrap_or_else(|error| fail(&error.to_string(), 1));
    clear_state();
    let worker = controller::Worker::new();
    let controller = worker.controller();
    let socket = match control_socket::start(control.clone(), controller.clone()) {
        Ok(socket) => socket,
        Err(error) => {
            drop(worker);
            guard.finish();
            clear_state();
            fail(&error.to_string(), 1);
        }
    };
    if !headless_requested() {
        shell::start(controller, control.clone(), !hidden, anchor, integrated);
    }
    worker.run(&control);

    guard.finish();
    let _ = std::fs::remove_file(socket);
    clear_state();
}

fn headless_requested() -> bool {
    std::env::args().any(|argument| argument == "--headless")
}

fn argument_value(arguments: &[String], name: &str) -> Option<String> {
    let mut iterator = arguments.iter();
    while let Some(argument) = iterator.next() {
        if argument == name {
            return iterator.next().cloned();
        }
        if let Some(value) = argument.strip_prefix(&format!("{name}=")) {
            return Some(value.to_string());
        }
    }
    None
}

fn encode_anchor(anchor: &Anchor) -> String {
    let (width, height) = anchor.logical_size.unwrap_or((0, 0));
    format!(
        "{},{},{},{},{},{},{},{},{}",
        anchor.x, anchor.y, anchor.width, anchor.height,
        anchor.screen.as_deref().unwrap_or_default(),
        anchor.gap, anchor.animation_ms, width, height,
    )
}

#[test]
fn anchor_roundtrip_keeps_native_geometry_and_reduced_motion() {
    let anchor = Anchor::parse("0,0,24,32,DP-1,7,0,960,720").unwrap();
    let decoded = Anchor::parse(&encode_anchor(&anchor)).unwrap();
    assert_eq!(decoded.gap, 7);
    assert_eq!(decoded.animation_ms, 0);
    assert_eq!(decoded.logical_size, Some((960, 720)));
}

fn running() -> bool {
    UnixStream::connect(audio::control_socket_path()).is_ok()
}

/// A watchdog that holds the output until the process is really gone.
///
/// A signal handler cannot run after `SIGKILL`, so the equalizer keeps a child
/// whose only job is to wait for its stdin to close and then put the machine's
/// output back. If the process dies in any way — panic, kill, logout — the
/// child restores the device, so the owner is never left without sound.
struct Guard {
    child: std::process::Child,
    stdin: Option<std::process::ChildStdin>,
}

impl Guard {
    fn spawn(lock: &InstanceLock) -> std::io::Result<Self> {
        let executable = std::env::current_exe()?;
        let fd = lock.0.as_raw_fd();
        let mut command = std::process::Command::new(executable);
        command.arg("--guard").arg(fd.to_string())
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        // Pass the same open file description (and flock) to the guard. A
        // replacement cannot begin setup until the old guard has restored it.
        unsafe {
            command.pre_exec(move || {
                if libc::fcntl(fd, libc::F_SETFD, 0) == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let mut child = command.spawn()?;
        let stdin = child.stdin.take();
        Ok(Self { child, stdin })
    }

    fn finish(&mut self) {
        let _ = self.child.kill();
        drop(self.stdin.take());
        let _ = self.child.wait();
    }
}

fn guard(lock: RawFd) {
    if unsafe { libc::fcntl(lock, libc::F_SETFD, libc::FD_CLOEXEC) } == -1 {
        return;
    }
    let _ = std::io::copy(&mut std::io::stdin().lock(), &mut std::io::sink());
    audio::recover_output();
    let _ = std::fs::remove_file(audio::control_socket_path());
    clear_state();
}

fn clear_state() {
    let _ = std::fs::remove_file(audio::runtime_directory().join("oureq.state"));
}
