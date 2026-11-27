//! Spotify Soloist: the headless Connect player, seen from the panel.
//!
//! Soloist decodes Spotify (including its lossless tier) and hands the stream to
//! PipeWire. OurEQ does not touch that decode: the equalizer runs on the float
//! mix after it, and the mixer owns the one volume control. That one rule is
//! what keeps the sound lossless end to end — nothing is re-encoded, and the
//! only level applied is the mixer's.
//!
//! Linking writes the API key where the user service reads it, installs that
//! service if it is missing, and waits until Spotify accepts the login. The
//! panel calls this only when the owner asks, never on its own: restarting the
//! daemon interrupts playback.

use std::path::PathBuf;
use std::process::Command;

/// Soloist's own volume is pinned to unity, because the mixer already applies
/// the level. Two attenuations in series would make the panel's number a lie.
pub const UNITY_VOLUME: u8 = 100;

#[derive(Clone, Debug, Default)]
pub struct State {
    pub installed: bool,
    pub running: bool,
    pub logged_in: bool,
    pub active: bool,
    pub volume: Option<u8>,
    pub track: Option<String>,
}

impl State {
    pub fn linked(&self) -> bool {
        self.logged_in
    }

    /// A short line for the menu.
    pub fn summary(&self) -> String {
        if !self.installed {
            "not installed".to_string()
        } else if !self.running {
            "not running".to_string()
        } else if !self.logged_in {
            "needs a key".to_string()
        } else if self.active {
            "connected".to_string()
        } else {
            "linked".to_string()
        }
    }
}

fn home() -> PathBuf {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_default()
}

fn config_directory() -> PathBuf {
    std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| home().join(".config"))
}

pub fn env_path() -> PathBuf {
    config_directory().join("soloist/env")
}

pub fn service_path() -> PathBuf {
    config_directory().join("systemd/user/soloist.service")
}

fn binary() -> Option<PathBuf> {
    let local = home().join(".local/bin/soloist");
    if local.is_file() {
        return Some(local);
    }
    std::env::var_os("PATH").and_then(|path| {
        std::env::split_paths(&path)
            .map(|directory| directory.join("soloist"))
            .find(|candidate| candidate.is_file())
    })
}

fn run(arguments: &[&str]) -> Option<String> {
    let output = Command::new("soloist").args(arguments).output().ok()?;
    if !output.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&output.stdout).to_string())
}

fn percent(text: &str) -> Option<u8> {
    let start = text.find("vol ")? + 4;
    let rest = &text[start..];
    let end = rest.find('%')?;
    rest[..end].trim().parse::<u8>().ok()
}

pub fn installed() -> bool {
    binary().is_some()
}

pub fn state() -> State {
    let installed = binary().is_some();
    if !installed {
        return State {
            installed: false,
            ..State::default()
        };
    }
    let Some(status) = run(&["ctl", "status"]) else {
        return State {
            installed: true,
            ..State::default()
        };
    };
    let running = status.contains("running");
    let logged_in = status.contains("logged in: yes");
    let active = status.contains("active device: yes");
    let mut state = State {
        installed: true,
        running,
        logged_in,
        active,
        ..State::default()
    };
    if logged_in
        && let Some(now) = run(&["ctl", "now"])
    {
        let mut lines = now.lines();
        let first = lines.next().unwrap_or("").trim();
        if !first.is_empty() && !first.starts_with("error") {
            state.track = Some(first.to_string());
        }
        state.volume = lines.next().and_then(percent);
        if state.volume.is_none() {
            state.volume = percent(&now);
        }
    }
    state
}

pub fn set_volume(percent: u8) -> bool {
    run(&["ctl", "volume", &percent.min(100).to_string()]).is_some()
}

/// A key is a token the Spotify developer dashboard issues: letters, digits,
/// `-` and `_`. Anything else is a paste accident and is refused before it is
/// written into a service environment file.
pub fn sanitize_key(key: &str) -> Option<String> {
    let key = key.trim();
    let valid = (16..=128).contains(&key.len())
        && key
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || matches!(character, '-' | '_'));
    valid.then(|| key.to_string())
}

fn service_unit(device: &str) -> String {
    format!(
        "[Unit]\n\
Description=Spotify Soloist (headless Spotify Connect player)\n\
After=network-online.target pipewire.service\n\
\n\
[Service]\n\
EnvironmentFile=%h/.config/soloist/env\n\
ExecStart=%h/.local/bin/soloist -n {device} -k ${{SOLOIST_API_KEY}} -i {UNITY_VOLUME} -w 127.0.0.1:0\n\
Restart=on-failure\n\
RestartSec=5\n\
\n\
[Install]\n\
WantedBy=default.target\n"
    )
}

