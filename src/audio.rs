//! The audio side of OurEQ.
//!
//! The application owns the whole path: it installs a private sink, moves the
//! default output onto it, runs `parec` and `pacat` as children, renders the
//! panel's nodes on a dedicated thread, and puts the system back the way it
//! found it when it quits or loses its window.
//!
//! Folding the panel does not touch any of this: the thread and the children
//! keep running, so the shape stays in the signal while the panel is up.

use crate::dsp::{Analysis, Analyzer, BAND_BINS, EqProcessor, EqSettings, FLOOR_DB};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::io::{BufReader, Read, Write};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub const SINK: &str = "ouros_eq";
/// Used only when the output does not report its own format. The engine takes
/// the device's rate and channel count, so a 44.1 kHz interface is not forced
/// through a 48 kHz conversion.
pub const DEFAULT_RATE: u32 = 48_000;
pub const DEFAULT_CHANNELS: usize = 2;
const DESCRIPTION: &str = "OurEQ";
const LATENCY_MS: u32 = 20;
const BLOCK_FRAMES: usize = 480;
/// The UI reads a fresh analyzer and meter frame at about 60 Hz; without this
/// the panel would draw the same spectrum twice or three times.
const PUBLISH: Duration = Duration::from_millis(12);
const CLIP_HOLD: Duration = Duration::from_millis(1200);

#[derive(Clone, Debug)]
pub struct Frame {
    pub bands: Vec<f32>,
    pub peaks: Vec<f32>,
    pub level: f32,
    pub peak_hold: f32,
    pub clipping: bool,
    pub limiting: f32,
}

impl Default for Frame {
    fn default() -> Self {
        Self {
            bands: vec![FLOOR_DB; BAND_BINS],
            peaks: vec![FLOOR_DB; BAND_BINS],
            level: 0.0,
            peak_hold: 0.0,
            clipping: false,
            limiting: 0.0,
        }
    }
}

pub struct Session {
    pub settings: EqSettings,
    pub target: String,
    /// The device's level when the session started, kept for the record. It is
    /// never written back: the device keeps its own level throughout.
    #[allow(dead_code)]
    pub device_volume: Option<f32>,
}

/// The shape an output keeps for itself, so the Volt 1 and the built-in
/// speakers do not have to share one curve.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Profile {
    pub settings: EqSettings,
    pub preset: Option<String>,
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

fn profile_path() -> PathBuf {
    data_directory().join("profiles.json")
}

pub fn load_settings() -> EqSettings {
    load_session()
        .map(|session| session.settings)
        .unwrap_or_default()
}

/// The small status line the bar item reads; written by the running panel.
pub fn read_state() -> String {
    let path = std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/tmp"))
        .join("oureq.state");
    match fs::read_to_string(path) {
        Ok(text) if !text.trim().is_empty() => text,
        _ => "{}".to_string(),
    }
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
        device_volume: value
            .get("device_volume")
            .and_then(|level| level.as_f64())
            .map(|level| level as f32),
        target,
    })
}

pub fn save_session(settings: &EqSettings, target: &str, device_volume: Option<f32>) {
    let directory = data_directory();
    if fs::create_dir_all(&directory).is_err() {
        return;
    }
    let body = serde_json::json!({
        "settings": settings,
        "target": target,
        "device_volume": device_volume,
    });
    let Ok(encoded) = serde_json::to_vec_pretty(&body) else {
        return;
    };
    let path = session_path();
    let temporary = path.with_extension("json.tmp");
    if fs::write(&temporary, encoded).is_ok() {
        let _ = fs::rename(&temporary, &path);
    }
}

pub fn load_profiles() -> BTreeMap<String, Profile> {
    profiles_at(&profile_path())
}

fn profiles_at(path: &std::path::Path) -> BTreeMap<String, Profile> {
    fs::read_to_string(path)
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default()
}

pub fn profile_for(target: &str) -> Option<Profile> {
    load_profiles().remove(target)
}

pub fn save_profile(target: &str, settings: &EqSettings, preset: Option<&str>) {
    save_profile_at(&profile_path(), target, settings, preset);
}

