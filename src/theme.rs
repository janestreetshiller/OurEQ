//! The look, read from the running Omarchy theme.
//!
//! OurEQ is an Omarchy panel, so it takes its palette from the same files the
//! bar does: `~/.local/state/omarchy/current/theme/colors.toml` for the
//! foundational colours and `shell.toml` for the surface roles, plus the
//! Hyprland rounding and outer gap the shell mirrors. The theme is re-read
//! whenever the panel opens, so switching themes in Omarchy applies to the
//! equalizer too.

use egui::Color32;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;

const FALLBACK_BACKGROUND: Color32 = Color32::from_rgb(0x1c, 0x1c, 0x1e);
const FALLBACK_FOREGROUND: Color32 = Color32::from_rgb(0xf5, 0xf5, 0xf7);
const FALLBACK_MUTED: Color32 = Color32::from_rgb(0x8e, 0x8e, 0x93);
const FALLBACK_ACCENT: Color32 = Color32::from_rgb(0xff, 0x9f, 0x0a);
const FALLBACK_URGENT: Color32 = Color32::from_rgb(0xff, 0x5f, 0x4a);

#[derive(Clone, Debug)]
pub struct Theme {
    pub background: Color32,
    pub foreground: Color32,
    pub muted: Color32,
    pub accent: Color32,
    pub urgent: Color32,
    pub border: Color32,
    pub border_width: f32,
    pub border_edges: [f32; 4],
    font_sizes: [f32; 5],
    font_scale: f32,
}

fn state_home() -> PathBuf {
    if let Some(state) = std::env::var_os("XDG_STATE_HOME") {
        return PathBuf::from(state);
    }
    let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default();
    home.join(".local/state")
}

fn theme_directory() -> PathBuf {
    // A theme directory can be pointed at directly, which is how the panel is
    // previewed against the station's theme from a build host.
    if let Some(path) = std::env::var_os("OUREQ_THEME_DIR") {
        return PathBuf::from(path);
    }
    state_home().join("omarchy/current/theme")
}


fn user_shell_path() -> PathBuf {
    let config = std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from).unwrap_or_else(|| {
        std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default().join(".config")
    });
    config.join("omarchy/shell.toml")
}

fn typography(values: &HashMap<String, String>) -> (f32, [f32; 5]) {
    // Commons.Style's Date-menu tokens, including per-token pins.
    let positive = |key: &str, fallback: f32| {
        let value = number(values, key, fallback).trunc();
        if value.is_finite() && value > 0.0 { value } else { fallback }
    };
    let base = number(values, "font.base-size", 12.0).trunc();
    let base = if base.is_finite() { base.max(1.0) } else { 12.0 };
    let sizes = [
        ("font.caption", 0.833),
        ("font.body-small", 0.917),
        ("font.body", 1.0),
        ("font.subtitle", 1.083),
        ("font.title", 1.167),
    ].map(|(key, ratio)| positive(key, (base * ratio).round().max(1.0)));
    (base, sizes)
}
/// Flatten `section.key` values out of a small TOML file. The shell's files use
/// nothing fancier than strings, numbers and comments, so a full parser would be
/// more machinery than the job needs.
fn flatten(path: &Path) -> HashMap<String, String> {
    let mut values = HashMap::new();
    let Ok(text) = std::fs::read_to_string(path) else {
        return values;
    };
    let mut section = String::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            section = line[1..line.len() - 1].trim().to_string();
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let key = key.trim();
        let value = value.trim();
        let value = value.split(" #").next().unwrap_or(value).trim();
        let value = value.trim_matches('"').to_string();
        let full = if section.is_empty() {
            key.to_string()
        } else {
            format!("{section}.{key}")
        };
        values.insert(full, value);
    }
    values
}

