//! The service's single control thread. Wayland only submits intents and reads snapshots.

use crate::audio::{self, AudioEngine, Device, Frame, FrameReader, Mixer, VolumeRamp};
use crate::dsp::EqSettings;
use crate::dsp::preset::{Preset, PresetStore, builtin_presets};
use crate::{shell, soloist};
use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, Weak, mpsc};
use std::time::{Duration, Instant};

/// Cheap in-process tick: Spotify state, snapshot, state file. Spawns nothing.
const REFRESH: Duration = Duration::from_millis(400);
/// Graph inspection (pactl/pw-dump) runs on PipeWire events; this is only the safety net.
const HEARTBEAT: Duration = Duration::from_secs(30);
/// Coalesce an event burst (hotplug, stream start) into one inspection.
const SETTLE: Duration = Duration::from_millis(120);
const QUEUE: usize = 64;
const HOLD_DELAY: Duration = Duration::from_millis(240);
const HOLD_STEP: Duration = Duration::from_micros(62_500);

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum VolumeKey {
    Up,
    Down,
}

impl VolumeKey {
    fn offset(self, from: u8, steps: u8) -> u8 {
        match self {
            Self::Up => from.saturating_add(steps).min(100),
            Self::Down => from.saturating_sub(steps),
        }
    }
}

pub struct KeyPress {
    pub key: VolumeKey,
    pub step: u8,
    pub started: Instant,
    pub held: Arc<AtomicBool>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Save {
    Live,
    Profile,
}

pub struct Edit {
    pub settings: EqSettings,
    pub preset: Option<String>,
    pub save: Save,
    pub generation: u64,
    pub set_bypass: bool,
}

pub enum PresetAction {
    Save(String, EqSettings),
    Rename(String, String),
    Delete(String),
    Export(String),
    Import(PathBuf),
}

pub enum PresetResult {
    Saved(String, EqSettings),
    Renamed(String),
    Deleted(String),
    Exported(PathBuf),
    Imported(Preset),
}

pub enum Action {
    Volume(u8),
    VolumeStep(f32),
    MuteToggle,
    KeyPress(KeyPress),
    KeyMute,
    Output(String),
    SourceEq(u64, bool),
    Bypass(Option<bool>),
    Band(usize, f32, f32, f32),
    BandKind(usize, crate::dsp::eq::BandKind),
    BandSlope(usize, u8),
    Solo(Option<usize>),
    LevelDb(f32),
    Reverb(crate::dsp::eq::ReverbSettings),
    Limiter(bool),
    Analyze(crate::dsp::Analysis),
    Edit(Edit),
    Preset(PresetAction, u64, mpsc::SyncSender<Result<PresetResult, String>>),
}

#[derive(Clone, Copy)]
pub struct Level {
    pub percent: u8,
    pub muted: bool,
}

#[derive(Clone)]
pub struct MediaOsd {
    pub icon: &'static str,
    pub message: String,
}

pub type ResultReply = Result<Option<Level>, String>;

pub struct Reply {
    pub tx: mpsc::SyncSender<ResultReply>,
    /// Streaming volume commands report an error, but never enqueue a success reply.
    pub errors_only: bool,
    pub connected: Option<Arc<AtomicBool>>,
}

impl Reply {
    fn send(self, result: ResultReply) {
        if (!self.errors_only || result.is_err()) && self.connected() {
            let _ = self.tx.try_send(result);
        }
    }

    fn connected(&self) -> bool {
        self.connected.as_ref().is_none_or(|connected| connected.load(Ordering::Relaxed))
    }
}

struct Request {
    sequence: u64,
    action: Action,
    reply: Option<Reply>,
}

#[derive(Clone)]
pub struct Snapshot {
    pub settings: EqSettings,
    pub preset: Option<String>,
    pub generation: u64,
    pub processed: u64,
    pub target: String,
    pub rate: u32,
    pub device_label: String,
    pub devices: Arc<Vec<Device>>,
    pub volume: f32,
    pub muted: bool,
    pub error: Option<String>,
    pub notice: Option<(u64, String)>,
    pub presets: Arc<Vec<Preset>>,
    pub saved_presets_start: usize,
    pub spotify: Arc<soloist::Update>,
}

#[derive(Default)]
struct Pending {
    actions: VecDeque<Request>,
    sequence: u64,
    quit: bool,
    visual: (f32, &'static str),
}

struct Shared {
    pending: Mutex<Pending>,
    ready: Condvar,
    /// Set by the PipeWire event watcher; cleared just before the graph is inspected.
    graph_dirty: AtomicBool,
    snapshot: Mutex<Arc<Snapshot>>,
    key_level: Mutex<Option<(u64, Level)>>,
    key_media: Mutex<Option<(u64, MediaOsd)>>,
}

#[derive(Clone)]
pub struct Controller {
    shared: Arc<Shared>,
    pub frame: FrameReader,
    pub spotify: Arc<soloist::Client>,
}

impl Controller {
    pub fn snapshot(&self) -> Option<Arc<Snapshot>> {
        self.shared.snapshot.try_lock().ok().map(|state| Arc::clone(&state))
    }

