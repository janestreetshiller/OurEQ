//! A listening console with a directly editable six-band EQ.
//! Playback and a single Level control retain the original EQ workspace.

use crate::audio::{self, Frame};
use crate::dsp::history::History;
use crate::dsp::preset::{Preset, PresetStore, builtin_presets};
use crate::dsp::snap;
use crate::dsp::{
    Analysis, BAND_COUNT, Band, BandKind, DISPLAY_FLOOR_DB, EqSettings, FREQ_MAX, FREQ_MIN,
    GAIN_LIMIT, ISO_THIRD_OCTAVE, LEVEL_MIN_DB, LEVEL_MAX_DB,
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
const SECTION_GAP: f32 = 10.0;
const CONTROL_GAP: f32 = 8.0;
const KNOB_HEIGHT: f32 = 60.0;
const VALUE_HEIGHT: f32 = 18.0;
const BREADCRUMB_HEIGHT: f32 = 24.0;
const QUICK_MODE_HEIGHT: f32 = 22.0;
const GRAPH_GAP: f32 = 6.0;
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
/// `LABEL` is for axis and control captions, `MICRO` for compact buttons and
/// status, `BODY` for values and menu rows, and `CONTROL` for emphasis.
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

/// A uniform Catmull–Rom pass through measured band levels, so the
/// analyzer reads as one continuous spectrum rather than a polyline of thirds.
/// Overshoot is held inside the plot.
fn smooth_trace(points: &[Pos2], steps: usize, plot: Rect) -> Vec<Pos2> {
    if points.len() < 3 { return points.to_vec(); }
    let mut out = Vec::with_capacity((points.len() - 1) * steps + 1);
    for index in 0..points.len() - 1 {
        let p0 = points[index.saturating_sub(1)];
        let p1 = points[index];
        let p2 = points[index + 1];
        let p3 = points[(index + 2).min(points.len() - 1)];
        for step in 0..steps {
            let t = step as f32 / steps as f32;
            let (t2, t3) = (t * t, t * t * t);
            let y = 0.5 * (2.0 * p1.y + (p2.y - p0.y) * t
                + (2.0 * p0.y - 5.0 * p1.y + 4.0 * p2.y - p3.y) * t2
                + (3.0 * p1.y - p0.y - 3.0 * p2.y + p3.y) * t3);
            out.push(pos2(p1.x + (p2.x - p1.x) * t, y.clamp(plot.top(), plot.bottom())));
        }
    }
    out.push(points[points.len() - 1]);
    out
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

fn control_rounding() -> Rounding {
    Rounding::same(3.0)
}

/// Paint a retro-vintage studio keycap with machined vertical shading, specular
/// top bevel, lower shadow lip, and recessed press depth — calibrated for both
/// dark and light Omarchy themes.
fn paint_vintage_cap(
    painter: &egui::Painter,
    theme: &Theme,
    rect: Rect,
    active: bool,
    hovered: bool,
    pressed: bool,
    enabled: bool,
    urgent: bool,
) {
    let light = theme.is_light();
    let r = control_rounding();
    let tint = if urgent { theme.urgent } else { theme.accent };

    // Subtle physical drop-lip beneath raised keycaps (vanishes when depressed).
    if !pressed && enabled {
        let shadow_alpha = if light { 0.13 } else { 0.50 };
        painter.rect_filled(
            rect.translate(vec2(0.0, 1.0)),
            r,
            alpha(Color32::BLACK, shadow_alpha),
        );
    }

    let (top, bottom) = if !enabled {
        if light {
            (mix(theme.background, theme.foreground, 0.03), mix(theme.background, theme.foreground, 0.06))
        } else {
            (mix(theme.background, theme.foreground, 0.045), mix(theme.background, theme.foreground, 0.025))
        }
    } else if pressed {
        if light {
            (mix(theme.background, theme.foreground, 0.12), mix(theme.background, Color32::WHITE, 0.25))
        } else {
            (mix(theme.background, Color32::BLACK, 0.18), mix(theme.background, theme.foreground, 0.08))
        }
    } else if active || urgent {
        if light {
            (mix(theme.background, tint, 0.11), mix(theme.background, tint, 0.22))
        } else {
            (mix(theme.background, tint, 0.24), mix(theme.background, tint, 0.10))
        }
    } else if hovered {
        if light {
            (mix(theme.background, Color32::WHITE, 0.88), mix(theme.background, theme.foreground, 0.045))
        } else {
            (mix(theme.background, theme.foreground, 0.175), mix(theme.background, theme.foreground, 0.085))
        }
    } else if light {
        (mix(theme.background, Color32::WHITE, 0.72), mix(theme.background, theme.foreground, 0.085))
    } else {
        (mix(theme.background, theme.foreground, 0.125), mix(theme.background, theme.foreground, 0.05))
    };

    // Base rounded fill + clipped machined vertical shade inside the cap.
    painter.rect_filled(rect, r, bottom);
    let inner = rect.shrink(1.0);
    if inner.is_positive() {
        gradient(painter, inner, top, bottom);
    }

    // Specular top bevel & lower inner shade give tactile retro hardware depth.
    let bevel_x0 = rect.left() + 2.5;
    let bevel_x1 = rect.right() - 2.5;
    if bevel_x1 > bevel_x0 {
        let top_bevel = if pressed {
            alpha(Color32::BLACK, if light { 0.14 } else { 0.42 })
        } else if light {
            alpha(Color32::WHITE, if enabled { 0.88 } else { 0.45 })
        } else {
            alpha(Color32::WHITE, if enabled { if hovered { 0.19 } else { 0.13 } } else { 0.05 })
        };
        painter.line_segment(
            [pos2(bevel_x0, rect.top() + 1.0), pos2(bevel_x1, rect.top() + 1.0)],
            Stroke::new(1.0_f32, top_bevel),
        );
        if !pressed {
            let bot_bevel = alpha(Color32::BLACK, if light { 0.09 } else { 0.34 });
            painter.line_segment(
                [pos2(bevel_x0, rect.bottom() - 1.0), pos2(bevel_x1, rect.bottom() - 1.0)],
                Stroke::new(1.0_f32, bot_bevel),
            );
        }
    }

    let border_color = if urgent {
        alpha(theme.urgent, if light { 0.72 } else { 0.65 })
    } else if active {
        alpha(theme.accent, if light { 0.65 } else { 0.54 })
    } else if hovered && enabled {
        alpha(theme.foreground, if light { 0.34 } else { 0.28 })
    } else {
        alpha(theme.foreground, if light { 0.22 } else { 0.16 })
    };
    painter.rect_stroke(rect, r, Stroke::new(1.0_f32, border_color));
}

/// Interactive retro-vintage studio button with optional glowing LED status pip.
fn vintage_button(
    ui: &mut egui::Ui,
    theme: &Theme,
    rect: Rect,
    id: egui::Id,
    label: &str,
    font: FontId,
    active: bool,
    enabled: bool,
    led: Option<Color32>,
) -> egui::Response {
    let response = ui.interact(
        rect,
        id,
        if enabled { egui::Sense::click() } else { egui::Sense::hover() },
    );
    let hovered = enabled && response.hovered();
    let pressed = enabled && response.is_pointer_button_down_on();
    let painter = ui.painter();
    paint_vintage_cap(painter, theme, rect, active, hovered, pressed, enabled, false);
    if enabled && response.has_focus() {
        painter.rect_stroke(rect.shrink(1.5), control_rounding(), Stroke::new(1.0, theme.accent));
    }

    let text_color = if !enabled {
        alpha(theme.muted, 0.55)
    } else if active {
        if theme.is_light() { theme.foreground } else { theme.accent }
    } else {
        theme.foreground
    };
    let y_shift = if pressed { 0.5 } else { 0.0 };
    if let Some(led_color) = led {
        let galley = painter.layout_no_wrap(label.to_string(), font, text_color);
        let gap = 6.0;
        let total_w = 6.0 + gap + galley.size().x;
        let start_x = rect.center().x - total_w * 0.5;
        let led_center = pos2(start_x + 3.0, rect.center().y + y_shift);
        if active {
            painter.circle_filled(led_center, 4.6, alpha(led_color, if theme.is_light() { 0.22 } else { 0.28 }));
        }
        painter.circle_filled(led_center, 2.5, led_color);
        painter.circle_stroke(led_center, 2.6, Stroke::new(0.6_f32, alpha(Color32::BLACK, if theme.is_light() { 0.25 } else { 0.5 })));
        painter.galley(
            pos2(start_x + 6.0 + gap, rect.center().y - galley.size().y * 0.5 + y_shift),
            galley,
            text_color,
        );
    } else {
        painter.text(
            pos2(rect.center().x, rect.center().y + y_shift),
            Align2::CENTER_CENTER,
            label,
            font,
            text_color,
        );
    }
    response
}

fn described_button(response: egui::Response, enabled: bool, description: &str) -> egui::Response {
    response.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Button, enabled, description));
    response.on_hover_text(description)
}

fn draw_rotary(painter: &egui::Painter, theme: &Theme, center: Pos2,
    ratio: f32, enabled: bool, hovered: bool, bipolar: bool) {
    let light = theme.is_light();
    let ink = if enabled { theme.accent } else { alpha(theme.muted, 0.45) };
    let direction = |position: f32| {
        let angle = std::f32::consts::PI * (0.75 + position * 1.5);
        vec2(angle.cos(), angle.sin())
    };
    // Engraved scale and a machined retro bezel calibrated for dark & light themes.
    for tick in 0..=8 {
        let vector = direction(tick as f32 / 8.0);
        let major = tick % 4 == 0;
        painter.line_segment([center + vector * 19.0,
            center + vector * if major { 22.0 } else { 20.5 }],
            Stroke::new(if major { 1.0_f32 } else { 0.7_f32 }, alpha(theme.foreground, if light { 0.34 } else { 0.28 })));
    }
    painter.circle_filled(
        center + vec2(0.0, 1.3),
        17.8,
        alpha(Color32::BLACK, if light { 0.16 } else { 0.58 }),
    );
    let skirt = if light {
        mix(theme.background, theme.foreground, 0.16)
    } else {
        mix(theme.background, theme.foreground, 0.14)
    };
    let cap = if light {
        mix(theme.background, Color32::WHITE, 0.65)
    } else {
        mix(theme.background, theme.foreground, 0.065)
    };
    painter.circle_filled(center, 17.0, skirt);
    painter.circle_stroke(center, 17.0, Stroke::new(0.9_f32,
        alpha(theme.foreground, if hovered && enabled { 0.44 } else if light { 0.26 } else { 0.22 })));
    painter.circle_filled(center, 14.6, cap);
    let highlight = (0..=20).map(|index| {
        let angle = std::f32::consts::PI * (1.0 + index as f32 / 20.0);
        center + vec2(angle.cos(), angle.sin()) * 15.1
    }).collect();
    painter.add(Shape::line(
        highlight,
        Stroke::new(0.85_f32, alpha(Color32::WHITE, if light { 0.80 } else { 0.20 })),
    ));
    let origin = if bipolar { 0.5 } else { 0.0 };
    if enabled && (ratio - origin).abs() > 0.001 {
        let arc = (0..=24).map(|index| {
            center + direction(origin + (ratio - origin) * index as f32 / 24.0) * 17.0
        }).collect();
        painter.add(Shape::line(arc, Stroke::new(1.5_f32, alpha(ink, if light { 0.90 } else { 0.80 }))));
    }
    let pointer = direction(ratio);
    painter.line_segment([center + pointer * 5.0, center + pointer * 12.2],
        Stroke::new(2.0_f32, ink));
}

#[derive(Clone, Copy)]
struct Layout {
    card: Rect,
    breadcrumb: Rect,
    graph: Rect,
    plot: Rect,
    quick_modes: Rect,
    controls: Rect,
    music: Rect,
    mixer: Rect,
    footer: Rect,
    level: Rect,
    volume: Rect,
    mute: Rect,
}

struct Breadcrumb {
    root: Rect,
    preset: Rect,
    band: Rect,
    solo: Option<Rect>,
    meters: Rect,
    outputs: Rect,
    toggle: Rect,
    menu: Rect,
}

/// What the player can do right now. Play/pause is the anchor; every other
/// control appears only when it can act. Derived from observed state, never
/// from an in-flight command, so a pending press never reflows or dims the row.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MusicStage {
    /// Spotify is not set up or not running: only setup can act.
    Offline,
    /// Soloist runs with a key but no Spotify app has chosen it yet.
    Pairing,
    /// Linked, but no track is loaded on this receiver: only Play can act.
    Idle,
    /// A track is loaded here (playing or paused): the full transport.
    Track,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct MusicParts {
    stage: MusicStage,
    /// The one control before Spotify plays here: the guided setup.
    setup: bool,
    play: bool,
    skip: bool,
    restart: bool,
    heart: bool,
    queue: bool,
    queue_nav: bool,
    play_selected: bool,
}

#[derive(Clone, Copy)]
struct MusicLayout {
    artwork: Rect,
    queue: [Rect; 2],
    previous: Rect,
    play: Rect,
    next: Rect,
    restart: Rect,
    heart: Rect,
    setup: Rect,
    back: Rect,
    forward: Rect,
    refresh: Rect,
    play_selected: Rect,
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
        pos2(inner.right() - 60.0, inner.bottom() - 21.0),
        vec2(60.0, 21.0),
    );
    let mixer = Rect::from_min_size(
        pos2(inner.left(), inner.bottom() - 46.0),
        vec2(inner.width() - 68.0, 46.0),
    );
    let music = Rect::from_min_size(
        pos2(inner.left(), mixer.top() - 10.0 - 104.0),
        vec2(inner.width(), 104.0),
    );
    let breadcrumb = Rect::from_min_size(inner.min, vec2(inner.width(), BREADCRUMB_HEIGHT));
    let hint = Rect::from_min_size(
        pos2(inner.left(), music.top() - SECTION_GAP - 8.0),
        vec2(inner.width(), 8.0),
    );
    let controls = Rect::from_min_size(
        pos2(inner.left(), hint.top() - CONTROL_GAP - KNOB_HEIGHT - VALUE_HEIGHT),
        vec2(inner.width(), KNOB_HEIGHT + VALUE_HEIGHT),
    );
    // The mode pads share the full row, like the caps across the top.
    let quick_modes = Rect::from_min_size(
        pos2(inner.left(), controls.top() - GRAPH_GAP - QUICK_MODE_HEIGHT),
        vec2(inner.width(), QUICK_MODE_HEIGHT),
    );
    let graph = Rect::from_min_max(
        pos2(inner.left(), breadcrumb.bottom() + GRAPH_GAP),
        pos2(inner.right(), quick_modes.top() - GRAPH_GAP),
    );
    let plot = Rect::from_min_max(
        pos2(graph.left(), graph.top() + 8.0),
        pos2(graph.right() - 3.0, graph.bottom() - 24.0),
    );
    let volume = Rect::from_min_max(
        pos2(mixer.left() + 52.0, mixer.top() + 2.0),
        pos2(mixer.right() - 62.0, mixer.top() + 18.0),
    );
    let level = Rect::from_min_max(
        pos2(mixer.left() + 52.0, footer.center().y - 2.0),
        pos2(mixer.right() - 62.0, footer.center().y + 2.0),
    );
    let mute = Rect::from_center_size(
        pos2(footer.center().x, volume.center().y), vec2(footer.width(), 21.0));
    Layout { card, breadcrumb, graph, plot, quick_modes, controls, music, mixer,
        footer, level, volume, mute }
}

impl Layout {
    fn volume_hit(self) -> Rect {
        self.volume.expand2(vec2(8.0, 7.0))
    }

    fn level_hit(self) -> Rect {
        self.level.expand2(vec2(8.0, 10.0))
    }

    fn music_controls(self) -> MusicLayout {
        let row = self.music;
        let y = row.bottom() - 24.0;
        let control = |x, width| Rect::from_min_size(pos2(x, y), vec2(width, 24.0));
        MusicLayout {
            artwork: Rect::from_min_size(row.min + vec2(0.0, 2.0), vec2(68.0, 68.0)),
            queue: std::array::from_fn(|slot| Rect::from_min_size(
                pos2(row.right() - 144.0 + slot as f32 * 76.0, row.top() + 2.0), vec2(68.0, 68.0))),
            // Transport centred on the row, the clock and heart under the
            // artwork, the queue's own controls under its covers.
            previous: control(row.center().x - 55.0, 30.0),
            play: control(row.center().x - 19.0, 38.0),
            next: control(row.center().x + 25.0, 30.0),
            restart: control(row.left(), 46.0),
            heart: control(row.left() + 52.0, 26.0),
            setup: control(row.center().x - 70.0, 140.0),
            back: control(row.right() - 144.0, 26.0),
            forward: control(row.right() - 114.0, 26.0),
            refresh: control(row.right() - 84.0, 26.0),
            play_selected: control(row.right() - 52.0, 52.0),
        }
    }

