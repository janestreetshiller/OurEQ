use super::biquad::{Biquad, BiquadState};
use super::reverb::Reverb;
use serde::{Deserialize, Serialize};

pub const BAND_COUNT: usize = 6;
pub const SECTIONS_PER_BAND: usize = 4;
pub const PASS_SLOPES: [u8; SECTIONS_PER_BAND] = [12, 24, 36, 48];
const SECTION_COUNT: usize = BAND_COUNT * SECTIONS_PER_BAND;

pub const FREQ_MIN: f32 = 20.0;

pub const FREQ_MAX: f32 = 20_000.0;

pub const GAIN_LIMIT: f32 = 18.0;

/// The outer Q limits any band can reach. Each kind narrows this further:
/// a shelf that is narrower than a third of an octave is a peak, and a pass
/// filter above a couple of octaves rings. The panel asks the band for the
/// range it may use, so a control can never be dragged into a value the kind
/// does not have.
pub const Q_MIN: f32 = 0.20;
pub const Q_MAX: f32 = 18.0;

pub const LEVEL_MIN_DB: f32 = -60.0;
pub const LEVEL_MAX_DB: f32 = 0.0;

pub const FADE_SAMPLES: u32 = 480;


/// The limiter's ceiling: full scale. A signal that stays below it is
/// untouched, so a flat shape passes through bit for bit; a boosted one that
/// would run past it is held here and the panel says so.
pub const LIMIT_THRESHOLD_DB: f32 = 0.0;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BandKind {
    LowShelf,
    Peaking,
    HighShelf,
    LowPass,
    HighPass,
}

impl BandKind {
    pub const ALL: [Self; 5] = [
        Self::Peaking,
        Self::LowShelf,
        Self::HighShelf,
        Self::LowPass,
        Self::HighPass,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::LowShelf => "Low shelf",
            Self::Peaking => "Peak",
            Self::HighShelf => "High shelf",
            Self::LowPass => "Low pass",
            Self::HighPass => "High pass",
        }
    }

    pub fn short_label(self) -> &'static str {
        match self {
            Self::LowShelf => "LS",
            Self::Peaking => "PK",
            Self::HighShelf => "HS",
            Self::LowPass => "LP",
            Self::HighPass => "HP",
        }
    }

    pub fn uses_gain(self) -> bool {
        matches!(self, Self::LowShelf | Self::Peaking | Self::HighShelf)
    }

    /// The Q values this kind is allowed to take. Peaks use the whole musical
    /// range; shelves are a transition, so their Q is a slope between gentle
    /// and a third of an octave; pass filters stop short of resonance.
    pub fn q_range(self) -> (f32, f32) {
        match self {
            Self::Peaking => (Q_MIN, Q_MAX),
            Self::LowShelf | Self::HighShelf => (0.30, 1.50),
            Self::LowPass | Self::HighPass => (0.30, 8.00),
        }
    }

    /// Where a kind starts when it is switched in: a musical peak, a gentle
    /// shelf, and a Butterworth (0.707) pass filter.
    pub fn default_q(self) -> f32 {
        match self {
            Self::Peaking => 1.0,
            Self::LowShelf | Self::HighShelf => 0.70,
            Self::LowPass | Self::HighPass => 0.71,
        }
    }
}

/// Which side of the DSP the analyzer watches.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Analysis {
    Pre,
    Post,
}

impl Analysis {
    pub fn label(self) -> &'static str {
        match self {
            Self::Pre => "IN",
            Self::Post => "OUT",
        }
    }
}

const fn default_slope_db_oct() -> u8 { PASS_SLOPES[0] }

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct Band {
    pub kind: BandKind,
    pub freq: f32,
    pub gain_db: f32,
    pub q: f32,
    #[serde(default = "default_slope_db_oct")]
    pub slope_db_oct: u8,
}

impl Band {
    pub const fn new(kind: BandKind, freq: f32, gain_db: f32, q: f32) -> Self {
        Self {
            kind,
            freq,
            gain_db,
            q,
            slope_db_oct: default_slope_db_oct(),
        }
    }

    pub fn sanitize(&mut self) {
        self.freq = if self.freq.is_finite() {
            self.freq.clamp(FREQ_MIN, FREQ_MAX)
        } else {
            1_000.0
        };
        self.gain_db = if self.gain_db.is_finite() {
            self.gain_db.clamp(-GAIN_LIMIT, GAIN_LIMIT)
        } else {
            0.0
        };
        let (low, high) = self.kind.q_range();
        self.q = if self.q.is_finite() {
            self.q.clamp(low, high)
        } else {
            self.kind.default_q()
        };
        self.slope_db_oct = self.slope_stages() as u8 * 12;
    }

    /// Switch the node's type without leaving it outside the new type's
    /// constraints: a peak dragged to 12 becomes a shelf at the shelf's
    /// narrowest, and a node that stops using gain is flat.
    pub fn set_kind(&mut self, kind: BandKind) {
        if self.kind == kind {
            return;
        }
        self.kind = kind;
        if !kind.uses_gain() {
            self.gain_db = 0.0;
        }
        let (low, high) = kind.q_range();
        self.q = if (low..=high).contains(&self.q) {
            self.q
        } else {
            kind.default_q()
        };
        self.sanitize();
    }

    /// The peak's width in octaves, the way a console prints it: for a bell of
    /// Q, the −3 dB points sit `2/ln2 · asinh(1/2Q)` octaves apart. Shelves and
    /// pass filters do not have a bandwidth, so they return nothing.
    pub fn bandwidth_octaves(&self) -> Option<f32> {
        matches!(self.kind, BandKind::Peaking).then(|| {
            let q = f64::from(self.q.clamp(Q_MIN, Q_MAX));
            ((2.0 / std::f64::consts::LN_2) * (0.5 / q).asinh()) as f32
        })
    }

    pub fn q_range(&self) -> (f32, f32) {
        self.kind.q_range()
    }

    pub fn is_flat(&self) -> bool {
        self.kind.uses_gain() && self.gain_db == 0.0
    }

    fn slope_stages(&self) -> usize {
        usize::from((self.slope_db_oct.clamp(12, 48) + 6) / 12)
    }

    pub fn sections(&self, sample_rate: f32) -> [Biquad; SECTIONS_PER_BAND] {
        let mut sections = [Biquad::IDENTITY; SECTIONS_PER_BAND];
        match self.kind {
            BandKind::LowShelf => sections[0] = Biquad::low_shelf(sample_rate, self.freq, self.gain_db, self.q),
            BandKind::Peaking => sections[0] = Biquad::peaking(sample_rate, self.freq, self.gain_db, self.q),
            BandKind::HighShelf => sections[0] = Biquad::high_shelf(sample_rate, self.freq, self.gain_db, self.q),
            kind @ (BandKind::LowPass | BandKind::HighPass) => {
                let stages = self.slope_stages();
                let resonance = if stages == 1 { 1.0 } else {
                    (f64::from(self.q) / std::f64::consts::FRAC_1_SQRT_2).powf(1.0 / stages as f64)
                };
                for (index, section) in sections.iter_mut().take(stages).enumerate() {
                    // Butterworth poles, with resonance distributed so cutoff
                    // gain stays Q rather than multiplying with filter order.
                    let q = if stages == 1 { self.q } else {
                        let angle = std::f64::consts::PI * (2 * index + 1) as f64 / (4 * stages) as f64;
                        (resonance / (2.0 * angle.cos())) as f32
                    };
                    *section = if kind == BandKind::LowPass {
                        Biquad::low_pass(sample_rate, self.freq, q)
                    } else {
                        Biquad::high_pass(sample_rate, self.freq, q)
                    };
                }
            }
        }
        sections
    }

    pub fn magnitude_db(&self, freq: f32, sample_rate: f32) -> f32 {
        self.sections(sample_rate).iter().map(|section| section.magnitude_db(freq, sample_rate)).sum()
    }
}

impl Default for Band {
    fn default() -> Self {
        Self::new(BandKind::Peaking, 1_000.0, 0.0, 1.0)
    }
}

/// Reverb controls: Mix 0..=1 (dry by default), Decay 0.2..=8 seconds
/// (low-frequency RT60), and Tone 0..=1 (dark to bright).
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ReverbSettings {
    pub mix: f32,
    pub decay_seconds: f32,
    pub tone: f32,
}

impl Default for ReverbSettings {
    fn default() -> Self {
        Self { mix: 0.0, decay_seconds: 1.5, tone: 0.5 }
    }
}

impl ReverbSettings {
    pub fn sanitize(&mut self) {
        self.mix = if self.mix.is_finite() { self.mix.clamp(0.0, 1.0) } else { 0.0 };
        self.decay_seconds = if self.decay_seconds.is_finite() {
            self.decay_seconds.clamp(0.2, 8.0)
        } else { 1.5 };
        self.tone = if self.tone.is_finite() { self.tone.clamp(0.0, 1.0) } else { 0.5 };
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
pub struct EqSettings {
    pub bands: [Band; BAND_COUNT],
    pub level_db: f32,
    /// Persisted notice of a legacy boost capped at unity; never applied as gain.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub level_migration_db: Option<f32>,
    pub bypass: bool,
    /// Hear one node on its own, which is how a band is checked for a ring or a
    /// resonance it is meant to remove.
    pub solo: Option<usize>,
    /// The output limiter, on unless the owner turns it off.
    pub limiter: bool,
    pub analyze: Analysis,
    pub reverb: ReverbSettings,
}

impl Default for EqSettings {
    fn default() -> Self {
        let mut bands = [Band::default(); BAND_COUNT];
        bands[0] = Band::new(BandKind::LowShelf, 80.0, 0.0, 0.7);
        let centres = [250.0, 1_000.0, 3_000.0, 8_000.0];
        for (band, freq) in bands.iter_mut().skip(1).zip(centres) {
            *band = Band::new(BandKind::Peaking, freq, 0.0, 1.0);
        }
        bands[BAND_COUNT - 1] = Band::new(BandKind::HighShelf, 12_000.0, 0.0, 0.7);
        Self {
            bands,
            level_db: 0.0,
            level_migration_db: None,
            bypass: false,
            solo: None,
            limiter: true,
            analyze: Analysis::Post,
            reverb: ReverbSettings::default(),
        }
    }
}

/// Accept only the current six nodes or the former ten, without allocating an
/// intermediate JSON value or vector. All settings readers share this path.
struct StoredBands {
    bands: [Band; 10],
    len: usize,
}

impl Default for StoredBands {
    fn default() -> Self {
        let mut bands = [Band::default(); 10];
        bands[..BAND_COUNT].copy_from_slice(&EqSettings::default().bands);
        Self {
            bands,
            len: BAND_COUNT,
        }
    }
}

impl<'de> Deserialize<'de> for StoredBands {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct BandsVisitor;

        impl<'de> serde::de::Visitor<'de> for BandsVisitor {
            type Value = StoredBands;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("exactly six or ten equalizer bands")
            }

            fn visit_seq<A: serde::de::SeqAccess<'de>>(
                self,
                mut sequence: A,
            ) -> Result<Self::Value, A::Error> {
                let mut stored = StoredBands {
                    bands: [Band::default(); 10],
                    len: 0,
                };
                while let Some(band) = sequence.next_element::<Band>()? {
                    if stored.len == stored.bands.len() {
                        return Err(serde::de::Error::invalid_length(stored.len + 1, &self));
                    }
                    stored.bands[stored.len] = band;
                    stored.len += 1;
                }
                if stored.len != BAND_COUNT && stored.len != 10 {
                    return Err(serde::de::Error::invalid_length(stored.len, &self));
                }
                Ok(stored)
            }
        }

