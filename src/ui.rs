//! The drop-down content: one quiet card that reads like the rest of the bar.
//!
//! The curve and six nodes are always visible, and only the band being
//! touched gets its values printed. Everything that is not used every minute —
//! presets, outputs, the analyzer side, compare, undo — lives in a menu.

use crate::audio::{self, Frame};
use crate::dsp::history::History;
use crate::dsp::preset::{Preset, PresetStore, builtin_presets};
use crate::dsp::snap;
use crate::dsp::{
    Analysis, BAND_COUNT, Band, BandKind, DISPLAY_FLOOR_DB, EqSettings, FREQ_MAX, FREQ_MIN,
    GAIN_LIMIT, ISO_THIRD_OCTAVE, TRIM_LIMIT,
};
use crate::paint::{Canvas, Textures};
use crate::soloist;
use std::sync::{Arc, Mutex};
use crate::controller::{Action, Controller, Save};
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
const SECTION_GAP: f32 = 12.0;
const CONTROL_GAP: f32 = 8.0;
const KNOB_HEIGHT: f32 = 42.0;
const VALUE_HEIGHT: f32 = 18.0;
const PICKER_WIDTH: f32 = 144.0;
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
    controls: Rect,
    graph: Rect,
    plot: Rect,
    music: Rect,
    preset: Rect,
    hint: Rect,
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

fn layout_for(rect: Rect) -> Layout {
    layout(rect)
}

fn layout(rect: Rect) -> Layout {
    let card = rect;
    let inner = Rect::from_min_max(
        pos2(card.left() + PAD_X, card.top() + PAD_Y),
        pos2(card.right() - PAD_X, card.bottom() - PAD_Y),
    );
    let footer = Rect::from_min_size(
        pos2(inner.left(), inner.bottom() - 32.0),
        vec2(inner.width(), 32.0),
    );
    let mixer = Rect::from_min_size(
        pos2(inner.left(), footer.top() - 10.0 - 32.0),
        vec2(inner.width(), 32.0),
    );
    let music = Rect::from_min_size(
        pos2(inner.left(), mixer.top() - 10.0 - 72.0),
        vec2(inner.width(), 72.0),
    );
    let preset = Rect::from_min_size(
        pos2(inner.left(), music.top() - SECTION_GAP - 32.0),
        vec2(inner.width(), 32.0),
    );
    let hint = Rect::from_min_size(
        pos2(inner.left(), preset.top() - CONTROL_GAP - 16.0),
        vec2(inner.width(), 16.0),
    );
    let header = Rect::from_min_size(inner.min, vec2(inner.width(), 34.0));
    let controls = Rect::from_min_size(
        pos2(inner.left(), hint.top() - SECTION_GAP - KNOB_HEIGHT - VALUE_HEIGHT),
        vec2(inner.width(), KNOB_HEIGHT + VALUE_HEIGHT),
    );
    let graph = Rect::from_min_max(
        pos2(inner.left(), header.bottom() + 10.0),
        pos2(inner.right(), controls.top() - SECTION_GAP),
    );
    let plot = Rect::from_min_max(
        pos2(graph.left(), graph.top() + 8.0),
        pos2(graph.right() - 3.0, graph.bottom() - 24.0),
    );
    let trim = Rect::from_min_size(
        pos2(footer.left() + 44.0, footer.center().y - 1.5),
        vec2(160.0, 3.0),
    );
    let mute = Rect::from_min_size(
        pos2(mixer.left(), mixer.center().y - 13.0),
        vec2(26.0, 26.0),
    );
    let volume = Rect::from_min_size(
        pos2(mute.right() + 10.0, mixer.center().y - 1.5),
        vec2(mixer.right() - 52.0 - mute.right() - 10.0, 3.0),
    );
    Layout { card, header, controls, graph, plot, music, preset, hint, mixer, footer, trim, volume, mute }
}

impl Layout {
    fn band_selector(self) -> Rect {
        Rect::from_center_size(
            pos2(self.controls.left() + PICKER_WIDTH / 2.0, self.controls.center().y),
            vec2(PICKER_WIDTH, 24.0),
        )
    }

    fn parameter(self, index: usize) -> Rect {
        let width = (self.controls.width() - PICKER_WIDTH - 3.0 * CONTROL_GAP) / 3.0;
        let right = self.controls.right() - (2 - index) as f32 * (width + CONTROL_GAP);
        Rect::from_min_max(
            pos2(right - width, self.controls.top()),
            pos2(right, self.controls.bottom()),
        )
    }

