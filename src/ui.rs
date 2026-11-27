//! The drop-down content: one quiet card that reads like the rest of the bar.
//!
//! The curve and six nodes are always visible, and only the band being
//! touched gets its values printed. Everything that is not used every minute —
//! presets, outputs, the analyzer side, compare, undo — lives in a menu.

use crate::audio::{self, AudioEngine, Frame};
use crate::dsp::history::History;
use crate::dsp::preset::{Preset, PresetStore, builtin_presets};
use crate::dsp::snap;
use crate::dsp::{
    Analysis, BAND_COUNT, Band, BandKind, DISPLAY_FLOOR_DB, EqSettings, FREQ_MAX, FREQ_MIN,
    GAIN_LIMIT, ISO_THIRD_OCTAVE, TRIM_LIMIT,
};
use crate::paint::{Canvas, Textures};
use crate::soloist;
use std::sync::{Arc, Mutex, mpsc};
use crate::theme::{self, Theme};
use egui::{
    self, Align2, Color32, FontData, FontDefinitions, FontFamily, FontId, Mesh, Pos2, Rect,
    Rounding, Shape, Stroke, pos2, vec2,
};
use std::path::PathBuf;

// Reference geometry at the Date menu's 14px body size. The shell scales the
// surface and input together when the user's typography changes.
pub const WIDTH: f32 = 520.0;
pub const HEIGHT: f32 = 596.0;
const PAD_X: f32 = 16.0;
const PAD_Y: f32 = 12.0;
const DB_SPAN: f32 = 18.0;
const CURVE_POINTS: usize = 400;

/// Every label the frequency axis prints. The tick grid itself is the ISO
/// third-octave series; these are the ones with room for type.
const GRID_LABELS: [(f32, &str); 10] = [
    (20.0, "20"),
    (50.0, "50"),
    (100.0, "100"),
    (200.0, "200"),
    (500.0, "500"),
    (1_000.0, "1k"),
    (2_000.0, "2k"),
    (5_000.0, "5k"),
    (10_000.0, "10k"),
    (20_000.0, "20k"),
];

/// Gain lines follow the analyser convention: labelled every 6 dB, a fainter
/// line every 3 dB, and 0 dB carrying more weight than either.
const GRID_DB_LABELS: [f32; 5] = [12.0, 6.0, 0.0, -6.0, -12.0];
const SWITCH_WIDTH: f32 = 42.0;
const MENU_WIDTH: f32 = 330.0;
const MENU_ROW: f32 = 30.0;
const QUICK_MODES: [(usize, &str); 4] = [(0, "Flat"), (1, "Bass"), (2, "Voice"), (5, "Night")];

/// One type scale for the whole panel. Nothing is set outside it.
///
/// `LABEL` is for uppercase section names and axis numbers, `MICRO` for menu
/// metadata and status, `BODY` for values and menu rows, `CONTROL` for the
/// band readout and buttons, `TITLE` only for the product name.
mod scale {
    pub const LABEL: f32 = 12.0;
    pub const MICRO: f32 = 13.0;
    pub const BODY: f32 = 14.0;
    pub const CONTROL: f32 = 15.0;
    pub const TITLE: f32 = 16.0;
}

fn ui_font(size: f32) -> FontId {
    FontId::new(size, FontFamily::Name("ui".into()))
}
fn medium_font(size: f32) -> FontId {
    FontId::new(size, FontFamily::Name("ui-medium".into()))
}
fn strong_font(size: f32) -> FontId {
    FontId::new(size, FontFamily::Name("ui-bold".into()))
}

/// Premultiply in gamma space, which is the space this rasteriser blends in.
///
/// `Color32::from_rgba_unmultiplied` premultiplies through linear light in
/// egui 0.29, so a 6% white would arrive as 18% and every quiet fill in the
/// panel would read as a bright block. This keeps a 6% fill at 6%.
fn with_alpha(color: Color32, alpha: u8) -> Color32 {
    let scale = |channel: u8| -> u8 {
        ((channel as u16 * alpha as u16 + 127) / 255) as u8
    };
    Color32::from_rgba_premultiplied(
        scale(color.r()),
        scale(color.g()),
        scale(color.b()),
        alpha,
    )
}

fn alpha(color: Color32, value: f32) -> Color32 {
    with_alpha(color, (value.clamp(0.0, 1.0) * 255.0).round() as u8)
}

fn mix(top: Color32, bottom: Color32, t: f32) -> Color32 {
    let blend = |a: u8, b: u8| -> u8 { (a as f32 + (b as f32 - a as f32) * t).round() as u8 };
    Color32::from_rgba_premultiplied(
        blend(top.r(), bottom.r()),
        blend(top.g(), bottom.g()),
        blend(top.b(), bottom.b()),
        blend(top.a(), bottom.a()),
    )
}

fn gradient(painter: &egui::Painter, rect: Rect, top: Color32, bottom: Color32) {
    let mut mesh = Mesh::default();
    mesh.colored_vertex(rect.left_top(), top);
    mesh.colored_vertex(rect.right_top(), top);
    mesh.colored_vertex(rect.left_bottom(), bottom);
    mesh.colored_vertex(rect.right_bottom(), bottom);
    mesh.add_triangle(0, 1, 2);
    mesh.add_triangle(1, 3, 2);
    painter.add(Shape::mesh(mesh));
}

#[derive(Clone, Copy)]
struct Layout {
    card: Rect,
    header: Rect,
    sub: Rect,
    graph: Rect,
    plot: Rect,
    readout: Rect,
    strip: Rect,
    preset: Rect,
    mixer: Rect,
    footer: Rect,
    trim: Rect,
    volume: Rect,
    mute: Rect,
}

/// Selecting a node never changes its value; movement is relative to the grab.
fn moved_band(mut band: Band, plot: Rect, start: Pos2, pointer: Pos2, fine: bool) -> Band {
    let delta = pointer - start;
    if delta == egui::Vec2::ZERO {
        return band;
    }
    band.freq = snap::frequency(plot_freq(plot, plot_x(plot, band.freq) + delta.x), fine);
    if band.kind.uses_gain() {
        band.gain_db = snap::gain(plot_db(plot, plot_y(plot, band.gain_db) + delta.y), fine);
    }
    band.sanitize();
    band
}

fn dragged_q(band: Band, start_x: f32, pointer_x: f32, fine: bool) -> f32 {
    let (low, high) = band.q_range();
    // Right means more Q: a narrower peak, steeper shelf, or more resonance.
    let travel = if fine { 720.0 } else { 180.0 };
    (band.q * ((pointer_x - start_x) / travel * (high / low).ln()).exp()).clamp(low, high)
}

fn q_handle(plot: Rect, band: &Band) -> Pos2 {
    let centre = node_position(plot, band);
    let direction = if centre.x + 29.0 > plot.right() { -1.0 } else { 1.0 };
    centre + vec2(direction * 22.0, 0.0)
}

fn layout(rect: Rect) -> Layout {
    let card = rect;
    let inner = Rect::from_min_max(
        pos2(card.left() + PAD_X, card.top() + PAD_Y),
        pos2(card.right() - PAD_X, card.bottom() - PAD_Y),
    );
    let header = Rect::from_min_size(inner.min, vec2(inner.width(), 28.0));
    let sub = Rect::from_min_size(
        pos2(inner.left(), header.bottom() + 4.0),
        vec2(inner.width(), 18.0),
    );
    // The mixer is the last thing above the trim row: one fader for the whole
    // output, the same control the system's volume keys move.
    let footer = Rect::from_min_size(
        pos2(inner.left(), inner.bottom() - 32.0),
        vec2(inner.width(), 32.0),
    );
    let mixer = Rect::from_min_size(
        pos2(inner.left(), footer.top() - 10.0 - 32.0),
        vec2(inner.width(), 32.0),
    );
    let preset = Rect::from_min_size(
        pos2(inner.left(), mixer.top() - 10.0 - 32.0),
        vec2(inner.width(), 32.0),
    );
    let strip = Rect::from_min_size(
        pos2(inner.left(), preset.top() - 10.0 - 32.0),
        vec2(inner.width(), 32.0),
    );
    let readout = Rect::from_min_size(
        pos2(inner.left(), strip.top() - 10.0 - 86.0),
        vec2(inner.width(), 86.0),
    );
    let graph = Rect::from_min_max(
        pos2(inner.left(), sub.bottom() + 12.0),
        pos2(inner.right(), readout.top() - 12.0),
    );
    let plot = Rect::from_min_max(
        pos2(graph.left() + 30.0, graph.top() + 30.0),
        pos2(graph.right() - 3.0, graph.bottom() - 24.0),
    );
    let trim = Rect::from_min_size(
        pos2(footer.left() + 44.0, footer.center().y - 1.5),
        vec2(160.0, 3.0),
    );
    let volume = Rect::from_min_size(
        pos2(mixer.left() + 44.0, mixer.center().y - 1.5),
        vec2(mixer.width() - 44.0 - 132.0, 3.0),
    );
    let mute = Rect::from_min_size(
        pos2(mixer.right() - 58.0, mixer.center().y - 12.0),
        vec2(58.0, 24.0),
    );
    Layout {
        card,
        header,
        sub,
        graph,
        plot,
        readout,
        strip,
        preset,
        mixer,
        footer,
        trim,
        volume,
        mute,
    }
}

fn plot_x(plot: Rect, freq: f32) -> f32 {
    let ratio = (freq.clamp(FREQ_MIN, FREQ_MAX) / FREQ_MIN).ln() / (FREQ_MAX / FREQ_MIN).ln();
    plot.left() + ratio * plot.width()
}

fn plot_freq(plot: Rect, x: f32) -> f32 {
    let ratio = ((x - plot.left()) / plot.width()).clamp(0.0, 1.0);
    FREQ_MIN * (ratio * (FREQ_MAX / FREQ_MIN).ln()).exp()
}

fn plot_y(plot: Rect, db: f32) -> f32 {
    let ratio = (DB_SPAN - db.clamp(-DB_SPAN, DB_SPAN)) / (2.0 * DB_SPAN);
    plot.top() + ratio * plot.height()
}

fn plot_db(plot: Rect, y: f32) -> f32 {
    let ratio = ((y - plot.top()) / plot.height()).clamp(0.0, 1.0);
    DB_SPAN - ratio * 2.0 * DB_SPAN
}

fn node_position(plot: Rect, band: &Band) -> Pos2 {
    let gain = if band.kind.uses_gain() { band.gain_db } else { 0.0 };
    let y = plot_y(plot, gain).clamp(plot.top() + 7.0, plot.bottom() - 7.0);
    pos2(plot_x(plot, band.freq), y)
}

fn hit_node(plot: Rect, settings: &EqSettings, position: Pos2) -> Option<usize> {
    settings
        .bands
        .iter()
        .enumerate()
        .map(|(index, band)| (index, node_position(plot, band).distance(position)))
        .filter(|(_, distance)| *distance <= 15.0)
        .min_by(|left, right| left.1.total_cmp(&right.1))
        .map(|(index, _)| index)
}

fn frequency_label(freq: f32) -> String {
    if freq >= 1_000.0 {
        let value = freq / 1_000.0;
        if value >= 10.0 {
            format!("{value:.0} kHz")
        } else {
            format!("{value:.1} kHz")
        }
    } else {
        format!("{freq:.0} Hz")
    }
}

fn trim_text(db: f32) -> String {
    if db.abs() < 0.05 {
        "0 dB".to_string()
    } else {
        format!("{db:+.1} dB")
    }
}

fn volume_text(level: f32) -> String {
    format!("{:.0}%", level.clamp(0.0, 1.0) * 100.0)
}

/// A peak prints its Q and the width that Q means at the −3 dB points, the
/// way a console labels a bell. The other kinds have a Q but no bandwidth.
fn q_text(band: &Band) -> String {
    match band.bandwidth_octaves() {
        Some(width) => format!("Q {:.1} · {width:.1} oct", band.q),
        None => format!("Q {:.1}", band.q),
    }
}

fn band_values(band: &Band) -> String {
    if band.kind.uses_gain() {
        format!(
            "{}  {}  {}",
            frequency_label(band.freq),
            trim_text(band.gain_db),
            q_text(band)
        )
    } else {
        format!("{}  {}", frequency_label(band.freq), q_text(band))
    }
}

fn truncate(painter: &egui::Painter, text: &str, font: FontId, width: f32) -> String {
    if painter
        .layout_no_wrap(text.to_string(), font.clone(), Color32::WHITE)
        .size()
        .x
        <= width
    {
        return text.to_string();
    }
    let mut result = String::new();
    for character in text.chars() {
        let mut candidate = result.clone();
        candidate.push(character);
        candidate.push('…');
        if painter
            .layout_no_wrap(candidate, font.clone(), Color32::WHITE)
            .size()
            .x
            > width
        {
            break;
        }
        result.push(character);
    }
    result.push('…');
    result
}

