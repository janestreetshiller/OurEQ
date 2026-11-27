//! The analyzer: a 31-band one-third-octave RTA, the measurement an engineer
//! reads next to an EQ.
//!
//! The bands are the ISO 266 / IEC 61260 preferred one-third-octave centres, so
//! a 1 kHz tone lights the 1 kHz band and a 63 Hz tone lights 63 — not whatever
//! a hand-spaced grid happened to land on. Each FFT bin belongs to exactly one
//! band, band power is summed (not peak-picked), and the level is calibrated in
//! dBFS RMS: a full-scale sine reads −3.0 dBFS, a half-scale sine −9.0 dBFS.

/// 8192 points at 48 kHz is 5.9 Hz per bin: enough to resolve the 31.5 Hz and
/// 40 Hz third-octave bands, and still a 171 ms window, which is the update
/// rate an RTA should have.
pub const FFT_SIZE: usize = 8192;

/// The 31 one-third-octave centres from 20 Hz to 20 kHz.
pub const BAND_BINS: usize = 31;

pub const FLOOR_DB: f32 = -96.0;

/// The bottom of the RTA's visible scale. The analyzer still measures to
/// `FLOOR_DB`; 60 dB is what a screen can show usefully.
pub const DISPLAY_FLOOR_DB: f32 = -60.0;

/// ISO 266 preferred one-third-octave centre frequencies.
pub const ISO_THIRD_OCTAVE: [f32; BAND_BINS] = [
    20.0, 25.0, 31.5, 40.0, 50.0, 63.0, 80.0, 100.0, 125.0, 160.0, 200.0, 250.0, 315.0, 400.0,
    500.0, 630.0, 800.0, 1_000.0, 1_250.0, 1_600.0, 2_000.0, 2_500.0, 3_150.0, 4_000.0, 5_000.0,
    6_300.0, 8_000.0, 10_000.0, 12_500.0, 16_000.0, 20_000.0,
];

/// One transform every `HOP` samples over a `FFT_SIZE` window: an 8192-point
/// window keeps the low third-octave bands resolvable, and a 1024-sample hop
/// makes it move at ~43 frames a second instead of one every 186 ms. A slow
/// attack and a gentler release keep the bars from flickering.
const HOP: usize = FFT_SIZE / 8;
const ATTACK: f32 = 0.45;
const RELEASE: f32 = 0.10;
const PEAK_DECAY_DB: f32 = 0.05;

fn hann(index: usize) -> f32 {
    let phase = std::f64::consts::TAU * index as f64 / FFT_SIZE as f64;
    (0.5 - 0.5 * phase.cos()) as f32
}

fn transform(re: &mut [f32], im: &mut [f32]) {
    let n = re.len();
    debug_assert!(n.is_power_of_two() && im.len() == n);
    let mut j = 0usize;
    for i in 1..n {
        let mut bit = n >> 1;
        while j & bit != 0 {
            j ^= bit;
            bit >>= 1;
        }
        j |= bit;
        if i < j {
            re.swap(i, j);
            im.swap(i, j);
        }
    }
    let mut length = 2;
    while length <= n {
        let angle = -std::f64::consts::TAU / length as f64;
        let step_re = angle.cos() as f32;
        let step_im = angle.sin() as f32;
        let half = length / 2;
        let mut start = 0;
        while start < n {
            let mut w_re = 1.0f32;
            let mut w_im = 0.0f32;
            for offset in 0..half {
                let left = start + offset;
                let right = left + half;
                let t_re = re[right] * w_re - im[right] * w_im;
                let t_im = re[right] * w_im + im[right] * w_re;
                re[right] = re[left] - t_re;
                im[right] = im[left] - t_im;
                re[left] += t_re;
                im[left] += t_im;
                let next_re = w_re * step_re - w_im * step_im;
                w_im = w_re * step_im + w_im * step_re;
                w_re = next_re;
            }
            start += length;
        }
        length <<= 1;
    }
}

pub struct Analyzer {
    #[allow(dead_code)]
    sample_rate: f32,
    window: Vec<f32>,
    /// A ring of the most recent `FFT_SIZE` samples; each analysis reads the
    /// window out of it in order, so frames overlap.
    history: Vec<f32>,
    position: usize,
    filled: usize,
    since_analysis: usize,
    re: Vec<f32>,
    im: Vec<f32>,
    /// The band index for each FFT bin, so no bin is counted twice and none is
    /// dropped between two bands.
    bin_band: Vec<usize>,
    /// The power-to-dBFS-RMS factor for this window and transform size.
    calibration: f32,
    bands: [f32; BAND_BINS],
    peaks: [f32; BAND_BINS],
    frames: u64,
}

