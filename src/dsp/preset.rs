use super::eq::{Band, BandKind, EqSettings};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Clone, Debug, PartialEq)]
pub struct Preset {
    pub name: String,
    pub settings: EqSettings,
}

impl Preset {
    pub fn new(name: &str, settings: EqSettings) -> Self {
        Self {
            name: name.to_string(),
            settings: settings.sanitized(),
        }
    }
}

fn shaped(nodes: &[(usize, BandKind, f32, f32, f32)]) -> EqSettings {
    let mut settings = EqSettings::flat();
    for &(index, kind, freq, gain_db, q) in nodes {
        settings.bands[index] = Band::new(kind, freq, gain_db, q);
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
                (5, BandKind::HighShelf, 11_000.0, -1.0, 0.7),
            ]),
        ),
        Preset::new(
            "Vocal Presence",
            shaped(&[
                (0, BandKind::HighPass, 75.0, 0.0, 0.7),
                (1, BandKind::Peaking, 320.0, -1.8, 1.1),
                (2, BandKind::Peaking, 2_600.0, 2.6, 1.2),
                (3, BandKind::Peaking, 4_800.0, 2.0, 1.4),
                (4, BandKind::Peaking, 9_000.0, 1.2, 1.0),
            ]),
        ),
        Preset::new(
            "Headphones",
            shaped(&[
                (0, BandKind::LowShelf, 55.0, 4.0, 0.7),
                (2, BandKind::Peaking, 1_100.0, -0.6, 1.0),
                (3, BandKind::Peaking, 3_200.0, -1.5, 1.2),
                (4, BandKind::Peaking, 6_400.0, 1.2, 1.0),
                (5, BandKind::HighShelf, 10_000.0, 2.0, 0.7),
            ]),
        ),
        Preset::new(
            "Loudness",
            shaped(&[
                (0, BandKind::LowShelf, 100.0, 6.0, 0.7),
                (2, BandKind::Peaking, 1_000.0, -1.5, 0.9),
                (5, BandKind::HighShelf, 9_500.0, 4.0, 0.7),
            ]),
        ),
        Preset::new(
            "Late Night",
            shaped(&[
                (0, BandKind::LowShelf, 120.0, 2.0, 0.7),
                (2, BandKind::Peaking, 2_000.0, -1.2, 1.0),
                (3, BandKind::Peaking, 4_000.0, -2.0, 1.2),
                (5, BandKind::HighShelf, 8_500.0, -3.0, 0.7),
            ]),
        ),
    ]
}

/// The names a preset may take on disk: anything that cannot escape the preset
/// directory or confuse a shell.
pub fn sanitized_name(name: &str) -> Option<String> {
    let trimmed = name.trim();
    if trimmed.is_empty()
        || trimmed.len() > 64
        || trimmed.contains('/')
        || trimmed.contains('\\')
        || trimmed.contains("..")
    {
        return None;
    }
    let cleaned: String = trimmed
        .chars()
        .filter(|character| {
            character.is_alphanumeric() || matches!(character, ' ' | '-' | '_' | '.' | '&' | '+')
        })
        .collect();
    let cleaned = cleaned.trim().trim_matches('.').to_string();
    if cleaned.is_empty() || cleaned.to_lowercase() == "flat" {
        // Flat is the hardware state; saving over it would be confusing.
        return None;
    }
    Some(cleaned)
}

#[derive(Serialize, Deserialize)]
struct PresetFile {
    name: String,
    settings: EqSettings,
}

/// Saved presets on disk. Kept separate from the panel so the file rules can be
/// tested without a window.
#[derive(Clone, Debug)]
pub struct PresetStore {
    directory: PathBuf,
}

impl PresetStore {
    pub fn new(directory: PathBuf) -> Self {
        Self { directory }
    }

    fn path(&self, name: &str) -> Option<PathBuf> {
        sanitized_name(name).map(|name| self.directory.join(format!("{name}.json")))
    }

    pub fn list(&self) -> Vec<Preset> {
        let Ok(entries) = fs::read_dir(&self.directory) else {
            return Vec::new();
        };
        let mut saved: Vec<Preset> = entries
            .flatten()
            .filter(|entry| {
                entry
                    .path()
                    .extension()
                    .is_some_and(|extension| extension == "json")
            })
            .filter_map(|entry| {
                let name = entry.path().file_stem()?.to_string_lossy().to_string();
                let text = fs::read_to_string(entry.path()).ok()?;
                let settings = read_settings(&text)?;
                Some(Preset::new(&name, settings))
            })
            .collect();
        saved.sort_by_key(|preset| preset.name.to_lowercase());
        saved
    }