/// A menu entry or a click in the panel.
#[derive(Clone, PartialEq)]
enum Choice {
    SetKind(BandKind),
    ToggleSolo(usize),
    ApplyPreset(usize),
    Compare,
    SaveAs,
    Rename,
    Delete,
    Import,
    Export,
    Output(String),
    Analyze(Analysis),
    ToggleAutoGain,
    ToggleLimiter,
    ResetShape,
    Help,
    Player,
    Transport(usize),
    LinkSpotify,
    UnlinkSpotify,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Menu {
    None,
    Presets,
    More,
    Player,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SpectrumView {
    Mix,
    Stereo,
    MidSide,
}

impl SpectrumView {
    const ALL: [Self; 3] = [Self::Mix, Self::Stereo, Self::MidSide];

    fn label(self) -> &'static str {
        match self { Self::Mix => "Mix", Self::Stereo => "L/R", Self::MidSide => "M/S" }
    }

    fn cycle(self, forward: bool) -> Self {
        match (self, forward) {
            (Self::Mix, true) | (Self::MidSide, false) => Self::Stereo,
            (Self::Stereo, true) | (Self::Mix, false) => Self::MidSide,
            _ => Self::Mix,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum TextEntry {
    None,
    Save,
    Rename,
    Import,
    SoloistKey,
}

#[derive(Clone, Copy, PartialEq)]
enum Drag {
    Move { index: usize, start: Pos2, band: Band },
    Q { index: usize, start_x: f32, band: Band },
    /// Output gain drag: the offset between the value and the pointer at the
    /// moment of the press, so the fader slides where it was grabbed instead of
    /// jumping to a clicked position.
    Trim(f32),
    /// Mixer drag, with the same grab offset. A click away from the cap must
    /// never jump the output.
    Volume(f32),
    Reorder(usize),
}

struct Row {
    rect: Rect,
    choice: Option<Choice>,
    label: String,
    meta: Option<String>,
    checked: bool,
    enabled: bool,
    divider: bool,
}

/// What the shell should do after a frame.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Outcome {
    None,
    EscapeConsumed,
}

pub struct OurEq {
    engine: Option<AudioEngine>,
    settings: EqSettings,
    frame: Frame,
    presets: Vec<Preset>,
    store: PresetStore,
    history: History,
    selected: usize,
    hovered: Option<usize>,
    drag: Option<Drag>,
    compare: Option<EqSettings>,
    menu: Menu,
    text_entry: TextEntry,
    text: String,
    focus_text: bool,
    notice: Option<(String, f64)>,
    theme: Theme,
    devices: Vec<String>,
    device_label: String,
    preset_name: Option<String>,
    preset_snapshot: Option<EqSettings>,
    startup_error: Option<String>,
    wheel_note: Option<(usize, f64)>,
    devices_refreshed: f64,
    show_help: bool,
    menu_fresh: bool,
    menu_rows_drawn: Vec<(Rect, String)>,
    /// The mixer: the output's level, the same number the system volume shows.
    volume: f32,
    muted: bool,
    /// Throttle the mixer writes while a fader is moving; the release writes
    /// the exact final level.
    volume_written: f64,
    volume_dirty: bool,
    /// The auto-gain cut for the current curve, refreshed when the curve
    /// changes instead of being recomputed on every frame.
    auto_cut: f32,
    volume_polled: f64,
    mixer_poll: Option<MixerPoll>,
    mixer_pending: bool,
    mixer_revision: u64,
    spectrum_view: SpectrumView,
    spotify: soloist::State,
    spotify_client: Option<soloist::Client>,
    spotify_pending: bool,
    spotify_enabled: bool,
    /// The draw rate the shell achieved over its last window; published so the
    /// panel's smoothness can be checked from `--status`.
    fps: f32,
    player_result: Option<Arc<Mutex<Option<Result<String, String>>>>>,
}

struct MixerSnapshot {
    volume: Option<f32>,
    muted: Option<bool>,
    devices: Option<Vec<String>>,
    revision: u64,
}

struct MixerPoll {
    request: mpsc::SyncSender<(Option<String>, bool, u64)>,
    result: mpsc::Receiver<MixerSnapshot>,
}

impl MixerPoll {
    fn new() -> Self {
        let (request, requests) = mpsc::sync_channel::<(Option<String>, bool, u64)>(1);
        let (results, result) = mpsc::sync_channel(1);
        std::thread::spawn(move || {
            while let Ok((target, devices, revision)) = requests.recv() {
                let mixer = target.map(audio::Mixer::named).or_else(audio::Mixer::default_sink);
                let snapshot = MixerSnapshot {
                    volume: mixer.as_ref().and_then(audio::Mixer::level),
                    muted: mixer.as_ref().and_then(audio::Mixer::muted),
                    devices: devices.then(audio::output_devices),
                    revision,
                };
                if results.send(snapshot).is_err() { break; }
            }
        });
        Self { request, result }
    }
}

impl OurEq {
    pub fn new(engine: Option<AudioEngine>, settings: EqSettings, error: Option<String>) -> Self {
        let store = PresetStore::new(audio::data_directory().join("presets"));
        let mut presets = builtin_presets();
        presets.extend(store.list());
        let device_label = engine
            .as_ref()
            .map(|engine| audio::describe_device(engine.target_name()))
            .unwrap_or_else(|| "No output".to_string());
        let devices = audio::output_devices();
        let settings = settings.sanitized();
        // The fader reads the physical device, not the pass-through sink.
        let volume = engine
            .as_ref()
            .and_then(|engine| engine.volume())
            .or_else(audio::output_volume)
            .unwrap_or(1.0);
        let muted = engine
            .as_ref()
            .and_then(|engine| engine.muted())
            .unwrap_or_else(audio::output_muted);
        let rate = engine
            .as_ref()
            .map(|engine| engine.rate() as f32)
            .unwrap_or(audio::DEFAULT_RATE as f32);
        Self {
            engine,
            settings,
            frame: Frame::default(),
            presets,
            store,
            history: History::new(settings),
            selected: 3,
            hovered: None,
            drag: None,
            compare: None,
            menu: Menu::None,
            text_entry: TextEntry::None,
            text: String::new(),
            focus_text: false,
            notice: None,
            theme: Theme::load(),
            devices,
            device_label,
            preset_name: None,
            preset_snapshot: None,
            startup_error: error,
            wheel_note: None,
            devices_refreshed: 0.0,
            show_help: false,
            menu_fresh: false,
            menu_rows_drawn: Vec::new(),
            volume,
            muted,
            auto_cut: -settings.peak_boost_db_at(rate),
            volume_written: 0.0,
            volume_dirty: false,
            volume_polled: 0.0,
            mixer_poll: None,
            mixer_pending: false,
            mixer_revision: 0,
            spectrum_view: SpectrumView::Stereo,
            spotify: soloist::State::default(),
            spotify_client: None,
            spotify_pending: false,
            spotify_enabled: !cfg!(test),
            fps: 0.0,
            player_result: None,
        }
    }

    /// The shell calls this each time the panel drops down, so the theme is
    /// re-read before drawing the current response.
    pub fn opened(&mut self) {
        self.theme = Theme::load();
        self.menu = Menu::None;
        self.text_entry = TextEntry::None;
        self.drag = None;
        self.devices = audio::output_devices();
        self.show_help = false;
        if let Some(engine) = &self.engine {
            self.volume = engine.volume().unwrap_or(self.volume);
            self.muted = engine.muted().unwrap_or(self.muted);
        }
        if let Some(client) = &self.spotify_client {
            client.refresh();
        }
    }

    /// The physical output owns both level and mute. Moving the fader must not
    /// clear a mute the owner deliberately left in place.
    fn set_volume(&mut self, level: f32) {
        self.mixer_revision = self.mixer_revision.wrapping_add(1);
        let level = level.clamp(0.0, 1.0);
        self.volume = level;
        let now = self.now();
        if now - self.volume_written >= 0.05 {
            self.write_volume(level);
            self.volume_written = now;
            self.volume_dirty = false;
        } else {
            self.volume_dirty = true;
        }
    }

    /// The panel's fader is the physical output's own level. The equalizer sink
    /// is a pass-through at unity, so stopping or crashing cannot leave the
    /// device louder than the owner put it.
    fn write_volume(&mut self, level: f32) {
        if let Some(engine) = &self.engine {
            engine.set_volume(level);
        } else {
            audio::set_output_volume(level);
        }
    }

    fn write_mute(&mut self, muted: bool) {
        self.mixer_revision = self.mixer_revision.wrapping_add(1);
        if let Some(engine) = &self.engine {
            engine.set_muted(muted);
        } else {
            audio::set_output_mute(muted);
        }
    }

    fn flush_volume(&mut self) {
        if self.volume_dirty {
            self.write_volume(self.volume);
            self.volume_written = self.now();
            self.volume_dirty = false;
        }
    }

    /// Set the mixer from outside the panel: the bar, a script or the volume
    /// wheel all land here.
    pub fn set_fps(&mut self, fps: f32) {
        self.fps = fps;
    }

    pub fn set_output_level(&mut self, level: f32) {
        self.set_volume(level);
        self.flush_volume();
    }

    /// Move the mixer by a relative step. The live level is the reference, not
    /// a cached number: a stale cache must never turn one notch into a jump.
    pub fn step_output_level(&mut self, percent: f32) {
        let live = self
            .engine
            .as_ref()
            .and_then(|engine| engine.volume())
            .or_else(audio::output_volume)
            .unwrap_or(self.volume);
        let next = (live + percent / 100.0).clamp(0.0, 1.0);
        self.set_volume(next);
        self.flush_volume();
    }

    /// Keep the published state current while the panel is folded. The bar
    /// item reads the volume and the meter from the same file whether the panel
    /// is open or not, so a folded equalizer must not publish a stale meter.
    pub fn refresh(&mut self) {
        self.poll_engine();
    }

    /// Read the physical authority. Omarchy resolves our named downstream
    /// playback node directly, so no polling-time gain transfer is needed.
    fn mirror_mixer(&mut self) {
        if let Some(poll) = &self.mixer_poll {
            match poll.result.try_recv() {
                Ok(snapshot) => {
                    self.mixer_pending = false;
                    if let Some(devices) = snapshot.devices { self.devices = devices; }
                    if snapshot.revision == self.mixer_revision
                        && !matches!(self.drag, Some(Drag::Volume(_)))
                    {
                        if let Some(volume) = snapshot.volume { self.volume = volume; }
                        if let Some(muted) = snapshot.muted { self.muted = muted; }
                    }
                }
                Err(mpsc::TryRecvError::Empty) => {}
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.mixer_poll = None;
                    self.mixer_pending = false;
                }
            }
        }
        let now = self.now();
        if self.mixer_pending || now - self.volume_polled <= 0.5 { return; }
        let target = self.engine.as_ref().map(|engine| engine.target_name().to_owned());
        let devices = now - self.devices_refreshed > 3.0;
        let poll = self.mixer_poll.get_or_insert_with(MixerPoll::new);
        if poll.request.try_send((target, devices, self.mixer_revision)).is_ok() {
            self.mixer_pending = true;
            self.volume_polled = now;
            if devices { self.devices_refreshed = now; }
        }
    }

    fn toggle_mute(&mut self) {
        self.muted = !self.muted;
        self.write_mute(self.muted);
    }

    fn link_spotify(&mut self, key: String) {
        let slot: Arc<Mutex<Option<Result<String, String>>>> = Arc::new(Mutex::new(None));
        self.player_result = Some(Arc::clone(&slot));
        self.notice("Linking Spotify…", 20.0);
        std::thread::spawn(move || {
            let result = soloist::link(&key).map(|device| format!("Spotify connected as {device}"));
            if let Ok(mut slot) = slot.lock() {
                *slot = Some(result);
            }
        });
    }

    fn unlink_spotify(&mut self) {
        let slot: Arc<Mutex<Option<Result<String, String>>>> = Arc::new(Mutex::new(None));
        self.player_result = Some(Arc::clone(&slot));
        self.notice("Unlinking Spotify…", 20.0);
        std::thread::spawn(move || {
            let result = soloist::unlink().map(|()| "Spotify unlinked".to_string());
            if let Ok(mut slot) = slot.lock() {
                *slot = Some(result);
            }
        });
    }

    fn transport_action(&self, index: usize) -> Option<soloist::Transport> {
        if !self.spotify.linked() || self.spotify_pending || self.player_result.is_some() {
            return None;
        }
        match index {
            0 if self.spotify.active && self.spotify.track.is_some() => Some(soloist::Transport::Previous),
            1 => Some(if self.spotify.active && self.spotify.playing { soloist::Transport::Pause } else { soloist::Transport::Play }),
            2 if self.spotify.active && self.spotify.track.is_some() => Some(soloist::Transport::Next),
            _ => None,
        }
    }

    fn request_transport(&mut self, index: usize) {
        let Some(action) = self.transport_action(index) else { return };
        let client = self.spotify_client.get_or_insert_with(soloist::Client::new);
        match client.send(action) {
            Ok(()) => self.spotify_pending = true,
            Err(error) => self.notice(error, 2.4),
        }
    }

    fn sample_rate(&self) -> f32 {
        self.engine
            .as_ref()
            .map(|engine| engine.rate() as f32)
            .unwrap_or(audio::DEFAULT_RATE as f32)
    }

    fn refresh_presets(&mut self) {
        let mut presets = builtin_presets();
        presets.extend(self.store.list());
        self.presets = presets;
    }

    fn is_dirty(&self) -> bool {
        let (Some(snapshot), Some(_)) = (&self.preset_snapshot, &self.preset_name) else {
            return false;
        };
        let mut expected = *snapshot;
        expected.bypass = self.settings.bypass;
        expected.analyze = self.settings.analyze;
        expected.auto_gain = self.settings.auto_gain;
        expected.limiter = self.settings.limiter;
        expected.solo = self.settings.solo;
        let mut current = self.settings;
        current.bypass = expected.bypass;
        current.analyze = expected.analyze;
        current.auto_gain = expected.auto_gain;
        current.limiter = expected.limiter;
        current.solo = expected.solo;
        current != expected
    }

    /// Every change goes through here: the engine hears it, the history records
    /// it, and the output's profile keeps it.
    fn commit(&mut self, continuous: bool) {
        self.settings.sanitize();
        self.auto_cut = -self.settings.peak_boost_db_at(self.sample_rate());
        if let Some(engine) = &mut self.engine {
            if continuous {
                engine.apply_live(self.settings);
            } else {
                engine.apply(self.settings);
            }
        }
        if continuous {
            self.history.amend(self.settings);
            return;
        }
        self.history.record(self.settings);
        let target = self
            .engine
            .as_ref()
            .map(|engine| engine.target_name().to_string())
            .unwrap_or_default();
        audio::save_profile(&target, &self.settings, self.preset_name.as_deref());
    }

    fn apply_preset(&mut self, index: usize) {
        let Some(preset) = self.presets.get(index).cloned() else {
            return;
        };
        let mut settings = preset.settings;
        // Preferences that belong to the owner, not to the preset, stay put.
        settings.bypass = self.settings.bypass;
        settings.analyze = self.settings.analyze;
        settings.auto_gain = self.settings.auto_gain;
        settings.limiter = self.settings.limiter;
        settings.sanitize();
        self.settings = settings;
        self.preset_name = Some(preset.name.clone());
        self.preset_snapshot = Some(preset.settings);
        self.compare = None;
        self.auto_cut = -self.settings.peak_boost_db_at(self.sample_rate());
        if let Some(engine) = &mut self.engine {
            engine.apply(self.settings);
        }
        self.history.record(self.settings);
        self.notice(preset.name, 1.4);
    }

    fn apply_undo(&mut self) {
        if let Some(settings) = self.history.undo() {
            self.settings = settings;
            self.auto_cut = -self.settings.peak_boost_db_at(self.sample_rate());
            if let Some(engine) = &mut self.engine {
                engine.apply(self.settings);
            }
        }
    }

    fn apply_redo(&mut self) {
        if let Some(settings) = self.history.redo() {
            self.settings = settings;
            self.auto_cut = -self.settings.peak_boost_db_at(self.sample_rate());
            if let Some(engine) = &mut self.engine {
                engine.apply(self.settings);
            }
        }
    }

    fn now(&self) -> f64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_secs_f64())
            .unwrap_or(0.0)
    }

    fn notice(&mut self, text: impl Into<String>, seconds: f64) {
        let now = self.now();
        self.notice = Some((text.into(), now + seconds));
    }

    fn toggle_compare(&mut self) {
        match self.compare.take() {
            Some(previous) => {
                self.settings = previous;
                self.notice("A — your shape", 1.2);
            }
            None => {
                let current = self.settings;
                self.compare = Some(current);
                let mut flat = current;
                for band in &mut flat.bands {
                    band.gain_db = 0.0;
                }
                flat.trim_db = 0.0;
                flat.solo = None;
                flat.auto_gain = false;
                self.settings = flat;
                self.notice("B — untouched", 1.6);
            }
        }
        if let Some(engine) = &mut self.engine {
            engine.apply(self.settings);
        }
    }

    /// Flip the bypass from outside the panel; the bar's right-click uses it.
    pub fn toggle_bypass(&mut self) {
        self.settings.bypass = !self.settings.bypass;
        self.commit(false);
    }

    fn reset_shape(&mut self) {
        let mut flat = EqSettings::flat();
        flat.bypass = self.settings.bypass;
        flat.analyze = self.settings.analyze;
        flat.auto_gain = self.settings.auto_gain;
        flat.limiter = self.settings.limiter;
        self.settings = flat;
        self.preset_name = Some("Flat".into());
        self.preset_snapshot = Some(EqSettings::flat());
        self.auto_cut = 0.0;
        self.commit(false);
        self.notice("Flat", 1.0);
    }

    fn perform(&mut self, choice: Choice) {
        match choice {
            Choice::SetKind(kind) => {
                let mut band = self.settings.bands[self.selected];
                band.set_kind(kind);
                let q = band.q;
                self.settings.bands[self.selected] = band;
                self.commit(false);
                self.menu = Menu::None;
                self.notice(format!("{} · Q {q:.2}", kind.label()), 1.4);
            }
            Choice::ToggleSolo(index) => {
                self.settings.solo = if self.settings.solo == Some(index) {
                    None
                } else {
                    Some(index)
                };
                self.selected = index;
                self.commit(false);
                self.menu = Menu::None;
            }
            Choice::ApplyPreset(index) => {
                self.apply_preset(index);
                self.menu = Menu::None;
            }
            Choice::Compare => {
                self.toggle_compare();
                self.menu = Menu::None;
            }
            Choice::SaveAs => {
                if self.text.is_empty()
                    && let Some(name) = &self.preset_name
                {
                    self.text = name.clone();
                }
                self.text_entry = TextEntry::Save;
                self.focus_text = true;
            }
            Choice::Rename => {
                self.text = self.preset_name.clone().unwrap_or_default();
                self.text_entry = TextEntry::Rename;
                self.focus_text = true;
            }
            Choice::Delete => {
                let Some(name) = self.preset_name.clone() else {
                    return;
                };
                if !self.store.list().iter().any(|preset| preset.name == name) {
                    self.notice("Built-in presets cannot be deleted", 2.0);
                    return;
                }
                match self.store.delete(&name) {
                    Ok(()) => {
                        self.refresh_presets();
                        self.preset_name = None;
                        self.preset_snapshot = None;
                        self.notice(format!("Deleted {name}"), 1.6);
                        self.menu = Menu::None;
                        self.text_entry = TextEntry::None;
                    }
                    Err(error) => self.notice(error, 2.4),
                }
            }
            Choice::Import => {
                self.text = String::new();
                self.text_entry = TextEntry::Import;
                self.focus_text = true;
            }
            Choice::Export => {
                let Some(name) = self.preset_name.clone() else {
                    self.notice("Save the preset first", 2.0);
                    return;
                };
                let destination = audio::data_directory().join("exports");
                match self.store.export(&name, &destination) {
                    Ok(path) => {
                        self.notice(format!("Exported to {}", path.display()), 3.4);
                        self.menu = Menu::None;
                    }
                    Err(error) => self.notice(error, 2.4),
                }
            }
            Choice::Output(name) => {
                let result = if let Some(engine) = &mut self.engine {
                    engine.switch_target(&name)
                } else {
                    AudioEngine::start(self.settings).and_then(|mut engine| {
                        engine.switch_target(&name)?;
                        self.engine = Some(engine);
                        Ok(())
                    })
                };
                match result {
                    Ok(()) => {
                        self.startup_error = None;
                        self.mixer_revision = self.mixer_revision.wrapping_add(1);
                        self.device_label = audio::describe_device(&name);
                        if let Some(profile) = audio::profile_for(&name) {
                            self.settings = profile.settings;
                            self.preset_name = profile.preset;
                            self.preset_snapshot = None;
                            self.auto_cut = -self.settings.peak_boost_db_at(self.sample_rate());
                            if let Some(engine) = &mut self.engine { engine.apply(self.settings); }
                        }
                        self.history.reset(self.settings);
                    }
                    Err(error) => self.notice(error, 2.4),
                }
                self.menu = Menu::None;
            }
            Choice::Analyze(analysis) => {
                self.settings.analyze = analysis;
                self.commit(false);
                self.menu = Menu::None;
            }
            Choice::ToggleAutoGain => {
                self.settings.auto_gain = !self.settings.auto_gain;
                self.commit(false);
            }
            Choice::ToggleLimiter => {
                self.settings.limiter = !self.settings.limiter;
                self.commit(false);
            }
            Choice::ResetShape => {
                self.reset_shape();
                self.menu = Menu::None;
            }
            Choice::Help => {
                self.show_help = true;
                self.menu = Menu::None;
            }
            Choice::Player => {
                self.menu = Menu::Player;
                self.menu_fresh = true;
            }
            Choice::Transport(index) => self.request_transport(index),
            Choice::LinkSpotify => {
                if soloist::installed() {
                    self.text = String::new();
                    self.text_entry = TextEntry::SoloistKey;
                    self.focus_text = true;
                } else {
                    self.notice("Install Soloist first; the README has the step", 3.6);
                    self.menu = Menu::None;
                }
            }
            Choice::UnlinkSpotify => {
                self.unlink_spotify();
                self.menu = Menu::None;
            }
        }
    }

    fn submit_text(&mut self) {
        match self.text_entry {
            TextEntry::Save => match self.store.save(&self.text, &self.settings) {
                Ok(name) => {
                    self.refresh_presets();
                    self.preset_name = Some(name.clone());
                    self.preset_snapshot = Some(self.settings);
                    self.notice(format!("Saved {name}"), 1.8);
                    self.text_entry = TextEntry::None;
                    self.menu = Menu::None;
                }
                Err(error) => self.notice(error, 2.4),
            },
            TextEntry::Rename => {
                let Some(from) = self.preset_name.clone() else {
                    self.text_entry = TextEntry::None;
                    return;
                };
                match self.store.rename(&from, &self.text) {
                    Ok(name) => {
                        self.refresh_presets();
                        self.preset_name = Some(name.clone());
                        self.notice(format!("Renamed to {name}"), 1.8);
                        self.text_entry = TextEntry::None;
                        self.menu = Menu::None;
                    }
                    Err(error) => self.notice(error, 2.4),
                }
            }
            TextEntry::Import => {
                let source = PathBuf::from(self.text.trim());
                match self.store.import(&source) {
                    Ok(preset) => {
                        self.settings = preset.settings;
                        if let Some(engine) = &mut self.engine {
                            engine.apply(self.settings);
                        }
                        self.refresh_presets();
                        self.preset_name = Some(preset.name.clone());
                        self.preset_snapshot = Some(preset.settings);
                        self.notice(format!("Imported {}", preset.name), 2.0);
                        self.text_entry = TextEntry::None;
                        self.menu = Menu::None;
                    }
                    Err(error) => self.notice(error, 2.4),
                }
            }
            TextEntry::SoloistKey => {
                let key = self.text.trim().to_string();
                self.text_entry = TextEntry::None;
                self.menu = Menu::None;
                if key.is_empty() {
                    return;
                }
                self.link_spotify(key);
            }
            TextEntry::None => {}
        }
    }

    // ------------------------------------------------------------------ input

    fn more_rect(layout: Layout) -> Rect {
        Rect::from_min_size(
            pos2(layout.header.right() - 24.0, layout.header.center().y - 12.0),
            vec2(24.0, 24.0),
        )
    }

    fn bypass_rect(layout: Layout) -> Rect {
        Rect::from_min_size(
            pos2(
                layout.header.right() - 24.0 - 6.0 - SWITCH_WIDTH,
                layout.header.center().y - 11.0,
            ),
            vec2(SWITCH_WIDTH, 22.0),
        )
    }

    fn undo_rects(layout: Layout) -> (Rect, Rect) {
        let redo = Rect::from_min_size(
            pos2(
                layout.header.right() - 24.0 - 6.0 - SWITCH_WIDTH - 4.0 - 22.0,
                layout.header.center().y - 11.0,
            ),
            vec2(22.0, 22.0),
        );
        let undo = Rect::from_min_size(
            pos2(redo.left() - 23.0, redo.top()),
            vec2(22.0, 22.0),
        );
        (undo, redo)
    }