        deserializer.deserialize_seq(BandsVisitor)
    }
}

#[derive(Deserialize)]
#[serde(default)]
struct StoredEqSettings {
    bands: StoredBands,
    level_db: Option<f32>,
    level_migration_db: Option<f32>,
    trim_db: f32,
    bypass: bool,
    solo: Option<usize>,
    limiter: bool,
    analyze: Analysis,
    reverb: ReverbSettings,
}

impl Default for StoredEqSettings {
    fn default() -> Self {
        let settings = EqSettings::default();
        Self {
            bands: StoredBands::default(),
            level_db: None,
            level_migration_db: None,
            trim_db: 0.0,
            bypass: settings.bypass,
            solo: settings.solo,
            limiter: settings.limiter,
            analyze: settings.analyze,
            reverb: settings.reverb,
        }
    }
}

impl<'de> Deserialize<'de> for EqSettings {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let stored = StoredEqSettings::deserialize(deserializer)?;
        let mut indices: [usize; 10] = std::array::from_fn(|index| index);
        if stored.bands.len == 10 {
            // Keep every audible filter when it fits. Otherwise prefer a soloed
            // active node, then passes, then larger absolute gain; ties keep the
            // original index. A flat solo only wins a spare (flat) slot.
            indices.sort_unstable_by(|&left, &right| {
                let a = stored.bands.bands[left];
                let b = stored.bands.bands[right];
                (!b.is_flat())
                    .cmp(&!a.is_flat())
                    .then_with(|| (stored.solo == Some(right)).cmp(&(stored.solo == Some(left))))
                    .then_with(|| (!b.kind.uses_gain()).cmp(&!a.kind.uses_gain()))
                    .then_with(|| {
                        if a.kind.uses_gain() && b.kind.uses_gain() {
                            b.gain_db.abs().total_cmp(&a.gain_db.abs())
                        } else {
                            std::cmp::Ordering::Equal
                        }
                    })
                    .then_with(|| left.cmp(&right))
            });
            // Spare controls should still span the spectrum, not all cluster
            // in the first six legacy slots. Keep a flat solo, then fill the
            // widest logarithmic gaps without changing any audible filter.
            let first_flat = indices.iter().position(|&index| stored.bands.bands[index].is_flat()).unwrap_or(10);
            let log_freq: [f32; 10] = std::array::from_fn(|index| {
                stored.bands.bands[index].freq.clamp(FREQ_MIN, FREQ_MAX).ln()
            });
            for slot in first_flat.min(BAND_COUNT)..BAND_COUNT {
                if stored.solo == Some(indices[slot]) {
                    continue;
                }
                let distance = |index: usize| {
                    if slot == 0 {
                        -log_freq[index]
                    } else {
                        indices[..slot].iter().map(|&kept| {
                            (log_freq[index] - log_freq[kept]).abs()
                        }).fold(f32::INFINITY, f32::min)
                    }
                };
                let next = (slot..10).max_by(|&left, &right| {
                    distance(indices[left]).total_cmp(&distance(indices[right]))
                        .then_with(|| indices[right].cmp(&indices[left]))
                }).unwrap();
                indices.swap(slot, next);
            }
            // The cascade must retain the owner's relative order, not the
            // strength ranking used to choose the six surviving nodes.
            indices[..BAND_COUNT].sort_unstable();
        }
        Ok(Self {
            bands: std::array::from_fn(|index| stored.bands.bands[indices[index]]),
            // Legacy boosts cannot become a second, hidden master. Capping
            // them at unity only reduces gain; saved attenuation is retained.
            level_db: stored.level_db.unwrap_or(stored.trim_db.min(LEVEL_MAX_DB)),
            level_migration_db: stored.level_migration_db.or_else(|| {
                (stored.level_db.is_none() && stored.trim_db > 0.0).then_some(stored.trim_db)
            }),
            bypass: stored.bypass,
            solo: stored
                .solo
                .and_then(|solo| indices[..BAND_COUNT].iter().position(|&index| index == solo)),
            limiter: stored.limiter,
            analyze: stored.analyze,
            reverb: stored.reverb,
        })
    }
}

impl EqSettings {
    pub fn flat() -> Self {
        let mut settings = Self::default();
        for band in &mut settings.bands {
            band.gain_db = 0.0;
        }
        settings
    }

    pub fn sanitize(&mut self) {
        for band in &mut self.bands {
            band.sanitize();
        }
        self.level_db = if self.level_db.is_finite() {
            self.level_db.clamp(LEVEL_MIN_DB, LEVEL_MAX_DB)
        } else {
            LEVEL_MIN_DB
        };
        self.level_migration_db = self.level_migration_db.filter(|gain| gain.is_finite() && *gain > 0.0);
        self.solo = self.solo.filter(|index| *index < BAND_COUNT);
        self.reverb.sanitize();
    }

    pub fn sanitized(mut self) -> Self {
        self.sanitize();
        self
    }

    #[allow(dead_code)]
    pub fn is_flat(&self) -> bool {
        self.bands.iter().all(Band::is_flat) && self.level_db == 0.0 && self.reverb.mix == 0.0
    }

    /// Move a band to a new place in the row. The row is the owner's order, and
    /// the audio follows it because the cascade is built from the same array.
    pub fn reorder(&mut self, from: usize, to: usize) {
        if from == to || from >= BAND_COUNT || to >= BAND_COUNT {
            return;
        }
        let band = self.bands[from];
        if from < to {
            self.bands.copy_within(from + 1..=to, from);
        } else {
            self.bands.copy_within(to..from, to + 1);
        }
        self.bands[to] = band;
        if let Some(solo) = self.solo {
            self.solo = Some(match solo {
                index if index == from => to,
                index if from < to && index > from && index <= to => index - 1,
                index if to < from && index >= to && index < from => index + 1,
                index => index,
            });
        }
    }

    pub fn magnitude_db(&self, freq: f32, sample_rate: f32) -> f32 {
        self.bands.iter().enumerate()
            .filter(|(index, _)| self.solo.is_none_or(|solo| solo == *index))
            .map(|(_, band)| band.magnitude_db(freq, sample_rate))
            .sum()
    }

    fn sections(&self, sample_rate: f32) -> [Biquad; SECTION_COUNT] {
        let mut sections = [Biquad::IDENTITY; SECTION_COUNT];
        for (index, band) in self.bands.iter().enumerate() {
            if self.solo.is_none_or(|solo| solo == index) {
                let first = index * SECTIONS_PER_BAND;
                sections[first..first + SECTIONS_PER_BAND].copy_from_slice(&band.sections(sample_rate));
            }
        }
        sections
    }


    #[allow(dead_code)]
    pub fn curve(&self, sample_rate: f32, points: usize) -> Vec<[f32; 2]> {
        let points = points.clamp(2, 4_096);
        let span = (FREQ_MAX / FREQ_MIN).ln();
        (0..points)
            .map(|index| {
                let position = index as f32 / (points - 1) as f32;
                let freq = FREQ_MIN * (position * span).exp();
                [freq, self.magnitude_db(freq, sample_rate)]
            })
            .collect()
    }

}

fn level_gain(level_db: f32) -> f64 {
    if level_db <= LEVEL_MIN_DB { 0.0 } else { 10f64.powf(f64::from(level_db) / 20.0) }
}

fn active_mask(sections: impl Iterator<Item = bool>) -> u32 {
    sections.enumerate().fold(0, |mask, (index, active)| mask | (u32::from(active) << index))
}


/// What the processor saw while rendering the last block.
#[derive(Clone, Copy, Debug, Default)]
pub struct Report {
    pub peak: f32,
    pub reduction_db: f32,
}

pub struct EqProcessor {
    settings: EqSettings,
    sample_rate: f32,
    channels: usize,
    sections: [Biquad; SECTION_COUNT],
    ramp_start: [Biquad; SECTION_COUNT],
    targets: [Biquad; SECTION_COUNT],
    active: u32,
    blend: [f64; SECTION_COUNT],
    blend_start: [f64; SECTION_COUNT],
    blend_target: [f64; SECTION_COUNT],
    states: Vec<[BiquadState; SECTION_COUNT]>,
    fade_remaining: u32,
    fade_total: u32,
    gain_remaining: u32,
    gain_step: f64,
    output_gain: f64,
    gain_target: f64,
    wet: f32,
    wet_target: f32,
    peak: f32,
    limiter_gain: f32,
    limiter_peak: f32,
    limiter_previous_peak: f32,
    limiter_window: u32,
    limiter_window_frames: u32,
    reduction_db: f32,
    release: f32,
    reverb: Reverb,
}

impl EqProcessor {

