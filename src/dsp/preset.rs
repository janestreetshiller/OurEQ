

use super::eq::{BAND_COUNT, Band, BandKind, EqSettings};

#[derive(Clone, Debug, PartialEq)]
pub struct Preset {
    pub name: String,
    pub settings: EqSettings,
}

impl Preset {
    fn new(name: &str, settings: EqSettings) -> Self {
        Self {
            name: name.to_string(),
            settings: settings.sanitized(),
        }
    }
}

fn shaped(nodes: &[(usize, BandKind, f32, f32, f32)]) -> EqSettings {
    let mut settings = EqSettings::flat();
    for &(index, kind, freq, gain_db, q) in nodes {
        if index < BAND_COUNT {
            settings.bands[index] = Band::new(kind, freq, gain_db, q);
        }
    }
    settings
}

pub fn builtin_presets() -> Vec<Preset> {
    vec![
        Preset::new("Flat", EqSettings::flat()),
        Preset::new(
            "Bass Lift",
            shaped(&[
                (0, BandKind::LowShelf, 80.0, 5.5, 0.7),
                (1, BandKind::Peaking, 140.0, 2.5, 0.8),
                (2, BandKind::Peaking, 320.0, -0.8, 1.0),
                (9, BandKind::HighShelf, 11_000.0, -1.0, 0.7),
            ]),
        ),
        Preset::new(
            "Vocal Presence",
            shaped(&[
                (0, BandKind::HighPass, 75.0, 0.0, 0.7),
                (2, BandKind::Peaking, 320.0, -1.8, 1.1),
                (4, BandKind::Peaking, 2_600.0, 2.6, 1.2),
                (5, BandKind::Peaking, 4_800.0, 2.0, 1.4),
                (7, BandKind::Peaking, 9_000.0, 1.2, 1.0),
            ]),
        ),
        Preset::new(
            "Headphones",
            shaped(&[
                (0, BandKind::LowShelf, 55.0, 4.0, 0.7),
                (3, BandKind::Peaking, 1_100.0, -0.6, 1.0),
                (4, BandKind::Peaking, 3_200.0, -1.5, 1.2),
                (6, BandKind::Peaking, 6_400.0, 1.2, 1.0),
                (9, BandKind::HighShelf, 10_000.0, 2.0, 0.7),
            ]),
        ),
        Preset::new(
            "Loudness",
            shaped(&[
                (0, BandKind::LowShelf, 100.0, 6.0, 0.7),
                (3, BandKind::Peaking, 1_000.0, -1.5, 0.9),
                (9, BandKind::HighShelf, 9_500.0, 4.0, 0.7),
            ]),
        ),
        Preset::new(
            "Late Night",
            shaped(&[
                (0, BandKind::LowShelf, 120.0, 2.0, 0.7),
                (4, BandKind::Peaking, 2_000.0, -1.2, 1.0),
                (5, BandKind::Peaking, 4_000.0, -2.0, 1.2),
                (9, BandKind::HighShelf, 8_500.0, -3.0, 0.7),
            ]),
        ),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn built_ins_are_named_and_distinct() {
        let presets = builtin_presets();
        assert!(presets.len() >= 5);
        let names: Vec<&str> = presets.iter().map(|preset| preset.name.as_str()).collect();
        let mut sorted = names.clone();
        sorted.sort_unstable();
        sorted.dedup();
        assert_eq!(sorted.len(), names.len(), "preset names repeat");
        assert!(names.iter().all(|name| !name.trim().is_empty()));
    }

    #[test]
    fn every_built_in_stays_inside_the_node_limits() {
        for preset in builtin_presets() {
            let mut settings = preset.settings;
            let original = settings;
            settings.sanitize();
            assert_eq!(settings, original, "{} was out of range", preset.name);
            for band in settings.bands {
                assert!((super::eq::FREQ_MIN..=super::eq::FREQ_MAX).contains(&band.freq));
                assert!(band.gain_db.abs() <= super::eq::GAIN_LIMIT);
            }
        }
    }

    #[test]
    fn flat_is_actually_flat() {
        let flat = builtin_presets()
            .into_iter()
            .find(|preset| preset.name == "Flat")
            .expect("a flat preset");
        assert!(flat.settings.is_flat());
        assert!(flat.settings.curve(48_000.0, 32).iter().all(|point| point[1].abs() < 1e-4));
    }
}