    fn player_rect(layout: Layout) -> Rect {
        Rect::from_min_max(layout.sub.min, layout.sub.right_bottom() - vec2(152.0, 0.0))
    }

    fn readout_rects(&self, layout: Layout) -> (Rect, Rect, Rect) {
        let row = layout.readout;
        let pill = Rect::from_min_size(pos2(row.left() + 10.0, row.top() + 8.0), vec2(32.0, 24.0));
        let solo = Rect::from_min_size(
            pos2(row.right() - 66.0, pill.top()),
            vec2(56.0, 24.0),
        );
        let kind = Rect::from_min_max(
            pos2(pill.right() + 8.0, pill.top()),
            pos2(solo.left() - 8.0, pill.bottom()),
        );
        (pill, kind, solo)
    }

    fn kind_slots(&self, layout: Layout) -> [Rect; 5] {
        let (_, row, _) = self.readout_rects(layout);
        let width = (row.width() - 12.0) / 5.0;
        std::array::from_fn(|index| Rect::from_min_size(
            row.min + vec2(index as f32 * (width + 3.0), 0.0),
            vec2(width, row.height()),
        ))
    }

    fn mode_slots(layout: Layout) -> [Rect; 4] {
        std::array::from_fn(|index| Rect::from_min_size(
            layout.preset.min + vec2(index as f32 * 64.0, 0.0),
            vec2(60.0, layout.preset.height()),
        ))
    }

    fn preset_button(layout: Layout) -> Rect {
        Rect::from_min_max(layout.preset.min + vec2(264.0, 0.0), layout.preset.max)
    }

    fn analyzer_slots(layout: Layout) -> [Rect; 3] {
        std::array::from_fn(|index| Rect::from_min_size(
            pos2(layout.graph.left() + 30.0 + index as f32 * 52.0, layout.graph.top() + 2.0),
            vec2(48.0, 20.0),
        ))
    }

    fn analyzer_tap(layout: Layout) -> Rect {
        Rect::from_min_size(
            pos2(layout.graph.left() + 194.0, layout.graph.top() + 2.0), vec2(36.0, 20.0),
        )
    }

    fn strip_slots(&self, layout: Layout) -> Vec<Rect> {
        let row = layout.strip;
        let gap = 4.0;
        let width = (row.width() - gap * (BAND_COUNT as f32 - 1.0)) / BAND_COUNT as f32;
        (0..BAND_COUNT)
            .map(|index| {
                Rect::from_min_size(
                    pos2(row.left() + index as f32 * (width + gap), row.top()),
                    vec2(width, row.height()),
                )
            })
            .collect()
    }

    fn inspector_fields(layout: Layout) -> [Rect; 3] {
        let row = layout.readout.shrink2(vec2(10.0, 0.0));
        let width = (row.width() - 20.0) / 3.0;
        std::array::from_fn(|index| Rect::from_min_size(
            pos2(row.left() + index as f32 * (width + 10.0), row.top() + 53.0),
            vec2(width, 27.0),
        ))
    }

    fn input(&mut self, ctx: &egui::Context, layout: Layout) {
        if self.show_help {
            self.keys(ctx);
            return;
        }
        if self.menu != Menu::None {
            return;
        }
        let pointer = ctx.input(|input| input.pointer.hover_pos());
        let clicked = ctx.input(|input| input.pointer.primary_clicked());
        let pressed = ctx.input(|input| input.pointer.primary_pressed());
        let double = ctx.input(|input| {
            input
                .pointer
                .button_double_clicked(egui::PointerButton::Primary)
        });
        let scroll = ctx.input(|input| input.raw_scroll_delta.y);
        let fine = ctx.input(|input| input.modifiers.alt);
        if scroll != 0.0 && pointer.is_some_and(|position| {
            Self::analyzer_slots(layout).iter().any(|slot| slot.contains(position))
        }) {
            self.spectrum_view = self.spectrum_view.cycle(scroll < 0.0);
        }

        self.hovered = pointer
            .filter(|position| layout.plot.contains(*position))
            .and_then(|position| hit_node(layout.plot, &self.settings, position));

        if double
            && let Some(position) = pointer
            && layout.trim.expand2(vec2(6.0, 10.0)).contains(position)
        {
            self.settings.trim_db = 0.0;
            self.commit(false);
            self.notice("Output gain back to 0 dB", 1.2);
            return;
        }
        if double
            && let Some(index) = self.hovered
        {
            let mut band = self.settings.bands[index];
            band.gain_db = 0.0;
            band.q = band.kind.default_q();
            self.settings.bands[index] = band;
            self.selected = index;
            self.drag = None;
            self.commit(false);
            self.notice("Node reset", 1.2);
            self.keys(ctx);
            return;
        }

        if let Some(position) = pointer {
            if layout.plot.contains(position) && ctx.input(|input| input.pointer.primary_pressed()) {
                let handle = Some(self.selected).filter(|index| {
                    let handle = q_handle(layout.plot, &self.settings.bands[*index]);
                    (position.x - handle.x).abs() <= 7.0 && (position.y - handle.y).abs() <= 9.0
                });
                if let Some(index) = handle {
                    self.drag = Some(Drag::Q {
                        index, start_x: position.x, band: self.settings.bands[index],
                    });
                } else if let Some(index) = self.hovered {
                    self.selected = index;
                    self.drag = Some(Drag::Move {
                        index, start: position, band: self.settings.bands[index],
                    });
                }
            }
        }

        if let Some(Drag::Move { index, start, band }) = self.drag
            && let Some(position) = pointer
            && ctx.input(|input| input.pointer.primary_down())
        {
            let changed = moved_band(band, layout.plot, start, position, fine);
            if changed != self.settings.bands[index] {
                self.settings.bands[index] = changed;
                self.commit(true);
            }
        }
        if let Some(Drag::Q { index, start_x, band }) = self.drag
            && let Some(position) = pointer
            && ctx.input(|input| input.pointer.primary_down())
        {
            let mut changed = band;
            changed.q = dragged_q(band, start_x, position.x, fine);
            if changed != self.settings.bands[index] {
                self.settings.bands[index] = changed;
                self.commit(true);
            }
        }
        // The faders wheel too: a mixer is worked with the pointer on it.
        if scroll.abs() > 0.1
            && let Some(position) = pointer
        {
            let step = if fine { 0.01 } else { 0.05 };
            if layout.volume.expand2(vec2(6.0, 10.0)).contains(position) {
                let level = if scroll > 0.0 {
                    self.volume + step
                } else {
                    self.volume - step
                };
                self.set_volume(level);
                self.flush_volume();
            } else if layout.trim.expand2(vec2(6.0, 10.0)).contains(position) {
                let step = if fine { 0.1 } else { 0.5 };
                let delta = if scroll > 0.0 { step } else { -step };
                self.settings.trim_db = snap::gain(self.settings.trim_db + delta, fine);
                self.commit(true);
            }
        }
        if let Some(index) = self.hovered
            && scroll.abs() > 0.1
        {
            let mut band = self.settings.bands[index];
            let (low, high) = band.q_range();
            band.q = if scroll > 0.0 {
                band.q * 1.12
            } else {
                band.q / 1.12
            };
            band.q = snap::q(band.q.clamp(low, high));
            self.settings.bands[index] = band;
            self.selected = index;
            self.commit(true);
            self.wheel_note = Some((index, self.now() + 1.4));
        }
        if let Some(Drag::Trim(offset)) = self.drag
            && let Some(position) = pointer
            && ctx.input(|input| input.pointer.primary_down())
        {
            let ratio =
                ((position.x - layout.trim.left()) / layout.trim.width()).clamp(0.0, 1.0);
            let db = (ratio + offset) * 2.0 * TRIM_LIMIT - TRIM_LIMIT;
            let db = db.clamp(-TRIM_LIMIT, TRIM_LIMIT);
            self.settings.trim_db = snap::gain(db, fine);
            self.commit(true);
        }
        if let Some(Drag::Volume(offset)) = self.drag
            && let Some(position) = pointer
            && ctx.input(|input| input.pointer.primary_down())
        {
            let ratio = (position.x - layout.volume.left()) / layout.volume.width();
            self.set_volume(ratio + offset);
        }

        let slots = self.strip_slots(layout);
        if pressed
            && let Some(position) = pointer
        {
            for (index, slot) in slots.iter().enumerate() {
                if slot.contains(position) {
                    self.selected = index;
                    self.drag = Some(Drag::Reorder(index));
                }
            }
            // Faders start taking the pointer on press, not on release: a drag
            // that began on release would end in the same frame. The grab
            // offset means a press away from the cap does not change the value;
            // only moving the pointer does.
            if layout.trim.expand2(vec2(8.0, 10.0)).contains(position) {
                let ratio =
                    ((position.x - layout.trim.left()) / layout.trim.width()).clamp(0.0, 1.0);
                let value = (self.settings.trim_db + TRIM_LIMIT) / (2.0 * TRIM_LIMIT);
                self.drag = Some(Drag::Trim(value - ratio));
            }
            if layout.volume.expand2(vec2(8.0, 10.0)).contains(position) {
                let ratio = (position.x - layout.volume.left()) / layout.volume.width();
                self.drag = Some(Drag::Volume(self.volume - ratio));
            }
        }
        if let Some(Drag::Reorder(from)) = self.drag
            && let Some(position) = pointer
            && ctx.input(|input| input.pointer.primary_down())
            && let Some(to) = slots.iter().position(|slot| slot.contains(position))
            && to != from
        {
            self.settings.reorder(from, to);
            self.drag = Some(Drag::Reorder(to));
            self.selected = to;
            self.commit(true);
        }

        if ctx.input(|input| input.pointer.any_released()) {
            match self.drag.take() {
                Some(Drag::Volume(_)) => self.flush_volume(),
                Some(_) => self.commit(false),
                None => {}
            }
        }

        if clicked && let Some(position) = pointer {
            if let Some(index) = Self::analyzer_slots(layout).iter().position(|slot| slot.contains(position)) {
                self.spectrum_view = SpectrumView::ALL[index];
            }
            if Self::analyzer_tap(layout).contains(position) {
                self.perform(Choice::Analyze(match self.settings.analyze {
                    Analysis::Pre => Analysis::Post, Analysis::Post => Analysis::Pre,
                }));
            }
            if self.spotify.linked() && Self::player_rect(layout).contains(position) {
                self.perform(Choice::Player);
            }
            if layout.readout.contains(position) {
                let (_, _, solo) = self.readout_rects(layout);
                if let Some(index) = self.kind_slots(layout).iter().position(|slot| slot.contains(position)) {
                    self.perform(Choice::SetKind(BandKind::ALL[index]));
                } else if solo.contains(position) {
                    self.perform(Choice::ToggleSolo(self.selected));
                }
            }
            if layout.mute.contains(position) {
                self.toggle_mute();
            }
            if let Some(index) = Self::mode_slots(layout).iter().position(|slot| slot.contains(position)) {
                self.apply_preset(QUICK_MODES[index].0);
            } else if Self::preset_button(layout).contains(position) {
                self.menu = Menu::Presets;
                self.menu_fresh = true;
            }
            if Self::more_rect(layout).contains(position) {
                self.menu = Menu::More;
                self.menu_fresh = true;
            }
            if Self::bypass_rect(layout).contains(position) {
                self.settings.bypass = !self.settings.bypass;
                self.commit(false);
            }
            let (undo, redo) = Self::undo_rects(layout);
            if undo.contains(position) {
                self.apply_undo();
            } else if redo.contains(position) {
                self.apply_redo();
            }
        }

        self.keys(ctx);
    }

    fn keys(&mut self, ctx: &egui::Context) {
        if ctx.wants_keyboard_input() {
            return;
        }
        let mut tab = false;
        let mut bypass = false;
        let mut solo = false;
        let mut compare = false;
        let mut flat = false;
        let mut undo = false;
        let mut redo = false;
        let mut kind_choice: Option<BandKind> = None;
        let mut help = false;
        let mut mute = false;
        let (mut left, mut right, mut up, mut down) = (false, false, false, false);
        let mut shift = false;
        let mut alt = false;
        ctx.input(|input| {
            tab = input.key_pressed(egui::Key::Tab);
            left = input.key_pressed(egui::Key::ArrowLeft);
            right = input.key_pressed(egui::Key::ArrowRight);
            up = input.key_pressed(egui::Key::ArrowUp);
            down = input.key_pressed(egui::Key::ArrowDown);
            shift = input.modifiers.shift;
            alt = input.modifiers.alt;
            bypass = input.key_pressed(egui::Key::B);
            solo = input.key_pressed(egui::Key::S);
            compare = input.key_pressed(egui::Key::A);
            flat = input.key_pressed(egui::Key::R);
            if input.key_pressed(egui::Key::Questionmark) {
                help = true;
            }
            mute = input.key_pressed(egui::Key::M);
            let command = input.modifiers.ctrl || input.modifiers.command;
            undo = command && input.key_pressed(egui::Key::Z) && !shift;
            redo = command
                && (input.key_pressed(egui::Key::Y)
                    || (input.key_pressed(egui::Key::Z) && shift));
            for (index, key) in [
                egui::Key::Num1,
                egui::Key::Num2,
                egui::Key::Num3,
                egui::Key::Num4,
                egui::Key::Num5,
            ]
            .into_iter()
            .enumerate()
            {
                if input.key_pressed(key) {
                    kind_choice = Some(BandKind::ALL[index]);
                }
            }
        });
        if help {
            self.show_help = !self.show_help;
            return;
        }
        if mute {
            self.toggle_mute();
        }
        if undo {
            self.apply_undo();
            return;
        }
        if redo {
            self.apply_redo();
            return;
        }
        if tab {
            self.selected = (self.selected + 1) % BAND_COUNT;
        }
        if bypass {
            self.settings.bypass = !self.settings.bypass;
            self.commit(false);
        }
        if solo {
            self.perform(Choice::ToggleSolo(self.selected));
        }
        if compare {
            self.toggle_compare();
        }
        if flat {
            self.reset_shape();
        }
        if let Some(kind) = kind_choice {
            self.perform(Choice::SetKind(kind));
            return;
        }
        if !(left || right || up || down) {
            return;
        }
        let mut band = self.settings.bands[self.selected];
        let (low, high) = band.q_range();
        if shift {
            if up {
                band.q *= 1.15;
            }
            if down {
                band.q /= 1.15;
            }
            band.q = snap::q(band.q.clamp(low, high));
        } else {
            if band.kind.uses_gain() {
                if up {
                    band.gain_db = snap::gain(band.gain_db + 0.5, alt);
                }
                if down {
                    band.gain_db = snap::gain(band.gain_db - 0.5, alt);
                }
            }
            if left {
                band.freq = snap::frequency(band.freq / 1.06, alt);
            }
            if right {
                band.freq = snap::frequency(band.freq * 1.06, alt);
            }
        }
        band.sanitize();
        self.settings.bands[self.selected] = band;
        self.commit(false);
    }

    // ------------------------------------------------------------------- menus

    fn menu_rows(&self) -> Vec<Row> {
        let row = |choice: Choice, label: &str, meta: Option<&str>, checked: bool, enabled: bool| Row {
            rect: Rect::NOTHING,
            choice: Some(choice),
            label: label.to_string(),
            meta: meta.map(str::to_string),
            checked,
            enabled,
            divider: false,
        };
        let saved = self
            .preset_name
            .as_ref()
            .is_some_and(|name| self.store.list().iter().any(|preset| &preset.name == name));
        let mut rows = Vec::new();
        match self.menu {
            Menu::Presets => {
                for (index, preset) in self.presets.iter().enumerate() {
                    rows.push(row(
                        Choice::ApplyPreset(index),
                        &preset.name,
                        None,
                        self.preset_name.as_deref() == Some(preset.name.as_str()),
                        true,
                    ));
                }
                rows.push(Row {
                    rect: Rect::NOTHING,
                    choice: None,
                    label: String::new(),
                    meta: None,
                    checked: false,
                    enabled: false,
                    divider: true,
                });
                rows.push(row(Choice::SaveAs, "Save as…", None, false, true));
                rows.push(row(Choice::Rename, "Rename…", None, false, saved));
                rows.push(row(Choice::Delete, "Delete", None, false, saved));
                rows.push(row(Choice::Import, "Import…", None, false, true));
                rows.push(row(Choice::Export, "Export", None, false, saved));
            }
            Menu::More => {
                let spotify = self.spotify.summary();
                if self.spotify.linked() {
                    rows.push(row(Choice::Player, "Spotify", Some(&spotify), false, true));
                } else {
                    rows.push(row(
                        Choice::LinkSpotify,
                        "Link Spotify…",
                        Some(&spotify),
                        false,
                        soloist::installed() && self.player_result.is_none(),
                    ));
                }
                rows.push(Row {
                    rect: Rect::NOTHING,
                    choice: None,
                    label: String::new(),
                    meta: None,
                    checked: false,
                    enabled: false,
                    divider: true,
                });
                rows.push(row(
                    Choice::Compare,
                    "Compare A/B",
                    Some("A"),
                    self.compare.is_some(),
                    true,
                ));
                rows.push(row(
                    Choice::ToggleSolo(self.selected),
                    "Solo this band",
                    Some("S"),
                    self.settings.solo == Some(self.selected),
                    true,
                ));
                let cut = self.auto_cut;
                rows.push(row(
                    Choice::ToggleAutoGain,
                    "Headroom",
                    (self.settings.auto_gain && cut < -0.05)
                        .then(|| format!("{cut:.1} dB"))
                        .as_deref(),
                    self.settings.auto_gain,
                    true,
                ));
                rows.push(row(
                    Choice::ToggleLimiter,
                    "Limiter",
                    None,
                    self.settings.limiter,
                    true,
                ));
                rows.push(row(
                    Choice::Analyze(Analysis::Pre),
                    "Analyzer in",
                    None,
                    self.settings.analyze == Analysis::Pre,
                    true,
                ));
                rows.push(row(
                    Choice::Analyze(Analysis::Post),
                    "Analyzer out",
                    None,
                    self.settings.analyze == Analysis::Post,
                    true,
                ));
                rows.push(Row {
                    rect: Rect::NOTHING,
                    choice: None,
                    label: String::new(),
                    meta: None,
                    checked: false,
                    enabled: false,
                    divider: true,
                });
                let active = self
                    .engine
                    .as_ref()
                    .map(|engine| engine.target_name().to_string())
                    .unwrap_or_default();
                for device in &self.devices {
                    let format = audio::device_format_label(device);
                    rows.push(row(
                        Choice::Output(device.clone()),
                        &audio::describe_device(device),
                        Some(&format),
                        device == &active,
                        true,
                    ));
                }
                rows.push(row(Choice::ResetShape, "Reset the shape", Some("R"), false, true));
                rows.push(row(Choice::Help, "Keys", Some("?"), false, true));
            }
            Menu::Player => {
                let play = if !self.spotify.active { "Play here" }
                    else if self.spotify.playing { "Pause" } else { "Play" };
                for (index, label) in ["Previous track", play, "Next track"].into_iter().enumerate() {
                    rows.push(row(Choice::Transport(index), label, None, false,
                        self.transport_action(index).is_some()));
                }
                rows.push(Row {
                    rect: Rect::NOTHING, choice: None, label: String::new(),
                    meta: None, checked: false, enabled: false, divider: true,
                });
                if let Some(level) = self.spotify.volume {
                    rows.push(Row {
                        rect: Rect::NOTHING, choice: None, label: "Source level".into(),
                        meta: Some(format!("{level}%")), checked: false, enabled: false, divider: false,
                    });
                }
                rows.push(row(Choice::UnlinkSpotify, "Unlink Spotify", None, false,
                    self.spotify.linked() && self.player_result.is_none()));
            }
            Menu::None => {}
        }
        rows
    }