    fn knob_center(self, index: usize) -> Pos2 {
        pos2(self.parameter(index).center().x - 10.0, self.controls.top() + KNOB_HEIGHT / 2.0)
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

/// The classic parametric heart curve, sampled into a closed polygon.
fn heart_points(center: Pos2, radius: f32) -> Vec<Pos2> {
    const STEPS: usize = 64;
    (0..=STEPS)
        .map(|step| {
            let t = step as f32 / STEPS as f32 * std::f32::consts::TAU;
            let x = 16.0_f32 * t.sin().powi(3);
            let y = 13.0_f32 * t.cos() - 5.0_f32 * (2.0_f32 * t).cos()
                - 2.0_f32 * (3.0_f32 * t).cos() - (4.0_f32 * t).cos();
            pos2(center.x + x * radius / 16.0, center.y - y * radius / 16.0)
        })
        .collect()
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

fn limiter_rect(layout: Layout) -> Rect {
    Rect::from_center_size(
        pos2(layout.footer.right() - 45.0, layout.footer.center().y),
        vec2(90.0, 24.0),
    )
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
    Outputs,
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

struct HeartRequest {
    revision: u64,
    mutation: bool,
    result: std::sync::mpsc::Receiver<Result<bool, soloist::AccountError>>,
}

pub struct OurEq {
    controller: Option<Controller>,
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
    preset_name: Option<String>,
    preset_snapshot: Option<EqSettings>,
    startup_error: Option<String>,
    wheel_note: Option<(usize, f64)>,
    show_help: bool,
    menu_fresh: bool,
    menu_rows_drawn: Vec<(Rect, String)>,
    /// The mixer: the output's level, the same number the system volume shows.
    volume: f32,
    muted: bool,
    /// Throttle the mixer writes while a fader is moving; the release writes
    /// the exact final level.
    spectrum_view: SpectrumView,
    spotify: soloist::State,
    spotify_pending: bool,
    play_hit: Option<Rect>,
    play_id: Option<egui::Id>,
    play_intent: Option<bool>,
    transport_submission: Option<Arc<soloist::Update>>,
    spotify_update: Option<Arc<soloist::Update>>,
    spotify_enabled: bool,
    /// The draw rate the shell achieved over its last window; published so the
    /// panel's smoothness can be checked from `--status`.
    fps: f32,
    player_result: Option<Arc<Mutex<Option<Result<String, String>>>>>,
    heart_saved: Option<bool>,
    heart_uri: Option<String>,
    heart_revision: u64,
    heart_request: Option<HeartRequest>,
    heart_connect_needed: bool,
    art_source: Option<String>,
    art_texture: Option<egui::TextureHandle>,
    art_result: Option<std::sync::mpsc::Receiver<Option<egui::ColorImage>>>,
    shown_error: Option<String>,
    last_volume: u64,
    snapshot: Option<Arc<crate::controller::Snapshot>>,
    last_edit: u64,
    integrated: bool,
}






impl OurEq {
    pub fn new(controller: Option<Controller>, settings: EqSettings, error: Option<String>) -> Self {
        let store = PresetStore::new(audio::data_directory().join("presets"));
        let mut presets = builtin_presets();
        presets.extend(store.list());
        Self {
            controller,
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
            preset_name: None,
            preset_snapshot: None,
            startup_error: error,
            wheel_note: None,
            show_help: false,
            menu_fresh: false,
            menu_rows_drawn: Vec::new(),
            volume: audio::output_volume().unwrap_or(1.0),
            muted: audio::output_muted(),
            spectrum_view: SpectrumView::Mix,
            spotify: soloist::State::default(),
            spotify_pending: false,
            play_hit: None,
            play_id: None,
            play_intent: None,
            transport_submission: None,
            spotify_update: None,
            spotify_enabled: !cfg!(test),
            fps: 0.0,
            player_result: None,
            heart_saved: None,
            heart_uri: None,
            heart_revision: 0,
            heart_request: None,
            heart_connect_needed: false,
            art_source: None,
            art_texture: None,
            art_result: None,
            shown_error: None,
            last_volume: 0,
            snapshot: None,
            last_edit: 0,
            integrated: false,
        }
    }

    /// The shell calls this each time the panel drops down, so the theme is
    /// re-read before drawing the current response.
    pub fn with_integration(mut self, integrated: bool) -> Self {
        self.integrated = integrated;
        self
    }

    pub fn opened(&mut self) {
        self.play_hit = None;
        self.theme = Theme::load();
        self.menu = Menu::None;
        self.text_entry = TextEntry::None;
        self.drag = None;
        self.show_help = false;
        if let Some(controller) = &self.controller {
            controller.spotify.refresh();
        }
        if self.heart_request.is_none() && let Some(uri) = self.heart_uri.clone() {
            self.start_heart_action("saved-status", uri);
        }
    }

    /// The physical output owns both level and mute. Moving the fader must not
    /// clear a mute the owner deliberately left in place.
    fn set_volume(&mut self, level: f32) {
        self.volume = level.clamp(0.0, 1.0);
        if let Some(sequence) = self.send(Action::Volume((self.volume * 100.0).round() as u8)) {
            self.last_volume = sequence;
        }
    }
    fn send(&mut self, action: Action) -> Option<u64> {
        match self.controller.as_ref()?.send(action, None) {
            Ok(sequence) => Some(sequence),
            Err(error) => { self.notice(error, 2.4); None }
        }
    }


    /// Set the mixer from outside the panel: the bar, a script or the volume
    /// wheel all land here.
    pub fn set_fps(&mut self, fps: f32) {
        self.fps = fps;
    }

    pub fn set_output_level(&mut self, level: f32) {
        self.set_volume(level);
    }

    pub fn step_output_level(&mut self, percent: f32) {
        if let Some(sequence) = self.send(Action::VolumeStep(percent)) {
            self.last_volume = sequence;
        }
    }


    /// Keep the published state current while the panel is folded. The bar
    /// item reads the volume and the meter from the same file whether the panel
    /// is open or not, so a folded equalizer must not publish a stale meter.
    pub fn refresh(&mut self) {
    }

    fn toggle_mute(&mut self) {
        if self.controller.is_none() {
            self.muted = !self.muted;
        } else if let Some(sequence) = self.send(Action::MuteToggle) {
            self.last_volume = sequence;
            self.muted = !self.muted;
        }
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

    fn available_transport(&self, index: usize) -> Option<soloist::Transport> {
        if !self.spotify.linked() || self.player_result.is_some() {
            return None;
        }
        match index {
            0 if self.spotify.active && self.spotify.track.is_some() => Some(soloist::Transport::Previous),
            1 => Some(if self.spotify.active && self.spotify.playing { soloist::Transport::Pause } else { soloist::Transport::Play }),
            2 if self.spotify.active && self.spotify.track.is_some() => Some(soloist::Transport::Next),
            _ => None,
        }
    }

    fn transport_action(&self, index: usize) -> Option<soloist::Transport> {
        if self.spotify_pending { None } else { self.available_transport(index) }
    }

    fn request_transport(&mut self, index: usize) {
        let Some(action) = self.transport_action(index) else { return };
        let Some(controller) = &self.controller else { return };
        match controller.spotify.send(action) {
            Ok(()) => {
                self.spotify_pending = true;
                self.transport_submission = self.spotify_update.clone();
            }
            Err(error) => {
                self.play_intent = None;
                self.notice(error, 2.4);
            }
        }
    }

    fn playing_here(&self) -> bool {
        self.spotify.active && self.spotify.playing
    }

    fn playback_icon(&self) -> bool {
        self.play_intent.unwrap_or_else(|| self.playing_here())
    }

    fn submit_play_intent(&mut self) {
        if self.spotify_pending { return; }
        if let Some(target) = self.play_intent {
            if target == self.playing_here() || self.available_transport(1).is_none() {
                self.play_intent = None;
            } else {
                self.request_transport(1);
            }
        }
    }

    pub(crate) fn press_playback(&mut self, pos: Pos2) -> bool {
        if !self.play_hit.is_some_and(|rect| rect.contains(pos))
            || self.show_help || self.menu != Menu::None || self.drag.is_some()
        {
            return false;
        }
        self.poll_transport();
        if self.available_transport(1).is_none() { return false; }
        self.play_intent = Some(!self.playback_icon());
        self.submit_play_intent();
        true
    }

    pub(crate) fn press_playback_key(&mut self, context: &egui::Context, enter: bool) -> bool {
        let focused = context.memory(|memory| memory.focused());
        if (enter || focused.is_some()) && focused != self.play_id {
            return false;
        }
        if self.text_entry != TextEntry::None { return false; }
        self.play_hit.is_some_and(|rect| self.press_playback(rect.center()))
    }

    fn sample_rate(&self) -> f32 {
        self.snapshot.as_ref().map(|state| state.rate as f32)
            .unwrap_or(audio::DEFAULT_RATE as f32)
    }


    fn refresh_presets(&mut self) {
        let mut presets = builtin_presets();
        presets.extend(self.store.list());
        self.presets = presets;
    }

    fn commit(&mut self, continuous: bool) {
        self.settings.sanitize();
        if continuous {
            self.history.amend(self.settings);
        } else {
            self.history.record(self.settings);
        }
        let save = if continuous { Save::Live } else { Save::Profile };
        let generation = self.snapshot.as_ref().map(|state| state.generation).unwrap_or(0);
        let edit = crate::controller::Edit {
            settings: self.settings,
            preset: self.preset_name.clone(),
            save,
            generation,
            set_bypass: false,
        };
        if let Some(sequence) = self.send(Action::Edit(edit)) {
            self.last_edit = sequence;
        }
        if !continuous && self.controller.is_none() {
            let target = self.snapshot.as_ref().map(|state| state.target.clone()).unwrap_or_default();
            audio::save_profile(&target, &self.settings, self.preset_name.as_deref());
        }
    }


    fn apply_preset(&mut self, index: usize) {
        let Some(preset) = self.presets.get(index).cloned() else {
            return;
        };
        let mut settings = preset.settings;
        settings.bypass = self.settings.bypass;
        settings.analyze = self.settings.analyze;
        settings.limiter = self.settings.limiter;
        settings.sanitize();
        self.settings = settings;
        self.preset_name = Some(preset.name.clone());
        self.preset_snapshot = Some(preset.settings);
        self.compare = None;
        let save = Save::Profile;
        let generation = self.snapshot.as_ref().map(|state| state.generation).unwrap_or(0);
        let edit = crate::controller::Edit {
            settings: self.settings,
            preset: self.preset_name.clone(),
            save,
            generation,
            set_bypass: false,
        };
        if let Some(sequence) = self.send(Action::Edit(edit)) {
            self.last_edit = sequence;
        }
        self.history.record(self.settings);
        self.notice(preset.name, 1.4);
    }


    fn apply_undo(&mut self) {
        if let Some(settings) = self.history.undo() {
            self.settings = settings;
            let generation = self.snapshot.as_ref().map(|state| state.generation).unwrap_or(0);
            let edit = crate::controller::Edit {
                settings: self.settings,
                preset: self.preset_name.clone(),
                save: crate::controller::Save::Live,
                generation,
                set_bypass: false,
            };
            if let Some(sequence) = self.send(Action::Edit(edit)) {
                self.last_edit = sequence;
            }
        }
    }


    fn apply_redo(&mut self) {
        if let Some(settings) = self.history.redo() {
            self.settings = settings;
            let generation = self.snapshot.as_ref().map(|state| state.generation).unwrap_or(0);
            let edit = crate::controller::Edit {
                settings: self.settings,
                preset: self.preset_name.clone(),
                save: crate::controller::Save::Live,
                generation,
                set_bypass: false,
            };
            if let Some(sequence) = self.send(Action::Edit(edit)) {
                self.last_edit = sequence;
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

    fn saved_preset(&self, name: &str) -> bool {
        self.presets.iter().any(|preset| preset.name == name)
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
                self.settings = flat;
                self.notice("B — untouched", 1.6);
            }
        }
        let generation = self.snapshot.as_ref().map(|state| state.generation).unwrap_or(0);
        let edit = crate::controller::Edit {
            settings: self.settings,
            preset: self.preset_name.clone(),
            save: crate::controller::Save::Live,
            generation,
            set_bypass: false,
        };
        if let Some(sequence) = self.send(Action::Edit(edit)) {
            self.last_edit = sequence;
        }
    }

    /// Flip the bypass from outside the panel; the bar's right-click uses it.
    pub fn toggle_bypass(&mut self) {
        if self.controller.is_some() {
            if let Some(sequence) = self.send(Action::Bypass(None)) {
                self.last_edit = sequence;
                self.settings.bypass = !self.settings.bypass;
            }
        } else {
            self.settings.bypass = !self.settings.bypass;
            self.commit(false);
        }
    }

    fn reset_shape(&mut self) {
        let mut flat = EqSettings::flat();
        flat.bypass = self.settings.bypass;
        flat.analyze = self.settings.analyze;
        flat.limiter = self.settings.limiter;
        self.settings = flat;
        self.preset_name = Some("Flat".into());
        self.preset_snapshot = Some(EqSettings::flat());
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
                self.send(Action::Output(name));
                self.menu = Menu::None;
            }
            Choice::Analyze(analysis) => {
                self.settings.analyze = analysis;
                self.commit(false);
                self.menu = Menu::None;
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
                        let generation = self.snapshot.as_ref().map(|state| state.generation).unwrap_or(0);
                        let edit = crate::controller::Edit {
                            settings: self.settings,
                            preset: self.preset_name.clone(),
                            save: crate::controller::Save::Live,
                            generation,
                            set_bypass: false,
                        };
                        if let Some(sequence) = self.send(Action::Edit(edit)) {
                            self.last_edit = sequence;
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

    fn mode_slots(layout: Layout) -> [Rect; 4] {
        let width = (layout.preset.width() - PICKER_WIDTH - 4.0 * CONTROL_GAP) / 4.0;
        std::array::from_fn(|index| Rect::from_min_size(
            layout.preset.min + vec2(index as f32 * (width + CONTROL_GAP), 0.0),
            vec2(width, layout.preset.height()),
        ))
    }

    fn preset_button(layout: Layout) -> Rect {
        Rect::from_min_max(
            pos2(layout.preset.right() - PICKER_WIDTH, layout.preset.top()),
            layout.preset.max,
        )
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
        // egui maps Shift+vertical wheel to the horizontal axis.
        let scroll = ctx.input(|input| input.raw_scroll_delta.y
            + if input.modifiers.shift { input.raw_scroll_delta.x } else { 0.0 });
        let fine = ctx.input(|input| input.modifiers.alt);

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
            let step = if ctx.input(|input| input.modifiers.shift) { 0.05 } else { 0.01 };
            if layout.volume.expand2(vec2(6.0, 10.0)).contains(position) {
                let level = if scroll > 0.0 {
                    self.volume + step
                } else {
                    self.volume - step
                };
                self.set_volume(level);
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

        if pressed
            && let Some(position) = pointer
        {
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


        if ctx.input(|input| input.pointer.any_released()) {
            match self.drag.take() {
                Some(Drag::Volume(_)) => {}
                Some(_) => self.commit(false),
                None => {}
            }
        }

        if clicked && let Some(position) = pointer {
            if layout.mute.contains(position) {
                self.toggle_mute();
            }
            if limiter_rect(layout).contains(position) {
                self.perform(Choice::ToggleLimiter);
            }
            if let Some(index) = Self::mode_slots(layout).iter().position(|slot| slot.contains(position)) {
                self.apply_preset(QUICK_MODES[index].0);
            } else if Self::preset_button(layout).contains(position) {
                self.menu = Menu::Presets;
                self.menu_fresh = true;
            }
        }

        if !ctx.wants_keyboard_input()
            && pointer.is_some_and(|position| layout.volume.expand2(vec2(7.0, 10.0)).contains(position)) {
            let direction = ctx.input(|input| {
                i32::from(input.key_pressed(egui::Key::ArrowUp) || input.key_pressed(egui::Key::ArrowRight))
                    - i32::from(input.key_pressed(egui::Key::ArrowDown) || input.key_pressed(egui::Key::ArrowLeft))
            });
            if direction != 0 {
                let step = if ctx.input(|input| input.modifiers.shift) { 0.05 } else { 0.01 };
                self.set_volume(self.volume + direction as f32 * step);
                return;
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
        let help = false;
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
            self.toggle_bypass();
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
            .is_some_and(|name| self.saved_preset(name));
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
                for kind in BandKind::ALL {
                    rows.push(row(Choice::SetKind(kind), kind.label(), None,
                        self.settings.bands[self.selected].kind == kind, true));
                }
                rows.push(row(Choice::ToggleSolo(self.selected), "Audition selected band", Some("S"),
                    self.settings.solo == Some(self.selected), true));
                rows.push(row(Choice::Compare, "Compare with flat", Some("A"), self.compare.is_some(), true));
                rows.push(row(Choice::ResetShape, "Reset equalizer", Some("R"), false, true));
            }
            Menu::Outputs => {
                if let Some(state) = &self.snapshot {
                    for device in state.devices.iter() {
                        rows.push(row(Choice::Output(device.name.clone()), &device.label,
                            Some(&device.format), device.name == state.target, true));
                    }
                }
                if rows.is_empty() {
                    let mut empty = row(Choice::Help, "No outputs available", None, false, false);
                    empty.choice = None;
                    rows.push(empty);
                }
            }
            Menu::Player | Menu::None => {}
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
            Menu::None => (layout.card.left(), layout.card.top()),
            _ => (layout.header.right() - MENU_WIDTH, layout.header.bottom() + 6.0),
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
                            ui_font(scale::BODY),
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
                let offset = if row.meta.is_some() { meta_width + 9.0 } else { 0.0 };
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


    fn draw(&mut self, ui: &mut egui::Ui, layout: Layout) {
        let painter = ui.painter().clone();
        let pointer = ui.ctx().input(|input| input.pointer.hover_pos());
        let theme = self.theme.clone();
        let radius = Rounding::ZERO;

        gradient(&painter, layout.card, theme.card_top(), theme.card_bottom());
        // Per-edge border, matching omarchy's popup border spec.
        let edges = theme.border_edges;
        for (edge, width) in [
            (Rect::from_min_max(pos2(layout.card.left(), layout.card.top()), pos2(layout.card.right(), layout.card.top() + 1.0)), edges[0]),
            (Rect::from_min_max(pos2(layout.card.right() - 1.0, layout.card.top()), pos2(layout.card.right(), layout.card.bottom())), edges[1]),
            (Rect::from_min_max(pos2(layout.card.left(), layout.card.bottom() - 1.0), pos2(layout.card.right(), layout.card.bottom())), edges[2]),
            (Rect::from_min_max(pos2(layout.card.left(), layout.card.top()), pos2(layout.card.left() + 1.0, layout.card.bottom())), edges[3]),
        ] {
            painter.rect_filled(edge, radius, Stroke::new(width, theme.border).color);
        }
        painter.line_segment(
            [
                pos2(layout.card.left() + PAD_X, layout.card.top() + theme.border_width + 0.5),
                pos2(layout.card.right() - PAD_X, layout.card.top() + theme.border_width + 0.5),
            ],
            Stroke::new(1.0_f32, alpha(theme.foreground, 0.035)),
        );

        self.draw_header(ui, layout);
        self.draw_band_controls(ui, layout);
        self.draw_graph(&painter, layout, pointer);
        self.draw_music(ui, &painter, layout, pointer);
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

    fn draw_header(&mut self, ui: &mut egui::Ui, layout: Layout) {
        let theme = self.theme.clone();
        ui.painter().text(layout.header.left_center(), Align2::LEFT_CENTER, "OurEQ",
            strong_font(theme.font_size(scale::CONTROL)), theme.foreground);
        ui.painter().line_segment(
            [layout.header.left_bottom(), layout.header.right_bottom()],
            Stroke::new(1.0_f32, alpha(theme.foreground, 0.10)));
        let menu = Rect::from_min_size(
            pos2(layout.header.right() - 62.0, layout.header.top()), vec2(62.0, 28.0));
        let toggle = Rect::from_min_size(menu.min - vec2(102.0, 0.0), vec2(94.0, 28.0));
        let outputs = Rect::from_min_size(toggle.min - vec2(106.0, 0.0), vec2(98.0, 28.0));
        let can_edit = self.menu == Menu::None;
        if ui.put(toggle, egui::Button::new(if self.settings.bypass { "EQ off" } else { "EQ on" })
            .fill(alpha(if self.settings.bypass { theme.muted } else { theme.accent }, 0.14)))
            .clicked() && can_edit {
            self.toggle_bypass();
        }
        let label = self.snapshot.as_ref().map_or("No output", |state| state.device_label.as_str());
        if ui.put(outputs, egui::Button::new("Output ▾")).on_hover_text(label).clicked() {
            self.menu = if self.menu == Menu::Outputs { Menu::None } else { Menu::Outputs };
            self.text_entry = TextEntry::None;
            self.menu_fresh = true;
        }
        if ui.put(menu, egui::Button::new("Menu")).clicked() {
            self.menu = if self.menu == Menu::More { Menu::None } else { Menu::More };
            self.text_entry = TextEntry::None;
            self.menu_fresh = true;
        }
    }

    fn draw_band_controls(&mut self, ui: &mut egui::Ui, layout: Layout) {
        let theme = self.theme.clone();
        let enabled = self.menu == Menu::None && !self.show_help;
        if ui.put(layout.band_selector(), egui::Button::new(format!("Band {} · {}", self.selected + 1,
            self.settings.bands[self.selected].kind.label()))).clicked() && enabled {
            self.selected = (self.selected + 1) % BAND_COUNT;
        }
        ui.painter().text(layout.hint.left_center(),
            Align2::LEFT_CENTER, "Drag / Alt: fine · Click value to type",
            ui_font(theme.font_size(scale::LABEL)), theme.muted);
        let mut band = self.settings.bands[self.selected];
        let before = band;
        let fine = ui.input(|input| input.modifiers.alt);
        let mut continuous = false;
        let mut finished = false;
        for index in 0..3 {
            let center = layout.knob_center(index);
            let rect = Rect::from_center_size(center, vec2(38.0, 42.0));
            let (name, value, low, high, logarithmic, speed) = match index {
                0 => ("Hz", &mut band.freq, FREQ_MIN, FREQ_MAX, true, if fine { 0.1 } else { 1.0 }),
                1 => ("dB", &mut band.gain_db, -GAIN_LIMIT, GAIN_LIMIT, false, if fine { 0.01 } else { 0.1 }),
                _ => {
                    let (low, high) = before.q_range();
                    ("Q", &mut band.q, low, high, true, if fine { 0.001 } else { 0.01 })
                }
            };
            let active = enabled && (index != 1 || before.kind.uses_gain());
            let response = ui.interact(rect, ui.id().with(("rotary", self.selected, index)),
                if active { egui::Sense::drag() } else { egui::Sense::hover() });
            if response.dragged() {
                let delta = ui.input(|input| input.pointer.delta());
                let travel = (delta.x - delta.y) / if fine { 2400.0 } else { 240.0 };
                *value = if logarithmic {
                    (*value * (travel * (high / low).ln()).exp()).clamp(low, high)
                } else {
                    (*value + travel * (high - low)).clamp(low, high)
                };
                continuous = true;
            }
            finished |= response.drag_stopped();
            let ratio = if logarithmic { (*value / low).ln() / (high / low).ln() }
                else { (*value - low) / (high - low) };
            let color = if active { theme.accent } else { theme.muted };
            ui.painter().circle_stroke(center, 17.0, Stroke::new(1.0_f32, alpha(theme.foreground, 0.18)));
            ui.painter().circle_filled(center, 14.0, mix(theme.background, theme.foreground, 0.08));
            let angle = std::f32::consts::PI * (0.75 + ratio * 1.5);
            let direction = vec2(angle.cos(), angle.sin());
            ui.painter().line_segment([center + direction * 7.0, center + direction * 13.0],
                Stroke::new(2.0_f32, color));
            ui.painter().text(center + vec2(25.0, 0.0), Align2::LEFT_CENTER, name,
                ui_font(theme.font_size(scale::LABEL)), theme.muted);
            let column = layout.parameter(index);
            let value_rect = Rect::from_min_max(
                pos2(column.left(), column.bottom() - VALUE_HEIGHT), column.max,
            );
            let response = ui.allocate_new_ui(egui::UiBuilder::new().max_rect(value_rect)
                .layout(egui::Layout::centered_and_justified(egui::Direction::TopDown)), |ui| {
                let decimals = if index == 2 { 2 } else { 1 };
                ui.add_enabled(active, egui::DragValue::new(value).range(low..=high)
                    .speed(speed).max_decimals(decimals)
                    .custom_formatter(move |shown, _| {
                        if index == 0 { format!("{shown:.0}") }
                        else if index == 1 { format!("{shown:.1}") }
                        else { format!("{shown:.2}") }
                    }))
            }).inner;
            continuous |= response.dragged();
            finished |= response.drag_stopped();
        }
        if band != before {
            self.settings.bands[self.selected] = band;
            self.commit(continuous);
        }
        if finished {
            self.commit(false);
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
                    pos2(plot.right() - 4.0, y),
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
    /// The music cluster: the playing track, its save state, and transport —
    /// one row under the curve, always reachable.
    fn draw_music(&mut self, ui: &mut egui::Ui, painter: &egui::Painter, layout: Layout, pointer: Option<Pos2>) {
        let theme = self.theme.clone();
        let ui_font = |size| ui_font(theme.font_size(size));
        let strong_font = |size| strong_font(theme.font_size(size));
        let row = layout.music;

        let art = Rect::from_min_size(pos2(row.left(), row.top()), vec2(64.0, 64.0));
        if let Some(texture) = &self.art_texture {
            painter.image(texture.id(), art,
                Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)), egui::Color32::WHITE);
        } else {
            painter.rect_filled(art, Rounding::ZERO, alpha(theme.foreground, 0.06));
            painter.text(art.center(), Align2::CENTER_CENTER, "♪",
                ui_font(theme.font_size(26.0)), alpha(theme.muted, 0.7));
        }

        let track = self.spotify.song.as_ref().map(|song| song.title.clone())
            .or(self.spotify.track.clone()).unwrap_or_else(|| "Nothing playing".into());
        let artist = self.spotify.song.as_ref().map(|song| song.artist().to_string()).unwrap_or_default();
        let column_width = row.width() - 64.0 - 10.0 - 186.0 - 8.0;
        let column = Rect::from_min_size(
            pos2(art.right() + 10.0, row.top() + 6.0), vec2(column_width.max(80.0), row.height() - 10.0));
        painter.text(pos2(column.left(), column.top()), Align2::LEFT_TOP,
            truncate(painter, &track, strong_font(scale::BODY), column.width()),
            strong_font(scale::BODY), theme.foreground);
        painter.text(pos2(column.left(), column.top() + 22.0), Align2::LEFT_TOP,
            truncate(painter, &artist, ui_font(scale::MICRO), column.width()),
            ui_font(scale::MICRO), alpha(theme.muted, 0.75));

        let heart_rect = Rect::from_min_size(
            pos2(row.right() - 40.0, row.center().y - 15.0), vec2(40.0, 30.0));
        let heart_hovered = pointer.is_some_and(|position| heart_rect.contains(position));
        painter.rect_filled(heart_rect, Rounding::ZERO,
            alpha(theme.foreground, if heart_hovered { 0.08 } else { 0.0 }));
        // The heart is drawn as a filled vector shape: font glyphs for this
        // render malformed at panel scale.
        let (fill, stroke) = match (self.heart_request.is_some(), self.heart_saved) {
            (true, _) => (Color32::TRANSPARENT, Stroke::new(1.4_f32, alpha(theme.muted, 0.8))),
            (false, Some(true)) => (theme.accent, Stroke::NONE),
            (false, Some(false)) => (Color32::TRANSPARENT, Stroke::new(1.4_f32, theme.foreground)),
            (false, None) => (Color32::TRANSPARENT, Stroke::new(1.4_f32, alpha(theme.muted, 0.6))),
        };
        painter.add(Shape::Path(egui::epaint::PathShape {
            points: heart_points(heart_rect.center(), 9.0),
            closed: true,
            fill,
            stroke: stroke.into(),
        }));
        let tooltip = match (self.heart_uri.is_some(), self.heart_request.is_some(), self.heart_saved) {
            (false, _, _) => "Play a Spotify song to use Liked Songs",
            (_, true, _) => "Waiting for Spotify",
            (_, _, Some(true)) => "Remove from Spotify Liked Songs",
            (_, _, Some(false)) => "Save to Spotify Liked Songs",
            (_, _, None) if self.heart_connect_needed => "Connect Spotify to save songs",
            _ => "Check Spotify Liked Songs",
        };
        let can_click = self.heart_uri.is_some() && self.heart_request.is_none()
            && !self.heart_connect_needed && self.menu == Menu::None;
        let heart_clicked = ui.interact(heart_rect, ui.id().with("spotify-heart"),
            if can_click { egui::Sense::click() } else { egui::Sense::hover() })
            .on_hover_text(tooltip).clicked();

        let show_pause = self.playback_icon();
        let next_rect = Rect::from_min_size(
            pos2(heart_rect.left() - 6.0 - 40.0, row.center().y - 15.0), vec2(40.0, 30.0));
        let play_rect = Rect::from_min_size(
            pos2(next_rect.left() - 6.0 - 48.0, row.center().y - 15.0), vec2(48.0, 30.0));
        let prev_rect = Rect::from_min_size(
            pos2(play_rect.left() - 6.0 - 40.0, row.center().y - 15.0), vec2(40.0, 30.0));
        let mut requested: Option<usize> = None;
        for (rect, index, glyph, tooltip) in [
            (prev_rect, 0usize, "󰒮", "Previous track"),
            (next_rect, 2usize, "󰒭", "Next track"),
        ] {
            let available = self.available_transport(index).is_some();
            let enabled = available && !self.spotify_pending;
            let hovered = pointer.is_some_and(|position| rect.contains(position));
            painter.rect_filled(rect, Rounding::ZERO, alpha(theme.foreground,
                if hovered && enabled { 0.08 } else { 0.0 }));
            painter.text(rect.center(), Align2::CENTER_CENTER, glyph,
                ui_font(theme.font_size(19.0)),
                if available { theme.foreground } else { alpha(theme.muted, 0.4) });
            if enabled && ui.interact(rect, ui.id().with(("transport", index)), egui::Sense::click()).clicked() {
                requested = Some(index);
            }
            ui.interact(rect, ui.id().with(("transport-hover", index)), egui::Sense::hover())
                .on_hover_text(tooltip);
        }
        let play_available = self.available_transport(1).is_some();
        self.play_hit = play_available.then(|| play_rect.intersect(ui.clip_rect()));
        let hovered = pointer.is_some_and(|position| play_rect.contains(position));
        painter.rect_filled(play_rect, Rounding::ZERO,
            if play_available {
                theme.accent
            } else if hovered {
                alpha(theme.foreground, 0.08)
            } else {
                alpha(theme.foreground, 0.04)
            });
        painter.text(play_rect.center(), Align2::CENTER_CENTER,
            if show_pause { "󰏤" } else { "󰐊" },
            ui_font(theme.font_size(19.0)),
            if play_available { theme.background } else { alpha(theme.muted, 0.5) });
        let play_id = ui.id().with(("transport", 1usize));
        self.play_id = play_available.then_some(play_id);
        let play = ui.interact(play_rect, play_id,
            if play_available { egui::Sense::click() } else { egui::Sense::hover() })
            .on_hover_text(if show_pause { "Pause" } else { "Play" });
        // Native pointer input is already dispatched; retain egui activation.
        if play.clicked() && !ui.input(|input| input.pointer.primary_clicked()) {
            self.press_playback(play_rect.center());
        }

        if self.heart_connect_needed {
            let connect = Rect::from_min_size(
                pos2(column.left(), column.top() + 43.0), vec2(column.width(), 22.0));
            if ui.put(connect, egui::Button::new("Connect Spotify")).clicked()
                && self.heart_request.is_none() && self.menu == Menu::None {
                match std::process::Command::new("oureq-spotify").arg("--connect").spawn() {
                    Ok(mut child) => {
                        std::thread::spawn(move || { let _ = child.wait(); });
                        self.heart_connect_needed = false;
                        self.notice("Connect in Ouros Music, then click the heart to check", 4.0);
                    }
                    Err(error) => self.notice(error.to_string(), 4.0),
                }
            }
        }
        if heart_clicked && let Some(uri) = self.heart_uri.clone() {
            let action = match self.heart_saved {
                Some(true) => "unlike",
                Some(false) => "like",
                None => "saved-status",
            };
            self.start_heart_action(action, uri);
        }
        if self.menu == Menu::None && !self.show_help && let Some(index) = requested {
            self.request_transport(index);
        }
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
                painter.rect_filled(bar, Rounding { nw: 1.5, ne: 1.5, sw: 0.0, se: 0.0 },
                    alpha(*color, 0.08 + ratio * 0.22));
                painter.line_segment([bar.left_top() + vec2(0.0, 0.5), bar.right_top() + vec2(0.0, 0.5)],
                    Stroke::new(1.0_f32, alpha(*color, 0.55)));
            }
        }
        painter.text(pos2(plot.right() - 1.0, plot.bottom() - 1.0), Align2::RIGHT_BOTTOM,
            "RTA −60 dBFS", ui_font(theme.font_size(scale::LABEL)), alpha(theme.muted, 0.45));
    }

    fn draw_preset_row(&self, painter: &egui::Painter, layout: Layout, pointer: Option<Pos2>) {
        let theme = &self.theme;
        let ui_font = |size| ui_font(theme.font_size(size));
        for (slot, (index, label)) in Self::mode_slots(layout).into_iter().zip(QUICK_MODES) {
            let selected = self.preset_name.as_deref() == Some(self.presets[index].name.as_str());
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
        // The speaker is the mute toggle; the fader itself fills the row.
        let mute = layout.mute;
        let hovered = pointer.is_some_and(|position| mute.contains(position));
        painter.rect_filled(
            mute,
            Rounding::ZERO,
            alpha(theme.foreground, if hovered { 0.08 } else { 0.0 }),
        );
        painter.text(
            mute.center(),
            Align2::CENTER_CENTER,
            if muted { "󰝟" } else { "󰕾" },
            ui_font(theme.font_size(17.0)),
            if muted { theme.urgent } else { theme.foreground },
        );
        let ratio = self.volume.clamp(0.0, 1.0);
        let interacting = matches!(self.drag, Some(Drag::Volume(_)))
            || pointer.is_some_and(|position| track.expand2(vec2(7.0, 10.0)).contains(position));
        let color = if muted { theme.muted } else { theme.foreground };
        if interacting {
            painter.rect_filled(track, Rounding::ZERO, alpha(theme.foreground, 0.10));
            painter.rect_filled(
                Rect::from_min_size(track.min, vec2(track.width() * ratio, track.height())),
                Rounding::ZERO, alpha(color, 0.55));
            painter.rect_filled(
                Rect::from_center_size(
                    pos2(track.left() + track.width() * ratio, track.center().y), vec2(7.0, 17.0)),
                Rounding::ZERO, color);
        } else {
            // Measured audio spectrum in the volume control itself, not an
            // oscillator or an animation inferred from playback status.
            let count = self.frame.bands.len();
            let width = track.width() / count as f32;
            for (index, level) in self.frame.bands.iter().enumerate() {
                let amplitude = ((*level - DISPLAY_FLOOR_DB) / -DISPLAY_FLOOR_DB).clamp(0.0, 1.0);
                let x = track.left() + (index as f32 + 0.5) * width;
                let height = (amplitude * 24.0).max(1.0);
                let filled = (index as f32 + 0.5) / count as f32 <= ratio;
                painter.rect_filled(
                    Rect::from_center_size(pos2(x, track.center().y), vec2((width - 2.0).max(1.0), height)),
                    Rounding::ZERO, alpha(color, if filled { 0.65 } else { 0.18 }));
            }
        }
        painter.text(
            pos2(track.right() + 10.0, row.center().y),
            Align2::LEFT_CENTER,
            volume_text(self.volume),
            ui_font(scale::BODY),
            if muted { theme.muted } else { theme.foreground },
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

        let limiter = limiter_rect(layout);
        let hovered = pointer.is_some_and(|position| limiter.contains(position));
        painter.rect_filled(
            limiter, Rounding::ZERO,
            alpha(theme.foreground, if hovered { 0.08 } else { 0.0 }),
        );
        painter.rect_stroke(
            limiter, Rounding::ZERO,
            Stroke::new(1.0_f32, if self.settings.limiter {
                alpha(theme.accent, 0.55)
            } else {
                alpha(theme.foreground, 0.12)
            }),
        );
        painter.text(
            limiter.center(), Align2::CENTER_CENTER, "LIMIT",
            medium_font(scale::LABEL),
            if self.settings.limiter { theme.accent } else { alpha(theme.muted, 0.85) },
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

    /// Draw one frame of the drop-down.
    pub fn panel(&mut self, ctx: &egui::Context) -> Outcome {
        self.play_hit = None;
        self.play_id = None;
        self.poll_updates();
        self.poll_heart();
        self.poll_artwork(ctx);
        if self.startup_error.is_some() && self.shown_error != self.startup_error {
            self.shown_error = self.startup_error.clone();
            if let Some(error) = &self.startup_error {
                self.notice(error.clone(), 4.0);
            }
        }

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
                        let layout = layout_for(rect);
                        self.input(ctx, layout);
                        self.draw(ui, layout);
                        self.draw_menus(ui, layout);
                    });
            });

        Outcome::None
    }
    fn poll_controller(&mut self) {
        let Some(controller) = &self.controller else { return };
        controller.frame.read(&mut self.frame);
        let Some(state) = controller.snapshot() else { return };
        let previous = self.snapshot.as_ref();
        if previous.is_some_and(|previous| Arc::ptr_eq(previous, &state)) { return; }
        if previous.is_none_or(|previous| previous.generation != state.generation) {
            self.settings = state.settings;
            self.preset_name = state.preset.clone();
            self.preset_snapshot = None;
            self.history.reset(self.settings);
            self.compare = None;
            self.drag = None;
        } else if state.processed >= self.last_edit {
            if self.settings != state.settings {
                self.history.reset(state.settings);
                self.compare = None;
            }
            self.settings = state.settings;
            self.preset_name = state.preset.clone();
        }
        if let Some(notice) = &state.notice
            && previous.and_then(|state| state.notice.as_ref()) != Some(notice)
        {
            self.notice(&notice.1, 4.0);
        }
        self.snapshot = Some(Arc::clone(&state));
        self.last_edit = self.last_edit.max(state.processed);
        self.volume = state.volume;
        self.muted = state.muted;
        self.startup_error.clone_from(&state.error);
    }

    fn poll_transport(&mut self) {
        let Some(controller) = &self.controller else { return };
        let pending = controller.spotify.pending();
        if let Some(update) = controller.spotify.latest() {
            self.apply_transport(update, pending);
        }
    }

    fn apply_transport(&mut self, update: Arc<soloist::Update>, pending: bool) {
        let before_submission = self.transport_submission.as_ref()
            .is_some_and(|before| Arc::ptr_eq(before, &update));
        self.spotify_pending = pending || update.pending || before_submission;
        if !self.spotify_pending { self.transport_submission = None; }
        if self.spotify_update.as_ref().is_none_or(|last| !Arc::ptr_eq(last, &update)) {
            if let Some(error) = &update.error
                && self.spotify_update.as_ref().and_then(|last| last.error.as_ref()) != Some(error)
            {
                self.play_intent = None;
                self.notice(error, 4.0);
            }
            self.spotify.clone_from(&update.state);
            self.spotify_update = Some(update);
        }
        // A second press replaces the intent; dispatch it once the receiver
        // confirms the older command. Intermediate observations do not repaint it.
        self.submit_play_intent();
    }
    pub fn publish_visual(&self, fps: f32) {
        if let Some(controller) = &self.controller {
            controller.visual(fps, self.spectrum_view.label());
        }
    }


    fn poll_updates(&mut self) {
        self.poll_controller();
        self.poll_transport();
        let pending = self.player_result.clone();
        if let Some(slot) = pending
            && let Ok(mut result) = slot.try_lock()
            && let Some(result) = result.take()
        {
            self.player_result = None;
            match result {
                Ok(message) => {
                    self.notice(message, 3.0);
                    if let Some(controller) = &self.controller {
                        controller.spotify.refresh();
                    }
                }
                Err(error) => self.notice(error, 4.0),
            }
        }
    }
    /// Fetch the playing song's cover, decode it off-thread, and swap it in.
    fn poll_artwork(&mut self, ctx: &egui::Context) {
        let artwork = self.spotify.song.as_ref().and_then(|song| song.artwork().map(|value| value.to_string()));
        if self.art_source != artwork {
            self.art_source = artwork.clone();
            self.art_texture = None;
            self.art_result = None;
            if let Some(url) = artwork {
                let (sender, receiver) = std::sync::mpsc::channel();
                self.art_result = Some(receiver);
                std::thread::spawn(move || {
                    let key: String = url.chars()
                        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
                        .collect();
                    let start = key.len().saturating_sub(48);
                    let key = key[start..].to_string();
                    let dir = crate::audio::data_directory().join("artwork");
                    let _ = std::fs::create_dir_all(&dir);
                    let path = dir.join(format!("{key}.img"));
                    if !path.exists() {
                        let partial = dir.join(format!("{key}.part"));
                        let _ = std::process::Command::new("curl")
                            .args(["-sL", "--max-time", "20", "-o"])
                            .arg(&partial)
                            .arg(&url)
                            .output();
                        if partial.exists() {
                            let _ = std::fs::rename(&partial, &path);
                        }
                    }
                    if !path.exists() {
                        eprintln!("oureq artwork: fetch failed for {url}");
                    }
                    let decoded = std::fs::read(&path).ok()
                        .and_then(|bytes| image::ImageReader::new(std::io::Cursor::new(bytes))
                            .with_guessed_format().ok()
                            .and_then(|reader| match reader.decode() {
                                Ok(image) => Some(image),
                                Err(error) => {
                                    eprintln!("oureq artwork: decode error: {error}");
                                    None
                                }
                            }))
                        .map(|img| {
                            let rgba = img.to_rgba8();
                            egui::ColorImage::from_rgba_unmultiplied(
                                [rgba.width() as usize, rgba.height() as usize],
                                rgba.as_raw(),
                            )
                        });
                    let _ = sender.send(decoded);
                });
            }
        }
        if self.art_texture.is_none() {
            if let Some(receiver) = &self.art_result {
                if let Ok(decoded) = receiver.try_recv() {
                    if decoded.is_none() {
                        eprintln!("oureq artwork: cover did not decode");
                    }
                    self.art_texture = decoded
                        .map(|image| ctx.load_texture("cover", image, egui::TextureOptions::LINEAR));
                }
            }
        }
    }
    fn start_heart_action(&mut self, action: &'static str, uri: String) {
        let (sender, result) = std::sync::mpsc::channel();
        self.heart_request = Some(HeartRequest {
            revision: self.heart_revision,
            mutation: action != "saved-status",
            result,
        });
        std::thread::spawn(move || {
            let _ = sender.send(soloist::account_action(action, &uri));
        });
    }

    /// Keep writes ordered across track changes and never paint a stale reply.
    fn poll_heart(&mut self) {
        let uri = self.spotify.song.as_ref().and_then(|song| song.uri());
        let changed = self.heart_uri.as_deref() != uri;
        if changed {
            self.heart_uri = uri.map(str::to_owned);
            self.heart_revision += 1;
            self.heart_saved = None;
            self.heart_connect_needed = false;
        }
        let mut needs_probe = changed;
        if let Some(request) = &self.heart_request {
            let result = match request.result.try_recv() {
                Ok(result) => result,
                Err(std::sync::mpsc::TryRecvError::Empty) => return,
                Err(std::sync::mpsc::TryRecvError::Disconnected) => Err(soloist::AccountError {
                    message: "Could not read Spotify's response. Click the heart to check again.".into(),
                    connect_needed: false,
                    mutation_may_have_applied: request.mutation,
                }),
            };
            let request = self.heart_request.take().unwrap();
            if request.revision != self.heart_revision {
                needs_probe = true;
            } else {
                match result {
                    Ok(saved) => {
                        self.heart_saved = Some(saved);
                        self.heart_connect_needed = false;
                        if request.mutation {
                            self.notice(if saved { "Saved to Spotify Liked Songs" }
                                else { "Removed from Spotify Liked Songs" }, 2.2);
                        }
                    }
                    Err(error) => {
                        self.heart_connect_needed = error.connect_needed;
                        if error.mutation_may_have_applied || error.connect_needed {
                            self.heart_saved = None;
                        }
                        self.notice(error.message, 4.0);
                    }
                }
            }
        }
        if needs_probe && let Some(uri) = self.heart_uri.clone() {
            self.start_heart_action("saved-status", uri);
        }
    }

    pub fn write_state(&self, open: bool) {
        let directory = std::env::var_os("XDG_RUNTIME_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("/tmp"));
        let state = serde_json::json!({
            "open": open,
            "bypass": self.settings.bypass,
            "engine": true,
            "preset": self.preset_name,
            "trim_db": self.settings.trim_db,
            "limiter": self.settings.limiter,
            "limiting_db": self.frame.limiting,
            "level": self.frame.peak_hold,
            "solo": self.settings.solo,
            "clipping": self.frame.clipping,
            "volume": self.volume,
            "muted": self.muted,
            "fps": self.fps.round(),
            "rate": audio::DEFAULT_RATE,
            "channels": audio::DEFAULT_CHANNELS,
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
        "presets" => app.menu = Menu::Presets,        "hover" => {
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
        // Interaction fixtures do not talk to a media player.
        app.spotify_enabled = false;
        (ctx, app)
    }

    #[test]
    fn rotary_gain_is_one_undoable_gesture() {
        let (ctx, mut app) = ready();
        let layout = layout(Rect::from_min_size(Pos2::ZERO, vec2(WIDTH, HEIGHT)));
        let center = layout.knob_center(1);
        let mut time = 1.0;
        frame(&ctx, &mut app, vec![move_to(center.x, center.y)], time);
        time += 0.05;
        frame(&ctx, &mut app, vec![button(center.x, center.y, true)], time);
        for offset in [12.0, 24.0] {
            time += 0.05;
            frame(&ctx, &mut app, vec![move_to(center.x, center.y - offset)], time);
        }
        time += 0.05;
        frame(&ctx, &mut app, vec![button(center.x, center.y - 24.0, false)], time);
        assert!(app.settings.bands[3].gain_db > 0.0);
        app.apply_undo();
        assert_eq!(app.settings.bands[3].gain_db, 0.0);
    }

    #[test]
    fn shift_wheel_on_master_uses_five_percent_steps() {
        let (ctx, mut app) = ready();
        app.volume = 0.5;
        let layout = layout(Rect::from_min_size(Pos2::ZERO, vec2(WIDTH, HEIGHT)));
        let modifiers = egui::Modifiers { shift: true, ..Default::default() };
        frame_with(&ctx, &mut app, vec![
            move_to(layout.volume.center().x, layout.volume.center().y),
            egui::Event::MouseWheel {
                unit: egui::MouseWheelUnit::Point, delta: vec2(0.0, 12.0), modifiers,
            },
        ], 1.0, modifiers);
        assert!((app.volume - 0.55).abs() < 1e-3);
        frame_with(&ctx, &mut app, vec![egui::Event::MouseWheel {
            unit: egui::MouseWheelUnit::Point, delta: vec2(0.0, -12.0), modifiers,
        }], 1.05, modifiers);
        assert!((app.volume - 0.50).abs() < 1e-3);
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
    fn playback_icon_follows_the_latest_press_without_following_stale_events() {
        let (_, mut app) = ready();
        let update = |playing, pending, error| Arc::new(soloist::Update {
            state: soloist::State { logged_in: true, active: true, playing, ..Default::default() },
            pending,
            error,
        });
        app.apply_transport(update(true, false, None), false);
        app.play_hit = Some(Rect::from_min_size(Pos2::ZERO, vec2(48.0, 30.0)));
        assert!(app.press_playback(pos2(12.0, 12.0)));
        assert!(!app.playback_icon(), "pause must paint on press, before any reply");
        for playing in [true, false, true] {
            app.apply_transport(update(playing, true, None), true);
            assert!(!app.playback_icon(), "in-flight states must not flip the glyph");
        }
        assert!(app.press_playback(pos2(12.0, 12.0)));
        assert!(app.playback_icon(), "a rapid second press replaces the requested state");
        app.apply_transport(update(false, false, None), false);
        assert!(app.playback_icon(), "the older pause must not overwrite the new play");
        app.apply_transport(update(false, false, Some("Spotify rejected play".into())), false);
        assert!(!app.playback_icon(), "a rejection restores observed playback");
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
    fn limiter_button_changes_overload_protection_without_changing_the_curve() {
        let (ctx, mut app) = ready();
        let layout = layout(Rect::from_min_size(pos2(0.0, 0.0), vec2(WIDTH, HEIGHT)));
        app.settings = EqSettings::flat();
        app.settings.limiter = true;
        app.volume = 0.31;
        app.muted = true;
        let bands = app.settings.bands;
        let mut time = 1.0;
        for enabled in [true, false, true] {
            if app.settings.limiter != enabled {
                let button = limiter_rect(layout);
                click(&ctx, &mut app, button.center().x, button.center().y, &mut time);
            }
            let mut processor = crate::dsp::EqProcessor::new(app.settings, 2, 48_000.0);
            let mut audio = vec![1.6; 128];
            processor.process_interleaved(&mut audio);
            let peak = audio.iter().copied().fold(0.0f32, f32::max);
            if enabled { assert!(peak <= 1.0 + 1e-6); }
            else { assert!(peak > 1.5); }
            assert_eq!(app.settings.bands, bands);
            assert_eq!(app.settings.trim_db, 0.0);
            assert_eq!(app.volume, 0.31);
            assert!(app.muted);
        }
    }

    #[test]
    fn quick_modes_apply_in_one_click_without_changing_master_gain() {
        let (ctx, mut app) = ready();
        let layout = layout(Rect::from_min_size(pos2(0.0, 0.0), vec2(WIDTH, HEIGHT)));
        app.volume = 0.31;
        app.muted = true;
        let mut time = 1.0;
        for (slot, (index, _)) in OurEq::mode_slots(layout).into_iter().zip(QUICK_MODES) {
            click(&ctx, &mut app, slot.center().x, slot.center().y, &mut time);
            assert_eq!(app.settings.bands, app.presets[index].settings.bands);
            assert_eq!(app.preset_name.as_deref(), Some(app.presets[index].name.as_str()));
            assert_eq!(app.menu, Menu::None);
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
    fn the_wheel_on_the_mixer_moves_the_level_in_one_point_steps() {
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
        assert!((app.volume - 0.51).abs() < 1e-3, "volume {}", app.volume);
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

}