    pub fn new(settings: EqSettings, channels: usize, sample_rate: f32) -> Self {
        let settings = settings.sanitized();
        let channels = channels.max(1);
        let sections = settings.sections(sample_rate);
        let output_gain = level_gain(settings.level_db);
        let blend = std::array::from_fn(|index| if sections[index].is_identity() { 0.0 } else { 1.0 });
        let wet_target = if settings.bypass { 0.0 } else { 1.0 };
        Self {
            settings, sample_rate, channels,
            sections, ramp_start: sections, targets: sections,
            active: active_mask(sections.iter().map(|section| !section.is_identity())),
            blend, blend_start: blend, blend_target: blend,
            states: vec![[BiquadState::default(); SECTION_COUNT]; channels],
            fade_remaining: 0,
            fade_total: (sample_rate / 48_000.0 * FADE_SAMPLES as f32).round().max(1.0) as u32,
            gain_remaining: 0, gain_step: 0.0, output_gain, gain_target: output_gain,
            wet: wet_target, wet_target, peak: 0.0, limiter_gain: 1.0, reduction_db: 0.0,
            limiter_peak: 0.0, limiter_previous_peak: 0.0, limiter_window: 0,
            limiter_window_frames: (sample_rate * 0.050).round().max(1.0) as u32,
            release: 1.0 - (-1.0f32 / (0.160 * sample_rate)).exp(),
            reverb: Reverb::new(settings.reverb, channels, sample_rate),
        }
    }

    pub fn settings(&self) -> &EqSettings { &self.settings }

    pub(crate) fn master_is_silent(&self) -> bool {
        self.output_gain == 0.0 && self.gain_target == 0.0
    }

    pub(crate) fn retune_rate(&mut self, sample_rate: f32) {
        self.sample_rate = sample_rate;
        let sections = self.settings.sections(sample_rate);
        self.sections = sections;
        self.ramp_start = sections;
        self.targets = sections;
        self.active = active_mask(sections.iter().map(|section| !section.is_identity()));
        self.blend = std::array::from_fn(|index| if self.active & (1 << index) != 0 { 1.0 } else { 0.0 });
        self.blend_start = self.blend;
        self.blend_target = self.blend;
        self.fade_remaining = 0;
        self.fade_total = (sample_rate / 48_000.0 * FADE_SAMPLES as f32).round().max(1.0) as u32;
        self.release = 1.0 - (-1.0f32 / (0.160 * sample_rate)).exp();
        self.limiter_window_frames = (sample_rate * 0.050).round().max(1.0) as u32;
        self.reverb.retune_rate(self.settings.reverb, sample_rate);
        self.reset_signal();
    }

    pub fn set_settings(&mut self, settings: EqSettings) {
        let settings = settings.sanitized();
        if settings == self.settings { return; }
        let shape_changed = settings.bands != self.settings.bands || settings.solo != self.settings.solo;
        let gain_changed = settings.level_db != self.settings.level_db;
        if shape_changed {
            self.targets = settings.sections(self.sample_rate);
            for index in 0..SECTION_COUNT {
                let to = self.targets[index];
                self.blend_start[index] = self.blend[index];
                self.blend_target[index] = if to.is_identity() { 0.0 } else { 1.0 };
                // Fade a section's output to dry before retiring its history.
                // Coefficient cancellation alone leaves a ringing state that
                // would be discarded in one sample at the end of the ramp.
                if to.is_identity() {
                    self.targets[index] = self.sections[index];
                } else if self.active & (1 << index) == 0 {
                    self.sections[index] = to;
                }
                self.ramp_start[index] = self.sections[index];
                if self.blend[index] != 0.0 || self.blend_target[index] != 0.0 {
                    self.active |= 1 << index;
                } else {
                    self.active &= !(1 << index);
                }
            }
            self.fade_remaining = self.fade_total;
        }
        if gain_changed {
            self.gain_target = level_gain(settings.level_db);
            self.gain_step = (self.gain_target - self.output_gain) / f64::from(self.fade_total);
            self.gain_remaining = self.fade_total;
        }
        self.wet_target = if settings.bypass { 0.0 } else { 1.0 };
        if !settings.limiter { self.reset_limiter(); }
        if settings.reverb != self.settings.reverb { self.reverb.set_settings(settings.reverb); }
        self.settings = settings;
    }

    pub(crate) fn reset_signal(&mut self) {
        self.states.fill([BiquadState::default(); SECTION_COUNT]);
        self.reverb.reset();
        self.peak = 0.0;
        self.reduction_db = 0.0;
        self.reset_limiter();
    }

    fn reset_limiter(&mut self) {
        self.limiter_gain = 1.0;
        self.limiter_peak = 0.0;
        self.limiter_previous_peak = 0.0;
        self.limiter_window = 0;
    }

    pub fn take_report(&mut self) -> Report {
        Report {
            peak: std::mem::take(&mut self.peak),
            reduction_db: std::mem::take(&mut self.reduction_db),
        }
    }