    /// One row of caps across the full width with one gap between each: the
    /// OurEQ plate, preset, band, an optional solo release, then the tools.
    /// Caps that carry a name are wider; edges land on whole pixels.
    fn breadcrumb_controls(self, has_solo: bool) -> Breadcrumb {
        let row = self.breadcrumb;
        let gap = 6.0;
        let weights = [1.0, 1.4, 1.4, if has_solo { 0.7 } else { 0.0 }, 1.0, 1.1, 0.85, 1.0];
        let seats = weights.iter().filter(|weight| **weight > 0.0).count() as f32;
        let unit = (row.width() - gap * (seats - 1.0)) / weights.iter().sum::<f32>();
        let mut left = row.left();
        let mut caps = weights.map(|weight| {
            if weight == 0.0 { return None; }
            let right = (left + weight * unit).round().min(row.right());
            let cap = Rect::from_min_max(pos2(left, row.top()), pos2(right, row.bottom()));
            left = right + gap;
            Some(cap)
        });
        // Rounding never leaves the last cap short of the row's edge.
        caps[7] = caps[7].map(|menu| Rect::from_min_max(menu.min, pos2(row.right(), menu.max.y)));
        let cap = |index: usize| caps[index].unwrap_or(Rect::NOTHING);
        Breadcrumb {
            root: cap(0), preset: cap(1), band: cap(2), solo: caps[3],
            meters: cap(4), outputs: cap(5), toggle: cap(6), menu: cap(7),
        }
    }

    fn mode_slots(self) -> [Rect; 4] {
        let row = self.quick_modes;
        let width = (row.width() - 3.0 * CONTROL_GAP) / 4.0;
        std::array::from_fn(|index| Rect::from_min_size(
            pos2(row.left() + index as f32 * (width + CONTROL_GAP), row.top()),
            vec2(width, row.height()),
        ))
    }

    fn parameter(self, index: usize) -> Rect {
        // Stable parameter IDs: reverb 0..3, EQ 3..6. Visually, tone comes first.
        let group = if index < 3 { 1 } else { 0 };
        let group_width = (self.controls.width() - SECTION_GAP) / 2.0;
        let width = (group_width - 2.0 * CONTROL_GAP) / 3.0;
        Rect::from_min_size(
            self.controls.min + vec2(group as f32 * (group_width + SECTION_GAP)
                + (index % 3) as f32 * (width + CONTROL_GAP), 0.0),
            vec2(width, self.controls.height()),
        )
    }