    pub fn key_level(&self) -> Option<(u64, Level)> {
        *self.shared.key_level.lock().unwrap()
    }

    pub fn key_media(&self) -> Option<(u64, MediaOsd)> {
        self.shared.key_media.lock().unwrap().clone()
    }

    pub fn record_key_media(&self, icon: &'static str, message: String) {
        let mut slot = self.shared.key_media.lock().unwrap();
        let next = slot.as_ref().map_or(1, |(seq, _)| seq.wrapping_add(1));
        *slot = Some((next, MediaOsd { icon, message }));
    }

    pub fn spotify_command(&self, command: soloist::Transport) -> Result<(), String> {
        self.spotify.send(command)
    }

    pub fn send(&self, action: Action, reply: Option<Reply>) -> Result<u64, String> {
        let mut pending = self.shared.pending.lock().unwrap();
        if pending.quit {
            return Err("OurEQ is stopping.".into());
        }
        let coalesce = pending.actions.back().is_some_and(|previous| {
            match (&previous.action, &action) {
                (Action::Volume(_), Action::Volume(_))
                | (Action::LevelDb(_), Action::LevelDb(_)) => true,
                (Action::Edit(old), Action::Edit(new)) => old.generation == new.generation
                    && old.save == Save::Live && !old.set_bypass,
                _ => false,
            }
        });
        if coalesce {
            pending.actions.pop_back();
        } else if pending.actions.len() >= QUEUE {
            return Err("OurEQ's control queue is full.".into());
        }
        pending.sequence += 1;
        let sequence = pending.sequence;
        pending.actions.push_back(Request { sequence, action, reply });
        self.shared.ready.notify_one();
        Ok(sequence)
    }

    pub fn visual(&self, fps: f32, spectrum: &'static str) {
        if let Ok(mut pending) = self.shared.pending.try_lock() {
            pending.visual = (fps, spectrum);
        }
    }

    pub fn quit(&self) {
        self.shared.pending.lock().unwrap().quit = true;
        self.shared.ready.notify_one();
    }
}

/// Does a `pactl subscribe` line describe a change OurEQ has to reconcile?
/// Client/module churn (including OurEQ's own pactl calls) and capture
/// streams are ignored, so inspecting the graph never re-triggers itself.
fn graph_event(line: &str) -> bool {
    let Some(rest) = line.strip_prefix("Event '") else { return false };
    let Some((_, facility)) = rest.split_once("' on ") else { return false };
    let facility = facility.split(" #").next().unwrap_or(facility).trim();
    matches!(facility, "sink" | "sink-input" | "server" | "card")
}

/// One long-lived PipeWire event stream replaces polling. If the stream ends
/// (PipeWire restarted), the graph is marked dirty and the stream is reopened.
fn watch_graph(shared: Weak<Shared>) {
    use std::io::{BufRead, BufReader};
    use std::os::unix::process::CommandExt;
    use std::process::{Command, Stdio};
    let mark = |shared: &Shared| {
        shared.graph_dirty.store(true, Ordering::Release);
        // Take the queue lock so the wake cannot fall between the worker's
        // predicate check and its wait.
        drop(shared.pending.lock().unwrap());
        shared.ready.notify_one();
    };
    let spawned = std::thread::Builder::new().name("oureq-graph-events".into()).spawn(move || loop {
        let mut command = Command::new("pactl");
        command.arg("subscribe").stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null());
        // The subscriber must not outlive OurEQ.
        unsafe { command.pre_exec(|| { libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM); Ok(()) }); }
        if let Ok(mut child) = command.spawn() {
            if let Some(stdout) = child.stdout.take() {
                for line in BufReader::new(stdout).lines() {
                    let Ok(line) = line else { break };
                    let Some(shared) = shared.upgrade() else { let _ = child.kill(); return };
                    if graph_event(&line) { mark(&shared); }
                }
            }
            let _ = child.kill();
            let _ = child.wait();
        }
        let Some(alive) = shared.upgrade() else { return };
        mark(&alive);
        drop(alive);
        std::thread::sleep(Duration::from_secs(1));
    });
    if let Err(error) = spawned { eprintln!("oureq: graph event watcher did not start: {error}"); }
}

struct ActiveRamp {
    walk: VolumeRamp,
    error_reply: Option<Reply>,
    sequence: u64,
}

pub(super) struct KeyRepeat {
    pub(super) key: VolumeKey,
    step: u8,
    started: Instant,
    first: u8,
    pub(super) current: u8,
    pub(super) next: Instant,
}