    pub fn save(&self, name: &str, settings: &EqSettings) -> Result<String, String> {
        let name = sanitized_name(name).ok_or("Give the preset a name")?;
        fs::create_dir_all(&self.directory).map_err(|error| error.to_string())?;
        let body = serde_json::to_vec_pretty(&PresetFile {
            name: name.clone(),
            settings: settings.sanitized(),
        })
        .map_err(|error| error.to_string())?;
        let path = self.directory.join(format!("{name}.json"));
        let temporary = path.with_extension("json.tmp");
        fs::write(&temporary, body).map_err(|error| error.to_string())?;
        fs::rename(&temporary, &path).map_err(|error| error.to_string())?;
        Ok(name)
    }

    pub fn rename(&self, from: &str, to: &str) -> Result<String, String> {
        let source = self.path(from).ok_or("That preset has no file")?;
        let name = sanitized_name(to).ok_or("Give the preset a name")?;
        if !source.exists() {
            return Err("That preset is not saved on disk".into());
        }
        let destination = self.directory.join(format!("{name}.json"));
        if destination.exists() {
            return Err("A preset already has that name".into());
        }
        fs::rename(&source, &destination).map_err(|error| error.to_string())?;
        Ok(name)
    }

    pub fn delete(&self, name: &str) -> Result<(), String> {
        let path = self.path(name).ok_or("That preset has no file")?;
        fs::remove_file(path).map_err(|error| error.to_string())
    }

    pub fn export(&self, name: &str, destination: &Path) -> Result<PathBuf, String> {
        let preset = self
            .list()
            .into_iter()
            .find(|preset| preset.name == name)
            .ok_or("That preset is not saved on disk")?;
        let body = serde_json::to_vec_pretty(&PresetFile {
            name: preset.name.clone(),
            settings: preset.settings,
        })
        .map_err(|error| error.to_string())?;
        let target = if destination.is_dir() {
            destination.join(format!("{}.json", preset.name))
        } else {
            destination.to_path_buf()
        };
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent).map_err(|error| error.to_string())?;
        }
        fs::write(&target, body).map_err(|error| error.to_string())?;
        Ok(target)
    }

    /// Import a preset file, either the envelope this application writes or a
    /// bare settings document from an older copy.
    pub fn import(&self, source: &Path) -> Result<Preset, String> {
        let text = fs::read_to_string(source).map_err(|error| error.to_string())?;
        let settings = read_settings(&text).ok_or("That file is not a preset")?;
        let name = source
            .file_stem()
            .map(|stem| stem.to_string_lossy().to_string())
            .and_then(|stem| sanitized_name(&stem))
            .ok_or("That file has no usable name")?;
        self.save(&name, &settings)?;
        Ok(Preset::new(&name, settings))
    }
}

