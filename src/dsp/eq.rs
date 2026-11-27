

use super::biquad::{Biquad, BiquadState};
use serde::{Deserialize, Serialize};

pub const BAND_COUNT: usize = 10;

pub const FREQ_MIN: f32 = 20.0;

pub const FREQ_MAX: f32 = 20_000.0;

pub const GAIN_LIMIT: f32 = 18.0;

pub const Q_MIN: f32 = 0.15;
pub const Q_MAX: f32 = 12.0;

pub const TRIM_LIMIT: f32 = 18.0;

pub const FADE_SAMPLES: u32 = 480;

pub const SAMPLE_CEILING: f32 = 4.0;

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
        Self::LowShelf,
        Self::Peaking,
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

    pub fn uses_gain(self) -> bool {
        matches!(self, Self::LowShelf | Self::Peaking | Self::HighShelf)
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
        self.q = if self.q.is_finite() {
            self.q.clamp(Q_MIN, Q_MAX)
        } else {
            1.0
        };
    }

    pub fn is_flat(&self) -> bool {
        !self.kind.uses_gain() || self.gain_db == 0.0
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

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct EqSettings {
    pub bands: [Band; BAND_COUNT],
    pub trim_db: f32,
    pub bypass: bool,
}

impl Default for EqSettings {
    fn default() -> Self {
        let mut bands = [Band::default(); BAND_COUNT];
        bands[0] = Band::new(BandKind::LowShelf, 80.0, 0.0, 0.7);
        let centres = [
            120.0, 250.0, 500.0, 1_000.0, 2_000.0, 4_000.0, 8_000.0, 12_000.0,
        ];
        for (band, freq) in bands.iter_mut().skip(1).zip(centres) {
            *band = Band::new(BandKind::Peaking, freq, 0.0, 1.0);
        }
        bands[BAND_COUNT - 1] = Band::new(BandKind::HighShelf, 10_000.0, 0.0, 0.7);
        Self {
            bands,
            trim_db: 0.0,
            bypass: false,
        }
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
    }

    pub fn sanitized(mut self) -> Self {
        self.sanitize();
        self
    }

    pub fn is_flat(&self) -> bool {
        self.bands.iter().all(Band::is_flat) && self.trim_db == 0.0
    }

    pub fn magnitude_db(&self, freq: f32, sample_rate: f32) -> f32 {
        let bands: f32 = self
            .bands
            .iter()
            .map(|band| band.magnitude_db(freq, sample_rate))
            .sum();
        bands + self.trim_db
    }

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

    pub fn trim_gain(&self) -> f32 {
        10f32.powf(self.trim_db / 20.0)
    }
}

#[derive(Clone, Debug)]
struct Cascade {
    sections: [Biquad; BAND_COUNT],
    states: [BiquadState; BAND_COUNT],
}

impl Cascade {
    fn new(bands: &[Band; BAND_COUNT], sample_rate: f32) -> Self {
        Self {
            sections: std::array::from_fn(|index| bands[index].section(sample_rate)),
            states: [BiquadState::default(); BAND_COUNT],
        }
    }

    #[inline]
    fn process(&mut self, input: f32) -> f32 {
        let mut value = input;
        for index in 0..BAND_COUNT {
            value = self.sections[index].process(&mut self.states[index], value);
        }
        value
    }
}

pub struct EqProcessor {
    settings: EqSettings,
    sample_rate: f32,
    channels: usize,
    current: Vec<Cascade>,
    retired: Option<Vec<Cascade>>,
    fade_remaining: u32,
    fade_total: u32,
    wet: f32,
    wet_target: f32,
    peak: f32,
}

impl EqProcessor {
    pub fn new(settings: EqSettings, channels: usize, sample_rate: f32) -> Self {
        let settings = settings.sanitized();
        let channels = channels.max(1);
        let wet_target = if settings.bypass { 0.0 } else { 1.0 };
        Self {
            current: (0..channels)
                .map(|_| Cascade::new(&settings.bands, sample_rate))
                .collect(),
            settings,
            sample_rate,
            channels,
            retired: None,
            fade_remaining: 0,
            fade_total: FADE_SAMPLES,
            wet: wet_target,
            wet_target,
            peak: 0.0,
        }
    }

    pub fn settings(&self) -> &EqSettings {
        &self.settings
    }

    pub fn sample_rate(&self) -> f32 {
        self.sample_rate
    }

    pub fn channels(&self) -> usize {
        self.channels
    }

    pub fn set_settings(&mut self, settings: EqSettings) {
        let settings = settings.sanitized();
        if settings == self.settings {
            return;
        }
        let shape_changed = settings.bands != self.settings.bands;
        self.wet_target = if settings.bypass { 0.0 } else { 1.0 };
        self.settings = settings;
        if shape_changed {
            let fresh: Vec<Cascade> = (0..self.channels)
                .map(|_| Cascade::new(&settings.bands, self.sample_rate))
                .collect();
            self.retired = Some(std::mem::replace(&mut self.current, fresh));
            self.fade_remaining = self.fade_total;
        }
    }

    pub fn reconfigure(&mut self, channels: usize, sample_rate: f32) {
        if channels == self.channels && sample_rate == self.sample_rate {
            return;
        }
        self.channels = channels.max(1);
        self.sample_rate = sample_rate;
        self.current = (0..self.channels)
            .map(|_| Cascade::new(&self.settings.bands, sample_rate))
            .collect();
        self.retired = None;
        self.fade_remaining = 0;
    }

    pub fn take_peak(&mut self) -> f32 {
        std::mem::take(&mut self.peak)
    }

    pub fn process_interleaved(&mut self, samples: &mut [f32]) {
        if samples.is_empty() {
            return;
        }
        let channels = self.channels;
        let trim = self.settings.trim_gain();
        let step = 1.0 / self.fade_total.max(1) as f32;
        let Self {
            current,
            retired,
            fade_remaining,
            fade_total,
            wet,
            wet_target,
            peak,
            ..
        } = self;

        for frame in samples.chunks_exact_mut(channels) {
            if *wet < *wet_target {
                *wet = (*wet + step).min(*wet_target);
            } else if *wet > *wet_target {
                *wet = (*wet - step).max(*wet_target);
            }
            let progress = if *fade_remaining > 0 {
                1.0 - *fade_remaining as f32 / (*fade_total).max(1) as f32
            } else {
                1.0
            };
            for (channel, sample) in frame.iter_mut().enumerate() {
                let dry = *sample;
                let rendered = current[channel].process(dry) * trim;
                let shaped = match retired.as_mut() {
                    Some(previous) => {
                        let before = previous[channel].process(dry) * trim;
                        before + (rendered - before) * progress
                    }
                    None => rendered,
                };
                let level = (dry + (shaped - dry) * *wet).clamp(-SAMPLE_CEILING, SAMPLE_CEILING);
                *peak = peak.max(level.abs());
                *sample = level;
            }
            if *fade_remaining > 0 {
                *fade_remaining -= 1;
            }
        }
        if self.fade_remaining == 0 {
            self.retired = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RATE: f32 = 48_000.0;

    fn sine(freq: f32, frames: usize) -> Vec<f32> {
        (0..frames)
            .flat_map(|index| {
                let sample = (std::f32::consts::TAU * freq * index as f32 / RATE).sin();
                [sample, sample]
            })
            .collect()
    }

    fn rendered_peak(settings: EqSettings, freq: f32) -> f32 {
        let mut processor = EqProcessor::new(settings, 2, RATE);
        let mut block = sine(freq, 24_000);
        processor.process_interleaved(&mut block);
        let tail = &block[block.len() / 2..];
        tail.iter().fold(0f32, |peak, sample| peak.max(sample.abs()))
    }

    #[test]
    fn a_flat_shape_passes_audio_untouched() {
        let mut processor = EqProcessor::new(EqSettings::flat(), 2, RATE);
        let mut block = sine(1_000.0, 4_800);
        let original = block.clone();
        processor.process_interleaved(&mut block);
        for (rendered, expected) in block.iter().zip(original) {
            assert!((rendered - expected).abs() < 1e-5);
        }
    }

    #[test]
    fn a_boosted_node_lifts_its_centre() {
        let mut settings = EqSettings::flat();
        settings.bands[3] = Band::new(BandKind::Peaking, 1_000.0, 6.0, 1.0);
        let peak = rendered_peak(settings, 1_000.0);
        let db = 20.0 * peak.log10();
        assert!((db - 6.0).abs() < 0.6, "rendered {db} dB");
        let elsewhere = 20.0 * rendered_peak(settings, 60.0).log10();
        assert!(elsewhere.abs() < 0.8, "60 Hz moved {elsewhere} dB");
    }

    #[test]
    fn trim_scales_the_output() {
        let mut settings = EqSettings::flat();
        settings.trim_db = -6.0;
        let db = 20.0 * rendered_peak(settings, 1_000.0).log10();
        assert!((db + 6.0).abs() < 0.1, "trim rendered {db} dB");
    }

    #[test]
    fn bypass_returns_the_dry_signal() {
        let mut settings = EqSettings::flat();
        settings.bands[3] = Band::new(BandKind::Peaking, 1_000.0, 12.0, 1.0);
        settings.bypass = true;
        let db = 20.0 * rendered_peak(settings, 1_000.0).log10();
        assert!(db.abs() < 0.2, "bypassed output {db} dB");
    }

    #[test]
    fn a_settings_change_sweeps_the_level_instead_of_stepping_it() {
        let mut processor = EqProcessor::new(EqSettings::flat(), 2, RATE);
        let mut boosted = EqSettings::flat();
        boosted.bands[3] = Band::new(BandKind::Peaking, 1_000.0, 12.0, 1.0);
        let mut block = sine(1_000.0, 4_800);
        processor.process_interleaved(&mut block);
        processor.set_settings(boosted);
        let mut faded = sine(1_000.0, 6_000);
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
        let encoded = serde_json::to_string(&settings).unwrap();
        let decoded: EqSettings = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded.sanitized(), settings);
    }

    #[test]
    fn non_finite_input_is_sanitized_rather_than_rendered() {
        let mut settings = EqSettings::flat();
        settings.bands[2].gain_db = f32::NAN;
        settings.bands[2].freq = f32::INFINITY;
        settings.trim_db = f32::NEG_INFINITY;
        let clean = settings.sanitized();
        assert!(clean.bands[2].gain_db == 0.0);
        assert!((clean.bands[2].freq - 1_000.0).abs() < f32::EPSILON);
        assert_eq!(clean.trim_db, 0.0);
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