impl KeyRepeat {
    pub(super) fn new(key: VolumeKey, step: u8, started: Instant, first: u8) -> Self {
        Self { key, step, started, first, current: first, next: started + HOLD_DELAY }
    }

    pub(super) fn target(&self, now: Instant) -> (u8, Instant) {
        let extra = now.saturating_duration_since(self.started + HOLD_DELAY);
        let phase = extra.as_micros() % HOLD_STEP.as_micros();
        let steps = (extra.as_micros() / HOLD_STEP.as_micros() + 1).min(100) as u8;
        let catch_up = self.step.max(2);
        let target = self.key.offset(self.first, steps.saturating_mul(self.step))
            .clamp(self.current.saturating_sub(catch_up), self.current.saturating_add(catch_up));
        (target, now + HOLD_STEP - Duration::from_micros(phase as u64))
    }

    pub(super) fn at_bound(&self) -> bool {
        self.key.offset(self.current, 1) == self.current
    }
}

struct KeyHold {
    press: KeyPress,
    sequence: u64,
    repeat: KeyRepeat,
}

impl KeyHold {
    fn new(press: KeyPress, sequence: u64, first: u8) -> Self {
        let repeat = KeyRepeat::new(press.key, press.step, press.started, first);
        Self { press, sequence, repeat }
    }

    fn active(&self) -> bool {
        self.press.held.load(Ordering::Acquire) && !self.repeat.at_bound()
    }
}

pub struct Worker {
    controller: Controller,
    engine: AudioEngine,
    store: PresetStore,
    state: Snapshot,
    mixer: Option<Mixer>,
    ramp: Option<ActiveRamp>,
    key_hold: Option<KeyHold>,
    key_sequence: u64,
    next_tick: Instant,
    frame: Frame,
    next_refresh: Instant,
    next_inspect: Instant,
    earliest_inspect: Instant,
    active: bool,
    route_revision: u64,
    runtime: PathBuf,
}

impl Worker {
    pub fn new() -> Self {
        audio::recover_output();
        let mut settings = audio::load_settings();
        settings.bypass = false;
        let mut engine = AudioEngine::start(settings);
        let preset = engine.take_selected_profile().and_then(|profile| {
            settings = profile.settings;
            profile.preset
        });
        let store = PresetStore::new(audio::data_directory().join("presets"));
        let active = engine.alive();
        let mut catalog = builtin_presets();
        let saved_presets_start = catalog.len();
        catalog.extend(store.list());
        let state = Snapshot {
            settings, preset, generation: 0, processed: 0,
            target: engine.target_name().to_owned(),
            rate: engine.rate(), device_label: "No output".into(),
            devices: Arc::default(), volume: 1.0, muted: false,
            error: None, notice: None,
            presets: Arc::new(catalog), saved_presets_start,
            spotify: Arc::new(soloist::Update {
                state: soloist::State::default(), pending: false, error: None,
            }),
        };
        let controller = Controller {
            shared: Arc::new(Shared {
                pending: Mutex::default(), ready: Condvar::new(),
                graph_dirty: AtomicBool::new(false),
                snapshot: Mutex::new(Arc::new(state.clone())),
                key_level: Mutex::default(),
                key_media: Mutex::default(),
            }),
            frame: engine.frame_reader(),
            spotify: Arc::new(soloist::Client::new()),
        };
        watch_graph(Arc::downgrade(&controller.shared));
        let now = Instant::now();
        let mixer = engine.mixer();
        let route_revision = engine.route_revision();
        let mut worker = Self {
            controller, engine, store, state, mixer, ramp: None, next_tick: now,
            key_hold: None, key_sequence: 0,
            frame: Frame::default(), next_refresh: now + REFRESH,
            next_inspect: now + HEARTBEAT, earliest_inspect: now,
            active, route_revision, runtime: audio::runtime_directory(),
        };
        worker.refresh_devices();
        worker.read_mixer();
        worker.update_error(Ok(()));
        worker.publish_snapshot();
        worker
    }

    pub fn controller(&self) -> Controller {
        self.controller.clone()
    }

