//! The audio side of OurEQ.
//!
//! The application owns the whole path: it installs a private sink, moves the
//! default output onto it, runs `parec` and `pacat` as children, renders the
//! panel's nodes on a dedicated thread, and puts the system back the way it
//! found it when it quits or loses its window.

use crate::dsp::{Analyzer, BAND_BINS, EqProcessor, EqSettings, FLOOR_DB};
use std::fs;
use std::io::{BufReader, Read, Write};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub const SINK: &str = "ouros_eq";
pub const RATE: u32 = 48_000;
const DESCRIPTION: &str = "OurEQ";
const CHANNELS: usize = 2;
const LATENCY_MS: u32 = 20;
const BLOCK_FRAMES: usize = 480;
const PUBLISH: Duration = Duration::from_millis(33);

#[derive(Clone, Debug)]
pub struct Frame {
    pub bands: Vec<f32>,
    pub peaks: Vec<f32>,
    pub level: f32,
    pub clipping: bool,
}

impl Default for Frame {
    fn default() -> Self {
        Self {
            bands: vec![FLOOR_DB; BAND_BINS],
            peaks: vec![FLOOR_DB; BAND_BINS],
            level: 0.0,
            clipping: false,
        }
    }
}

pub struct Session {
    pub settings: EqSettings,
    pub target: String,
}

pub fn data_directory() -> PathBuf {
    if let Some(data) = std::env::var_os("XDG_DATA_HOME") {
        return PathBuf::from(data).join("oureq");
    }
    let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default();
    home.join(".local/share/oureq")
}

fn session_path() -> PathBuf {
    data_directory().join("session.json")
}

pub fn load_session() -> Option<Session> {
    let text = fs::read_to_string(session_path()).ok()?;
    let value: serde_json::Value = serde_json::from_str(&text).ok()?;
    let target = value.get("target")?.as_str()?.to_string();
    if target == SINK {
        return None;
    }
    Some(Session {
        settings: serde_json::from_value(value.get("settings")?.clone()).ok()?,
        target,
    })
}

pub fn save_session(settings: &EqSettings, target: &str) {
    let directory = data_directory();
    if fs::create_dir_all(&directory).is_err() {
        return;
    }
    let body = serde_json::json!({ "settings": settings, "target": target });
    let Ok(encoded) = serde_json::to_vec_pretty(&body) else {
        return;
    };
    let path = session_path();
    let temporary = path.with_extension("json.tmp");
    if fs::write(&temporary, encoded).is_ok() {
        let _ = fs::rename(&temporary, &path);
    }
}

fn pactl(arguments: &[&str]) -> Result<String, String> {
    let output = Command::new("pactl")
        .args(arguments)
        .output()
        .map_err(|error| format!("pactl {}: {error}", arguments.join(" ")))?;
    if !output.status.success() {
        let message = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(format!("pactl {}: {message}", arguments.join(" ")));
    }
    Ok(String::from_utf8_lossy(&output.stdout).to_string())
}