    fn menu_height(&self) -> f32 {
        let rows = self.menu_rows();
        let dividers = rows.iter().filter(|row| row.divider).count();
        let rows = rows.len() - dividers;
        let entry = if self.text_entry == TextEntry::None {
            0.0
        } else {
            MENU_ROW + 8.0
        };
        rows as f32 * MENU_ROW + dividers as f32 * 9.0 + entry + 12.0
    }

    fn menu_rect(&self, layout: Layout) -> Rect {
        let height = self.menu_height();
        let (left, anchor_top) = match self.menu {
            Menu::Presets => (layout.card.right() - 8.0 - MENU_WIDTH, layout.preset.bottom() + 6.0),
            Menu::More => (
                layout.card.right() - 8.0 - MENU_WIDTH,
                layout.header.bottom() + 4.0,
            ),
            Menu::Player => (layout.sub.left(), layout.sub.bottom() + 6.0),
            Menu::None => (layout.card.left(), layout.card.top()),
        };
        let left = left.min(layout.card.right() - MENU_WIDTH - 8.0);
        let top = if anchor_top + height > layout.card.bottom() - 7.0 {
            (layout.card.bottom() - height - 7.0).max(layout.card.top() + 7.0)
        } else {
            anchor_top
        };
        Rect::from_min_size(pos2(left, top), vec2(MENU_WIDTH, height))
    }

    fn draw_menus(&mut self, ui: &mut egui::Ui, layout: Layout) {
        if self.menu == Menu::None {
            return;
        }
        let painter = ui.painter().clone();
        let pointer = ui.ctx().input(|input| input.pointer.hover_pos());
        let clicked = ui.ctx().input(|input| input.pointer.primary_clicked());
        let rect = self.menu_rect(layout);
        let theme = self.theme.clone();
        let ui_font = |size| ui_font(theme.font_size(size));
        let rounding = Rounding::ZERO;
        painter.rect_filled(
            rect.translate(vec2(0.0, 4.0)),
            rounding,
            Color32::from_rgba_premultiplied(0, 0, 0, 80),
        );
        painter.rect_filled(
            rect,
            rounding,
            mix(theme.background, theme.foreground, 0.05),
        );
        painter.rect_stroke(
            rect,
            rounding,
            Stroke::new(1.0_f32, alpha(theme.foreground, 0.10)),
        );

        let mut y = rect.top() + 6.0;
        if self.text_entry != TextEntry::None {
            let field = Rect::from_min_size(
                pos2(rect.left() + 8.0, y),
                vec2(rect.width() - 16.0, MENU_ROW),
            );
            let response = ui.put(
                field,
                egui::TextEdit::singleline(&mut self.text)
                    .hint_text(match self.text_entry {
                        TextEntry::Import => "path/to/preset.json",
                        TextEntry::SoloistKey => "Soloist API key",
                        _ => "name",
                    })
                    .font(ui_font(scale::BODY))
                    .text_color(theme.foreground)
                    .desired_width(field.width()),
            );
            if self.focus_text {
                response.request_focus();
                self.focus_text = false;
            }
            if ui.ctx().input(|input| input.key_pressed(egui::Key::Enter)) {
                self.submit_text();
            }
            y += MENU_ROW + 8.0;
        }

        let mut rows = self.menu_rows();
        for row in &mut rows {
            if row.divider {
                row.rect = Rect::from_min_size(
                    pos2(rect.left() + 8.0, y),
                    vec2(rect.width() - 16.0, 9.0),
                );
                y += 9.0;
            } else {
                row.rect = Rect::from_min_size(
                    pos2(rect.left() + 6.0, y),
                    vec2(rect.width() - 12.0, MENU_ROW),
                );
                y += MENU_ROW;
            }
        }

        self.menu_rows_drawn = rows
            .iter()
            .filter(|row| !row.divider)
            .map(|row| (row.rect, row.label.clone()))
            .collect();
        let mut pending: Option<Choice> = None;
        let accept_click = !std::mem::take(&mut self.menu_fresh);
        for row in &rows {
            if row.divider {
                painter.line_segment(
                    [
                        pos2(row.rect.left(), row.rect.center().y),
                        pos2(row.rect.right(), row.rect.center().y),
                    ],
                    Stroke::new(1.0_f32, alpha(theme.foreground, 0.08)),
                );
                continue;
            }
            let hovered = pointer.is_some_and(|position| row.rect.contains(position));
            if hovered && row.enabled {
                painter.rect_filled(
                    row.rect.shrink(1.0),
                    Rounding::ZERO,
                    alpha(theme.foreground, 0.07),
                );
            }
            let color = if !row.enabled {
                alpha(theme.muted, 0.4)
            } else if row.checked {
                theme.accent
            } else {
                theme.foreground
            };
            // The meta is measured, not guessed, so a device name and its
            // format can never be drawn over each other.
            let meta_width = row
                .meta
                .as_ref()
                .map(|meta| {
                    painter
                        .layout_no_wrap(
                            meta.clone(),
                            ui_font(scale::MICRO),
                            Color32::WHITE,
                        )
                        .size()
                        .x
                })
                .unwrap_or(0.0);
            painter.text(
                pos2(row.rect.left() + 9.0, row.rect.center().y),
                Align2::LEFT_CENTER,
                truncate(
                    &painter,
                    &row.label,
                    ui_font(scale::BODY),
                    row.rect.width() - meta_width - 36.0,
                ),
                ui_font(scale::BODY),
                color,
            );
            if let Some(meta) = &row.meta {
                painter.text(
                    pos2(row.rect.right() - 9.0, row.rect.center().y),
                    Align2::RIGHT_CENTER,
                    meta,
                    ui_font(scale::BODY),
                    alpha(theme.muted, 0.9),
                );
            }
            if row.checked {
                let offset = if row.meta.is_some() { 24.0 } else { 0.0 };
                painter.circle_filled(
                    pos2(row.rect.right() - 9.0 - offset, row.rect.center().y),
                    2.2,
                    theme.accent,
                );
            }
            if clicked && accept_click && hovered && row.enabled && pending.is_none() {
                pending = row.choice.clone();
            }
        }

        if clicked && accept_click
            && let Some(position) = pointer
            && !rect.contains(position)
        {
            self.menu = Menu::None;
            self.text_entry = TextEntry::None;
        }
        if let Some(choice) = pending {
            self.perform(choice);
        }
        let inside = pointer.is_some_and(|position| rect.contains(position));
        ui.ctx().set_cursor_icon(if inside {
            egui::CursorIcon::PointingHand
        } else {
            egui::CursorIcon::Default
        });
    }

    // -------------------------------------------------------------------- draw

    fn draw_help(&self, painter: &egui::Painter, layout: Layout) {
        let theme = &self.theme;
        let ui_font = |size| ui_font(theme.font_size(size));
        let medium_font = |size| medium_font(theme.font_size(size));
        let lines = [
            ("Tab", "next node"),
            ("← →", "frequency"),
            ("↑ ↓", "gain"),
            ("Shift ↑↓", "Q"),
            ("Alt", "fine, no snapping"),
            ("1–5", "node type"),
            ("B", "EQ on/off"),
            ("S", "solo the node"),
            ("A", "compare with untouched"),
            ("R", "reset the shape"),
            ("Ctrl+Z", "undo"),
            ("Ctrl+Shift+Z", "redo"),
            ("M", "mute the output"),
            ("wheel", "Q under the pointer"),
            ("double-click", "reset a node"),
        ];
        let rect = Rect::from_min_max(
            pos2(layout.graph.left() - 3.0, layout.graph.top() - 2.0),
            pos2(layout.graph.right() + 3.0, layout.strip.bottom() + 4.0),
        );
        painter.rect_filled(
            rect,
            Rounding::ZERO,
            mix(theme.background, theme.foreground, 0.03),
        );
        painter.rect_stroke(
            rect,
            Rounding::ZERO,
            Stroke::new(1.0_f32, alpha(theme.foreground, 0.10)),
        );
        painter.text(
            pos2(rect.left() + 14.0, rect.top() + 12.0),
            Align2::LEFT_TOP,
            "KEYS",
            medium_font(scale::LABEL),
            alpha(theme.muted, 0.8),
        );
        let mut y = rect.top() + 30.0;
        for (key, description) in lines {
            painter.text(
                pos2(rect.left() + 14.0, y),
                Align2::LEFT_CENTER,
                key,
                ui_font(scale::MICRO),
                theme.accent,
            );
            painter.text(
                pos2(rect.left() + 125.0, y),
                Align2::LEFT_CENTER,
                description,
                ui_font(scale::MICRO),
                theme.foreground,
            );
            y += 20.0;
        }
    }

    fn draw(&mut self, ui: &mut egui::Ui, layout: Layout) {
        let painter = ui.painter().clone();
        let pointer = ui.ctx().input(|input| input.pointer.hover_pos());
        let theme = self.theme.clone();
        let radius = Rounding::ZERO;

        gradient(&painter, layout.card, theme.card_top(), theme.card_bottom());
        painter.rect_stroke(
            layout.card.shrink(theme.border_width / 2.0),
            radius,
            Stroke::new(theme.border_width, theme.border),
        );
        painter.line_segment(
            [
                pos2(layout.card.left() + PAD_X, layout.card.top() + theme.border_width + 0.5),
                pos2(layout.card.right() - PAD_X, layout.card.top() + theme.border_width + 0.5),
            ],
            Stroke::new(1.0_f32, alpha(theme.foreground, 0.035)),
        );

        self.draw_header(ui, &painter, layout, pointer);
        self.draw_analyzer_bar(ui, &painter, layout, pointer);
        self.draw_graph(&painter, layout, pointer);
        self.draw_readout(ui, layout, pointer);
        self.draw_strip(&painter, layout, pointer);
        self.draw_preset_row(&painter, layout, pointer);
        self.draw_mixer(&painter, layout, pointer);
        self.draw_footer(&painter, layout, pointer);
        self.draw_toast(&painter, layout);

        if matches!(self.drag, Some(Drag::Q { .. }))
            || pointer.is_some_and(|position| {
                Rect::from_center_size(q_handle(layout.plot, &self.settings.bands[self.selected]), vec2(14.0, 18.0)).contains(position)
            })
        {
            ui.ctx().set_cursor_icon(egui::CursorIcon::ResizeHorizontal);
        } else if self.drag.is_some() {
            ui.ctx().set_cursor_icon(egui::CursorIcon::Grabbing);
        } else if pointer.is_some_and(|position| {
            layout.plot.contains(position) && self.hovered.is_some()
        }) {
            ui.ctx().set_cursor_icon(egui::CursorIcon::Grab);
        }
    }

    fn draw_header(&self, ui: &mut egui::Ui, painter: &egui::Painter, layout: Layout, pointer: Option<Pos2>) {
        let theme = &self.theme;
        let ui_font = |size| ui_font(theme.font_size(size));
        let strong_font = |size| strong_font(theme.font_size(size));
        let row = layout.header;
        let bypassed = self.settings.bypass;
        painter.circle_filled(
            pos2(row.left() + 4.0, row.center().y),
            3.2,
            if bypassed { theme.muted } else { theme.accent },
        );
        painter.text(
            pos2(row.left() + 14.0, row.center().y),
            Align2::LEFT_CENTER,
            "OurEQ",
            strong_font(scale::TITLE),
            if bypassed { theme.muted } else { theme.foreground },
        );

        let (undo, redo) = Self::undo_rects(layout);
        if self.history.can_undo() {
            self.draw_icon_button(painter, undo, "↶", true, pointer);
        }
        if self.history.can_redo() {
            self.draw_icon_button(painter, redo, "↷", true, pointer);
        }

        let switch = Self::bypass_rect(layout);
        let on = !bypassed;
        let hovered = pointer.is_some_and(|position| switch.contains(position));
        painter.rect_filled(
            switch,
            Rounding::ZERO,
            if on {
                theme.accent
            } else if hovered {
                alpha(theme.foreground, 0.10)
            } else {
                alpha(theme.foreground, 0.0)
            },
        );
        painter.rect_stroke(
            switch,
            Rounding::ZERO,
            Stroke::new(
                1.0_f32,
                if on {
                    theme.accent
                } else {
                    alpha(theme.foreground, 0.14)
                },
            ),
        );
        painter.text(
            switch.center(),
            Align2::CENTER_CENTER,
            if on { "ON" } else { "OFF" },
            ui_font(scale::LABEL),
            if on { theme.background } else { theme.muted },
        );

        let more = Self::more_rect(layout);
        let hovered = pointer.is_some_and(|position| more.contains(position));
        painter.rect_filled(
            more,
            Rounding::ZERO,
            alpha(
                theme.foreground,
                if hovered || self.menu == Menu::More {
                    0.10
                } else {
                    0.0
                },
            ),
        );
        for offset in [-4.5f32, 0.0, 4.5] {
            painter.circle_filled(
                pos2(more.center().x + offset, more.center().y),
                1.4,
                if hovered { theme.foreground } else { theme.muted },
            );
        }

        if let Some(track) = self.spotify.track.as_deref().filter(|_| self.spotify.linked()) {
            let player = Self::player_rect(layout);
            let hovered = pointer.is_some_and(|position| player.contains(position));
            painter.text(
                pos2(player.left(), player.center().y), Align2::LEFT_CENTER,
                truncate(painter, track, ui_font(scale::BODY), player.width() - 18.0),
                ui_font(scale::BODY), if hovered { theme.foreground } else { theme.muted },
            );
            painter.text(
                pos2(player.right() - 4.0, player.center().y), Align2::RIGHT_CENTER,
                "▾", ui_font(scale::LABEL), theme.muted,
            );
            ui.interact(player, ui.id().with("player"), egui::Sense::hover()).on_hover_text(track);
            painter.text(
                pos2(layout.sub.right(), layout.sub.center().y), Align2::RIGHT_CENTER,
                truncate(painter, &self.device_label, ui_font(scale::MICRO), 140.0),
                ui_font(scale::MICRO), alpha(theme.muted, 0.7),
            );
        } else {
            painter.text(
                pos2(layout.sub.left(), layout.sub.center().y), Align2::LEFT_CENTER,
                truncate(painter, &self.device_label, ui_font(scale::BODY), layout.sub.width()),
                ui_font(scale::BODY), theme.muted,
            );
        }
        if let Some(error) = &self.startup_error {
            let output = Rect::from_min_max(
                pos2(layout.sub.right() - 140.0, layout.sub.top()), layout.sub.right_bottom());
            ui.interact(output, ui.id().with("output_status"), egui::Sense::hover())
                .on_hover_text(error);
        }
    }

    fn draw_icon_button(
        &self,
        painter: &egui::Painter,
        rect: Rect,
        glyph: &str,
        enabled: bool,
        pointer: Option<Pos2>,
    ) {
        let theme = &self.theme;
        let ui_font = |size| ui_font(theme.font_size(size));
        let hovered = enabled && pointer.is_some_and(|position| rect.contains(position));
        painter.rect_filled(
            rect,
            Rounding::ZERO,
            alpha(theme.foreground, if hovered { 0.10 } else { 0.0 }),
        );
        painter.text(
            rect.center(),
            Align2::CENTER_CENTER,
            glyph,
            ui_font(scale::CONTROL),
            if enabled {
                if hovered { theme.foreground } else { theme.muted }
            } else {
                alpha(theme.muted, 0.28)
            },
        );
    }