    pub fn run(mut self, visual: &shell::Control) {
        self.write_state(visual);
        while !audio::stop_requested() {
            // Process due ramp steps even if clients keep the command queue full.
            let now = Instant::now();
            if let Some(hold) = &self.key_hold
                && !hold.active()
            {
                let cancel_repeat = hold.repeat.current != hold.repeat.first
                    && !hold.press.held.load(Ordering::Acquire)
                    && self.ramp.as_ref().is_some_and(|ramp| ramp.sequence == hold.sequence);
                self.key_hold = None;
                // A released tap must finish its 1/5% move. A released hold
                // must not continue draining repeat targets after the key is up.
                if cancel_repeat {
                    self.cancel_ramp("The volume key was released.");
                    self.read_mixer();
                    self.publish_key_level(Level {
                        percent: (self.state.volume * 100.0).round() as u8,
                        muted: self.state.muted,
                    });
                    self.publish_snapshot();
                }
            }
            if self.ramp.is_some() && now >= self.next_tick {
                self.tick_ramp();
            }
            let shared = Arc::clone(&self.controller.shared);
            let dirty = shared.graph_dirty.load(Ordering::Acquire);
            // A dead route is repaired every tick, as before; a live one waits for events.
            let inspect = now >= self.next_inspect || !self.active
                || (dirty && now >= self.earliest_inspect);
            if inspect || now >= self.next_refresh {
                self.next_refresh = now + REFRESH;
                if inspect {
                    shared.graph_dirty.store(false, Ordering::Release);
                    self.next_inspect = now + HEARTBEAT;
                    self.earliest_inspect = now + SETTLE;
                    let result = self.engine.reconcile();
                    self.sync_output();
                    self.update_error(result);
                    self.read_mixer();
                    self.refresh_devices();
                } else {
                    self.sync_output();
                }
                if let Some(update) = self.controller.spotify.latest() {
                    self.state.spotify = update;
                }
                self.publish_snapshot();
                self.write_state(visual);
            }
            if self.key_hold.as_ref().is_some_and(|hold| Instant::now() >= hold.repeat.next) {
                self.tick_key();
            }
            let request = {
                let shared = &self.controller.shared;
                let mut pending = shared.pending.lock().unwrap();
                if pending.quit { break; }
                if pending.actions.is_empty() {
                    let next = if self.ramp.is_some() { self.next_tick.min(self.next_refresh) }
                               else { self.next_refresh };
                    let next = self.key_hold.as_ref().map_or(next, |hold| next.min(hold.repeat.next));
                    let was_dirty = shared.graph_dirty.load(Ordering::Acquire);
                    let next = if was_dirty { next.min(self.earliest_inspect) } else { next };
                    let delay = next.saturating_duration_since(Instant::now());
                    pending = shared.ready.wait_timeout_while(pending, delay, |pending| {
                        !pending.quit && pending.actions.is_empty()
                            && (was_dirty || !shared.graph_dirty.load(Ordering::Acquire))
                    }).unwrap().0;
                    if pending.quit { break; }
                }
                pending.actions.pop_front()
            };
            if let Some(request) = request {
                self.handle(request, visual);
            }
        }
        self.controller.spotify.shutdown();
        crate::spotify_gate::recover();
    }

