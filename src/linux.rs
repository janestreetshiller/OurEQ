mod audio;
mod controller;
mod control_socket;
mod dsp;
mod native_graph;
mod paint;
mod shell;
mod soloist;
mod spotify_gate;
mod theme;
mod ui;

use audio::{Mixer, VOLUME_TICK, VolumeRamp};
use controller::{KeyRepeat, Level, VolumeKey};
use shell::{Anchor, Control};
use std::io::{self, BufRead, Read, Write};
use std::os::fd::{AsFd, AsRawFd, RawFd};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::time::{Duration, Instant};

fn main() {
    let arguments: Vec<String> = std::env::args().skip(1).collect();
    let flag = |name: &str| arguments.iter().any(|argument| argument == name);

    if flag("--help") || flag("-h") {
        println!("OurEQ — native equalizer
Usage: oureq [--headless | --hidden | --integrated]
       oureq COMMAND
  --band INDEX FREQ GAIN Q       Edit band 1..6 (20..20000 Hz, -18..18 dB)
  --band-kind INDEX KIND        low_shelf, peaking, high_shelf, low_pass, high_pass
  --band-slope INDEX SLOPE      Pass filters only: 12, 24, 36, 48 dB/oct
  --solo INDEX|off              Listen to one band, or all bands
  --eq on|off                   Enable or bypass EQ
  --bypass                      Toggle bypass
  --level DB                    Master: -60 (silence)..0 dB
  --reverb MIX DECAY TONE       Mix 0..1, decay 0.2..8 seconds, tone 0..1
  --limiter on|off
  --analyze input|output
  --volume PERCENT | --volume-step PERCENT | --mute-toggle
  --set-output SINK | --source-eq ID on|off
  --media play|pause|play-pause|next|previous|forward|rewind
  --status | --show | --hide | --toggle | --quit | --restore
  --setup-spotify               Connect Spotify with your own Soloist key");
        return;
    }
    if flag("--setup-spotify") {
        std::process::exit(soloist::setup_terminal());
    }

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
            fail("--media needs play, pause, play-pause, next, previous, forward or rewind", 2);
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
        ("--band-kind", "band-kind", 2, "--band-kind needs INDEX low_shelf|peaking|high_shelf|low_pass|high_pass"),
        ("--band-slope", "band-slope", 2, "--band-slope needs INDEX 12|24|36|48 (pass filters only)"),
        ("--solo", "solo", 1, "--solo needs INDEX or off"),
        ("--eq", "eq", 1, "--eq needs on or off"),
        ("--level", "level", 1, "--level needs a dB value from -60 (silence) to 0"),
        ("--reverb", "reverb", 3, "--reverb needs MIX DECAY_SECONDS TONE (0..1, 0.2..8, 0..1)"),
        ("--limiter", "limiter", 1, "--limiter needs on or off"),
        ("--analyze", "analyze", 1, "--analyze needs input or output"),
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

/// Consume the compositor's edges and the offline mixer deadlines on one
/// thread. Input already in the pipe wins over a due repeat.
fn key_input() -> io::Result<()> {
    const MAX_EDGE: usize = b"press down 5\n".len();
    let socket = audio::control_socket_path();
    let stdin = std::fs::File::from(io::stdin().as_fd().try_clone_to_owned()?);
    let mut input = io::BufReader::new(stdin);
    let mut bridge = KeyBridge::default();
    let mut edge = [0; MAX_EDGE];
    let mut length = 0;
    loop {
        if input.buffer().is_empty() && !key_ready(input.get_ref().as_raw_fd(), bridge.deadline())? {
            bridge.tick(&socket);
            continue;
        }
        let chunk = input.fill_buf()?;
        if chunk.is_empty() { break; }
        let end = chunk.iter().position(|&byte| byte == b'\n');
        let count = end.map_or(chunk.len(), |index| index + 1);
        if length + count <= edge.len() {
            edge[length..length + count].copy_from_slice(&chunk[..count]);
            length += count;
        } else {
            length = edge.len() + 1;
        }
        input.consume(count);
        if end.is_some() {
            if length <= edge.len() { bridge.edge(&socket, &edge[..length]); }
            length = 0;
        }
    }
    Ok(())
}

fn key_ready(fd: RawFd, until: Option<Instant>) -> io::Result<bool> {
    let mut poll = libc::pollfd { fd, events: libc::POLLIN, revents: 0 };
    loop {
        let timeout = until.map_or(-1, |until| {
            let delay = until.saturating_duration_since(Instant::now());
            delay.as_nanos().div_ceil(1_000_000) as i32
        });
        match unsafe { libc::poll(&mut poll, 1, timeout) } {
            -1 => {
                let error = io::Error::last_os_error();
                if error.kind() != io::ErrorKind::Interrupted { return Err(error); }
            }
            count => return Ok(count > 0),
        }
    }
}

fn controller_absent(error: &io::Error) -> bool {
    matches!(error.kind(), io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused)
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum PressState {
    #[default]
    Released,
    Held,
    Forwarded,
}

#[derive(Default)]
struct KeyBridge {
    online: Option<UnixStream>,
    offline: Option<OfflineKeys>,
    pressed: [PressState; 2],
    feedback: Option<std::sync::mpsc::Sender<Level>>,
}

impl KeyBridge {
    fn edge(&mut self, socket: &Path, frame: &[u8]) {
        let (key, step) = match frame {
            b"press up\n" => (Some(VolumeKey::Up), 1),
            b"press down\n" => (Some(VolumeKey::Down), 1),
            b"press up 5\n" => (Some(VolumeKey::Up), 5),
            b"press down 5\n" => (Some(VolumeKey::Down), 5),
            b"release up\n" => (Some(VolumeKey::Up), 0),
            b"release down\n" => (Some(VolumeKey::Down), 0),
            b"mute\n" => (None, 0),
            _ => return,
        };
        let release = key.is_some() && step == 0;
        // The physical press belongs to this reader, not to a particular
        // socket. Duplicate presses cannot resurrect it after handoff.
        let index = key.map(|key| if key == VolumeKey::Up { 0 } else { 1 });
        if let Some(index) = index {
            let pressed = self.pressed[index];
            if (pressed == PressState::Released) == release { return; }
            self.pressed[index] = if release { PressState::Released } else { PressState::Held };
            if release {
                if let Some(offline) = &mut self.offline { offline.release(key); }
                if pressed != PressState::Forwarded { return; }
            }
        }

        // The keys protocol is write-only; readability means EOF or error.
        if self.online.as_ref().is_some_and(|stream| {
            key_ready(stream.as_raw_fd(), Some(Instant::now())).unwrap_or(true)
        }) {
            self.disconnect();
        }
        if self.online.is_none() && !release {
            self.deliver_new_edge(socket, key, step);
        }
        if let Some(stream) = &mut self.online {
            if stream.write_all(frame).is_err() {
                // An established connection may have consumed the frame.
                self.disconnect();
            } else if !release && let Some(index) = index {
                self.pressed[index] = PressState::Forwarded;
            }
        }
    }

    fn deliver_new_edge(&mut self, socket: &Path, key: Option<VolumeKey>, step: u8) {
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            match UnixStream::connect(socket) {
                Ok(mut stream) => {
                    self.offline = None;
                    let result = stream.set_write_timeout(Some(Duration::from_millis(50)))
                        .and_then(|()| stream.write_all(b"keys\n"));
                    match result {
                        Ok(()) => self.online = Some(stream),
                        Err(error) => eprintln!("oureq: volume-key controller: {error}"),
                    }
                }
                Err(error) if controller_absent(&error) => {
                    // During startup or recovery the owner has the lock but
                    // no socket. Keep this edge at the head of the FIFO until
                    // it can be delivered safely, before later taps/releases.
                    let Some(_lock) = InstanceLock::acquire() else {
                        self.offline = None;
                        if Instant::now() >= deadline {
                            eprintln!("oureq: volume-key controller is not ready");
                            return;
                        }
                        std::thread::sleep(Duration::from_millis(25));
                        continue;
                    };
                    match self.apply_offline(key, step) {
                        Ok(level) => self.show_offline_level(level),
                        Err(error) => {
                            self.offline = None;
                            eprintln!("oureq: volume keys: {error}");
                        }
                    }
                }
                Err(error) => {
                    self.offline = None;
                    eprintln!("oureq: volume-key controller: {error}");
                }
            }
            return;
        }
    }

    fn disconnect(&mut self) {
        self.online = None;
        for pressed in &mut self.pressed {
            if *pressed == PressState::Forwarded { *pressed = PressState::Held; }
        }
    }

    fn apply_offline(&mut self, key: Option<VolumeKey>, step: u8) -> Result<Option<Level>, String> {
        let started = Instant::now();
        let mixer = Mixer::default_sink().ok_or("No physical output is available.")?;
        let Some(key) = key else {
            let muted = mixer.toggle_mute()?;
            return Ok(mixer.read_percent().ok().map(|percent| Level {
                percent: percent.min(100) as u8, muted,
            }));
        };
        if self.offline.as_ref().is_some_and(|offline| offline.mixer != mixer) {
            self.offline = None;
        }
        let offline = self.offline.get_or_insert_with(|| OfflineKeys { mixer, repeat: None, ramp: None });
        let percent = offline.press(key, step, started)?;
        Ok(offline.mixer.muted().map(|muted| Level { percent, muted }))
    }

    fn show_offline_level(&mut self, level: Option<Level>) {
        let Some(level) = level else { return };
        if self.feedback.is_none() && std::env::var_os("OMARCHY_PATH").is_some() {
            let (send, receive) = std::sync::mpsc::channel::<Level>();
            if std::thread::Builder::new().name("oureq-key-osd".into()).spawn(move || {
                while let Ok(mut level) = receive.recv() {
                    // Shell IPC can stall; keep key handling independent and display the latest level.
                    while let Ok(next) = receive.try_recv() { level = next; }
                    let icon = match (level.muted, level.percent) {
                        (true, _) | (_, 0) => "volume-muted",
                        (_, 1..=33) => "volume-low",
                        (_, 34..=66) => "volume-medium",
                        _ => "volume-high",
                    };
                    let _ = std::process::Command::new("omarchy-osd")
                        .args(["-i", icon, "-p", &level.percent.to_string(), "-d", "1800"])
                        .status();
                }
            }).is_ok() {
                self.feedback = Some(send);
            }
        }
        if let Some(feedback) = &self.feedback { let _ = feedback.send(level); }
    }

    fn deadline(&self) -> Option<Instant> {
        self.offline.as_ref().and_then(OfflineKeys::deadline)
    }

    fn tick(&mut self, socket: &Path) {
        let Some(_lock) = InstanceLock::acquire() else {
            self.offline = None;
            return;
        };
        if !matches!(UnixStream::connect(socket), Err(error) if controller_absent(&error)) {
            self.offline = None;
            return;
        }
        if let Some(offline) = &mut self.offline {
            match offline.tick() {
                Ok(level) => self.show_offline_level(level),
                Err(error) => {
                    self.offline = None;
                    eprintln!("oureq: volume keys: {error}");
                }
            }
        }
    }
}

struct OfflineRamp {
    walk: VolumeRamp,
    next: Instant,
}

struct OfflineKeys {
    mixer: Mixer,
    repeat: Option<KeyRepeat>,
    ramp: Option<OfflineRamp>,
}

impl OfflineKeys {
    fn deadline(&self) -> Option<Instant> {
        self.ramp.as_ref().map(|ramp| ramp.next)
            .or_else(|| self.repeat.as_ref().filter(|repeat| !repeat.at_bound()).map(|repeat| repeat.next))
    }

    fn press(&mut self, key: VolumeKey, step: u8, started: Instant) -> Result<u8, String> {
        self.release(None);
        // Finish the tap under this instance lock so startup cannot
        // interrupt a shifted move between mixer writes.
        let step_percent = f32::from(step) * if key == VolumeKey::Up { 1.0 } else { -1.0 };
        let percent = self.mixer.step_now(step_percent)?;
        self.repeat = Some(KeyRepeat::new(key, step, started, percent));
        Ok(percent)
    }

    fn release(&mut self, key: Option<VolumeKey>) {
        if self.repeat.as_ref().is_some_and(|repeat| key.is_none_or(|key| repeat.key == key)) {
            self.repeat = None;
            self.ramp = None;
        }
    }

    fn tick(&mut self) -> Result<Option<Level>, String> {
        if self.ramp.is_some() { return self.tick_ramp(); }
        let Some(repeat) = &mut self.repeat else { return Ok(None); };
        // A changed physical default or external level ends this hold.
        let current = u32::from(repeat.current);
        if Mixer::default_sink().as_ref() != Some(&self.mixer) || self.mixer.read_percent()? != current {
            self.repeat = None;
            return Ok(None);
        }
        let (target, next) = repeat.target(Instant::now());
        repeat.current = target;
        repeat.next = next;
        self.ramp = Some(OfflineRamp { walk: VolumeRamp::new(current, target), next: Instant::now() });
        self.tick_ramp()
    }

    fn tick_ramp(&mut self) -> Result<Option<Level>, String> {
        let Some(ramp) = &mut self.ramp else { return Ok(None); };
        if ramp.walk.tick(&self.mixer)? {
            let percent = ramp.walk.target;
            self.ramp = None;
            return Ok(self.mixer.muted().map(|muted| Level { percent, muted }));
        }
        ramp.next = Instant::now() + VOLUME_TICK;
        Ok(None)
    }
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
    let mut base = format!(
        "{},{},{},{},{},{},0,{},{}",
        anchor.x, anchor.y, anchor.width, anchor.height,
        anchor.screen.as_deref().unwrap_or_default(),
        anchor.gap, width, height,
    );
    if let Some(position) = anchor.position {
        base.push(',');
        base.push_str(position.as_str());
        if let Some(thickness) = anchor.bar_thickness {
            base.push(',');
            base.push_str(&thickness.to_string());
        }
    }
    base
}

#[test]
fn anchor_roundtrip_preserves_geometry_without_requesting_motion() {
    let anchor = Anchor::parse("0,0,24,32,DP-1,7,180,960,720").unwrap();
    let decoded = Anchor::parse(&encode_anchor(&anchor)).unwrap();
    assert_eq!(decoded, anchor);
    assert_eq!(encode_anchor(&anchor), "0,0,24,32,DP-1,7,0,960,720");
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