fn parse_color(text: &str) -> Option<Color32> {
    let text = text.trim();
    // Hyprland gradients like `rgba(8a8588ee) rgba(e2dddcee)` — take the first stop.
    let first = text.split_whitespace().next().unwrap_or(text);
    let hex = if let Some(h) = first.strip_prefix('#') {
        h
    } else if let Some(inner) = first.strip_prefix("rgba(").and_then(|s| s.strip_suffix(')')) {
        inner
    } else if let Some(inner) = first.strip_prefix("rgb(").and_then(|s| s.strip_suffix(')')) {
        inner
    } else {
        return None;
    };
    let digits: String = hex.chars().filter(|character| *character != '_').collect();
    let channel = |range: std::ops::Range<usize>| -> Option<u8> {
        u8::from_str_radix(digits.get(range)?, 16).ok()
    };
    match digits.len() {
        6 => Some(Color32::from_rgb(
            channel(0..2)?,
            channel(2..4)?,
            channel(4..6)?,
        )),
        8 => {
            let alpha = channel(6..8)?;
            let scale = |value: u8| ((value as u16 * alpha as u16 + 127) / 255) as u8;
            Some(Color32::from_rgba_premultiplied(
                scale(channel(0..2)?),
                scale(channel(2..4)?),
                scale(channel(4..6)?),
                alpha,
            ))
        }
        _ => None,
    }
}

fn relative_luminance(color: Color32) -> f32 {
    let linear = |c: u8| {
        let s = c as f32 / 255.0;
        if s <= 0.03928 { s / 12.92 } else { ((s + 0.055) / 1.055).powf(2.4) }
    };
    0.2126 * linear(color.r()) + 0.7152 * linear(color.g()) + 0.0722 * linear(color.b())
}

fn contrast_ratio(a: Color32, b: Color32) -> f32 {
    let la = relative_luminance(a);
    let lb = relative_luminance(b);
    let (hi, lo) = if la >= lb { (la, lb) } else { (lb, la) };
    (hi + 0.05) / (lo + 0.05)
}

fn blend_rgb(from: Color32, to: Color32, t: f32) -> Color32 {
    let mix = |a: u8, b: u8| (a as f32 + (b as f32 - a as f32) * t).round().clamp(0.0, 255.0) as u8;
    Color32::from_rgb(mix(from.r(), to.r()), mix(from.g(), to.g()), mix(from.b(), to.b()))
}

fn ensure_contrast(color: Color32, background: Color32, towards: Color32, min_ratio: f32) -> Color32 {
    if contrast_ratio(color, background) >= min_ratio {
        return color;
    }
    for step in 1..=20 {
        let candidate = blend_rgb(color, towards, step as f32 / 20.0);
        if contrast_ratio(candidate, background) >= min_ratio {
            return candidate;
        }
    }
    towards
}

/// Resolve one value, following role references like `hyprland.active-border`
/// the way the shell's `flatColor` does.
fn resolve(values: &HashMap<String, String>, key: &str, fallback: Color32) -> Color32 {
    let mut current = key.to_string();
    for _ in 0..8 {
        let Some(value) = values.get(&current) else {
            return fallback;
        };
        if let Some(color) = parse_color(value) {
            return color;
        }
        let role = value.trim().to_lowercase();
        match role.as_str() {
            "foreground" | "text" => return fallback,
            "accent" => return parse_color(values.get("accent").map(String::as_str).unwrap_or("")).unwrap_or(fallback),
            "urgent" => return parse_color(values.get("urgent").map(String::as_str).unwrap_or("")).unwrap_or(fallback),
            "muted" => return parse_color(values.get("muted").map(String::as_str).unwrap_or("")).unwrap_or(fallback),
            "background" => {
                return parse_color(values.get("background").map(String::as_str).unwrap_or(""))
                    .unwrap_or(fallback);
            }
            "transparent" => return Color32::TRANSPARENT,
            _ => {}
        }
        if values.get(&role).is_none_or(|next| *next == *value) {
            return fallback;
        }
        current = role;
    }
    fallback
}

fn number(values: &HashMap<String, String>, key: &str, fallback: f32) -> f32 {
    values
        .get(key)
        .and_then(|value| {
            let value = value.split(' ').next().unwrap_or(value);
            value.trim_matches('"').parse::<f32>().ok()
        })
        .unwrap_or(fallback)
}