    pub fn process_interleaved(&mut self, samples: &mut [f32]) {
        let threshold = 10f32.powf(LIMIT_THRESHOLD_DB / 20.0);
        let wet_step = 1.0 / self.fade_total as f32;
        let mut lowest_gain = if self.settings.limiter { self.limiter_gain } else { 1.0 };
        for frame in samples.chunks_exact_mut(self.channels) {
            if self.fade_remaining > 0 {
                self.fade_remaining -= 1;
                if self.fade_remaining == 0 {
                    self.sections = self.targets;
                    self.blend = self.blend_target;
                    self.active = active_mask(self.blend.iter().map(|blend| *blend != 0.0));
                    for states in &mut self.states {
                        for (index, state) in states.iter_mut().enumerate() {
                            if self.active & (1 << index) == 0 { state.reset(); }
                        }
                    }
                } else {
                    let progress = 1.0 - f64::from(self.fade_remaining) / f64::from(self.fade_total);
                    for index in 0..SECTION_COUNT {
                        self.sections[index] = self.ramp_start[index].interpolate(self.targets[index], progress);
                        self.blend[index] = (self.blend_target[index] - self.blend_start[index])
                            .mul_add(progress, self.blend_start[index]);
                    }
                }
            }
            if self.gain_remaining > 0 {
                self.gain_remaining -= 1;
                self.output_gain = if self.gain_remaining == 0 {
                    self.gain_target
                } else {
                    self.output_gain + self.gain_step
                };
            }
            if self.wet < self.wet_target { self.wet = (self.wet + wet_step).min(self.wet_target); }
            else if self.wet > self.wet_target { self.wet = (self.wet - wet_step).max(self.wet_target); }
            self.reverb.advance_frame();
            let mut frame_peak = 0.0f32;
            for (channel, (sample, states)) in frame.iter_mut().zip(&mut self.states).enumerate() {
                // Reject malformed upstream samples before they poison filter
                // histories or reverb feedback; valid PCM remains untouched.
                let dry = if sample.is_finite() { f64::from(*sample) } else { 0.0 };
                let mut rendered = dry;
                let mut active = self.active;
                while active != 0 {
                    let index = active.trailing_zeros() as usize;
                    active &= active - 1;
                    let filtered = self.sections[index].process(&mut states[index], rendered);
                    rendered = if self.blend[index] == 1.0 { filtered }
                        else { rendered + (filtered - rendered) * self.blend[index] };
                }
                rendered = self.reverb.process(channel, rendered);
                let mixed = if self.wet == 0.0 || rendered == dry {
                    dry
                } else {
                    dry + (rendered - dry) * f64::from(self.wet)
                };
                *sample = if self.output_gain == 0.0 { 0.0 } else { (mixed * self.output_gain) as f32 };
                if !sample.is_finite() { *sample = 0.0; }
                frame_peak = frame_peak.max(sample.abs());
            }
            if self.settings.limiter {
                // Two adjacent peak windows prevent gain from recovering at
                // every bass zero crossing. Constant work/storage, no lookahead
                // latency; an old peak ages out within 100ms before release.
                if self.limiter_window == 0 {
                    self.limiter_previous_peak = self.limiter_peak;
                    self.limiter_peak = 0.0;
                    self.limiter_window = self.limiter_window_frames;
                }
                self.limiter_peak = self.limiter_peak.max(frame_peak);
                self.limiter_window -= 1;
                let held_peak = self.limiter_peak.max(self.limiter_previous_peak);
                let target = if held_peak > threshold { threshold / held_peak } else { 1.0 };
                if target < self.limiter_gain { self.limiter_gain = target; }
                else { self.limiter_gain += (target - self.limiter_gain) * self.release; }
                lowest_gain = lowest_gain.min(self.limiter_gain);
            }
            let gain = if self.settings.limiter { self.limiter_gain } else { 1.0 };
            for sample in frame {
                *sample *= gain;
                self.peak = self.peak.max(sample.abs());
            }
        }
        if self.settings.limiter {
            self.reduction_db = self.reduction_db.max(-20.0 * lowest_gain.max(1e-6).log10());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RATE: f32 = 48_000.0;

    fn sine(freq: f32, frames: usize, amplitude: f32) -> Vec<f32> {
        (0..frames)
            .flat_map(|index| {
                let sample = amplitude * (std::f32::consts::TAU * freq * index as f32 / RATE).sin();
                [sample, sample]
            })
            .collect()
    }

    /// The shape tests measure the curve itself, so the safety nets off.
    fn measured(mut settings: EqSettings) -> EqSettings {
        settings.limiter = false;
        settings
    }

    fn rendered_peak(settings: EqSettings, freq: f32) -> f32 {
        rendered_peak_at(settings, freq, 1.0)
    }

    fn rendered_peak_at(settings: EqSettings, freq: f32, amplitude: f32) -> f32 {
        let mut processor = EqProcessor::new(settings, 2, RATE);
        let mut block = sine(freq, 24_000, amplitude);
        processor.process_interleaved(&mut block);
        let tail = &block[block.len() / 2..];
        tail.iter().fold(0f32, |peak, sample| peak.max(sample.abs()))
    }

    #[test]
    fn pass_slopes_change_real_rejection_without_moving_cutoff_or_q() {
        for kind in [BandKind::LowPass, BandKind::HighPass] {
            for q in [0.3, 0.71, 1.0, 4.0, 8.0] {
                for slope in PASS_SLOPES {
                    let mut band = Band::new(kind, 1_000.0, 0.0, q);
                    band.slope_db_oct = slope;
                    let cutoff = band.magnitude_db(1_000.0, RATE);
                    assert!((cutoff - 20.0 * q.log10()).abs() < 0.003, "{kind:?}/{slope}/Q{q}: {cutoff}");
                }
            }
            for rate in [44_100.0, 48_000.0] {
                let mut previous_stop = 0.0;
                for slope in PASS_SLOPES {
                    let mut settings = measured(EqSettings::flat());
                    settings.bands[2] = Band::new(kind, 1_000.0, 0.0, 0.71);
                    settings.bands[2].slope_db_oct = slope;
                    let stop = if kind == BandKind::LowPass { 2_000.0 } else { 500.0 };
                    let stop_db = settings.magnitude_db(stop, rate);
                    assert!(stop_db < previous_stop - 10.0, "{kind:?}/{slope}: {stop_db}");
                    previous_stop = stop_db;
                    for frequency in [500.0, 1_000.0, 2_000.0] {
                        let mut processor = EqProcessor::new(settings, 1, rate);
                        let mut pcm: Vec<_> = (0..rate as usize / 2).map(|n| {
                            (0.1 * (std::f64::consts::TAU * f64::from(frequency) * n as f64
                                / f64::from(rate)).sin()) as f32
                        }).collect();
                        processor.process_interleaved(&mut pcm);
                        let tail = &pcm[pcm.len() / 2..];
                        let rms = (tail.iter().map(|x| f64::from(*x).powi(2)).sum::<f64>() / tail.len() as f64).sqrt();
                        let actual = 20.0 * (rms / (0.1 / 2.0f64.sqrt())).log10();
                        let expected = settings.magnitude_db(frequency, rate);
                        assert!((actual - f64::from(expected)).abs() < 0.1,
                            "{kind:?}/{slope}/{rate}Hz at {frequency}Hz: {actual} vs {expected}");
                    }
                }
            }
        }
    }

    #[test]
    fn slope_edits_keep_audio_continuous_and_old_profiles_keep_their_response() {
        let legacy = r#"{"kind":"low_pass","freq":1000.0,"gain_db":0.0,"q":0.71}"#;
        let mut band: Band = serde_json::from_str(legacy).unwrap();
        assert_eq!(band.slope_db_oct, 12);
        for frequency in [100.0, 1_000.0, 8_000.0] {
            assert_eq!(band.magnitude_db(frequency, RATE),
                Biquad::low_pass(RATE, band.freq, band.q).magnitude_db(frequency, RATE));
        }
        band.slope_db_oct = 48;
        assert_eq!(serde_json::from_str::<Band>(&serde_json::to_string(&band).unwrap()).unwrap(), band);
        for invalid in [0, 1, 11, 13, 254, 255] {
            band.slope_db_oct = invalid;
            band.sanitize();
            assert!(PASS_SLOPES.contains(&band.slope_db_oct));
        }
        for rate in [44_100.0, 48_000.0, 96_000.0] {
            let mut settings = measured(EqSettings::flat());
            settings.bands[2] = Band::new(BandKind::LowPass, 1_000.0, 0.0, 0.71);
            let mut processor = EqProcessor::new(settings, 1, rate);
            let mut offset = 0;
            let mut previous = 0.0;
            for slope in [12, 48, 24, 36, 12] {
                settings.bands[2].slope_db_oct = slope;
                processor.set_settings(settings);
                let mut pcm: Vec<_> = (offset..offset + 4_800).map(|n| {
                    (0.05 * (std::f64::consts::TAU * 400.0 * n as f64 / f64::from(rate)).sin()) as f32
                }).collect();
                processor.process_interleaved(&mut pcm);
                for sample in pcm {
                    assert!(sample.is_finite() && (sample - previous).abs() < 0.02);
                    previous = sample;
                }
                offset += 4_800;
            }
        }
    }

    #[test]
    fn a_flat_shape_passes_audio_untouched() {
        let mut processor = EqProcessor::new(EqSettings::flat(), 2, RATE);
        let mut block = sine(1_000.0, 4_800, 1.0);
        let original = block.clone();
        processor.process_interleaved(&mut block);
        for (rendered, expected) in block.iter().zip(original) {
            assert!((rendered - expected).abs() < 1e-5);
        }
    }

    #[test]
    fn a_boosted_node_lifts_its_centre() {
        let mut settings = measured(EqSettings::flat());
        settings.bands[3] = Band::new(BandKind::Peaking, 1_000.0, 6.0, 1.0);
        let peak = rendered_peak(settings, 1_000.0);
        let db = 20.0 * peak.log10();
        assert!((db - 6.0).abs() < 0.6, "rendered {db} dB");
        let elsewhere = 20.0 * rendered_peak(settings, 60.0).log10();
        assert!(elsewhere.abs() < 0.8, "60 Hz moved {elsewhere} dB");
    }

    #[test]
    fn level_scales_the_output() {
        let mut settings = measured(EqSettings::flat());
        settings.level_db = -6.0;
        let db = 20.0 * rendered_peak(settings, 1_000.0).log10();
        assert!((db + 6.0).abs() < 0.1, "level rendered {db} dB");
    }

    #[test]
    fn bypass_returns_the_dry_signal() {
        let mut settings = measured(EqSettings::flat());
        settings.bands[3] = Band::new(BandKind::Peaking, 1_000.0, 12.0, 1.0);
        settings.bypass = true;
        let db = 20.0 * rendered_peak(settings, 1_000.0).log10();
        assert!(db.abs() < 0.2, "bypassed output {db} dB");
    }

    #[test]
    fn bypass_edits_keep_the_curve_warm_and_return_to_the_same_signal() {
        let mut settings = measured(EqSettings::flat());
        settings.bands[0] = Band::new(BandKind::Peaking, 63.0, 12.0, 8.0);
        let mut processor = EqProcessor::new(settings, 2, RATE);
        let mut reference = EqProcessor::new(settings, 2, RATE);
        let warm = sine(63.0, 4_800, 0.05);
        processor.process_interleaved(&mut warm.clone());
        reference.process_interleaved(&mut warm.clone());
        settings.bypass = true;
        processor.set_settings(settings);
        let dry = sine(63.0, 4_800, 0.05);
        let mut bypassed = dry.clone();
        processor.process_interleaved(&mut bypassed);
        reference.process_interleaved(&mut dry.clone());
        assert_eq!(&bypassed[2_000..], &dry[2_000..]);
        settings.bypass = false;
        processor.set_settings(settings);
        let mut resumed = sine(63.0, 4_800, 0.05);
        let mut expected = resumed.clone();
        processor.process_interleaved(&mut resumed);
        reference.process_interleaved(&mut expected);
        assert_eq!(&resumed[2_000..], &expected[2_000..]);
        assert_eq!(processor.settings().bands, settings.bands);
    }

    #[test]
    fn solo_keeps_only_the_chosen_node() {
        let mut settings = measured(EqSettings::flat());
        settings.bands[1] = Band::new(BandKind::Peaking, 120.0, 9.0, 2.0);
        settings.bands[5] = Band::new(BandKind::Peaking, 4_000.0, 9.0, 2.0);
        let both_low = 20.0 * rendered_peak(settings, 120.0).log10();
        let both_high = 20.0 * rendered_peak(settings, 4_000.0).log10();
        assert!(both_low > 7.0 && both_high > 7.0);

        settings.solo = Some(1);
        let solo_low = 20.0 * rendered_peak(settings, 120.0).log10();
        let solo_high = 20.0 * rendered_peak(settings, 4_000.0).log10();
        assert!(solo_low > 7.0, "the soloed node should still be heard");
        assert!(solo_high.abs() < 0.2, "the other node leaked {solo_high} dB");
    }

    /// RMS level in dB of a 0.1-amplitude tone after the processor, measured
    /// over the settled second half of half a second of rendered PCM.
    fn rendered_tone_db(processor: &mut EqProcessor, frequency: f64, start: usize) -> f64 {
        let frames = RATE as usize / 2;
        let mut pcm: Vec<f32> = (start..start + frames)
            .flat_map(|n| {
                let sample = (0.1 * (std::f64::consts::TAU * frequency * n as f64 / f64::from(RATE)).sin()) as f32;
                [sample, sample]
            })
            .collect();
        processor.process_interleaved(&mut pcm);
        let tail = &pcm[pcm.len() / 2..];
        let rms = (tail.iter().map(|x| f64::from(*x).powi(2)).sum::<f64>() / tail.len() as f64).sqrt();
        20.0 * (rms / (0.1 / 2.0f64.sqrt())).log10()
    }

    #[test]
    fn pass_slope_sets_measured_rejection_one_octave_past_cutoff() {
        // The Gain position of a pass filter is its steepness. Rendered PCM one
        // octave into the stop band must follow an order-2n Butterworth
        // (-10·log10(1 + 4^n) dB) for each 12 dB/oct step, while the pass band
        // two octaves away stays unity.
        for (kind, stop, pass) in [(BandKind::LowPass, 2_000.0, 250.0), (BandKind::HighPass, 500.0, 4_000.0)] {
            let mut previous = 0.0;
            for slope in PASS_SLOPES {
                let mut settings = measured(EqSettings::flat());
                settings.bands[2] = Band::new(kind, 1_000.0, 0.0, std::f32::consts::FRAC_1_SQRT_2);
                settings.bands[2].slope_db_oct = slope;
                let mut processor = EqProcessor::new(settings, 2, RATE);
                let stop_db = rendered_tone_db(&mut processor, stop, 0);
                let mut processor = EqProcessor::new(settings, 2, RATE);
                let pass_db = rendered_tone_db(&mut processor, pass, 0);
                let order = i32::from(slope / 6);
                let analog = -10.0 * (1.0 + 2f64.powi(2 * order)).log10();
                println!("{kind:?} 1 kHz {slope:>2} dB/oct: stop {stop} Hz {stop_db:7.2} dB (analog {analog:6.2}), pass {pass} Hz {pass_db:5.2} dB");
                assert!((stop_db - analog).abs() < 2.0, "{kind:?}/{slope}: {stop_db} vs {analog}");
                assert!(stop_db < previous - 10.0, "{kind:?}/{slope}: {stop_db} not steeper than {previous}");
                assert!(pass_db.abs() < 0.3, "{kind:?}/{slope}: pass band moved {pass_db} dB");
                previous = stop_db;
            }
        }
    }

    #[test]
    fn releasing_solo_on_a_running_processor_makes_every_band_audible_again() {
        let mut settings = measured(EqSettings::flat());
        settings.bands[1] = Band::new(BandKind::Peaking, 120.0, 9.0, 2.0);
        settings.bands[5] = Band::new(BandKind::Peaking, 4_000.0, 9.0, 2.0);
        let mut processor = EqProcessor::new(settings, 2, RATE);
        let frames = RATE as usize / 2;
        let all_high = rendered_tone_db(&mut processor, 4_000.0, 0);
        settings.solo = Some(1);
        processor.set_settings(settings);
        let soloed_high = rendered_tone_db(&mut processor, 4_000.0, frames);
        let soloed_low = rendered_tone_db(&mut processor, 120.0, 2 * frames);
        settings.solo = None;
        processor.set_settings(settings);
        let released_high = rendered_tone_db(&mut processor, 4_000.0, 3 * frames);
        let released_low = rendered_tone_db(&mut processor, 120.0, 4 * frames);
        println!("4 kHz band: all {all_high:.2} dB, solo B2 {soloed_high:.2} dB, released {released_high:.2} dB; \
            120 Hz band: solo B2 {soloed_low:.2} dB, released {released_low:.2} dB");
        assert!((all_high - 9.0).abs() < 0.3, "{all_high}");
        assert!(soloed_high.abs() < 0.2, "solo let band 6 through: {soloed_high}");
        assert!((soloed_low - 9.0).abs() < 0.3, "{soloed_low}");
        assert!((released_high - all_high).abs() < 0.05, "release did not restore band 6: {released_high}");
        assert!((released_low - soloed_low).abs() < 0.05, "release changed band 2: {released_low}");
        assert_eq!(processor.settings().solo, None);
    }

    #[test]
    fn solo_of_a_flat_node_is_the_dry_signal() {
        let mut settings = measured(EqSettings::flat());
        settings.solo = Some(4);
        let db = 20.0 * rendered_peak(settings, 1_000.0).log10();
        assert!(db.abs() < 0.05, "soloing a flat node changed the level {db} dB");
    }

    #[test]
    fn bass_boosts_raise_bass_without_turning_down_other_frequencies() {
        for gain in [6.0, 12.0] {
            let mut settings = EqSettings::default();
            settings.bands[0] = Band::new(BandKind::Peaking, 63.0, gain, 1.0);
            let bass = rendered_peak_at(settings, 63.0, 0.05);
            let high = rendered_peak_at(settings, 4_000.0, 0.05);
            let bass_db = 20.0 * (bass / 0.05).log10();
            let high_db = 20.0 * (high / 0.05).log10();
            assert!((bass_db - gain).abs() < 0.1, "requested {gain} dB, got {bass_db}");
            assert!(high_db.abs() < 0.1, "bass boost changed 4 kHz by {high_db} dB");
        }
    }

    #[test]
    fn old_auto_gain_preferences_cannot_cancel_a_saved_boost() {
        let mut settings = EqSettings::default();
        settings.bands[0] = Band::new(BandKind::Peaking, 63.0, 6.0, 1.0);
        let mut document = serde_json::to_value(settings).unwrap();
        document["auto_gain"] = serde_json::json!(true);
        let loaded: EqSettings = serde_json::from_value(document).unwrap();
        assert_eq!(loaded.bands, settings.bands);
        assert_eq!(loaded.level_db, settings.level_db);
        let gain = 20.0 * (rendered_peak_at(loaded, 63.0, 0.05) / 0.05).log10();
        assert!((gain - 6.0).abs() < 0.1, "legacy preference left {gain} dB");
    }

    #[test]
    fn disabling_the_limiter_does_not_leave_a_hidden_float_clipper() {
        let mut settings = EqSettings::default();
        settings.limiter = false;
        settings.bands[0] = Band::new(BandKind::Peaking, 1_000.0, 18.0, 1.0);
        let gain = 20.0 * (rendered_peak_at(settings, 1_000.0, 0.9) / 0.9).log10();
        assert!((gain - 18.0).abs() < 0.1, "unlimited boost clipped at {gain} dB");
    }

    #[test]
    fn the_limiter_holds_a_hot_signal_under_the_ceiling() {
        let mut settings = measured(EqSettings::flat());
        settings.limiter = true;
        let mut processor = EqProcessor::new(settings, 2, RATE);
        let mut block = sine(1_000.0, 48_000, 1.6);
        processor.process_interleaved(&mut block);
        let report = processor.take_report();
        let threshold = 10f32.powf(LIMIT_THRESHOLD_DB / 20.0);
        let tail = &block[block.len() / 2..];
        let peak = tail.iter().fold(0f32, |peak, sample| peak.max(sample.abs()));
        assert!(peak <= threshold + 0.02, "limited peak {peak}");
        assert!(report.reduction_db > 3.0, "reduction reported {}", report.reduction_db);
    }

    #[test]
    fn the_limiter_can_be_turned_off() {
        let settings = measured(EqSettings::flat());
        let mut processor = EqProcessor::new(settings, 2, RATE);
        let mut block = sine(1_000.0, 48_000, 1.6);
        processor.process_interleaved(&mut block);
        let report = processor.take_report();
        assert_eq!(report.reduction_db, 0.0);
        let tail = &block[block.len() / 2..];
        let peak = tail.iter().fold(0f32, |peak, sample| peak.max(sample.abs()));
        assert!(peak > 1.5, "unlimited peak {peak}");
    }

    #[test]
    fn reordering_bands_moves_the_node_and_its_solo() {
        let mut settings = EqSettings::flat();
        settings.bands[0] = Band::new(BandKind::Peaking, 80.0, 3.0, 1.0);
        settings.bands[4] = Band::new(BandKind::LowPass, 400.0, 0.0, 0.8);
        settings.solo = Some(4);
        settings.reorder(4, 0);
        assert_eq!(settings.bands[0].kind, BandKind::LowPass);
        assert_eq!(settings.bands[1].freq, 80.0);
        assert_eq!(settings.bands[4].freq, 3_000.0);
        assert_eq!(settings.solo, Some(0));
        settings.reorder(0, 5);
        assert_eq!(settings.bands[5].kind, BandKind::LowPass);
        assert_eq!(settings.solo, Some(5));
    }

    #[test]
    fn a_settings_change_sweeps_the_level_instead_of_stepping_it() {
        let mut processor = EqProcessor::new(measured(EqSettings::flat()), 2, RATE);
        let mut boosted = measured(EqSettings::flat());
        boosted.bands[3] = Band::new(BandKind::Peaking, 1_000.0, 12.0, 1.0);
        let mut block = sine(1_000.0, 4_800, 1.0);
        processor.process_interleaved(&mut block);
        processor.set_settings(boosted);
        let mut faded = sine(1_000.0, 6_000, 1.0);
        processor.process_interleaved(&mut faded);

        let envelope: Vec<f32> = faded
            .chunks_exact(200)
            .map(|window| window.chunks_exact(2).fold(0f32, |peak, frame| peak.max(frame[0].abs())))
            .collect();
        let largest_ratio = envelope
            .windows(2)
            .map(|pair| (pair[1] / pair[0].max(1e-6)).max(pair[0] / pair[1].max(1e-6)))
            .fold(1f32, f32::max);
        assert!(largest_ratio < 2.0, "level jumped {largest_ratio}x in one window");
        let settled = envelope.last().copied().unwrap_or(0.0);
        assert!((20.0 * settled.log10() - 12.0).abs() < 1.5, "settled at {settled}");
    }

    #[test]
    fn settings_survive_serialization() {
        let mut settings = EqSettings::flat();
        settings.bands[0] = Band::new(BandKind::LowShelf, 64.0, -4.5, 0.9);
        settings.level_db = -2.0;
        settings.solo = Some(2);
        settings.analyze = Analysis::Post;
        settings.reverb = ReverbSettings { mix: 0.38, decay_seconds: 2.7, tone: 0.62 };
        let encoded = serde_json::to_string(&settings).unwrap();
        let decoded: EqSettings = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded.sanitized(), settings);
        assert_eq!(decoded.bands.len(), 6);
        assert_eq!(serde_json::from_str::<serde_json::Value>(&encoded).unwrap()["bands"].as_array().unwrap().len(), 6);
        let document: serde_json::Value = serde_json::from_str(&encoded).unwrap();
        assert_eq!(document["level_db"], -2.0);
        assert!(document.get("trim_db").is_none());
    }

    #[test]
    fn an_older_session_without_the_new_fields_still_loads() {
        let legacy = r#"{"bands":[{"kind":"peaking","freq":1000.0,"gain_db":3.0,"q":1.0},
            {"kind":"peaking","freq":1000.0,"gain_db":0.0,"q":1.0},
            {"kind":"peaking","freq":1000.0,"gain_db":0.0,"q":1.0},
            {"kind":"peaking","freq":1000.0,"gain_db":0.0,"q":1.0},
            {"kind":"peaking","freq":1000.0,"gain_db":0.0,"q":1.0},
            {"kind":"peaking","freq":1000.0,"gain_db":0.0,"q":1.0},
            {"kind":"peaking","freq":1000.0,"gain_db":0.0,"q":1.0},
            {"kind":"peaking","freq":1000.0,"gain_db":0.0,"q":1.0},
            {"kind":"peaking","freq":1000.0,"gain_db":0.0,"q":1.0},
            {"kind":"peaking","freq":1000.0,"gain_db":0.0,"q":1.0}],
            "trim_db":0.0,"bypass":false}"#;
        let decoded: EqSettings = serde_json::from_str(legacy).unwrap();
        assert_eq!(decoded.bands[0].gain_db, 3.0);
        assert_eq!(decoded.solo, None);
        assert!(decoded.limiter);
        assert_eq!(decoded.reverb, ReverbSettings::default());
    }

    #[test]
    fn default_six_nodes_cover_the_range_with_shelves_at_the_edges() {
        let settings = EqSettings::default();
        assert!(settings.bands[0].freq <= 100.0 && settings.bands[5].freq >= 10_000.0);
        assert!(settings.bands.windows(2).all(|pair| pair[0].freq < pair[1].freq));
        assert_eq!(settings.bands[0].kind, BandKind::LowShelf);
        assert_eq!(settings.bands[5].kind, BandKind::HighShelf);
        assert!(settings.bands[1..5].iter().all(|band| band.kind == BandKind::Peaking));
    }

    fn legacy_document(bands: &[Band], solo: Option<usize>) -> serde_json::Value {
        serde_json::json!({
            "bands": bands,
            "trim_db": -2.5,
            "bypass": true,
            "solo": solo,
            "auto_gain": false,
            "limiter": false,
            "analyze": "post"
        })
    }

    #[test]
    fn a_legacy_flat_shape_keeps_controls_across_the_spectrum() {
        let frequencies = [80.0, 120.0, 250.0, 500.0, 1_000.0, 2_000.0, 4_000.0, 8_000.0, 12_000.0, 10_000.0];
        let bands = frequencies.map(|freq| Band::new(BandKind::Peaking, freq, 0.0, 1.0));
        let decoded: EqSettings = serde_json::from_value(legacy_document(&bands, None)).unwrap();
        assert!(decoded.bands.iter().any(|band| band.freq <= 100.0));
        assert!(decoded.bands.iter().any(|band| band.freq >= 10_000.0));
        assert!(decoded.bands.iter().filter(|band| band.freq >= 1_000.0).count() >= 3);
        assert!(decoded.bands.iter().all(Band::is_flat));
    }

    #[test]
    fn legacy_high_index_pass_and_gain_nodes_keep_their_spectrum_and_rendering() {
        let mut bands = [Band::default(); 10];
        bands[0] = Band::new(BandKind::LowShelf, 90.0, 2.0, 0.8);
        bands[2] = Band::new(BandKind::Peaking, 250.0, -1.5, 1.3);
        bands[4] = Band::new(BandKind::Peaking, 1_500.0, -3.0, 2.1);
        bands[6] = Band::new(BandKind::Peaking, 4_000.0, 1.0, 1.7);
        bands[8] = Band::new(BandKind::HighPass, 55.0, 7.0, 0.71);
        bands[9] = Band::new(BandKind::HighShelf, 10_500.0, 4.0, 0.9);
        let decoded: EqSettings = serde_json::from_value(legacy_document(&bands, None)).unwrap();
        assert_eq!(decoded.bands, [bands[0], bands[2], bands[4], bands[6], bands[8], bands[9]]);
        assert_eq!(decoded.level_db, -2.5);
        assert!(decoded.bypass);
        assert!(!decoded.limiter);
        assert_eq!(decoded.analyze, Analysis::Post);
        for frequency in [20.0, 55.0, 90.0, 250.0, 1_500.0, 4_000.0, 10_500.0, 20_000.0] {
            let original = bands.iter().map(|band| band.magnitude_db(frequency, RATE)).sum::<f32>();
            assert!((decoded.magnitude_db(frequency, RATE) - original).abs() < 1e-4);
        }
        let mut enabled = decoded;
        enabled.bypass = false;
        let mut processor = EqProcessor::new(enabled, 1, RATE);
        let mut block: Vec<f32> = (0..2_048)
            .map(|index| 0.05 * (std::f32::consts::TAU * 370.0 * index as f32 / RATE).sin())
            .collect();
        let mut expected = block.clone();
        let sections = bands.map(|band| band.sections(RATE));
        let mut states = [[BiquadState::default(); SECTIONS_PER_BAND]; 10];
        for sample in &mut expected {
            let dry = *sample;
            for (section, state) in sections.iter().flatten().zip(states.iter_mut().flatten()) {
                *sample = section.process(state, f64::from(*sample)) as f32;
            }
            *sample = dry + (*sample * 10f32.powf(-2.5 / 20.0) - dry);
        }
        processor.process_interleaved(&mut block);
        for (actual, expected) in block.iter().zip(expected) {
            assert!((actual - expected).abs() < 1e-6, "{actual} != {expected}");
        }
        let soloed: EqSettings = serde_json::from_value(legacy_document(&bands, Some(8))).unwrap();
        assert_eq!(soloed.solo, Some(4));
        assert_eq!(soloed.bands[4], bands[8]);
    }

    #[test]
    fn excess_legacy_nodes_prefer_active_solo_passes_and_strongest_gain_with_stable_ties() {
        let mut bands = std::array::from_fn::<_, 10, _>(|index| {
            Band::new(BandKind::Peaking, 100.0 * (index + 1) as f32, index as f32 + 1.0, 1.0)
        });
        bands[0].gain_db = -9.0;
        bands[2].gain_db = 9.0;
        bands[8] = Band::new(BandKind::LowPass, 12_000.0, 0.0, 0.8);
        bands[9] = Band::new(BandKind::HighPass, 40.0, 0.0, 0.7);
        let decoded: EqSettings = serde_json::from_value(legacy_document(&bands, Some(1))).unwrap();
        assert_eq!(decoded.bands, [bands[0], bands[1], bands[2], bands[7], bands[8], bands[9]]);
        assert_eq!(decoded.solo, Some(1));
        let again: EqSettings = serde_json::from_value(legacy_document(&bands, Some(1))).unwrap();
        assert_eq!(again, decoded);
        let tied_bands: [Band; 10] = std::array::from_fn(|index| {
            Band::new(BandKind::Peaking, 100.0 * (index + 1) as f32, 2.0, 1.0)
        });
        let tied: EqSettings = serde_json::from_value(legacy_document(&tied_bands, None)).unwrap();
        assert_eq!(tied.bands, tied_bands[..6]);
    }

    #[test]
    fn legacy_flat_solo_is_remapped_when_retained_and_cleared_when_excluded() {
        let mut bands = [Band::default(); 10];
        bands[9] = Band::new(BandKind::Peaking, 9_000.0, 3.0, 1.4);
        let retained: EqSettings = serde_json::from_value(legacy_document(&bands, Some(8))).unwrap();
        assert_eq!(retained.solo, Some(4));
        assert_eq!(retained.bands[5], bands[9]);
        for (index, band) in bands[..6].iter_mut().enumerate() {
            band.gain_db = index as f32 + 1.0;
        }
        let excluded: EqSettings = serde_json::from_value(legacy_document(&bands, Some(8))).unwrap();
        assert_eq!(excluded.solo, None);
        let invalid: EqSettings = serde_json::from_value(legacy_document(&bands, Some(99))).unwrap();
        assert_eq!(invalid.solo, None);
    }

    #[test]
    fn current_six_node_roundtrip_preserves_every_field_and_order() {
        let mut settings = EqSettings::default();
        settings.bands[0] = Band::new(BandKind::HighPass, 45.0, 0.0, 0.81);
        settings.bands[5] = Band::new(BandKind::Peaking, 12_500.0, -4.0, 2.3);
        settings.level_db = -1.5;
        settings.bypass = true;
        settings.solo = Some(5);
        settings.limiter = false;
        settings.analyze = Analysis::Post;
        settings.reverb = ReverbSettings { mix: 0.7, decay_seconds: 4.2, tone: 0.2 };
        let encoded = serde_json::to_value(settings).unwrap();
        assert_eq!(encoded["bands"].as_array().unwrap().len(), 6);
        assert_eq!(serde_json::from_value::<EqSettings>(encoded).unwrap(), settings);
        assert_eq!(serde_json::from_str::<EqSettings>("{}").unwrap(), EqSettings::default());
    }

    #[test]
    fn settings_reject_band_counts_other_than_six_or_ten() {
        for count in [0, 1, 5, 7, 9, 11, 32] {
            let bands = vec![Band::default(); count];
            assert!(serde_json::from_value::<EqSettings>(legacy_document(&bands, None)).is_err(), "accepted {count} bands");
        }
    }

    #[test]
    fn non_finite_input_is_sanitized_rather_than_rendered() {
        let mut settings = EqSettings::flat();
        settings.bands[2].gain_db = f32::NAN;
        settings.bands[2].freq = f32::INFINITY;
        settings.level_db = f32::NEG_INFINITY;
        settings.solo = Some(99);
        settings.reverb = ReverbSettings { mix: f32::NAN, decay_seconds: f32::INFINITY, tone: f32::NEG_INFINITY };
        let clean = settings.sanitized();
        assert!(clean.bands[2].gain_db == 0.0);
        assert!((clean.bands[2].freq - 1_000.0).abs() < f32::EPSILON);
        assert_eq!(clean.level_db, LEVEL_MIN_DB);
        assert_eq!(clean.solo, None);
        assert_eq!(clean.reverb, ReverbSettings::default());
    }

    #[test]
    fn each_kind_keeps_its_own_q_range() {
        // A peak may be as narrow as 1/18 of an octave-ish and as wide as a
        // broad tone control; a shelf is a slope; a pass filter stops short of
        // a resonant ring.
        assert_eq!(BandKind::Peaking.q_range(), (Q_MIN, Q_MAX));
        assert_eq!(BandKind::LowShelf.q_range(), (0.30, 1.50));
        assert_eq!(BandKind::HighShelf.q_range(), (0.30, 1.50));
        assert_eq!(BandKind::LowPass.q_range(), (0.30, 8.00));
        assert_eq!(BandKind::HighPass.q_range(), (0.30, 8.00));

        for kind in BandKind::ALL {
            let (low, high) = kind.q_range();
            for q in [-5.0, 0.0, 0.01, 0.5, 1.0, 12.0, 100.0, f32::NAN, f32::INFINITY] {
                let mut band = Band::new(kind, 1_000.0, 0.0, q);
                band.sanitize();
                assert!(
                    (low..=high).contains(&band.q),
                    "{kind:?} kept {q} as {}",
                    band.q
                );
            }
        }
    }

    #[test]
    fn switching_kind_replaces_an_out_of_range_q_with_the_new_default() {
        let mut band = Band::new(BandKind::Peaking, 1_000.0, 9.0, 12.0);
        band.set_kind(BandKind::LowShelf);
        assert_eq!(band.q, 0.70);
        assert_eq!(band.gain_db, 9.0, "a shelf keeps the gain");
        band.set_kind(BandKind::LowPass);
        assert_eq!(band.gain_db, 0.0, "a pass filter has no gain");
        assert_eq!(band.q, 0.70, "0.70 is already inside the pass range");
        band.set_kind(BandKind::Peaking);
        assert_eq!(band.q, 0.70, "0.70 is a valid peak width too");
    }

    #[test]
    fn a_peak_reports_its_width_in_octaves() {
        // Q 1.0 is 1.387 octaves at the −3 dB points; Q 0.5 is wider, Q 2
        // narrower. The numbers are the console formula, not an estimate.
        let widths = [0.5f32, 1.0, 2.0].map(|q| {
            Band::new(BandKind::Peaking, 1_000.0, 6.0, q)
                .bandwidth_octaves()
                .expect("a peak has a width")
        });
        assert!((widths[0] - 2.5431).abs() < 0.002, "Q 0.5 → {}", widths[0]);
        assert!((widths[1] - 1.3874).abs() < 0.002, "Q 1.0 → {}", widths[1]);
        assert!((widths[2] - 0.7145).abs() < 0.002, "Q 2.0 → {}", widths[2]);
        assert!(widths[0] > widths[1] && widths[1] > widths[2]);
        assert_eq!(
            Band::new(BandKind::LowShelf, 100.0, 3.0, 0.7).bandwidth_octaves(),
            None
        );
    }

    #[test]
    fn every_kind_and_extreme_stays_finite_and_bounded() {
        for kind in BandKind::ALL {
            for (freq, gain, q) in [
                (20.0, -18.0, 0.2),
                (20.0, 18.0, 18.0),
                (20_000.0, -18.0, 18.0),
                (20_000.0, 18.0, 0.2),
                (1_000.0, 0.0, 1.0),
            ] {
                let mut settings = measured(EqSettings::flat());
                settings.bands[4] = Band::new(kind, freq, gain, q);
                let mut processor = EqProcessor::new(settings, 2, RATE);
                let mut block = sine(440.0, 9_600, 0.9);
                processor.process_interleaved(&mut block);
                assert!(
                    block.iter().all(|sample| sample.is_finite()),
                    "{kind:?} at {freq} Hz / {gain} dB / Q {q} produced a non-finite sample"
                );
                let peak = block.iter().fold(0f32, |peak, sample| peak.max(sample.abs()));
                assert!(peak < 64.0, "{kind:?} ran away to {peak}");
                let curve = settings.curve(RATE, 64);
                assert!(curve.iter().all(|point| point[1].is_finite()));
            }
        }
    }

    #[test]
    fn stereo_limiting_preserves_the_image_and_channel_order() {
        let mut settings = measured(EqSettings::flat());
        settings.limiter = true;
        let mut first = EqProcessor::new(settings, 2, RATE);
        let mut second = EqProcessor::new(settings, 2, RATE);
        let mut left_quiet = [0.4, 3.6].repeat(64);
        let mut right_quiet = [3.6, 0.4].repeat(64);
        first.process_interleaved(&mut left_quiet);
        second.process_interleaved(&mut right_quiet);
        for (a, b) in left_quiet.chunks_exact(2).zip(right_quiet.chunks_exact(2)) {
            assert!((a[0] / a[1] - 1.0 / 9.0).abs() < 1e-6);
            assert!((a[0] - b[1]).abs() < 1e-6 && (a[1] - b[0]).abs() < 1e-6);
            assert!(a.iter().all(|sample| sample.abs() <= 1.0 + 1e-6));
        }
    }

    #[test]
    fn level_changes_ramp_without_a_first_sample_jump() {
        let mut settings = measured(EqSettings::flat());
        let mut processor = EqProcessor::new(settings, 1, RATE);
        settings.level_db = -6.0;
        processor.set_settings(settings);
        let mut samples = vec![0.25; 600];
        processor.process_interleaved(&mut samples);
        assert!((samples[0] - 0.25).abs() < 0.002);
        assert!(samples.windows(2).all(|pair| pair[1] <= pair[0]));
        assert!((samples[599] - 0.25 * 10f32.powf(-6.0 / 20.0)).abs() < 1e-6);
    }

    #[test]
    fn rapid_bass_boost_edits_do_not_mute_the_requested_band() {
        let mut settings = measured(EqSettings::flat());
        settings.bands[0] = Band::new(BandKind::Peaking, 63.0, 6.0, 1.0);
        let mut processor = EqProcessor::new(settings, 1, RATE);
        let signal = |index: usize| {
            (0.05 * (std::f64::consts::TAU * 63.0 * index as f64 / f64::from(RATE)).sin()) as f32
        };
        let mut warm: Vec<_> = (0..8_192).map(signal).collect();
        processor.process_interleaved(&mut warm);
        let mut input_power = 0.0f64;
        let mut output_power = 0.0f64;
        for edit in 0..200 {
            settings.bands[0].gain_db = 6.0 + 6.0 * (edit % 20) as f32 / 19.0;
            processor.set_settings(settings);
            let mut block = [0.0; 128];
            for (index, sample) in block.iter_mut().enumerate() {
                *sample = signal(8_192 + edit * 128 + index);
                input_power += f64::from(*sample).powi(2);
            }
            processor.process_interleaved(&mut block);
            output_power += block.iter().map(|sample| f64::from(*sample).powi(2)).sum::<f64>();
        }
        let gain = (output_power / input_power).sqrt();
        assert!(gain > 1.6 && gain < 5.0, "bass boost rendered {gain}x");
    }

    #[test]
    fn limiting_sustained_bass_does_not_add_grit_and_releases_old_peaks() {
        for frequency in [20.0, 63.0, 105.0, 1_000.0] {
            let mut processor = EqProcessor::new(EqSettings::flat(), 1, RATE);
            let phase = |n: usize| std::f64::consts::TAU * frequency * n as f64 / f64::from(RATE);
            let mut hot: Vec<_> = (0..96_000).map(|n| (1.6 * phase(n).sin()) as f32).collect();
            processor.process_interleaved(&mut hot);
            assert!(hot.iter().all(|value| value.abs() <= 1.0 + 1e-6));
            let tail = &hot[48_000..];
            let a = tail.iter().enumerate().map(|(n, x)| f64::from(*x) * phase(n).sin()).sum::<f64>() / 24_000.0;
            let b = tail.iter().enumerate().map(|(n, x)| f64::from(*x) * phase(n).cos()).sum::<f64>() / 24_000.0;
            let residual = tail.iter().enumerate().map(|(n, x)| {
                (f64::from(*x) - a * phase(n).sin() - b * phase(n).cos()).powi(2)
            }).sum::<f64>();
            let thdn = (residual / 48_000.0).sqrt() / (a.hypot(b) / 2.0f64.sqrt());
            assert!(thdn < 1e-4, "{frequency}Hz limiter added {}dB THD+N", 20.0 * thdn.log10());
            let mut quiet: Vec<_> = (0..48_000).map(|n| (0.25 * phase(n).sin()) as f32).collect();
            processor.process_interleaved(&mut quiet);
            let peak = quiet[38_400..].iter().fold(0.0f32, |peak, sample| peak.max(sample.abs()));
            assert!(peak > 0.245 && peak <= 0.25, "old peak kept {frequency}Hz attenuated: {peak}");
        }
    }

    #[test]
    fn flattening_and_retargeting_bass_never_discards_an_audible_state() {
        for rate in [44_100.0, 48_000.0, 96_000.0] {
            for frequency in [20.0, 63.0, 105.0, 1_000.0] {
                for q in [1.0, 18.0] {
                    let mut settings = measured(EqSettings::flat());
                    settings.bands[0] = Band::new(BandKind::Peaking, frequency, 18.0, q);
                    let mut processor = EqProcessor::new(settings, 1, rate);
                    let signal = |n: usize| (0.1 * (std::f64::consts::TAU
                        * f64::from(frequency) * n as f64 / f64::from(rate)).sin()) as f32;
                    let offset = rate as usize;
                    let mut warm: Vec<_> = (0..offset).map(signal).collect();
                    processor.process_interleaved(&mut warm);
                    settings.bands[0].gain_db = 0.0;
                    processor.set_settings(settings);
                    let mut flattened: Vec<_> = (offset..offset + (rate / 10.0) as usize).map(signal).collect();
                    processor.process_interleaved(&mut flattened);
                    let step = flattened.windows(2).map(|pair| (pair[1] - pair[0]).abs())
                        .fold(0.0f32, f32::max);
                    let bound = 0.01 + 0.8 * std::f32::consts::TAU * frequency / rate;
                    assert!(step < bound, "{rate}Hz/{frequency}Hz/Q{q}: pop {step}, bound {bound}");
                    let end = flattened.len() - 1;
                    assert_eq!(flattened[end], signal(offset + end));
                    settings.bands[0].gain_db = 12.0;
                    processor.set_settings(settings);
                    let mut returning: Vec<_> = (offset + end + 1..offset + end + 138).map(signal).collect();
                    processor.process_interleaved(&mut returning);
                    settings.bands[0].gain_db = 0.0;
                    processor.set_settings(settings);
                    let mut reversed: Vec<_> = (offset + end + 138..offset + end + 3_138).map(signal).collect();
                    processor.process_interleaved(&mut reversed);
                    returning.extend(reversed);
                    assert!(returning.windows(2).all(|pair| (pair[1] - pair[0]).abs() < bound));
                }
            }
        }
    }

    #[test]
    fn solo_ignores_the_gain_of_inaudible_bands() {
        let mut settings = EqSettings::flat();
        settings.bands[3] = Band::new(BandKind::Peaking, 1_000.0, 18.0, 1.0);
        settings.solo = Some(0);
        let peak = rendered_peak_at(settings, 1_000.0, 0.25);
        assert!((peak - 0.25).abs() < 1e-4, "unrelated boost reduced solo to {peak}");
    }

    #[test]
    fn malformed_pcm_does_not_escape_or_poison_following_audio() {
        for bypass in [false, true] {
            for mix in [0.0, 0.4] {
                let mut settings = EqSettings::flat();
                settings.bands[0] = Band::new(BandKind::Peaking, 100.0, 6.0, 0.7);
                settings.reverb.mix = mix;
                settings.bypass = bypass;
                let mut processor = EqProcessor::new(settings, 2, RATE);
                let mut reference = EqProcessor::new(settings, 2, RATE);
                let mut samples = [f32::NAN, f32::INFINITY, f32::NEG_INFINITY, 0.0, 0.25, -0.25];
                let mut clean = samples.map(|sample| if sample.is_finite() { sample } else { 0.0 });
                processor.process_interleaved(&mut samples);
                reference.process_interleaved(&mut clean);
                assert_eq!(samples, clean);
                let mut following = sine(440.0, 2_048, 0.25);
                let mut expected = following.clone();
                processor.process_interleaved(&mut following);
                reference.process_interleaved(&mut expected);
                assert_eq!(following, expected, "bypass={bypass}, mix={mix}");
            }
        }
        let settings = EqSettings::flat();
        let mut processor = EqProcessor::new(settings, 2, RATE);
        let mut oversized = [f32::MAX, f32::MIN];
        processor.process_interleaved(&mut oversized);
        assert!(oversized.iter().all(|sample| sample.is_finite() && sample.abs() <= 1.0));
        assert!(processor.take_report().peak.is_finite());
    }

    #[test]
    fn zero_reverb_mix_is_bit_exact_and_stays_dry_after_a_wet_tail() {
        let mut settings = EqSettings::flat();
        let mut processor = EqProcessor::new(settings, 1, RATE);
        let original = [0.0f32, -0.0, 0.125, -0.75, 1.0, -1.0];
        let mut samples = original;
        processor.process_interleaved(&mut samples);
        assert_eq!(samples.map(f32::to_bits), original.map(f32::to_bits));
        settings.reverb.mix = 1.0;
        processor.set_settings(settings);
        processor.process_interleaved(&mut vec![0.25; 4_800]);
        settings.reverb.mix = 0.0;
        processor.set_settings(settings);
        processor.process_interleaved(&mut vec![0.0; 4_800]);
        let mut samples = original;
        processor.process_interleaved(&mut samples);
        assert_eq!(samples.map(f32::to_bits), original.map(f32::to_bits));
    }

    #[test]
    fn reverb_impulses_have_independent_stereo_tails_that_decay_at_native_rates() {
        for rate in [24_000.0, 48_000.0, 96_000.0] {
            let mut settings = measured(EqSettings::flat());
            settings.reverb = ReverbSettings { mix: 1.0, decay_seconds: 0.4, tone: 0.6 };
            let frames = rate as usize;
            let mut processor = EqProcessor::new(settings, 2, rate);
            let mut impulse = vec![0.0; frames * 2];
            impulse[0] = 1.0;
            processor.process_interleaved(&mut impulse);
            assert!(impulse.chunks_exact(2).all(|frame| frame[1] == 0.0));
            let onset = impulse.chunks_exact(2).position(|frame| frame[0].abs() > 1e-8).unwrap();
            assert!((onset as f32 / rate - 1116.0 / 44_100.0).abs() < 2.0 / rate);
            let power = |start: usize, end: usize| {
                impulse[start * 2..end * 2].iter().map(|sample| f64::from(*sample).powi(2)).sum::<f64>()
            };
            let early = power(frames / 20, frames / 4);
            assert!(early > 1e-6, "missing audible tail at {rate}");
            assert!(power(frames * 3 / 4, frames) < early * 1e-4, "tail did not decay at {rate}");
            let mut stereo = vec![0.0; frames / 5 * 2];
            stereo[0] = 1.0;
            stereo[1] = 1.0;
            processor.reset_signal();
            processor.process_interleaved(&mut stereo);
            assert!(stereo.chunks_exact(2).any(|frame| (frame[0] - frame[1]).abs() > 1e-4));
        }
    }

    #[test]
    fn bypass_never_leaks_reverb_and_reset_removes_the_tail() {
        let mut settings = EqSettings::flat();
        settings.reverb.mix = 0.8;
        let mut processor = EqProcessor::new(settings, 1, RATE);
        let mut impulse = vec![0.0; 4_800];
        impulse[0] = 1.0;
        processor.process_interleaved(&mut impulse);
        assert!(impulse[2_400..].iter().any(|sample| sample.abs() > 1e-5));
        settings.bypass = true;
        processor.set_settings(settings);
        let mut bypassed = vec![0.125; 4_800];
        processor.process_interleaved(&mut bypassed);
        assert!(bypassed[1_000..].iter().all(|sample| *sample == 0.125));
        settings.bypass = false;
        processor.set_settings(settings);
        processor.reset_signal();
        let mut silence = vec![0.0; 9_600];
        processor.process_interleaved(&mut silence);
        assert!(silence.iter().all(|sample| *sample == 0.0));
    }

    #[test]
    fn live_reverb_controls_ramp_and_remain_limited() {
        let mut settings = EqSettings::flat();
        let mut processor = EqProcessor::new(settings, 2, RATE);
        settings.reverb.mix = 1.0;
        processor.set_settings(settings);
        let mut first = [0.25; 2];
        processor.process_interleaved(&mut first);
        assert!((first[0] - 0.25).abs() < 0.001, "mix stepped instead of ramping");
        for edit in 0..240 {
            settings.reverb.mix = (edit % 11) as f32 / 10.0;
            settings.reverb.decay_seconds = if edit % 2 == 0 { 8.0 } else { 0.2 };
            settings.reverb.tone = (edit % 7) as f32 / 6.0;
            processor.set_settings(settings);
            let mut block = [0.0; 256];
            for (index, sample) in block.iter_mut().enumerate() {
                *sample = ((edit * 128 + index / 2) as f32 * 0.13).sin() * 7.2;
            }
            processor.process_interleaved(&mut block);
            assert!(block.iter().all(|sample| sample.is_finite() && sample.abs() <= 1.000001));
        }
    }

    #[test]
    fn decay_and_tone_change_the_audible_tail() {
        let render = |decay_seconds, tone| {
            let mut settings = measured(EqSettings::flat());
            settings.reverb = ReverbSettings { mix: 1.0, decay_seconds, tone };
            let mut processor = EqProcessor::new(settings, 1, 24_000.0);
            let mut impulse = vec![0.0; 12_000];
            impulse[0] = 1.0;
            processor.process_interleaved(&mut impulse);
            impulse
        };
        let short = render(0.2, 0.5);
        let long = render(2.0, 0.5);
        let energy = |samples: &[f32]| samples.iter().map(|sample| f64::from(*sample).powi(2)).sum::<f64>();
        assert!(energy(&long[6_000..]) > energy(&short[6_000..]) * 10.0);
        let dark = render(1.5, 0.0);
        let bright = render(1.5, 1.0);
        let high_frequency_energy = |samples: &[f32]| samples.windows(2)
            .map(|pair| f64::from(pair[1] - pair[0]).powi(2)).sum::<f64>();
        assert!(high_frequency_energy(&bright) > high_frequency_energy(&dark) * 2.0);
    }

    #[test]
    fn native_rate_changes_retune_reverb_without_leaving_an_old_tail() {
        let mut settings = measured(EqSettings::flat());
        settings.reverb.mix = 1.0;
        let mut processor = EqProcessor::new(settings, 1, RATE);
        processor.process_interleaved(&mut vec![0.25; 4_800]);
        processor.retune_rate(96_000.0);
        let mut silence = vec![0.0; 9_600];
        processor.process_interleaved(&mut silence);
        assert!(silence.iter().all(|sample| *sample == 0.0));
        silence[0] = 1.0;
        processor.process_interleaved(&mut silence);
        let onset = silence.iter().position(|sample| sample.abs() > 1e-8).unwrap();
        assert!((onset as f32 / 96_000.0 - 1116.0 / 44_100.0).abs() < 2.0 / 96_000.0);
    }

    #[test]
    fn master_attenuation_survives_bypass_and_preserves_stereo() {
        let mut settings = measured(EqSettings::flat());
        settings.level_db = -24.0;
        let mut processor = EqProcessor::new(settings, 2, RATE);
        let gain = 10f32.powf(-24.0 / 20.0);
        for bypass in [true, false, true] {
            settings.bypass = bypass;
            processor.set_settings(settings);
            let mut block = [0.8, -0.2].repeat(600);
            processor.process_interleaved(&mut block);
            for frame in block.chunks_exact(2) {
                assert!((frame[0] - 0.8 * gain).abs() < 1e-7);
                assert!((frame[1] + 0.2 * gain).abs() < 1e-7);
            }
        }
    }

    #[test]
    fn master_floor_silences_dry_and_reverb_after_the_ramp() {
        for bypass in [false, true] {
            let mut settings = measured(EqSettings::flat());
            settings.bypass = bypass;
            settings.reverb.mix = 0.8;
            let mut processor = EqProcessor::new(settings, 2, RATE);
            processor.process_interleaved(&mut vec![0.2; 9_600]);
            settings.level_db = LEVEL_MIN_DB;
            processor.set_settings(settings);
            let mut block = vec![0.2; 2_000];
            processor.process_interleaved(&mut block);
            assert!(block[FADE_SAMPLES as usize * 2..].iter().all(|sample| *sample == 0.0));
            let mut silent = EqProcessor::new(settings, 2, RATE);
            let mut input = [0.5, -0.25];
            silent.process_interleaved(&mut input);
            assert_eq!(input, [0.0; 2]);
        }
    }

    #[test]
    fn lowering_master_attenuates_the_existing_reverb_tail() {
        let mut settings = measured(EqSettings::flat());
        settings.reverb = ReverbSettings { mix: 1.0, decay_seconds: 2.0, tone: 0.6 };
        let mut lowered = EqProcessor::new(settings, 1, RATE);
        let mut reference = EqProcessor::new(settings, 1, RATE);
        let mut impulse = vec![0.0; 4_800];
        impulse[0] = 1.0;
        lowered.process_interleaved(&mut impulse.clone());
        reference.process_interleaved(&mut impulse);
        settings.level_db = -20.0;
        lowered.set_settings(settings);
        let mut actual = vec![0.0; 4_800];
        let mut expected = actual.clone();
        lowered.process_interleaved(&mut actual);
        reference.process_interleaved(&mut expected);
        assert!(expected[480..].iter().any(|sample| sample.abs() > 1e-5));
        for (actual, expected) in actual[480..].iter().zip(&expected[480..]) {
            assert!((actual - expected * 0.1).abs() < 1e-7);
        }
    }

    #[test]
    fn saved_legacy_trim_migrates_without_increasing_gain() {
        for (trim, expected) in [(-18.0, -18.0), (-3.0, -3.0), (0.0, 0.0), (12.0, 0.0)] {
            let mut original = EqSettings::flat();
            original.bands[0].gain_db = 4.0;
            original.reverb.mix = 0.4;
            let mut document = serde_json::to_value(original).unwrap();
            document.as_object_mut().unwrap().remove("level_db");
            document["trim_db"] = serde_json::json!(trim);
            let migrated: EqSettings = serde_json::from_value(document.clone()).unwrap();
            assert_eq!(migrated.level_db, expected);
            assert_eq!(migrated.level_migration_db, (trim > 0.0).then_some(trim));
            assert_eq!(serde_json::from_str::<EqSettings>(&serde_json::to_string(&migrated).unwrap()).unwrap(), migrated);
            assert_eq!(migrated.bands, original.bands);
            assert_eq!(migrated.reverb, original.reverb);
            document["level_db"] = serde_json::json!(-30.0);
            assert_eq!(serde_json::from_value::<EqSettings>(document).unwrap().level_db, -30.0);
        }
    }

    #[test]
    fn the_curve_is_logarithmic_and_ends_at_the_band_edges() {
        let settings = EqSettings::flat();
        let curve = settings.curve(RATE, 64);
        assert_eq!(curve.len(), 64);
        assert!((curve[0][0] - FREQ_MIN).abs() < 0.5);
        assert!((curve[63][0] - FREQ_MAX).abs() < 5.0);
        assert!(curve.windows(2).all(|pair| pair[0][0] < pair[1][0]));
        assert!(curve.iter().all(|point| point[1].abs() < 1e-4));
    }
}