    fn handle(&mut self, request: Request, visual: &shell::Control) {
        let Request { action, sequence, mut reply } = request;
        // A dropped stream is not a source of new commands on reconnect.
        if reply.as_ref().is_some_and(|reply| !reply.connected()) { return; }
        let readout = reply.as_ref().is_some_and(|reply| reply.connected.is_some());
        let urgent = matches!(&action, Action::VolumeStep(_) | Action::MuteToggle | Action::KeyMute
            | Action::SourceEq(..) | Action::Output(_) | Action::Bypass(_)
            | Action::Band(..) | Action::BandKind(..) | Action::BandSlope(..) | Action::Solo(_)
            | Action::LevelDb(_) | Action::Reverb(_) | Action::Limiter(_) | Action::Analyze(_));
        if matches!(&action, Action::Volume(_) | Action::VolumeStep(_) | Action::Output(_)) {
            self.key_hold = None;
        }
        let update = !matches!(&action, Action::Volume(_) | Action::Edit(Edit { save: Save::Live, .. }));
        let result = match action {
            Action::Volume(target) => self.volume(target, sequence, &mut reply).map(|()| None),
            Action::VolumeStep(step) => self.step(step, sequence, readout).map(Some),
            Action::MuteToggle => self.toggle_mute(readout).map(Some),
            // An accepted edge is a tap even if the bridge has released the
            // hold or disconnected by the time the mixer processes it.
            Action::KeyPress(press) => self.press_key(press, sequence).map(|()| None),
            Action::KeyMute => {
                self.toggle_mute(true).map(|level| {
                    self.publish_key_level(level);
                    None
                })
            }
            Action::Output(target) if self.engine.target_name() == target && self.active => {
                let result = self.engine.reconcile();
                self.sync_output();
                self.update_error(result.clone());
                self.read_mixer();
                result.map(|()| None)
            }
            Action::Output(target) => {
                let result = self.engine.switch_target(&target);
                self.sync_output();
                if result.is_ok() { self.update_error(Ok(())); }
                self.read_mixer();
                result.map(|()| None)
            }
            Action::SourceEq(id, enabled) => self.engine.set_source_eq(id, enabled).map(|()| None),
            Action::Bypass(value) => {
                let bypass = value.unwrap_or(!self.state.settings.bypass);
                if bypass != self.state.settings.bypass {
                    self.state.settings.bypass = bypass;
                    self.save_settings(Save::Profile);
                }
                Ok(None)
            }
            Action::Band(index, freq, gain, q) => {
                self.edit_band(index, freq, gain, q).map(|()| None)
            }
            Action::BandKind(index, kind) => {
                if let Some(band) = self.state.settings.bands.get_mut(index) {
                    band.set_kind(kind);
                    self.save_control_edit();
                    Ok(None)
                } else {
                    Err("Band index must be between 1 and 6.".into())
                }
            }
            Action::BandSlope(index, slope) => {
                match self.state.settings.bands.get_mut(index) {
                    None => Err("Band index must be between 1 and 6.".into()),
                    Some(band) if band.kind.uses_gain() =>
                        Err("Band slope is only available for low_pass and high_pass filters.".into()),
                    Some(_) if !crate::dsp::eq::PASS_SLOPES.contains(&slope) =>
                        Err("Band slope must be 12, 24, 36, or 48 dB/oct.".into()),
                    Some(band) => {
                        band.slope_db_oct = slope;
                        self.save_control_edit();
                        Ok(None)
                    }
                }
            }
            Action::Solo(index) => {
                if index.is_some_and(|index| index >= self.state.settings.bands.len()) {
                    Err("Solo needs a band index between 1 and 6, or off.".into())
                } else {
                    self.state.settings.solo = index;
                    self.save_control_edit();
                    Ok(None)
                }
            }
            Action::LevelDb(db) => {
                if db.is_finite() && (crate::dsp::LEVEL_MIN_DB..=crate::dsp::LEVEL_MAX_DB).contains(&db) {
                    self.state.settings.level_db = db;
                    self.state.settings.level_migration_db = None;
                    self.save_settings(Save::Profile);
                    Ok(None)
                } else {
                    Err("Level must be finite and between -60 and 0 dB.".into())
                }
            }
            Action::Reverb(reverb) => {
                if reverb.mix.is_finite() && (0.0..=1.0).contains(&reverb.mix)
                    && reverb.decay_seconds.is_finite() && (0.2..=8.0).contains(&reverb.decay_seconds)
                    && reverb.tone.is_finite() && (0.0..=1.0).contains(&reverb.tone)
                {
                    self.state.settings.reverb = reverb;
                    self.save_control_edit();
                    Ok(None)
                } else {
                    Err("Reverb needs Mix 0..1, Decay 0.2..8 seconds, and Tone 0..1.".into())
                }
            }
            Action::Analyze(analysis) => {
                self.state.settings.analyze = analysis;
                self.save_control_edit();
                Ok(None)
            }
            Action::Limiter(enabled) => {
                self.state.settings.limiter = enabled;
                self.save_control_edit();
                Ok(None)
            }
            Action::Edit(edit) => {
                if edit.generation != self.state.generation {
                    Err("The audio settings changed during this edit. Refresh and try again.".into())
                } else {
                    let bypass = if edit.set_bypass { edit.settings.bypass } else { self.state.settings.bypass };
                    let level_db = self.state.settings.level_db;
                    let level_migration_db = self.state.settings.level_migration_db;
                    self.state.settings = edit.settings.sanitized();
                    self.state.settings.level_db = level_db;
                    self.state.settings.level_migration_db = level_migration_db;
                    self.state.settings.bypass = bypass;
                    if edit.save != Save::Live { self.state.preset = edit.preset; }
                    self.save_settings(edit.save);
                    Ok(None)
                }
            }
            Action::Preset(action, generation, sender) => {
                let result = self.edit_preset(action, generation);
                let _ = sender.try_send(result);
                Ok(None)
            }
        };
        self.state.processed = sequence;
        if reply.is_none() && let Err(error) = &result {
            self.state.notice = Some((sequence, error.clone()));
        }
        if update || result.is_err() { self.publish_snapshot(); }
        if urgent { self.write_state(visual); }
        if let Some(reply) = reply { reply.send(result); }
    }

    fn edit_band(&mut self, index: usize, freq: f32, gain: f32, q: f32) -> Result<(), String> {
        let band = self.state.settings.bands.get_mut(index)
            .ok_or("Band index must be between 1 and 6.")?;
        let (q_min, q_max) = band.q_range();
        if !freq.is_finite() || !(crate::dsp::FREQ_MIN..=crate::dsp::FREQ_MAX).contains(&freq) {
            return Err("Band frequency must be finite and between 20 and 20000 Hz.".into());
        }
        if !gain.is_finite() || !(-crate::dsp::GAIN_LIMIT..=crate::dsp::GAIN_LIMIT).contains(&gain)
            || (!band.kind.uses_gain() && gain != 0.0)
        {
            return Err("Band gain must be finite, within -18 to 18 dB, and zero for pass filters.".into());
        }
        if !q.is_finite() || !(q_min..=q_max).contains(&q) {
            return Err(format!("Band Q must be finite and between {q_min} and {q_max} for this filter."));
        }
        band.freq = freq;
        band.gain_db = gain;
        band.q = q;
        self.save_control_edit();
        Ok(())
    }