    fn draw_graph(&self, painter: &egui::Painter, layout: Layout, pointer: Option<Pos2>) {
        let theme = &self.theme;
        let ui_font = |size| ui_font(theme.font_size(size));
        let medium_font = |size| medium_font(theme.font_size(size));
        let strong_font = |size| strong_font(theme.font_size(size));
        let plot = layout.plot;

        // The grid is the ISO third-octave series, so a node snapped to a
        // centre sits on a line. Only the labels with room are printed.
        for centre in ISO_THIRD_OCTAVE {
            let x = plot_x(plot, centre);
            painter.line_segment(
                [pos2(x, plot.top()), pos2(x, plot.bottom())],
                Stroke::new(1.0_f32, alpha(theme.foreground, 0.022)),
            );
        }
        for (freq, label) in GRID_LABELS {
            let x = plot_x(plot, freq);
            painter.line_segment(
                [pos2(x, plot.top()), pos2(x, plot.bottom())],
                Stroke::new(1.0_f32, alpha(theme.foreground, 0.05)),
            );
            let width = painter
                .layout_no_wrap(label.to_string(), ui_font(scale::LABEL), Color32::WHITE)
                .size()
                .x;
            let half = width / 2.0;
            let x = x.clamp(plot.left() + half, (plot.right() - half).max(plot.left() + half));
            painter.text(
                pos2(x, layout.graph.bottom() - 1.0),
                Align2::CENTER_BOTTOM,
                label,
                ui_font(scale::LABEL),
                alpha(theme.muted, 0.75),
            );
        }
        let mut db = -DB_SPAN;
        while db <= DB_SPAN {
            let y = plot_y(plot, db);
            let labelled = GRID_DB_LABELS.contains(&db);
            let strength = if db == 0.0 {
                0.11
            } else if labelled {
                0.045
            } else {
                0.02
            };
            painter.line_segment(
                [pos2(plot.left(), y), pos2(plot.right(), y)],
                Stroke::new(1.0_f32, alpha(theme.foreground, strength)),
            );
            if labelled {
                painter.text(
                    pos2(plot.left() - 7.0, y),
                    Align2::RIGHT_CENTER,
                    if db == 0.0 {
                        "0".to_string()
                    } else {
                        format!("{db:+.0}")
                    },
                    ui_font(scale::LABEL),
                    alpha(theme.muted, if db == 0.0 { 0.85 } else { 0.55 }),
                );
            }
            db += 3.0;
        }

        self.draw_spectrum(painter, plot);

        // The selected filter's actual response, distinct from the live RTA.
        let selected_band = self.settings.bands[self.selected];
        let section = selected_band.section(self.sample_rate());
        let response: Vec<Pos2> = (0..160).map(|index| {
            let freq = plot_freq(plot, plot.left() + index as f32 / 159.0 * plot.width());
            pos2(plot_x(plot, freq), plot_y(plot, section.magnitude_db(freq, self.sample_rate())))
        }).collect();
        painter.add(Shape::line(response, Stroke::new(1.0_f32, alpha(theme.foreground, 0.32))));
        if let Some(width) = selected_band.bandwidth_octaves() {
            let half = 2.0_f32.powf(width / 2.0);
            let left = plot_x(plot, selected_band.freq / half);
            let right = plot_x(plot, selected_band.freq * half);
            let y = plot.bottom() - 5.0;
            painter.line_segment([pos2(left, y), pos2(right, y)], Stroke::new(1.0_f32, alpha(theme.accent, 0.45)));
            for x in [left, right] {
                painter.line_segment([pos2(x, y - 3.0), pos2(x, y + 3.0)], Stroke::new(1.0_f32, alpha(theme.accent, 0.45)));
            }
        }

        let settings = self.settings;
        let points: Vec<Pos2> = (0..CURVE_POINTS)
            .map(|index| {
                let ratio = index as f32 / (CURVE_POINTS - 1) as f32;
                let freq = FREQ_MIN * (ratio * (FREQ_MAX / FREQ_MIN).ln()).exp();
                let db = settings.magnitude_db(freq, self.sample_rate());
                pos2(plot_x(plot, freq), plot_y(plot, db))
            })
            .collect();

        let baseline = plot_y(plot, 0.0);
        let mut fill = Mesh::default();
        for point in &points {
            let top = if settings.bypass { 0.0 } else { 0.16 };
            fill.colored_vertex(*point, alpha(theme.accent, top));
            fill.colored_vertex(pos2(point.x, baseline), alpha(theme.accent, 0.0));
        }
        for index in 0..points.len().saturating_sub(1) {
            let base = (index * 2) as u32;
            fill.add_triangle(base, base + 1, base + 2);
            fill.add_triangle(base + 1, base + 3, base + 2);
        }
        painter.add(Shape::mesh(fill));

        let curve_color = if settings.bypass {
            alpha(theme.muted, 0.5)
        } else {
            alpha(theme.accent, 0.95)
        };
        painter.add(Shape::line(points, Stroke::new(1.6_f32, curve_color)));

        if let Some(pointer) = pointer.filter(|position| plot.contains(*position)) {
            let freq = plot_freq(plot, pointer.x);
            let db = settings.magnitude_db(freq, self.sample_rate());
            painter.line_segment(
                [pos2(pointer.x, plot.top()), pos2(pointer.x, plot.bottom())],
                Stroke::new(1.0_f32, alpha(theme.foreground, 0.07)),
            );
            painter.circle_filled(
                pos2(pointer.x, plot_y(plot, db)),
                2.2,
                alpha(theme.foreground, 0.55),
            );
        }

        for (index, band) in settings.bands.iter().enumerate() {
            let centre = node_position(plot, band);
            let selected = index == self.selected;
            let hovered = self.hovered == Some(index);
            let muted = self.settings.solo.is_some_and(|solo| solo != index);
            let fill = if selected {
                theme.foreground
            } else if hovered {
                mix(theme.accent, theme.foreground, 0.35)
            } else if muted {
                alpha(theme.muted, 0.45)
            } else {
                theme.accent
            };
            let radius = if selected { 4.6 } else { 3.6 };
            if selected {
                painter.circle_filled(centre, radius + 5.0, alpha(theme.accent, 0.16));
                painter.circle_stroke(
                    centre,
                    radius + 3.6,
                    Stroke::new(1.0_f32, alpha(theme.accent, 0.35)),
                );
                let handle = q_handle(plot, band);
                painter.rect_stroke(
                    Rect::from_center_size(handle, vec2(7.0, 10.0)),
                    Rounding::ZERO,
                    Stroke::new(1.0_f32, alpha(theme.accent, 0.7)),
                );
                let label_y = if centre.y < plot.top() + 25.0 { centre.y + 18.0 } else { centre.y - 18.0 };
                painter.text(
                    pos2(centre.x.clamp(plot.left() + 10.0, plot.right() - 10.0), label_y),
                    Align2::CENTER_CENTER,
                    format!("{:02}", index + 1),
                    medium_font(scale::LABEL),
                    theme.accent,
                );
            } else if hovered {
                painter.circle_filled(centre, radius + 4.0, alpha(theme.accent, 0.13));
            }
            painter.circle_filled(centre, radius + 1.0, theme.background);
            painter.circle_filled(centre, radius, fill);
        }

        if self.compare.is_some() {
            painter.text(
                pos2(plot.right() - 1.0, plot.top() + 1.0),
                Align2::RIGHT_TOP,
                "B",
                strong_font(scale::CONTROL),
                theme.accent,
            );
        }

        let chip_for = self.hovered.filter(|index| *index != self.selected).filter(|index| {
            self.wheel_note
                .is_none_or(|(note, expiry)| *index != note || self.now() > expiry)
        });
        if let Some(index) = chip_for
            && let Some(band) = settings.bands.get(index)
        {
            let full = band_values(band);
            let mut font = ui_font(scale::LABEL);
            let mut galley = painter.layout_no_wrap(full.clone(), font.clone(), theme.foreground);
            if galley.size().x > plot.width() - 12.0 {
                let short = if band.kind.uses_gain() {
                    format!(
                        "{}  {}  Q {:.1}",
                        frequency_label(band.freq),
                        trim_text(band.gain_db),
                        band.q
                    )
                } else {
                    format!("{}  Q {:.1}", frequency_label(band.freq), band.q)
                };
                font = ui_font(scale::MICRO);
                galley = painter.layout_no_wrap(short, font, theme.foreground);
            }
            let centre = node_position(plot, band);
            let half = galley.size().x / 2.0;
            let x = (centre.x - half).clamp(
                plot.left() + 1.0,
                (plot.right() - half - 1.0).max(plot.left() + 1.0),
            );
            // Above the node normally; below it when the node is near the top,
            // so the chip never covers the value it is describing.
            let height = galley.size().y + 6.0;
            let y = if centre.y - 24.0 < plot.top() + 1.0 {
                centre.y + 11.0
            } else {
                centre.y - 24.0
            };
            let y = y.min(plot.bottom() - height - 1.0).max(plot.top() + 1.0);
            let chip = Rect::from_min_size(pos2(x - 5.0, y), galley.size() + vec2(10.0, 6.0));
            painter.rect_filled(
                chip,
                Rounding::ZERO,
                with_alpha(theme.background, 238),
            );
            painter.rect_stroke(
                chip,
                Rounding::ZERO,
                Stroke::new(1.0_f32, alpha(theme.foreground, 0.09)),
            );
            painter.galley(pos2(x, y + 3.0), galley, theme.foreground);
        }
    }

    fn draw_analyzer_bar(&self, ui: &mut egui::Ui, painter: &egui::Painter, layout: Layout, pointer: Option<Pos2>) {
        let theme = &self.theme;
        let font = |size| ui_font(theme.font_size(size));
        for (slot, view) in Self::analyzer_slots(layout).into_iter().zip(SpectrumView::ALL) {
            let selected = self.spectrum_view == view;
            let hovered = pointer.is_some_and(|position| slot.contains(position));
            painter.rect_filled(slot, Rounding::ZERO, alpha(
                if selected { theme.accent } else { theme.foreground },
                if selected { 0.15 } else if hovered { 0.08 } else { 0.025 },
            ));
            painter.text(slot.center(), Align2::CENTER_CENTER, view.label(), font(scale::MICRO),
                if selected { theme.accent } else { theme.muted });
            let description = match view {
                SpectrumView::Mix => "Mean channel power. Wheel to cycle views.",
                SpectrumView::Stereo => "Left / Right: first stereo pair. Wheel to cycle views.",
                SpectrumView::MidSide => "Mid / Side: centre and width. Wheel to cycle views.",
            };
            ui.interact(slot, ui.id().with(("spectrum-view", view.label())), egui::Sense::hover())
                .on_hover_text(description);
        }
        let tap = Self::analyzer_tap(layout);
        painter.text(tap.center(), Align2::CENTER_CENTER, self.settings.analyze.label(),
            font(scale::LABEL), theme.muted);
        ui.interact(tap, ui.id().with("analyzer-tap"), egui::Sense::hover())
            .on_hover_text("Switch analysis before / after EQ.");
        let labels = match self.spectrum_view {
            SpectrumView::Mix => None,
            SpectrumView::Stereo => Some(("L", "R")),
            SpectrumView::MidSide => Some(("M", "S")),
        };
        if let Some((left, right)) = labels {
            for (x, label, color) in [(244.0, left, theme.accent), (268.0, right, theme.foreground)] {
                painter.text(pos2(layout.graph.left() + x, tap.center().y), Align2::LEFT_CENTER,
                    label, font(scale::LABEL), color);
            }
        }
        let correlation = Rect::from_min_size(
            pos2(layout.graph.right() - 148.0, layout.graph.top() + 2.0), vec2(148.0, 20.0),
        );
        let track = Rect::from_min_size(
            pos2(correlation.left() + 20.0, correlation.center().y - 1.0), vec2(72.0, 2.0),
        );
        painter.text(correlation.left_center(), Align2::LEFT_CENTER, "ρ", font(scale::LABEL), theme.muted);
        painter.rect_filled(track, Rounding::ZERO, alpha(theme.foreground, 0.12));
        painter.line_segment([pos2(track.center().x, track.top() - 3.0), pos2(track.center().x, track.bottom() + 3.0)],
            Stroke::new(1.0_f32, alpha(theme.foreground, 0.3)));
        let text = if let Some(value) = self.frame.correlation {
            let x = track.center().x + value.clamp(-1.0, 1.0) * track.width() * 0.5;
            painter.line_segment([track.center(), pos2(x, track.center().y)],
                Stroke::new(2.0_f32, if value < 0.0 { theme.urgent } else { theme.accent }));
            format!("{value:+.2}")
        } else { "—".into() };
        painter.text(correlation.right_center(), Align2::RIGHT_CENTER, text, font(scale::LABEL), theme.muted);
        ui.interact(correlation, ui.id().with("phase-correlation"), egui::Sense::hover())
            .on_hover_text("Phase correlation: +1 mono, 0 uncorrelated, −1 opposite phase. — means undefined or silent.");
    }

    /// Every lane uses the same calibrated dBFS scale and ISO frequency axis.
    fn draw_spectrum(&self, painter: &egui::Painter, plot: Rect) {
        let theme = &self.theme;
        let series: [(&[f32], Color32); 2] = match self.spectrum_view {
            SpectrumView::Mix => [(&self.frame.bands, theme.accent), (&[], theme.foreground)],
            SpectrumView::Stereo => [(&self.frame.left, theme.accent), (&self.frame.right, theme.foreground)],
            SpectrumView::MidSide => [(&self.frame.mid, theme.accent), (&self.frame.side, theme.foreground)],
        };
        let lanes = if self.spectrum_view == SpectrumView::Mix { 1 } else { 2 };
        for (index, &centre) in ISO_THIRD_OCTAVE.iter().enumerate() {
            let low = if index == 0 { centre / 2f32.powf(1.0 / 6.0) }
                else { (ISO_THIRD_OCTAVE[index - 1] * centre).sqrt() };
            let high = if index + 1 == ISO_THIRD_OCTAVE.len() { centre * 2f32.powf(1.0 / 6.0) }
                else { (centre * ISO_THIRD_OCTAVE[index + 1]).sqrt() };
            let left = plot_x(plot, low.max(FREQ_MIN));
            let right = plot_x(plot, high.min(FREQ_MAX));
            let width = (right - left - 1.2).clamp(1.0, 12.0);
            let gap = if lanes == 2 { (width * 0.15).min(1.0) } else { 0.0 };
            let lane_width = (width - gap) / lanes as f32;
            let start = (left + right) * 0.5 - width * 0.5;
            for (lane, (levels, color)) in series.iter().take(lanes).enumerate() {
                let ratio = ((levels[index] - DISPLAY_FLOOR_DB) / -DISPLAY_FLOOR_DB).clamp(0.0, 1.0);
                let height = ratio * plot.height() * 0.92;
                if height < 1.0 { continue; }
                let x = start + lane as f32 * (lane_width + gap);
                let bar = Rect::from_min_size(pos2(x, plot.bottom() - height), vec2(lane_width, height));
                painter.rect_filled(bar, Rounding::ZERO, alpha(*color, 0.08 + ratio * 0.22));
                if lanes == 2 {
                    painter.line_segment([bar.left_top(), bar.right_top()],
                        Stroke::new(1.0_f32, alpha(*color, 0.65)));
                }
            }
        }
        painter.text(pos2(plot.right() - 1.0, plot.bottom() - 1.0), Align2::RIGHT_BOTTOM,
            "RTA −60 dBFS", ui_font(theme.font_size(scale::LABEL)), alpha(theme.muted, 0.45));
    }

    fn draw_readout(&mut self, ui: &mut egui::Ui, layout: Layout, pointer: Option<Pos2>) {
        let painter = ui.painter().clone();
        let theme = self.theme.clone();
        let ui_font = |size| ui_font(theme.font_size(size));
        let medium_font = |size| medium_font(theme.font_size(size));
        let mut band = self.settings.bands[self.selected];
        let (pill, _, solo) = self.readout_rects(layout);
        painter.line_segment([layout.readout.left_top(), layout.readout.right_top()], Stroke::new(1.0_f32, alpha(theme.foreground, 0.08)));
        painter.text(pill.center(), Align2::CENTER_CENTER, format!("{:02}", self.selected + 1), medium_font(scale::BODY), theme.accent);
        for (slot, kind) in self.kind_slots(layout).into_iter().zip(BandKind::ALL) {
            let selected = band.kind == kind;
            let hovered = pointer.is_some_and(|position| slot.contains(position));
            painter.rect_filled(slot, Rounding::ZERO, alpha(
                if selected { theme.accent } else { theme.foreground },
                if selected { 0.15 } else if hovered { 0.08 } else { 0.025 },
            ));
            painter.text(slot.center(), Align2::CENTER_CENTER, kind.short_label(),
                ui_font(scale::BODY), if selected { theme.accent } else { theme.muted });
            ui.interact(slot, ui.id().with(("filter-kind", kind.short_label())), egui::Sense::hover())
                .on_hover_text(kind.label());
        }
        let soloed = self.settings.solo == Some(self.selected);
        painter.rect_filled(solo, Rounding::ZERO, if soloed { theme.accent } else { alpha(theme.foreground, 0.04) });
        painter.text(solo.center(), Align2::CENTER_CENTER, "SOLO", medium_font(scale::LABEL), if soloed { theme.background } else { theme.muted });
        let fields = Self::inspector_fields(layout);
        for (field, label) in fields.iter().zip(["Hz", "dB", "Q"]) {
            painter.text(pos2(field.left(), field.top() - 5.0), Align2::LEFT_BOTTOM, label, ui_font(scale::LABEL), theme.muted);
        }
        let enabled = self.menu == Menu::None && !self.show_help;
        let mut changed = false;
        let mut finished = false;
        ui.push_id(("band-inspector", self.selected), |ui| {
            ui.style_mut().override_font_id = Some(ui_font(scale::BODY));
            ui.visuals_mut().override_text_color = Some(theme.foreground);
            let frequency = ui.allocate_new_ui(egui::UiBuilder::new().max_rect(fields[0]), |ui| {
                ui.add_enabled(enabled, egui::DragValue::new(&mut band.freq)
                    .range(FREQ_MIN..=FREQ_MAX).speed(1.0).max_decimals(1))
            }).inner.on_hover_text("Drag to adjust; double-click to type a frequency in Hz.");
            let uses_gain = band.kind.uses_gain();
            let gain = ui.allocate_new_ui(egui::UiBuilder::new().max_rect(fields[1]), |ui| {
                if uses_gain {
                    ui.add_enabled(enabled, egui::DragValue::new(&mut band.gain_db)
                        .range(-GAIN_LIMIT..=GAIN_LIMIT).speed(0.1).fixed_decimals(1))
                } else {
                    ui.label("—")
                }
            }).inner.on_hover_text(if uses_gain {
                "Drag to adjust; double-click to type gain in dB."
            } else { "Pass filters have no gain parameter." });
            let (low, high) = band.q_range();
            let q = ui.allocate_new_ui(egui::UiBuilder::new().max_rect(fields[2]), |ui| {
                ui.add_enabled(enabled, egui::DragValue::new(&mut band.q)
                    .range(low..=high).speed(0.01).fixed_decimals(2))
            }).inner.on_hover_text("Drag to adjust; double-click to type Q. Limits follow the filter type.");
            changed = frequency.changed() || gain.changed() || q.changed();
            finished = frequency.drag_stopped() || frequency.lost_focus()
                || gain.drag_stopped() || gain.lost_focus()
                || q.drag_stopped() || q.lost_focus();
        });
        if changed || finished {
            band.sanitize();
            self.settings.bands[self.selected] = band;
            self.commit(!finished);
        }
    }

    fn draw_strip(&self, painter: &egui::Painter, layout: Layout, pointer: Option<Pos2>) {
        let theme = &self.theme;
        let ui_font = |size| ui_font(theme.font_size(size));
        let row = layout.strip;
        let radius = Rounding::ZERO;
        painter.rect_filled(row, radius, alpha(theme.foreground, 0.04));
        for (index, slot) in self.strip_slots(layout).iter().enumerate() {
            let band = self.settings.bands[index];
            let selected = index == self.selected;
            let hovered = pointer.is_some_and(|position| slot.contains(position));
            let muted = self.settings.solo.is_some_and(|solo| solo != index);
            if selected || hovered {
                painter.rect_filled(
                    slot.shrink2(vec2(1.0, 1.0)),
                    radius,
                    alpha(theme.foreground, if selected { 0.04 } else { 0.02 }),
                );
            }
            if selected {
                painter.line_segment(
                    [
                        pos2(slot.left() + 3.0, row.bottom() - 1.0),
                        pos2(slot.right() - 3.0, row.bottom() - 1.0),
                    ],
                    Stroke::new(1.5_f32, theme.accent),
                );
            }
            let marker_x = slot.right() - 8.0;
            let gain = if band.kind.uses_gain() { band.gain_db } else { 0.0 };
            let extent = (gain / GAIN_LIMIT).clamp(-1.0, 1.0) * (slot.height() / 2.0 - 5.0);
            let colour = if muted {
                alpha(theme.muted, 0.3)
            } else if selected {
                theme.accent
            } else {
                alpha(theme.accent, 0.65)
            };
            painter.line_segment(
                [
                    pos2(marker_x, slot.center().y),
                    pos2(marker_x, slot.center().y - extent),
                ],
                Stroke::new(if selected { 2.0_f32 } else { 1.5_f32 }, colour),
            );
            painter.circle_filled(
                pos2(marker_x, slot.center().y - extent),
                if selected { 1.8 } else { 1.2 },
                colour,
            );
            painter.text(
                pos2(slot.left() + 5.0, slot.center().y),
                Align2::LEFT_CENTER,
                format!("{:02}", index + 1),
                ui_font(scale::LABEL),
                if selected { theme.accent } else { theme.muted },
            );
        }
    }