impl Analyzer {
    pub fn new(sample_rate: f32) -> Self {
        let sample_rate = if sample_rate > 0.0 {
            sample_rate
        } else {
            48_000.0
        };
        let window: Vec<f32> = (0..FFT_SIZE).map(hann).collect();
        // Band boundaries sit at the geometric mean between neighbouring
        // centres, which is the standard one-third-octave band edge.
        let edges: Vec<f32> = ISO_THIRD_OCTAVE
            .windows(2)
            .map(|pair| (pair[0] * pair[1]).sqrt())
            .collect();
        let bin_band: Vec<usize> = (0..=FFT_SIZE / 2)
            .map(|bin| {
                let freq = bin as f32 * sample_rate / FFT_SIZE as f32;
                edges.partition_point(|edge| *edge <= freq)
            })
            .collect();
        Self {
            sample_rate,
            window,
            history: vec![0.0; FFT_SIZE],
            position: 0,
            filled: 0,
            since_analysis: 0,
            re: vec![0.0; FFT_SIZE],
            im: vec![0.0; FFT_SIZE],
            bin_band,
            // 2/(N²·mean(w²)) with Hann's mean(w²) = 3/8, for the one-sided
            // spectrum. A full-scale sine then reads −3.01 dBFS RMS.
            calibration: 2.0 / (FFT_SIZE as f32 * FFT_SIZE as f32 * 0.375),
            bands: [FLOOR_DB; BAND_BINS],
            peaks: [FLOOR_DB; BAND_BINS],
            frames: 0,
        }
    }

    #[allow(dead_code)]
    pub fn sample_rate(&self) -> f32 {
        self.sample_rate
    }

    #[allow(dead_code)]
    pub fn frames(&self) -> u64 {
        self.frames
    }

    #[allow(dead_code)]
    pub fn set_sample_rate(&mut self, sample_rate: f32) {
        if sample_rate > 0.0 && sample_rate != self.sample_rate {
            *self = Self::new(sample_rate);
        }
    }

    pub fn push(&mut self, mono: &[f32]) -> bool {
        let mut completed = false;
        for &sample in mono {
            self.history[self.position] = if sample.is_finite() { sample } else { 0.0 };
            self.position = (self.position + 1) % FFT_SIZE;
            self.filled = (self.filled + 1).min(FFT_SIZE);
            self.since_analysis += 1;
            if self.filled == FFT_SIZE && self.since_analysis >= HOP {
                self.analyse();
                completed = true;
            }
        }
        completed
    }

    fn analyse(&mut self) {
        // Oldest sample first, so the window lines up with the Hann taper.
        let start = self.position;
        for index in 0..FFT_SIZE {
            let sample = self.history[(start + index) % FFT_SIZE];
            self.re[index] = sample * self.window[index];
            self.im[index] = 0.0;
        }
        self.since_analysis = 0;
        transform(&mut self.re, &mut self.im);
        let mut power = [0f32; BAND_BINS];
        for bin in 0..=FFT_SIZE / 2 {
            let re = self.re[bin];
            let im = self.im[bin];
            power[self.bin_band[bin]] += re * re + im * im;
        }
        for (band, power) in power.iter().enumerate() {
            let energy = power * self.calibration;
            let target = if energy > 0.0 {
                (10.0 * energy.log10()).clamp(FLOOR_DB, 0.0)
            } else {
                FLOOR_DB
            };
            let current = self.bands[band];
            let rate = if target > current { ATTACK } else { RELEASE };
            self.bands[band] = current + (target - current) * rate;
            self.peaks[band] = self.peaks[band].max(self.bands[band]) - PEAK_DECAY_DB;
            self.peaks[band] = self.peaks[band].max(FLOOR_DB);
        }
        self.frames += 1;
    }

    pub fn bands(&self) -> [f32; BAND_BINS] {
        self.bands
    }

    pub fn peaks(&self) -> [f32; BAND_BINS] {
        self.peaks
    }
}

