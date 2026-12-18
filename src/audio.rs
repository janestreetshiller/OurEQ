//! The audio side of OurEQ.
//!
//! EQ and Spotify branches meet in a private summing sink. Excluded sources
//! skip the texture but join that same bus. One final Level and linked limiter
//! feed the physical output without changing its gain or mute.
//!
//! Folding the panel leaves the realtime PipeWire paths alone.

use crate::dsp::{Analysis, Analyzer, BAND_BINS, EqProcessor, EqSettings, FLOOR_DB};
use crate::native_graph::{Filter, Graph};
#[path = "native_render.rs"]
mod native_render;
use native_render::{Render, Stage};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::PathBuf;
use std::process::Command;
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
const PLAYBACK_NODE: &str = "ouros_eq.output";
pub(crate) const SPOTIFY_SINK: &str = "ouros_eq.spotify";
pub(crate) const SPOTIFY_OUTPUT: &str = "ouros_eq.spotify.output";
pub(crate) const MASTER_SINK: &str = "ouros_eq.master";
const MASTER_OUTPUT: &str = "ouros_eq.master.output";
const HANDOFF_SINK: &str = "ouros_eq.handoff";

#[derive(Clone, Copy)]
struct Route {
    sink: &'static str,
    playback: &'static str,
}

const MIX: Route = Route { sink: SINK, playback: PLAYBACK_NODE };
const MUSIC: Route = Route { sink: SPOTIFY_SINK, playback: SPOTIFY_OUTPUT };
const MASTER: Route = Route { sink: MASTER_SINK, playback: MASTER_OUTPUT };
const HANDOFF: Route = Route { sink: HANDOFF_SINK, playback: "" };
const APP_ID: &str = "md.ouros.oureq";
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