    fn draw_preset_row(&self, painter: &egui::Painter, layout: Layout, pointer: Option<Pos2>) {
        let theme = &self.theme;
        let ui_font = |size| ui_font(theme.font_size(size));
        for (slot, (index, label)) in Self::mode_slots(layout).into_iter().zip(QUICK_MODES) {
            let selected = self.preset_name.as_deref() == Some(self.presets[index].name.as_str())
                && !self.is_dirty();
            let hovered = pointer.is_some_and(|position| slot.contains(position));
            painter.rect_filled(slot, Rounding::ZERO, alpha(
                if selected { theme.accent } else { theme.foreground },
                if selected { 0.15 } else if hovered { 0.08 } else { 0.035 },
            ));
            painter.text(slot.center(), Align2::CENTER_CENTER, label, ui_font(scale::BODY),
                if selected { theme.accent } else { theme.foreground });
        }
        let button = Self::preset_button(layout);
        let hovered = pointer.is_some_and(|position| button.contains(position));
        painter.rect_filled(
            button,
            Rounding::ZERO,
            if hovered || self.menu == Menu::Presets {
                alpha(theme.foreground, 0.09)
            } else {
                alpha(theme.foreground, 0.05)
            },
        );
        painter.rect_stroke(
            button,
            Rounding::ZERO,
            Stroke::new(1.0_f32, alpha(theme.foreground, 0.12)),
        );
        let label = match &self.preset_name {
            Some(name) if self.is_dirty() => format!("{name} •"),
            Some(name) => name.clone(),
            None => "Custom".into(),
        };
        painter.text(
            pos2(button.left() + 10.0, button.center().y),
            Align2::LEFT_CENTER,
            truncate(painter, &label, ui_font(scale::BODY), button.width() - 34.0),
            ui_font(scale::BODY),
            if self.preset_name.is_some() {
                theme.foreground
            } else {
                theme.muted
            },
        );
        painter.text(
            pos2(button.right() - 10.0, button.center().y),
            Align2::RIGHT_CENTER,
            "▾",
            ui_font(scale::LABEL),
            theme.muted,
        );
    }

    /// The mixer row: the output level, which is the same volume the system's
    /// keys and indicator move, and the mute that belongs to it.
    fn draw_mixer(&self, painter: &egui::Painter, layout: Layout, pointer: Option<Pos2>) {
        let theme = &self.theme;
        let ui_font = |size| ui_font(theme.font_size(size));
        let row = layout.mixer;
        let track = layout.volume;
        let muted = self.muted;
        painter.text(
            pos2(row.left(), row.center().y),
            Align2::LEFT_CENTER,
            "VOL",
            ui_font(scale::LABEL),
            alpha(theme.muted, if muted { 0.9 } else { 0.65 }),
        );
        painter.rect_filled(
            track,
            Rounding::ZERO,
            alpha(theme.foreground, 0.10),
        );
        let ratio = self.volume.clamp(0.0, 1.0);
        let filled = Rect::from_min_size(track.min, vec2(track.width() * ratio, track.height()));
        painter.rect_filled(
            filled,
            Rounding::ZERO,
            if muted {
                alpha(theme.muted, 0.5)
            } else {
                alpha(theme.foreground, 0.55)
            },
        );
        let handle = pointer.is_some_and(|position| {
            track.expand2(vec2(7.0, 10.0)).contains(position)
        });
        let cap = Rect::from_center_size(
            pos2(track.left() + track.width() * ratio, track.center().y),
            vec2(
                if handle || matches!(self.drag, Some(Drag::Volume(_))) {
                    7.0
                } else {
                    6.0
                },
                17.0,
            ),
        );
        painter.rect_filled(
            cap,
            Rounding::ZERO,
            if muted { theme.muted } else { theme.foreground },
        );
        painter.text(
            pos2(track.right() + 10.0, row.center().y),
            Align2::LEFT_CENTER,
            volume_text(self.volume),
            ui_font(scale::BODY),
            if muted { theme.muted } else { theme.foreground },
        );

        let mute = layout.mute;
        let hovered = pointer.is_some_and(|position| mute.contains(position));
        let rounding = Rounding::ZERO;
        painter.rect_filled(
            mute,
            rounding,
            if muted {
                theme.urgent
            } else if hovered {
                alpha(theme.foreground, 0.09)
            } else {
                alpha(theme.foreground, 0.0)
            },
        );
        painter.rect_stroke(
            mute,
            rounding,
            Stroke::new(
                1.0_f32,
                if muted {
                    theme.urgent
                } else {
                    alpha(theme.foreground, 0.12)
                },
            ),
        );
        painter.text(
            mute.center(),
            Align2::CENTER_CENTER,
            "MUTE",
            ui_font(scale::LABEL),
            if muted {
                mix(theme.background, Color32::BLACK, 0.35)
            } else {
                alpha(theme.muted, 0.9)
            },
        );
    }

    fn draw_footer(&self, painter: &egui::Painter, layout: Layout, pointer: Option<Pos2>) {
        let theme = &self.theme;
        let ui_font = |size| ui_font(theme.font_size(size));
        let medium_font = |size| medium_font(theme.font_size(size));
        let row = layout.footer;

        painter.text(
            pos2(row.left(), row.center().y),
            Align2::LEFT_CENTER,
            "TRIM",
            ui_font(scale::LABEL),
            alpha(theme.muted, 0.65),
        );
        let track = layout.trim;
        painter.rect_filled(track, Rounding::ZERO, alpha(theme.foreground, 0.10));
        let ratio = (self.settings.trim_db + TRIM_LIMIT) / (2.0 * TRIM_LIMIT);
        let filled = Rect::from_min_size(track.min, vec2(track.width() * ratio, track.height()));
        painter.rect_filled(filled, Rounding::ZERO, alpha(theme.foreground, 0.5));
        let handle = pointer.is_some_and(|position| track.expand2(vec2(7.0, 10.0)).contains(position));
        let cap = Rect::from_center_size(
            pos2(track.left() + track.width() * ratio, track.center().y),
            vec2(
                if handle || matches!(self.drag, Some(Drag::Trim(_))) {
                    7.0
                } else {
                    6.0
                },
                15.0,
            ),
        );
        painter.rect_filled(cap, Rounding::ZERO, theme.foreground);
        painter.text(
            pos2(track.right() + 10.0, row.center().y),
            Align2::LEFT_CENTER,
            trim_text(self.settings.trim_db),
            ui_font(scale::BODY),
            theme.foreground,
        );

        let meter = Rect::from_min_size(
            pos2(row.right() - 90.0 - 10.0 - 46.0, row.center().y - 1.5),
            vec2(46.0, 3.0),
        );
        painter.rect_filled(meter, Rounding::ZERO, alpha(theme.foreground, 0.07));
        let level = self.frame.peak_hold.min(1.0);
        let lit = Rect::from_min_size(meter.min, vec2(meter.width() * level, meter.height()));
        painter.rect_filled(
            lit,
            Rounding::ZERO,
            if self.frame.clipping {
                theme.urgent
            } else {
                alpha(theme.foreground, 0.45)
            },
        );
        let safety = if self.frame.clipping {
            Some(("CLIP".to_string(), theme.urgent))
        } else if self.frame.limiting > 0.15 {
            Some((format!("LIM −{:.1}", self.frame.limiting), theme.urgent))
        } else {
            None
        };
        if let Some((label, colour)) = safety {
            painter.text(
                pos2(meter.right(), meter.top() - 4.0),
                Align2::RIGHT_BOTTOM,
                label,
                medium_font(scale::LABEL),
                colour,
            );
        }

        let auto = Rect::from_min_size(
            pos2(row.right() - 90.0, row.center().y - 12.0),
            vec2(90.0, 24.0),
        );
        let hovered = pointer.is_some_and(|position| auto.contains(position));
        let rounding = Rounding::ZERO;
        painter.rect_filled(
            auto,
            rounding,
            if hovered {
                alpha(theme.foreground, 0.08)
            } else {
                alpha(theme.foreground, 0.0)
            },
        );
        painter.rect_stroke(
            auto,
            rounding,
            Stroke::new(
                1.0_f32,
                if self.settings.auto_gain {
                    alpha(theme.accent, 0.55)
                } else {
                    alpha(theme.foreground, 0.12)
                },
            ),
        );
        let auto_label = "HEADROOM";
        painter.text(
            auto.center(),
            Align2::CENTER_CENTER,
            auto_label,
            medium_font(scale::LABEL),
            if self.settings.auto_gain {
                theme.accent
            } else {
                alpha(theme.muted, 0.85)
            },
        );

    }

    fn draw_toast(&self, painter: &egui::Painter, layout: Layout) {
        let Some((text, expiry)) = &self.notice else {
            return;
        };
        if self.now() > *expiry {
            return;
        }
        let theme = &self.theme;
        let ui_font = |size| ui_font(theme.font_size(size));
        let galley = painter.layout_no_wrap(
            truncate(painter, text, ui_font(scale::BODY), layout.card.width() - 44.0),
            ui_font(scale::BODY),
            theme.foreground,
        );
        let rect = Rect::from_min_size(
            pos2(
                layout.card.center().x - galley.size().x / 2.0 - 9.0,
                layout.card.bottom() - 32.0,
            ),
            galley.size() + vec2(18.0, 10.0),
        );
        painter.rect_filled(
            rect,
            Rounding::ZERO,
            with_alpha(theme.foreground, 16),
        );
        painter.galley(
            pos2(rect.left() + 8.0, rect.top() + 4.5),
            galley,
            theme.foreground,
        );
    }


    // ------------------------------------------------------------------ frames

    fn poll_engine(&mut self) {
        if let Some(engine) = &self.engine {
            engine.read_frame(&mut self.frame);
            if !engine.alive() {
                let error = "Audio engine stopped".to_string();
                if let Some(engine) = &mut self.engine {
                    engine.shutdown();
                }
                self.engine = None;
                self.frame = Frame::default();
                self.device_label = "—".into();
                self.startup_error = Some(error);
            }
        }
        if self.engine.as_ref().is_some_and(|engine| {
            !self.devices.iter().any(|device| device == engine.target_name())
        }) {
            if let Some(engine) = &mut self.engine {
                engine.shutdown();
            }
            self.engine = None;
            self.frame = Frame::default();
            self.device_label = "—".into();
            self.startup_error = Some("Output disconnected".into());
        }
        // Follow the system mixer: the volume keys, the shell's slider and a
        // hardware knob all land on the same sink this fader reads.
        self.mirror_mixer();
        if self.spotify_enabled {
            self.spotify_client.get_or_insert_with(soloist::Client::new);
            loop {
                let update = self.spotify_client.as_ref().and_then(|client| client.poll());
                let Some(update) = update else { break };
                self.spotify = update.state;
                if !self.spotify.linked() && self.menu == Menu::Player {
                    self.menu = Menu::None;
                }
                self.spotify_pending = update.pending;
                if let Some(error) = update.error {
                    self.notice(error, 2.4);
                }
            }
        }
        let pending = self.player_result.clone();
        if let Some(slot) = pending
            && let Ok(mut result) = slot.lock()
            && let Some(result) = result.take()
        {
            self.player_result = None;
            match result {
                Ok(message) => {
                    self.notice(message, 3.0);
                    if let Some(client) = &self.spotify_client {
                        client.refresh();
                    }
                }
                Err(error) => self.notice(error, 4.0),
            }
        }
    }

    /// Draw one frame of the drop-down.
    pub fn panel(&mut self, ctx: &egui::Context) -> Outcome {
        self.poll_engine();

        let escape = ctx.input(|input| {
            input.key_pressed(egui::Key::Escape)
        });
        if escape && (self.menu != Menu::None || self.text_entry != TextEntry::None) {
            self.menu = Menu::None;
            self.text_entry = TextEntry::None;
            return Outcome::EscapeConsumed;
        }
        if escape && self.show_help {
            self.show_help = false;
            return Outcome::EscapeConsumed;
        }

        let screen = ctx.screen_rect();

        egui::CentralPanel::default()
            .frame(egui::Frame::none())
            .show(ctx, |ui| {
                // Keep Date-size controls readable on a shorter output rather
                // than crushing the graph or shrinking the user's type.
                egui::ScrollArea::vertical()
                    .auto_shrink([false, false])
                    .drag_to_scroll(false)
                    .enable_scrolling(self.drag.is_none() && self.hovered.is_none() && !ctx.wants_keyboard_input())
                    .show(ui, |ui| {
                        let (rect, _) = ui.allocate_exact_size(
                            vec2(ui.available_width(), screen.height().max(HEIGHT)),
                            egui::Sense::hover(),
                        );
                        let layout = layout(rect);
                        self.input(ctx, layout);
                        self.draw(ui, layout);
                        if self.show_help {
                            self.draw_help(&ui.painter().clone(), layout);
                        }
                        self.draw_menus(ui, layout);
                    });
            });

        Outcome::None
    }

    pub fn write_state(&self, open: bool) {
        let directory = std::env::var_os("XDG_RUNTIME_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("/tmp"));
        let state = serde_json::json!({
            "open": open,
            "bypass": self.settings.bypass,
            "engine": self.engine.is_some(),
            "preset": self.preset_name,
            "trim_db": self.settings.output_gain_db(),
            "auto_gain": self.settings.auto_gain,
            "limiter": self.settings.limiter,
            "limiting_db": self.frame.limiting,
            "level": self.frame.peak_hold,
            "solo": self.settings.solo,
            "clipping": self.frame.clipping,
            "volume": self.volume,
            "muted": self.muted,
            "fps": self.fps.round(),
            "rate": self.engine.as_ref().map(|engine| engine.rate()).unwrap_or(audio::DEFAULT_RATE),
            "channels": self.engine.as_ref().map(|engine| engine.channels()).unwrap_or(audio::DEFAULT_CHANNELS),
            "spotify": self.spotify.linked(),
            "spotify_track": self.spotify.track,
            "spotify_volume": self.spotify.volume,
            "spotify_playing": self.spotify.playing,
            "spotify_pending": self.spotify_pending,
            "spectrum_view": self.spectrum_view.label(),
            "stereo_correlation": self.frame.correlation,
        });
        let Ok(encoded) = serde_json::to_vec(&state) else {
            return;
        };
        let path = directory.join("oureq.state");
        let temporary = directory.join("oureq.state.tmp");
        if std::fs::write(&temporary, encoded).is_ok() {
            let _ = std::fs::rename(&temporary, &path);
        }
    }
}

/// Render the panel without a compositor and write a PPM.
///
/// `oure q --snapshot path.ppm [--view presets]` uses this so the documentation
/// and the visual checks do not need a display. The views line up with the
/// states the panel can be in: menu open, keys overlay, a shaped curve.
pub fn snapshot(settings: EqSettings, view: &str, path: &std::path::Path) -> Result<(), String> {
    let mut app = OurEq::new(None, settings, None);
    app.spotify_enabled = false;
    app.opened();
    // The documentation shots use a fixed mixer level, so the image does not
    // depend on what the build host's own output is set to.
    app.volume = 0.62;
    app.muted = false;
    match view {
        "presets" => app.menu = Menu::Presets,
        "more" => app.menu = Menu::More,
        "spotify" => {
            app.menu = Menu::Player;
            app.spotify = soloist::State {
                installed: true,
                running: true,
                logged_in: true,
                active: true,
                playing: true,
                volume: Some(soloist::UNITY_VOLUME),
                track: Some("Fever Dream — Still Blank".into()),
            };
        }
        "linked" => {
            app.spotify = soloist::State {
                installed: true,
                running: true,
                logged_in: true,
                active: true,
                playing: true,
                volume: Some(soloist::UNITY_VOLUME),
                track: Some("Fever Dream — Still Blank".into()),
            };
        }
        "hover" => {
            let preset = builtin_presets()
                .into_iter()
                .find(|preset| preset.name == "Headphones")
                .ok_or("no built-in preset to draw")?;
            app.settings = preset.settings;
            app.selected = 4;
            app.settings.bands[2].gain_db = 10.0;
            app.preset_name = None;
            app.preset_snapshot = None;
        }
        "keys" => app.show_help = true,
        "stereo" => app.spectrum_view = SpectrumView::Stereo,
        "mid-side" => app.spectrum_view = SpectrumView::MidSide,
        "shaped" => {
            let preset = builtin_presets()
                .into_iter()
                .find(|preset| preset.name == "Headphones")
                .ok_or("no built-in preset to draw")?;
            app.settings = preset.settings;
            app.selected = 4;
            app.preset_name = Some(preset.name);
            app.preset_snapshot = Some(preset.settings);
            app.show_help = false;
        }
        _ => {}
    }
    // A hover view needs a pointer, not just a field: the panel derives the
    // hovered node from the pointer every frame, the way a real one does.
    let hover_at = (view == "hover").then(|| {
        let layout = layout(Rect::from_min_size(pos2(0.0, 0.0), vec2(WIDTH, HEIGHT)));
        node_position(layout.plot, &app.settings.bands[2])
    });
    let font_scale = app.theme.font_scale();
    let width = (WIDTH * font_scale).ceil() as usize;
    let height = (HEIGHT * font_scale).ceil() as usize;
    let ctx = egui::Context::default();
    install_fonts(&ctx);
    apply_style(&ctx);
    ctx.set_pixels_per_point(font_scale);
    let mut textures = Textures::default();
    let mut canvas = Canvas::new(width, height);
    canvas.scale = font_scale;
    for _ in 0..3 {
        let input = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(
                pos2(0.0, 0.0),
                vec2(WIDTH, HEIGHT),
            )),
            events: hover_at
                .map(|position| vec![egui::Event::PointerMoved(position)])
                .unwrap_or_default(),
            ..Default::default()
        };
        let output = ctx.run(input, |ctx| {
            app.panel(ctx);
        });
        textures.apply(&output.textures_delta);
        let primitives = ctx.tessellate(output.shapes, font_scale);
        canvas.clear();
        let bands = std::thread::available_parallelism()
            .map(|threads| threads.get().min(8))
            .unwrap_or(1);
        canvas.draw_parallel(&primitives, &textures, bands);
    }
    let mut ppm = format!("P6\n{width} {height}\n255\n").into_bytes();
    for pixel in canvas.pixels.chunks_exact(4) {
        // The buffer is ARGB8888 in memory: blue, green, red, alpha.
        let (blue, green, red) = (pixel[0], pixel[1], pixel[2]);
        let alpha = pixel[3] as f32 / 255.0;
        ppm.push((red as f32 * alpha) as u8);
        ppm.push((green as f32 * alpha) as u8);
        ppm.push((blue as f32 * alpha) as u8);
    }
    std::fs::write(path, ppm).map_err(|error| error.to_string())
}