    fn knob_center(self, index: usize) -> Pos2 {
        pos2(self.parameter(index).center().x, self.controls.top() + 33.0)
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

fn limiter_rect(layout: Layout) -> Rect {
    layout.footer
}

fn trim_text(db: f32) -> String {
    if db.abs() < 0.05 {
        "0 dB".to_string()
    } else {
        format!("{db:+.1} dB")
    }
}

fn level_text(db: f32) -> String {
    if db <= LEVEL_MIN_DB { "Silence".into() } else { format!("{db:.1} dB") }
}

/// A track position as a player prints it: 3:07, or 1:02:45 past an hour.
fn clock_text(ms: u64) -> String {
    let seconds = ms / 1000;
    if seconds >= 3600 {
        format!("{}:{:02}:{:02}", seconds / 3600, seconds / 60 % 60, seconds % 60)
    } else {
        format!("{}:{:02}", seconds / 60, seconds % 60)
    }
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
        format!("{}  {} dB/oct  {}", frequency_label(band.freq), band.slope_db_oct, q_text(band))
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
    ManagePresets,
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
    OpenOuros,
    OpenMiniMeters,
    Player,
    Transport(usize),
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Menu {
    None,
    Presets,
    PresetActions,
    More,
    Outputs,
    Player,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PresetGroup {
    Tone,
    Listening,
    Saved,
}

impl PresetGroup {
    const ALL: [Self; 3] = [Self::Tone, Self::Listening, Self::Saved];

    fn label(self) -> &'static str {
        match self {
            Self::Tone => "Tone shaping",
            Self::Listening => "Listening",
            Self::Saved => "My presets",
        }
    }
}

fn same_sound(left: &EqSettings, right: &EqSettings) -> bool {
    left.bands == right.bands && left.reverb == right.reverb && left.solo == right.solo
}

/// Cache static filter responses, not the live analyzer. Reverb, transport,
/// bypass and meter updates must not rebuild hundreds of biquad responses.
struct ResponseCache {
    key: Option<([Band; BAND_COUNT], Option<usize>, f32)>,
    sections: [[crate::dsp::biquad::Biquad; crate::dsp::eq::SECTIONS_PER_BAND]; BAND_COUNT],
    curve: [f32; CURVE_POINTS],
}

impl Default for ResponseCache {
    fn default() -> Self {
        Self {
            key: None,
            sections: [[crate::dsp::biquad::Biquad::IDENTITY; crate::dsp::eq::SECTIONS_PER_BAND]; BAND_COUNT],
            curve: [0.0; CURVE_POINTS],
        }
    }
}

impl ResponseCache {
    fn magnitude_db(&self, freq: f32, rate: f32) -> f32 {
        self.sections.iter().flatten().filter(|section| !section.is_identity())
            .map(|section| section.magnitude_db(freq, rate)).sum::<f32>()
    }

    fn update(&mut self, settings: &EqSettings, rate: f32) {
        let key = (settings.bands, settings.solo, rate);
        if self.key != Some(key) {
            self.sections = std::array::from_fn(|index| {
                if settings.solo.is_none_or(|solo| solo == index) {
                    settings.bands[index].sections(rate)
                } else {
                    [crate::dsp::biquad::Biquad::IDENTITY; crate::dsp::eq::SECTIONS_PER_BAND]
                }
            });
            self.curve = std::array::from_fn(|index| {
                let ratio = index as f32 / (CURVE_POINTS - 1) as f32;
                let freq = FREQ_MIN * (ratio * (FREQ_MAX / FREQ_MIN).ln()).exp();
                self.magnitude_db(freq, rate)
            });
            self.key = Some(key);
        }
    }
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
}

#[derive(Clone, Copy, PartialEq)]
enum Drag {
    Move { index: usize, start: Pos2, band: Band },
    Q { index: usize, start_x: f32, band: Band },
    /// Grab-relative master attenuation, independent of texture history.
    Level { start_x: f32, db: f32 },
    Volume { start_x: f32, start_level: f32, fine: bool },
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
    builtin_count: usize,
    preset_group: PresetGroup,
    response: ResponseCache,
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
    queue_selection: Option<String>,
    queue_offset: usize,
    /// The track whose upcoming queue was last requested automatically.
    queue_loaded_for: Option<String>,
    /// The name Spotify lists for this computer, read when the panel opens.
    spotify_device: String,
    artwork: std::collections::VecDeque<(String, Option<egui::TextureHandle>)>,
    art_request: Option<(String, std::sync::mpsc::Receiver<Option<egui::ColorImage>>)>,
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
        let builtin_count = presets.len();
        presets.extend(store.list());
        Self {
            controller,
            settings,
            frame: Frame::default(),
            presets,
            builtin_count,
            preset_group: PresetGroup::Tone,
            response: ResponseCache::default(),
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
            queue_selection: None,
            queue_offset: 0,
            queue_loaded_for: None,
            spotify_device: String::new(),
            artwork: std::collections::VecDeque::new(),
            art_request: None,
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

    pub fn apply_style(&self, ctx: &egui::Context) {
        let theme = &self.theme;
        let light = theme.is_light();
        let mut style = (*ctx.style()).clone();
        style.visuals = if light {
            egui::Visuals::light()
        } else {
            egui::Visuals::dark()
        };
        style.visuals.panel_fill = Color32::TRANSPARENT;
        style.visuals.window_fill = theme.background;
        style.visuals.extreme_bg_color = if light {
            mix(theme.background, theme.foreground, 0.07)
        } else {
            mix(theme.background, Color32::BLACK, 0.28)
        };
        style.visuals.override_text_color = Some(theme.foreground);
        style.visuals.hyperlink_color = theme.accent;
        style.visuals.selection.bg_fill = alpha(theme.accent, if light { 0.22 } else { 0.28 });
        style.visuals.selection.stroke = Stroke::new(1.0_f32, theme.foreground);
        // Recessed inlaid readout wells for DragValues so they contrast cleanly
        // with raised retro-vintage hardware buttons.
        for (widget, bg_color, border) in [
            (
                &mut style.visuals.widgets.noninteractive,
                if light { mix(theme.background, theme.foreground, 0.04) } else { mix(theme.background, Color32::BLACK, 0.22) },
                if light { 0.14 } else { 0.09 },
            ),
            (
                &mut style.visuals.widgets.inactive,
                if light { mix(theme.background, theme.foreground, 0.065) } else { mix(theme.background, Color32::BLACK, 0.28) },
                if light { 0.19 } else { 0.12 },
            ),
            (
                &mut style.visuals.widgets.hovered,
                if light { mix(theme.background, theme.foreground, 0.10) } else { mix(theme.background, theme.foreground, 0.10) },
                if light { 0.30 } else { 0.22 },
            ),
            (
                &mut style.visuals.widgets.active,
                if light { mix(theme.background, theme.accent, 0.12) } else { mix(theme.background, theme.foreground, 0.15) },
                if light { 0.36 } else { 0.28 },
            ),
            (
                &mut style.visuals.widgets.open,
                if light { mix(theme.background, theme.foreground, 0.10) } else { mix(theme.background, theme.foreground, 0.12) },
                if light { 0.30 } else { 0.22 },
            ),
        ] {
            widget.bg_fill = bg_color;
            widget.weak_bg_fill = bg_color;
            widget.bg_stroke = Stroke::new(1.0_f32, alpha(theme.foreground, border));
            widget.fg_stroke = Stroke::new(1.0_f32, theme.foreground);
            widget.rounding = control_rounding();
        }
        style.spacing.item_spacing = vec2(6.0, 6.0);
        style.spacing.button_padding = vec2(6.0, 2.0);
        ctx.set_style(style);
        ctx.tessellation_options_mut(|options| {
            options.feathering = true;
            options.feathering_size_in_pixels = 1.0;
            options.prerasterized_discs = false;
            options.round_text_to_pixels = true;
        });
    }

    pub fn opened(&mut self) {
        self.play_hit = None;
        self.theme = Theme::load();
        self.dismiss_menu();
        self.spotify_device = soloist::device();
        self.drag = None;
        self.show_help = false;
        if let Some(controller) = &self.controller {
            controller.spotify.refresh();
            controller.spotify.refresh_queue();
        }
        if self.heart_request.is_none() && let Some(uri) = self.heart_uri.clone() {
            self.start_heart_action("saved-status", uri);
        }
    }

    fn set_level(&mut self, db: f32) {
        self.settings.level_db = db.clamp(LEVEL_MIN_DB, LEVEL_MAX_DB);
        if let Some(sequence) = self.send(Action::LevelDb(self.settings.level_db)) {
            self.last_edit = sequence;
        }
    }

    /// The physical output owns both level and mute. Moving the fader must not
    /// clear a mute the owner deliberately left in place.
    fn set_volume(&mut self, level: f32) {
        let percent = (level.clamp(0.0, 1.0) * 100.0).round() as u8;
        let level = f32::from(percent) / 100.0;
        if (self.volume - level).abs() < f32::EPSILON { return; }
        if self.controller.is_none() {
            self.volume = level;
        } else if let Some(sequence) = self.send(Action::Volume(percent)) {
            self.last_volume = sequence;
            self.volume = level;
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


    fn toggle_mute(&mut self) {
        if self.controller.is_none() {
            self.muted = !self.muted;
        } else if let Some(sequence) = self.send(Action::MuteToggle) {
            self.last_volume = sequence;
            self.muted = !self.muted;
        }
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

    fn music_stage(&self) -> MusicStage {
        if !self.spotify.linked() {
            if self.spotify.running { MusicStage::Pairing } else { MusicStage::Offline }
        } else if self.spotify.active && self.spotify.track.is_some() {
            MusicStage::Track
        } else {
            MusicStage::Idle
        }
    }

    fn music_parts(&self) -> MusicParts {
        let stage = self.music_stage();
        let track = stage == MusicStage::Track;
        let online = matches!(stage, MusicStage::Idle | MusicStage::Track);
        MusicParts {
            stage,
            setup: !online,
            play: online,
            skip: track,
            restart: track,
            heart: track && self.heart_saved.is_some(),
            queue: online,
            queue_nav: online && self.spotify.queue.len() > 2,
            play_selected: online && self.selected_queue_uri().is_some(),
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
        #[cfg(not(test))]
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
        settings.level_db = self.settings.level_db;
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
        if let Some(mut settings) = self.history.undo() {
            settings.level_db = self.settings.level_db;
            self.settings = settings;
            let generation = self.snapshot.as_ref().map(|state| state.generation).unwrap_or(0);
            let edit = crate::controller::Edit {
                settings: self.settings,
                preset: self.preset_name.clone(),
                save: crate::controller::Save::Profile,
                generation,
                set_bypass: false,
            };
            if let Some(sequence) = self.send(Action::Edit(edit)) {
                self.last_edit = sequence;
            }
        }
    }


    fn apply_redo(&mut self) {
        if let Some(mut settings) = self.history.redo() {
            settings.level_db = self.settings.level_db;
            self.settings = settings;
            let generation = self.snapshot.as_ref().map(|state| state.generation).unwrap_or(0);
            let edit = crate::controller::Edit {
                settings: self.settings,
                preset: self.preset_name.clone(),
                save: crate::controller::Save::Profile,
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
        self.presets.iter().skip(self.builtin_count).any(|preset| preset.name == name)
    }

    fn toggle_compare(&mut self) {
        match self.compare.take() {
            Some(mut previous) => {
                previous.level_db = self.settings.level_db;
                self.settings = previous;
                self.notice("A — your shape", 1.2);
            }
            None => {
                let current = self.settings;
                self.compare = Some(current);
                let mut flat = current;
                let neutral = EqSettings::flat();
                flat.bands = neutral.bands;
                flat.reverb = neutral.reverb;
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
        flat.level_db = self.settings.level_db;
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
            Choice::ManagePresets => {
                self.menu = Menu::PresetActions;
                self.menu_fresh = true;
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
                self.menu = Menu::PresetActions;
                self.focus_text = true;
            }
            Choice::Rename => {
                self.text = self.preset_name.clone().unwrap_or_default();
                self.text_entry = TextEntry::Rename;
                self.menu = Menu::PresetActions;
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
                self.menu = Menu::PresetActions;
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
            Choice::OpenOuros => {
                self.menu = Menu::None;
                self.open_ouros_music();
            }
            Choice::OpenMiniMeters => {
                self.menu = Menu::None;
                self.open_minimeters();
            }
            Choice::Player => {
                self.menu = Menu::Player;
                self.menu_fresh = true;
            }
            Choice::Transport(index) => self.request_transport(index),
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
                        let level = self.settings.level_db;
                        self.settings = preset.settings;
                        self.settings.level_db = level;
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
            TextEntry::None => {}
        }
    }

    // ------------------------------------------------------------------ input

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

        if double && let Some(position) = pointer {
            if let Some(index) = self.hovered {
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
            if layout.level_hit().contains(position) {
                self.set_level(0.0);
                self.drag = None;
                self.notice("Trim reset (0.0 dB)", 1.2);
                self.keys(ctx);
                return;
            }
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
        let volume_hovered = pointer.is_some_and(|p| layout.volume_hit().contains(p));
        let volume_step = if fine { 0.01 } else { 0.05 };
        if volume_hovered && scroll.abs() > 0.1 {
            self.set_volume(self.volume + scroll.signum() * volume_step);
            ctx.input_mut(|input| input.smooth_scroll_delta = egui::Vec2::ZERO);
        } else if scroll.abs() > 0.1
            && pointer.is_some_and(|p| layout.level.expand2(vec2(6.0, 10.0)).contains(p))
        {
            let step = if fine { 0.1 } else if ctx.input(|i| i.modifiers.shift) { 3.0 } else { 0.5 };
            self.set_level(self.settings.level_db + scroll.signum() * step);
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
        if let Some(Drag::Level { start_x, db }) = self.drag
            && let Some(position) = pointer
            && ctx.input(|input| input.pointer.primary_down())
        {
            let travel = (position.x - start_x) / layout.level.width();
            self.set_level(db + travel * (LEVEL_MAX_DB - LEVEL_MIN_DB) * if fine { 0.1 } else { 1.0 });
        }
        if let Some(Drag::Volume { start_x, start_level, fine }) = self.drag
            && let Some(position) = pointer
            && ctx.input(|input| input.pointer.primary_down()
                || input.pointer.button_released(egui::PointerButton::Primary))
        {
            let next = if fine {
                start_level + (position.x - start_x) / layout.volume.width() * 0.1
            } else {
                (position.x - layout.volume.left()) / layout.volume.width()
            };
            self.set_volume(next);
        }

        if pressed
            && let Some(position) = pointer
        {
            // Faders start taking the pointer on press, not on release: a drag
            // that began on release would end in the same frame. The grab
            // offset means a press away from the cap does not change the value;
            // only moving the pointer does.
            if volume_hovered {
                self.drag = Some(Drag::Volume { start_x: position.x, start_level: self.volume, fine });
                if !fine {
                    self.set_volume((position.x - layout.volume.left()) / layout.volume.width());
                }
            } else if layout.level.expand2(vec2(8.0, 10.0)).contains(position) {
                self.drag = Some(Drag::Level { start_x: position.x, db: self.settings.level_db });
            }
        }


        if ctx.input(|input| input.pointer.any_released()) {
            match self.drag.take() {
                Some(Drag::Level { .. } | Drag::Volume { .. }) => {}
                Some(_) => self.commit(false),
                None => {}
            }
        }

        if clicked && pointer.is_some_and(|position| limiter_rect(layout).contains(position)) {
            self.perform(Choice::ToggleLimiter);
        }

        if volume_hovered && !ctx.wants_keyboard_input() {
            let level = ctx.input(|input| {
                if input.key_pressed(egui::Key::Home) { return Some(0.0); }
                if input.key_pressed(egui::Key::End) { return Some(1.0); }
                let up = input.key_pressed(egui::Key::ArrowUp) || input.key_pressed(egui::Key::ArrowRight);
                let down = input.key_pressed(egui::Key::ArrowDown) || input.key_pressed(egui::Key::ArrowLeft);
                let direction = i32::from(up) - i32::from(down);
                (direction != 0).then_some(self.volume + direction as f32 * volume_step)
            });
            if let Some(level) = level {
                self.set_volume(level);
                return;
            }
        }
        if !ctx.wants_keyboard_input()
            && pointer.is_some_and(|position| layout.level.expand2(vec2(7.0, 10.0)).contains(position)) {
            let direction = ctx.input(|input| {
                i32::from(input.key_pressed(egui::Key::ArrowUp) || input.key_pressed(egui::Key::ArrowRight))
                    - i32::from(input.key_pressed(egui::Key::ArrowDown) || input.key_pressed(egui::Key::ArrowLeft))
            });
            if direction != 0 {
                let step = if fine { 0.1 } else { 0.5 };
                self.set_level(self.settings.level_db + direction as f32 * step);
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
            help = input.key_pressed(egui::Key::Questionmark);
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
        if self.show_help { return; }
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
            } else {
                if up { band.slope_db_oct = (band.slope_db_oct + 12).min(48); }
                if down { band.slope_db_oct = band.slope_db_oct.saturating_sub(12).max(12); }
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

    fn dismiss_menu(&mut self) {
        self.menu = Menu::None;
        self.text_entry = TextEntry::None;
    }

    /// Spotify leaves the key to each person, so setup asks for it in a small
    /// floating terminal: plain prompts, the key typed without echo, and every
    /// step visible. The player here picks the result up when Soloist starts.
    fn launch_spotify_setup(&mut self) {
        let launched = std::env::current_exe().and_then(|engine| {
            let mut command = std::process::Command::new("uwsm-app");
            command.args(["--", "foot", "--app-id=org.omarchy.terminal", "--title=Spotify setup",
                "--window-size-chars=76x24", "--"]).arg(engine).arg("--setup-spotify");
            command.spawn()
        });
        match launched {
            Ok(mut child) => {
                std::thread::spawn(move || { let _ = child.wait(); });
            }
            Err(error) => self.notice(format!("Could not open the setup terminal: {error}"), 4.0),
        }
    }

    fn open_ouros_music(&mut self) {
        match soloist::ouros_audio().and_then(|mut command| command.arg("music").spawn()) {
            Ok(mut child) => {
                std::thread::spawn(move || { let _ = child.wait(); });
            }
            Err(error) => self.notice(format!("Could not open Ouros Music: {error}"), 4.0),
        }
    }

    fn open_minimeters(&mut self) {
        let home = std::env::var_os("HOME").map(std::path::PathBuf::from);
        let appimage = home.as_ref().map(|h| h.join(".local/opt/MiniMeters.AppImage"));
        let already_running = std::process::Command::new("pgrep")
            .args(["-f", "MiniMeters"])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|s| s.success());
        if already_running {
            let _ = std::process::Command::new("hyprctl")
                .args(["dispatch", "focuswindow", "class:^(?i)minimeters"])
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .map(|mut c| std::thread::spawn(move || { let _ = c.wait(); }));
            return;
        }
        let spawned = if let Some(path) = appimage.filter(|p| p.is_file()) {
            std::process::Command::new(path).spawn()
        } else {
            std::process::Command::new("gtk-launch").arg("minimeters").spawn()
        };
        match spawned {
            Ok(mut child) => {
                std::thread::spawn(move || { let _ = child.wait(); });
            }
            Err(error) => self.notice(format!("Could not open MiniMeters: {error}"), 4.0),
        }
    }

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
        let saved = self.preset_name.as_ref().is_some_and(|name| self.saved_preset(name));
        let mut rows = Vec::new();
        match self.menu {
            Menu::Presets => {
                for (index, preset) in self.presets.iter().enumerate() {
                    let group = if index >= self.builtin_count { PresetGroup::Saved }
                        else if index < 3 { PresetGroup::Tone } else { PresetGroup::Listening };
                    if group != self.preset_group { continue; }
                    let description = match index {
                        _ if group == PresetGroup::Saved => "Your saved sound",
                        0 => "Neutral reference · no coloration",
                        1 => "Weight and warmth in the low end",
                        2 => "Clarity and presence for voices",
                        3 => "Fuller lows · open, detailed highs",
                        4 => "Bass and air for quieter listening",
                        _ => "Softer presence · less top-end bite",
                    };
                    rows.push(row(Choice::ApplyPreset(index), &preset.name, Some(description),
                        self.preset_name.as_deref() == Some(preset.name.as_str())
                            && same_sound(&self.settings, &preset.settings), true));
                }
            }
            Menu::PresetActions => {
                rows.push(row(Choice::SaveAs, "Save sound as…", None, false, true));
                rows.push(row(Choice::Rename, "Rename saved preset…", None, false, saved));
                rows.push(row(Choice::Delete, "Delete saved preset", None, false, saved));
                rows.push(row(Choice::Import, "Import preset…", None, false, true));
                rows.push(row(Choice::Export, "Export saved preset", None, false, saved));
            }
            Menu::More => {
                for kind in BandKind::ALL {
                    rows.push(row(Choice::SetKind(kind), kind.label(), None,
                        self.settings.bands[self.selected].kind == kind, true));
                }
                rows.push(row(Choice::ToggleSolo(self.selected), "Audition selected band", Some("S"),
                    self.settings.solo == Some(self.selected), true));
                rows.push(row(Choice::Compare, "Compare with flat", Some("A"), self.compare.is_some(), true));
                rows.push(row(Choice::Analyze(Analysis::Post), "Spectrum: After Master", None,
                    self.settings.analyze == Analysis::Post, true));
                rows.push(row(Choice::Analyze(Analysis::Pre), "Spectrum: Before Master", None,
                    self.settings.analyze == Analysis::Pre, true));
                rows.push(row(Choice::ResetShape, "Reset equalizer", Some("R"), false, true));
                rows.push(row(Choice::OpenMiniMeters, "Open MiniMeters", None, false, true));
                rows.push(row(Choice::OpenOuros, "Open in Ouros", None, false, true));
                rows.push(row(Choice::Help, "Keyboard help", Some("?"), false, true));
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
        if self.menu == Menu::Presets { return 330.0; }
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
            Menu::Presets => (
                layout.breadcrumb_controls(self.settings.solo.is_some()).preset.left(),
                layout.breadcrumb.bottom() + GRAPH_GAP,
            ),
            Menu::None => (layout.card.left(), layout.card.top()),
            _ => (layout.breadcrumb.right() - MENU_WIDTH, layout.breadcrumb.bottom() + GRAPH_GAP),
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
        if self.menu == Menu::Presets {
            self.draw_preset_browser(ui, layout);
            return;
        }
        let painter = ui.painter().clone();
        let pointer = ui.ctx().input(|input| input.pointer.hover_pos());
        let clicked = ui.ctx().input(|input| input.pointer.primary_clicked());
        let rect = self.menu_rect(layout);
        let theme = self.theme.clone();
        let ui_font = |size| ui_font(theme.font_size(size));
        let rounding = control_rounding();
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
            self.dismiss_menu();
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

    fn preset_tab(rect: Rect, index: usize) -> Rect {
        let width = (rect.width() - 24.0 - 2.0 * CONTROL_GAP) / 3.0;
        Rect::from_min_size(rect.min + vec2(12.0 + index as f32 * (width + CONTROL_GAP), 12.0),
            vec2(width, 28.0))
    }

    fn draw_preset_browser(&mut self, ui: &mut egui::Ui, layout: Layout) {
        let rect = self.menu_rect(layout);
        let theme = self.theme.clone();
        let painter = ui.painter().clone();
        let pointer = ui.ctx().input(|input| input.pointer.hover_pos());
        let clicked = ui.ctx().input(|input| input.pointer.primary_clicked());
        let accept_click = !std::mem::take(&mut self.menu_fresh);
        painter.rect_filled(rect.translate(vec2(0.0, 4.0)), control_rounding(),
            Color32::from_rgba_premultiplied(0, 0, 0, 80));
        painter.rect_filled(rect, control_rounding(), mix(theme.background, theme.foreground, 0.05));
        painter.rect_stroke(rect, control_rounding(),
            Stroke::new(1.0_f32, alpha(theme.foreground, 0.12)));
        for (index, group) in PresetGroup::ALL.into_iter().enumerate() {
            let tab = Self::preset_tab(rect, index);
            let selected = group == self.preset_group;
            if ui.put(tab, egui::Button::new(group.label())
                .fill(alpha(if selected { theme.accent } else { theme.foreground },
                    if selected { 0.15 } else { 0.035 }))).clicked() && accept_click {
                self.preset_group = group;
            }
        }
        let body = Rect::from_min_max(rect.min + vec2(12.0, 52.0),
            rect.right_bottom() - vec2(12.0, 54.0));
        let rows = self.menu_rows();
        self.menu_rows_drawn.clear();
        let mut pending = None;
        ui.allocate_new_ui(egui::UiBuilder::new().max_rect(body), |ui| {
            egui::ScrollArea::vertical().id_salt(("preset_library", self.preset_group as u8))
                .auto_shrink([false, false]).drag_to_scroll(false)
                .max_height(body.height()).show(ui, |ui| {
                    if rows.is_empty() {
                        ui.add_space(24.0);
                        ui.label(egui::RichText::new("Your sounds belong here.").color(theme.foreground));
                        ui.label(egui::RichText::new("Shape a sound, then choose Save as…").color(theme.muted));
                    }
                    for row in rows {
                        let (slot, _) = ui.allocate_exact_size(vec2(ui.available_width(), 48.0), egui::Sense::hover());
                        let visible = slot.intersect(ui.clip_rect()).intersect(body);
                        if !visible.is_positive() { continue; }
                        self.menu_rows_drawn.push((visible, row.label.clone()));
                        let hovered = pointer.is_some_and(|point| visible.contains(point));
                        ui.painter().rect_filled(slot, control_rounding(),
                            alpha(if row.checked { theme.accent } else { theme.foreground },
                                if row.checked { 0.10 } else if hovered { 0.07 } else { 0.0 }));
                        ui.painter().text(slot.min + vec2(10.0, 14.0), Align2::LEFT_CENTER,
                            truncate(ui.painter(), &row.label, medium_font(theme.font_size(scale::BODY)), slot.width() - 36.0),
                            medium_font(theme.font_size(scale::BODY)),
                            if row.checked { theme.accent } else { theme.foreground });
                        if let Some(meta) = &row.meta {
                            ui.painter().text(slot.min + vec2(10.0, 33.0), Align2::LEFT_CENTER,
                                truncate(ui.painter(), meta, ui_font(theme.font_size(scale::MICRO)), slot.width() - 20.0),
                                ui_font(theme.font_size(scale::MICRO)), theme.muted);
                        }
                        if row.checked {
                            ui.painter().circle_filled(pos2(slot.right() - 12.0, slot.top() + 14.0), 2.2, theme.accent);
                        }
                        if hovered && clicked && accept_click { pending = row.choice; }
                    }
                });
        });
        let footer = Rect::from_min_size(rect.left_bottom() + vec2(12.0, -40.0),
            vec2((rect.width() - 32.0) / 2.0, 28.0));
        if ui.put(footer, egui::Button::new("Save as…")).clicked() && accept_click {
            pending = Some(Choice::SaveAs);
        }
        if ui.put(footer.translate(vec2(footer.width() + CONTROL_GAP, 0.0)),
            egui::Button::new("Manage presets…")).clicked() && accept_click {
            pending = Some(Choice::ManagePresets);
        }
        if clicked && accept_click && pointer.is_some_and(|point| !rect.contains(point)) {
            self.menu = Menu::None;
        } else if let Some(choice) = pending {
            self.perform(choice);
        }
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

        self.draw_quick_modes(ui, layout);
        self.draw_breadcrumb(ui, layout);
        self.draw_band_controls(ui, layout);
        self.draw_graph(&painter, layout, pointer);
        self.draw_music(ui, &painter, layout, pointer);
        self.draw_mixer(ui, layout, pointer);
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

    fn draw_breadcrumb(&mut self, ui: &mut egui::Ui, layout: Layout) {
        let theme = self.theme.clone();
        let controls = layout.breadcrumb_controls(self.settings.solo.is_some());
        let can_edit = self.menu == Menu::None && !self.show_help;
        let btn_font = ui_font(theme.font_size(scale::MICRO));
        // The name sits on a cap like the controls beside it, but it is a plate:
        // it never lights, presses or takes a click.
        paint_vintage_cap(ui.painter(), &theme, controls.root, false, false, false, true, false);
        ui.painter().text(controls.root.center(), Align2::CENTER_CENTER, "OurEQ",
            strong_font(theme.font_size(scale::MICRO)), theme.foreground);

        let preset_name = self.preset_name.as_deref().unwrap_or("Custom");
        let modified = self.preset_name.is_some() && self.presets.iter()
            .find(|preset| preset.name == preset_name)
            .is_some_and(|preset| !same_sound(&self.settings, &preset.settings));
        let suffix = if modified { " * ▾" } else { " ▾" };
        let preset_text = truncate(ui.painter(), preset_name, btn_font.clone(),
            controls.preset.width() - if modified { 28.0 } else { 20.0 });
        let browsing = self.menu == Menu::Presets;
        let preset_enabled = !self.show_help && (can_edit || browsing);
        let preset_help = format!("Preset: {preset_name}{}. Open the preset library.",
            if modified { " (modified)" } else { "" });
        if described_button(
            vintage_button(ui, &theme, controls.preset, ui.id().with("preset-picker"),
                &format!("{preset_text}{suffix}"), btn_font.clone(), browsing, preset_enabled, None),
            preset_enabled, &preset_help,
        ).clicked() {
            self.menu = if browsing { Menu::None } else { Menu::Presets };
            self.menu_fresh = true;
        }

        let selector_label = format!("B{} · {}", self.selected + 1,
            self.settings.bands[self.selected].kind.label());
        let selector_text = truncate(ui.painter(), &selector_label,
            btn_font.clone(), controls.band.width() - 12.0);
        if described_button(
            vintage_button(ui, &theme, controls.band, ui.id().with("band-selector"),
                &selector_text, btn_font.clone(), false, can_edit, None),
            can_edit, &format!("{selector_label}. Click or press Tab to cycle EQ bands."),
        ).clicked() && can_edit {
            self.selected = (self.selected + 1) % BAND_COUNT;
        }
        if let (Some(solo), Some(rect)) = (self.settings.solo, controls.solo) {
            if described_button(
                vintage_button(ui, &theme, rect, ui.id().with("solo-release"),
                    &format!("S{} ×", solo + 1), btn_font.clone(), true, can_edit, None),
                can_edit, &format!("Solo: Band {}. Release solo; keep the selected band.", solo + 1),
            ).clicked() && can_edit {
                self.settings.solo = None;
                self.commit(false);
            }
        }

        if vintage_button(ui, &theme, controls.meters, ui.id().with("hdr-meters"), "Meters", btn_font.clone(), false, can_edit, None)
            .on_hover_text("Launch or focus MiniMeters")
            .clicked() && can_edit {
            self.open_minimeters();
        }
        let eq_active = !self.settings.bypass;
        let eq_led = if eq_active { theme.accent } else { alpha(theme.muted, 0.45) };
        if vintage_button(ui, &theme, controls.toggle, ui.id().with("hdr-eq"), "EQ", btn_font.clone(), eq_active, can_edit, Some(eq_led))
            .on_hover_text(if eq_active { "Bypass EQ (B)" } else { "Enable EQ (B)" })
            .clicked() && can_edit {
            self.toggle_bypass();
        }
        let label = self.snapshot.as_ref().map_or("No output", |state| state.device_label.as_str());
        if vintage_button(ui, &theme, controls.outputs, ui.id().with("hdr-outputs"), "Output ▾", btn_font.clone(), self.menu == Menu::Outputs, !self.show_help, None)
            .on_hover_text(label).clicked() && !self.show_help {
            self.menu = if self.menu == Menu::Outputs { Menu::None } else { Menu::Outputs };
            self.text_entry = TextEntry::None;
            self.menu_fresh = true;
        }
        if vintage_button(ui, &theme, controls.menu, ui.id().with("hdr-menu"), "Menu", btn_font, self.menu == Menu::More, !self.show_help, None)
            .clicked() && !self.show_help {
            self.menu = if self.menu == Menu::More { Menu::None } else { Menu::More };
            self.text_entry = TextEntry::None;
            self.menu_fresh = true;
        }
    }

    fn draw_band_controls(&mut self, ui: &mut egui::Ui, layout: Layout) {
        let theme = self.theme.clone();
        let enabled = self.menu == Menu::None && !self.show_help;
        let divider_x = layout.controls.center().x;
        ui.painter().line_segment(
            [pos2(divider_x, layout.controls.top()), pos2(divider_x, layout.controls.bottom())],
            Stroke::new(1.0_f32, alpha(theme.foreground, 0.08)));
        let mut band = self.settings.bands[self.selected];
        let before = band;
        let pass = !before.kind.uses_gain();
        let mut slope = f32::from(band.slope_db_oct);
        let mut reverb = self.settings.reverb;
        let before_reverb = reverb;
        let fine = ui.input(|input| input.modifiers.alt);
        let mut continuous = false;
        let mut finished = false;
        let mut hover_hint = None;
        for index in 0..6 {
            let column = layout.parameter(index);
            let center = layout.knob_center(index);
            let rect = Rect::from_center_size(center, vec2(38.0, 38.0));
            let (name, value, low, high, logarithmic, speed, help) = match index {
                0 => ("Dry/Wet", &mut reverb.mix, 0.0, 1.0, false, if fine { 0.001 } else { 0.01 },
                    "FX dry/wet blend · 0% is fully dry; raise to add space."),
                1 => ("Decay", &mut reverb.decay_seconds, 0.2, 8.0, true, if fine { 0.01 } else { 0.1 },
                    "Space decay time in seconds · tight room to wide hall tail."),
                2 => ("Air", &mut reverb.tone, 0.0, 1.0, false, if fine { 0.001 } else { 0.01 },
                    "Space high-frequency damping · 0% warm & dark; 100% bright & airy."),
                3 => ("Freq", &mut band.freq, FREQ_MIN, FREQ_MAX, true, if fine { 0.1 } else { 1.0 },
                    "Band frequency in Hz."),
                4 if pass => ("Slope", &mut slope, 12.0, 48.0, false, if fine { 1.0 } else { 12.0 },
                    "Pass slope · 12 / 24 / 36 / 48 dB/oct. Up/Down: one step."),
                4 => ("Gain", &mut band.gain_db, -GAIN_LIMIT, GAIN_LIMIT, false, if fine { 0.01 } else { 0.1 },
                    "Band gain in dB."),
                _ => {
                    let (low, high) = before.q_range();
                    ("Q", &mut band.q, low, high, true, if fine { 0.001 } else { 0.01 },
                        "Band Q · turn up for a narrower band.")
                }
            };
            let active = enabled;
            let id = if index < 3 { ui.id().with(("reverb", index)) }
                else { ui.id().with(("rotary", self.selected, index - 3, pass)) };
            let response = ui.interact(rect, id,
                if active { egui::Sense::drag() } else { egui::Sense::hover() });
            if response.hovered() || response.dragged() { hover_hint = Some(help); }
            if response.dragged() {
                let delta = ui.input(|input| input.pointer.delta());
                let travel = (delta.x - delta.y) / if fine { 2400.0 } else { 240.0 };
                // Keep fractional slope travel until release: quantizing each
                // frame would discard slow movements before they reach a step.
                let travel_id = id.with("travel");
                if index == 4 && pass {
                    *value = if response.drag_started() { *value }
                        else { ui.data(|data| data.get_temp::<f32>(travel_id)).unwrap_or(*value) };
                }
                *value = if logarithmic {
                    (*value * (travel * (high / low).ln()).exp()).clamp(low, high)
                } else {
                    (*value + travel * (high - low)).clamp(low, high)
                };
                if index == 4 && pass {
                    ui.data_mut(|data| data.insert_temp(travel_id, *value));
                }
                continuous = true;
            }
            finished |= response.drag_stopped();
            let shown = if index == 4 && pass { (*value / 12.0).round() * 12.0 } else { *value };
            let ratio = if logarithmic { (shown / low).ln() / (high / low).ln() }
                else { (shown - low) / (high - low) };
            draw_rotary(ui.painter(), &theme, center, ratio, active, response.hovered(), index == 4 && !pass);
            ui.painter().text(pos2(center.x, column.top() + 6.0), Align2::CENTER_CENTER, name,
                ui_font(theme.font_size(scale::LABEL)), theme.muted);
            let value_rect = Rect::from_min_max(
                pos2(column.left() + 5.0, column.bottom() - VALUE_HEIGHT),
                pos2(column.right() - 5.0, column.bottom()),
            );
            let response = ui.push_id(id.with("value"), |ui| {
                ui.allocate_new_ui(egui::UiBuilder::new().max_rect(value_rect)
                    .layout(egui::Layout::centered_and_justified(egui::Direction::TopDown)), |ui| {
                    let drag = egui::DragValue::new(value).range(low..=high)
                        .speed(speed).max_decimals(match index {
                            0 | 2 => 3,
                            1 | 5 => 2,
                            _ => 1,
                        })
                        .custom_formatter(move |shown, _| match index {
                            0 | 2 if fine && shown < 0.9995 => format!("{:.1}%", shown * 100.0),
                            0 | 2 => format!("{:.0}%", shown * 100.0),
                            1 => format!("{shown:.2}s"),
                            3 => format!("{shown:.0}"),
                            4 if pass => format!("{:.0} dB/oct", (shown / 12.0).round() * 12.0),
                            4 => format!("{shown:.1}"),
                            _ => format!("{shown:.2}"),
                        });
                    let drag = if index < 3 {
                        drag.custom_parser(move |text| {
                            let value = text.trim().trim_end_matches(['%', 's']).trim().parse::<f64>().ok()?;
                            Some(if index == 0 || index == 2 { value / 100.0 } else { value })
                        })
                    } else if index == 4 && pass {
                        drag.custom_parser(|text| text.trim().trim_end_matches("dB/oct").trim().parse::<f64>().ok())
                    } else {
                        drag
                    };
                    ui.add_enabled(active, drag)
                }).inner
            }).inner;
            if response.hovered() || response.dragged() || response.has_focus() { hover_hint = Some(help); }
            continuous |= response.dragged();
            finished |= response.drag_stopped();
        }
        if pass { band.slope_db_oct = ((slope / 12.0).round().clamp(1.0, 4.0) as u8) * 12; }
        let context = if self.settings.bypass {
            Some("EQ bypassed · edits are saved, not heard.".to_string())
        } else if let Some(solo) = self.settings.solo.filter(|solo| *solo != self.selected) {
            Some(format!("Solo B{} · B{} edits not heard; S{} × releases.", solo + 1, self.selected + 1, solo + 1))
        } else if before.kind.uses_gain() && band.gain_db == 0.0 {
            Some("Flat band · set Gain to hear Freq and Q.".to_string())
        } else { None };
        let font = ui_font(theme.font_size(scale::MICRO));
        let y = layout.controls.bottom() + 14.0;
        // The reverb's state reads as status, not as a key, beside the key hint.
        let (fx_status, fx_color) = if self.settings.bypass {
            ("FX off", theme.muted)
        } else if reverb.mix <= 0.001 {
            ("FX dry", theme.muted)
        } else {
            ("FX wet", if theme.is_light() { theme.foreground } else { theme.accent })
        };
        let fx_rect = ui.painter().text(pos2(layout.controls.right(), y), Align2::RIGHT_CENTER,
            fx_status, font.clone(), fx_color);
        // The fine-adjust key only matters while a control is under the pointer.
        let hint_right = if hover_hint.is_some() {
            ui.painter().text(pos2(fx_rect.left() - 16.0, y), Align2::RIGHT_CENTER,
                "Alt: fine", font.clone(), theme.muted).left() - 12.0
        } else {
            fx_rect.left() - 16.0
        };
        if let Some(help) = context.as_deref().or(hover_hint) {
            let hint = ui.painter().text(pos2(layout.controls.left(), y), Align2::LEFT_CENTER,
                truncate(ui.painter(), help, font.clone(), hint_right - layout.controls.left()),
                font, theme.muted);
            ui.interact(hint, ui.id().with("control-hint"), egui::Sense::hover()).on_hover_text(help);
        }
        if band != before || reverb != before_reverb {
            self.settings.bands[self.selected] = band;
            self.settings.reverb = reverb;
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
            ui_font(19.0),
            if enabled {
                if hovered { theme.foreground } else { alpha(theme.foreground, 0.85) }
            } else {
                alpha(theme.muted, 0.28)
            },
        );
    }


    fn draw_graph(&mut self, painter: &egui::Painter, layout: Layout, pointer: Option<Pos2>) {
        let rate = self.sample_rate();
        self.response.update(&self.settings, rate);
        let theme = &self.theme;
        let ui_font = |size| ui_font(theme.font_size(size));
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
            db += 3.0;
        }

        self.draw_spectrum(painter, plot);


        let settings = self.settings;
        let points: Vec<Pos2> = self.response.curve.iter().enumerate().map(|(index, db)| {
            let x = plot.left() + index as f32 / (CURVE_POINTS - 1) as f32 * plot.width();
            pos2(x, plot_y(plot, *db))
        }).collect();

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
        // A soft bloom beneath the curve, the way a lit trace reads on a scope.
        if !settings.bypass {
            for (width, strength) in [(7.0_f32, 0.05), (4.0, 0.10)] {
                painter.add(Shape::line(points.clone(), Stroke::new(width, alpha(theme.accent, strength))));
            }
        }
        painter.add(Shape::line(points, Stroke::new(1.6_f32, curve_color)));
        self.draw_axis_labels(painter, plot, layout.card);

        if let Some(pointer) = pointer.filter(|position| plot.contains(*position)) {
            let freq = plot_freq(plot, pointer.x);
            let db = self.response.magnitude_db(freq, rate);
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

    fn selected_queue_uri(&self) -> Option<&str> {
        if !self.spotify.linked() || self.spotify.queue_error.is_some() {
            return None;
        }
        self.queue_selection.as_deref().filter(|uri|
            self.spotify.queue.iter().any(|song| song.uri() == Some(*uri)))
    }

    fn request_queue_play(&mut self) {
        if self.spotify_pending { return; }
        let Some(uri) = self.selected_queue_uri() else { return };
        let Some(controller) = &self.controller else { return };
        let result = controller.spotify.play_uri(uri);
        self.finish_player_request(result);
    }

    fn finish_player_request(&mut self, result: Result<(), String>) {
        match result {
            Ok(()) => {
                self.spotify_pending = true;
                self.transport_submission = self.spotify_update.clone();
                self.play_intent = None;
            }
            Err(error) => self.notice(error, 3.0),
        }
    }

    fn paint_cover(&self, painter: &egui::Painter, rect: Rect, url: Option<&str>) {
        let texture = url.and_then(|url| self.artwork.iter().find(|(source, _)| source == url))
            .and_then(|(_, texture)| texture.as_ref());
        if let Some(texture) = texture {
            painter.image(texture.id(), rect, Rect::from_min_max(Pos2::ZERO, pos2(1.0, 1.0)), Color32::WHITE);
        } else {
            painter.rect_filled(rect, control_rounding(), alpha(self.theme.foreground, 0.06));
            painter.text(rect.center(), Align2::CENTER_CENTER, "♪",
                ui_font(self.theme.font_size(26.0)), self.theme.muted);
        }
    }

    fn draw_music(&mut self, ui: &mut egui::Ui, painter: &egui::Painter, layout: Layout, pointer: Option<Pos2>) {
        let theme = self.theme.clone();
        let row = layout.music;
        let controls = layout.music_controls();
        let parts = self.music_parts();
        let enabled = self.menu == Menu::None && !self.show_help;
        painter.line_segment([row.left_top(), row.right_top()],
            Stroke::new(1.0_f32, alpha(theme.foreground, 0.08)));
        let art = controls.artwork;
        self.paint_cover(painter, art, self.spotify.song.as_ref().and_then(|song| song.artwork()));
        let pairing = format!("Open Spotify, then Devices → {}", self.spotify_device);
        let (title, artist, context) = match parts.stage {
            MusicStage::Offline => ("Play Spotify through OurEQ",
                "One-time setup with your own key from Spotify", "Spotify Premium"),
            MusicStage::Pairing => ("Choose this computer in Spotify", pairing.as_str(),
                "Any phone or desktop on this network"),
            MusicStage::Idle => ("Nothing playing", "Press play to start Spotify here",
                self.spotify.context_name.as_deref().unwrap_or("Spotify")),
            MusicStage::Track => (
                self.spotify.song.as_ref().map(|song| song.title.as_str())
                    .or(self.spotify.track.as_deref()).unwrap_or("Nothing playing"),
                self.spotify.song.as_ref().map(|song| song.artist()).unwrap_or_default(),
                self.spotify.context_name.as_deref().unwrap_or("Spotify"),
            ),
        };
        let text_x = art.right() + 12.0;
        // Without a queue the text takes the whole row instead of a dead box.
        let text_right = if parts.queue { controls.queue[0].left() - 12.0 } else { row.right() };
        let text_width = text_right - text_x;
        for (y, text, font, color) in [
            (14.0, title, medium_font(theme.font_size(scale::BODY)), theme.foreground),
            (32.0, artist, ui_font(theme.font_size(scale::MICRO)), theme.muted),
            (54.0, context, ui_font(theme.font_size(scale::MICRO)), theme.muted),
        ] {
            painter.text(pos2(text_x, row.top() + y), Align2::LEFT_CENTER,
                truncate(painter, text, font.clone(), text_width), font, color);
        }
        let queue_left = controls.queue[0].left();
        ui.interact(art, ui.id().with("spotify-context"), egui::Sense::hover())
            .on_hover_text(self.spotify.context_name.as_deref().unwrap_or("Spotify"));
        let btn_font = ui_font(theme.font_size(scale::MICRO));
        // Before Spotify plays here, the transport's place holds its setup.
        if parts.setup {
            let label = if parts.stage == MusicStage::Pairing { "Spotify setup" } else { "Set up Spotify" };
            let busy = self.player_result.is_some();
            if vintage_button(ui, &theme, controls.setup, ui.id().with("spotify-setup"), label,
                btn_font.clone(), parts.stage == MusicStage::Offline, enabled && !busy, None)
                .on_hover_text("Opens a short setup in a terminal: your own key from Spotify, kept on this computer")
                .clicked() && enabled && !busy
            {
                self.launch_spotify_setup();
            }
        }
        for (idx, (rect, forward, label, available)) in [
            (controls.back, false, "‹", self.queue_offset > 0),
            (controls.forward, true, "›", self.queue_offset + 2 < self.spotify.queue.len()),
        ].into_iter().enumerate().filter(|_| parts.queue_nav) {
            if vintage_button(ui, &theme, rect, ui.id().with(("queue-nav", idx)), label, btn_font.clone(), false, enabled && available, None)
                .clicked() && enabled && available {
                self.queue_offset = if !forward { self.queue_offset.saturating_sub(2) }
                    else { self.queue_offset + 2 };
            }
        }
        for slot in (0..2).filter(|_| parts.queue) {
            let rect = controls.queue[slot];
            let Some(song) = self.spotify.queue.get(self.queue_offset + slot) else { continue };
            self.paint_cover(painter, rect, song.artwork());
            if self.queue_selection.as_deref().is_some_and(|uri| song.uri() == Some(uri)) {
                painter.rect_stroke(rect.expand(2.0), control_rounding(), Stroke::new(1.5_f32, theme.accent));
            }
            if ui.interact(rect, ui.id().with(("queue-card", slot)), egui::Sense::click())
                .on_hover_text(format!("{} · {}\nSelect to preview; playback stays unchanged.", song.title, song.artist()))
                .clicked() && enabled {
                self.queue_selection = song.uri().map(str::to_owned);
            }
        }
        // The receiver drops its queue on every track or context change. Load
        // up next once per track while it is on screen; ↻ still asks again.
        let track = self.spotify.song.as_ref().and_then(|song| song.uri()).map(str::to_owned);
        if parts.queue && self.spotify.linked() && self.spotify.queue.is_empty() && !self.spotify_pending
            && track.is_some() && self.queue_loaded_for != track
            && let Some(controller) = &self.controller
        {
            self.queue_loaded_for = track;
            controller.spotify.refresh_queue();
        }
        let queue_status = self.spotify.queue_error.as_deref()
            .or_else(|| self.spotify.queue.is_empty().then_some(
                if self.spotify.linked() { "Queue empty · refresh" } else { "Spotify offline" }));
        if parts.queue && let Some(status) = queue_status {
            let rect = Rect::from_min_size(pos2(queue_left, row.top() + 2.0), vec2(144.0, 68.0));
            painter.rect_filled(rect, control_rounding(), theme.background);
            let mut job = egui::text::LayoutJob::simple(status.to_owned(),
                ui_font(theme.font_size(scale::MICRO)), theme.muted, rect.width() - 16.0);
            job.halign = egui::Align::Center;
            job.wrap.max_rows = 3;
            let galley = painter.layout_job(job);
            painter.galley(pos2(rect.center().x, rect.center().y - galley.size().y / 2.0), galley, theme.muted);
            ui.interact(rect, ui.id().with("queue-error"), egui::Sense::hover()).on_hover_text(status);
        }
        let restart = controls.restart;
        // The track clock doubles as its restart control: it reads the observed
        // position, and a click returns it to 0:00.
        let clock = self.spotify.song.as_ref().and(self.spotify.elapsed_ms()).map_or_else(
            || "0:00".to_owned(), clock_text);
        // Paint from observed state; only the click waits for an in-flight command.
        if parts.restart
            && vintage_button(ui, &theme, restart, ui.id().with("spotify-restart"), &clock, btn_font.clone(), false, enabled && self.available_transport(0).is_some(), None)
            .on_hover_text("Restart the current track").clicked()
            && enabled && self.transport_action(0).is_some()
            && let Some(controller) = &self.controller {
            let result = controller.spotify.restart();
            self.finish_player_request(result);
        }
        let prev = controls.previous;
        let play_rect = controls.play;
        let next = controls.next;
        for (rect, index, glyph, tooltip) in [
            (prev, 0, "󰒮", "Previous track"), (next, 2, "󰒭", "Next track"),
        ].into_iter().filter(|_| parts.skip) {
            let available = enabled && self.available_transport(index).is_some();
            self.draw_icon_button(painter, rect, glyph, available, pointer);
            if ui.interact(rect, ui.id().with(("transport", index)),
                if available && !self.spotify_pending { egui::Sense::click() } else { egui::Sense::hover() })
                .on_hover_text(tooltip).clicked() {
                self.request_transport(index);
            }
        }
        let play_available = parts.play && enabled && self.available_transport(1).is_some();
        self.play_hit = play_available.then(|| play_rect.intersect(ui.clip_rect()));
        let play_hovered = play_available && pointer.is_some_and(|p| play_rect.contains(p));
        // Offline there is nothing to press: no cap at all, not a dead one.
        if parts.play {
            if play_available {
                paint_vintage_cap(painter, &theme, play_rect, true, play_hovered, false, true, false);
                painter.rect_filled(play_rect.shrink(1.0), Rounding::same(2.0), alpha(theme.accent, if play_hovered { 0.96 } else { 0.88 }));
            } else {
                paint_vintage_cap(painter, &theme, play_rect, false, false, false, false, false);
            }
            painter.text(play_rect.center(), Align2::CENTER_CENTER,
                if self.playback_icon() { "󰏤" } else { "󰐊" }, ui_font(theme.font_size(19.0)),
                if play_available { theme.on_accent() } else { theme.muted });
            let play_id = ui.id().with(("transport", 1usize));
            self.play_id = play_available.then_some(play_id);
            let play = ui.interact(play_rect, play_id,
                if play_available { egui::Sense::click() } else { egui::Sense::hover() })
                .on_hover_text(if self.playback_icon() { "Pause" } else { "Play" });
            if play.clicked() && !ui.input(|input| input.pointer.primary_clicked()) {
                self.press_playback(play_rect.center());
            }
        } else {
            self.play_id = None;
        }
        let heart = controls.heart;
        if let Some(saved) = self.heart_saved.filter(|_| parts.heart) {
            // The icon font's heart sits on the same optical centre as the
            // transport glyphs; a filled one is a saved song.
            let hovered = enabled && pointer.is_some_and(|position| heart.contains(position));
            painter.text(heart.center(), Align2::CENTER_CENTER,
                if saved { "\u{F02D1}" } else { "\u{F02D5}" }, ui_font(theme.font_size(17.0)),
                if saved { theme.accent } else if hovered { theme.foreground } else { alpha(theme.foreground, 0.7) });
            if ui.interact(heart, ui.id().with("spotify-heart"), egui::Sense::click())
                .on_hover_text(if saved { "Remove from Liked Songs" } else { "Save to Liked Songs" }).clicked()
                && enabled && self.heart_request.is_none()
                && let Some(uri) = self.heart_uri.clone() {
                self.start_heart_action(if saved { "unlike" } else { "like" }, uri);
            }
        }
        let refresh = controls.refresh;
        if parts.queue && vintage_button(ui, &theme, refresh, ui.id().with("spotify-refresh"), "\u{F0450}", btn_font.clone(), false, enabled, None)
            .on_hover_text("Refresh Spotify queue").clicked() && enabled {
            self.artwork.retain(|(_, texture)| texture.is_some());
            if let Some(controller) = &self.controller { controller.spotify.refresh_queue(); }
        }
        if parts.play_selected {
            let selection = controls.play_selected;
            let can_play = enabled && self.selected_queue_uri().is_some();
            let response = vintage_button(ui, &theme, selection, ui.id().with("spotify-play-sel"), "Play", btn_font, can_play, can_play, None)
                .on_hover_text("Play the selected upcoming track");
            if response.clicked() && can_play { self.request_queue_play(); }
        }
    }

    /// A filled trace of measured third-octave levels, on the same log-frequency
    /// axis as the EQ nodes. Its signal-level scale is separate from EQ gain.
    fn draw_spectrum(&self, painter: &egui::Painter, plot: Rect) {
        let theme = &self.theme;
        let series: [(&[f32], Color32); 2] = match self.spectrum_view {
            SpectrumView::Mix => [(&self.frame.bands, theme.accent), (&[], theme.foreground)],
            SpectrumView::Stereo => [(&self.frame.left, theme.accent), (&self.frame.right, theme.foreground)],
            SpectrumView::MidSide => [(&self.frame.mid, theme.accent), (&self.frame.side, theme.foreground)],
        };
        let lanes = if self.spectrum_view == SpectrumView::Mix { 1 } else { 2 };
        for (levels, color) in series.into_iter().take(lanes) {
            let bands: Vec<Pos2> = ISO_THIRD_OCTAVE.iter().zip(levels).map(|(&frequency, &level)| {
                let height = ((level - DISPLAY_FLOOR_DB) / -DISPLAY_FLOOR_DB).clamp(0.0, 1.0);
                pos2(plot_x(plot, frequency), plot.bottom() - height * plot.height())
            }).collect();
            let points = smooth_trace(&bands, 6, plot);
            let mut fill = Mesh::default();
            fill.vertices.reserve(points.len() * 2);
            fill.indices.reserve(points.len().saturating_sub(1) * 6);
            for point in &points {
                fill.colored_vertex(*point, alpha(color, 0.22));
                fill.colored_vertex(pos2(point.x, plot.bottom()), alpha(color, 0.015));
            }
            for index in 0..points.len().saturating_sub(1) {
                let base = (index * 2) as u32;
                fill.add_triangle(base, base + 1, base + 2);
                fill.add_triangle(base + 1, base + 3, base + 2);
            }
            painter.add(Shape::mesh(fill));
            painter.add(Shape::line(points, Stroke::new(1.1_f32, alpha(color, 0.55))));
        }
    }

    /// The gain scale prints over the traces on a knockout, so the curve or
    /// the analyzer passing behind a figure never strikes through it.
    fn draw_axis_labels(&self, painter: &egui::Painter, plot: Rect, card: Rect) {
        let theme = &self.theme;
        let font = ui_font(theme.font_size(scale::LABEL));
        // The knockout takes the card's own gradient at its height, so it
        // reads as clear space rather than as a box.
        let label = |position: Pos2, align: Align2, text: &str, color: Color32| {
            let galley = painter.layout_no_wrap(text.to_owned(), font.clone(), color);
            let rect = align.anchor_size(position, galley.size());
            let depth = ((rect.center().y - card.top()) / card.height()).clamp(0.0, 1.0);
            painter.rect_filled(rect.expand2(vec2(3.0, 1.0)), Rounding::same(2.0),
                mix(theme.card_top(), theme.card_bottom(), depth));
            painter.galley(rect.min, galley, color);
        };
        for db in GRID_DB_LABELS {
            let text = if db == 0.0 { "0".to_string() } else { format!("{db:+.0}") };
            label(pos2(plot.right() - 4.0, plot_y(plot, db)), Align2::RIGHT_CENTER, &text,
                alpha(theme.muted, if db == 0.0 { 0.85 } else { 0.55 }));
        }
    }

    fn draw_quick_modes(&mut self, ui: &mut egui::Ui, layout: Layout) {
        let theme = &self.theme;
        let font = ui_font(theme.font_size(scale::MICRO));
        let enabled = self.menu == Menu::None && !self.show_help;
        let mut apply = None;
        for (slot, (index, label)) in layout.mode_slots().into_iter().zip(QUICK_MODES) {
            let preset = &self.presets[index];
            let selected = self.preset_name.as_deref() == Some(preset.name.as_str())
                && same_sound(&self.settings, &preset.settings);
            if described_button(
                vintage_button(ui, theme, slot, ui.id().with(("quick-preset", index)),
                    label, font.clone(), selected, enabled, None),
                enabled, &preset.name,
            ).clicked() && enabled {
                apply = Some(index);
            }
        }
        if let Some(index) = apply {
            self.apply_preset(index);
        }
    }

    fn channel_meter_ratio(bands: &[f32], fallback: f32) -> f32 {
        let peak_db = bands
            .iter()
            .copied()
            .fold(DISPLAY_FLOOR_DB, f32::max);
        let from_bands = ((peak_db - DISPLAY_FLOOR_DB) / -DISPLAY_FLOOR_DB).clamp(0.0, 1.0);
        from_bands.max(fallback.clamp(0.0, 1.0))
    }

    fn draw_mixer(&mut self, ui: &mut egui::Ui, layout: Layout, pointer: Option<Pos2>) {
        let theme = self.theme.clone();
        let light = theme.is_light();
        let painter = ui.painter().clone();
        let label = medium_font(theme.font_size(scale::MICRO));
        let value = ui_font(theme.font_size(scale::MICRO));
        let can_edit = self.menu == Menu::None && !self.show_help;

        // Ableton-inspired Master Chain MiniMeter + Volume fader
        let master = layout.volume;
        let master_ink = if self.muted { theme.muted } else { theme.foreground };
        painter.text(pos2(layout.mixer.left(), master.center().y), Align2::LEFT_CENTER,
            "Master", label.clone(), master_ink);

        // Recessed smoked studio LED well so green/amber/red meters read crisply
        // in both dark and light Omarchy themes.
        let trough_bg = if light {
            Color32::from_rgb(28, 30, 35)
        } else {
            mix(theme.background, Color32::BLACK, 0.48)
        };
        let vol_hovered = can_edit && pointer.is_some_and(|p| layout.volume_hit().contains(p));
        painter.rect_filled(master, Rounding::same(2.5), trough_bg);
        // Subtle recessed inner top shadow + crisp chassis rim
        painter.line_segment(
            [pos2(master.left() + 2.0, master.top() + 1.0), pos2(master.right() - 2.0, master.top() + 1.0)],
            Stroke::new(1.0_f32, alpha(Color32::BLACK, 0.45)),
        );
        painter.rect_stroke(
            master,
            Rounding::same(2.5),
            Stroke::new(1.0_f32, alpha(theme.foreground, if vol_hovered { 0.36 } else if light { 0.28 } else { 0.16 })),
        );

        let meter_pad_x = 3.0;
        let clip_w = 4.0;
        let meter_area = Rect::from_min_max(
            pos2(master.left() + meter_pad_x, master.top() + 2.5),
            pos2(master.right() - meter_pad_x - clip_w - 2.0, master.bottom() - 2.5),
        );
        let lane_gap = 2.0;
        let lane_h = ((meter_area.height() - lane_gap) * 0.5).max(3.0);
        let lane_l = Rect::from_min_size(meter_area.min, vec2(meter_area.width(), lane_h));
        let lane_r = Rect::from_min_size(pos2(meter_area.left(), lane_l.bottom() + lane_gap), vec2(meter_area.width(), lane_h));

        let level_l = Self::channel_meter_ratio(&self.frame.left, self.frame.level);
        let level_r = Self::channel_meter_ratio(&self.frame.right, self.frame.level * 0.96);
        let peak_hold = self.frame.peak_hold.clamp(0.0, 1.0);
        let segments = 34usize;
        let seg_gap = 1.5_f32;
        let seg_w = ((meter_area.width() - seg_gap * (segments - 1) as f32) / segments as f32).max(2.0);
        let ableton_color = |frac: f32, muted: bool| -> Color32 {
            let base = if frac >= 0.94 {
                Color32::from_rgb(239, 71, 67)
            } else if frac >= 0.84 {
                Color32::from_rgb(245, 173, 46)
            } else if frac >= 0.68 {
                Color32::from_rgb(166, 224, 72)
            } else {
                Color32::from_rgb(72, 214, 134)
            };
            if muted { alpha(Color32::from_rgb(148, 152, 160), 0.45) } else { alpha(base, 0.94) }
        };
        for (lane, level) in [(lane_l, level_l), (lane_r, level_r)] {
            for idx in 0..segments {
                let frac = (idx as f32 + 1.0) / segments as f32;
                let x = lane.left() + idx as f32 * (seg_w + seg_gap);
                let seg_rect = Rect::from_min_size(pos2(x, lane.top()), vec2(seg_w, lane.height()));
                let active = level >= (idx as f32 + 0.35) / segments as f32;
                let col = if active {
                    ableton_color(frac, self.muted)
                } else {
                    alpha(Color32::WHITE, 0.085)
                };
                painter.rect_filled(seg_rect, Rounding::same(0.5), col);
            }
            if peak_hold > 0.02 {
                let px = lane.left() + (lane.width() - 2.0) * peak_hold;
                let peak_col = if self.frame.clipping {
                    Color32::from_rgb(239, 71, 67)
                } else if self.muted {
                    alpha(Color32::from_rgb(168, 172, 180), 0.55)
                } else {
                    ableton_color(peak_hold, false)
                };
                painter.rect_filled(
                    Rect::from_min_size(pos2(px, lane.top()), vec2(2.0, lane.height())),
                    Rounding::ZERO,
                    peak_col,
                );
            }
        }
        // Clip LED at right end of the master chain minimeter
        let clip_rect = Rect::from_min_max(
            pos2(meter_area.right() + 2.0, meter_area.top()),
            pos2(master.right() - meter_pad_x, meter_area.bottom()),
        );
        painter.rect_filled(
            clip_rect,
            Rounding::same(1.0),
            if self.frame.clipping {
                Color32::from_rgb(239, 71, 67)
            } else {
                alpha(Color32::WHITE, 0.11)
            },
        );
        // Subtle scale reference ticks (-24, -12, -6 dB)
        for tick_frac in [0.40_f32, 0.65, 0.85] {
            let tx = meter_area.left() + meter_area.width() * tick_frac;
            painter.line_segment(
                [pos2(tx, master.bottom() - 2.0), pos2(tx, master.bottom())],
                Stroke::new(1.0_f32, alpha(Color32::WHITE, 0.24)),
            );
        }
        // Ableton-style master gain set-point hairline & crisp triangle cap
        let handle_x = (master.left() + master.width() * self.volume.clamp(0.0, 1.0))
            .clamp(master.left() + 2.0, master.right() - 2.0);
        painter.line_segment(
            [pos2(handle_x, master.top() + 1.0), pos2(handle_x, master.bottom() - 1.0)],
            Stroke::new(1.6_f32, alpha(Color32::WHITE, if self.muted { 0.45 } else { 0.92 })),
        );
        let tri_top = vec![
            pos2(handle_x - 4.5, master.top() - 2.5),
            pos2(handle_x + 4.5, master.top() - 2.5),
            pos2(handle_x, master.top() + 3.0),
        ];
        painter.add(Shape::convex_polygon(
            tri_top,
            if self.muted { theme.muted } else { theme.foreground },
            Stroke::new(0.7_f32, if light { alpha(Color32::WHITE, 0.85) } else { alpha(Color32::BLACK, 0.7) }),
        ));
        painter.text(pos2(layout.mixer.right(), master.center().y), Align2::RIGHT_CENTER,
            &format!("{}%", (self.volume * 100.0).round() as u8), value.clone(), master_ink);

        // EQ Trim fader (silky pre-limiter trim, -60..0 dB, double-click resets to 0.0 dB)
        let track = layout.level;
        let trim_hovered = can_edit && pointer.is_some_and(|p| layout.level_hit().contains(p));
        let trim_dragging = matches!(self.drag, Some(Drag::Level { .. }));
        let ratio = ((self.settings.level_db - LEVEL_MIN_DB) / (LEVEL_MAX_DB - LEVEL_MIN_DB)).clamp(0.0, 1.0);
        painter.text(pos2(layout.mixer.left(), track.center().y), Align2::LEFT_CENTER,
            "Trim", label, theme.foreground);
        // Subtle recessed track groove with dB reference ticks
        painter.rect_filled(track, Rounding::same(2.0), alpha(theme.foreground, if light { 0.14 } else { 0.10 }));
        painter.rect_stroke(track, Rounding::same(2.0), Stroke::new(0.8_f32, alpha(theme.foreground, if trim_hovered || trim_dragging { 0.26 } else { 0.12 })));
        painter.rect_filled(Rect::from_min_size(track.min, vec2(track.width() * ratio, track.height())),
            Rounding::same(2.0), alpha(theme.accent, if light { 0.78 } else { 0.65 }));
        for tick_db in [-48.0_f32, -24.0, -12.0, -6.0] {
            let frac = (tick_db - LEVEL_MIN_DB) / (LEVEL_MAX_DB - LEVEL_MIN_DB);
            let tx = track.left() + track.width() * frac;
            painter.line_segment(
                [pos2(tx, track.bottom() + 1.0), pos2(tx, track.bottom() + 3.0)],
                Stroke::new(1.0_f32, alpha(theme.foreground, if light { 0.25 } else { 0.16 })),
            );
        }
        if self.frame.limiting > 0.1 {
            let gr = (self.frame.limiting / 12.0).clamp(0.0, 1.0);
            let gr_w = track.width() * gr;
            painter.rect_filled(
                Rect::from_min_size(pos2(track.right() - gr_w, track.top()), vec2(gr_w, track.height())),
                Rounding::same(2.0),
                alpha(Color32::from_rgb(245, 173, 46), 0.90),
            );
        }
        // Machined retro-vintage Trim fader cap
        let cap_rect = Rect::from_center_size(
            pos2(track.left() + track.width() * ratio, track.center().y),
            vec2(7.0, 13.0),
        );
        paint_vintage_cap(&painter, &theme, cap_rect, trim_dragging, trim_hovered, trim_dragging, can_edit, false);
        painter.line_segment(
            [pos2(cap_rect.center().x, cap_rect.top() + 3.0), pos2(cap_rect.center().x, cap_rect.bottom() - 3.0)],
            Stroke::new(1.0_f32, if trim_dragging { theme.accent } else { alpha(theme.foreground, 0.75) }),
        );
        painter.text(pos2(layout.mixer.right(), track.center().y), Align2::RIGHT_CENTER,
            &level_text(self.settings.level_db), value, theme.foreground);

        let mute_label = if self.muted { "Muted" } else { "Mute" };
        let mute_led = if self.muted { Some(theme.urgent) } else { None };
        if vintage_button(
            ui, &theme, layout.mute, ui.id().with("mixer-mute"),
            mute_label, ui_font(theme.font_size(scale::LABEL)), self.muted, can_edit, mute_led,
        )
            .on_hover_text("Mute the selected audio output (M)")
            .clicked() && can_edit {
            self.toggle_mute();
        }
        if vol_hovered || trim_hovered {
            ui.ctx().set_cursor_icon(egui::CursorIcon::ResizeHorizontal);
        }
    }

    fn draw_footer(&self, painter: &egui::Painter, layout: Layout, pointer: Option<Pos2>) {
        let theme = &self.theme;
        let medium_font = |size| medium_font(theme.font_size(size));

        let limiter = limiter_rect(layout);
        let hovered = pointer.is_some_and(|position| limiter.contains(position));
        let urgent = self.frame.clipping || self.frame.limiting > 0.15;
        paint_vintage_cap(painter, theme, limiter, self.settings.limiter, hovered, false, true, urgent);
        let reduction_label;
        let (label, color) = if self.frame.clipping {
            ("CLIP", theme.urgent)
        } else if self.frame.limiting > 0.15 {
            reduction_label = format!("−{:.1}", self.frame.limiting);
            (reduction_label.as_str(), theme.urgent)
        } else {
            let col = if self.settings.limiter {
                if theme.is_light() { theme.foreground } else { theme.accent }
            } else {
                theme.muted
            };
            ("LIMIT", col)
        };
        painter.text(
            limiter.center(), Align2::CENTER_CENTER, label,
            medium_font(scale::LABEL), color,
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
            self.dismiss_menu();
            return Outcome::EscapeConsumed;
        }
        if escape && self.show_help {
            self.show_help = false;
            return Outcome::EscapeConsumed;
        }

        let screen = ctx.screen_rect();
        let selecting_band = self.menu == Menu::None && !self.show_help
            && !ctx.wants_keyboard_input() && ctx.input(|input| input.key_pressed(egui::Key::Tab));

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
        if self.show_help {
            egui::Window::new("Keyboard help")
                .collapsible(false).resizable(false)
                .anchor(Align2::CENTER_CENTER, vec2(0.0, 0.0))
                .show(ctx, |ui| {
                    ui.label("Tab: next band · 1–5: filter kind");
                    ui.label("← / →: frequency · ↑ / ↓: gain or pass slope");
                    ui.label("Shift + ↑ / ↓: Q · Alt: fine adjustment");
                    ui.label("S: audition selected band · S# ×: release solo");
                    ui.label("B: EQ bypass · A: compare flat · R: reset EQ");
                    ui.label("M: output mute · Ctrl+Z / Ctrl+Y: undo / redo");
                    ui.label("Volume fader: scroll or arrows · Alt: 1% steps");
                    ui.label("Click a value to type · drag a knob to adjust");
                    ui.label("?: toggle help · Esc: close");
                    if ui.button("Close help").clicked() { self.show_help = false; }
                });
        }
        // Tab cycles EQ bands; it must not also focus a value editor and
        // swallow the next band shortcut. Typed-value navigation stays native.
        if selecting_band {
            ctx.memory_mut(|memory| {
                if let Some(id) = memory.focused() { memory.surrender_focus(id); }
            });
        }

        Outcome::None
    }
    fn poll_controller(&mut self) {
        let Some(controller) = &self.controller else { return };
        controller.frame.read(&mut self.frame);
        let Some(state) = controller.snapshot() else { return };
        let previous = self.snapshot.as_ref();
        if previous.is_some_and(|previous| Arc::ptr_eq(previous, &state)) { return; }
        let output_changed = previous.is_none_or(|previous| previous.target != state.target);
        if previous.is_none_or(|previous| previous.generation != state.generation) {
            self.settings = state.settings;
            self.preset_name = state.preset.clone();
            self.preset_snapshot = None;
            self.history.reset(self.settings);
            self.compare = None;
            self.drag = None;
        } else if state.processed >= self.last_edit && !matches!(self.drag, Some(Drag::Level { .. })) {
            if !same_sound(&self.settings, &state.settings) {
                self.history.reset(state.settings);
                self.compare = None;
            }
            self.settings = state.settings;
            self.preset_name = state.preset.clone();
        }
        let migrated = state.settings.level_migration_db.filter(|value|
            previous.is_none_or(|old| old.settings.level_migration_db != Some(*value)));
        if let Some(notice) = &state.notice
            && previous.and_then(|state| state.notice.as_ref()) != Some(notice)
        {
            self.notice(&notice.1, 4.0);
        }
        if let Some(db) = migrated {
            self.notice(format!("Legacy +{db:.1} dB trim capped at 0 dB for safe Level migration"), 6.0);
        }
        self.snapshot = Some(Arc::clone(&state));
        self.last_edit = self.last_edit.max(state.processed);
        if output_changed || state.processed >= self.last_volume {
            self.volume = state.volume;
            self.muted = state.muted;
        }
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
            if self.queue_selection.as_deref().is_some_and(|uri|
                !update.state.queue.iter().any(|song| song.uri() == Some(uri))) {
                self.queue_selection = None;
            }
            self.queue_offset = self.queue_offset.min(update.state.queue.len().saturating_sub(1) / 2 * 2);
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
        if let Some((_, receiver)) = &self.art_request {
            let result = match receiver.try_recv() {
                Ok(image) => Some(image),
                Err(std::sync::mpsc::TryRecvError::Disconnected) => Some(None),
                Err(std::sync::mpsc::TryRecvError::Empty) => None,
            };
            if let Some(image) = result {
                let (url, _) = self.art_request.take().unwrap();
                let texture = image.map(|image| ctx.load_texture(&url, image, egui::TextureOptions::LINEAR));
                self.artwork.push_back((url, texture));
                while self.artwork.len() > 12 { self.artwork.pop_front(); }
            }
        }
        // Exactly one fetch/decode remains outstanding even during rapid browsing.
        if self.art_request.is_some() || !self.spotify_enabled { return; }
        let next = self.spotify.song.iter()
            .chain(self.spotify.queue.iter().skip(self.queue_offset).take(2))
            .filter_map(|song| song.artwork())
            .find(|url| !self.artwork.iter().any(|(source, _)| source.as_str() == *url));
        let Some(url) = next.map(str::to_owned) else { return };
        let (sender, receiver) = std::sync::mpsc::channel();
        self.art_request = Some((url.clone(), receiver));
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let decoded = (|| {
                // No disk cache: bounded bytes, dimensions, and decoded textures.
                // Replies stay URL-keyed, never replacing another song's artwork.
                let output = std::process::Command::new("curl")
                    .args(["--fail", "--silent", "--location", "--max-time", "8",
                        "--max-filesize", "2097152", "--proto", "=https", "--proto-redir", "=https", "--"])
                    .arg(&url).output().ok()?;
                if !output.status.success() || output.stdout.len() > 2_097_152 { return None; }
                let reader = image::ImageReader::new(std::io::Cursor::new(&output.stdout))
                    .with_guessed_format().ok()?;
                let (width, height) = reader.into_dimensions().ok()?;
                if width > 2048 || height > 2048 { return None; }
                let image = image::load_from_memory(&output.stdout).ok()?.thumbnail(128, 128).to_rgba8();
                Some(egui::ColorImage::from_rgba_unmultiplied(
                    [image.width() as usize, image.height() as usize], image.as_raw()))
            })();
            let _ = sender.send(decoded);
            ctx.request_repaint();
        });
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
                                    if request.mutation {
                            self.notice(if saved { "Saved to Spotify Liked Songs" }
                                else { "Removed from Spotify Liked Songs" }, 2.2);
                        }
                    }
                    Err(error) => {
                        if error.mutation_may_have_applied || error.connect_needed {
                            self.heart_saved = None;
                        }
                        if request.mutation {
                            self.notice(if error.connect_needed { "Liked Songs unavailable".into() }
                                else { error.message }, 4.0);
                        }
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
            "level_db": self.settings.level_db,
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
/// `oureq --snapshot path.ppm [--view presets]` uses this so the documentation
/// and the visual checks do not need a display. The views line up with the
/// states the panel can be in: menu open, keys overlay, a shaped curve.
pub fn snapshot(settings: EqSettings, view: &str, path: &std::path::Path) -> Result<(), String> {
    let mut app = OurEq::new(None, settings, None);
    app.spotify_enabled = false;
    app.opened();
    // Offscreen rendering does not change the physical output.
    app.muted = false;
    match view {
        "presets" => app.menu = Menu::Presets,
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
        "reverb" => {
            app.settings.reverb.mix = 0.28;
            app.settings.reverb.decay_seconds = 2.4;
            app.settings.reverb.tone = 0.62;
            app.frame.level = 0.78;
            app.frame.peak_hold = 0.86;
            app.frame.left.fill(-14.0);
            app.frame.right.fill(-17.0);
            app.frame.left[10] = -7.5;
            app.frame.right[10] = -10.5;
        }
        "keys" => app.show_help = true,
        // Soloist runs with a key; Spotify has not chosen this computer yet.
        "spotify-pairing" => {
            app.spotify = soloist::State { installed: true, running: true, ..Default::default() };
            app.spotify_device = "ouros-station".into();
        }
        // A pass filter's Gain position is its steepness.
        "slope" => {
            app.selected = 3;
            app.settings.bands[3].set_kind(BandKind::LowPass);
            app.settings.bands[3].freq = 2_000.0;
            app.settings.bands[3].slope_db_oct = 36;
        }
        // A saved solo on another band: the indicator, release and inline note.
        "solo" => {
            app.settings.bands[1] = Band::new(BandKind::Peaking, 120.0, 6.0, 1.0);
            app.settings.bands[3] = Band::new(BandKind::Peaking, 2_000.0, -4.0, 1.0);
            app.settings.solo = Some(1);
            app.selected = 3;
        }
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
    app.apply_style(&ctx);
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
    app.apply_style(&ctx);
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


#[cfg(test)]
mod tests {
    use super::*;

    fn render(app: &mut OurEq, width: usize, height: usize) -> Canvas {
        let ctx = egui::Context::default();
        install_fonts(&ctx);
        app.apply_style(&ctx);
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
        app.apply_style(&ctx);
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
        let mut app = OurEq::new(None, EqSettings::flat(), None);
        app.apply_style(&ctx);
        // Interaction fixtures do not talk to a media player.
        app.spotify_enabled = false;
        (ctx, app)
    }

    #[test]
    fn pass_slope_accumulates_small_rotary_steps_and_preserves_fine_control() {
        for scale in [1.0, 1.25, 1.5, 2.0] {
            for fine in [false, true] {
                let (ctx, mut app) = ready_at_scale(scale);
                app.settings.bands[3].set_kind(BandKind::LowPass);
                app.history.reset(app.settings);
                let before = app.settings;
                let layout = layout(Rect::from_min_size(Pos2::ZERO, vec2(WIDTH, HEIGHT)));
                let center = layout.knob_center(4);
                let modifiers = egui::Modifiers { alt: fine, ..Default::default() };
                frame_with(&ctx, &mut app, vec![move_to(center.x, center.y)], 1.0, modifiers);
                frame_with(&ctx, &mut app, vec![button(center.x, center.y, true)], 1.05, modifiers);
                let step_size = if fine { 10.0 } else { 1.0 };
                for step in 1..=50 {
                    frame_with(&ctx, &mut app, vec![move_to(center.x, center.y - step as f32 * step_size)],
                        1.05 + step as f64 * 0.01, modifiers);
                }
                frame_with(&ctx, &mut app, vec![button(center.x, center.y - 50.0 * step_size, false)],
                    1.6, modifiers);
                assert_eq!(app.settings.bands[3].slope_db_oct, 24, "scale {scale}, fine {fine}");
                assert_eq!(app.settings.bands[3].gain_db, 0.0);
                app.apply_undo();
                assert_eq!(app.settings, before);
                app.apply_redo();
                assert_eq!(app.settings.bands[3].slope_db_oct, 24);
            }
        }
    }

    #[test]
    fn pass_slope_typed_and_keyboard_edits_survive_settings_roundtrip() {
        let (ctx, mut app) = ready();
        app.settings.bands[3].set_kind(BandKind::HighPass);
        let layout = layout(Rect::from_min_size(Pos2::ZERO, vec2(WIDTH, HEIGHT)));
        let column = layout.parameter(4);
        let center = pos2(column.center().x, column.bottom() - VALUE_HEIGHT / 2.0);
        let mut time = 1.0;
        click(&ctx, &mut app, center.x, center.y, &mut time);
        let command = egui::Modifiers { ctrl: true, command: true, ..Default::default() };
        frame_with(&ctx, &mut app, vec![key(egui::Key::A, command)], time + 0.1, command);
        frame(&ctx, &mut app, vec![egui::Event::Text("36".into())], time + 0.2);
        frame(&ctx, &mut app, vec![key(egui::Key::Enter, egui::Modifiers::default())], time + 0.3);
        assert_eq!(app.settings.bands[3].slope_db_oct, 36);
        frame(&ctx, &mut app, vec![key(egui::Key::ArrowUp, egui::Modifiers::default())], time + 0.4);
        assert_eq!(app.settings.bands[3].slope_db_oct, 48);
        frame(&ctx, &mut app, vec![key(egui::Key::ArrowDown, egui::Modifiers::default())], time + 0.5);
        assert_eq!(app.settings.bands[3].slope_db_oct, 36);
        let saved = serde_json::to_string(&app.settings).unwrap();
        assert_eq!(serde_json::from_str::<EqSettings>(&saved).unwrap(), app.settings);
    }

    #[test]
    fn solo_release_keeps_selection_bypass_and_panel_access() {
        for scale in [1.0, 1.25, 1.5, 2.0] {
            let (ctx, mut app) = ready_at_scale(scale);
            app.settings.solo = Some(1);
            app.settings.bypass = true;
            let before = app.settings;
            let selected = app.selected;
            let layout = layout(Rect::from_min_size(Pos2::ZERO, vec2(WIDTH, HEIGHT)));
            let release = layout.breadcrumb_controls(true).solo.unwrap();
            let mut time = 1.0;
            click(&ctx, &mut app, release.center().x, release.center().y, &mut time);
            assert_eq!(app.settings.solo, None);
            assert_eq!(app.selected, selected);
            assert_eq!(app.settings.bands, before.bands);
            assert!(app.settings.bypass);
            let band = layout.breadcrumb_controls(false).band.center();
            click(&ctx, &mut app, band.x, band.y, &mut time);
            assert_eq!(app.selected, (selected + 1) % BAND_COUNT);
        }
    }

    #[test]
    fn keyboard_and_menu_help_open_and_escape_restores_editing() {
        let (ctx, mut app) = ready();
        frame(&ctx, &mut app, vec![key(egui::Key::Questionmark, egui::Modifiers::default())], 1.0);
        assert!(app.show_help);
        let before = app.settings;
        frame(&ctx, &mut app, vec![key(egui::Key::ArrowUp, egui::Modifiers::default())], 1.1);
        assert_eq!(app.settings, before, "help must not edit the covered controls");
        assert_eq!(frame(&ctx, &mut app, vec![key(egui::Key::Escape, egui::Modifiers::default())], 1.2),
            Outcome::EscapeConsumed);
        assert!(!app.show_help);
        let layout = layout(Rect::from_min_size(Pos2::ZERO, vec2(WIDTH, HEIGHT)));
        let mut time = 2.0;
        let menu_button = layout.breadcrumb_controls(false).menu.center();
        click(&ctx, &mut app, menu_button.x, menu_button.y, &mut time);
        assert_eq!(app.menu, Menu::More);
        let menu = app.menu_rect(layout);
        click(&ctx, &mut app, menu.center().x, menu.bottom() - 6.0 - MENU_ROW / 2.0, &mut time);
        assert!(app.show_help);
        assert_eq!(app.menu, Menu::None);
    }

    #[test]
    fn rotary_gain_is_one_undoable_gesture() {
        let (ctx, mut app) = ready();
        let layout = layout(Rect::from_min_size(Pos2::ZERO, vec2(WIDTH, HEIGHT)));
        let center = layout.knob_center(4);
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
    fn typed_reverb_values_use_percent_and_seconds() {
        let (ctx, mut app) = ready();
        let layout = layout(Rect::from_min_size(Pos2::ZERO, vec2(WIDTH, HEIGHT)));
        let mut time = 1.0;
        for (index, text) in [(0, "25%"), (1, "3.25s"), (2, "80%")] {
            let column = layout.parameter(index);
            let center = pos2(column.center().x, column.bottom() - VALUE_HEIGHT / 2.0);
            click(&ctx, &mut app, center.x, center.y, &mut time);
            time += 0.05;
            let modifiers = egui::Modifiers { ctrl: true, command: true, ..Default::default() };
            frame_with(&ctx, &mut app, vec![key(egui::Key::A, modifiers)], time, modifiers);
            time += 0.05;
            frame(&ctx, &mut app, vec![egui::Event::Text(text.into())], time);
            time += 0.05;
            frame(&ctx, &mut app, vec![key(egui::Key::Enter, egui::Modifiers::default())], time);
        }
        assert!((app.settings.reverb.mix - 0.25).abs() < 1e-4);
        assert!((app.settings.reverb.decay_seconds - 3.25).abs() < 1e-4);
        assert!((app.settings.reverb.tone - 0.8).abs() < 1e-4);
        let saved = serde_json::to_string(&app.settings).unwrap();
        assert_eq!(serde_json::from_str::<EqSettings>(&saved).unwrap(), app.settings);
    }

    fn ready_at_scale(scale: f32) -> (egui::Context, OurEq) {
        let (ctx, mut app) = ready();
        ctx.set_pixels_per_point(scale);
        // A zoom change replaces the first pass's screen rect with the previous
        // viewport scaled by the zoom ratio. Settle that pass, then register
        // hit regions at the real logical size before sending pointer events.
        frame(&ctx, &mut app, vec![], 0.0);
        frame(&ctx, &mut app, vec![], 0.05);
        assert_eq!(ctx.pixels_per_point(), scale);
        assert_eq!(ctx.screen_rect().size(), vec2(WIDTH, HEIGHT));
        (ctx, app)
    }

    #[test]
    fn reverb_knobs_edit_serializable_settings_and_undo_one_gesture() {
        for scale in [1.0, 1.25, 1.5, 2.0] {
            for index in 0..3 {
                let (ctx, mut app) = ready_at_scale(scale);
                let before = app.settings;
                let layout = layout(Rect::from_min_size(Pos2::ZERO, vec2(WIDTH, HEIGHT)));
                let center = layout.knob_center(index);
                frame(&ctx, &mut app, vec![move_to(center.x, center.y)], 1.0);
                frame(&ctx, &mut app, vec![button(center.x, center.y, true)], 1.05);
                for (step, offset) in [12.0, 24.0].into_iter().enumerate() {
                    frame(&ctx, &mut app, vec![move_to(center.x, center.y - offset)], 1.1 + step as f64 * 0.05);
                }
                frame(&ctx, &mut app, vec![button(center.x, center.y - 24.0, false)], 1.2);
                let changed = app.settings;
                match index {
                    0 => assert!(changed.reverb.mix > before.reverb.mix, "Mix drag at scale {scale}"),
                    1 => assert!(changed.reverb.decay_seconds > before.reverb.decay_seconds, "Decay drag at scale {scale}"),
                    _ => assert!(changed.reverb.tone > before.reverb.tone, "Tone drag at scale {scale}"),
                }
                assert_eq!(changed.bands, before.bands);
                let saved = serde_json::to_string(&changed).unwrap();
                let restored: EqSettings = serde_json::from_str(&saved).unwrap();
                assert_eq!(restored, changed, "knob settings must survive profile serialization");
                app.apply_undo();
                assert_eq!(app.settings, before);
                app.apply_redo();
                assert_eq!(app.settings, changed);
            }
        }
    }

    #[test]
    fn reverb_alt_drag_is_fine_and_bounded() {
        let drag = |fine, offset| {
            let (ctx, mut app) = ready();
            let layout = layout(Rect::from_min_size(Pos2::ZERO, vec2(WIDTH, HEIGHT)));
            let center = layout.knob_center(0);
            let modifiers = egui::Modifiers { alt: fine, ..Default::default() };
            frame_with(&ctx, &mut app, vec![move_to(center.x, center.y)], 1.0, modifiers);
            frame_with(&ctx, &mut app, vec![button(center.x, center.y, true)], 1.05, modifiers);
            frame_with(&ctx, &mut app, vec![move_to(center.x, center.y - offset)], 1.1, modifiers);
            app.settings.reverb.mix
        };
        let normal = drag(false, 24.0);
        let fine = drag(true, 24.0);
        assert!(fine > 0.0 && fine < normal);
        assert_eq!(drag(false, 10_000.0), 1.0);
        assert_eq!(drag(false, -10_000.0), 0.0);
    }

    #[test]
    fn station_2x_breadcrumb_reclaims_plot_height_without_overlapping_controls() {
        let scale = 2.0;
        let station = layout(Rect::from_min_size(Pos2::ZERO, vec2(WIDTH, HEIGHT)));
        assert_eq!(station.card.size() * scale, vec2(1040.0, 1192.0));
        assert_eq!(station.plot.size() * scale, vec2(970.0, 424.0));

        for width in [WIDTH, WIDTH - 28.0] {
            let layout = layout(Rect::from_min_size(Pos2::ZERO, vec2(width, HEIGHT)));
            let path = layout.breadcrumb_controls(true);
            let seats = [path.root, path.preset, path.band, path.solo.unwrap(),
                path.meters, path.outputs, path.toggle, path.menu];
            for seat in seats {
                assert!(layout.breadcrumb.contains_rect(seat));
                assert!(seat.width() * scale >= 64.0 && seat.height() * scale >= 44.0);
            }
            for pair in seats.windows(2) {
                assert!(pair[0].right() < pair[1].left(), "{pair:?}");
            }
            assert!(layout.breadcrumb.bottom() < layout.graph.top());
            assert!(layout.graph.bottom() < layout.quick_modes.top());
            assert!(layout.quick_modes.bottom() < layout.controls.top());
        }
    }

    #[test]
    fn tone_space_and_presets_have_separate_hit_regions() {
        for scale in [1.0, 1.25, 1.5, 2.0] {
            let (ctx, mut app) = ready_at_scale(scale);
            let layout = layout(Rect::from_min_size(Pos2::ZERO, vec2(WIDTH, HEIGHT)));
            let selector = layout.breadcrumb_controls(false).band;
            let columns = [3, 4, 5, 0, 1, 2].map(|i| layout.parameter(i));
            for pair in columns.windows(2) {
                assert!((pair[0].width() - pair[1].width()).abs() < 1e-4);
                assert!(pair[0].right() < pair[1].left());
                assert_eq!(pair[0].top(), pair[1].top());
                assert_eq!(pair[0].bottom(), pair[1].bottom());
            }
            for (index, column) in (0..6).map(|i| layout.parameter(i)).enumerate() {
                let center = layout.knob_center(index);
                assert_eq!(center.y, layout.knob_center(0).y);
                let hit = Rect::from_center_size(center, vec2(38.0, 38.0));
                assert!(column.contains_rect(hit));
                assert!(hit.bottom() <= column.bottom() - VALUE_HEIGHT);
            }
            let mut time = 1.0;
            let before = app.settings;
            let selected = app.selected;
            click(&ctx, &mut app, selector.center().x, selector.center().y, &mut time);
            assert_eq!(app.selected, (selected + 1) % BAND_COUNT, "selector click at scale {scale}");
            assert_eq!(app.settings, before, "selector must not apply the adjacent preset");
            assert_eq!(app.menu, Menu::None);
        }
    }

    #[test]
    fn fine_level_wheel_preserves_texture_and_physical_output() {
        let (ctx, mut app) = ready();
        app.settings.level_db = -20.0;
        let before = app.settings;
        let output = app.volume;
        let layout = layout(Rect::from_min_size(Pos2::ZERO, vec2(WIDTH, HEIGHT)));
        let modifiers = egui::Modifiers { alt: true, ..Default::default() };
        frame_with(&ctx, &mut app, vec![
            move_to(layout.level.center().x, layout.level.center().y),
            egui::Event::MouseWheel {
                unit: egui::MouseWheelUnit::Point, delta: vec2(0.0, 12.0), modifiers,
            },
        ], 1.0, modifiers);
        assert!((app.settings.level_db + 19.9).abs() < 1e-3);
        assert!(same_sound(&app.settings, &before));
        assert_eq!(app.volume, output);
    }

    #[test]
    fn output_fader_and_mute_leave_the_eq_and_trim_untouched() {
        let (ctx, mut app) = ready();
        app.settings.level_db = -11.5;
        app.settings.bands[2].gain_db = 4.0;
        app.history.reset(app.settings);
        let before = app.settings;
        let layout = layout(Rect::from_min_size(Pos2::ZERO, vec2(WIDTH, HEIGHT)));
        let at = |fraction: f32| pos2(layout.volume.left() + layout.volume.width() * fraction,
            layout.volume.center().y);
        let mut time = 1.0;
        click(&ctx, &mut app, layout.mute.center().x, layout.mute.center().y, &mut time);
        assert!(app.muted);
        click(&ctx, &mut app, at(0.40).x, at(0.40).y, &mut time);
        assert_eq!(app.volume, 0.40);
        let (start, end) = (at(0.40), at(0.67));
        frame(&ctx, &mut app, vec![button(start.x, start.y, true)], time + 0.1);
        frame(&ctx, &mut app, vec![move_to(end.x, end.y)], time + 0.15);
        frame(&ctx, &mut app, vec![button(end.x, end.y, false)], time + 0.2);
        assert_eq!(app.volume, 0.67);
        let fine = egui::Modifiers { alt: true, ..Default::default() };
        frame_with(&ctx, &mut app, vec![egui::Event::MouseWheel {
            unit: egui::MouseWheelUnit::Point, delta: vec2(0.0, -12.0), modifiers: fine,
        }], time + 0.25, fine);
        assert_eq!(app.volume, 0.66);
        frame(&ctx, &mut app, vec![key(egui::Key::ArrowRight, egui::Modifiers::default())],
            time + 0.3);
        assert_eq!(app.volume, 0.71);
        assert!(app.muted);
        time += 0.5;
        click(&ctx, &mut app, layout.mute.center().x, layout.mute.center().y, &mut time);
        assert!(!app.muted);
        assert_eq!(app.volume, 0.71);
        assert_eq!(app.settings, before);
    }

    #[test]
    fn clicking_the_preset_crumb_opens_the_presets_menu() {
        let (ctx, mut app) = ready();
        let layout = layout(Rect::from_min_size(pos2(0.0, 0.0), vec2(WIDTH, HEIGHT)));
        let mut time = 1.0;
        let button = layout.breadcrumb_controls(false).preset;
        click(&ctx, &mut app, button.center().x, button.center().y, &mut time);
        assert_eq!(app.menu, Menu::Presets);
        // The click that opened the menu must not also land on a row.
        assert!(app.text_entry == TextEntry::None);
        assert_eq!(app.preset_name, None);
    }

    #[test]
    fn account_status_does_not_inject_setup_prompts_into_the_equalizer() {
        for mutation in [false, true] {
            for connect_needed in [false, true] {
                let (_, mut app) = ready();
                let uri = "spotify:track:0000000000000000000000".to_string();
                app.spotify.song = Some(soloist::Song {
                    title: "Track".into(), artist: "Artist".into(), artwork: None,
                    uri: Some(uri.clone()),
                });
                app.heart_uri = Some(uri);
                app.heart_saved = mutation.then_some(false);
                let (sender, result) = std::sync::mpsc::channel();
                app.heart_request = Some(HeartRequest {
                    revision: app.heart_revision, mutation, result,
                });
                sender.send(Err(soloist::AccountError {
                    message: if connect_needed { "Connect Spotify in Music settings first." }
                        else { "Spotify is unavailable" }.into(),
                    connect_needed, mutation_may_have_applied: false,
                })).unwrap();
                app.poll_heart();
                if mutation {
                    assert_eq!(app.notice.as_ref().map(|(text, _)| text.as_str()),
                        Some(if connect_needed { "Liked Songs unavailable" } else { "Spotify is unavailable" }));
                } else {
                    assert!(app.notice.is_none(), "a passive account probe must not interrupt the EQ");
                }
                if connect_needed { assert_eq!(app.heart_saved, None); }
            }
        }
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
        let button = layout.breadcrumb_controls(false).preset;
        click(&ctx, &mut app, button.center().x, button.center().y, &mut time);
        frame(&ctx, &mut app, vec![], time + 0.05);
        let tab = OurEq::preset_tab(app.menu_rect(layout), 1).center();
        click(&ctx, &mut app, tab.x, tab.y, &mut time);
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
            assert_eq!(app.settings.level_db, 0.0);
            assert_eq!(app.volume, 0.31);
            assert!(app.muted);
        }
    }

    #[test]
    fn quick_modes_apply_in_one_click_without_changing_master_gain() {
        let (ctx, mut app) = ready_at_scale(2.0);
        let layout = layout(Rect::from_min_size(pos2(0.0, 0.0), vec2(WIDTH, HEIGHT)));
        app.volume = 0.31;
        app.muted = true;
        let mut time = 1.0;
        for (slot, (index, _)) in layout.mode_slots().into_iter().zip(QUICK_MODES) {
            click(&ctx, &mut app, slot.center().x, slot.center().y, &mut time);
            assert_eq!(app.settings.bands, app.presets[index].settings.bands);
            assert_eq!(app.preset_name.as_deref(), Some(app.presets[index].name.as_str()));
            assert_eq!(app.menu, Menu::None);
            assert_eq!(app.volume, 0.31);
            assert!(app.muted);
        }
        let selected = app.selected;
        frame(&ctx, &mut app, vec![key(egui::Key::Tab, Default::default())], time + 0.1);
        assert_eq!(app.selected, (selected + 1) % BAND_COUNT);
    }

    #[test]
    fn editing_a_preset_removes_its_selected_marker() {
        let (_, mut app) = ready();
        app.apply_preset(1);
        app.menu = Menu::Presets;
        assert!(app.menu_rows().iter().any(|row| row.checked));
        app.settings.reverb.mix = 0.3;
        assert!(!app.menu_rows().iter().any(|row| row.checked));
        assert!(!app.saved_preset("Bass Lift"));
    }

    #[test]
    fn analyzer_input_output_switch_does_not_change_the_sound_or_master() {
        let (ctx, mut app) = ready();
        app.settings.bands[0].gain_db = 6.0;
        app.settings.reverb.mix = 0.3;
        let before = app.settings;
        let volume = app.volume;
        let muted = app.muted;
        let mut time = 1.0;
        let opposite = if before.analyze == Analysis::Pre { Analysis::Post } else { Analysis::Pre };
        for expected in [opposite, before.analyze] {
            app.menu = Menu::More;
            time += 0.05;
            frame(&ctx, &mut app, vec![], time);
            let label = if expected == Analysis::Post { "Spectrum: After Master" }
                else { "Spectrum: Before Master" };
            let row = app.menu_rows_drawn.iter().find(|(_, text)| text == label)
                .map(|(rect, _)| *rect).expect("spectrum source is reachable in Menu");
            click(&ctx, &mut app, row.center().x, row.center().y, &mut time);
            assert_eq!(app.settings.analyze, expected);
            assert!(same_sound(&app.settings, &before));
            assert_eq!(app.volume, volume);
            assert_eq!(app.muted, muted);
        }
    }

    #[test]
    fn empty_saved_library_keeps_save_accessible_and_factory_management_disabled() {
        let (ctx, mut app) = ready();
        app.presets.truncate(app.builtin_count);
        app.apply_preset(1);
        app.menu = Menu::Presets;
        app.preset_group = PresetGroup::Saved;
        let layout = layout(Rect::from_min_size(Pos2::ZERO, vec2(WIDTH, HEIGHT)));
        let rect = app.menu_rect(layout);
        frame(&ctx, &mut app, vec![], 1.0);
        assert!(app.menu_rows_drawn.is_empty());
        let mut time = 1.1;
        click(&ctx, &mut app, rect.left() + 60.0, rect.bottom() - 26.0, &mut time);
        assert_eq!(app.menu, Menu::PresetActions);
        assert!(app.text_entry == TextEntry::Save);
        assert!(app.menu_rows().iter().filter(|row| matches!(row.choice,
            Some(Choice::Rename | Choice::Delete | Choice::Export))).all(|row| !row.enabled));
        assert_eq!(frame(&ctx, &mut app,
            vec![key(egui::Key::Escape, egui::Modifiers::default())], time + 0.1),
            Outcome::EscapeConsumed);
        assert_eq!(app.menu, Menu::None);
        assert!(app.text_entry == TextEntry::None);
    }

    #[test]
    fn a_large_saved_library_scrolls_without_covering_management_controls() {
        let (ctx, mut app) = ready();
        for index in 0..40 {
            app.presets.push(Preset::new(&format!("Session {index:02}"), EqSettings::flat()));
        }
        app.preset_group = PresetGroup::Saved;
        app.menu = Menu::Presets;
        let layout = layout(Rect::from_min_size(Pos2::ZERO, vec2(WIDTH, HEIGHT)));
        let rect = app.menu_rect(layout);
        frame(&ctx, &mut app, vec![], 1.0);
        let pointer = pos2(rect.center().x, rect.top() + 100.0);
        for step in 0..12 {
            frame(&ctx, &mut app, vec![move_to(pointer.x, pointer.y), egui::Event::MouseWheel {
                unit: egui::MouseWheelUnit::Point,
                delta: vec2(0.0, -200.0),
                modifiers: egui::Modifiers::default(),
            }], 1.1 + step as f64 * 0.1);
        }
        let last = app.menu_rows_drawn.iter().find(|(_, label)| label == "Session 39")
            .map(|(rect, _)| *rect).expect("last saved sound is reachable");
        assert!(last.bottom() <= rect.bottom() - 54.0);
        let mut time = 3.0;
        click(&ctx, &mut app, last.center().x, last.center().y, &mut time);
        assert_eq!(app.preset_name.as_deref(), Some("Session 39"));
        assert_eq!(app.menu, Menu::None);
    }

    #[test]
    fn cached_curve_follows_edits_solo_selection_and_sample_rate() {
        let (_, mut app) = ready();
        app.apply_preset(1);
        for rate in [44_100.0, 48_000.0, 96_000.0] {
            for solo in [None, Some(1)] {
                app.settings.solo = solo;
                app.response.update(&app.settings, rate);
                for index in [0, 80, 160, 240, 399] {
                    let freq = FREQ_MIN * (index as f32 / 399.0 * (FREQ_MAX / FREQ_MIN).ln()).exp();
                    let expected = app.settings.bands.iter().enumerate()
                        .filter(|(index, _)| solo.is_none_or(|solo| solo == *index))
                        .map(|(_, band)| band.magnitude_db(freq, rate)).sum::<f32>();
                    assert!((app.response.curve[index] - expected).abs() < 1e-4);
                }
            }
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
    fn level_drag_is_grab_relative_and_survives_bypass_and_texture_history() {
        let (ctx, mut app) = ready();
        let layout = layout(Rect::from_min_size(Pos2::ZERO, vec2(WIDTH, HEIGHT)));
        app.set_level(-30.0);
        let physical = app.volume;
        let start = pos2(layout.level.right(), layout.level.center().y);
        frame(&ctx, &mut app, vec![move_to(start.x, start.y)], 1.0);
        frame(&ctx, &mut app, vec![button(start.x, start.y, true)], 1.05);
        assert_eq!(app.settings.level_db, -30.0);
        let end = start - vec2(layout.level.width() * 0.1, 0.0);
        frame(&ctx, &mut app, vec![move_to(end.x, end.y)], 1.1);
        frame(&ctx, &mut app, vec![button(end.x, end.y, false)], 1.15);
        assert!((app.settings.level_db + 36.0).abs() < 0.01);
        let before = app.settings;
        frame(&ctx, &mut app, vec![
            move_to(layout.level.center().x, layout.level.center().y + 14.0),
            egui::Event::MouseWheel { unit: egui::MouseWheelUnit::Point,
                delta: vec2(0.0, 12.0), modifiers: egui::Modifiers::default() },
        ], 1.2);
        assert_eq!(app.settings, before, "the output meter is not a second gain control");
        app.toggle_bypass();
        app.apply_preset(1);
        app.settings.reverb.mix = 0.3;
        app.commit(false);
        app.toggle_compare();
        assert_eq!(app.settings.reverb.mix, 0.0);
        app.set_level(-42.0);
        app.toggle_compare();
        assert_eq!(app.settings.reverb.mix, 0.3);
        app.apply_undo();
        app.apply_redo();
        assert_eq!(app.settings.level_db, -42.0);
        assert_eq!(app.volume, physical);
        app.reset_shape();
        assert_eq!(app.settings.level_db, -42.0);
    }

    #[test]
    fn level_fader_reaches_silence_and_unity_at_fractional_scales() {
        for scale in [1.0, 1.25, 1.5, 2.0] {
            let (ctx, mut app) = ready_at_scale(scale);
            let layout = layout(Rect::from_min_size(Pos2::ZERO, vec2(WIDTH, HEIGHT)));
            let mut time = 1.0;
            for (x, expected) in [(layout.level.left(), LEVEL_MIN_DB), (layout.level.right(), LEVEL_MAX_DB)] {
                let y = layout.level.center().y;
                let start = layout.level.left() + layout.level.width()
                    * (app.settings.level_db - LEVEL_MIN_DB) / (LEVEL_MAX_DB - LEVEL_MIN_DB);
                frame(&ctx, &mut app, vec![move_to(start, y)], time);
                time += 0.05;
                frame(&ctx, &mut app, vec![button(start, y, true)], time);
                time += 0.05;
                frame(&ctx, &mut app, vec![move_to(x, y)], time);
                time += 0.05;
                frame(&ctx, &mut app, vec![button(x, y, false)], time);
                time += 0.05;
                assert!((app.settings.level_db - expected).abs() < 0.01);
            }
        }
    }

    #[test]
    fn graph_and_keyboard_edits_are_available_without_a_mode_switch() {
        let (ctx, mut app) = ready();
        let layout = layout(Rect::from_min_size(Pos2::ZERO, vec2(WIDTH, HEIGHT)));
        let start = node_position(layout.plot, &app.settings.bands[3]);
        frame(&ctx, &mut app, vec![move_to(start.x, start.y), button(start.x, start.y, true)], 1.0);
        frame(&ctx, &mut app, vec![move_to(start.x, start.y - 20.0)], 1.05);
        frame(&ctx, &mut app, vec![button(start.x, start.y - 20.0, false)], 1.1);
        assert!(app.settings.bands[3].gain_db > 0.0);
        let gain = app.settings.bands[3].gain_db;
        frame(&ctx, &mut app, vec![key(egui::Key::ArrowUp, Default::default())], 1.2);
        assert!(app.settings.bands[3].gain_db > gain);
        frame(&ctx, &mut app, vec![key(egui::Key::Tab, Default::default())], 1.3);
        assert_eq!(app.selected, 4);
        frame(&ctx, &mut app, vec![key(egui::Key::S, Default::default())], 1.4);
        assert_eq!(app.settings.solo, Some(4));
        frame(&ctx, &mut app, vec![key(egui::Key::Num2, Default::default())], 1.5);
        assert_eq!(app.settings.bands[4].kind, BandKind::ALL[1]);
        assert!(app.settings.bands[3].gain_db > 0.0);
    }

    #[test]
    fn music_rows_do_not_overlap_each_other_or_the_original_eq_workspace() {
        let layout = layout(Rect::from_min_size(Pos2::ZERO, vec2(WIDTH, HEIGHT)));
        assert!(layout.plot.height() >= 138.0, "retain at least the original editing area");
        let music = layout.music_controls();
        let regions = [
            music.artwork, music.queue[0], music.queue[1], music.previous, music.play,
            music.next, music.restart, music.heart, music.back, music.forward,
            music.refresh, music.play_selected,
        ];
        for (index, region) in regions.iter().enumerate() {
            assert!(layout.music.contains_rect(*region));
            assert!(region.bottom() < layout.mixer.top());
            for other in &regions[index + 1..] {
                assert!(!region.intersect(*other).is_positive(), "{region:?} overlaps {other:?}");
            }
        }
        for cover in [music.artwork, music.queue[0], music.queue[1]] {
            assert_eq!(cover.size(), vec2(68.0, 68.0));
        }
        assert!(!layout.mixer.intersect(limiter_rect(layout)).is_positive());
    }

    #[test]
    fn pending_playback_does_not_flash_the_control_cluster() {
        let (_, mut app) = ready();
        let uri = "spotify:track:0000000000000000000001";
        app.spotify = soloist::State {
            logged_in: true, active: true, playing: true, track: Some("Current".into()),
            queue: vec![soloist::Song {
                title: "Next".into(), artist: "Artist".into(), artwork: None, uri: Some(uri.into()),
            }], ..Default::default()
        };
        app.queue_selection = Some(uri.into());
        let before = render(&mut app, WIDTH as usize, HEIGHT as usize);
        app.spotify_pending = true;
        let pending = render(&mut app, WIDTH as usize, HEIGHT as usize);
        let music = layout(Rect::from_min_size(Pos2::ZERO, vec2(WIDTH, HEIGHT))).music;
        for y in music.top() as usize..music.bottom() as usize {
            let range = (y * before.width + music.left() as usize) * 4
                ..(y * before.width + music.right() as usize) * 4;
            assert_eq!(before.pixels[range.clone()], pending.pixels[range],
                "pending feedback changed unrelated control pixels on row {y}");
        }
        assert!(app.transport_action(0).is_none(), "pending commands still serialize");
    }

    #[test]
    fn player_controls_appear_only_when_they_can_act() {
        let (_, mut app) = ready();
        let song = |n: u8| soloist::Song { title: format!("Song {n}"), artist: "Artist".into(),
            artwork: None, uri: Some(format!("spotify:track:00000000000000000000{n:02}")) };
        // Offline: setup is the only control, no dead transport.
        let parts = app.music_parts();
        assert_eq!(parts.stage, MusicStage::Offline);
        assert!(parts.setup);
        assert!(!parts.play && !parts.skip && !parts.restart && !parts.heart
            && !parts.queue && !parts.queue_nav && !parts.play_selected);
        // Running with a key but not chosen in Spotify yet: still setup only.
        app.spotify = soloist::State { installed: true, running: true, ..Default::default() };
        let parts = app.music_parts();
        assert_eq!(parts.stage, MusicStage::Pairing);
        assert!(parts.setup && !parts.play && !parts.queue);
        // Linked with nothing loaded here: Play is the only transport.
        app.spotify = soloist::State { logged_in: true, queue: vec![song(1)], ..Default::default() };
        let parts = app.music_parts();
        assert_eq!(parts.stage, MusicStage::Idle);
        assert!(!parts.setup);
        assert!(parts.play && parts.queue && !parts.skip && !parts.restart && !parts.heart);
        assert!(!parts.queue_nav, "two or fewer queued tracks need no paging");
        assert!(!parts.play_selected, "nothing selected, nothing to play");
        // A loaded track: the full transport around play/pause.
        app.spotify.active = true;
        app.spotify.track = Some("Current".into());
        app.spotify.queue = vec![song(1), song(2), song(3)];
        app.queue_selection = Some("spotify:track:0000000000000000000002".into());
        let parts = app.music_parts();
        assert_eq!(parts.stage, MusicStage::Track);
        assert!(parts.play && parts.skip && parts.restart && parts.queue_nav && parts.play_selected);
        assert!(!parts.heart, "the heart waits until its saved state is known");
        app.heart_saved = Some(false);
        assert!(app.music_parts().heart);
        // An in-flight command never changes the arrangement.
        app.spotify_pending = true;
        assert_eq!(app.music_parts(), MusicParts { heart: true, ..parts });
    }

    #[test]
    fn queue_cards_select_without_transport_and_offline_selection_cannot_play() {
        let (ctx, mut app) = ready();
        app.spotify = soloist::State { logged_in: true, active: true, playing: true,
            track: Some("Current".into()), queue: vec![soloist::Song {
                title: "Next".into(), artist: "Artist".into(), artwork: None,
                uri: Some("spotify:track:0000000000000000000001".into()),
            }], ..Default::default() };
        let layout = layout(Rect::from_min_size(Pos2::ZERO, vec2(WIDTH, HEIGHT)));
        let card = layout.music_controls().queue[0];
        let mut time = 1.0;
        click(&ctx, &mut app, card.center().x, card.center().y, &mut time);
        assert_eq!(app.selected_queue_uri(), Some("spotify:track:0000000000000000000001"));
        assert_eq!(app.spotify.track.as_deref(), Some("Current"));
        assert!(app.spotify.playing);
        assert!(!app.spotify_pending);
        app.spotify.queue_error = Some("Queue unavailable".into());
        assert!(app.selected_queue_uri().is_none());
        app.spotify.queue_error = None;
        app.spotify.logged_in = false;
        assert!(app.selected_queue_uri().is_none());
        app.spotify.logged_in = true;
        app.spotify.queue.clear();
        assert!(app.selected_queue_uri().is_none(), "a removed queue item cannot be played");
    }

    #[test]
    fn stale_artwork_reply_stays_keyed_to_its_original_song() {
        let (ctx, mut app) = ready();
        let (sender, receiver) = std::sync::mpsc::channel();
        app.art_request = Some(("https://old.example/cover".into(), receiver));
        app.spotify.song = Some(soloist::Song { title: "New".into(), artist: "Artist".into(),
            uri: None, artwork: Some("https://new.example/cover".into()) });
        sender.send(Some(egui::ColorImage::new([1, 1], Color32::RED))).unwrap();
        app.poll_artwork(&ctx);
        assert!(app.art_request.is_none());
        assert!(app.artwork.iter().any(|(url, image)| url == "https://old.example/cover" && image.is_some()));
        assert!(!app.artwork.iter().any(|(url, _)| url == "https://new.example/cover"));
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
        assert_eq!(level_text(LEVEL_MIN_DB), "Silence");
        assert_eq!(level_text(-12.5), "-12.5 dB");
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