/// Explicit stateful view of OurEQ's output-only gain-staging chain.
/// Inputs (including Soloist) remain untouched at their source; processing
/// happens strictly in the output chain and physical level stays device-owned.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct AudioChain {
    pub input: InputStage,
    pub music_gate: GateStage,
    pub eq: EqStage,
    pub master: MasterStage,
    pub output: OutputStage,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct InputStage {
    pub soloist_untouched: bool,
    pub wet_sources: usize,
    pub dry_sources: usize,
    pub rate: u32,
    pub channels: usize,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct GateStage {
    pub connected: bool,
    pub gated: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct EqStage {
    pub active: bool,
    pub bypassed: bool,
    pub solo_band: Option<usize>,
    pub reverb_mix: f32,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct MasterStage {
    pub trim_db: f32,
    pub limiter: bool,
    pub limiting_db: f32,
    pub peak: f32,
    pub clipping: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct OutputStage {
    pub sink: Option<String>,
    pub rate: u32,
    pub channels: usize,
    pub volume: f32,
    pub muted: bool,
    pub owner: &'static str,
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
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Mixer {
    sink: String,
}

impl Mixer {
    pub fn named(sink: impl Into<String>) -> Self {
        Self { sink: sink.into() }
    }

    pub fn default_sink() -> Option<Self> {
        let sink = default_sink()?;
        let outputs = OutputSink::read().ok()?;
        let available = |name: &str| outputs.iter().any(|output| output.name == name && output.available());
        available(&sink).then_some(sink)
            .or_else(|| load_session().map(|session| session.target).filter(|name| available(name)))
            .or_else(|| outputs.into_iter().filter(OutputSink::available).max_by_key(OutputSink::priority)
                .map(|output| output.name))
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

fn device_channel_map(name: &str) -> Result<String, String> {
    let sinks: Vec<serde_json::Value> = serde_json::from_str(&pactl(&["--format=json", "list", "sinks"])?)
        .map_err(|error| error.to_string())?;
    sinks.into_iter().find(|sink| sink["name"] == name)
        .and_then(|sink| sink["channel_map"].as_str().map(str::to_owned))
        .ok_or_else(|| "The selected output did not report its channel map.".into())
}

fn install_sink(route: Route, format: OutputFormat, channel_map: &str) -> Result<(), String> {
    if sinks_with_index()?.contains_key(route.sink) {
        return Ok(());
    }
    pactl(&[
        "load-module",
        "module-null-sink",
        &format!("sink_name={}", route.sink),
        &format!("sink_properties=device.description={}", match route.sink {
            SINK => DESCRIPTION, MASTER_SINK => "OurEQ-Master",
            HANDOFF_SINK => "OurEQ-Handoff", _ => "OurEQ-Spotify",
        }),
        "format=float32le",
        &format!("rate={}", format.rate),
        &format!("channels={}", format.channels),
        &format!("channel_map={channel_map}"),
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
struct SinkPort {
    availability: String,
}

#[derive(Deserialize)]
struct OutputSink {
    name: String,
    index: u32,
    description: Option<String>,
    sample_specification: Option<String>,
    #[serde(default)]
    ports: Vec<SinkPort>,
    #[serde(default)]
    properties: SinkProperties,
}

#[derive(Default, Deserialize)]
struct SinkProperties {
    #[serde(rename = "priority.session")]
    priority: Option<String>,
}

impl OutputSink {
    fn read() -> Result<Vec<Self>, String> {
        serde_json::from_str(&pactl(&["--format=json", "list", "sinks"])?)
            .map_err(|error| error.to_string())
    }

    fn available(&self) -> bool {
        physical_output(&self.name)
            && (self.ports.is_empty() || self.ports.iter().any(|port| port.availability != "not available"))
    }

    fn priority(&self) -> (i32, u32) {
        (self.properties.priority.as_deref().and_then(|value| value.parse().ok()).unwrap_or(0), self.index)
    }
}

#[derive(Deserialize)]
struct Stream {
    index: u32,
    sink: Option<u32>,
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
    available_outputs: BTreeSet<String>,
    shared: Arc<Mutex<(u64, EqSettings)>>,
    revision: Arc<AtomicU64>,
    frame: Arc<Mutex<Frame>>,
    master_silent: Arc<AtomicBool>,
    pipeline: Option<Pipeline>,
    music: Option<Pipeline>,
    master: Option<Pipeline>,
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
    filter: Filter<Render>,
    output: u32,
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

/// Fade only transport starts, before effects. A musical rest is not a
/// transport event, and a late notification must not cut an already-live signal.
struct MusicAttack {
    silence: usize,
    quiet_frames: usize,
    attack_frames: usize,
    remaining: usize,
    waiting: bool,
}

impl MusicAttack {
    fn new(rate: u32) -> Self {
        Self {
            silence: 0,
            quiet_frames: rate as usize * 60 / 1000,
            attack_frames: rate as usize * 12 / 1000,
            remaining: rate as usize * 12 / 1000,
            waiting: true,
        }
    }

    fn arm(&mut self) {
        self.remaining = self.attack_frames;
        self.waiting = true;
    }

    fn resume(&mut self) {
        if self.silence == self.quiet_frames { self.arm(); }
    }

    fn apply(&mut self, block: &mut [f32], channels: usize) {
        for frame in block.chunks_exact_mut(channels) {
            if frame.iter().all(|sample| sample.abs() <= 0.000_01) {
                self.silence = (self.silence + 1).min(self.quiet_frames);
            } else {
                self.silence = 0;
            }
            if self.waiting {
                if self.silence != 0 { continue; }
                self.waiting = false;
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
    stage: Stage,
) {
    let current = revision.load(Ordering::Relaxed);
    if current != *seen && let Ok(settings) = shared.try_lock() {
        processor.set_settings(stage.settings(settings.1));
        *seen = current;
    }
}

fn spawn_pipeline(engine: &AudioEngine, route: Route, target: &str, output: u32,
    format: OutputFormat,
) -> Result<Pipeline, String> {
    let channels = Graph::read()?.channels(target, format.channels)?;
    let stage = match route.sink {
        MASTER_SINK => Stage::Master, SPOTIFY_SINK => Stage::Music, _ => Stage::Effects,
    };
    let data = Box::new(Render::new(engine, format, stage));
    let serial = Arc::clone(&data.serial);
    // Render lives until the filter is disconnected and its callback stops.
    let filter = unsafe {
        Filter::connect(route.playback, route.sink, target, format.rate, &channels, data,
            native_render::process, |id| serial.store(id, Ordering::Relaxed))?
    };
    Ok(Pipeline { filter, output })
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
            available_outputs: BTreeSet::new(),
            shared: Arc::new(Mutex::new((1, settings))),
            revision: Arc::new(AtomicU64::new(1)),
            frame: Arc::new(Mutex::new(Frame::default())),
            master_silent: Arc::new(AtomicBool::new(false)),
            pipeline: None,
            music: None,
            master: None,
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
            let settings = session.as_ref().map(|session| session.settings)
                .or_else(|| saved.as_ref().map(|profile| profile.settings))
                .unwrap_or_default().sanitized();
            // Older editors wrote manual changes only to the session.
            migrate_session = session.is_some()
                && saved.as_ref().is_none_or(|profile| profile.settings != settings);
            let preset = saved.filter(|profile| profile.settings == settings)
                .and_then(|profile| profile.preset);
            Profile { settings, preset }
        });
        let previous_settings = self.settings;
        // Do not change the default before the native route is verified.
        self.owns_route = true;
        let result = (|| {
            let channel_map = device_channel_map(target)?;
            for route in [MIX, MASTER] {
                install_sink(route, format, &channel_map)?;
                let private_level = sink_percent(route.sink)
                    .ok_or("Could not read the private audio path's level.")?;
                if private_level != 100 {
                    set_sink_volume(route.sink, 100)
                        .ok_or("Could not restore unity gain on the private audio path.")?;
                }
            }
            if let Some(profile) = &profile {
                self.update(profile.settings);
            }
            let master = spawn_pipeline(self, MASTER, target, index, format)?;
            let bus = *sinks_with_index()?.get(MASTER_SINK).ok_or("The master bus disappeared.")?;
            let pipeline = spawn_pipeline(self, MIX, MASTER_SINK, bus, format)?;
            // Journal the physical destination outside the settings directory
            // before committing the default, for the lock-holding watchdog.
            fs::write(runtime_directory().join("oureq.output"), target)
                .map_err(|error| format!("Could not record the physical output: {error}"))?;
            pactl(&["set-default-sink", SINK])?;
            let graph = Graph::read()?;
            if !pipeline.filter.healthy(&graph) || !master.filter.healthy(&graph) {
                return Err("OurEQ refused an unexpected audio link after changing the default.".into());
            }
            self.pipeline = Some(pipeline);
            self.master = Some(master);
            Ok(())
        })();
        if let Err(error) = result {
            self.update(previous_settings);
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

    fn disconnect(&mut self) {
        self.route_revision += 1;
        self.music = None;
        self.spotify_serial = None;
        self.pipeline = None;
        self.master = None;
        if let Ok(mut frame) = self.frame.lock() { *frame = Frame::default(); }
    }

    fn quiet_for_handoff(&mut self) -> Result<(), String> {
        if !self.alive() { return Ok(()); }
        let original = self.settings;
        self.master_silent.store(false, Ordering::Relaxed);
        let mut quiet = original;
        quiet.level_db = crate::dsp::eq::LEVEL_MIN_DB;
        self.update(quiet);
        let deadline = Instant::now() + Duration::from_millis(500);
        while !self.master_silent.load(Ordering::Relaxed) {
            if Instant::now() >= deadline {
                self.update(original);
                return Err("The audio path did not finish fading out; the output was left connected.".into());
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        Ok(())
    }

    fn detach(&mut self, target: &str, inherit_mute: bool) {
        if self.owns_route {
            self.disconnect();
            restore_output(target, inherit_mute);
            self.owns_route = false;
        }
    }

    /// Re-check the graph, even when folded. New application streams and
    /// WirePlumber's asynchronously restored routes use the same policy.
    pub fn reconcile(&mut self) -> Result<(), String> {
        let outputs = OutputSink::read()?;
        let live = outputs.iter().map(|sink| (sink.name.clone(), sink.index)).collect::<BTreeMap<_, _>>();
        let available = |name: &str| outputs.iter().find(|sink| sink.name == name && sink.available());
        self.available_outputs.retain(|name| available(name).is_some());
        let default = default_sink();
        let external = default.as_deref().and_then(available).filter(|sink| {
            self.output.as_deref() != Some(sink.name.as_str())
                && (!self.owns_route || live.contains_key(SINK))
        });
        let recovery = (self.target.is_empty() && live.contains_key(SINK)).then(recovery_target);
        let available_outputs = || outputs.iter().filter(|sink| sink.available());
        let connected = (!self.target.is_empty()).then(|| {
            available_outputs().filter(|sink| !self.available_outputs.contains(&sink.name))
                .max_by_key(|sink| sink.priority())
        }).flatten();
        let preferred = external.or(connected).or_else(|| available(&self.target))
            .or_else(|| recovery.as_deref().and_then(available))
            .or_else(|| available_outputs().max_by_key(|sink| sink.priority()));
        let result = if let Some(sink) = preferred.filter(|sink| {
            self.owns_route && self.target != sink.name && external.is_none()
        }) {
            // Keep applications on the silent handoff bus until DSP is linked
            // to the new device. Never transfer hardware gain or mute.
            self.handoff_target(sink, available(&self.target))
        } else {
            self.reconcile_target(preferred, &live, default.as_deref())
        };
        if result.is_ok() {
            self.available_outputs.extend(outputs.into_iter().filter(OutputSink::available).map(|sink| sink.name));
        }
        result
    }

    fn reconcile_target(
        &mut self, target: Option<&OutputSink>, live: &BTreeMap<String, u32>, default: Option<&str>,
    ) -> Result<(), String> {
        let Some(sink) = target else {
            let previous = self.target.clone();
            self.detach(&previous, false);
            self.output = None;
            let inputs = Stream::read("sink-inputs")?;
            self.reconcile_sources(&inputs, None, None, None);
            return Ok(());
        };
        // The mixer must remain available even without DSP. A failed inspection
        // is not evidence that the existing graph needs to be dismantled.
        self.output = Some(sink.name.clone());
        let graph = Graph::read()?;
        let result = self.reconcile_graph(sink, live, default, &graph);
        if result.is_err() && self.pipeline.is_none() {
            self.detach(&sink.name, false);
        }
        result
    }

    fn reconcile_graph(
        &mut self, sink: &OutputSink, live: &BTreeMap<String, u32>, default: Option<&str>, graph: &Graph,
    ) -> Result<(), String> {
        let target = &sink.name;
        let index = sink.index;
        let same_route = self.target == sink.name && default == Some(SINK) && live.contains_key(SINK)
            && self.master.as_ref().is_some_and(|master| master.output == index);
        if same_route && self.pipeline.as_ref().is_some_and(|pipeline| {
            live.get(MASTER_SINK) == Some(&pipeline.output) && pipeline.filter.healthy(graph)
        }) && self.master.as_ref().is_some_and(|master| master.filter.healthy(graph)) {
            let inputs = Stream::read("sink-inputs")?;
            let music = self.reconcile_music(&inputs, live, graph, target, index);
            self.reconcile_sources(&inputs, Some(live[SINK]), music, live.get(MASTER_SINK).map(|index| (MASTER_SINK, *index)));
            return Ok(());
        }
        if same_route {
            // Rebuild the failed links with applications still on the private
            // buses. Restoring the output first would bypass Level and EQ.
            self.disconnect();
        } else {
            // An explicit external default already represents the owner's
            // choice. Don't briefly restore the old hardware before adopting it.
            self.detach(target, false);
        }
        self.engage(target, index)?;
        let live = sinks_with_index()?;
        let inputs = Stream::read("sink-inputs")?;
        let music = self.reconcile_music(&inputs, &live, &Graph::read()?, target, index);
        self.reconcile_sources(&inputs, live.get(SINK).copied(), music, live.get(MASTER_SINK).map(|index| (MASTER_SINK, *index)));
        Ok(())
    }

    pub fn switch_target(&mut self, target: &str) -> Result<(), String> {
        let outputs = OutputSink::read()?;
        let available = |name: &str| outputs.iter().find(|sink| sink.name == name && sink.available());
        let sink = available(target).ok_or("That output is not connected.")?;
        if self.target == target && self.alive() {
            return self.recheck_target(sink);
        }
        self.handoff_target(sink, available(&self.target))
    }

    fn recheck_target(&mut self, sink: &OutputSink) -> Result<(), String> {
        self.reconcile_graph(sink, &sinks_with_index()?, default_sink().as_deref(), &Graph::read()?)
    }

    fn handoff_target(&mut self, sink: &OutputSink, previous: Option<&OutputSink>) -> Result<(), String> {
        let target = &sink.name;
        if sink_volume(target).is_none() {
            return Err("Could not read that output's level.".into());
        }
        let previous_target = self.target.clone();
        let previous_output = self.output.clone();
        let previous_settings = self.settings;
        let previous_default = default_sink();
        if previous.is_some() { self.quiet_for_handoff()?; }
        // Hold applications on a silent private sink, never on unattenuated
        // hardware. Recreating all buses also supports a new channel layout.
        let parking = (|| -> Result<(), String> {
            let source = &previous.unwrap_or(sink).name;
            let format = device_format(source).unwrap_or_default();
            install_sink(HANDOFF, format, &device_channel_map(source)?)?;
            let live = sinks_with_index()?;
            let park = *live.get(HANDOFF_SINK).ok_or("The handoff sink disappeared.")?;
            pactl(&["set-default-sink", HANDOFF_SINK])?;
            for stream in Stream::read("sink-inputs")? {
                if stream.app_key().is_some() && stream.sink.is_some()
                    && [SINK, SPOTIFY_SINK, MASTER_SINK].iter()
                        .any(|sink| live.get(*sink).copied() == stream.sink)
                {
                    stream.move_to(HANDOFF_SINK, park)?;
                }
            }
            Ok(())
        })();
        if let Err(error) = parking {
            self.update(previous_settings);
            if let Some(default) = previous_default { let _ = pactl(&["set-default-sink", &default]); }
            if let Some(previous) = previous { let _ = self.recheck_target(previous); }
            unload_sink(HANDOFF_SINK);
            return Err(error);
        }
        let previous_profile = self.selected_profile.take();
        self.disconnect();
        for sink in [SPOTIFY_SINK, SINK, MASTER_SINK] { unload_sink(sink); }
        self.update(previous_settings);
        let result = self.engage(target, sink.index).and_then(|()| self.recheck_target(sink));
        if let Err(error) = result {
            self.disconnect();
            for sink in [SPOTIFY_SINK, SINK, MASTER_SINK] { unload_sink(sink); }
            self.target = previous_target.clone();
            self.output = previous_output;
            self.update(previous_settings);
            let rollback = OutputSink::read().and_then(|outputs| {
                let previous = outputs.iter().find(|sink| sink.name == previous_target && sink.available())
                    .ok_or("The previous output disconnected during the switch.")?;
                self.engage(&previous.name, previous.index)?;
                self.recheck_target(previous)
            });
            self.selected_profile = previous_profile;
            if let Err(rollback) = rollback {
                self.detach(&previous_target, false);
                return Err(format!("{error} Could not restore the previous path: {rollback}"));
            }
            unload_sink(HANDOFF_SINK);
            return Err(error);
        }
        unload_sink(HANDOFF_SINK);
        Ok(())
    }

    fn reconcile_music(&mut self, inputs: &[Stream], live: &BTreeMap<String, u32>,
                       graph: &Graph, target: &str, _output: u32) -> Option<u32> {
        let bus = live.get(MASTER_SINK).copied()?;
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
                path.output == bus && path.filter.healthy(graph)
            })
        {
            return Some(index);
        }
        self.music = None;
        let format = OutputFormat { rate: self.rate, channels: self.channels };
        let create = || -> Result<_, String> {
            install_sink(MUSIC, format, &device_channel_map(target)?)?;
            if sink_percent(SPOTIFY_SINK) != Some(100) {
                set_sink_volume(SPOTIFY_SINK, 100).ok_or("The Spotify path level could not be initialized.")?;
            }
            let index = *sinks_with_index()?.get(SPOTIFY_SINK).ok_or("The Spotify path disappeared.")?;
            let pipeline = spawn_pipeline(self, MUSIC, MASTER_SINK, bus, format)?;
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
                    let target = if !enabled { MASTER_SINK }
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
        FrameReader(Arc::clone(&self.frame))
    }

    pub fn route_revision(&self) -> u64 {
        self.route_revision
    }

    pub fn alive(&self) -> bool {
        self.pipeline.as_ref().is_some_and(|pipeline| pipeline.filter.alive())
            && self.master.as_ref().is_some_and(|master| master.filter.alive())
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

    /// Snapshot the full stateful audio chain without touching hardware or inputs.
    pub fn chain_state(&self, frame: &Frame, volume: f32, muted: bool) -> AudioChain {
        let dry_sources = self.sources.iter().filter(|source| source.excluded).count();
        let wet_sources = self.sources.len().saturating_sub(dry_sources);
        let alive = self.alive();
        AudioChain {
            input: InputStage {
                soloist_untouched: true,
                wet_sources,
                dry_sources,
                rate: self.rate,
                channels: self.channels,
            },
            music_gate: GateStage {
                connected: self.music.is_some(),
                gated: crate::spotify_gate::is_gated(),
            },
            eq: EqStage {
                active: alive && !self.settings.bypass,
                bypassed: self.settings.bypass,
                solo_band: self.settings.solo,
                reverb_mix: self.settings.reverb.mix,
            },
            master: MasterStage {
                trim_db: self.settings.level_db,
                limiter: self.settings.limiter,
                limiting_db: frame.limiting,
                peak: frame.peak_hold,
                clipping: frame.clipping,
            },
            output: OutputStage {
                sink: self.output.clone(),
                rate: self.rate,
                channels: self.channels,
                volume,
                muted,
                owner: "device",
            },
        }
    }

    fn shutdown(&mut self) {
        let target = self.target.clone();
        self.detach(&target, true);
    }
}

#[derive(Clone)]
pub struct FrameReader(Arc<Mutex<Frame>>);

impl FrameReader {
    fn with_frame<T>(&self, read: impl FnOnce(&Frame) -> T) -> Option<T> {
        self.0.try_lock().ok().as_deref().map(read)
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
            destination.spectrum_at = frame.spectrum_at;
            destination.signal_at = frame.signal_at;
        });
        if destination.spectrum_at.is_none_or(|at| at.elapsed() > SPECTRUM_FRESH) {
            destination.bands.fill(FLOOR_DB);
            destination.peaks.fill(FLOOR_DB);
            destination.left.fill(FLOOR_DB);
            destination.right.fill(FLOOR_DB);
            destination.mid.fill(FLOOR_DB);
            destination.side.fill(FLOOR_DB);
            destination.correlation = None;
            destination.level = 0.0;
            destination.peak_hold = 0.0;
            destination.clipping = false;
            destination.limiting = 0.0;
        }
    }
}

impl Drop for AudioEngine {
    fn drop(&mut self) {
        self.shutdown();
    }
}


fn restore_output(target: &str, inherit_mute: bool) {
    let Ok(outputs) = OutputSink::read() else { return };
    let index_of = |name| outputs.iter().find(|sink| sink.name == name).map(|sink| sink.index);
    let wet = index_of(SINK);
    let music = index_of(SPOTIFY_SINK);
    let master = index_of(MASTER_SINK);
    let handoff = index_of(HANDOFF_SINK);
    if wet.is_none() && music.is_none() && master.is_none() && handoff.is_none() { return; }
    let default = default_sink();
    let taking_back_default = matches!(default.as_deref(), Some(SINK | HANDOFF_SINK));
    let candidate = if taking_back_default { target } else { default.as_deref().unwrap_or(target) };
    let available = || outputs.iter().filter(|sink| sink.available());
    let destination = available().find(|sink| sink.name == candidate)
        .or_else(|| available().max_by_key(|sink| sink.priority()));
    if let Some(sink) = destination {
        let name = &sink.name;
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
                if stream.sink.is_some()
                    && [wet, music, master, handoff].contains(&stream.sink)
                    && stream.app_key().is_some()
                {
                    let _ = stream.move_to(name, sink.index);
                }
            }
        }
    }
    unload_sink(SPOTIFY_SINK);
    unload_sink(SINK);
    unload_sink(MASTER_SINK);
    unload_sink(HANDOFF_SINK);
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
    let live = OutputSink::read()?;
    let sink = live.iter().find(|sink| sink.name == target && sink.available())
        .ok_or("That output is not connected.")?;
    pactl(&["set-default-sink", target])?;
    for stream in Stream::read("sink-inputs")? {
        if stream.app_key().is_some() {
            let _ = stream.move_to(target, sink.index);
        }
    }
    for sink in [SPOTIFY_SINK, SINK, MASTER_SINK] {
        if live.iter().any(|output| output.name == sink) { unload_sink(sink); }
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
    let mut devices: Vec<_> = OutputSink::read().ok()?.into_iter().filter(OutputSink::available)
        .map(|sink| Device {
            label: sink.description.unwrap_or_else(|| short_name(&sink.name)),
            format: sink.sample_specification.as_deref().and_then(parse_sample_spec)
                .map(|format| format.label()).unwrap_or_else(|| "—".into()),
            name: sink.name,
        }).collect();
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
    fn transport_attack_preserves_rests_and_ignores_late_resume_notifications() {
        for rate in [44_100, 48_000, 192_000] {
            let mut attack = MusicAttack::new(rate);
            let mut silent = vec![0.0; rate as usize / 5 * 2];
            attack.apply(&mut silent, 2);
            let mut onset = [0.5, -0.5];
            attack.apply(&mut onset, 2);
            assert_eq!(onset, [0.0; 2]);
            let mut continuation = vec![0.5; rate as usize / 20 * 2];
            attack.apply(&mut continuation, 2);
            assert!(continuation[0] > 0.0 && continuation[0] < 0.001);
            assert!(continuation.windows(2).all(|pair| pair[0] <= pair[1]));
            assert_eq!(*continuation.last().unwrap(), 0.5);
            attack.apply(&mut silent, 2);
            let mut rest_return = [0.5, -0.5];
            attack.apply(&mut rest_return, 2);
            assert_eq!(rest_return, [0.5, -0.5], "a real musical rest must remain untouched");
            attack.resume();
            attack.apply(&mut rest_return, 2);
            assert_eq!(rest_return, [0.5, -0.5], "a late notification must not introduce a dropout");
            attack.apply(&mut silent, 2);
            attack.resume();
            let mut resumed = [0.5, -0.5];
            attack.apply(&mut resumed, 2);
            assert_eq!(resumed, [0.0; 2]);
        }
    }

    #[test]
    fn contended_initial_settings_are_retried_instead_of_lost() {
        let mut processor = EqProcessor::new(EqSettings::flat(), 2, 48_000.0);
        let mut latest = EqSettings::flat();
        latest.level_db = -6.0;
        let shared = Mutex::new((1, latest));
        let revision = AtomicU64::new(2);
        let mut seen = 0;
        let held = shared.lock().unwrap();
        refresh_settings(&mut processor, &shared, &revision, &mut seen, Stage::Master);
        drop(held);
        refresh_settings(&mut processor, &shared, &revision, &mut seen, Stage::Master);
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
            spectrum_at: Some(Instant::now()),
            signal_at: None,
        }));
        let reader = FrameReader(Arc::clone(&shared_frame));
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
        shared_frame.lock().unwrap().spectrum_at = Some(Instant::now() - SPECTRUM_FRESH - Duration::from_millis(1));
        reader.read(&mut destination);
        assert!(destination.bands.iter().all(|value| *value == FLOOR_DB));
        assert_eq!(destination.left, [FLOOR_DB; BAND_BINS]);
        assert_eq!(destination.right, [FLOOR_DB; BAND_BINS]);
        assert_eq!(destination.level, 0.0);
        assert!(!destination.clipping);
        assert_eq!(destination.correlation, None);
        shared_frame.lock().unwrap().spectrum_at = Some(Instant::now());
        reader.read(&mut destination);
        assert_eq!(destination.bands, vec![-12.0; BAND_BINS]);
        assert_eq!(destination.bands.as_ptr(), bands_storage);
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
