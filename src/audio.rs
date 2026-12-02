//! The audio side of OurEQ.
//!
//! The private sink and its monitor form a single wet path to the system
//! output. Excluded sources go straight to that same output. Neither route
//! owns a hardware gain; the device is the one master.
//!
//! Folding the panel does not touch any of this: the thread and the children
//! keep running, so the shape stays in the signal while the panel is up.

use crate::dsp::{Analysis, Analyzer, BAND_BINS, EqProcessor, EqSettings, FLOOR_DB};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{BufReader, Read, Write};
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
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
const MONITOR: &str = "ouros_eq.monitor";
const CAPTURE_NODE: &str = "ouros_eq.capture";
const PLAYBACK_NODE: &str = "ouros_eq.output";
pub(crate) const SPOTIFY_SINK: &str = "ouros_eq.spotify";
const SPOTIFY_MONITOR: &str = "ouros_eq.spotify.monitor";
const SPOTIFY_CAPTURE: &str = "ouros_eq.spotify.capture";
pub(crate) const SPOTIFY_OUTPUT: &str = "ouros_eq.spotify.output";

#[derive(Clone, Copy)]
struct Route {
    sink: &'static str,
    monitor: &'static str,
    capture: &'static str,
    playback: &'static str,
}

const MIX: Route = Route { sink: SINK, monitor: MONITOR, capture: CAPTURE_NODE, playback: PLAYBACK_NODE };
const MUSIC: Route = Route {
    sink: SPOTIFY_SINK, monitor: SPOTIFY_MONITOR, capture: SPOTIFY_CAPTURE, playback: SPOTIFY_OUTPUT,
};
const APP_ID: &str = "md.ouros.oureq";
const CAPTURE_LATENCY_MS: u32 = 8;
const PLAYBACK_LATENCY_MS: u32 = 12;
const BLOCK_MS: usize = 4;
// Independent of block size: normal scheduler jitter is not a dropout.
const STALL_BUDGET: Duration = Duration::from_millis(40);
/// The UI reads a fresh analyzer and meter frame at about 60 Hz; without this
/// the panel would draw the same spectrum twice or three times.
const PUBLISH: Duration = Duration::from_millis(12);
const CLIP_HOLD: Duration = Duration::from_millis(1200);

pub const COMPACT_BANDS: usize = BAND_BINS;
const SPECTRUM_FRESH: Duration = Duration::from_millis(120);
const SIGNAL_GRACE: Duration = Duration::from_millis(75);
// -60 dBFS is also the bottom of the full editor's visible scale.
const SIGNAL_THRESHOLD: f32 = 0.001;

#[derive(Clone, Debug)]
pub struct Frame {
    pub bands: Vec<f32>,
    pub peaks: Vec<f32>,
    /// First stereo pair (mono duplicates L/R); calibrated dBFS RMS.
    pub left: [f32; BAND_BINS],
    pub right: [f32; BAND_BINS],
    pub mid: [f32; BAND_BINS],
    pub side: [f32; BAND_BINS],
    /// Recent sample correlation; absent when either channel is near silence.
    pub correlation: Option<f32>,
    pub level: f32,
    pub peak_hold: f32,
    pub clipping: bool,
    pub limiting: f32,
    spectrum_at: Option<Instant>,
    signal_at: Option<Instant>,
}

impl Frame {
    /// Reuse the UI frame's existing storage on every publication.
    fn update_spectrum(&mut self, analyzer: &Analyzer) {
        self.bands.copy_from_slice(analyzer.bands());
        self.peaks.copy_from_slice(analyzer.peaks());
        self.left.copy_from_slice(analyzer.left());
        self.right.copy_from_slice(analyzer.right());
        self.mid.copy_from_slice(analyzer.mid());
        self.side.copy_from_slice(analyzer.side());
        self.correlation = analyzer.correlation();
    }
}