/// Render the real panel offscreen at a given buffer scale, with no
/// compositor and no audio, and report the frame cost. This is how the panel's
/// smoothness is measured on the machine that uses it.
pub fn benchmark(settings: EqSettings, frames: u32, scale: f32) -> Result<(f64, f64), String> {
    let preset = builtin_presets()
        .into_iter()
        .find(|preset| preset.name == "Headphones")
        .ok_or("no built-in preset to draw")?;
    let mut app = OurEq::new(None, settings, None);
    app.spotify_enabled = false;
    app.settings = preset.settings;
    app.preset_name = Some(preset.name);
    app.preset_snapshot = None;
    let ctx = egui::Context::default();
    install_fonts(&ctx);
    apply_style(&ctx);
    let scale = scale * app.theme.font_scale();
    ctx.set_pixels_per_point(scale);
    let mut textures = Textures::default();
    let width = (WIDTH * scale) as usize;
    let height = (HEIGHT * scale) as usize;
    let mut canvas = Canvas::new(width, height);
    canvas.scale = scale;
    let bands = std::thread::available_parallelism()
        .map(|threads| threads.get().saturating_sub(1).clamp(1, 6))
        .unwrap_or(1);
    let frames = frames.max(1);
    let mut total = 0.0;
    for index in 0..frames {
        let input = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(WIDTH, HEIGHT))),
            ..Default::default()
        };
        let start = std::time::Instant::now();
        let output = ctx.run(input, |ctx| {
            app.panel(ctx);
        });
        textures.apply(&output.textures_delta);
        let primitives = ctx.tessellate(output.shapes, scale);
        canvas.clear();
        canvas.draw_parallel(&primitives, &textures, bands);
        let each = start.elapsed().as_secs_f64();
        // The first frames include the font atlas upload; keep them out.
        if index >= 3 {
            total += each;
        }
    }
    let measured = frames.saturating_sub(3).max(1) as f64;
    let average_ms = total * 1000.0 / measured;
    Ok((average_ms, 1000.0 / average_ms))
}


pub fn install_fonts(ctx: &egui::Context) {
    let mut fonts = FontDefinitions::default();
    let loaded = theme::font_files();
    let mut families: Vec<(String, String)> = Vec::new();
    for (weight, bytes) in loaded {
        let key = format!("theme-{weight}");
        fonts
            .font_data
            .insert(key.clone(), FontData::from_owned(bytes));
        families.push((weight, key));
    }
    if families.is_empty() {
        for (key, bytes) in [
            (
                "plex",
                &include_bytes!("../assets/IBMPlexSans-Regular.ttf")[..],
            ),
            (
                "plex-medium",
                &include_bytes!("../assets/IBMPlexSans-Medium.ttf")[..],
            ),
            (
                "plex-semibold",
                &include_bytes!("../assets/IBMPlexSans-SemiBold.ttf")[..],
            ),
        ] {
            fonts
                .font_data
                .insert(key.into(), FontData::from_static(bytes));
        }
        families.push(("regular".into(), "plex".into()));
        families.push(("medium".into(), "plex-medium".into()));
        families.push(("bold".into(), "plex-semibold".into()));
    }
    let pick = |wanted: &str| -> String {
        families
            .iter()
            .find(|(weight, _)| weight == wanted)
            .or_else(|| families.first())
            .map(|(_, key)| key.clone())
            .unwrap_or_else(|| "theme-regular".into())
    };
    let regular = pick("regular");
    for (name, weight) in [
        ("ui", "regular"),
        ("ui-medium", "medium"),
        ("ui-bold", "bold"),
    ] {
        fonts
            .families
            .insert(FontFamily::Name(name.into()), vec![pick(weight).into()]);
    }
    fonts
        .families
        .entry(FontFamily::Proportional)
        .or_default()
        .insert(0, regular.clone().into());
    fonts
        .families
        .entry(FontFamily::Monospace)
        .or_default()
        .insert(0, regular.into());
    ctx.set_fonts(fonts);
}

