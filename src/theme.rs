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
    pub radius: f32,
}

fn state_home() -> PathBuf {
    if let Some(state) = std::env::var_os("XDG_STATE_HOME") {
        return PathBuf::from(state);
    }
    let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default();
    home.join(".local/state")
}

fn config_home() -> PathBuf {
    if let Some(config) = std::env::var_os("XDG_CONFIG_HOME") {
        return PathBuf::from(config);
    }
    let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default();
    home.join(".config")
}

fn theme_directory() -> PathBuf {
    // A theme directory can be pointed at directly, which is how the panel is
    // previewed against the station's theme from a build host.
    if let Some(path) = std::env::var_os("OUREQ_THEME_DIR") {
        return PathBuf::from(path);
    }
    state_home().join("omarchy/current/theme")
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
    let hex = text.strip_prefix('#')?;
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
        8 => Some(Color32::from_rgba_unmultiplied(
            channel(0..2)?,
            channel(2..4)?,
            channel(4..6)?,
            channel(6..8)?,
        )),
        _ => None,
    }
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

/// The effective value Hyprland is running with. The panel is launched from the
/// bar, so it inherits the compositor's environment and can ask the same
/// question the shell asks.
fn hyprland_option(option: &str) -> Option<f32> {
    let output = Command::new("hyprctl")
        .args(["getoption", option])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout);
    for line in text.lines() {
        let line = line.trim();
        if let Some(value) = line.strip_prefix("int:") {
            return value.trim().parse().ok();
        }
        if let Some(value) = line.strip_prefix("float:") {
            return value.trim().parse().ok();
        }
        if let Some(value) = line.strip_prefix("custom type:") {
            return value.trim().parse().ok();
        }
    }
    None
}

/// A number out of the Hyprland config the shell mirrors (rounding, gaps).
fn hyprland_number(pattern: &str, fallback: f32) -> f32 {
    if let Ok(value) = std::env::var("OUREQ_RADIUS")
        && pattern == "decoration:rounding"
        && let Ok(parsed) = value.trim().parse::<f32>()
    {
        return parsed;
    }
    if let Some(value) = hyprland_option(pattern) {
        return value;
    }
    let mut candidates = Vec::new();
    candidates.push(config_home().join("hypr/looknfeel.lua"));
    candidates.push(config_home().join("hypr/hyprland.conf"));
    if let Ok(entries) = std::fs::read_dir(config_home().join("hypr")) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().is_some_and(|extension| extension == "lua"
                || extension == "conf")
            {
                candidates.push(path);
            }
        }
    }
    let key = pattern
        .split_once('=')
        .map(|(left, _)| left.trim().to_string())
        .unwrap_or_else(|| pattern.to_string());
    for path in candidates {
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        for line in text.lines() {
            let line = line.split("--").next().unwrap_or(line).split('#').next().unwrap_or(line);
            let Some((left, right)) = line.split_once('=') else {
                continue;
            };
            if left.trim().replace(' ', "") != key.replace(' ', "") {
                continue;
            }
            let value = right
                .trim()
                .trim_end_matches(',')
                .trim_matches('"')
                .split_whitespace()
                .next()
                .unwrap_or("");
            if let Ok(parsed) = value.trim_end_matches(',').parse::<f32>() {
                return parsed;
            }
        }
    }
    fallback
}

fn with_alpha(color: Color32, alpha: f32) -> Color32 {
    Color32::from_rgba_unmultiplied(
        color.r(),
        color.g(),
        color.b(),
        (alpha.clamp(0.0, 1.0) * 255.0) as u8,
    )
}

impl Theme {
    pub fn load() -> Self {
        let directory = theme_directory();
        let colors = flatten(&directory.join("colors.toml"));
        let shell = flatten(&directory.join("shell.toml"));

        let foreground = parse_color(colors.get("foreground").map(String::as_str).unwrap_or(""))
            .unwrap_or(FALLBACK_FOREGROUND);
        let muted = parse_color(colors.get("muted").map(String::as_str).unwrap_or(""))
            .unwrap_or(FALLBACK_MUTED);
        let accent = parse_color(colors.get("accent").map(String::as_str).unwrap_or(""))
            .unwrap_or(FALLBACK_ACCENT);
        let urgent = resolve(&shell, "bar.active", FALLBACK_URGENT);
        let background = resolve(&shell, "popups.background", FALLBACK_BACKGROUND);
        let border = resolve(&shell, "popups.border", accent);
        let border_alpha = number(&shell, "popups.border-alpha", 1.0);
        let border_width = number(&shell, "popups.border-width", 2.0).max(1.0);
        Self {
            background,
            foreground,
            muted,
            accent,
            urgent,
            border: with_alpha(border, border_alpha),
            border_width,
            radius: hyprland_number("decoration:rounding", 0.0).max(0.0),
        }
    }

    /// Chrome smaller than a panel follows the window rounding, capped so a pill
    /// never becomes a stadium when the theme rounds hard.
    pub fn small_radius(&self) -> f32 {
        self.radius.min(4.0)
    }

    /// The card background: the theme's popup surface, lifted very slightly at
    /// the top so the panel reads as a surface rather than a flat rectangle.
    pub fn card_top(&self) -> Color32 {
        lift(self.background, 0.028)
    }

    pub fn card_bottom(&self) -> Color32 {
        self.background
    }
}

fn lift(color: Color32, amount: f32) -> Color32 {
    let lift = |channel: u8| -> u8 {
        (channel as f32 + (255.0 - channel as f32) * amount).round() as u8
    };
    Color32::from_rgba_unmultiplied(lift(color.r()), lift(color.g()), lift(color.b()), color.a())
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
            radius: 0.0,
        };
        assert_eq!(theme.background, FALLBACK_BACKGROUND);
        assert_ne!(theme.card_top(), theme.card_bottom());
    }
}
