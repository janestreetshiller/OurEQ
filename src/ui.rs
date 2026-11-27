//! The interface: one frameless panel that reads as a hardware equalizer.

use crate::audio::{self, AudioEngine, Frame};
use crate::dsp::preset::{Preset, builtin_presets};
use crate::dsp::{BAND_COUNT, Band, EqSettings, FREQ_MAX, FREQ_MIN, TRIM_LIMIT};
use eframe::egui::{
    self, Align2, Color32, FontFamily, FontId, Mesh, Pos2, Rect, Response, Rounding, Sense, Shape,
    Stroke, pos2, vec2,
};
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

const OUTER: Color32 = Color32::from_rgb(0x08, 0x07, 0x06);
const CARD_TOP: Color32 = Color32::from_rgb(0x18, 0x15, 0x12);
const CARD_BOTTOM: Color32 = Color32::from_rgb(0x0C, 0x0B, 0x09);
const WELL: Color32 = Color32::from_rgb(0x0A, 0x09, 0x08);
const HAIRLINE: Color32 = Color32::from_rgb(0x2A, 0x25, 0x1F);
const INK: Color32 = Color32::from_rgb(0xF4, 0xF1, 0xEA);
const MUTED: Color32 = Color32::from_rgb(0x95, 0x8E, 0x83);
const FAINT: Color32 = Color32::from_rgb(0x64, 0x5E, 0x55);
const ACCENT: Color32 = Color32::from_rgb(0xF1, 0x7B, 0x33);
const ACCENT_BRIGHT: Color32 = Color32::from_rgb(0xFF, 0x9D, 0x5B);
const DB_SPAN: f32 = 18.0;
const CURVE_POINTS: usize = 240;
const GRID_HZ: [f32; 10] = [
    20.0, 50.0, 100.0, 200.0, 500.0, 1_000.0, 2_000.0, 5_000.0, 10_000.0, 20_000.0,
];
const GRID_DB: [f32; 7] = [18.0, 12.0, 6.0, 0.0, -6.0, -12.0, -18.0];

fn plex(size: f32) -> FontId {
    FontId::new(size, FontFamily::Name("plex".into()))
}
fn plex_medium(size: f32) -> FontId {
    FontId::new(size, FontFamily::Name("plex-medium".into()))
}
fn plex_semibold(size: f32) -> FontId {
    FontId::new(size, FontFamily::Name("plex-semibold".into()))
}