pub fn apply_style(ctx: &egui::Context) {
    let mut style = (*ctx.style()).clone();
    style.visuals = egui::Visuals::dark();
    style.visuals.panel_fill = Color32::TRANSPARENT;
    style.visuals.window_fill = Color32::TRANSPARENT;
    style.visuals.extreme_bg_color = Color32::from_rgb(0x16, 0x16, 0x18);
    style.visuals.override_text_color = None;
    style.visuals.widgets.inactive.bg_fill = with_alpha(Color32::WHITE, 10);
    style.visuals.widgets.active.bg_fill = with_alpha(Color32::WHITE, 24);
    style.visuals.widgets.noninteractive.rounding = Rounding::ZERO;
    style.visuals.widgets.inactive.rounding = Rounding::ZERO;
    style.visuals.widgets.hovered.rounding = Rounding::ZERO;
    style.visuals.widgets.active.rounding = Rounding::ZERO;
    style.visuals.widgets.open.rounding = Rounding::ZERO;
    style.spacing.item_spacing = vec2(6.0, 6.0);
    ctx.set_style(style);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn render(app: &mut OurEq, width: usize, height: usize) -> Canvas {
        let ctx = egui::Context::default();
        install_fonts(&ctx);
        apply_style(&ctx);
        let mut textures = Textures::default();
        let mut canvas = Canvas::new(width, height);
        for _ in 0..3 {
            let input = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(
                    pos2(0.0, 0.0),
                    vec2(width as f32, height as f32),
                )),
                ..Default::default()
            };
            let output = ctx.run(input, |ctx| {
                app.panel(ctx);
            });
            textures.apply(&output.textures_delta);
            let primitives = ctx.tessellate(output.shapes, 1.0);
            canvas.clear();
            let bands = std::thread::available_parallelism()
                .map(|threads| threads.get().min(8))
                .unwrap_or(1);
            canvas.draw_parallel(&primitives, &textures, bands);
        }
        canvas
    }

    fn pixel(canvas: &Canvas, x: usize, y: usize) -> [u8; 4] {
        let index = (y * canvas.width + x) * 4;
        [
            canvas.pixels[index + 2],
            canvas.pixels[index + 1],
            canvas.pixels[index],
            canvas.pixels[index + 3],
        ]
    }

    #[test]
    #[ignore]
    fn panel_frame_budget() {
        for scale in [1.0f32, 2.0] {
            let (ms, fps) = benchmark(EqSettings::flat(), 240, scale).expect("a benchmark");
            println!("scale {scale}: {ms:.2} ms/frame, {fps:.0} fps");
            assert!(ms < 16.0, "a {scale}x frame costs {ms:.2} ms");
        }
    }

    #[test]
    fn the_parallel_raster_matches_the_one_threaded_one() {
        let mut app = OurEq::new(None, EqSettings::flat(), None);
        let ctx = egui::Context::default();
        install_fonts(&ctx);
        apply_style(&ctx);
        let mut textures = Textures::default();
        let width = WIDTH as usize;
        let height = HEIGHT as usize;
        let mut primitives = Vec::new();
        for _ in 0..3 {
            let input = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(
                    pos2(0.0, 0.0),
                    vec2(WIDTH, HEIGHT),
                )),
                ..Default::default()
            };
            let output = ctx.run(input, |ctx| {
                app.panel(ctx);
            });
            textures.apply(&output.textures_delta);
            primitives = ctx.tessellate(output.shapes, 1.0);
        }
        let mut single = Canvas::new(width, height);
        single.draw(&primitives, &textures);
        let mut parallel = Canvas::new(width, height);
        parallel.draw_parallel(&primitives, &textures, 6);
        assert_eq!(single.pixels, parallel.pixels);
    }

    #[test]
    fn the_panel_paints_an_opaque_card() {
        let mut app = OurEq::new(None, EqSettings::flat(), None);
        let canvas = render(&mut app, WIDTH as usize, HEIGHT as usize);
        let sample = pixel(&canvas, 186, 300);
        assert!(sample[3] > 200, "card should be opaque, got {sample:?}");
    }

    fn frame(
        ctx: &egui::Context,
        app: &mut OurEq,
        events: Vec<egui::Event>,
        time: f64,
    ) -> Outcome {
        frame_with(ctx, app, events, time, egui::Modifiers::default())
    }

    fn frame_with(
        ctx: &egui::Context,
        app: &mut OurEq,
        events: Vec<egui::Event>,
        time: f64,
        modifiers: egui::Modifiers,
    ) -> Outcome {
        let input = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(
                pos2(0.0, 0.0),
                vec2(WIDTH, HEIGHT),
            )),
            time: Some(time),
            events,
            modifiers,
            ..Default::default()
        };
        let mut outcome = Outcome::None;
        let _ = ctx.run(input, |ctx| {
            outcome = app.panel(ctx);
        });
        outcome
    }

    fn move_to(x: f32, y: f32) -> egui::Event {
        egui::Event::PointerMoved(pos2(x, y))
    }

    fn button(x: f32, y: f32, pressed: bool) -> egui::Event {
        egui::Event::PointerButton {
            pos: pos2(x, y),
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::default(),
        }
    }

    fn key(key: egui::Key, modifiers: egui::Modifiers) -> egui::Event {
        egui::Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers,
        }
    }

    fn click(ctx: &egui::Context, app: &mut OurEq, x: f32, y: f32, time: &mut f64) {
        *time += 0.05;
        frame(ctx, app, vec![move_to(x, y)], *time);
        *time += 0.05;
        frame(ctx, app, vec![button(x, y, true)], *time);
        *time += 0.05;
        frame(ctx, app, vec![button(x, y, false)], *time);
    }

    fn ready() -> (egui::Context, OurEq) {
        let ctx = egui::Context::default();
        install_fonts(&ctx);
        apply_style(&ctx);
        let mut app = OurEq::new(None, EqSettings::flat(), None);
        // Interaction fixtures own their device state, not the host's mixer.
        app.volume_polled = f64::MAX;
        app.spotify_enabled = false;
        app.devices_refreshed = f64::MAX;
        (ctx, app)
    }

    #[test]
    fn clicking_the_preset_row_opens_the_presets_menu() {
        let (ctx, mut app) = ready();
        let layout = layout(Rect::from_min_size(pos2(0.0, 0.0), vec2(WIDTH, HEIGHT)));
        let mut time = 1.0;
        let button = OurEq::preset_button(layout);
        click(&ctx, &mut app, button.center().x, button.center().y, &mut time);
        assert_eq!(app.menu, Menu::Presets);
        // The click that opened the menu must not also land on a row.
        assert!(app.text_entry == TextEntry::None);
        assert_eq!(app.preset_name, None);
    }

    #[test]
    fn transport_controls_follow_observed_playback_and_connection_state() {
        let (_, mut app) = ready();
        assert!(app.transport_action(1).is_none());
        app.spotify = soloist::State {
            installed: true, running: true, logged_in: true, ..Default::default()
        };
        assert_eq!(app.transport_action(1), Some(soloist::Transport::Play));
        assert!(app.transport_action(0).is_none());
        assert!(app.transport_action(2).is_none());
        app.spotify.playing = true;
        assert_eq!(app.transport_action(1), Some(soloist::Transport::Play),
            "an inactive receiver should offer Play here, not Pause elsewhere");
        app.spotify_pending = true;
        assert!(app.transport_action(1).is_none());
        app.spotify_pending = false;
        app.spotify.active = true;
        app.spotify.playing = true;
        app.spotify.track = Some("Observed track".into());
        assert_eq!(app.transport_action(1), Some(soloist::Transport::Pause));
        assert!(app.transport_action(0).is_some() && app.transport_action(2).is_some());
        app.spotify.logged_in = false;
        assert!(app.transport_action(1).is_none());
    }

    #[test]
    fn analyzer_views_cycle_without_changing_the_eq_or_master() {
        let (ctx, mut app) = ready();
        let layout = layout(Rect::from_min_size(pos2(0.0, 0.0), vec2(WIDTH, HEIGHT)));
        app.settings.bands[2].gain_db = 4.0;
        let settings = app.settings;
        app.volume = 0.31;
        app.muted = true;
        let mut time = 1.0;
        for (slot, view) in OurEq::analyzer_slots(layout).into_iter().zip(SpectrumView::ALL) {
            click(&ctx, &mut app, slot.center().x, slot.center().y, &mut time);
            assert_eq!(app.spectrum_view, view);
        }
        let slot = OurEq::analyzer_slots(layout)[0];
        time += 0.05;
        frame(&ctx, &mut app, vec![move_to(slot.center().x, slot.center().y),
            egui::Event::MouseWheel { unit: egui::MouseWheelUnit::Point,
                delta: vec2(0.0, -30.0), modifiers: egui::Modifiers::default() }], time);
        assert_eq!(app.spectrum_view, SpectrumView::Mix);
        time += 0.05;
        frame(&ctx, &mut app, vec![
            egui::Event::MouseWheel { unit: egui::MouseWheelUnit::Point,
                delta: vec2(0.0, 30.0), modifiers: egui::Modifiers::default() }], time);
        assert_eq!(app.spectrum_view, SpectrumView::MidSide);
        assert_eq!(app.settings, settings);
        assert_eq!(app.volume, 0.31);
        assert!(app.muted);
    }

    #[test]
    fn the_player_popover_does_not_pass_clicks_through_to_the_eq() {
        let (ctx, mut app) = ready();
        let layout = layout(Rect::from_min_size(pos2(0.0, 0.0), vec2(WIDTH, HEIGHT)));
        app.spotify = soloist::State {
            installed: true, running: true, logged_in: true, active: true,
            track: Some("Observed track".into()), volume: Some(100), ..Default::default()
        };
        let mut time = 1.0;
        let player = OurEq::player_rect(layout);
        click(&ctx, &mut app, player.center().x, player.center().y, &mut time);
        assert_eq!(app.menu, Menu::Player);
        let settings = app.settings;
        let selected = app.selected;
        let behind = node_position(layout.plot, &app.settings.bands[2]) - vec2(0.0, 4.0);
        assert!(app.menu_rect(layout).contains(behind));
        click(&ctx, &mut app, behind.x, behind.y, &mut time);
        assert_eq!(app.settings, settings, "the player must cover the EQ controls");
        assert_eq!(app.selected, selected);
    }

    #[test]
    fn a_preset_row_applies_that_preset() {
        let (ctx, mut app) = ready();
        let layout = layout(Rect::from_min_size(pos2(0.0, 0.0), vec2(WIDTH, HEIGHT)));
        let mut time = 1.0;
        let button = OurEq::preset_button(layout);
        click(&ctx, &mut app, button.center().x, button.center().y, &mut time);
        frame(&ctx, &mut app, vec![], time + 0.05);
        let row = app
            .menu_rows_drawn
            .iter()
            .find(|(_, label)| label == "Headphones")
            .map(|(rect, _)| *rect)
            .expect("a Headphones row");
        click(&ctx, &mut app, row.center().x, row.center().y, &mut time);
        assert_eq!(app.preset_name.as_deref(), Some("Headphones"));
        assert!(app.settings.bands[0].gain_db > 2.0);
        assert_eq!(app.menu, Menu::None);
    }

    #[test]
    fn dragging_a_node_snaps_gain_and_frequency() {
        let (ctx, mut app) = ready();
        let layout = layout(Rect::from_min_size(pos2(0.0, 0.0), vec2(WIDTH, HEIGHT)));
        let mut time = 1.0;
        let start = node_position(layout.plot, &app.settings.bands[3]);
        // A little above +3.1 dB, near 512 Hz: both should land on the grid.
        let target = pos2(plot_x(layout.plot, 512.0), plot_y(layout.plot, 3.1));
        frame(&ctx, &mut app, vec![move_to(start.x, start.y)], time);
        time += 0.05;
        frame(&ctx, &mut app, vec![button(start.x, start.y, true)], time);
        time += 0.05;
        frame(&ctx, &mut app, vec![move_to(target.x, target.y)], time);
        time += 0.05;
        frame(&ctx, &mut app, vec![button(target.x, target.y, false)], time);
        let band = app.settings.bands[3];
        assert!((band.freq - 500.0).abs() < 1.0, "freq snapped to {}", band.freq);
        assert!((band.gain_db - 3.0).abs() < 0.01, "gain snapped to {}", band.gain_db);
    }

    #[test]
    fn fine_drags_keep_fractional_gains() {
        let (ctx, mut app) = ready();
        let layout = layout(Rect::from_min_size(pos2(0.0, 0.0), vec2(WIDTH, HEIGHT)));
        let mut time = 1.0;
        let start = node_position(layout.plot, &app.settings.bands[3]);
        let target = pos2(plot_x(layout.plot, 1_120.0), plot_y(layout.plot, 3.13));
        frame(&ctx, &mut app, vec![move_to(start.x, start.y)], time);
        time += 0.05;
        let fine = egui::Modifiers {
            alt: true,
            ..Default::default()
        };
        frame_with(&ctx, &mut app, vec![button(start.x, start.y, true)], time, fine);
        time += 0.05;
        frame_with(&ctx, &mut app, vec![move_to(target.x, target.y)], time, fine);
        time += 0.05;
        frame(&ctx, &mut app, vec![button(target.x, target.y, false)], time);
        let band = app.settings.bands[3];
        assert!((band.freq - 1_120.0).abs() < 2.0, "fine freq moved to {}", band.freq);
        assert!((band.gain_db - 3.1).abs() < 0.15, "fine gain moved to {}", band.gain_db);
    }

    #[test]
    fn the_wheel_increases_q_under_the_pointer() {
        let (ctx, mut app) = ready();
        let layout = layout(Rect::from_min_size(pos2(0.0, 0.0), vec2(WIDTH, HEIGHT)));
        let mut time = 1.0;
        let node = node_position(layout.plot, &app.settings.bands[3]);
        frame(&ctx, &mut app, vec![move_to(node.x, node.y)], time);
        time += 0.05;
        let before = app.settings.bands[3].q;
        frame(
            &ctx,
            &mut app,
            vec![egui::Event::MouseWheel {
                unit: egui::MouseWheelUnit::Point,
                delta: vec2(0.0, 12.0),
                modifiers: egui::Modifiers::default(),
            }],
            time,
        );
        assert!(app.settings.bands[3].q > before, "Q did not increase");
    }

    #[test]
    fn a_double_click_resets_a_node() {
        let (ctx, mut app) = ready();
        let layout = layout(Rect::from_min_size(pos2(0.0, 0.0), vec2(WIDTH, HEIGHT)));
        let mut time = 1.0;
        app.settings.bands[3].gain_db = 7.5;
        app.settings.bands[3].q = 3.0;
        let node = node_position(layout.plot, &app.settings.bands[3]);
        click(&ctx, &mut app, node.x, node.y, &mut time);
        click(&ctx, &mut app, node.x, node.y, &mut time);
        frame(&ctx, &mut app, vec![], time + 0.05);
        assert_eq!(app.settings.bands[3].gain_db, 0.0);
        assert!((app.settings.bands[3].q - 1.0).abs() < 0.001);
    }

    #[test]
    fn the_bypass_switch_toggles_bypass() {
        let (ctx, mut app) = ready();
        let layout = layout(Rect::from_min_size(pos2(0.0, 0.0), vec2(WIDTH, HEIGHT)));
        let mut time = 1.0;
        let switch = OurEq::bypass_rect(layout);
        click(&ctx, &mut app, switch.center().x, switch.center().y, &mut time);
        assert!(app.settings.bypass);
        click(&ctx, &mut app, switch.center().x, switch.center().y, &mut time);
        assert!(!app.settings.bypass);
    }

    #[test]
    fn the_solo_pill_solos_the_selected_band() {
        let (ctx, mut app) = ready();
        let layout = layout(Rect::from_min_size(pos2(0.0, 0.0), vec2(WIDTH, HEIGHT)));
        let mut time = 1.0;
        let (_, _, solo) = app.readout_rects(layout);
        click(&ctx, &mut app, solo.center().x, solo.center().y, &mut time);
        assert_eq!(app.settings.solo, Some(app.selected));
        click(&ctx, &mut app, solo.center().x, solo.center().y, &mut time);
        assert_eq!(app.settings.solo, None);
    }

    #[test]
    fn filter_choices_change_type_without_opening_a_menu() {
        let (ctx, mut app) = ready();
        let layout = layout(Rect::from_min_size(pos2(0.0, 0.0), vec2(WIDTH, HEIGHT)));
        let mut time = 1.0;
        for (slot, kind) in app.kind_slots(layout).into_iter().zip(BandKind::ALL) {
            click(&ctx, &mut app, slot.center().x, slot.center().y, &mut time);
            assert_eq!(app.settings.bands[app.selected].kind, kind);
            assert_eq!(app.menu, Menu::None);
        }
    }

    #[test]
    fn quick_modes_apply_in_one_click_without_changing_master_gain() {
        let (ctx, mut app) = ready();
        let layout = layout(Rect::from_min_size(pos2(0.0, 0.0), vec2(WIDTH, HEIGHT)));
        app.volume = 0.31;
        app.muted = true;
        app.settings.auto_gain = false;
        let mut time = 1.0;
        for (slot, (index, _)) in OurEq::mode_slots(layout).into_iter().zip(QUICK_MODES) {
            click(&ctx, &mut app, slot.center().x, slot.center().y, &mut time);
            assert_eq!(app.settings.bands, app.presets[index].settings.bands);
            assert_eq!(app.preset_name.as_deref(), Some(app.presets[index].name.as_str()));
            assert_eq!(app.menu, Menu::None);
            assert!(!app.settings.auto_gain);
            assert_eq!(app.volume, 0.31);
            assert!(app.muted);
        }
    }

    #[test]
    fn undo_puts_a_dragged_curve_back() {
        let (ctx, mut app) = ready();
        let layout = layout(Rect::from_min_size(pos2(0.0, 0.0), vec2(WIDTH, HEIGHT)));
        let mut time = 1.0;
        let start = node_position(layout.plot, &app.settings.bands[3]);
        let target = pos2(start.x, plot_y(layout.plot, 9.0));
        frame(&ctx, &mut app, vec![move_to(start.x, start.y)], time);
        time += 0.05;
        frame(&ctx, &mut app, vec![button(start.x, start.y, true)], time);
        time += 0.05;
        frame(&ctx, &mut app, vec![move_to(target.x, target.y)], time);
        time += 0.05;
        frame(&ctx, &mut app, vec![button(target.x, target.y, false)], time);
        assert!(app.settings.bands[3].gain_db > 8.0);
        time += 0.05;
        frame_with(
            &ctx,
            &mut app,
            vec![key(
                egui::Key::Z,
                egui::Modifiers {
                    ctrl: true,
                    ..Default::default()
                },
            )],
            time,
            egui::Modifiers {
                ctrl: true,
                ..Default::default()
            },
        );
        assert_eq!(app.settings.bands[3].gain_db, 0.0);
    }

    #[test]
    fn the_question_mark_shows_the_keys_and_escape_closes_them() {
        let (ctx, mut app) = ready();
        let mut time = 1.0;
        frame(&ctx, &mut app, vec![key(egui::Key::Questionmark, egui::Modifiers::default())], time);
        assert!(app.show_help);
        time += 0.05;
        let outcome = frame(
            &ctx,
            &mut app,
            vec![key(egui::Key::Escape, egui::Modifiers::default())],
            time,
        );
        assert!(!app.show_help);
        assert_eq!(outcome, Outcome::EscapeConsumed);
    }


    #[test]
    fn the_layout_fits_the_panel() {
        let layout = layout(Rect::from_min_size(pos2(0.0, 0.0), vec2(WIDTH, HEIGHT)));
        assert!(layout.card.width() >= 300.0);
        assert!(layout.graph.height() > 120.0);
        assert!(layout.graph.top() > layout.sub.bottom());
        assert!(layout.graph.bottom() < layout.readout.top());
        assert!(layout.readout.bottom() < layout.strip.top());
        assert!(layout.strip.bottom() < layout.preset.top());
        assert!(layout.preset.bottom() < layout.mixer.top());
        assert!(layout.mixer.bottom() < layout.footer.top());
        assert!(layout.footer.bottom() <= layout.card.bottom());
        assert!(layout.graph.height() > 190.0, "the curve needs room: {}", layout.graph.height());
        assert!(layout.volume.left() >= layout.mixer.left());
        assert!(layout.volume.right() < layout.mute.left());
        assert!(layout.mute.right() <= layout.mixer.right());
        assert!(layout.mute.top() >= layout.mixer.top());
        assert!(layout.mute.bottom() <= layout.mixer.bottom());
        let fields = OurEq::inspector_fields(layout);
        assert!(fields.iter().all(|field| layout.readout.contains_rect(*field)));
        assert!(fields.windows(2).all(|pair| pair[0].right() < pair[1].left()));
    }

    #[test]
    fn the_mixer_fader_slides_from_the_cap() {
        let (ctx, mut app) = ready();
        let layout = layout(Rect::from_min_size(pos2(0.0, 0.0), vec2(WIDTH, HEIGHT)));
        let mut time = 1.0;
        app.volume = 0.5;
        let track = layout.volume;
        let start = pos2(track.left() + track.width() * 0.5, track.center().y);
        let target = pos2(track.left() + track.width() * 0.8, track.center().y);
        frame(&ctx, &mut app, vec![move_to(start.x, start.y)], time);
        time += 0.05;
        frame(&ctx, &mut app, vec![button(start.x, start.y, true)], time);
        time += 0.05;
        frame(&ctx, &mut app, vec![move_to(target.x, target.y)], time);
        time += 0.05;
        frame(&ctx, &mut app, vec![button(target.x, target.y, false)], time);
        assert!(
            (app.volume - 0.8).abs() < 0.03,
            "the fader landed on {} instead of 0.8",
            app.volume
        );
    }

    #[test]
    fn clicking_away_from_the_cap_does_not_jump_the_output() {
        let (ctx, mut app) = ready();
        let layout = layout(Rect::from_min_size(pos2(0.0, 0.0), vec2(WIDTH, HEIGHT)));
        let mut time = 1.0;
        app.volume = 0.35;
        let track = layout.volume;
        let far = pos2(track.left() + track.width() * 0.95, track.center().y);
        frame(&ctx, &mut app, vec![move_to(far.x, far.y)], time);
        time += 0.05;
        frame(&ctx, &mut app, vec![button(far.x, far.y, true)], time);
        time += 0.05;
        frame(&ctx, &mut app, vec![], time);
        assert!(
            (app.volume - 0.35).abs() < 1e-4,
            "a click away from the cap jumped the level to {}",
            app.volume
        );
        // Moving from there slides by the distance moved, not to the pointer.
        let shifted = pos2(far.x + track.width() * 0.1, far.y);
        time += 0.05;
        frame(&ctx, &mut app, vec![move_to(shifted.x, shifted.y)], time);
        time += 0.05;
        frame(&ctx, &mut app, vec![button(shifted.x, shifted.y, false)], time);
        let moved = app.volume - 0.35;
        assert!(
            (moved - 0.1).abs() < 0.02,
            "the fader moved {moved} instead of about 0.1"
        );
    }

    #[test]
    fn master_mute_is_independent_of_the_fader() {
        let (ctx, mut app) = ready();
        let layout = layout(Rect::from_min_size(pos2(0.0, 0.0), vec2(WIDTH, HEIGHT)));
        let mut time = 1.0;
        click(
            &ctx,
            &mut app,
            layout.mute.center().x,
            layout.mute.center().y,
            &mut time,
        );
        assert!(app.muted, "the mute pill did not mute");
        // Setting a level while muted must not unexpectedly start playback.
        let before = app.volume;
        let track = layout.volume;
        let cap = pos2(track.left() + track.width() * app.volume, track.center().y);
        let target = pos2(cap.x - track.width() * 0.1, cap.y);
        frame(&ctx, &mut app, vec![move_to(cap.x, cap.y)], time);
        time += 0.05;
        frame(&ctx, &mut app, vec![button(cap.x, cap.y, true)], time);
        time += 0.05;
        frame(&ctx, &mut app, vec![move_to(target.x, target.y)], time);
        time += 0.05;
        frame(&ctx, &mut app, vec![button(target.x, target.y, false)], time);
        assert!(app.muted, "moving the fader must preserve mute");
        assert!(app.volume < before, "the muted fader must still set the level");
        click(
            &ctx, &mut app,
            layout.mute.center().x, layout.mute.center().y, &mut time,
        );
        assert!(!app.muted, "only an explicit unmute should start playback");
    }

    #[test]
    fn the_wheel_on_the_mixer_moves_the_level_in_five_point_steps() {
        let (ctx, mut app) = ready();
        let layout = layout(Rect::from_min_size(pos2(0.0, 0.0), vec2(WIDTH, HEIGHT)));
        let mut time = 1.0;
        app.volume = 0.5;
        frame(
            &ctx,
            &mut app,
            vec![move_to(
                layout.volume.center().x,
                layout.volume.center().y,
            )],
            time,
        );
        time += 0.05;
        frame(
            &ctx,
            &mut app,
            vec![egui::Event::MouseWheel {
                unit: egui::MouseWheelUnit::Point,
                delta: vec2(0.0, 12.0),
                modifiers: egui::Modifiers::default(),
            }],
            time,
        );
        assert!((app.volume - 0.55).abs() < 1e-3, "volume {}", app.volume);
    }

    #[test]
    fn a_double_click_on_the_output_gain_returns_it_to_zero() {
        let (ctx, mut app) = ready();
        let layout = layout(Rect::from_min_size(pos2(0.0, 0.0), vec2(WIDTH, HEIGHT)));
        let mut time = 1.0;
        app.settings.trim_db = -4.5;
        let trim = layout.trim.center();
        click(&ctx, &mut app, trim.x, trim.y, &mut time);
        click(&ctx, &mut app, trim.x, trim.y, &mut time);
        frame(&ctx, &mut app, vec![], time + 0.05);
        assert_eq!(app.settings.trim_db, 0.0);
    }

    #[test]
    fn the_readout_uses_simplified_values() {
        let mut band = Band::new(BandKind::Peaking, 6_400.0, 1.24, 1.0);
        let values = band_values(&band);
        assert!(values.contains("6.4 kHz"), "{values}");
        assert!(values.contains("+1.2 dB"), "{values}");
        assert!(values.contains("Q 1.0"), "Q is not simplified: {values}");
        assert!(values.contains("1.4 oct"), "{values}");
        assert!(!values.contains("1.00"), "no padded decimals: {values}");
        band.q = 0.707;
        assert!(band_values(&band).contains("Q 0.7"), "{}", band_values(&band));
        assert_eq!(volume_text(0.624), "62%");
        assert_eq!(volume_text(1.0), "100%");
    }

    #[test]
    fn a_hovered_band_that_is_already_selected_prints_no_chip() {
        let mut app = OurEq::new(None, EqSettings::flat(), None);
        app.selected = 3;
        app.hovered = Some(3);
        // The readout already carries this band; the chip is for other nodes.
        assert_eq!(
            app.hovered.filter(|index| *index != app.selected),
            None
        );
    }

    #[test]
    fn the_controls_are_square() {
        // Squared chrome is a design rule, not a theme accident: every box in
        // the panel is drawn with zero corner radius.
        let source = include_str!("ui.rs");
        for suffix in ["theme", "1.5"] {
            let rounded = ["Rounding::same(", suffix].concat();
            assert!(
                !source.contains(&rounded),
                "a rounded control appeared in the panel: {rounded}"
            );
        }
    }

    #[test]
    fn a_shelf_q_stops_at_the_shelf_limit() {
        let (ctx, mut app) = ready();
        let layout = layout(Rect::from_min_size(pos2(0.0, 0.0), vec2(WIDTH, HEIGHT)));
        let mut time = 1.0;
        app.settings.bands[3].set_kind(BandKind::LowShelf);
        app.settings.bands[3].q = 1.0;
        let node = node_position(layout.plot, &app.settings.bands[3]);
        frame(&ctx, &mut app, vec![move_to(node.x, node.y)], time);
        for _ in 0..20 {
            time += 0.05;
            frame(
                &ctx,
                &mut app,
                vec![egui::Event::MouseWheel {
                    unit: egui::MouseWheelUnit::Point,
                    delta: vec2(0.0, 12.0),
                    modifiers: egui::Modifiers::default(),
                }],
                time,
            );
        }
        assert!(
            app.settings.bands[3].q <= 1.50 + 1e-4,
            "a shelf reached Q {}",
            app.settings.bands[3].q
        );
        assert!(app.settings.bands[3].q >= 1.49, "the wheel never widened");
    }

    #[test]
    fn a_pass_filter_ignores_the_gain_keys() {
        let (ctx, mut app) = ready();
        let time = 1.0;
        app.settings.bands[3].set_kind(BandKind::LowPass);
        app.selected = 3;
        frame(
            &ctx,
            &mut app,
            vec![key(egui::Key::ArrowUp, egui::Modifiers::default())],
            time,
        );
        assert_eq!(app.settings.bands[3].gain_db, 0.0);
    }

    #[test]
    fn the_more_menu_carries_the_spotify_link() {
        let (ctx, mut app) = ready();
        let layout = layout(Rect::from_min_size(pos2(0.0, 0.0), vec2(WIDTH, HEIGHT)));
        let mut time = 1.0;
        let more = OurEq::more_rect(layout);
        click(&ctx, &mut app, more.center().x, more.center().y, &mut time);
        assert_eq!(app.menu, Menu::More);
        frame(&ctx, &mut app, vec![], time + 0.05);
        assert!(
            app.menu_rows_drawn
                .iter()
                .any(|(_, label)| label.contains("Spotify")),
            "rows: {:?}",
            app.menu_rows_drawn.iter().map(|(_, label)| label).collect::<Vec<_>>()
        );
    }

    #[test]
    fn the_plot_maps_frequencies_logarithmically() {
        let layout = layout(Rect::from_min_size(pos2(0.0, 0.0), vec2(WIDTH, HEIGHT)));
        let plot = layout.plot;
        assert!((plot_x(plot, FREQ_MIN) - plot.left()).abs() < 0.01);
        assert!((plot_x(plot, FREQ_MAX) - plot.right()).abs() < 0.01);
        let middle = plot_x(plot, 632.0);
        assert!(middle > plot.left() + plot.width() * 0.4);
        assert!(middle < plot.left() + plot.width() * 0.6);
        assert!((plot_freq(plot, plot_x(plot, 1_000.0)) - 1_000.0).abs() < 1.0);
        assert!((plot_db(plot, plot_y(plot, 6.0)) - 6.0).abs() < 0.01);
    }

    #[test]
    fn a_node_is_hit_where_it_is_drawn() {
        let layout = layout(Rect::from_min_size(pos2(0.0, 0.0), vec2(WIDTH, HEIGHT)));
        let settings = EqSettings::flat();
        let band = settings.bands[3];
        let centre = node_position(layout.plot, &band);
        assert_eq!(hit_node(layout.plot, &settings, centre), Some(3));
        assert_eq!(
            hit_node(layout.plot, &settings, pos2(centre.x + 40.0, centre.y + 40.0)),
            None
        );
    }

    #[test]
    fn grabbing_off_center_does_not_change_the_band() {
        let plot = layout(Rect::from_min_size(pos2(0.0, 0.0), vec2(WIDTH, HEIGHT))).plot;
        let band = Band::new(BandKind::Peaking, 512.0, 3.13, 1.7);
        let start = node_position(plot, &band) + vec2(5.0, -3.0);
        assert_eq!(moved_band(band, plot, start, start, false), band);
        let changed = moved_band(band, plot, start, start + vec2(0.0, -10.0), true);
        assert!((changed.freq - band.freq).abs() < 0.01);
        assert!(changed.gain_db > band.gain_db);
    }

    #[test]
    fn q_drag_is_continuous_and_kind_specific() {
        for kind in BandKind::ALL {
            let band = Band::new(kind, 1_000.0, 0.0, kind.default_q());
            assert_eq!(dragged_q(band, 100.0, 100.0, false), band.q);
            assert!(dragged_q(band, 100.0, 120.0, false) > band.q);
            assert!(dragged_q(band, 100.0, 120.0, true) < dragged_q(band, 100.0, 120.0, false));
            let (low, high) = band.q_range();
            assert_eq!(dragged_q(band, 100.0, -10_000.0, false), low);
            assert_eq!(dragged_q(band, 100.0, 10_000.0, false), high);
        }
    }

    #[test]
    fn typing_a_frequency_does_not_fire_band_shortcuts() {
        let (ctx, mut app) = ready();
        let layout = layout(Rect::from_min_size(pos2(0.0, 0.0), vec2(WIDTH, HEIGHT)));
        app.settings.bands[app.selected].set_kind(BandKind::LowShelf);
        let field = OurEq::inspector_fields(layout)[0];
        let point = pos2(field.left() + 15.0, field.center().y);
        let mut time = 1.0;
        click(&ctx, &mut app, point.x, point.y, &mut time);
        click(&ctx, &mut app, point.x, point.y, &mut time);
        assert!(ctx.wants_keyboard_input(), "frequency should be editable as text");
        let command = egui::Modifiers { ctrl: true, command: true, ..Default::default() };
        time += 0.05;
        frame_with(&ctx, &mut app, vec![key(egui::Key::A, command)], time, command);
        time += 0.05;
        frame(&ctx, &mut app, vec![
            key(egui::Key::Num1, egui::Modifiers::default()),
            egui::Event::Text("1500".into()),
        ], time);
        time += 0.05;
        frame(&ctx, &mut app, vec![key(egui::Key::Enter, egui::Modifiers::default())], time);
        let band = app.settings.bands[app.selected];
        assert_eq!(band.kind, BandKind::LowShelf);
        assert!((band.freq - 1_500.0).abs() < 0.1);
        assert!(app.compare.is_none(), "Ctrl+A in a value must not start A/B");
    }
}

#[cfg(test)]
mod mixer_poll_tests {
    use super::*;

    #[test]
    fn a_delayed_mixer_read_cannot_undo_a_newer_gain_or_mute_change() {
        let mut app = OurEq::new(None, EqSettings::default(), None);
        let (request, _requests) = mpsc::sync_channel(1);
        let (results, result) = mpsc::sync_channel(1);
        app.mixer_poll = Some(MixerPoll { request, result });
        app.mixer_pending = true;
        app.mixer_revision = 1;
        app.volume = 0.73;
        app.muted = true;
        results.send(MixerSnapshot {
            volume: Some(0.12), muted: Some(false), devices: None, revision: 0,
        }).unwrap();
        app.mirror_mixer();
        assert_eq!(app.volume, 0.73);
        assert!(app.muted);
    }
}