    fn save_control_edit(&mut self) {
        // Invalidate any human edit queued against the previous settings snapshot.
        self.state.generation += 1;
        self.state.preset = None;
        self.save_settings(Save::Profile);
    }

    fn press_key(&mut self, press: KeyPress, sequence: u64) -> Result<(), String> {
        self.key_hold = None;
        let mixer = self.mixer()?;
        let current = match &self.ramp {
            Some(ramp) => u32::from(ramp.walk.target),
            None => mixer.read_percent()?,
        };
        let muted = mixer.muted().ok_or("Could not read the output mute.")?;
        // Every tap adds to the intended level, not an intermediate ramp write.
        let percent = press.key.offset(current.min(100) as u8, press.step);
        if let Some(ramp) = &mut self.ramp {
            if let Some(reply) = ramp.error_reply.take() {
                reply.send(Err("A volume key replaced the requested level.".into()));
            }
            ramp.walk.target = percent;
            ramp.sequence = sequence;
        } else {
            let mut walk = VolumeRamp::new(current, percent);
            if !walk.tick(self.mixer()?)? {
                self.ramp = Some(ActiveRamp { walk, error_reply: None, sequence });
                self.next_tick = Instant::now() + audio::VOLUME_TICK;
            }
        }
        self.key_hold = Some(KeyHold::new(press, sequence, percent));
        self.publish_key_level(Level { percent, muted });
        Ok(())
    }

    fn tick_key(&mut self) {
        let Some(mut hold) = self.key_hold.take() else { return };
        if !hold.active() { return; }
        let (percent, next) = hold.repeat.target(Instant::now());
        hold.repeat.next = next;
        if self.ramp.is_none() && percent != hold.repeat.current {
            let mut reply = None;
            if let Err(error) = self.volume(percent, hold.sequence, &mut reply) {
                self.state.notice = Some((hold.sequence, error));
                self.read_mixer();
                self.publish_snapshot();
                return;
            }
            hold.repeat.current = percent;
            self.publish_key_level(Level { percent, muted: self.state.muted });
            self.publish_snapshot();
        }
        if hold.active() { self.key_hold = Some(hold); }
    }

    fn publish_key_level(&mut self, level: Level) {
        self.state.volume = f32::from(level.percent) / 100.0;
        self.state.muted = level.muted;
        self.key_sequence += 1;
        *self.controller.shared.key_level.lock().unwrap() = Some((self.key_sequence, level));
    }

    fn mixer(&self) -> Result<&Mixer, String> {
        self.mixer.as_ref().ok_or_else(|| "No physical output is available.".into())
    }

    fn volume(&mut self, target: u8, sequence: u64, reply: &mut Option<Reply>) -> Result<(), String> {
        if let Some(ramp) = &mut self.ramp {
            ramp.walk.target = target;
            ramp.error_reply = reply.take();
            ramp.sequence = sequence;
        } else {
            let current = self.mixer()?.read_percent()?;
            self.ramp = Some(ActiveRamp { walk: VolumeRamp::new(current, target), error_reply: reply.take(), sequence });
        }
        self.state.volume = f32::from(target) / 100.0;
        Ok(())
    }

    fn step(&mut self, step: f32, sequence: u64, readout: bool) -> Result<Level, String> {
        let mixer = self.mixer()?;
        let muted = if readout { mixer.muted().ok_or("Could not read the output mute.")? }
                    else { self.state.muted };
        let current = match &self.ramp {
            Some(ramp) => u32::from(ramp.walk.target),
            None => mixer.read_percent()?,
        };
        let percent = (current.min(100) as f32 + step).clamp(0.0, 100.0).round() as u8;
        if let Some(ramp) = &mut self.ramp {
            ramp.walk.target = percent;
            ramp.error_reply = None;
            ramp.sequence = sequence;
        } else {
            self.ramp = Some(ActiveRamp { walk: VolumeRamp::new(current, percent), error_reply: None, sequence });
        }
        self.state.volume = f32::from(percent) / 100.0;
        self.state.muted = muted;
        Ok(Level { percent, muted })
    }

    fn toggle_mute(&mut self, readout: bool) -> Result<Level, String> {
        let mixer = self.mixer()?;
        let percent = match &self.ramp {
            Some(ramp) => ramp.walk.target,
            None if readout => mixer.read_percent()?.min(100) as u8,
            None => (self.state.volume * 100.0).round() as u8,
        };
        let muted = mixer.toggle_mute()?;
        self.state.volume = f32::from(percent) / 100.0;
        self.state.muted = muted;
        Ok(Level { percent, muted })
    }