fn alpha(color: Color32, value: f32) -> Color32 {
    Color32::from_rgba_unmultiplied(
        color.r(),
        color.g(),
        color.b(),
        (value.clamp(0.0, 1.0) * 255.0) as u8,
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
    graph: Rect,
    plot: Rect,
    readout: Rect,
    presets: Rect,
    footer: Rect,
    trim: Rect,
    meter: Rect,
}

fn layout(rect: Rect) -> Layout {
    let card = rect.shrink(7.0);
    let inner = card.shrink2(vec2(18.0, 16.0));
    let header = Rect::from_min_size(inner.min, vec2(inner.width(), 36.0));
    let footer = Rect::from_min_size(
        pos2(inner.left(), inner.bottom() - 26.0),
        vec2(inner.width(), 26.0),
    );
    let available = (footer.top() - 16.0 - (header.bottom() + 12.0) - 22.0 - 12.0 - 24.0 - 14.0).max(240.0);
    let graph_height = available;
    let graph = Rect::from_min_size(
        pos2(inner.left(), header.bottom() + 12.0),
        vec2(inner.width(), graph_height),
    );
    let readout = Rect::from_min_size(
        pos2(inner.left(), graph.bottom() + 12.0),
        vec2(inner.width(), 22.0),
    );
    let presets = Rect::from_min_size(
        pos2(inner.left(), readout.bottom() + 14.0),
        vec2(inner.width(), 24.0),
    );
    let plot = Rect::from_min_max(
        pos2(graph.left() + 42.0, graph.top() + 16.0),
        pos2(graph.right() - 16.0, graph.bottom() - 26.0),
    );
    let trim = Rect::from_min_size(pos2(footer.left() + 76.0, footer.center().y - 8.0), vec2(132.0, 16.0));
    let meter = Rect::from_min_size(pos2(footer.right() - 108.0, footer.center().y - 2.0), vec2(108.0, 4.0));
    Layout {
        card,
        header,
        graph,
        plot,
        readout,
        presets,
        footer,
        trim,
        meter,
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
    let y = plot_y(plot, gain).clamp(plot.top() + 9.0, plot.bottom() - 9.0);
    pos2(plot_x(plot, band.freq), y)
}

fn hit_node(plot: Rect, settings: &EqSettings, position: Pos2) -> Option<usize> {
    settings
        .bands
        .iter()
        .enumerate()
        .map(|(index, band)| (index, node_position(plot, band).distance(position)))
        .filter(|(_, distance)| *distance <= 17.0)
        .min_by(|left, right| left.1.total_cmp(&right.1))
        .map(|(index, _)| index)
}

fn preset_directory() -> PathBuf {
    audio::data_directory().join("presets")
}

fn saved_presets() -> Vec<Preset> {
    let Ok(entries) = fs::read_dir(preset_directory()) else {
        return Vec::new();
    };
    let mut saved: Vec<Preset> = entries
        .flatten()
        .filter(|entry| entry.path().extension().is_some_and(|extension| extension == "json"))
        .filter_map(|entry| {
            let name = entry.path().file_stem()?.to_string_lossy().to_string();
            let text = fs::read_to_string(entry.path()).ok()?;
            let settings: EqSettings = serde_json::from_str(&text).ok()?;
            Some(Preset {
                name,
                settings: settings.sanitized(),
            })
        })
        .collect();
    saved.sort_by_key(|preset| preset.name.to_lowercase());
    saved
}

pub struct OurEq {
    engine: Option<AudioEngine>,
    settings: EqSettings,
    frame: Frame,
    presets: Vec<Preset>,
    selected: usize,
    hovered: Option<usize>,
    dragging: Option<usize>,
    dragging_trim: bool,
    hovered_position: Option<Pos2>,
    active_preset: Option<String>,
    startup_error: Option<String>,
    toggle: Arc<AtomicBool>,
    quit: Arc<AtomicBool>,
    visible: bool,
}

impl OurEq {
    pub fn new(engine: Option<AudioEngine>, settings: EqSettings, error: Option<String>) -> Self {
        let mut presets = builtin_presets();
        presets.extend(saved_presets());
        Self {
            engine,
            settings: settings.sanitized(),
            frame: Frame::default(),
            presets,
            selected: 3,
            hovered: None,
            dragging: None,
            dragging_trim: false,
            hovered_position: None,
            active_preset: None,
            startup_error: error,
            toggle: Arc::new(AtomicBool::new(false)),
            quit: Arc::new(AtomicBool::new(false)),
            visible: true,
        }
    }

    pub fn bind_control(&mut self, toggle: Arc<AtomicBool>) {
        self.toggle = toggle;
    }

    pub fn bind_quit(&mut self, quit: Arc<AtomicBool>) {
        self.quit = quit;
    }

    pub fn engine_owned(&mut self) -> Option<&mut AudioEngine> {
        self.engine.as_mut()
    }

    fn sample_rate(&self) -> f32 {
        audio::RATE as f32
    }

    fn commit(&mut self) {
        self.settings.sanitize();
        if let Some(engine) = &mut self.engine {
            engine.apply(self.settings);
        }
        self.active_preset = None;
    }

    fn apply_preset(&mut self, preset: &Preset) {
        self.settings = preset.settings.sanitized();
        self.active_preset = Some(preset.name.clone());
        if let Some(engine) = &mut self.engine {
            engine.apply(self.settings);
        }
    }

    fn preset_rects(&self, painter: &egui::Painter, layout: Layout) -> Vec<(Rect, usize)> {
        let mut hits = Vec::new();
        let mut x = layout.presets.left() + 62.0;
        for (index, preset) in self.presets.iter().enumerate() {
            let galley = painter.layout_no_wrap(preset.name.clone(), plex_medium(10.5), MUTED);
            let width = galley.size().x + 18.0;
            if x + width > layout.presets.right() {
                break;
            }
            hits.push((Rect::from_min_size(pos2(x, layout.presets.top()), vec2(width, 22.0)), index));
            x += width + 6.0;
        }
        hits
    }

    fn button_rects(layout: Layout) -> Vec<(Rect, &'static str)> {
        let row = layout.header;
        let mut right = row.right();
        let mut buttons = Vec::new();
        for key in ["flat", "bypass"] {
            let width = if key == "bypass" { 62.0 } else { 46.0 };
            let rect = Rect::from_min_size(pos2(right - width, row.center().y - 12.0), vec2(width, 24.0));
            buttons.push((rect, key));
            right = rect.left() - 8.0;
        }
        buttons
    }

    fn input(
        &mut self,
        ctx: &egui::Context,
        layout: Layout,
        graph: &Response,
        header: &Response,
        presets: &[(Rect, usize)],
    ) {
        if header.dragged() {
            ctx.send_viewport_cmd(egui::ViewportCommand::StartDrag);
        }

        let pointer = ctx.input(|input| input.pointer.hover_pos());
        self.hovered_position = pointer.filter(|position| layout.plot.contains(*position));
        let clicked = ctx.input(|input| input.pointer.primary_clicked());
        let scroll = ctx.input(|input| input.raw_scroll_delta.y);

        self.hovered = pointer
            .filter(|position| layout.plot.contains(*position))
            .and_then(|position| hit_node(layout.plot, &self.settings, position));

        if let Some(position) = pointer {
            if graph.double_clicked()
                && let Some(index) = self.hovered
            {
                let mut band = self.settings.bands[index];
                band.gain_db = 0.0;
                self.settings.bands[index] = band;
                self.commit();
            }
            if graph.drag_started()
                && let Some(index) = self.hovered
            {
                self.selected = index;
                self.dragging = Some(index);
            }
            if let Some(index) = self.dragging
                && graph.dragged()
            {
                let mut band = self.settings.bands[index];
                band.freq = plot_freq(layout.plot, position.x);
                if band.kind.uses_gain() {
                    band.gain_db = plot_db(layout.plot, position.y);
                }
                band.sanitize();
                self.settings.bands[index] = band;
                self.commit();
            }
            if self.hovered.is_some() && scroll.abs() > 0.1 {
                let index = self.hovered.unwrap_or(self.selected);
                let mut band = self.settings.bands[index];
                band.q = if scroll > 0.0 { band.q * 1.08 } else { band.q / 1.08 };
                band.sanitize();
                self.settings.bands[index] = band;
                self.commit();
            }
            if clicked {
                for (rect, action) in Self::button_rects(layout) {
                    if rect.contains(position) {
                        match action {
                            "flat" => {
                                self.settings = EqSettings::flat();
                                self.active_preset = Some("Flat".into());
                                self.commit();
                            }
                            "bypass" => {
                                self.settings.bypass = !self.settings.bypass;
                                self.commit();
                            }
                            _ => {}
                        }
                    }
                }
                for (rect, index) in presets {
                    if rect.contains(position)
                        && let Some(preset) = self.presets.get(*index).cloned()
                    {
                        self.apply_preset(&preset);
                    }
                }
                if layout.trim.contains(position) {
                    self.dragging_trim = true;
                }
            }
        }
        if graph.drag_stopped() {
            self.dragging = None;
        }
        if self.dragging_trim {
            if ctx.input(|input| input.pointer.primary_down()) {
                if let Some(position) = pointer {
                    let ratio = ((position.x - layout.trim.left()) / layout.trim.width()).clamp(0.0, 1.0);
                    self.settings.trim_db = ratio * 2.0 * TRIM_LIMIT - TRIM_LIMIT;
                    self.commit();
                }
            } else {
                self.dragging_trim = false;
            }
        }
    }

    fn draw(&self, ui: &mut egui::Ui, layout: Layout, presets: &[(Rect, usize)], buttons: &[(Rect, &'static str)]) {
        let painter = ui.painter().clone();
        painter.rect_filled(Rect::EVERYTHING, Rounding::ZERO, OUTER);
        gradient(&painter, layout.card, CARD_TOP, CARD_BOTTOM);
        painter.rect_stroke(
            layout.card.shrink(0.5),
            Rounding::same(22.0),
            Stroke::new(1.0, alpha(Color32::WHITE, 0.06)),
        );
        painter.line_segment(
            [
                pos2(layout.card.left() + 26.0, layout.card.top() + 1.0),
                pos2(layout.card.right() - 26.0, layout.card.top() + 1.0),
            ],
            Stroke::new(1.0, alpha(Color32::WHITE, 0.05)),
        );

        let row = layout.header;
        painter.circle_filled(pos2(row.left() + 4.0, row.center().y - 5.0), 3.5, ACCENT);
        painter.text(
            pos2(row.left() + 15.0, row.center().y - 10.0),
            Align2::LEFT_CENTER,
            "OurEQ",
            plex_semibold(17.0),
            INK,
        );
        let device = self
            .engine
            .as_ref()
            .map(|engine| audio::describe_device(engine.target_name()))
            .unwrap_or_else(|| "No output device".into());
        painter.text(
            pos2(row.left() + 16.0, row.center().y + 9.0),
            Align2::LEFT_CENTER,
            device,
            plex(10.5),
            FAINT,
        );
        for (rect, action) in buttons {
            let active = *action == "bypass" && self.settings.bypass;
            let hovered = ui.rect_contains_pointer(*rect);
            let fill = if active {
                ACCENT
            } else if hovered {
                alpha(Color32::WHITE, 0.12)
            } else {
                alpha(Color32::WHITE, 0.05)
            };
            painter.rect_filled(*rect, Rounding::same(12.0), fill);
            painter.text(
                rect.center(),
                Align2::CENTER_CENTER,
                if *action == "flat" { "Flat" } else { "Bypass" },
                plex_medium(11.0),
                if active {
                    Color32::from_rgb(0x16, 0x0F, 0x0A)
                } else if hovered {
                    INK
                } else {
                    MUTED
                },
            );
        }

        self.draw_graph(&painter, layout);
        self.draw_readout(&painter, layout);
        self.draw_presets(&painter, presets, layout);
        self.draw_footer(&painter, layout);

        if self.engine.is_none() {
            self.draw_startup_error(&painter, layout);
        } else if self.settings.bypass {
            painter.text(
                pos2(layout.graph.right() - 14.0, layout.graph.top() + 12.0),
                Align2::RIGHT_TOP,
                "BYPASSED",
                plex_medium(9.5),
                ACCENT,
            );
        }
    }

    fn draw_spectrum(&self, painter: &egui::Painter, plot: Rect) {
        let bands = &self.frame.bands;
        if bands.len() < 2 || bands.iter().all(|band| *band <= -95.0) {
            return;
        }
        let step = plot.width() / (bands.len() - 1) as f32;
        let baseline = plot.bottom();
        let height_for = |level: f32| -> f32 {
            let ratio = ((level + 60.0) / 60.0).clamp(0.0, 1.0);
            ratio * plot.height()
        };
        let mut mesh = Mesh::default();
        let mut tops = Vec::with_capacity(bands.len());
        for (index, level) in bands.iter().enumerate() {
            let x = plot.left() + index as f32 * step;
            let y = baseline - height_for(*level);
            tops.push(pos2(x, y));
            mesh.colored_vertex(pos2(x, y), alpha(ACCENT_BRIGHT, 0.18));
            mesh.colored_vertex(pos2(x, baseline), alpha(ACCENT, 0.0));
        }
        for index in 0..bands.len() - 1 {
            let base = (index * 2) as u32;
            mesh.add_triangle(base, base + 1, base + 2);
            mesh.add_triangle(base + 1, base + 3, base + 2);
        }
        painter.add(Shape::mesh(mesh));
        painter.add(Shape::line(tops.clone(), Stroke::new(1.2, alpha(ACCENT_BRIGHT, 0.42))));
    }

    fn draw_crosshair(&self, painter: &egui::Painter, plot: Rect, pointer: Pos2) {
        if !plot.contains(pointer) {
            return;
        }
        let freq = plot_freq(plot, pointer.x);
        let gain = self.settings.magnitude_db(freq, self.sample_rate());
        painter.line_segment(
            [pos2(pointer.x, plot.top()), pos2(pointer.x, plot.bottom())],
            Stroke::new(1.0, alpha(Color32::WHITE, 0.07)),
        );
        let y = plot_y(plot, gain);
        painter.circle_filled(pos2(pointer.x, y), 2.6, alpha(INK, 0.75));
        let label = if freq >= 1_000.0 {
            format!("{:.2} kHz", freq / 1_000.0)
        } else {
            format!("{freq:.0} Hz")
        };
        painter.text(
            pos2(plot.right() - 2.0, plot.top() + 8.0),
            Align2::RIGHT_TOP,
            format!("{label}   {gain:+.1} dB"),
            plex(9.5),
            FAINT,
        );
    }

    fn draw_graph(&self, painter: &egui::Painter, layout: Layout) {
        let plot = layout.plot;
        gradient(
            painter,
            layout.graph,
            Color32::from_rgb(0x0C, 0x0B, 0x0A),
            WELL,
        );
        painter.rect_stroke(
            layout.graph.shrink(0.5),
            Rounding::same(16.0),
            Stroke::new(1.0, alpha(Color32::WHITE, 0.05)),
        );

        for freq in GRID_HZ {
            let x = plot_x(plot, freq);
            let major = matches!(freq, 100.0 | 1_000.0 | 10_000.0);
            painter.line_segment(
                [pos2(x, plot.top()), pos2(x, plot.bottom())],
                Stroke::new(1.0, alpha(Color32::WHITE, if major { 0.075 } else { 0.035 })),
            );
            let label = if freq >= 1_000.0 {
                format!("{:.0}k", freq / 1_000.0)
            } else {
                format!("{freq:.0}")
            };
            painter.text(
                pos2(x, layout.graph.bottom() - 6.0),
                Align2::CENTER_BOTTOM,
                label,
                plex(9.5),
                FAINT,
            );
        }

        for db in GRID_DB {
            let y = plot_y(plot, db);
            if db == 0.0 {
                let mut x = plot.left();
                while x < plot.right() {
                    painter.line_segment(
                        [pos2(x, y), pos2((x + 4.0).min(plot.right()), y)],
                        Stroke::new(1.0, alpha(Color32::WHITE, 0.10)),
                    );
                    x += 9.0;
                }
            } else {
                painter.line_segment(
                    [pos2(plot.left(), y), pos2(plot.right(), y)],
                    Stroke::new(1.0, alpha(Color32::WHITE, 0.035)),
                );
            }
            painter.text(
                pos2(layout.graph.left() + 11.0, y),
                Align2::LEFT_CENTER,
                format!("{db:+.0}"),
                plex(9.5),
                if db == 0.0 { MUTED } else { FAINT },
            );
        }

        self.draw_spectrum(painter, plot);

        let settings = self.settings;
        let points: Vec<Pos2> = (0..CURVE_POINTS)
            .map(|index| {
                let ratio = index as f32 / (CURVE_POINTS - 1) as f32;
                let freq = FREQ_MIN * (ratio * (FREQ_MAX / FREQ_MIN).ln()).exp();
                pos2(
                    plot_x(plot, freq),
                    plot_y(plot, settings.magnitude_db(freq, self.sample_rate())),
                )
            })
            .collect();

        if !settings.bypass {
            let baseline = plot_y(plot, 0.0);
            for pair in points.chunks(2) {
                let (from, to) = (pair[0], pair[pair.len() - 1]);
                if (from.y - baseline).abs() < 0.5 && (to.y - baseline).abs() < 0.5 {
                    continue;
                }
                let rect = Rect::from_min_max(
                    pos2(from.x, from.y.min(baseline)),
                    pos2(to.x.max(from.x + 1.0), from.y.max(baseline)),
                );
                painter.rect_filled(rect, Rounding::ZERO, alpha(ACCENT, 0.05));
            }
        }

        for (width, alpha_value) in [(6.4, 0.03), (3.2, 0.06)] {
            painter.add(Shape::line(
                points.clone(),
                Stroke::new(width, alpha(ACCENT, alpha_value)),
            ));
        }
        painter.add(Shape::line(
            points.clone(),
            Stroke::new(3.4, alpha(Color32::BLACK, 0.16)),
        ));
        painter.add(Shape::line(
            points.clone(),
            Stroke::new(2.2, if settings.bypass { alpha(MUTED, 0.5) } else { ACCENT }),
        ));

        for (index, band) in settings.bands.iter().enumerate() {
            let centre = node_position(plot, band);
            let focused = index == self.selected;
            let hovered = self.hovered == Some(index);
            if focused {
                painter.circle_filled(centre, 15.0, alpha(ACCENT, 0.15));
                painter.circle_stroke(centre, 11.0, Stroke::new(1.0, alpha(ACCENT, 0.32)));
            } else if hovered {
                painter.circle_filled(centre, 12.0, alpha(ACCENT, 0.10));
            }
            let radius = if focused { 7.0 } else { 5.8 };
            let fill = if focused {
                INK
            } else if hovered {
                ACCENT_BRIGHT
            } else {
                ACCENT
            };
            painter.circle_filled(centre, radius + 1.6, CARD_BOTTOM);
            painter.circle_filled(centre, radius, fill);
        }

        if let Some(pointer) = self.hovered_position {
            self.draw_crosshair(painter, plot, pointer);
        }

        let band = settings.bands[self.selected];
        let anchor = node_position(plot, &band);
        let label = format!(
            "{}   {:.0} Hz   {:+.1} dB   Q {:.2}",
            band.kind.label(),
            band.freq,
            band.gain_db,
            band.q
        );
        let galley = painter.layout_no_wrap(label, plex_medium(10.5), INK);
        let x = (anchor.x - galley.size().x / 2.0).clamp(plot.left() + 2.0, plot.right() - galley.size().x - 2.0);
        let y = (anchor.y - galley.size().y - 26.0).max(plot.top() + 2.0);
        let chip = Rect::from_min_size(pos2(x - 7.0, y - 4.0), galley.size() + vec2(14.0, 8.0));
        painter.rect_filled(chip, Rounding::same(7.0), Color32::from_rgba_unmultiplied(0x0A, 0x09, 0x08, 238));
        painter.rect_stroke(chip, Rounding::same(7.0), Stroke::new(1.0, HAIRLINE));
        painter.galley(pos2(x, y), galley, INK);
    }

    fn draw_readout(&self, painter: &egui::Painter, layout: Layout) {
        let band = self.settings.bands[self.selected];
        let rect = layout.readout;
        let pill = Rect::from_min_size(rect.min, vec2(24.0, 20.0));
        painter.rect_filled(pill, Rounding::same(6.0), alpha(Color32::WHITE, 0.05));
        painter.text(
            pill.center(),
            Align2::CENTER_CENTER,
            format!("{:02}", self.selected + 1),
            plex_semibold(10.0),
            ACCENT,
        );
        painter.text(
            pos2(pill.right() + 9.0, rect.center().y),
            Align2::LEFT_CENTER,
            band.kind.label().to_uppercase(),
            plex_medium(9.5),
            MUTED,
        );

        let mut right = rect.right();
        let values = [
            ("Q", format!("{:.2}", band.q)),
            ("GAIN", format!("{:+.1} dB", band.gain_db)),
            ("FREQ", format!("{:.0} Hz", band.freq)),
        ];
        for (label, value) in values {
            let galley = painter.layout_no_wrap(value, plex_medium(11.5), INK);
            let x = right - galley.size().x;
            painter.galley(pos2(x, rect.center().y - galley.size().y / 2.0), galley, INK);
            let label_galley = painter.layout_no_wrap(label.to_string(), plex(8.5), FAINT);
            painter.galley(
                pos2(x - 6.0 - label_galley.size().x, rect.center().y - label_galley.size().y / 2.0),
                label_galley,
                FAINT,
            );
            right = x - 22.0 - 18.0;
        }
    }

    fn draw_presets(&self, painter: &egui::Painter, presets: &[(Rect, usize)], layout: Layout) {
        painter.text(
            pos2(layout.presets.left(), layout.presets.center().y),
            Align2::LEFT_CENTER,
            "PRESETS",
            plex(8.5),
            FAINT,
        );
        for (rect, index) in presets {
            let Some(preset) = self.presets.get(*index) else { continue };
            let active = self.active_preset.as_deref() == Some(preset.name.as_str())
                || (preset.name == "Flat" && self.settings.is_flat());
            let fill = if active {
                ACCENT
            } else {
                alpha(Color32::WHITE, 0.045)
            };
            painter.rect_filled(*rect, Rounding::same(11.0), fill);
            let galley = painter.layout_no_wrap(
                preset.name.clone(),
                plex_medium(10.5),
                if active {
                    Color32::from_rgb(0x16, 0x0F, 0x0A)
                } else {
                    MUTED
                },
            );
            painter.galley(rect.min + vec2(9.0, 5.0), galley, MUTED);
        }
    }

    fn draw_footer(&self, painter: &egui::Painter, layout: Layout) {
        let row = layout.footer;
        painter.text(
            pos2(row.left(), row.center().y),
            Align2::LEFT_CENTER,
            "OUTPUT TRIM",
            plex(8.5),
            FAINT,
        );
        let track = Rect::from_min_size(
            pos2(layout.trim.left(), row.center().y - 1.5),
            vec2(layout.trim.width(), 3.0),
        );
        painter.rect_filled(track, Rounding::same(2.0), alpha(Color32::WHITE, 0.07));
        let ratio = (self.settings.trim_db + TRIM_LIMIT) / (2.0 * TRIM_LIMIT);
        let filled = Rect::from_min_size(track.min, vec2(track.width() * ratio, track.height()));
        painter.rect_filled(filled, Rounding::same(2.0), ACCENT);
        painter.circle_filled(pos2(track.left() + track.width() * ratio, track.center().y), 5.0, INK);
        painter.text(
            pos2(track.right() + 10.0, row.center().y),
            Align2::LEFT_CENTER,
            format!("{:+.1} dB", self.settings.trim_db),
            plex_medium(10.5),
            MUTED,
        );

        let level = self.frame.level.clamp(0.0, 1.0);
        painter.rect_filled(layout.meter, Rounding::same(2.0), alpha(Color32::WHITE, 0.06));
        let lit = Rect::from_min_size(layout.meter.min, vec2(layout.meter.width() * level, layout.meter.height()));
        painter.rect_filled(
            lit,
            Rounding::same(2.0),
            if self.frame.clipping { ACCENT_BRIGHT } else { alpha(INK, 0.5) },
        );
        painter.text(
            pos2(layout.meter.left() - 12.0, row.center().y),
            Align2::RIGHT_CENTER,
            format!("{} kHz · 20 ms", audio::RATE / 1000),
            plex(9.0),
            FAINT,
        );
    }

    fn draw_startup_error(&self, painter: &egui::Painter, layout: Layout) {
        let message = self
            .startup_error
            .clone()
            .unwrap_or_else(|| "The audio engine is not running.".into());
        let galley = painter.layout(
            format!("{message}\nConnect an output device, then relaunch OurEQ."),
            plex(10.5),
            MUTED,
            (layout.graph.width() - 120.0).max(200.0),
        );
        let rect = Rect::from_center_size(layout.graph.center(), galley.size() + vec2(32.0, 24.0));
        painter.rect_filled(rect, Rounding::same(12.0), Color32::from_rgba_unmultiplied(0x0A, 0x09, 0x08, 242));
        painter.rect_stroke(rect, Rounding::same(12.0), Stroke::new(1.0, HAIRLINE));
        painter.galley(rect.min + vec2(18.0, 14.0), galley, MUTED);
    }

    fn keys(&mut self, ctx: &egui::Context) {
        let (tab, left, right, up, down, shift, bypass, flat) = ctx.input(|input| {
            (
                input.key_pressed(egui::Key::Tab),
                input.key_pressed(egui::Key::ArrowLeft),
                input.key_pressed(egui::Key::ArrowRight),
                input.key_pressed(egui::Key::ArrowUp),
                input.key_pressed(egui::Key::ArrowDown),
                input.modifiers.shift,
                input.key_pressed(egui::Key::B),
                input.key_pressed(egui::Key::R),
            )
        });
        if tab {
            self.selected = (self.selected + 1) % BAND_COUNT;
        }
        if bypass {
            self.settings.bypass = !self.settings.bypass;
            self.commit();
        }
        if flat {
            self.settings = EqSettings::flat();
            self.active_preset = Some("Flat".into());
            self.commit();
        }
        if !(left || right || up || down) {
            return;
        }
        let mut band = self.settings.bands[self.selected];
        if shift {
            if up {
                band.q *= 1.15;
            }
            if down {
                band.q /= 1.15;
            }
        } else {
            if up {
                band.gain_db += 0.5;
            }
            if down {
                band.gain_db -= 0.5;
            }
            if left {
                band.freq /= 1.04;
            }
            if right {
                band.freq *= 1.04;
            }
        }
        band.sanitize();
        self.settings.bands[self.selected] = band;
        self.commit();
    }
}

impl eframe::App for OurEq {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        if self.quit.swap(false, Ordering::Relaxed) {
            if let Some(engine) = &mut self.engine {
                engine.shutdown();
            }
            std::process::exit(0);
        }
        if self.toggle.swap(false, Ordering::Relaxed) {
            self.visible = !self.visible;
            ctx.send_viewport_cmd(egui::ViewportCommand::Visible(self.visible));
            if self.visible {
                ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
            }
        }
        if ctx.input(|input| input.viewport().close_requested()) {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            self.visible = false;
            ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
        }
        if let Some(engine) = &self.engine {
            self.frame = engine.frame();
            if !engine.alive() {
                let error = "The audio path stopped. OurEQ released the device.".to_string();
                if let Some(engine) = &mut self.engine {
                    engine.shutdown();
                }
                self.engine = None;
                self.startup_error = Some(error);
            }
        }
        ctx.request_repaint_after(std::time::Duration::from_millis(33));

        let layout = layout(ctx.screen_rect());
        self.keys(ctx);

        egui::CentralPanel::default()
            .frame(egui::Frame::none())
            .show(ctx, |ui| {
                let painter = ui.painter().clone();
                let presets = self.preset_rects(&painter, layout);
                let buttons = Self::button_rects(layout);
                let graph = ui.interact(layout.graph, egui::Id::new("eq-graph"), Sense::click_and_drag());
                let header = ui.interact(layout.header, egui::Id::new("eq-header"), Sense::click_and_drag());
                self.input(ctx, layout, &graph, &header, &presets);
                self.draw(ui, layout, &presets, &buttons);
            });
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        if let Some(engine) = &mut self.engine {
            engine.shutdown();
        }
    }
}

pub fn install_fonts(ctx: &egui::Context) {
    let mut fonts = egui::FontDefinitions::default();
    fonts.font_data.insert(
        "plex".into(),
        egui::FontData::from_static(include_bytes!("../assets/IBMPlexSans-Regular.ttf")),
    );
    fonts.font_data.insert(
        "plex-medium".into(),
        egui::FontData::from_static(include_bytes!("../assets/IBMPlexSans-Medium.ttf")),
    );
    fonts.font_data.insert(
        "plex-semibold".into(),
        egui::FontData::from_static(include_bytes!("../assets/IBMPlexSans-SemiBold.ttf")),
    );
    for (name, family) in [
        ("plex", FontFamily::Name("plex".into())),
        ("plex-medium", FontFamily::Name("plex-medium".into())),
        ("plex-semibold", FontFamily::Name("plex-semibold".into())),
    ] {
        fonts.families.insert(family, vec![name.into()]);
    }
    fonts
        .families
        .entry(FontFamily::Proportional)
        .or_default()
        .insert(0, "plex".into());
    ctx.set_fonts(fonts);
}

pub fn theme(ctx: &egui::Context) {
    let mut style = (*ctx.style()).clone();
    style.visuals = egui::Visuals::dark();
    style.visuals.panel_fill = Color32::TRANSPARENT;
    style.spacing.item_spacing = vec2(6.0, 6.0);
    ctx.set_style(style);
}