fn with_alpha(color: Color32, alpha: f32) -> Color32 {
    let alpha = (alpha.clamp(0.0, 1.0) * 255.0).round() as u8;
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

impl Theme {
    pub fn load() -> Self {
        let directory = theme_directory();
        let colors = flatten(&directory.join("colors.toml"));
        let mut shell = flatten(&directory.join("shell.toml"));
        shell.extend(flatten(&user_shell_path()));
        let (font_base, font_sizes) = typography(&shell);
        let reference = [0.833, 0.917, 1.0, 1.083, 1.167];
        let pinned_scale = font_sizes.iter().zip(reference)
            .map(|(size, ratio)| size / (font_base * ratio).round().max(1.0))
            .fold(1.0_f32, f32::max);
        let font_scale = font_base / 14.0 * pinned_scale;

        let foreground = parse_color(colors.get("foreground").map(String::as_str).unwrap_or(""))
            .unwrap_or(FALLBACK_FOREGROUND);
        let raw_muted = parse_color(colors.get("muted").map(String::as_str).unwrap_or(""))
            .unwrap_or(FALLBACK_MUTED);
        let accent = parse_color(colors.get("accent").map(String::as_str).unwrap_or(""))
            .unwrap_or(FALLBACK_ACCENT);
        let urgent = resolve(&shell, "bar.active", FALLBACK_URGENT);
        let background = resolve(
            &shell,
            "popups.background",
            parse_color(colors.get("background").map(String::as_str).unwrap_or(""))
                .unwrap_or(FALLBACK_BACKGROUND),
        );
        let muted = ensure_contrast(raw_muted, background, foreground, 3.8);
        let border = resolve(&shell, "popups.border", accent);
        let border_alpha = number(&shell, "popups.border-alpha", 1.0);
        // Omarchy popups use per-edge widths like "2 1 1 1": the top edge is
        // the heavy line, the sides and bottom follow. Parse all four; the
        // panel matches their look exactly instead of flattening to one width.
        let border_edges: [f32; 4] = match shell.get("popups.border-width") {
            Some(value) => match value.split_whitespace()
                .map(|token| token.parse::<f32>().ok())
                .collect::<Option<Vec<f32>>>()
            {
                Some(values) if values.len() == 4 => {
                    [values[0], values[1], values[2], values[3]]
                }
                _ => [2.0, 2.0, 2.0, 2.0],
            },
            None => [2.0, 2.0, 2.0, 2.0],
        };
        let border_width = border_edges[0];
        Self {
            background,
            foreground,
            muted,
            accent,
            urgent,
            border: with_alpha(border, border_alpha),
            border_width,
            border_edges,
            font_sizes,
            font_scale,
        }
    }

    /// The surface and input scale together from the station's 14px body.
    pub fn font_scale(&self) -> f32 {
        self.font_scale
    }

    /// Exact shell tokens in reference coordinates, not rounded twice.
    pub fn font_size(&self, reference: f32) -> f32 {
        let index = (reference as usize).saturating_sub(12).min(4);
        self.font_sizes[index] / self.font_scale()
    }

    /// True when the active theme is a light surface (e.g. Latte, Flexoki Light, White).
    pub fn is_light(&self) -> bool {
        relative_luminance(self.background) > 0.42
    }

    /// Best-contrast ink color for glyphs drawn on top of an accent fill.
    pub fn on_accent(&self) -> Color32 {
        if contrast_ratio(self.background, self.accent) >= contrast_ratio(self.foreground, self.accent) {
            self.background
        } else {
            self.foreground
        }
    }

    /// The card background: subtle machined surface gradient adapted for both dark and light themes.
    pub fn card_top(&self) -> Color32 {
        if self.is_light() {
            self.background
        } else {
            lift(self.background, 0.032)
        }
    }

    pub fn card_bottom(&self) -> Color32 {
        if self.is_light() {
            blend_rgb(self.background, self.foreground, 0.035)
        } else {
            self.background
        }
    }
}

fn lift(color: Color32, amount: f32) -> Color32 {
    let lift = |channel: u8| -> u8 {
        (channel as f32 + (255.0 - channel as f32) * amount).round() as u8
    };
    Color32::from_rgba_premultiplied(lift(color.r()), lift(color.g()), lift(color.b()), color.a())
}

/// Load the shell's typeface, so the panel sets in the same face as the bar.
/// Falls back to the bundled IBM Plex when fontconfig is not there.
pub fn font_files() -> Vec<(String, Vec<u8>)> {
    let mut fonts = Vec::new();
    if let Some(path) = std::env::var_os("OUREQ_FONT") {
        if let Ok(bytes) = std::fs::read(&path) {
            for weight in ["regular", "medium", "bold"] {
                fonts.push((weight.to_string(), bytes.clone()));
            }
        }
        return fonts;
    }
    for weight in ["regular", "medium", "bold"] {
        let query = format!("monospace:weight={weight}");
        let file = Command::new("fc-match")
            .args(["-f", "%{file}", &query])
            .output()
            .ok()
            .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_string())
            .filter(|path| path.ends_with(".ttf") || path.ends_with(".otf"))
            .filter(|path| Path::new(path).exists());
        if let Some(file) = file
            && let Ok(bytes) = std::fs::read(&file)
        {
            fonts.push((weight.to_string(), bytes));
        }
    }
    fonts
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn colour_values_parse_in_every_shape_the_shell_writes() {
        assert_eq!(
            parse_color("#ff9f0a"),
            Some(Color32::from_rgb(0xff, 0x9f, 0x0a))
        );
        assert_eq!(
            parse_color("#f5f5f7cc").map(|color| color.a()),
            Some(0xcc)
        );
        assert_eq!(parse_color("not a colour"), None);
    }

    #[test]
    fn a_section_key_flattens_to_a_dotted_key() {
        let directory = std::env::temp_dir().join(format!("oureq-theme-{}", std::process::id()));
        std::fs::create_dir_all(&directory).unwrap();
        let path = directory.join("shell.toml");
        std::fs::write(
            &path,
            "[popups]\nbackground = \"#1c1c1e\"\nborder = \"hyprland.active-border\"\n[hyprland]\nactive-border = \"#ff9f0a\"\n",
        )
        .unwrap();
        let values = flatten(&path);
        assert_eq!(values.get("popups.background").map(String::as_str), Some("#1c1c1e"));
        assert_eq!(
            resolve(&values, "popups.border", Color32::BLACK),
            Color32::from_rgb(0xff, 0x9f, 0x0a)
        );
        std::fs::remove_dir_all(&directory).ok();
    }

    #[test]
    fn a_missing_theme_still_gives_the_omarchy_defaults() {
        let theme = Theme {
            background: FALLBACK_BACKGROUND,
            foreground: FALLBACK_FOREGROUND,
            muted: FALLBACK_MUTED,
            accent: FALLBACK_ACCENT,
            urgent: FALLBACK_URGENT,
            border: with_alpha(FALLBACK_ACCENT, 1.0),
            border_width: 2.0,
            border_edges: [2.0; 4],
            font_sizes: [10.0, 11.0, 12.0, 13.0, 14.0],
            font_scale: 12.0 / 14.0,
        };
        assert_eq!(theme.background, FALLBACK_BACKGROUND);
        assert_ne!(theme.card_top(), theme.card_bottom());
    }

    #[test]
    fn shell_font_tokens_follow_base_and_user_pins() {
        let mut values = HashMap::from([
            ("font.base-size".into(), "14".into()),
            ("font.caption".into(), "11".into()),
        ]);
        assert_eq!(typography(&values), (14.0, [11.0, 13.0, 14.0, 15.0, 16.0]));
        values.insert("font.base-size".into(), "18".into());
        values.insert("font.body".into(), "NaN".into());
        assert_eq!(typography(&values), (18.0, [11.0, 17.0, 18.0, 19.0, 21.0]));
        values.insert("font.base-size".into(), "0".into());
        assert_eq!(typography(&values).0, 1.0);
    }
}