    fn tick_ramp(&mut self) {
        let Some(mut ramp) = self.ramp.take() else { return };
        let result = self.mixer().and_then(|mixer| ramp.walk.tick(mixer));
        self.next_tick = Instant::now() + audio::VOLUME_TICK;
        match result {
            Ok(false) => self.ramp = Some(ramp),
            Ok(true) => {}
            Err(error) => {
                self.read_mixer();
                if let Some(reply) = ramp.error_reply {
                    reply.send(Err(error));
                } else {
                    self.state.notice = Some((ramp.sequence, error));
                }
                self.key_hold = None;
                self.publish_snapshot();
            }
        }
    }

    fn sync_output(&mut self) {
        let active = self.engine.alive();
        let route_revision = self.engine.route_revision();
        let output_changed = self.engine.target_name() != self.state.target || (active && !self.active);
        if output_changed || active != self.active || self.route_revision != route_revision {
            self.route_revision = route_revision;
            self.key_hold = None;
            self.cancel_ramp("The output changed before its level was set.");
        }
        if output_changed {
            self.state.generation += 1;
            self.state.target = self.engine.target_name().to_owned();
            self.mixer = self.engine.mixer();
        }
        if let Some(profile) = self.engine.take_selected_profile() {
            self.state.settings = profile.settings;
            self.state.preset = profile.preset;
        }
        if output_changed {
            self.refresh_devices();
        }
        self.active = active;
        self.state.rate = self.engine.rate();
    }

    fn cancel_ramp(&mut self, reason: &str) {
        if let Some(ramp) = self.ramp.take()
            && let Some(reply) = ramp.error_reply
        {
            reply.send(Err(reason.into()));
        }
    }

    fn read_mixer(&mut self) {
        if let Some(mixer) = &self.mixer {
            if self.ramp.is_none() {
                let percent = mixer.read_percent().ok();
                if self.key_hold.as_ref().is_some_and(|hold| percent != Some(u32::from(hold.repeat.current))) {
                    self.key_hold = None;
                }
                if let Some(percent) = percent {
                    self.state.volume = percent.min(100) as f32 / 100.0;
                }
            }
            if let Some(muted) = mixer.muted() { self.state.muted = muted; }
        }
    }

    fn update_error(&mut self, result: Result<(), String>) {
        self.state.error = result.err().or_else(|| (!self.active).then(|| "Waiting for the audio output…".into()));
    }

    fn refresh_devices(&mut self) {
        if let Some(devices) = audio::output_devices() && devices != *self.state.devices {
            self.state.devices = Arc::new(devices);
        }
        self.state.device_label = self.state.devices.iter().find(|device| device.name == self.state.target)
            .map(|device| device.label.clone())
            .unwrap_or_else(|| if self.state.target.is_empty() { "No output".into() } else { self.state.target.clone() });
    }

    fn save_settings(&mut self, save: Save) {
        if save == Save::Live {
            self.engine.apply_live(self.state.settings);
        } else {
            self.engine.apply(self.state.settings);
            if !self.state.target.is_empty() {
                audio::save_profile(&self.state.target, &self.state.settings, self.state.preset.as_deref());
            }
        }
    }

    fn edit_preset(&mut self, action: PresetAction, generation: u64) -> Result<PresetResult, String> {
        let result = match action {
            PresetAction::Save(name, settings) => PresetResult::Saved(self.store.save(&name, &settings)?, settings),
            PresetAction::Rename(from, name) => PresetResult::Renamed(self.store.rename(&from, &name)?),
            PresetAction::Delete(name) => { self.store.delete(&name)?; PresetResult::Deleted(name) }
            PresetAction::Export(name) => return self.store.export(&name, &audio::data_directory().join("exports")).map(PresetResult::Exported),
            PresetAction::Import(path) => PresetResult::Imported(self.store.import(&path)?),
        };
        self.state.presets = Arc::new(presets(&self.store));
        if generation == self.state.generation {
            match &result {
                PresetResult::Saved(name, _) | PresetResult::Renamed(name) => self.state.preset = Some(name.clone()),
                PresetResult::Deleted(_) => self.state.preset = None,
                PresetResult::Imported(preset) => {
                    self.state.preset = Some(preset.name.clone());
                    let level_db = self.state.settings.level_db;
                    let level_migration_db = self.state.settings.level_migration_db;
                    self.state.settings = preset.settings;
                    self.state.settings.level_db = level_db;
                    self.state.settings.level_migration_db = level_migration_db;
                    self.save_settings(Save::Profile);
                }
                PresetResult::Exported(_) => {}
            }
        }
        Ok(result)
    }

    fn publish_snapshot(&self) {
        let state = Arc::new(self.state.clone());
        *self.controller.shared.snapshot.lock().unwrap() = state;
    }