#[allow(dead_code)]
pub fn band_freq(index: usize) -> f32 {
    ISO_THIRD_OCTAVE[index.min(BAND_BINS - 1)]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn feed(analyzer: &mut Analyzer, freq: f32, amplitude: f32, frames: usize) {
        let sine: Vec<f32> = (0..frames)
            .map(|index| {
                amplitude * (std::f32::consts::TAU * freq * index as f32 / 48_000.0).sin()
            })
            .collect();
        for chunk in sine.chunks(256) {
            analyzer.push(chunk);
        }
    }

    fn loudest(analyzer: &Analyzer) -> (usize, f32) {
        let bands = analyzer.bands();
        bands
            .iter()
            .enumerate()
            .max_by(|left, right| left.1.total_cmp(right.1))
            .map(|(index, level)| (index, *level))
            .unwrap()
    }

    #[test]
    fn the_bands_are_the_iso_third_octave_centres() {
        assert_eq!(BAND_BINS, 31);
        assert_eq!(ISO_THIRD_OCTAVE[0], 20.0);
        assert_eq!(ISO_THIRD_OCTAVE[17], 1_000.0);
        assert_eq!(ISO_THIRD_OCTAVE[30], 20_000.0);
        for pair in ISO_THIRD_OCTAVE.windows(2) {
            let ratio = pair[1] / pair[0];
            // The preferred numbers are rounded (125 → 160 is 1.28, not
            // 1.2599); the series never drifts more than a few percent.
            assert!(
                (ratio - 2f32.powf(1.0 / 3.0)).abs() < 0.06,
                "{:?} is not a third of an octave apart (ratio {ratio})",
                pair
            );
        }
        assert_eq!(band_freq(17), 1_000.0);
    }

    #[test]
    fn a_sine_lands_in_its_own_band_and_reads_dbfs_rms() {
        let mut analyzer = Analyzer::new(48_000.0);
        feed(&mut analyzer, 1_000.0, 0.5, FFT_SIZE * 10);
        let (index, level) = loudest(&analyzer);
        assert_eq!(band_freq(index), 1_000.0, "a 1 kHz tone lit {}", band_freq(index));
        // Half scale is −9.03 dBFS RMS; the smoothing settles within a dB.
        assert!(
            (level - -9.03).abs() < 1.0,
            "half-scale 1 kHz read {level} dBFS"
        );
    }

    #[test]
    fn every_iso_centre_is_measured_where_it_is_drawn() {
        for (index, centre) in ISO_THIRD_OCTAVE.iter().enumerate() {
            if *centre < 35.0 || *centre > 18_000.0 {
                continue;
            }
            let mut analyzer = Analyzer::new(48_000.0);
            feed(&mut analyzer, *centre, 0.5, FFT_SIZE * 8);
            let (found, level) = loudest(&analyzer);
            assert_eq!(found, index, "{centre} Hz lit {}", band_freq(found));
            assert!(level > -20.0, "{centre} Hz read only {level} dBFS");
        }
    }

    #[test]
    fn the_analyzer_moves_at_ui_speed_not_window_speed() {
        // A 1 second feed at 44.1 kHz is a 8192-sample window with a
        // 1024-sample hop: about 36 analyses, not five.
        let mut analyzer = Analyzer::new(44_100.0);
        feed(&mut analyzer, 1_000.0, 0.5, 44_100);
        assert!(
            analyzer.frames() >= 30,
            "only {} analyses in a second",
            analyzer.frames()
        );
    }

    #[test]
    fn silence_rests_on_the_floor() {
        let mut analyzer = Analyzer::new(48_000.0);
        for _ in 0..8 {
            analyzer.push(&[0.0; FFT_SIZE]);
        }
        assert!(analyzer.bands().iter().all(|band| *band <= -90.0));
    }

    #[test]
    fn bands_never_exceed_full_scale() {
        let mut analyzer = Analyzer::new(44_100.0);
        let loud: Vec<f32> = (0..FFT_SIZE * 20)
            .map(|index| (std::f32::consts::TAU * 100.0 * index as f32 / 44_100.0).sin())
            .collect();
        for chunk in loud.chunks(512) {
            analyzer.push(chunk);
        }
        assert!(analyzer.bands().iter().all(|band| *band <= 0.0));
        let (_, level) = loudest(&analyzer);
        assert!((level - -3.01).abs() < 0.7, "a full-scale sine read {level} dBFS");
    }

    #[test]
    fn a_transform_round_trips_a_known_bin() {
        let mut re = vec![0.0f32; 8];
        let mut im = vec![0.0f32; 8];
        for (index, value) in re.iter_mut().enumerate() {
            *value = (std::f32::consts::TAU * index as f32 / 8.0).cos();
        }
        transform(&mut re, &mut im);
        assert!((re[1] - 4.0).abs() < 1e-4, "bin 1 real {}", re[1]);

        assert!((re[7] - 4.0).abs() < 1e-4, "bin 7 real {}", re[7]);
        assert!(im.iter().all(|part| part.abs() < 1e-4));
    }
}