fn save_profile_at(
    path: &std::path::Path,
    target: &str,
    settings: &EqSettings,
    preset: Option<&str>,
) {
    if target == SINK || target.is_empty() {
        return;
    }
    if let Some(directory) = path.parent()
        && fs::create_dir_all(directory).is_err()
    {
        return;
    }
    let mut profiles = profiles_at(path);
    profiles.insert(
        target.to_string(),
        Profile {
            settings: *settings,
            preset: preset.map(str::to_string),
        },
    );
    let Ok(encoded) = serde_json::to_vec_pretty(&profiles) else {
        return;
    };
    let temporary = path.with_extension("json.tmp");
    if fs::write(&temporary, encoded).is_ok() {
        let _ = fs::rename(&temporary, path);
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

/// Read a percentage out of `pactl get-sink-volume`:
/// `Volume: front-left: 45875 /  70% / -9.29 dB, ...`.
fn parse_percent(text: &str) -> Option<f32> {
    let head = text.split('%').next()?;
    let number = head
        .rsplit(|character: char| character.is_whitespace() || character == '/')
        .find(|token| !token.is_empty())?;
    let percent = number.trim().parse::<f32>().ok()?;
    percent.is_finite().then(|| (percent / 100.0).clamp(0.0, 1.0))
}

fn sink_volume(name: &str) -> Option<f32> {
    parse_percent(&pactl(&["get-sink-volume", name]).ok()?)
}

fn set_sink_volume(name: &str, level: f32) -> Option<()> {
    let percent = (level.clamp(0.0, 1.0) * 100.0).round() as u32;
    pactl(&["set-sink-volume", name, &format!("{percent}%")]).ok()?;
    Some(())
}

fn sink_mute(name: &str) -> Option<bool> {
    Some(pactl(&["get-sink-mute", name]).ok()?.contains("yes"))
}

fn set_sink_mute(name: &str, muted: bool) -> Option<()> {
    pactl(&["set-sink-mute", name, if muted { "1" } else { "0" }]).ok()?;
    Some(())
}

/// Panel unit tests run without an audio server and must never move the build
/// host's mixer. The release tests exercise the real calls against a stand-in.
#[cfg(test)]
fn mixing_available() -> bool {
    false
}

#[cfg(not(test))]
fn mixing_available() -> bool {
    true
}

/// One sink's level and mute, and the one place a level is ever moved.
///
/// The engine uses one `Mixer` for the physical output; the panel uses another
/// for the equalizer pass-through. Every read is a `pactl` query, every write
/// walks in 2% steps, and no caller has to remember which sink it is talking
/// to.
#[derive(Clone, Debug)]
pub struct Mixer {
    sink: String,
}

impl Mixer {
    pub fn named(sink: impl Into<String>) -> Self {
        Self { sink: sink.into() }
    }

    pub fn default_sink() -> Option<Self> {
        default_sink().map(Self::named)
    }

    pub fn level(&self) -> Option<f32> {
        if !mixing_available() {
            return None;
        }
        if VOLUME_RAMPING.load(Ordering::SeqCst)
            && let Ok(sink) = VOLUME_SINK.lock()
            && sink.as_deref() == Some(self.sink.as_str())
            && let Ok(target) = VOLUME_TARGET.lock()
            && let Some(level) = *target
        {
            return Some(level);
        }
        sink_volume(&self.sink)
    }

    pub fn muted(&self) -> Option<bool> {
        if !mixing_available() {
            return None;
        }
        sink_mute(&self.sink)
    }

    pub fn set_level(&self, level: f32) {
        walk_sink(&self.sink, level);
    }

    /// The same walk, synchronously, for a one-shot command whose process ends
    /// as soon as it returns.
    pub fn set_level_now(&self, level: f32) {
        let level = level.clamp(0.0, 1.0);
        if !mixing_available() {
            return;
        }
        walk_blocking(&self.sink, level);
    }

    pub fn step_now(&self, percent: f32) {
        let live = self.level().unwrap_or(0.0);
        self.set_level_now(live + percent / 100.0);
    }

    pub fn set_muted(&self, muted: bool) -> Option<()> {
        if !mixing_available() {
            return None;
        }
        set_sink_mute(&self.sink, muted)
    }

    /// The pass-through is put back to unity directly: it starts from the
    /// level the system keys left, and the device has already taken the new
    /// level, so this is a single safe step, not a fade the pointer waits on.
    pub fn set_unity(&self) {
        if !mixing_available() {
            return;
        }
        let _ = set_sink_volume(&self.sink, 1.0);
    }
}

/// Every change the application makes walks to its target in small steps. A
/// 9% → 100% jump is a speaker-damaging event; forty 2% steps over a third of a
/// second is a fade. The newest request wins: older ramps stop at the next
/// tick.
static VOLUME_EPOCH: AtomicU64 = AtomicU64::new(0);
static VOLUME_RAMPING: AtomicBool = AtomicBool::new(false);
static VOLUME_TARGET: Mutex<Option<f32>> = Mutex::new(None);
static VOLUME_SINK: Mutex<Option<String>> = Mutex::new(None);

fn walk_sink(sink: &str, level: f32) {
    let level = level.clamp(0.0, 1.0);
    if !mixing_available() {
        return;
    }
    if let Ok(mut target) = VOLUME_TARGET.lock() {
        *target = Some(level);
    }
    if let Ok(mut current) = VOLUME_SINK.lock() {
        *current = Some(sink.to_string());
    }
    let epoch = VOLUME_EPOCH.fetch_add(1, Ordering::SeqCst) + 1;
    VOLUME_RAMPING.store(true, Ordering::SeqCst);
    let sink = sink.to_string();
    std::thread::spawn(move || {
        let mut current = sink_volume(&sink).unwrap_or(level);
        for _ in 0..64 {
            if VOLUME_EPOCH.load(Ordering::SeqCst) != epoch {
                return;
            }
            let difference = level - current;
            if difference.abs() <= 0.005 {
                break;
            }
            let next = current + difference.clamp(-0.02, 0.02);
            if set_sink_volume(&sink, next).is_none() {
                break;
            }
            current = next;
            std::thread::sleep(Duration::from_millis(8));
        }
        if VOLUME_EPOCH.load(Ordering::SeqCst) == epoch {
            VOLUME_RAMPING.store(false, Ordering::SeqCst);
        }
    });
}

fn walk_blocking(sink: &str, level: f32) {
    let mut current = sink_volume(sink).unwrap_or(level);
    for _ in 0..64 {
        let difference = level - current;
        if difference.abs() <= 0.005 {
            break;
        }
        let next = current + difference.clamp(-0.02, 0.02);
        if set_sink_volume(sink, next).is_none() {
            break;
        }
        current = next;
        std::thread::sleep(Duration::from_millis(8));
    }
}

// The free functions are the two things the CLI needs when no panel exists.
pub fn output_volume() -> Option<f32> {
    Mixer::default_sink().and_then(|mixer| mixer.level())
}

pub fn set_output_volume(level: f32) {
    if let Some(mixer) = Mixer::default_sink() {
        mixer.set_level(level);
    }
}

pub fn set_output_volume_blocking(level: f32) {
    if let Some(mixer) = Mixer::default_sink() {
        mixer.set_level_now(level);
    }
}

pub fn step_output_volume_blocking(percent: f32) {
    if let Some(mixer) = Mixer::default_sink() {
        mixer.step_now(percent);
    }
}

pub fn output_muted() -> bool {
    Mixer::default_sink()
        .and_then(|mixer| mixer.muted())
        .unwrap_or(false)
}

pub fn set_output_mute(muted: bool) {
    if let Some(mixer) = Mixer::default_sink() {
        let _ = mixer.set_muted(muted);
    }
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

/// The output's own sample rate and channel count, read from the sink's
/// `Sample Specification` (`s32le 2ch 44100Hz`). The equalizer follows it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OutputFormat {
    pub rate: u32,
    pub channels: usize,
}

impl Default for OutputFormat {
    fn default() -> Self {
        Self {
            rate: DEFAULT_RATE,
            channels: DEFAULT_CHANNELS,
        }
    }
}

impl OutputFormat {
    /// `44.1k · 2ch`, the one shape the panel prints for a device.
    pub fn label(&self) -> String {
        let rate = if self.rate % 1_000 == 0 {
            format!("{}k", self.rate / 1_000)
        } else {
            format!("{:.1}k", self.rate as f32 / 1_000.0)
        };
        format!("{rate} · {}ch", self.channels)
    }
}

pub fn device_format_label(name: &str) -> String {
    device_format(name).map(|format| format.label()).unwrap_or_else(|| "—".into())
}

fn parse_sample_spec(spec: &str) -> Option<OutputFormat> {
    let mut rate = None;
    let mut channels = None;
    for token in spec.split_whitespace() {
        if let Some(value) = token.strip_suffix("Hz") {
            rate = value.parse::<u32>().ok();
        } else if let Some(value) = token.strip_suffix("ch") {
            channels = value.parse::<usize>().ok();
        }
    }
    Some(OutputFormat {
        rate: rate.filter(|rate| *rate >= 8_000)?,
        channels: channels.filter(|channels| *channels > 0)?.clamp(1, 8),
    })
}

fn device_format(name: &str) -> Option<OutputFormat> {
    let text = pactl(&["list", "sinks"]).ok()?;
    let mut current = String::new();
    for line in text.lines() {
        let line = line.trim();
        if let Some(value) = line.strip_prefix("Name:") {
            current = value.trim().to_string();
            continue;
        }
        if current == name
            && let Some(spec) = line.strip_prefix("Sample Specification:")
            && let Some(format) = parse_sample_spec(spec)
        {
            return Some(format);
        }
    }
    None
}

fn install_sink(format: OutputFormat) -> Result<(), String> {
    if sinks().iter().any(|name| name == SINK) {
        return Ok(());
    }
    pactl(&[
        "load-module",
        "module-null-sink",
        &format!("sink_name={SINK}"),
        &format!("sink_properties=device.description={DESCRIPTION}"),
        "format=float32le",
        &format!("rate={}", format.rate),
        &format!("channels={}", format.channels),
    ])?;
    for _ in 0..40 {
        if sinks().iter().any(|name| name == SINK) {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    Err("the equalizer sink did not appear".into())
}

/// Sink indexes read from `pactl`, so a stream's `sink` column can be named.
fn sinks_with_index() -> Vec<(u32, String)> {
    pactl(&["list", "short", "sinks"])
        .map(|text| {
            text.lines()
                .filter_map(|line| {
                    let mut fields = line.split_whitespace();
                    Some((fields.next()?.parse().ok()?, fields.next()?.to_string()))
                })
                .collect()
        })
        .unwrap_or_default()
}

/// Playback streams as (stream id, sink index).
fn sink_inputs() -> Vec<(u32, u32)> {
    pactl(&["list", "short", "sink-inputs"])
        .map(|text| {
            text.lines()
                .filter_map(|line| {
                    let mut fields = line.split_whitespace();
                    Some((fields.next()?.parse().ok()?, fields.next()?.parse().ok()?))
                })
                .collect()
        })
        .unwrap_or_default()
}

fn sink_index(name: &str) -> Option<u32> {
    sinks_with_index()
        .into_iter()
        .find(|(_, sink)| sink == name)
        .map(|(index, _)| index)
}

/// Route every playing stream into the equalizer sink, so nothing is heard
/// around it. Run this before the playback child exists: that one stream has to
/// stay on the real device, or the output would be captured again.
fn intercept_streams() {
    let Some(equalizer) = sink_index(SINK) else {
        return;
    };
    let names: BTreeMap<u32, String> = sinks_with_index().into_iter().collect();
    for (id, sink) in sink_inputs() {
        if sink != equalizer && names.contains_key(&sink) {
            let _ = pactl(&["move-sink-input", &id.to_string(), SINK]);
        }
    }
}

/// Give the streams back to the real device before it becomes the default
/// again, so nothing is left playing into a sink that is about to go away.
fn release_streams(target: &str) {
    let Some(equalizer) = sink_index(SINK) else {
        return;
    };
    for (id, sink) in sink_inputs() {
        if sink == equalizer {
            let _ = pactl(&["move-sink-input", &id.to_string(), target]);
        }
    }
}

fn choose_target(remembered: Option<String>) -> Option<String> {
    let live = sinks();
    remembered
        .filter(|name| name != SINK && live.contains(name))
        .or_else(|| default_sink().filter(|name| name != SINK && live.contains(name)))
        .or_else(|| live.iter().find(|name| *name != SINK).cloned())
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
    /// The device's own level before it was set to unity, kept for recovery.
    device_volume: Option<f32>,
    /// The output's own rate and channel count; the pipeline follows them.
    rate: u32,
    channels: usize,
    /// The physical output's level and mute, read and written through one type.
    mixer: Mixer,
    restored: bool,
}

struct Pipeline {
    capture: Child,
    playback: Child,
    stop: Arc<AtomicBool>,
}

fn spawn_pipeline(
    target: &str,
    format: OutputFormat,
    shared: Arc<Mutex<(u64, EqSettings)>>,
    revision: Arc<AtomicU64>,
    frame: Arc<Mutex<Frame>>,
    stop: Arc<AtomicBool>,
    settings: EqSettings,
) -> Result<Pipeline, String> {
    let capture = Command::new("parec")
        .args([
            &format!("--device={SINK}.monitor"),
            "--format=float32le",
            &format!("--rate={}", format.rate),
            &format!("--channels={}", format.channels),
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
            &format!("--rate={}", format.rate),
            &format!("--channels={}", format.channels),
            &format!("--latency-msec={LATENCY_MS}"),
            "--raw",
        ])
        .stdin(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|error| format!("pacat: {error}"))?;

    let mut capture = capture;
    let mut playback = playback;
    let capture_out = capture.stdout.take().ok_or("parec produced no stream")?;
    let playback_in = playback.stdin.take().ok_or("pacat accepted no stream")?;
    let thread_stop = Arc::clone(&stop);
    std::thread::Builder::new()
        .name("oureq-dsp".into())
        .spawn(move || {
            render(
                capture_out,
                playback_in,
                shared,
                revision,
                frame,
                thread_stop,
                settings,
                format,
            );
        })
        .map_err(|error| format!("audio thread: {error}"))?;
    Ok(Pipeline {
        capture,
        playback,
        stop,
    })
}

fn render(
    capture_out: std::process::ChildStdout,
    mut playback_in: std::process::ChildStdin,
    shared: Arc<Mutex<(u64, EqSettings)>>,
    revision: Arc<AtomicU64>,
    frame: Arc<Mutex<Frame>>,
    stop: Arc<AtomicBool>,
    settings: EqSettings,
    format: OutputFormat,
) {
    let channels = format.channels;
    let mut capture_out = BufReader::new(capture_out);
    let mut processor = EqProcessor::new(settings, channels, format.rate as f32);
    let mut analyzer = Analyzer::new(format.rate as f32);
    let mut seen = 0u64;
    let mut bytes = vec![0u8; BLOCK_FRAMES * channels * 4];
    let mut block = vec![0f32; BLOCK_FRAMES * channels];
    let mut mono = vec![0f32; BLOCK_FRAMES];
    let mut published = Instant::now();
    let mut clip_until: Option<Instant> = None;
    let mut hold_until: Option<Instant> = None;
    let mut held = 0.0f32;
    while !stop.load(Ordering::Relaxed) {
        if capture_out.read_exact(&mut bytes).is_err() {
            break;
        }
        for (index, chunk) in bytes.chunks_exact(4).enumerate() {
            block[index] = f32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
        }
        for (frame, slot) in block.chunks_exact(channels).zip(mono.iter_mut()) {
            *slot = frame.iter().sum::<f32>() / channels as f32;
        }
        let current = revision.load(Ordering::Relaxed);
        if current != seen
            && let Ok(settings) = shared.try_lock()
        {
            processor.set_settings(settings.1);
            seen = current;
        } else if seen == 0 {
            seen = current;
        }
        let analysis = processor.settings().analyze;
        if analysis == Analysis::Pre {
            analyzer.push(&mono);
        }
        processor.process_interleaved(&mut block);
        if analysis == Analysis::Post {
            for (frame, slot) in block.chunks_exact(channels).zip(mono.iter_mut()) {
                *slot = frame.iter().sum::<f32>() / channels as f32;
            }
            analyzer.push(&mono);
        }
        let report = processor.take_report();
        for (index, sample) in block.iter().enumerate() {
            bytes[index * 4..index * 4 + 4].copy_from_slice(&sample.to_le_bytes());
        }
        if playback_in.write_all(&bytes).is_err() {
            break;
        }
        let now = Instant::now();
        if report.peak >= 0.999 {
            clip_until = Some(now + CLIP_HOLD);
        }
        if report.peak >= held || hold_until.is_none_or(|until| now > until) {
            held = report.peak;
            hold_until = Some(now + CLIP_HOLD);
        }
        if published.elapsed() >= PUBLISH {
            published = now;
            if let Ok(mut frame) = frame.lock() {
                frame.bands = analyzer.bands().to_vec();
                frame.peaks = analyzer.peaks().to_vec();
                frame.level = report.peak.min(1.2);
                frame.peak_hold = held.min(1.2);
                frame.clipping = clip_until.is_some_and(|until| now < until);
                frame.limiting = report.reduction_db;
            }
        }
    }
    stop.store(true, Ordering::Relaxed);
}

impl AudioEngine {
    pub fn start(settings: EqSettings) -> Result<Self, String> {
        let remembered = load_session().map(|session| session.target);
        let target = choose_target(remembered)
            .ok_or("Connect a speaker, headphones or interface first.")?;
        // The physical device keeps its own level for the whole session. The
        // equalizer sink is a pass-through at unity, so the panel controls the
        // device directly and stop, crash or unplug cannot leave the device at
        // a level the owner did not set.
        let device_volume = sink_volume(&target).ok_or(
            "Could not read the output level, so OurEQ left the output alone.",
        )?;
        let device_muted = sink_mute(&target).unwrap_or(false);
        let format = device_format(&target).unwrap_or(OutputFormat {
            rate: DEFAULT_RATE,
            channels: DEFAULT_CHANNELS,
        });
        install_sink(format)?;
        if set_sink_volume(SINK, 1.0).is_none() {
            abandon_start(&target, device_muted);
            return Err("The equalizer sink did not come up, so the output was left alone.".into());
        }
        let _ = set_sink_mute(SINK, device_muted);
        // The mixer owns the mute; the device is unmuted underneath it, so the
        // panel's unmute is the one that matters.
        let _ = set_sink_mute(&target, false);
        if let Err(error) = pactl(&["set-default-sink", SINK]) {
            abandon_start(&target, device_muted);
            return Err(error);
        }
        // Everything that was already playing moves across, so the equalizer
        // owns the whole output instead of shaping a copy beside it.
        intercept_streams();

        let shared = Arc::new(Mutex::new((1u64, settings.sanitized())));
        let revision = Arc::new(AtomicU64::new(1));
        let frame = Arc::new(Mutex::new(Frame::default()));
        let stop = Arc::new(AtomicBool::new(false));
        let pipeline = match spawn_pipeline(
            &target,
            format,
            Arc::clone(&shared),
            Arc::clone(&revision),
            Arc::clone(&frame),
            Arc::clone(&stop),
            settings,
        ) {
            Ok(pipeline) => pipeline,
            Err(error) => {
                // The sink is already installed and the default already moved:
                // put the machine back before reporting, or a failure would
                // leave it pointing at a sink with nothing behind it.
                restore_output(&target);
                return Err(error);
            }
        };

        save_session(&settings, &target, Some(device_volume));
        remember_target(&target);
        Ok(Self {
            device_volume: Some(device_volume),
            rate: format.rate,
            channels: format.channels,
            mixer: Mixer::named(&target),
            target,
            shared,
            revision,
            frame,
            stop: Arc::clone(&pipeline.stop),
            capture: Some(pipeline.capture),
            playback: Some(pipeline.playback),
            settings: settings.sanitized(),
            restored: false,
        })
    }

    /// Move playback to another output without dropping the equalizer sink:
    /// this is how a profile follows the device the owner picked.
    pub fn switch_target(&mut self, target: &str) -> Result<(), String> {
        if target == self.target {
            return Ok(());
        }
        if !sinks().iter().any(|name| name == target) {
            return Err("That output is not connected.".into());
        }
        // The new device keeps its own level and mute. The equalizer sink stays
        // at unity, and it takes the mute so the panel still owns it.
        let new_device_volume = sink_volume(target);
        let new_device_muted = sink_mute(target).unwrap_or(false);
        let format = device_format(target).unwrap_or(OutputFormat {
            rate: DEFAULT_RATE,
            channels: DEFAULT_CHANNELS,
        });
        self.stop.store(true, Ordering::Relaxed);
        if let Some(mut capture) = self.capture.take() {
            let _ = capture.kill();
            let _ = capture.wait();
        }
        if let Some(mut playback) = self.playback.take() {
            let _ = playback.kill();
            let _ = playback.wait();
        }
        let _ = set_sink_volume(SINK, 1.0);
        let _ = set_sink_mute(SINK, new_device_muted);
        let _ = set_sink_mute(target, false);
        let stop = Arc::new(AtomicBool::new(false));
        let pipeline = match spawn_pipeline(
            target,
            format,
            Arc::clone(&self.shared),
            Arc::clone(&self.revision),
            Arc::clone(&self.frame),
            Arc::clone(&stop),
            self.settings,
        ) {
            Ok(pipeline) => pipeline,
            Err(error) => {
                // The old device is already released: put it back at the mixer
                // level and bring its stream up again, so a failed switch is
                // not a silent machine.
                let previous_format = OutputFormat {
                    rate: self.rate,
                    channels: self.channels,
                };
                let recovery = spawn_pipeline(
                    &self.target,
                    previous_format,
                    Arc::clone(&self.shared),
                    Arc::clone(&self.revision),
                    Arc::clone(&self.frame),
                    Arc::clone(&stop),
                    self.settings,
                );
                match recovery {
                    Ok(pipeline) => {
                        self.stop = stop;
                        self.capture = Some(pipeline.capture);
                        self.playback = Some(pipeline.playback);
                    }
                    Err(_) => restore_output(&self.target),
                }
                return Err(error);
            }
        };
        if let Err(error) = pactl(&["set-default-sink", SINK]) {
            let _ = set_sink_mute(target, new_device_muted);
            return Err(error);
        }
        self.stop = stop;
        self.capture = Some(pipeline.capture);
        self.playback = Some(pipeline.playback);
        self.target = target.to_string();
        self.device_volume = new_device_volume;
        self.rate = format.rate;
        self.channels = format.channels;
        self.mixer = Mixer::named(target);
        remember_target(target);
        save_session(&self.settings, target, new_device_volume);
        Ok(())
    }

    pub fn apply(&mut self, settings: EqSettings) {
        self.update(settings);
        save_session(&self.settings, &self.target, self.device_volume);
    }

    pub fn apply_live(&mut self, settings: EqSettings) {
        self.update(settings);
    }

    fn update(&mut self, settings: EqSettings) {
        let settings = settings.sanitized();
        if settings == self.settings {
            return;
        }
        self.settings = settings;
        if let Ok(mut shared) = self.shared.lock() {
            shared.1 = settings;
        }
        self.revision.fetch_add(1, Ordering::Relaxed);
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

    /// The physical output's own level. The panel controls this directly; the
    /// equalizer sink never attenuates, so quitting or dying cannot change it.
    pub fn volume(&self) -> Option<f32> {
        self.mixer.level()
    }

    pub fn muted(&self) -> Option<bool> {
        self.mixer.muted()
    }

    pub fn rate(&self) -> u32 {
        self.rate
    }

    pub fn channels(&self) -> usize {
        self.channels
    }

    pub fn set_volume(&self, level: f32) {
        self.mixer.set_level(level);
    }

    pub fn set_muted(&self, muted: bool) {
        let _ = self.mixer.set_muted(muted);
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

/// Put a device back exactly where it was found, when a start had to stop
/// half-way. No volume is written: the device was never changed.
fn abandon_start(target: &str, muted: bool) {
    let _ = set_sink_mute(target, muted);
    let _ = pactl(&["set-default-sink", target]);
    unload_sink();
}

pub fn restore_output(target: &str) {
    // The device already holds the level the owner set, so quitting writes no
    // volume at all. Only the mute follows the mixer, so quitting while muted
    // does not unmute into sound.
    let muted = sink_mute(SINK).unwrap_or(false);
    // Streams go back first, then the default, so the system is never pointed
    // at a sink that is about to be unloaded.
    if !target.is_empty() {
        release_streams(target);
        if muted {
            let _ = set_sink_mute(target, true);
        }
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
        if let Some(target) = &target {
            release_streams(target);
            if sink_mute(SINK).unwrap_or(false) {
                let _ = set_sink_mute(target, true);
            }
            let _ = pactl(&["set-default-sink", target]);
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
        .or_else(|| sinks().into_iter().find(|name| name != SINK))
        .or_else(default_sink);
    match target {
        Some(target) => {
            release_streams(&target);
            // Recovery never writes a level: the device kept its own.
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

/// Block the stop signals and clean the output up from a normal thread, because
/// restoring the sink runs `pactl`, which is not signal-safe. A hard kill skips
/// this; the guard process and `--restore` cover that case.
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
    let mut stream =
        UnixStream::connect(&path).map_err(|_| "OurEQ is not running".to_string())?;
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

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> std::path::PathBuf {
        let directory = std::env::temp_dir().join(format!(
            "oureq-audio-{}-{name}",
            std::process::id()
        ));
        std::fs::remove_dir_all(&directory).ok();
        fs::create_dir_all(&directory).unwrap();
        directory
    }

    #[test]
    fn the_device_sample_spec_is_read_in_both_shapes_pactl_writes() {
        assert_eq!(
            parse_sample_spec("s32le 2ch 44100Hz"),
            Some(OutputFormat { rate: 44_100, channels: 2 })
        );
        assert_eq!(
            parse_sample_spec("float32le 6ch 48000Hz"),
            Some(OutputFormat { rate: 48_000, channels: 6 })
        );
        assert_eq!(parse_sample_spec("s32le 1ch 96000Hz").map(|f| f.rate), Some(96_000));
        assert_eq!(parse_sample_spec("garbage"), None);
        assert_eq!(parse_sample_spec("s32le 0ch 44100Hz"), None);
    }

    #[test]
    fn a_profile_round_trips_through_the_profile_file() {
        let directory = scratch("profile");
        let path = directory.join("profiles.json");
        let mut settings = EqSettings::flat();
        settings.bands[2].gain_db = 4.5;
        save_profile_at(&path, "alsa_output.usb-volt", &settings, Some("Warm"));
        let profiles = profiles_at(&path);
        let profile = profiles.get("alsa_output.usb-volt").expect("a profile");
        assert_eq!(profile.settings, settings.sanitized());
        assert_eq!(profile.preset.as_deref(), Some("Warm"));
        assert!(!profiles.contains_key("alsa_output.speakers"));
        std::fs::remove_dir_all(&directory).ok();
    }

    #[test]
    fn each_output_keeps_its_own_shape() {
        let directory = scratch("outputs");
        let path = directory.join("profiles.json");
        let mut volt = EqSettings::flat();
        volt.bands[0].gain_db = 5.0;
        let mut speakers = EqSettings::flat();
        speakers.bands[0].gain_db = -2.0;
        save_profile_at(&path, "volt", &volt, None);
        save_profile_at(&path, "speakers", &speakers, None);
        let profiles = profiles_at(&path);
        assert_eq!(profiles["volt"].settings.bands[0].gain_db, 5.0);
        assert_eq!(profiles["speakers"].settings.bands[0].gain_db, -2.0);
        std::fs::remove_dir_all(&directory).ok();
    }

    #[test]
    fn the_private_sink_is_never_saved_as_the_target() {
        let directory = scratch("sink");
        let path = directory.join("profiles.json");
        save_profile_at(&path, SINK, &EqSettings::flat(), None);
        assert!(profiles_at(&path).is_empty());
        std::fs::remove_dir_all(&directory).ok();
    }
}
