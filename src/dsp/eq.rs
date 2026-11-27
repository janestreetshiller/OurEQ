use super::biquad::{Biquad, BiquadState};
use serde::{Deserialize, Serialize};

pub const BAND_COUNT: usize = 6;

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

pub const TRIM_LIMIT: f32 = 18.0;

pub const FADE_SAMPLES: u32 = 480;

pub const SAMPLE_CEILING: f32 = 4.0;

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

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct Band {
    pub kind: BandKind,
    pub freq: f32,
    pub gain_db: f32,
    pub q: f32,
}

impl Band {
    pub const fn new(kind: BandKind, freq: f32, gain_db: f32, q: f32) -> Self {
        Self {
            kind,
            freq,
            gain_db,
            q,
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

    pub fn section(&self, sample_rate: f32) -> Biquad {
        match self.kind {
            BandKind::LowShelf => Biquad::low_shelf(sample_rate, self.freq, self.gain_db, self.q),
            BandKind::Peaking => Biquad::peaking(sample_rate, self.freq, self.gain_db, self.q),
            BandKind::HighShelf => Biquad::high_shelf(sample_rate, self.freq, self.gain_db, self.q),
            BandKind::LowPass => Biquad::low_pass(sample_rate, self.freq, self.q),
            BandKind::HighPass => Biquad::high_pass(sample_rate, self.freq, self.q),
        }
    }

    pub fn magnitude_db(&self, freq: f32, sample_rate: f32) -> f32 {
        self.section(sample_rate).magnitude_db(freq, sample_rate)
    }
}

impl Default for Band {
    fn default() -> Self {
        Self::new(BandKind::Peaking, 1_000.0, 0.0, 1.0)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
pub struct EqSettings {
    pub bands: [Band; BAND_COUNT],
    pub trim_db: f32,
    pub bypass: bool,
    /// Hear one node on its own, which is how a band is checked for a ring or a
    /// resonance it is meant to remove.
    pub solo: Option<usize>,
    /// Hold the output under full scale by following the curve's largest lift,
    /// so a boosted shape cannot clip on its own.
    pub auto_gain: bool,
    /// The output limiter, on unless the owner turns it off.
    pub limiter: bool,
    pub analyze: Analysis,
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
            trim_db: 0.0,
            bypass: false,
            solo: None,
            auto_gain: true,
            limiter: true,
            analyze: Analysis::Pre,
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
    trim_db: f32,
    bypass: bool,
    solo: Option<usize>,
    auto_gain: bool,
    limiter: bool,
    analyze: Analysis,
}

impl Default for StoredEqSettings {
    fn default() -> Self {
        let settings = EqSettings::default();
        Self {
            bands: StoredBands::default(),
            trim_db: settings.trim_db,
            bypass: settings.bypass,
            solo: settings.solo,
            auto_gain: settings.auto_gain,
            limiter: settings.limiter,
            analyze: settings.analyze,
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
            trim_db: stored.trim_db,
            bypass: stored.bypass,
            solo: stored
                .solo
                .and_then(|solo| indices[..BAND_COUNT].iter().position(|&index| index == solo)),
            auto_gain: stored.auto_gain,
            limiter: stored.limiter,
            analyze: stored.analyze,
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
        self.trim_db = if self.trim_db.is_finite() {
            self.trim_db.clamp(-TRIM_LIMIT, TRIM_LIMIT)
        } else {
            0.0
        };
        self.solo = self.solo.filter(|index| *index < BAND_COUNT);
    }

    pub fn sanitized(mut self) -> Self {
        self.sanitize();
        self
    }

    #[allow(dead_code)]
    pub fn is_flat(&self) -> bool {
        self.bands.iter().all(Band::is_flat) && self.trim_db == 0.0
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
        let bands: f32 = self
            .bands
            .iter()
            .map(|band| band.magnitude_db(freq, sample_rate))
            .sum();
        bands + self.trim_db
    }

    fn sections(&self, sample_rate: f32) -> [Biquad; BAND_COUNT] {
        std::array::from_fn(|index| {
            if self.solo.is_none_or(|solo| solo == index) {
                self.bands[index].section(sample_rate)
            } else {
                Biquad::IDENTITY
            }
        })
    }

    /// The largest lift the shape applies anywhere, in decibels. Auto gain uses
    /// it to know how far down the output has to sit. Measured at the output's
    /// own rate, not a fixed one.
    pub fn peak_boost_db_at(&self, sample_rate: f32) -> f32 {
        section_peak_db(&self.sections(sample_rate), sample_rate)
    }

    #[allow(dead_code)]
    pub fn peak_boost_db(&self) -> f32 {
        self.peak_boost_db_at(48_000.0)
    }

    /// The gain the processor applies on top of the owner's trim.
    pub fn auto_trim_db_at(&self, sample_rate: f32) -> f32 {
        if self.auto_gain {
            -self.peak_boost_db_at(sample_rate)
        } else {
            0.0
        }
    }

    #[allow(dead_code)]
    pub fn auto_trim_db(&self) -> f32 {
        self.auto_trim_db_at(48_000.0)
    }

    pub fn output_gain_db_at(&self, sample_rate: f32) -> f32 {
        self.trim_db + self.auto_trim_db_at(sample_rate)
    }

    #[allow(dead_code)]
    pub fn output_gain_db(&self) -> f32 {
        self.output_gain_db_at(48_000.0)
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

    pub fn trim_gain_at(&self, sample_rate: f32) -> f32 {
        10f32.powf(self.output_gain_db_at(sample_rate) / 20.0)
    }

    #[allow(dead_code)]
    pub fn trim_gain(&self) -> f32 {
        self.trim_gain_at(48_000.0)
    }
}

fn section_peak_db(sections: &[Biquad; BAND_COUNT], sample_rate: f32) -> f32 {
    let span = (FREQ_MAX / FREQ_MIN).ln();
    let mut peak = 0.0f32;
    for index in 0..512 {
        let freq = FREQ_MIN * (index as f32 / 511.0 * span).exp();
        let gain = sections.iter().map(|section| section.magnitude_db(freq, sample_rate)).sum();
        peak = peak.max(gain);
    }
    peak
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
    sections: [Biquad; BAND_COUNT],
    ramp_start: [Biquad; BAND_COUNT],
    targets: [Biquad; BAND_COUNT],
    active: [bool; BAND_COUNT],
    states: Vec<[BiquadState; BAND_COUNT]>,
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
    reduction_db: f32,
    release: f32,
}

impl EqProcessor {
    fn gain(settings: &EqSettings, sections: &[Biquad; BAND_COUNT], rate: f32) -> f64 {
        let cut = if settings.auto_gain { section_peak_db(sections, rate) } else { 0.0 };
        10f64.powf(f64::from(settings.trim_db - cut) / 20.0)
    }

    pub fn new(settings: EqSettings, channels: usize, sample_rate: f32) -> Self {
        let settings = settings.sanitized();
        let channels = channels.max(1);
        let sections = settings.sections(sample_rate);
        let output_gain = Self::gain(&settings, &sections, sample_rate);
        let wet_target = if settings.bypass { 0.0 } else { 1.0 };
        Self {
            settings, sample_rate, channels,
            sections, ramp_start: sections, targets: sections,
            active: std::array::from_fn(|index| !sections[index].is_identity()),
            states: vec![[BiquadState::default(); BAND_COUNT]; channels],
            fade_remaining: 0,
            fade_total: (sample_rate / 48_000.0 * FADE_SAMPLES as f32).round().max(1.0) as u32,
            gain_remaining: 0, gain_step: 0.0, output_gain, gain_target: output_gain,
            wet: wet_target, wet_target, peak: 0.0, limiter_gain: 1.0, reduction_db: 0.0,
            release: 1.0 - (-1.0f32 / (0.160 * sample_rate)).exp(),
        }
    }

    pub fn settings(&self) -> &EqSettings { &self.settings }

    pub fn set_settings(&mut self, settings: EqSettings) {
        let settings = settings.sanitized();
        if settings == self.settings { return; }
        let shape_changed = settings.bands != self.settings.bands || settings.solo != self.settings.solo;
        let gain_changed = settings.trim_db != self.settings.trim_db
            || settings.auto_gain != self.settings.auto_gain
            || (shape_changed && settings.auto_gain);
        if shape_changed {
            self.targets = settings.sections(self.sample_rate);
            for index in 0..BAND_COUNT {
                let from = self.sections[index];
                let to = self.targets[index];
                // A unity section must retain the other endpoint's poles.
                // Interpolating poles from zero concentrates the audible
                // change at the end of the ramp instead of sweeping gain.
                self.ramp_start[index] = if from.is_identity() { to.unity_with_poles() } else { from };
                if to.is_identity() { self.targets[index] = from.unity_with_poles(); }
            }
            self.active = std::array::from_fn(|index| {
                !self.sections[index].is_identity() || !self.targets[index].is_identity()
            });
            self.fade_remaining = self.fade_total;
        }
        if gain_changed {
            self.gain_target = Self::gain(&settings, &self.targets, self.sample_rate);
            self.gain_step = (self.gain_target - self.output_gain) / f64::from(self.fade_total);
            self.gain_remaining = self.fade_total;
        }
        self.wet_target = if settings.bypass { 0.0 } else { 1.0 };
        if !settings.limiter { self.limiter_gain = 1.0; }
        self.settings = settings;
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
                    self.active = std::array::from_fn(|index| !self.targets[index].is_identity());
                    for states in &mut self.states {
                        for (index, state) in states.iter_mut().enumerate() {
                            if !self.active[index] { state.reset(); }
                        }
                    }
                } else {
                    let progress = 1.0 - f64::from(self.fade_remaining) / f64::from(self.fade_total);
                    for index in 0..BAND_COUNT {
                        self.sections[index] = self.ramp_start[index].interpolate(self.targets[index], progress);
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
            let mut frame_peak = 0.0f32;
            for (sample, states) in frame.iter_mut().zip(&mut self.states) {
                let dry = f64::from(*sample);
                let mut rendered = dry;
                for index in 0..BAND_COUNT {
                    if self.active[index] {
                        rendered = self.sections[index].process(&mut states[index], rendered);
                    }
                }
                *sample = (dry + (rendered * self.output_gain - dry) * f64::from(self.wet)) as f32;
                frame_peak = frame_peak.max(sample.abs());
            }
            if self.settings.limiter {
                let target = if frame_peak > threshold { threshold / frame_peak } else { 1.0 };
                if target < self.limiter_gain { self.limiter_gain = target; }
                else { self.limiter_gain += (target - self.limiter_gain) * self.release; }
                lowest_gain = lowest_gain.min(self.limiter_gain);
            }
            let gain = if self.settings.limiter { self.limiter_gain } else { 1.0 };
            for sample in frame {
                *sample = (*sample * gain).clamp(-SAMPLE_CEILING, SAMPLE_CEILING);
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
        settings.auto_gain = false;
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
    fn trim_scales_the_output() {
        let mut settings = measured(EqSettings::flat());
        settings.trim_db = -6.0;
        let db = 20.0 * rendered_peak(settings, 1_000.0).log10();
        assert!((db + 6.0).abs() < 0.1, "trim rendered {db} dB");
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

    #[test]
    fn solo_of_a_flat_node_is_the_dry_signal() {
        let mut settings = measured(EqSettings::flat());
        settings.solo = Some(4);
        let db = 20.0 * rendered_peak(settings, 1_000.0).log10();
        assert!(db.abs() < 0.05, "soloing a flat node changed the level {db} dB");
    }

    #[test]
    fn auto_gain_holds_a_boosted_curve_under_full_scale() {
        let mut settings = EqSettings::flat();
        settings.auto_gain = true;
        settings.bands[3] = Band::new(BandKind::Peaking, 1_000.0, 12.0, 1.0);
        assert!((settings.peak_boost_db() - 12.0).abs() < 0.5);
        let peak = rendered_peak_at(settings, 1_000.0, 0.9);
        let db = 20.0 * peak.log10();
        assert!(db <= 0.1, "auto gain left {db} dB");
        assert!(db > -3.0, "auto gain pulled too far: {db} dB");
    }

    #[test]
    fn auto_gain_leaves_a_negative_curve_alone() {
        let mut settings = EqSettings::flat();
        settings.auto_gain = true;
        settings.bands[3] = Band::new(BandKind::Peaking, 1_000.0, -6.0, 1.0);
        assert_eq!(settings.auto_trim_db(), 0.0);
        assert_eq!(settings.output_gain_db(), 0.0);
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
        settings.trim_db = -2.0;
        settings.solo = Some(2);
        settings.analyze = Analysis::Post;
        let encoded = serde_json::to_string(&settings).unwrap();
        let decoded: EqSettings = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded.sanitized(), settings);
        assert_eq!(decoded.bands.len(), 6);
        assert_eq!(serde_json::from_str::<serde_json::Value>(&encoded).unwrap()["bands"].as_array().unwrap().len(), 6);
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
        assert_eq!(decoded.analyze, Analysis::Pre);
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
        assert_eq!(decoded.trim_db, -2.5);
        assert!(decoded.bypass);
        assert!(!decoded.auto_gain);
        assert!(!decoded.limiter);
        assert_eq!(decoded.analyze, Analysis::Post);
        for frequency in [20.0, 55.0, 90.0, 250.0, 1_500.0, 4_000.0, 10_500.0, 20_000.0] {
            let original = bands.iter().map(|band| band.magnitude_db(frequency, RATE)).sum::<f32>() - 2.5;
            assert!((decoded.magnitude_db(frequency, RATE) - original).abs() < 1e-4);
        }
        let mut enabled = decoded;
        enabled.bypass = false;
        let mut processor = EqProcessor::new(enabled, 1, RATE);
        let mut block: Vec<f32> = (0..2_048)
            .map(|index| 0.05 * (std::f32::consts::TAU * 370.0 * index as f32 / RATE).sin())
            .collect();
        let mut expected = block.clone();
        let sections = bands.map(|band| band.section(RATE));
        let mut states = [BiquadState::default(); 10];
        for sample in &mut expected {
            let dry = *sample;
            for (section, state) in sections.iter().zip(&mut states) {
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
        settings.trim_db = 1.5;
        settings.bypass = true;
        settings.solo = Some(5);
        settings.auto_gain = false;
        settings.limiter = false;
        settings.analyze = Analysis::Post;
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
        settings.trim_db = f32::NEG_INFINITY;
        settings.solo = Some(99);
        let clean = settings.sanitized();
        assert!(clean.bands[2].gain_db == 0.0);
        assert!((clean.bands[2].freq - 1_000.0).abs() < f32::EPSILON);
        assert_eq!(clean.trim_db, 0.0);
        assert_eq!(clean.solo, None);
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
        settings.trim_db = 12.0;
        settings.limiter = true;
        let mut first = EqProcessor::new(settings, 2, RATE);
        let mut second = EqProcessor::new(settings, 2, RATE);
        let mut left_quiet = [0.1, 0.9].repeat(64);
        let mut right_quiet = [0.9, 0.1].repeat(64);
        first.process_interleaved(&mut left_quiet);
        second.process_interleaved(&mut right_quiet);
        for (a, b) in left_quiet.chunks_exact(2).zip(right_quiet.chunks_exact(2)) {
            assert!((a[0] / a[1] - 1.0 / 9.0).abs() < 1e-6);
            assert!((a[0] - b[1]).abs() < 1e-6 && (a[1] - b[0]).abs() < 1e-6);
            assert!(a.iter().all(|sample| sample.abs() <= 1.0 + 1e-6));
        }
    }

    #[test]
    fn trim_changes_ramp_without_a_first_sample_jump() {
        let mut settings = measured(EqSettings::flat());
        let mut processor = EqProcessor::new(settings, 1, RATE);
        settings.trim_db = 6.0;
        processor.set_settings(settings);
        let mut samples = vec![0.25; 600];
        processor.process_interleaved(&mut samples);
        assert!((samples[0] - 0.25).abs() < 0.002);
        assert!(samples.windows(2).all(|pair| pair[1] >= pair[0]));
        assert!((samples[599] - 0.25 * 10f32.powf(6.0 / 20.0)).abs() < 1e-6);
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
    fn solo_headroom_does_not_attenuate_for_an_inaudible_band() {
        let mut settings = EqSettings::flat();
        settings.auto_gain = true;
        settings.bands[3] = Band::new(BandKind::Peaking, 1_000.0, 18.0, 1.0);
        settings.solo = Some(0);
        let peak = rendered_peak_at(settings, 1_000.0, 0.25);
        assert!((peak - 0.25).abs() < 1e-4, "unrelated boost reduced solo to {peak}");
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
