//! OurEQ: a menu bar drop-down equalizer for this machine's output.
//!
//! The application owns the audio path (private sink, `parec`, DSP, `pacat`)
//! and the drop-down panel. Folding the panel is not quitting: the audio keeps
//! running while the panel is up, and quitting puts the output back.

mod audio;
mod dsp;
mod paint;
mod shell;
mod soloist;
mod theme;
mod ui;

use shell::{Anchor, Command, Control};
use std::io::{Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::sync::Arc;

fn main() {
    let arguments: Vec<String> = std::env::args().skip(1).collect();
    let flag = |name: &str| arguments.iter().any(|argument| argument == name);

    if flag("--guard") {
        if let Some(target) = argument_value(&arguments, "--guard") {
            guard(&target);
        }
        return;
    }
    if flag("--restore") {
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

    if let Some(value) = argument_value(&arguments, "--volume-step") {
        match value.trim().parse::<f32>() {
            Ok(percent) => {
                let percent = percent.clamp(-100.0, 100.0);
                let message = format!("volume-step {percent}");
                if audio::ask_running_instance(&message).is_err() {
                    audio::step_output_volume_blocking(percent);
                }
                println!("volume stepped {percent:+.0}%");
            }
            Err(_) => {
                eprintln!("oureq: --volume-step needs a percentage, for example -5");
                std::process::exit(2);
            }
        }
        return;
    }

    if let Some(value) = argument_value(&arguments, "--volume") {
        let percent = value.trim().trim_end_matches('%').parse::<f32>();
        match percent {
            Ok(percent) => {
                let percent = percent.clamp(0.0, 100.0);
                let message = format!("volume {}", percent.round() as u8);
                if audio::ask_running_instance(&message).is_err() {
                    audio::set_output_volume_blocking(percent / 100.0);
                }
                println!("volume {:.0}%", percent);
            }
            Err(_) => {
                eprintln!("oureq: --volume needs a percentage, 0 to 100");
                std::process::exit(2);
            }
        }
        return;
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
        if flag("--toggle") && anchor.is_some() && !running() {
            // The bar's first click starts the application with the panel open
            // underneath it.
            start(anchor.clone(), false);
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
    start(anchor, flag("--hidden"));
}

/// Held for the life of the process, so a second launch that races the first
/// hands its arguments over instead of starting a second engine. The file is
/// never read again; holding it is the lock.
struct InstanceLock(#[allow(dead_code)] std::fs::File);

impl InstanceLock {
    fn path() -> std::path::PathBuf {
        std::env::var_os("XDG_RUNTIME_DIR")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| std::path::PathBuf::from("/tmp"))
            .join("oureq.lock")
    }

    fn acquire() -> Option<Self> {
        use std::os::fd::AsRawFd;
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

fn start(anchor: Option<Anchor>, hidden: bool) {
    // Another process may already own the engine, whether or not it knows about
    // the lock: hand the command over rather than starting a second one.
    let message = match &anchor {
        Some(anchor) => format!("toggle at={}", encode_anchor(anchor)),
        None => "toggle".to_string(),
    };
    if audio::ask_running_instance(&message).is_ok() {
        return;
    }
    // A held lock means a live owner (the kernel drops it with the process), so
    // wait for that owner to answer instead of racing it for the device.
    let mut lock = InstanceLock::acquire();
    let mut waited = 0;
    while lock.is_none() {
        if audio::ask_running_instance(&message).is_ok() || waited >= 40 {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
        waited += 1;
        lock = InstanceLock::acquire();
    }
    let _lock = lock;
    audio::install_cleanup();
    audio::recover_output();

    let mut settings = audio::load_settings();
    settings.bypass = false;
    let (engine, error) = match audio::AudioEngine::start(settings) {
        Ok(engine) => (Some(engine), None),
        Err(message) => (None, Some(message)),
    };

    let control = Control::new();
    let socket = control_socket(Arc::new(control.clone()));
    let guard = engine
        .as_ref()
        .and_then(|engine| Guard::spawn(engine.target_name()));

    let headless = headless_requested();
    let mut app = ui::OurEq::new(engine, settings, error);
    let outcome = if headless {
        headless_loop(&control, &mut app)
    } else {
        shell::run(app, control, !hidden, anchor)
    };

    if let Some(mut guard) = guard {
        guard.finish();
    }
    if let Ok(path) = socket {
        let _ = std::fs::remove_file(path);
    }
    if let Err(error) = outcome {
        eprintln!("oureq: {error}");
        std::process::exit(1);
    }
}

fn headless_requested() -> bool {
    std::env::args().any(|argument| argument == "--headless")
}

fn headless_loop(control: &Control, app: &mut ui::OurEq) -> Result<(), String> {
    let mut published = std::time::Instant::now();
    loop {
        std::thread::sleep(std::time::Duration::from_millis(100));
        // The bar item and `--status` read the same file whether or not a panel
        // exists, so a headless run still reports that the engine is live.
        if published.elapsed() >= std::time::Duration::from_millis(400) {
            published = std::time::Instant::now();
            app.refresh();
            app.write_state(false);
        }
        match control.take() {
            Command::Quit => return Ok(()),
            Command::Volume(percent) => app.set_output_level(percent as f32 / 100.0),
            Command::VolumeStep(percent) => app.step_output_level(percent),
            Command::Bypass => app.toggle_bypass(),
            Command::Toggle(_) | Command::Hide | Command::Show(_) => {}
            Command::None => {}
        }
    }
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
    format!(
        "{},{},{},{},{}",
        anchor.x,
        anchor.y,
        anchor.width,
        anchor.height,
        anchor.screen.clone().unwrap_or_default()
    )
}

fn running() -> bool {
    UnixStream::connect(audio::control_socket_path()).is_ok()
}

fn control_socket(control: Arc<Control>) -> Result<std::path::PathBuf, ()> {
    let path = audio::control_socket_path();
    let _ = std::fs::remove_file(&path);
    let Ok(listener) = UnixListener::bind(&path) else {
        return Err(());
    };
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let mut message = String::new();
            if stream.read_to_string(&mut message).is_err() {
                continue;
            }
            let message = message.trim().to_string();
            let (verb, rest) = match message.split_once(' ') {
                Some((verb, rest)) => (verb, rest.trim()),
                None => (message.as_str(), ""),
            };
            let anchor = rest
                .strip_prefix("at=")
                .and_then(Anchor::parse);
            match verb {
                "toggle" => control.send(Command::Toggle(anchor)),
                "show" => control.send(Command::Show(anchor)),
                "hide" => control.send(Command::Hide),
                "bypass" => control.send(Command::Bypass),
                "volume" => {
                    if let Ok(percent) = rest.parse::<u8>() {
                        control.send(Command::Volume(percent.min(100)));
                    }
                }
                "volume-step" => {
                    if let Ok(percent) = rest.parse::<f32>() {
                        control.send(Command::VolumeStep(percent.clamp(-100.0, 100.0)));
                    }
                }
                "quit" => control.send(Command::Quit),
                "status" => {
                    let _ = stream.write_all(audio::read_state().as_bytes());
                }
                _ => {}
            }
        }
    });
    Ok(path)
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
    fn spawn(target: &str) -> Option<Self> {
        let executable = std::env::current_exe().ok()?;
        let mut child = std::process::Command::new(executable)
            .arg("--guard")
            .arg(target)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .ok()?;
        let stdin = child.stdin.take();
        Some(Self { child, stdin })
    }

    fn finish(&mut self) {
        drop(self.stdin.take());
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn guard(target: &str) {
    let mut sink = std::io::stdin();
    let mut buffer = [0u8; 64];
    loop {
        match sink.read(&mut buffer) {
            Ok(0) => break,
            Ok(_) => {}
            Err(_) => break,
        }
    }
    audio::restore_output(target);
}