fn sinks() -> Vec<String> {
    pactl(&["list", "short", "sinks"])
        .map(|output| {
            output
                .lines()
                .filter_map(|line| line.split('\t').nth(1).map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

fn default_sink() -> Option<String> {
    pactl(&["get-default-sink"])
        .ok()
        .map(|output| output.trim().to_string())
        .filter(|name| !name.is_empty())
}

fn unload_sink() {
    if let Ok(modules) = pactl(&["list", "short", "modules"]) {
        for line in modules.lines() {
            let mut fields = line.split('\t');
            let Some(index) = fields.next() else { continue };
            let Some(name) = fields.next() else { continue };
            if name != "module-null-sink" {
                continue;
            }
            if fields
                .next()
                .unwrap_or_default()
                .contains(&format!("sink_name={SINK}"))
            {
                let _ = pactl(&["unload-module", index]);
            }
        }
    }
}

pub struct AudioEngine {
    pub target: String,
    shared: Arc<Mutex<(u64, EqSettings)>>,
    revision: Arc<AtomicU64>,
    frame: Arc<Mutex<Frame>>,
    stop: Arc<AtomicBool>,
    capture: Option<Child>,
    playback: Option<Child>,
    settings: EqSettings,
    restored: bool,
}

impl AudioEngine {
    pub fn start(settings: EqSettings) -> Result<Self, String> {
        let remembered = load_session().map(|session| session.target);
        let live = sinks();
        let target = remembered
            .filter(|name| name != SINK && live.contains(name))
            .or_else(|| default_sink().filter(|name| name != SINK && live.contains(name)))
            .or_else(|| live.iter().find(|name| *name != SINK).cloned())
            .ok_or("Connect a speaker, headphones or interface first.")?;

        if !live.iter().any(|name| name == SINK) {
            pactl(&[
                "load-module",
                "module-null-sink",
                &format!("sink_name={SINK}"),
                &format!("sink_properties=device.description={DESCRIPTION}"),
                "format=float32le",
                &format!("rate={RATE}"),
                &format!("channels={CHANNELS}"),
            ])?;
            for _ in 0..40 {
                if sinks().iter().any(|name| name == SINK) {
                    break;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        }
        pactl(&["set-default-sink", SINK])?;

        let capture = Command::new("parec")
            .args([
                &format!("--device={SINK}.monitor"),
                "--format=float32le",
                &format!("--rate={RATE}"),
                &format!("--channels={CHANNELS}"),
                &format!("--latency-msec={LATENCY_MS}"),
                "--raw",
            ])
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|error| format!("parec: {error}"))?;
        let playback = Command::new("pacat")
            .args([
                "--playback",
                &format!("--device={target}"),
                "--format=float32le",
                &format!("--rate={RATE}"),
                &format!("--channels={CHANNELS}"),
                &format!("--latency-msec={LATENCY_MS}"),
                "--raw",
            ])
            .stdin(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|error| format!("pacat: {error}"))?;

        let shared = Arc::new(Mutex::new((1u64, settings.sanitized())));
        let revision = Arc::new(AtomicU64::new(1));
        let frame = Arc::new(Mutex::new(Frame::default()));
        let stop = Arc::new(AtomicBool::new(false));

        let mut capture = capture;
        let mut playback = playback;
        let capture_out = capture.stdout.take().ok_or("parec produced no stream")?;
        let playback_in = playback.stdin.take().ok_or("pacat accepted no stream")?;
        {
            let shared = Arc::clone(&shared);
            let revision = Arc::clone(&revision);
            let frame = Arc::clone(&frame);
            let stop = Arc::clone(&stop);
            std::thread::Builder::new()
                .name("oureq-dsp".into())
                .spawn(move || {
                    let mut capture_out = BufReader::new(capture_out);
                    let mut playback_in = playback_in;
                    let mut processor = EqProcessor::new(settings, CHANNELS, RATE as f32);
                    let mut analyzer = Analyzer::new(RATE as f32);
                    let mut seen = 0u64;
                    let mut bytes = vec![0u8; BLOCK_FRAMES * CHANNELS * 4];
                    let mut block = vec![0f32; BLOCK_FRAMES * CHANNELS];
                    let mut mono = vec![0f32; BLOCK_FRAMES];
                    let mut published = Instant::now();
                    while !stop.load(Ordering::Relaxed) {
                        if capture_out.read_exact(&mut bytes).is_err() {
                            break;
                        }
                        for (index, chunk) in bytes.chunks_exact(4).enumerate() {
                            block[index] =
                                f32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
                        }
                        for (frame, slot) in block.chunks_exact(CHANNELS).zip(mono.iter_mut()) {
                            *slot = frame.iter().sum::<f32>() / CHANNELS as f32;
                        }
                        analyzer.push(&mono);
                        let current = revision.load(Ordering::Relaxed);
                        if current != seen
                            && let Ok(shared) = shared.try_lock()
                        {
                            processor.set_settings(shared.1);
                            seen = current;
                        } else if seen == 0 {
                            seen = current;
                        }
                        processor.process_interleaved(&mut block);
                        let peak = processor.take_peak();
                        for (index, sample) in block.iter().enumerate() {
                            bytes[index * 4..index * 4 + 4].copy_from_slice(&sample.to_le_bytes());
                        }
                        if playback_in.write_all(&bytes).is_err() {
                            break;
                        }
                        if published.elapsed() >= PUBLISH {
                            published = Instant::now();
                            if let Ok(mut frame) = frame.lock() {
                                frame.bands = analyzer.bands().to_vec();
                                frame.peaks = analyzer.peaks().to_vec();
                                frame.level = peak.min(1.0);
                                frame.clipping = peak >= 0.999;
                            }
                        }
                    }
                    stop.store(true, Ordering::Relaxed);
                })
                .map_err(|error| format!("audio thread: {error}"))?;
        }

        save_session(&settings, &target);
        remember_target(&target);
        Ok(Self {
            target,
            shared,
            revision,
            frame,
            stop,
            capture: Some(capture),
            playback: Some(playback),
            settings: settings.sanitized(),
            restored: false,
        })
    }

    pub fn settings(&self) -> EqSettings {
        self.settings
    }

    pub fn apply(&mut self, settings: EqSettings) {
        let settings = settings.sanitized();
        if settings == self.settings {
            return;
        }
        self.settings = settings;
        if let Ok(mut shared) = self.shared.lock() {
            shared.1 = settings;
        }
        self.revision.fetch_add(1, Ordering::Relaxed);
        save_session(&settings, &self.target);
    }

    pub fn frame(&self) -> Frame {
        self.frame
            .lock()
            .map(|frame| frame.clone())
            .unwrap_or_default()
    }

    pub fn alive(&self) -> bool {
        !self.stop.load(Ordering::Relaxed)
    }

    pub fn target_name(&self) -> &str {
        &self.target
    }

    pub fn shutdown(&mut self) {
        if self.restored {
            return;
        }
        self.restored = true;
        self.stop.store(true, Ordering::Relaxed);
        if let Some(capture) = self.capture.take() {
            let mut capture = capture;
            let _ = capture.kill();
            let _ = capture.wait();
        }
        if let Some(playback) = self.playback.take() {
            let mut playback = playback;
            let _ = playback.kill();
            let _ = playback.wait();
        }
        restore_output(&self.target);
    }
}

impl Drop for AudioEngine {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn restore_output(target: &str) {
    if !target.is_empty() {
        let _ = pactl(&["set-default-sink", target]);
    }
    unload_sink();
}

/// Put the system back if a previous run ended without restoring it.
pub fn recover_output() {
    if default_sink().as_deref() == Some(SINK) {
        let target = load_session()
            .map(|session| session.target)
            .filter(|name| name != SINK && sinks().contains(name))
            .or_else(|| sinks().into_iter().find(|name| name != SINK));
        if let Some(target) = target {
            let _ = pactl(&["set-default-sink", &target]);
        }
    }
    if sinks().iter().any(|name| name == SINK) {
        unload_sink();
    }
}

pub fn force_restore() -> String {
    let target = load_session()
        .map(|session| session.target)
        .filter(|name| name != SINK && sinks().contains(name))
        .or_else(|| sinks().into_iter().find(|name| name != SINK));
    match target {
        Some(target) => {
            let _ = pactl(&["set-default-sink", &target]);
            unload_sink();
            target
        }
        None => {
            unload_sink();
            String::new()
        }
    }
}

pub fn sink_present() -> bool {
    sinks().iter().any(|name| name == SINK)
}

pub fn output_devices() -> Vec<String> {
    sinks()
        .into_iter()
        .filter(|name| name != SINK)
        .collect()
}

static CLEANUP_TARGET: Mutex<Option<String>> = Mutex::new(None);

fn remember_target(target: &str) {
    if let Ok(mut remembered) = CLEANUP_TARGET.lock() {
        *remembered = Some(target.to_string());
    }
}

fn cleanup_target() -> Option<String> {
    CLEANUP_TARGET.lock().ok().and_then(|target| target.clone())
}

/// Block the stop signals and clean the output up from a normal thread, because
/// restoring the sink runs `pactl`, which is not signal-safe.
pub fn install_cleanup() {
    unsafe {
        let mut set: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        libc::sigaddset(&mut set, libc::SIGTERM);
        libc::sigaddset(&mut set, libc::SIGINT);
        libc::sigaddset(&mut set, libc::SIGHUP);
        libc::pthread_sigmask(libc::SIG_BLOCK, &set, std::ptr::null_mut());
        std::thread::spawn(move || {
            let mut signal: libc::c_int = 0;
            loop {
                libc::sigwait(&set, &mut signal);
                if let Ok(mut shared) = CLEANUP_TARGET.lock()
                    && let Some(target) = shared.take()
                {
                    restore_output(&target);
                }
                std::process::exit(0);
            }
        });
    }
}

pub fn control_socket_path() -> PathBuf {
    if let Some(runtime) = std::env::var_os("XDG_RUNTIME_DIR") {
        return PathBuf::from(runtime).join("oureq.sock");
    }
    PathBuf::from("/tmp/oureq.sock")
}

pub fn ask_running_instance(message: &str) -> Result<(), String> {
    use std::io::Write;
    use std::os::unix::net::UnixStream;
    let path = control_socket_path();
    let mut stream = UnixStream::connect(&path)
        .map_err(|_| "OurEQ is not running".to_string())?;
    stream
        .write_all(message.as_bytes())
        .map_err(|error| error.to_string())?;
    Ok(())
}

pub fn describe_device(device: &str) -> String {
    let Ok(text) = pactl(&["list", "sinks"]) else {
        return short_name(device);
    };
    let mut current = String::new();
    let mut description: Option<String> = None;
    let mut matched: Option<String> = None;
    for line in text.lines() {
        let trimmed = line.trim();
        if let Some(name) = trimmed.strip_prefix("Name:") {
            if current == device
                && let Some(found) = description.take()
            {
                matched = Some(found);
            }
            current = name.trim().to_string();
            description = None;
            continue;
        }
        if let Some(value) = trimmed.strip_prefix("Description:") {
            description = Some(value.trim().to_string());
        }
    }
    if current == device && let Some(found) = description {
        matched = Some(found);
    }
    matched.unwrap_or_else(|| short_name(device))
}

fn short_name(device: &str) -> String {
    let tail = device.rsplit('.').next().unwrap_or(device);
    let cleaned = tail.replace(['-', '_'], " ");
    let mut characters = cleaned.chars();
    match characters.next() {
        Some(first) => first.to_uppercase().collect::<String>() + characters.as_str(),
        None => cleaned,
    }
}