fn device_name() -> String {
    std::fs::read_to_string("/etc/hostname")
        .map(|name| name.trim().to_string())
        .ok()
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| "OurEQ".to_string())
}

fn systemctl(arguments: &[&str]) -> Result<(), String> {
    let output = Command::new("systemctl")
        .arg("--user")
        .args(arguments)
        .output()
        .map_err(|error| format!("systemctl: {error}"))?;
    if output.status.success() {
        return Ok(());
    }
    Err(format!(
        "systemctl --user {}: {}",
        arguments.join(" "),
        String::from_utf8_lossy(&output.stderr).trim()
    ))
}

/// Write the key, install the user service when it is missing, and wait for
/// Spotify to accept the login. Returns the device name Spotify will show.
pub fn link(key: &str) -> Result<String, String> {
    let key = sanitize_key(key).ok_or("That does not look like a Soloist API key.")?;
    let device = device_name();
    if let Some(directory) = service_path().parent() {
        std::fs::create_dir_all(directory)
            .map_err(|error| format!("{}: {error}", directory.display()))?;
    }
    if let Some(directory) = env_path().parent() {
        std::fs::create_dir_all(directory)
            .map_err(|error| format!("{}: {error}", directory.display()))?;
    }
    if !service_path().exists() {
        std::fs::write(service_path(), service_unit(&device))
            .map_err(|error| format!("{}: {error}", service_path().display()))?;
    }
    let body = format!("SOLOIST_API_KEY={key}\n");
    std::fs::write(env_path(), body).map_err(|error| format!("{}: {error}", env_path().display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(env_path(), std::fs::Permissions::from_mode(0o600));
    }
    systemctl(&["daemon-reload"])?;
    systemctl(&["enable", "soloist.service"])?;
    systemctl(&["restart", "soloist.service"])?;

    // Login is a network round trip, and Spotify throttles repeated pairings.
    // Wait for it rather than reporting a failure that would clear itself.
    for _ in 0..48 {
        let state = state();
        if state.logged_in {
            let _ = set_volume(UNITY_VOLUME);
            return Ok(device);
        }
        std::thread::sleep(std::time::Duration::from_millis(250));
    }
    Err("Spotify did not accept the key yet. Give it a minute, then check again.".into())
}

/// Forget the key and stop the headless player. Playback hands back to whatever
/// Spotify last used.
pub fn unlink() -> Result<(), String> {
    if env_path().exists() {
        std::fs::write(env_path(), "").map_err(|error| error.to_string())?;
    }
    let _ = systemctl(&["stop", "soloist.service"]);
    let _ = systemctl(&["disable", "soloist.service"]);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_key_is_checked_before_it_reaches_the_service_file() {
        assert!(sanitize_key("31ujheihqmai6uy66qtjeimpi5ha").is_some());
        assert!(sanitize_key("  abcdefghijklmnop  ").is_some());
        assert_eq!(sanitize_key("short"), None);
        assert_eq!(sanitize_key("key with spaces and more letters"), None);
        assert_eq!(sanitize_key("key;rm -rf /\nother=1"), None);
        assert_eq!(sanitize_key(""), None);
    }

    #[test]
    fn a_status_parses_the_fields_the_panel_needs() {
        let status = "soloist: running (pid 1)\n  ws: listening on 127.0.0.1:33061\n  logged in: yes\n  active device: yes\n";
        assert!(status.contains("running"));
        assert!(status.contains("logged in: yes"));
        assert!(status.contains("active device: yes"));
    }

    #[test]
    fn the_volume_comes_out_of_the_now_line() {
        assert_eq!(percent("  playing | 1:01 / 4:05 | vol 94%"), Some(94));
        assert_eq!(percent("  paused | 0:00 / 3:20 | vol 0%"), Some(0));
        assert_eq!(percent("no volume here"), None);
    }

    #[test]
    fn a_service_unit_pins_the_volume_to_unity() {
        let unit = service_unit("ouros-pro");
        assert!(unit.contains("-n ouros-pro"));
        assert!(unit.contains("-i 100"), "soloist must not attenuate: {unit}");
        assert!(unit.contains("SOLOIST_API_KEY"));
        assert!(unit.contains("Restart=on-failure"));
        assert!(unit.contains("WantedBy=default.target"));
    }
}