fn read_settings(text: &str) -> Option<EqSettings> {
    let value: serde_json::Value = serde_json::from_str(text).ok()?;
    // Inspect the envelope before deserializing settings: their field defaults
    // would otherwise accept an unnamed wrapper as a flat shape, even when its
    // nested bands are invalid.
    let serde_json::Value::Object(mut fields) = value else {
        return None;
    };
    let settings = fields
        .remove("settings")
        .unwrap_or_else(|| serde_json::Value::Object(fields));
    serde_json::from_value(settings)
        .ok()
        .map(|settings: EqSettings| settings.sanitized())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let directory = std::env::temp_dir().join(format!(
            "oureq-presets-{}-{name}",
            std::process::id()
        ));
        std::fs::remove_dir_all(&directory).ok();
        fs::create_dir_all(&directory).unwrap();
        directory
    }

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
                assert!((super::super::eq::FREQ_MIN..=super::super::eq::FREQ_MAX).contains(&band.freq));
                assert!(band.gain_db.abs() <= super::super::eq::GAIN_LIMIT);
            }
        }
    }

    #[test]
    fn built_ins_keep_every_audible_filter_in_six_nodes_with_the_high_shelf_last() {
        let expected: &[&[Band]] = &[
            &[],
            &[
                Band::new(BandKind::LowShelf, 80.0, 5.5, 0.7),
                Band::new(BandKind::Peaking, 140.0, 2.5, 0.8),
                Band::new(BandKind::Peaking, 320.0, -0.8, 1.0),
                Band::new(BandKind::HighShelf, 11_000.0, -1.0, 0.7),
            ],
            &[
                Band::new(BandKind::HighPass, 75.0, 0.0, 0.7),
                Band::new(BandKind::Peaking, 320.0, -1.8, 1.1),
                Band::new(BandKind::Peaking, 2_600.0, 2.6, 1.2),
                Band::new(BandKind::Peaking, 4_800.0, 2.0, 1.4),
                Band::new(BandKind::Peaking, 9_000.0, 1.2, 1.0),
            ],
            &[
                Band::new(BandKind::LowShelf, 55.0, 4.0, 0.7),
                Band::new(BandKind::Peaking, 1_100.0, -0.6, 1.0),
                Band::new(BandKind::Peaking, 3_200.0, -1.5, 1.2),
                Band::new(BandKind::Peaking, 6_400.0, 1.2, 1.0),
                Band::new(BandKind::HighShelf, 10_000.0, 2.0, 0.7),
            ],
            &[
                Band::new(BandKind::LowShelf, 100.0, 6.0, 0.7),
                Band::new(BandKind::Peaking, 1_000.0, -1.5, 0.9),
                Band::new(BandKind::HighShelf, 9_500.0, 4.0, 0.7),
            ],
            &[
                Band::new(BandKind::LowShelf, 120.0, 2.0, 0.7),
                Band::new(BandKind::Peaking, 2_000.0, -1.2, 1.0),
                Band::new(BandKind::Peaking, 4_000.0, -2.0, 1.2),
                Band::new(BandKind::HighShelf, 8_500.0, -3.0, 0.7),
            ],
        ];
        let presets = builtin_presets();
        assert_eq!(presets.len(), expected.len());
        for (preset, expected) in presets.iter().zip(expected) {
            assert_eq!(preset.settings.bands.len(), 6);
            assert_eq!(preset.settings.bands[5].kind, BandKind::HighShelf);
            let active: Vec<Band> = preset.settings.bands.iter().copied().filter(|band| !band.is_flat()).collect();
            assert_eq!(active, *expected, "{} lost an audible filter", preset.name);
            assert!(active.len() <= 5);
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

    #[test]
    fn a_preset_saves_lists_and_deletes() {
        let directory = scratch("save");
        let store = PresetStore::new(directory.clone());
        let mut settings = EqSettings::flat();
        settings.bands[1].gain_db = 2.5;
        settings.reverb = super::super::eq::ReverbSettings { mix: 0.4, decay_seconds: 2.5, tone: 0.3 };
        assert_eq!(store.save("Warm Room", &settings).unwrap(), "Warm Room");
        let saved = store.list();
        assert_eq!(saved.len(), 1);
        assert_eq!(saved[0].name, "Warm Room");
        assert_eq!(saved[0].settings.bands[1].gain_db, 2.5);
        assert_eq!(saved[0].settings.reverb, settings.reverb);
        store.delete("Warm Room").unwrap();
        assert!(store.list().is_empty());
        fs::remove_dir_all(&directory).ok();
    }

    #[test]
    fn saving_twice_overwrites_rather_than_duplicates() {
        let directory = scratch("overwrite");
        let store = PresetStore::new(directory.clone());
        let mut settings = EqSettings::flat();
        settings.bands[0].gain_db = 1.0;
        store.save("Desk", &settings).unwrap();
        settings.bands[0].gain_db = 3.0;
        store.save("Desk", &settings).unwrap();
        let saved = store.list();
        assert_eq!(saved.len(), 1);
        assert_eq!(saved[0].settings.bands[0].gain_db, 3.0);
        fs::remove_dir_all(&directory).ok();
    }

    #[test]
    fn a_preset_renames_and_keeps_its_shape() {
        let directory = scratch("rename");
        let store = PresetStore::new(directory.clone());
        let mut settings = EqSettings::flat();
        settings.bands[2].gain_db = 4.0;
        store.save("Old", &settings).unwrap();
        assert_eq!(store.rename("Old", "New").unwrap(), "New");
        let saved = store.list();
        assert_eq!(saved.len(), 1);
        assert_eq!(saved[0].name, "New");
        assert_eq!(saved[0].settings.bands[2].gain_db, 4.0);
        assert!(store.rename("New", "New").is_err() || store.list().len() == 1);
        fs::remove_dir_all(&directory).ok();
    }

    #[test]
    fn a_preset_exports_and_imports() {
        let directory = scratch("export");
        let store = PresetStore::new(directory.join("presets"));
        let mut settings = EqSettings::flat();
        settings.bands[4].gain_db = -3.5;
        settings.bands[4].q = 2.0;
        store.save("Portable", &settings).unwrap();
        let out = directory.join("out");
        fs::create_dir_all(&out).unwrap();
        let exported = store.export("Portable", &out).unwrap();
        assert!(exported.exists());

        let other = PresetStore::new(directory.join("other"));
        let imported = other.import(&exported).unwrap();
        assert_eq!(imported.name, "Portable");
        assert_eq!(imported.settings.bands[4].gain_db, -3.5);
        assert_eq!(other.list().len(), 1);
        fs::remove_dir_all(&directory).ok();
    }

    #[test]
    fn an_older_preset_file_still_imports() {
        let directory = scratch("legacy");
        let store = PresetStore::new(directory.join("presets"));
        let legacy = directory.join("Legacy.json");
        let mut settings = EqSettings::flat();
        settings.bands[0].gain_db = 6.0;
        let mut document = serde_json::to_value(settings).unwrap();
        document.as_object_mut().unwrap().remove("reverb");
        fs::write(&legacy, serde_json::to_vec(&document).unwrap()).unwrap();
        let imported = store.import(&legacy).unwrap();
        assert_eq!(imported.name, "Legacy");
        assert_eq!(imported.settings.bands[0].gain_db, 6.0);
        assert_eq!(imported.settings.reverb, super::super::eq::ReverbSettings::default());
        fs::remove_dir_all(&directory).ok();
    }

    #[test]
    fn legacy_ten_node_imports_migrate_bare_named_and_unnamed_envelopes() {
        let directory = scratch("legacy-ten");
        let store = PresetStore::new(directory.join("presets"));
        let mut bands = [Band::default(); 10];
        bands[8] = Band::new(BandKind::HighPass, 65.0, 0.0, 0.8);
        bands[9] = Band::new(BandKind::HighShelf, 10_000.0, 4.0, 0.9);
        let legacy = serde_json::json!({
            "bands": bands,
            "trim_db": -3.0,
            "solo": 9,
            "auto_gain": false,
            "limiter": false,
            "analyze": "post"
        });
        let documents = [
            legacy.clone(),
            serde_json::json!({ "name": "Named", "settings": legacy.clone() }),
            serde_json::json!({ "settings": legacy }),
        ];
        for (index, document) in documents.into_iter().enumerate() {
            let source = directory.join(format!("Legacy-{index}.json"));
            fs::write(&source, serde_json::to_vec(&document).unwrap()).unwrap();
            let imported = store.import(&source).unwrap();
            assert_eq!(imported.settings.bands.len(), 6);
            assert_eq!(imported.settings.bands[4], bands[8]);
            assert_eq!(imported.settings.bands[5], bands[9]);
            assert_eq!(imported.settings.solo, Some(5));
            assert_eq!(imported.settings.level_db, -3.0);
            assert!(!imported.settings.limiter);
            assert_eq!(imported.settings.analyze, super::super::eq::Analysis::Post);
            assert_eq!(imported.settings.reverb, super::super::eq::ReverbSettings::default());
        }
        assert_eq!(store.list().len(), 3);
        fs::remove_dir_all(&directory).ok();
    }

    #[test]
    fn invalid_band_counts_are_rejected_in_every_preset_envelope() {
        for count in [0, 5, 7, 9, 11] {
            let settings = serde_json::json!({ "bands": vec![Band::default(); count] });
            let documents = [
                settings.clone(),
                serde_json::json!({ "name": "Invalid", "settings": settings.clone() }),
                serde_json::json!({ "settings": settings }),
            ];
            for document in documents {
                assert!(read_settings(&document.to_string()).is_none(), "accepted {count} bands");
            }
        }
    }

    #[test]
    fn names_that_could_escape_the_directory_are_refused() {
        assert!(sanitized_name("../../etc/passwd").is_none());
        assert!(sanitized_name("").is_none());
        assert!(sanitized_name("   ").is_none());
        assert!(sanitized_name("Flat").is_none());
        assert_eq!(sanitized_name("  Bass & Treble  ").as_deref(), Some("Bass & Treble"));
        assert!(sanitized_name(&"x".repeat(80)).is_none());
    }
}