impl Default for Frame {
    fn default() -> Self {
        Self {
            bands: vec![FLOOR_DB; BAND_BINS],
            peaks: vec![FLOOR_DB; BAND_BINS],
            left: [FLOOR_DB; BAND_BINS],
            right: [FLOOR_DB; BAND_BINS],
            mid: [FLOOR_DB; BAND_BINS],
            side: [FLOOR_DB; BAND_BINS],
            correlation: None,
            level: 0.0,
            peak_hold: 0.0,
            clipping: false,
            limiting: 0.0,
            spectrum_at: None,
            signal_at: None,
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

/// The small status line the bar item reads; written by the controller.
pub fn read_state() -> String {
    match fs::read_to_string(runtime_directory().join("oureq.state")) {
        Ok(text) if !text.trim().is_empty() => text,
        _ => "{}".to_string(),
    }
}

pub fn runtime_directory() -> PathBuf {
    std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/tmp"))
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
        .env("LC_ALL", "C")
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
    sinks_with_index().unwrap_or_default().into_keys().collect()
}

fn default_sink() -> Option<String> {
    pactl(&["get-default-sink"])
        .ok()
        .map(|output| output.trim().to_string())
        .filter(|name| !name.is_empty())
}

/// Read a percentage out of `pactl get-sink-volume`:
/// `Volume: front-left: 45875 /  70% / -9.29 dB, ...`.
fn parse_percent(text: &str) -> Option<u32> {
    let (head, _) = text.split_once('%')?;
    head.rsplit(|character: char| character.is_whitespace() || character == '/')
        .find(|token| !token.is_empty())?.parse().ok()
}

fn sink_volume(name: &str) -> Option<f32> {
    Some(sink_percent(name)?.min(100) as f32 / 100.0)
}

fn sink_percent(name: &str) -> Option<u32> {
    parse_percent(&pactl(&["get-sink-volume", name]).ok()?)
}

fn set_sink_volume(name: &str, percent: u32) -> Option<()> {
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
/// The engine and panel address the physical output. The private equalizer
/// sink is routing only; it must never become a second volume authority.
#[derive(Clone, Debug)]
pub struct Mixer {
    sink: String,
}

impl Mixer {
    pub fn named(sink: impl Into<String>) -> Self {
        Self { sink: sink.into() }
    }

    pub fn default_sink() -> Option<Self> {
        let sink = default_sink()?;
        let live = sinks();
        physical_output(&sink).then_some(sink)
            .filter(|name| live.contains(name))
            .or_else(|| load_session().map(|session| session.target)
                .filter(|name| physical_output(name) && live.contains(name)))
            .or_else(|| live.into_iter().find(|name| physical_output(name)))
            .map(Self::named)
    }

    pub fn muted(&self) -> Option<bool> {
        if !mixing_available() {
            return None;
        }
        sink_mute(&self.sink)
    }

    /// The same walk, synchronously, for a one-shot command whose process ends
    /// as soon as it returns.
    pub fn set_level_now(&self, level: f32) -> Result<(), String> {
        let current = self.read_percent()?;
        walk_blocking(&self.sink, current, (level.clamp(0.0, 1.0) * 100.0).round() as u8)
    }

    pub fn step_now(&self, percent: f32) -> Result<u8, String> {
        let current = self.read_percent()?;
        let target = (current.min(100) as f32 + percent).clamp(0.0, 100.0).round() as u8;
        walk_blocking(&self.sink, current, target)?;
        Ok(target)
    }

    pub fn read_percent(&self) -> Result<u32, String> {
        mixing_available().then(|| sink_percent(&self.sink)).flatten()
            .ok_or_else(|| "Could not read the output level.".into())
    }

    pub fn set_muted(&self, muted: bool) -> Option<()> {
        if !mixing_available() {
            return None;
        }
        set_sink_mute(&self.sink, muted)
    }

    pub fn toggle_mute(&self) -> Result<bool, String> {
        let muted = self.muted().ok_or("Could not read the output mute.")?;
        self.set_muted(!muted).ok_or("Could not change the output mute.")?;
        Ok(!muted)
    }
}

/// The controller advances the one master-volume walk. Keeping ticks on its
/// thread prevents writes to the old sink after routing has changed.
pub const VOLUME_TICK: Duration = Duration::from_millis(8);

pub struct VolumeRamp {
    current: u32,
    pub target: u8,
}

impl VolumeRamp {
    pub fn new(current: u32, target: u8) -> Self {
        Self { current, target }
    }

    pub fn tick(&mut self, mixer: &Mixer) -> Result<bool, String> {
        let next = next_volume(self.current, self.target);
        if next != self.current {
            set_sink_volume(&mixer.sink, next).ok_or("Could not change the output level.")?;
            self.current = next;
        }
        Ok(next == u32::from(self.target))
    }
}

fn next_volume(current: u32, target: u8) -> u32 {
    u32::from(target).clamp(current.saturating_sub(2), current.saturating_add(2))
}

fn walk_blocking(sink: &str, mut current: u32, target: u8) -> Result<(), String> {
    while current != u32::from(target) {
        current = next_volume(current, target);
        set_sink_volume(sink, current).ok_or("Could not change the output level.")?;
        std::thread::sleep(VOLUME_TICK);
    }
    Ok(())
}


pub fn set_output_volume_blocking(level: f32) -> Result<(), String> {
    Mixer::default_sink().ok_or("No physical output is available.")?.set_level_now(level)
}

pub fn step_output_volume_blocking(percent: f32) -> Result<u8, String> {
    Mixer::default_sink().ok_or("No physical output is available.")?.step_now(percent)
}

fn unload_sink(sink: &str) {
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
                .split_whitespace().any(|arg| arg.strip_prefix("sink_name=") == Some(sink))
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

#[derive(Clone, PartialEq)]
pub struct Device {
    pub name: String,
    pub label: String,
    pub format: String,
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

fn install_sink(route: Route, format: OutputFormat) -> Result<(), String> {
    if sinks_with_index()?.contains_key(route.sink) {
        return Ok(());
    }
    pactl(&[
        "load-module",
        "module-null-sink",
        &format!("sink_name={}", route.sink),
        &format!("sink_properties=device.description={}", if route.sink == SINK { DESCRIPTION } else { "OurEQ-Spotify" }),
        "format=float32le",
        &format!("rate={}", format.rate),
        &format!("channels={}", format.channels),
    ])?;
    for _ in 0..40 {
        if sinks_with_index()?.contains_key(route.sink) {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    Err("the equalizer sink did not appear".into())
}

fn sinks_with_index() -> Result<BTreeMap<String, u32>, String> {
    short_devices("sinks")
}

fn short_devices(kind: &str) -> Result<BTreeMap<String, u32>, String> {
    Ok(pactl(&["list", "short", kind])?
        .lines()
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            let id = fields.next()?.parse().ok()?;
            Some((fields.next()?.to_owned(), id))
        })
        .collect())
}

fn physical_output(name: &str) -> bool {
    !name.is_empty()
        && !matches!(name, SINK | "auto_null")
        && !name.starts_with("ouros_eq.")
        && !name.starts_with("effect_output.")
        // On Asahi the public convolver sink is the master, not the codec
        // node it drives. Never open a route around speaker protection.
        && !name.ends_with(".RawSpeakers")
}

#[derive(Deserialize)]
struct Stream {
    index: u32,
    sink: Option<u32>,
    source: Option<u32>,
    #[serde(default)]
    properties: BTreeMap<String, String>,
}

impl Stream {
    fn read(kind: &str) -> Result<Vec<Self>, String> {
        serde_json::from_str(&pactl(&["--format=json", "list", kind])?)
            .map_err(|error| format!("Could not read the audio server's {kind}: {error}"))
    }

    fn prop(&self, key: &str) -> Option<&str> {
        self.properties.get(key).map(String::as_str).filter(|value| !value.is_empty())
    }

    fn at(&self, endpoint: Option<u32>, expected: u32) -> Link {
        match endpoint {
            None | Some(u32::MAX) => Link::Pending,
            Some(actual) if actual == expected => Link::Ready,
            Some(_) => Link::Wrong,
        }
    }

    fn display_name(&self) -> Option<&str> {
        self.prop("application.name")
            .or_else(|| self.prop("application.id"))
            .or_else(|| self.prop("application.process.binary"))
    }

    fn app_key(&self) -> Option<String> {
        let node = self.prop("node.name").unwrap_or_default();
        if self.prop("application.id") == Some(APP_ID)
            || node.starts_with("ouros_eq.")
            || node.starts_with("effect_output.")
            || self.prop("media.class").is_some_and(|class| class != "Stream/Output/Audio")
            || self.prop("media.role").is_some_and(|role| {
                matches!(role.to_ascii_lowercase().as_str(), "filter" | "loopback")
            })
            || ["node.passive", "node.virtual", "stream.capture.sink", "stream.monitor"]
                .into_iter().any(|key| matches!(self.prop(key), Some("true" | "1")))
            || self.prop("node.link-group").is_some_and(|group| group.starts_with("filter-chain-"))
        {
            return None;
        }

        let name = self.display_name()?.to_lowercase();
        if let Some(id) = self.prop("application.id") {
            Some(format!("id:{}", id.to_lowercase()))
        } else if let Some(binary) = self.prop("application.process.binary") {
            // Browser tabs and Wine programs can share one executable.
            Some(format!("binary:{binary}:{name}"))
        } else {
            Some(format!("name:{name}"))
        }
    }

    fn serial(&self) -> u64 {
        self.prop("object.serial")
            .and_then(|serial| serial.parse().ok())
            .unwrap_or(u64::from(self.index))
    }

    fn move_to(&self, name: &str, index: u32) -> Result<(), String> {
        if self.sink == Some(index) {
            return Ok(());
        }
        pactl(&["move-sink-input", &self.index.to_string(), name]).map(|_| ())
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Link {
    Pending,
    Ready,
    Wrong,
}

#[derive(Serialize)]
pub struct Source {
    id: u64,
    name: String,
    excluded: bool,
}

fn exclusions_path() -> PathBuf {
    data_directory().join("excluded-sources.json")
}

fn save_exclusions(exclusions: &BTreeSet<String>) -> Result<(), String> {
    let path = exclusions_path();
    let temporary = path.with_extension("json.tmp");
    let text = serde_json::to_vec(exclusions).map_err(|error| error.to_string())?;
    fs::create_dir_all(data_directory())
        .and_then(|()| fs::write(&temporary, text))
        .and_then(|()| fs::rename(&temporary, path))
        .map_err(|error| format!("Could not save the source preference: {error}"))
}

pub struct AudioEngine {
    target: String,
    output: Option<String>,
    shared: Arc<Mutex<(u64, EqSettings)>>,
    revision: Arc<AtomicU64>,
    frame: Arc<Mutex<Frame>>,
    music_frame: Arc<Mutex<Frame>>,
    pipeline: Option<Pipeline>,
    music: Option<Pipeline>,
    spotify_serial: Option<u64>,
    exclusions: BTreeSet<String>,
    sources: Vec<Source>,
    settings: EqSettings,
    /// The device's own starting level, kept for the session record only.
    device_volume: Option<f32>,
    /// The output's own rate and channel count; the pipeline follows them.
    rate: u32,
    channels: usize,
    owns_route: bool,
    selected_profile: Option<Profile>,
    route_revision: u64,
}

struct Pipeline {
    route: Route,
    capture: Child,
    playback: Child,
    pcm: Option<(UnixStream, UnixStream)>,
    stop: Arc<AtomicBool>,
    renderer: Option<std::thread::JoinHandle<()>>,
    monitor: u32,
    output: u32,
}

impl Pipeline {
    fn linked(streams: &[Stream], node: &str, expected: u32, capture: bool) -> Link {
        streams.iter()
            .find(|stream| stream.prop("node.name") == Some(node)
                && stream.prop("application.id") == Some(APP_ID))
            .map_or(Link::Pending, |stream| {
                stream.at(if capture { stream.source } else { stream.sink }, expected)
            })
    }

    fn links(&self, inputs: &[Stream]) -> Result<(Link, Link), String> {
        let captures = Stream::read("source-outputs")?;
        Ok((
            Self::linked(&captures, self.route.capture, self.monitor, true),
            Self::linked(inputs, self.route.playback, self.output, false),
        ))
    }
}

impl Drop for Pipeline {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        let _ = self.playback.kill();
        let _ = self.capture.kill();
        let _ = self.playback.wait();
        let _ = self.capture.wait();
        if let Some(renderer) = self.renderer.take() {
            let _ = renderer.join();
        }
    }
}

fn audio_child(binary: &str, node: &str, device: &str, format: OutputFormat) -> Command {
    let mut command = Command::new(binary);
    let latency = if binary == "parec" { CAPTURE_LATENCY_MS } else { PLAYBACK_LATENCY_MS };
    command.args([
        &format!("--property=node.name={node}"),
        &format!("--property=application.id={APP_ID}"),
        "--property=application.name=OurEQ",
        "--property=node.dont-reconnect=true",
        "--property=node.dont-move=true",
        "--property=node.dont-fallback=true",
        "--property=state.restore-target=false",
        "--property=state.restore-props=false",
        "--volume=65536",
        &format!("--device={device}"),
        "--format=float32le",
        &format!("--rate={}", format.rate),
        &format!("--channels={}", format.channels),
        &format!("--latency-msec={latency}"),
        "--raw",
    ]).stderr(Stdio::null());
    let owner = std::process::id() as libc::pid_t;
    // Do not leave a capture or playback client around after a hard kill.
    // Check the owner after registering, to cover a death during fork/exec.
    unsafe {
        command.pre_exec(move || {
            if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            if libc::getppid() != owner {
                return Err(std::io::Error::from_raw_os_error(libc::ESRCH));
            }
            Ok(())
        });
    }
    command
}

fn block_frames(format: OutputFormat) -> usize {
    format.rate as usize * BLOCK_MS / 1000
}

fn pcm_handoff(format: OutputFormat) -> std::io::Result<(UnixStream, UnixStream)> {
    let (send, receive) = UnixStream::pair()?;
    // Bound the userspace bridge by audio time. A single Asahi pipe page
    // alone can queue over 40 ms of 48 kHz stereo PCM.
    let bytes = (block_frames(format) * format.channels * size_of::<f32>()) as libc::c_int;
    // SAFETY: send is live and bytes is an initialized socket option.
    if unsafe { libc::setsockopt(send.as_raw_fd(), libc::SOL_SOCKET, libc::SO_SNDBUF,
        (&bytes as *const libc::c_int).cast(), size_of::<libc::c_int>() as libc::socklen_t) } < 0
    {
        return Err(std::io::Error::last_os_error());
    }
    Ok((send, receive))
}

fn spawn_pipeline(route: Route, target: &str, output: u32, format: OutputFormat) -> Result<Pipeline, String> {
    let monitor = *short_devices("sources")?.get(route.monitor)
        .ok_or("The OurEQ capture monitor did not appear.")?;
    let (capture_send, capture_recv) = pcm_handoff(format)
        .map_err(|error| format!("capture buffer: {error}"))?;
    let (playback_send, playback_recv) = pcm_handoff(format)
        .map_err(|error| format!("playback buffer: {error}"))?;
    let mut capture = audio_child("parec", route.capture, route.monitor, format)
        .stdout(Stdio::from(OwnedFd::from(capture_send)))
        .spawn()
        .map_err(|error| format!("start OurEQ capture: {error}"))?;
    let playback = match audio_child("pacat", route.playback, target, format)
        .arg("--playback")
        .stdin(Stdio::from(OwnedFd::from(playback_recv)))
        .spawn()
    {
        Ok(playback) => playback,
        Err(error) => {
            let _ = capture.kill();
            let _ = capture.wait();
            return Err(format!("start OurEQ playback: {error}"));
        }
    };
    let mut pipeline = Pipeline {
        route,
        capture,
        playback,
        pcm: Some((capture_recv, playback_send)),
        stop: Arc::new(AtomicBool::new(false)),
        renderer: None,
        monitor,
        output,
    };
    // Never let a single sample through until the Pulse links (not merely
    // the requested devices) have been observed at both ends.
    let deadline = Instant::now() + Duration::from_secs(1);
    loop {
        match pipeline.links(&Stream::read("sink-inputs")?)? {
            (Link::Ready, Link::Ready) => return Ok(pipeline),
            (Link::Wrong, _) | (_, Link::Wrong) => {
                return Err("OurEQ refused an unexpected audio link.".into());
            }
            _ if pipeline.capture.try_wait().ok().flatten().is_some()
                || pipeline.playback.try_wait().ok().flatten().is_some()
                || Instant::now() >= deadline =>
            {
                return Err("OurEQ could not link both audio endpoints.".into());
            }
            _ => std::thread::sleep(Duration::from_millis(25)),
        }
    }
}

impl Pipeline {
    fn render_with(&mut self, engine: &AudioEngine, format: OutputFormat) -> Result<(), String> {
        let (capture, playback) = self.pcm.take().expect("connected audio streams");
        let shared = Arc::clone(&engine.shared);
        let revision = Arc::clone(&engine.revision);
        let music = self.route.sink == SPOTIFY_SINK;
        let frame = Arc::clone(if music { &engine.music_frame } else { &engine.frame });
        let stop = Arc::clone(&self.stop);
        let settings = engine.settings;
        self.renderer = Some(std::thread::Builder::new().name("oureq-dsp".into())
            .spawn(move || render(capture, playback, shared, revision, frame, stop, settings, format, music))
            .map_err(|error| format!("audio thread: {error}"))?);
        Ok(())
    }
}


// Discard only whole PCM blocks already available. Waiting for future blocks
// in a catch-up loop would just extend the interruption.
fn discard_capture_backlog<R: Read + AsRawFd>(
    input: &mut BufReader<R>,
    block: &mut [u8],
) -> std::io::Result<()> {
    let mut queued: libc::c_int = 0;
    // SAFETY: FIONREAD writes one c_int; input owns the pipe read end.
    if unsafe { libc::ioctl(input.get_ref().as_raw_fd(), libc::FIONREAD, &mut queued) } == 0 {
        let blocks = (input.buffer().len() + queued.max(0) as usize) / block.len();
        for _ in 0..blocks {
            input.read_exact(block)?;
        }
    }
    Ok(())
}

fn fade_recovery(block: &mut [f32], channels: usize, frames: usize, remaining: &mut usize) {
    let block = if *remaining == frames {
        let Some(first) = block.chunks_exact(channels)
            .position(|frame| frame.iter().any(|sample| *sample != 0.0)) else { return };
        &mut block[first * channels..]
    } else {
        block
    };
    let extent = (*remaining).min(block.len() / channels);
    let start = frames - *remaining;
    for (index, frame) in block.chunks_exact_mut(channels).take(extent).enumerate() {
        let gain = (start + index) as f32 / frames as f32;
        frame.iter_mut().for_each(|sample| *sample *= gain);
    }
    *remaining -= extent;
}

// Allow one short zero block from the receiver to be skipped at startup.
// Retain the remaining delay after the splice rather than adding a new gap.
struct ResumeBuffer {
    queue: std::collections::VecDeque<f32>,
    overlap: std::collections::VecDeque<f32>,
    channels: usize,
    frames_per_ms: usize,
    lookahead: usize,
    hold: usize,
    window: usize,
    quiet: usize,
    flatline: usize,
    longest_flatline: usize,
    startup_signal: usize,
}

impl ResumeBuffer {
    fn new(format: OutputFormat) -> Self {
        let frames_per_ms = format.rate as usize / 1000;
        let channels = format.channels;
        let lookahead = frames_per_ms * channels * 68;
        Self {
            queue: std::collections::VecDeque::with_capacity(lookahead + channels),
            overlap: std::collections::VecDeque::with_capacity(frames_per_ms * channels * 2),
            channels, frames_per_ms, lookahead, hold: 0, window: 0, quiet: 0,
            flatline: 0, longest_flatline: 0, startup_signal: 0,
        }
    }

    fn resume(&mut self) {
        self.hold = self.lookahead;
        self.window = self.frames_per_ms * 1000;
        self.clear_gap();
        self.startup_signal = 0;
        self.overlap.clear();
    }

    fn clear_gap(&mut self) {
        self.quiet = 0;
        self.flatline = 0;
        self.longest_flatline = 0;
    }

    fn discard(&mut self) {
        self.queue.clear();
        self.overlap.clear();
        self.clear_gap();
        self.hold = if self.window != 0 { self.lookahead } else { 0 };
    }

    fn apply(&mut self, block: &mut [f32]) {
        if self.hold == 0 && self.window == 0 && self.queue.is_empty() { return; }
        for frame in block.chunks_exact_mut(self.channels) {
            if self.window != 0 {
                let peak = frame.iter().fold(0.0_f32, |peak, sample| peak.max(sample.abs()));
                if peak > 0.0006 {
                    let count = self.quiet * self.channels;
                    let overlap = self.frames_per_ms * self.channels * 2;
                    if self.startup_signal < self.frames_per_ms * 4 {
                        self.startup_signal += 1;
                        if self.startup_signal == self.frames_per_ms * 4 {
                            self.window = self.frames_per_ms * 350;
                        }
                    }
                    // Include faint resampler tails only around a true
                    // flatline. A naturally quiet passage has no such core.
                    if self.longest_flatline >= 16 * self.frames_per_ms
                        && self.quiet <= 62 * self.frames_per_ms
                        && self.queue.len() >= count + overlap
                    {
                        self.queue.truncate(self.queue.len() - count);
                        self.overlap.extend(self.queue.drain(self.queue.len() - overlap..));
                        self.hold -= count + overlap;
                        self.window = 0;
                    }
                    self.clear_gap();
                } else if self.startup_signal >= self.frames_per_ms * 4 {
                    self.quiet += 1;
                    if peak <= 0.000_01 {
                        self.flatline += 1;
                        self.longest_flatline = self.longest_flatline.max(self.flatline);
                    } else {
                        self.flatline = 0;
                    }
                }
                self.window = self.window.saturating_sub(1);
            }
            if self.overlap.is_empty() {
                self.queue.extend(frame.iter().copied());
            } else {
                let gain = 1.0 - self.overlap.len() as f32 / (2 * self.frames_per_ms * self.channels) as f32;
                self.queue.extend(frame.iter().map(|sample| {
                    self.overlap.pop_front().unwrap() * (1.0 - gain) + sample * gain
                }));
            }
            if self.queue.len() > self.hold {
                for sample in frame { *sample = self.queue.pop_front().unwrap(); }
            } else {
                frame.fill(0.0);
            }
        }
    }
}

/// Unlike a transport notification, silence and the first returning sample
/// are on the same clock. Do not spend the ramp while the receiver is silent.
struct MusicAttack {
    silence: usize,
    quiet_frames: usize,
    attack_frames: usize,
    remaining: usize,
}

impl MusicAttack {
    fn new(rate: u32) -> Self {
        Self {
            silence: 0,
            quiet_frames: rate as usize * 60 / 1000,
            attack_frames: rate as usize * 12 / 1000,
            remaining: 0,
        }
    }

    fn apply(&mut self, block: &mut [f32], channels: usize) {
        for frame in block.chunks_exact_mut(channels) {
            if frame.iter().all(|sample| sample.abs() <= 0.000_01) {
                self.silence = (self.silence + 1).min(self.quiet_frames);
            } else {
                if self.silence == self.quiet_frames {
                    self.remaining = self.attack_frames;
                }
                self.silence = 0;
            }
            if self.remaining != 0 {
                let step = 1.0 - self.remaining as f32 / self.attack_frames as f32;
                let gain = step * step * (3.0 - 2.0 * step);
                frame.iter_mut().for_each(|sample| *sample *= gain);
                self.remaining -= 1;
            }
        }
    }
}

fn refresh_settings(
    processor: &mut EqProcessor,
    shared: &Mutex<(u64, EqSettings)>,
    revision: &AtomicU64,
    seen: &mut u64,
) {
    let current = revision.load(Ordering::Relaxed);
    if current != *seen && let Ok(settings) = shared.try_lock() {
        processor.set_settings(settings.1);
        *seen = current;
    }
}

fn render(
    capture_out: UnixStream,
    mut playback_in: UnixStream,
    shared: Arc<Mutex<(u64, EqSettings)>>,
    revision: Arc<AtomicU64>,
    frame: Arc<Mutex<Frame>>,
    stop: Arc<AtomicBool>,
    settings: EqSettings,
    format: OutputFormat,
    music: bool,
) {
    let channels = format.channels;
    let mut capture_out = BufReader::new(capture_out);
    let mut processor = EqProcessor::new(settings, channels, format.rate as f32);
    let mut analyzer = Analyzer::with_channels(format.rate as f32, channels);
    let mut seen = 0u64;
    // Keep both DSP cadence and the stall threshold in milliseconds. At
    // 192 kHz a fixed 480-frame block made an ordinary capture burst look late.
    let block_frames = block_frames(format);
    let mut bytes = vec![0u8; block_frames * channels * 4];
    let mut block = vec![0f32; block_frames * channels];
    let mut published = Instant::now();
    let mut clip_until: Option<Instant> = None;
    let mut signal_at = None;
    let mut hold_until: Option<Instant> = None;
    let mut held = 0.0f32;
    let recovery_frames = (format.rate as usize * 3) / 1000;
    let mut last_capture = None;
    let mut fade_remaining = recovery_frames;
    let mut music_attack = music.then(|| MusicAttack::new(format.rate));
    let mut resume = music.then(|| ResumeBuffer::new(format));
    let mut resume_epoch = crate::spotify_gate::resume_epoch();
    while !stop.load(Ordering::Relaxed) {
        if capture_out.read_exact(&mut bytes).is_err() {
            break;
        }
        let captured_at = Instant::now();
        if last_capture.replace(captured_at).is_some_and(|last| captured_at - last > STALL_BUDGET) {
            if discard_capture_backlog(&mut capture_out, &mut bytes).is_err() {
                break;
            }
            // The sink supplies silence while underrunning. Do not restart it
            // with a burst of old samples held in the capture bridge.
            bytes.fill(0);
            if playback_in.write_all(&bytes).is_err() { break; }
            processor.reset_signal();
            if let Some(resume) = &mut resume { resume.discard(); }
            fade_remaining = recovery_frames;
            continue;
        }
        for (index, chunk) in bytes.chunks_exact(4).enumerate() {
            block[index] = f32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
        }
        if let Some(resume) = &mut resume {
            let epoch = crate::spotify_gate::resume_epoch();
            if epoch != resume_epoch {
                resume_epoch = epoch;
                resume.resume();
            }
            resume.apply(&mut block);
        }
        refresh_settings(&mut processor, &shared, &revision, &mut seen);
        let analysis = processor.settings().analyze;
        let input_active = analysis == Analysis::Pre
            && block.iter().any(|sample| sample.abs() >= SIGNAL_THRESHOLD);
        if analysis == Analysis::Pre {
            analyzer.push(&block);
        }
        processor.process_interleaved(&mut block);
        if analysis == Analysis::Post {
            analyzer.push(&block);
        }
        if captured_at.elapsed() > STALL_BUDGET {
            bytes.fill(0);
            if playback_in.write_all(&bytes).is_err() { break; }
            processor.reset_signal();
            if let Some(resume) = &mut resume { resume.discard(); }
            fade_remaining = recovery_frames;
            continue;
        }
        // Leading silence during link setup must not consume the fade. Start
        // the first non-silent block at zero on a new or recovered route.
        if fade_remaining != 0 {
            fade_recovery(&mut block, channels, recovery_frames, &mut fade_remaining);
        }
        if let Some(attack) = &mut music_attack {
            attack.apply(&mut block, channels);
        }
        let report = processor.take_report();
        for (index, sample) in block.iter().enumerate() {
            bytes[index * 4..index * 4 + 4].copy_from_slice(&sample.to_le_bytes());
        }
        if playback_in.write_all(&bytes).is_err() {
            break;
        }
        let now = Instant::now();
        if input_active || (analysis == Analysis::Post && report.peak >= SIGNAL_THRESHOLD) {
            signal_at = Some(now);
        }
        if report.peak >= 0.999 {
            clip_until = Some(now + CLIP_HOLD);
        }
        if report.peak >= held || hold_until.is_none_or(|until| now > until) {
            held = report.peak;
            hold_until = Some(now + CLIP_HOLD);
        }
        if published.elapsed() >= PUBLISH {
            published = now;
            if let Ok(mut frame) = frame.try_lock() {
                frame.update_spectrum(&analyzer);
                frame.spectrum_at = Some(now);
                frame.signal_at = signal_at;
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
    pub fn start(settings: EqSettings) -> Self {
        let exclusions = fs::read(exclusions_path()).ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default();
        let settings = settings.sanitized();
        let mut engine = Self {
            target: String::new(),
            output: None,
            shared: Arc::new(Mutex::new((1, settings))),
            revision: Arc::new(AtomicU64::new(1)),
            frame: Arc::new(Mutex::new(Frame::default())),
            music_frame: Arc::new(Mutex::new(Frame::default())),
            pipeline: None,
            music: None,
            spotify_serial: None,
            exclusions,
            sources: Vec::new(),
            settings,
            device_volume: None,
            rate: DEFAULT_RATE,
            channels: DEFAULT_CHANNELS,
            owns_route: false,
            selected_profile: None,
            route_revision: 0,
        };
        if let Err(error) = engine.reconcile() {
            eprintln!("oureq: {error}");
        }
        engine
    }

    fn engage(&mut self, target: &str, index: u32) -> Result<(), String> {
        let volume = sink_volume(target).ok_or(
            "Could not read the output level, so OurEQ left the output alone.",
        )?;
        let format = device_format(target).unwrap_or_default();
        let mut migrate_session = false;
        let profile = (self.target != target).then(|| {
            let saved = profile_for(target);
            let session = self.target.is_empty().then(load_session).flatten()
                .filter(|session| session.target == target);
            let mut settings = session.as_ref().map(|session| session.settings)
                .or_else(|| saved.as_ref().map(|profile| profile.settings))
                .unwrap_or_default().sanitized();
            // Older editors wrote manual changes only to the session.
            migrate_session = session.is_some()
                && saved.as_ref().is_none_or(|profile| profile.settings != settings);
            let preset = saved.filter(|profile| profile.settings == settings)
                .and_then(|profile| profile.preset);
            if self.target.is_empty() { settings.bypass = false; }
            Profile { settings, preset }
        });
        let previous_settings = self.settings;
        // Acquire the private sink only after the master is known. If setup
        // fails, drop our children before unloading that sink.
        self.owns_route = true;
        let result = (|| {
            install_sink(MIX, format)?;
            // The routing sink must not multiply the selected output's master
            // level by a stale, restored software gain. Do not touch app gains.
            let private_level = sink_percent(SINK)
                .ok_or("Could not read the private audio path's level.")?;
            if private_level != 100 {
                set_sink_volume(SINK, 100)
                    .ok_or("Could not restore unity gain on the private audio path.")?;
            }
            let mut pipeline = spawn_pipeline(MIX, target, index, format)?;
            // Journal the physical destination outside the settings directory
            // before committing the default, for the lock-holding watchdog.
            fs::write(runtime_directory().join("oureq.output"), target)
                .map_err(|error| format!("Could not record the physical output: {error}"))?;
            pactl(&["set-default-sink", SINK])?;
            if pipeline.links(&Stream::read("sink-inputs")?)? != (Link::Ready, Link::Ready) {
                return Err("OurEQ refused an unexpected audio link after changing the default.".into());
            }
            if let Some(profile) = &profile {
                self.update(profile.settings);
            }
            pipeline.render_with(self, format)?;
            self.pipeline = Some(pipeline);
            Ok(())
        })();
        if let Err(error) = result {
            self.update(previous_settings);
            self.detach(target, false);
            return Err(error);
        }
        if migrate_session && let Some(profile) = &profile {
            save_profile(target, &profile.settings, profile.preset.as_deref());
        }
        save_session(&self.settings, target, Some(volume));
        self.selected_profile = profile;
        self.target = target.to_owned();
        self.output = Some(target.to_owned());
        self.device_volume = Some(volume);
        self.rate = format.rate;
        self.channels = format.channels;
        Ok(())
    }

    fn detach(&mut self, target: &str, inherit_mute: bool) {
        if self.owns_route {
            self.route_revision += 1;
            self.music = None;
            self.spotify_serial = None;
            if let Ok(mut frame) = self.music_frame.lock() {
                *frame = Frame::default();
            }
            self.pipeline = None;
            if let Ok(mut frame) = self.frame.lock() {
                *frame = Frame::default();
            }
            restore_output(target, inherit_mute);
            self.owns_route = false;
        }
    }

    /// Re-check the graph, even when folded. New application streams and
    /// WirePlumber's asynchronously restored routes use the same policy.
    pub fn reconcile(&mut self) -> Result<(), String> {
        let result = self.reconcile_graph();
        if result.is_err() && self.owns_route {
            let target = self.target.clone();
            self.detach(&target, false);
        }
        result
    }

    fn reconcile_graph(&mut self) -> Result<(), String> {
        let live = match sinks_with_index() {
            Ok(live) => live,
            Err(error) => {
                self.output = None;
                self.sources.clear();
                return Err(error);
            }
        };
        let default = default_sink().filter(|name| live.contains_key(name));
        let physical_default = default.as_deref().filter(|name| physical_output(name));
        let fallback = || physical_default.or_else(|| {
            live.keys().find(|name| physical_output(name)).map(String::as_str)
        });
        // If PipeWire itself lost the private sink, the temporary physical
        // default is policy's fallback, not necessarily a new user choice.
        let external = physical_default.filter(|name| {
            Some(*name) != self.output.as_deref()
                && (!self.owns_route || live.contains_key(SINK))
        });
        let remembered = (self.target.is_empty() && live.contains_key(SINK))
            .then(recovery_target).filter(|name| physical_output(name) && live.contains_key(name));
        let target = external.or_else(|| {
            live.contains_key(&self.target).then_some(self.target.as_str())
        }).or(remembered.as_deref())
          .or_else(|| self.target.is_empty().then(fallback).flatten()).map(str::to_owned);

        if let Some(target) = target {
            let inputs = Stream::read("sink-inputs")?;
            let index = live[&target];
            let healthy = self.pipeline.as_ref().is_some_and(|pipeline| {
                self.target == target
                    && pipeline.output == index
                    && default.as_deref() == Some(SINK)
                    && live.contains_key(SINK)
                    && !pipeline.stop.load(Ordering::Relaxed)
                    && pipeline.links(&inputs).is_ok_and(|links| links == (Link::Ready, Link::Ready))
            });
            if healthy {
                let music = self.reconcile_music(&inputs, &live, &target, index);
                self.reconcile_sources(&inputs, Some(live[SINK]), music, Some((&target, index)));
                return Ok(());
            }
            // An explicit external default already represents the owner's
            // choice. Don't briefly restore the old hardware before adopting it.
            self.detach(&target, false);
            self.reconcile_sources(&inputs, None, None, None);
            self.output = Some(target.clone());
            self.engage(&target, index)?;
            let live = sinks_with_index()?;
            let inputs = Stream::read("sink-inputs")?;
            let music = self.reconcile_music(&inputs, &live, &target, index);
            self.reconcile_sources(&inputs, live.get(SINK).copied(), music, Some((&target, index)));
        } else {
            let previous = self.target.clone();
            self.detach(&previous, false);
            self.output = fallback().map(str::to_owned);
            let inputs = Stream::read("sink-inputs")?;
            self.reconcile_sources(&inputs, None, None, None);
        }
        Ok(())
    }

    pub fn switch_target(&mut self, target: &str) -> Result<(), String> {
        let live = sinks_with_index()?;
        let index = live.get(target).copied().filter(|_| physical_output(target))
            .ok_or("That output is not connected.")?;
        if self.target == target && self.alive() {
            return self.reconcile();
        }
        if sink_volume(target).is_none() {
            return Err("Could not read that output's level.".into());
        }
        let release_to = if live.contains_key(&self.target) { self.target.clone() }
                         else { target.to_owned() };
        self.detach(&release_to, false);
        self.output = Some(target.to_owned());
        if let Err(error) = self.engage(target, index) {
            let _ = self.reconcile();
            return Err(error);
        }
        self.reconcile()
    }

    fn reconcile_music(&mut self, inputs: &[Stream], live: &BTreeMap<String, u32>,
                       target: &str, output: u32) -> Option<u32> {
        let candidates = inputs.iter().filter(|stream| stream.prop("node.name") == Some("spotify"));
        let serial = self.spotify_serial.filter(|serial| candidates.clone().any(|stream| stream.serial() == *serial))
            .or_else(|| candidates.clone().next().and_then(|_| crate::spotify_gate::source_serial()));
        self.spotify_serial = serial;
        if !inputs.iter().any(|stream| Some(stream.serial()) == serial
            && stream.app_key().is_some_and(|app| !self.exclusions.contains(&app)))
        {
            return None;
        }
        if let Some(index) = live.get(SPOTIFY_SINK).copied()
            && self.music.as_ref().is_some_and(|path| {
                path.output == output && !path.stop.load(Ordering::Relaxed)
                    && path.links(inputs).is_ok_and(|links| links == (Link::Ready, Link::Ready))
            })
        {
            return Some(index);
        }
        self.music = None;
        let format = OutputFormat { rate: self.rate, channels: self.channels };
        let create = || -> Result<_, String> {
            install_sink(MUSIC, format)?;
            if sink_percent(SPOTIFY_SINK) != Some(100) {
                set_sink_volume(SPOTIFY_SINK, 100).ok_or("The Spotify path level could not be initialized.")?;
            }
            let index = *sinks_with_index()?.get(SPOTIFY_SINK).ok_or("The Spotify path disappeared.")?;
            let mut pipeline = spawn_pipeline(MUSIC, target, output, format)?;
            pipeline.render_with(self, format)?;
            Ok((index, pipeline))
        };
        match create() {
            Ok((index, pipeline)) => {
                self.music = Some(pipeline);
                Some(index)
            }
            Err(error) => {
                eprintln!("oureq: {error}");
                None
            }
        }
    }

    fn reconcile_sources(&mut self, inputs: &[Stream], wet: Option<u32>, music: Option<u32>, dry: Option<(&str, u32)>) {
        self.sources.clear();
        for stream in inputs {
            let Some(app) = stream.app_key() else { continue };
            let excluded = self.exclusions.contains(&app);
            let shared = wet.map(|index| (SINK, index));
            let route = if excluded { dry } else if Some(stream.serial()) == self.spotify_serial {
                music.map(|index| (SPOTIFY_SINK, index)).or(shared)
            } else { shared };
            if let Some((name, index)) = route {
                let _ = stream.move_to(name, index);
            }
            self.sources.push(Source {
                id: stream.serial(),
                name: stream.display_name().expect("identified application").to_owned(),
                excluded,
            });
        }
        self.sources.sort_unstable_by_key(|source| source.id);
    }

    pub fn sources(&self) -> &[Source] {
        &self.sources
    }

    pub fn set_source_eq(&mut self, serial: u64, enabled: bool) -> Result<(), String> {
        let inputs = Stream::read("sink-inputs")?;
        let app = inputs.iter().find(|stream| stream.serial() == serial)
            .and_then(Stream::app_key).ok_or("That audio source is no longer available.")?;
        if self.alive() {
            let live = sinks_with_index()?;
            for stream in &inputs {
                if stream.app_key().as_ref() == Some(&app) {
                    let target = if !enabled { self.target.as_str() }
                        else if Some(stream.serial()) == self.spotify_serial
                            && self.music.is_some() && live.contains_key(SPOTIFY_SINK) { SPOTIFY_SINK }
                        else { SINK };
                    let index = *live.get(target).ok_or("The audio route is no longer available.")?;
                    stream.move_to(target, index)?;
                }
            }
        }
        let changed = if enabled { self.exclusions.remove(&app) }
                      else { self.exclusions.insert(app.clone()) };
        if changed && let Err(error) = save_exclusions(&self.exclusions) {
            if enabled { self.exclusions.insert(app); } else { self.exclusions.remove(&app); }
            return Err(error);
        }
        self.reconcile_sources(&inputs, None, None, None);
        Ok(())
    }

    pub fn apply(&mut self, settings: EqSettings) {
        self.update(settings);
        if !self.target.is_empty() {
            save_session(&self.settings, &self.target, self.device_volume);
        }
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

    pub(crate) fn take_selected_profile(&mut self) -> Option<Profile> {
        self.selected_profile.take()
    }

    pub fn frame_reader(&self) -> FrameReader {
        FrameReader(Arc::clone(&self.frame), Arc::clone(&self.music_frame))
    }

    pub fn route_revision(&self) -> u64 {
        self.route_revision
    }

    pub fn alive(&self) -> bool {
        self.pipeline.as_ref().is_some_and(|pipeline| !pipeline.stop.load(Ordering::Relaxed))
    }

    pub fn target_name(&self) -> &str {
        self.output.as_deref().unwrap_or_default()
    }

    pub fn rate(&self) -> u32 {
        self.rate
    }

    pub fn channels(&self) -> usize {
        self.channels
    }

    pub fn mixer(&self) -> Option<Mixer> {
        self.output.as_ref().map(Mixer::named)
    }

    fn shutdown(&mut self) {
        let target = self.target.clone();
        self.detach(&target, true);
    }
}

#[derive(Clone)]
pub struct FrameReader(Arc<Mutex<Frame>>, Arc<Mutex<Frame>>);

impl FrameReader {
    fn with_frame<T>(&self, read: impl FnOnce(&Frame) -> T) -> Option<T> {
        let mix = self.0.try_lock().ok();
        let music = self.1.try_lock().ok();
        let active = |frame: &Frame| frame.signal_at.is_some_and(|at| at.elapsed() < SIGNAL_GRACE);
        match (mix.as_deref(), music.as_deref()) {
            (Some(mix), Some(music)) => {
                Some(read(if active(music) && (!active(mix) || music.level > mix.level) { music } else { mix }))
            }
            (mix, music) => mix.or(music).filter(|frame| active(frame)).map(read),
        }
    }

    /// Downsample the existing RTA only when a compact client asks for it.
    /// Silenced or stopped capture must not leave the last spectrum on screen.
    pub fn compact_spectrum(&self, now: Instant) -> Option<[u8; COMPACT_BANDS]> {
        self.with_frame(|frame| {
            let fresh = |at: Option<Instant>, limit| at.is_some_and(|at| now.saturating_duration_since(at) < limit);
            let mut bands = [0; COMPACT_BANDS];
            if fresh(frame.spectrum_at, SPECTRUM_FRESH) && fresh(frame.signal_at, SIGNAL_GRACE) {
                let floor = crate::dsp::DISPLAY_FLOOR_DB;
                for (out, &db) in bands.iter_mut().zip(frame.bands.iter()) {
                    *out = ((db - floor) * (100.0 / -floor)).clamp(0.0, 100.0).round() as u8;
                }
            }
            bands
        })
    }

    /// Reuse the reader's buffers and skip a busy audio publisher.
    pub fn read(&self, destination: &mut Frame) {
        self.with_frame(|frame| {
            destination.bands.copy_from_slice(&frame.bands);
            destination.peaks.copy_from_slice(&frame.peaks);
            destination.left = frame.left;
            destination.right = frame.right;
            destination.mid = frame.mid;
            destination.side = frame.side;
            destination.correlation = frame.correlation;
            destination.level = frame.level;
            destination.peak_hold = frame.peak_hold;
            destination.clipping = frame.clipping;
            destination.limiting = frame.limiting;
        });
    }
}

impl Drop for AudioEngine {
    fn drop(&mut self) {
        self.shutdown();
    }
}


fn restore_output(target: &str, inherit_mute: bool) {
    let Ok(live) = sinks_with_index() else { return };
    let wet = live.get(SINK).copied();
    let music = live.get(SPOTIFY_SINK).copied();
    if wet.is_none() && music.is_none() { return; }
    let default = default_sink();
    let taking_back_default = default.as_deref() == Some(SINK);
    let candidate = if taking_back_default { target } else { default.as_deref().unwrap_or(target) };
    let destination = live.get_key_value(candidate).filter(|(name, _)| physical_output(name))
        .or_else(|| live.iter().find(|(name, _)| physical_output(name)));
    if let Some((name, index)) = destination {
        // An implicit unplug fallback must not suddenly play at the fallback's
        // old level. A same-device recovery or explicit selection never writes
        // the physical gain or clears a mute.
        if taking_back_default
            && (name != target || (inherit_mute && sink_mute(SINK) == Some(true)))
            && set_sink_mute(name, true).is_none()
        {
            return;
        }
        if taking_back_default && pactl(&["set-default-sink", name]).is_err() {
            return;
        }
        if let Ok(streams) = Stream::read("sink-inputs") {
            for stream in streams {
                if stream.sink.is_some() && (stream.sink == wet || stream.sink == music)
                    && stream.app_key().is_some()
                {
                    let _ = stream.move_to(name, *index);
                }
            }
        }
    }
    unload_sink(SPOTIFY_SINK);
    unload_sink(SINK);
}

/// Put the system back if a previous run ended without restoring it.
pub fn recover_output() {
    crate::spotify_gate::recover();
    restore_output(&recovery_target(), true);
}

fn recovery_target() -> String {
    fs::read_to_string(runtime_directory().join("oureq.output"))
        .ok()
        .filter(|name| physical_output(name))
        .or_else(|| load_session().map(|session| session.target))
        .unwrap_or_default()
}

pub fn force_restore() -> String {
    recover_output();
    default_sink().filter(|name| physical_output(name)).unwrap_or_default()
}

pub fn set_default_output(target: &str) -> Result<(), String> {
    let live = sinks_with_index()?;
    let index = live.get(target).copied().filter(|_| physical_output(target))
        .ok_or("That output is not connected.")?;
    pactl(&["set-default-sink", target])?;
    for stream in Stream::read("sink-inputs")? {
        if stream.app_key().is_some() {
            let _ = stream.move_to(target, index);
        }
    }
    for sink in [SPOTIFY_SINK, SINK] {
        if live.contains_key(sink) { unload_sink(sink); }
    }
    Ok(())
}


static STOP_REQUESTED: AtomicBool = AtomicBool::new(false);

pub fn stop_requested() -> bool {
    STOP_REQUESTED.load(Ordering::Relaxed)
}

/// Let the owning thread tear down the graph; it may be changing routes when
/// a signal arrives and must not race a concurrent restore.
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
            libc::sigwait(&set, &mut signal);
            STOP_REQUESTED.store(true, Ordering::Relaxed);
        });
    }
}

pub fn control_socket_path() -> PathBuf {
    runtime_directory().join("oureq.sock")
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

pub fn output_devices() -> Option<Vec<Device>> {
    let text = pactl(&["list", "sinks"]).ok()?;
    let mut devices = Vec::new();
    for sink in text.split("\nSink #").map(str::lines) {
        let mut name = "";
        let mut description = None;
        let mut format = None;
        for line in sink.map(str::trim) {
            if let Some(value) = line.strip_prefix("Name:") {
                name = value.trim();
            } else if let Some(value) = line.strip_prefix("Description:") {
                description = Some(value.trim());
            } else if let Some(value) = line.strip_prefix("Sample Specification:") {
                format = parse_sample_spec(value);
            }
        }
        if physical_output(name) {
            devices.push(Device {
                name: name.to_owned(),
                label: description.map(str::to_owned).unwrap_or_else(|| short_name(name)),
                format: format.map(|format| format.label()).unwrap_or_else(|| "—".into()),
            });
        }
    }
    devices.sort_unstable_by(|a, b| a.name.cmp(&b.name));
    Some(devices)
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

    #[test]
    fn spotify_play_fades_the_first_signal_after_silence_without_touching_steady_audio() {
        let rate = 48_000;
        let mut attack = MusicAttack::new(rate);
        let mut playing = [0.5, -0.5, 0.5, -0.5];
        attack.apply(&mut playing, 2);
        assert_eq!(playing, [0.5, -0.5, 0.5, -0.5]);
        let mut silent = [0.0; 384];
        for _ in 0..25 { attack.apply(&mut silent, 2); }
        let mut first = [0.0, 0.0, 0.5, -0.5];
        attack.apply(&mut first, 2);
        assert_eq!(first, [0.0; 4]);
        let mut continuation = [0.5; 2_304];
        for block in continuation.chunks_mut(384) { attack.apply(block, 2); }
        assert!(continuation[0] > 0.0 && continuation[0] < 0.001);
        assert!(continuation.windows(2).all(|pair| pair[0] <= pair[1]));
        assert_eq!(continuation[1_152], 0.5);
        attack.apply(&mut silent, 2);
        attack.apply(&mut playing, 2);
        assert_eq!(playing, [0.5, -0.5, 0.5, -0.5], "a brief rest must not rearm the fade");
    }

    #[test]
    fn resume_splices_a_short_flatline_but_leaves_silence_in_steady_music() {
        for rate in [48_000, 192_000] {
            let mut resume = ResumeBuffer::new(OutputFormat { rate, channels: 2 });
            let samples = |ms| rate as usize / 1000 * 2 * ms;
            let mut buffer = Vec::new();
            buffer.extend(std::iter::repeat_n(0.0, samples(450)));
            buffer.extend(std::iter::repeat_n(0.3, samples(82)));
            buffer.extend(std::iter::repeat_n(0.0002, samples(12)));
            buffer.extend(std::iter::repeat_n(0.0, samples(28)));
            buffer.extend(std::iter::repeat_n(0.0002, samples(13)));
            buffer.extend(std::iter::repeat_n(0.4, samples(395)));
            buffer.extend(std::iter::repeat_n(0.0, samples(28)));
            buffer.extend(std::iter::repeat_n(0.4, samples(50)));
            resume.resume();
            for block in buffer.chunks_mut(samples(4)) { resume.apply(block); }
            let first = buffer.iter().position(|sample| *sample > 0.1).unwrap();
            assert_eq!(first, samples(518));
            assert!(buffer[first..first + samples(400)].iter().all(|sample| *sample >= 0.299));
            assert!(buffer[samples(993)..samples(1021)].iter().all(|sample| *sample == 0.0));
        }
    }

    #[test]
    fn contended_initial_settings_are_retried_instead_of_lost() {
        let mut processor = EqProcessor::new(EqSettings::flat(), 2, 48_000.0);
        let mut latest = EqSettings::flat();
        latest.trim_db = -6.0;
        let shared = Mutex::new((1, latest));
        let revision = AtomicU64::new(2);
        let mut seen = 0;
        let held = shared.lock().unwrap();
        refresh_settings(&mut processor, &shared, &revision, &mut seen);
        drop(held);
        refresh_settings(&mut processor, &shared, &revision, &mut seen);
        let mut samples = [0.25; 2_000];
        processor.process_interleaved(&mut samples);
        let expected = 0.25 * 10f32.powf(-6.0 / 20.0);
        assert!((samples[1_999] - expected).abs() < 1e-6);
    }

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
    fn stalled_capture_drops_whole_queued_blocks_and_leaves_a_partial_frame_block() {
        use std::os::unix::net::UnixStream;
        let (reader, mut producer) = UnixStream::pair().unwrap();
        producer.write_all(b"1111222233").unwrap();
        let mut reader = BufReader::with_capacity(6, reader);
        let mut block = [0; 4];
        reader.read_exact(&mut block).unwrap();
        assert_eq!(&block, b"1111");
        discard_capture_backlog(&mut reader, &mut block).unwrap();
        producer.write_all(b"334444").unwrap();
        reader.read_exact(&mut block).unwrap();
        assert_eq!(&block, b"3333");
        reader.read_exact(&mut block).unwrap();
        assert_eq!(&block, b"4444");
    }

    #[test]
    fn recovery_fades_from_the_first_signal_even_across_blocks() {
        let mut remaining = 2;
        let mut silence = [0.0; 4];
        fade_recovery(&mut silence, 2, 2, &mut remaining);
        let mut onset = [0.0, 0.0, 1.0, -1.0];
        fade_recovery(&mut onset, 2, 2, &mut remaining);
        let mut tail = [1.0, -1.0, 1.0, -1.0];
        fade_recovery(&mut tail, 2, 2, &mut remaining);
        assert_eq!(onset, [0.0; 4]);
        assert_eq!(tail, [0.5, -0.5, 1.0, -1.0]);
        assert_eq!(remaining, 0);
    }

    #[test]
    fn reading_a_frame_reuses_storage_and_skips_a_contended_publication() {
        let shared_frame = Arc::new(Mutex::new(Frame {
            bands: vec![-12.0; BAND_BINS],
            peaks: vec![-9.0; BAND_BINS],
            left: [-13.0; BAND_BINS],
            right: [-14.0; BAND_BINS],
            mid: [-15.0; BAND_BINS],
            side: [-16.0; BAND_BINS],
            correlation: Some(-0.5),
            level: 0.3,
            peak_hold: 0.6,
            clipping: true,
            limiting: 2.0,
            spectrum_at: None,
            signal_at: None,
        }));
        let reader = FrameReader(Arc::clone(&shared_frame), Arc::new(Mutex::new(Frame::default())));
        let mut destination = Frame::default();
        let bands_storage = destination.bands.as_ptr();
        let peaks_storage = destination.peaks.as_ptr();
        reader.read(&mut destination);
        assert_eq!(destination.bands, vec![-12.0; BAND_BINS]);
        assert_eq!(destination.peaks, vec![-9.0; BAND_BINS]);
        assert_eq!(destination.left, [-13.0; BAND_BINS]);
        assert_eq!(destination.right, [-14.0; BAND_BINS]);
        assert_eq!(destination.mid, [-15.0; BAND_BINS]);
        assert_eq!(destination.side, [-16.0; BAND_BINS]);
        assert_eq!(destination.correlation, Some(-0.5));
        assert_eq!(
            (destination.level, destination.peak_hold, destination.clipping, destination.limiting),
            (0.3, 0.6, true, 2.0),
        );
        let mut guard = shared_frame.lock().unwrap();
        guard.level = 0.9;
        reader.read(&mut destination);
        assert_eq!(destination.level, 0.3);
        drop(guard);
        reader.read(&mut destination);
        assert_eq!(destination.level, 0.9);
        assert_eq!(destination.bands.as_ptr(), bands_storage);
        assert_eq!(destination.peaks.as_ptr(), peaks_storage);
    }

    #[test]
    fn published_pre_and_post_frames_measure_antiphase_stereo_without_changing_audio() {
        for rate in [44_100.0, 48_000.0] {
            for mode in [Analysis::Pre, Analysis::Post] {
                let mut settings = EqSettings::flat();
                settings.analyze = mode;
                let mut processor = EqProcessor::new(settings, 2, rate);
                let mut analyzer = Analyzer::with_channels(rate, 2);
                let mut frame = Frame::default();
                let bands_storage = frame.bands.as_ptr();
                let peaks_storage = frame.peaks.as_ptr();
                const FRAMES: usize = 480;
                let mut block = [0.0; FRAMES * 2];
                for offset in (0..24_000).step_by(FRAMES) {
                    for (index, pair) in block.chunks_exact_mut(2).enumerate() {
                        let sample = 0.5 * (
                            std::f32::consts::TAU * 1_000.0 * (offset + index) as f32 / rate
                        ).sin();
                        pair.copy_from_slice(&[sample, -sample]);
                    }
                    let original = block;
                    if mode == Analysis::Pre {
                        analyzer.push(&block);
                    }
                    processor.process_interleaved(&mut block);
                    if mode == Analysis::Post {
                        analyzer.push(&block);
                    }
                    assert_eq!(block, original, "measurement changed flat playback");
                    frame.update_spectrum(&analyzer);
                    assert_eq!(frame.bands.as_ptr(), bands_storage);
                    assert_eq!(frame.peaks.as_ptr(), peaks_storage);
                }
                let (band, level) = frame.bands.iter().enumerate()
                    .max_by(|left, right| left.1.total_cmp(right.1)).unwrap();
                assert_eq!(band, 17);
                assert!((*level + 9.0309).abs() < 0.5, "{rate} Hz {mode:?}: {level}");
                assert!(frame.peaks[17] >= *level);
                assert!((frame.left[17] + 9.0309).abs() < 0.5);
                assert!((frame.right[17] + 9.0309).abs() < 0.5);
                assert!((frame.side[17] + 9.0309).abs() < 0.5);
                assert_eq!(frame.mid, [FLOOR_DB; BAND_BINS]);
                assert_eq!(frame.correlation, Some(-1.0));
            }
        }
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






pub fn output_device_names() -> Vec<String> {
    sinks()
        .into_iter()
        .filter(|name| name != SINK)
        .collect()
}
pub fn device_format_label(name: &str) -> String {
    device_format(name).map(|format| format.label()).unwrap_or_else(|| "—".into())
}

pub fn output_volume() -> Option<f32> {
    Mixer::default_sink().and_then(|mixer| mixer.read_percent().ok()).map(|p| p as f32 / 100.0)
}

pub fn set_output_volume(level: f32) {
    if let Some(mixer) = Mixer::default_sink() {
        let _ = mixer.set_level_now(level);
    }
}

pub fn output_muted() -> bool {
    Mixer::default_sink().and_then(|mixer| mixer.muted()).unwrap_or(false)
}

pub fn set_output_mute(muted: bool) {
    if let Some(mixer) = Mixer::default_sink() {
        let _ = mixer.set_muted(muted);
    }
}

pub fn describe_device(device: &str) -> String {
    device.to_string()
}