    fn write_state(&mut self, visual: &shell::Control) {
        let open = visual.open.load(Ordering::Relaxed);
        let (fps, spectrum) = self.controller.shared.pending.lock().unwrap().visual;
        let spotify = &self.state.spotify;
        self.controller.frame.read(&mut self.frame);
        let state = serde_json::json!({
            "open": open, "bypass": self.state.settings.bypass,
            "settings": self.state.settings,
            "engine": self.active, "output": self.state.target, "sources": self.engine.sources(),
            "chain": self.engine.chain_state(&self.frame, self.state.volume, self.state.muted),
            "error": self.state.error,
            "preset": self.state.preset, "level_db": self.state.settings.level_db,
            "level_warning": self.state.settings.level_migration_db.map(|db|
                format!("Legacy +{db:.1} dB trim was capped at 0 dB for safe Level migration.")),
            "limiter": self.state.settings.limiter, "limiting_db": self.frame.limiting,
            "level": self.frame.peak_hold, "solo": self.state.settings.solo, "clipping": self.frame.clipping,
            "volume": self.state.volume, "muted": self.state.muted, "fps": if open { fps.round() } else { 0.0 },
            "rate": self.state.rate, "channels": self.engine.channels(),
            "spotify": spotify.state.linked(), "spotify_track": spotify.state.track,
            "spotify_song": spotify.state.song, "spotify_actions": spotify.state.actions,
            "spotify_queue": spotify.state.queue,
            "spotify_context": spotify.state.context_name,
            "spotify_queue_error": spotify.state.queue_error,
            "spotify_active": spotify.state.active,
            "spotify_volume": spotify.state.volume, "spotify_playing": spotify.state.playing,
            "spotify_pending": spotify.pending, "spotify_error": spotify.error,
            "spectrum_view": if spectrum.is_empty() { "Stereo" } else { spectrum },
            "stereo_correlation": self.frame.correlation,
        });
        if let Ok(encoded) = serde_json::to_vec(&state) {
            let temporary = self.runtime.join("oureq.state.tmp");
            if std::fs::write(&temporary, encoded).is_ok() {
                let _ = std::fs::rename(temporary, self.runtime.join("oureq.state"));
            }
        }
    }
}

fn presets(store: &PresetStore) -> Vec<Preset> {
    let mut presets = builtin_presets();
    presets.extend(store.list());
    presets
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hold(key: VolumeKey, first: u8) -> KeyHold {
        KeyHold::new(KeyPress {
            key, step: 1, started: Instant::now(), held: Arc::new(AtomicBool::new(true)),
        }, 1, first)
    }

    #[test]
    fn only_routing_events_wake_graph_inspection() {
        for line in ["Event 'new' on sink #194", "Event 'remove' on sink-input #153",
                     "Event 'change' on server #-1", "Event 'change' on card #54"] {
            assert!(graph_event(line), "{line}");
        }
        // OurEQ's own pactl/pw-dump calls show up as client churn.
        for line in ["Event 'new' on client #212", "Event 'remove' on client #212",
                     "Event 'change' on source-output #147", "Event 'new' on module #31",
                     "Event 'change' on source #202", "garbage", ""] {
            assert!(!graph_event(line), "{line}");
        }
    }

    #[test]
    fn hold_cadence_stays_on_its_elapsed_time_grid_after_a_late_wake() {
        let mut hold = hold(VolumeKey::Up, 31).repeat;
        let start = hold.started;
        assert_eq!(hold.next, start + Duration::from_millis(240));
        let late = start + Duration::from_millis(370);
        let (percent, next) = hold.target(late);
        assert_eq!(percent, 33, "late holds cannot build a backlog of repeat writes");
        assert_eq!(next, start + Duration::from_micros(427_500));
        hold.current = percent;
        assert_eq!(hold.target(next).0, 35);
        let long = start + Duration::from_secs(60);
        hold.current = 98;
        assert_eq!(hold.target(long).0, 100);
        assert!(hold.target(long).1 > long);
    }

    #[test]
    fn shifted_hold_targets_five_percent_and_clamps_both_bounds() {
        for (direction, first, expected) in [(VolumeKey::Up, 92, 97), (VolumeKey::Down, 8, 3)] {
            let mut key = KeyRepeat::new(direction, 5, Instant::now(), first);
            assert_eq!(key.target(key.next).0, expected);
            key.current = expected;
            assert_eq!(key.target(key.next + HOLD_STEP).0,
                if direction == VolumeKey::Up { 100 } else { 0 });
        }
        assert_eq!(VolumeKey::Up.offset(99, 5), 100);
        assert_eq!(VolumeKey::Down.offset(1, 5), 0);
    }

    #[test]
    fn release_and_clamp_each_disable_repeats() {
        let mut key = hold(VolumeKey::Down, 1);
        assert!(key.active());
        assert_eq!(key.repeat.target(key.repeat.next).0, 0);
        key.repeat.current = 0;
        assert!(!key.active());
        let key = hold(VolumeKey::Up, 50);
        key.press.held.store(false, Ordering::Release);
        assert!(!key.active());
    }
}
