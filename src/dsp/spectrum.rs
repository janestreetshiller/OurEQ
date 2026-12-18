//! The analyzer: a 31-band one-third-octave RTA, the measurement an engineer
//! reads next to an EQ.
//!
//! The bands are the ISO 266 / IEC 61260 preferred one-third-octave centres, so
//! a 1 kHz tone lights the 1 kHz band and a 63 Hz tone lights 63 — not whatever
//! a hand-spaced grid happened to land on. Each FFT bin belongs to exactly one
//! band, band power is summed (not peak-picked), and the level is calibrated in
//! dBFS RMS: a full-scale sine reads −3.0 dBFS, a half-scale sine −9.0 dBFS.

/// Low bands retain 5.4/5.9 Hz resolution at 44.1/48 kHz. Upper bands use a
/// separate 2048-point window: its energy centre is only 23.2/21.3 ms old,
/// rather than making every cymbal and consonant wait for the bass window.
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

const SHORT_SIZE: usize = 2048;
const SHORT_HOP: usize = SHORT_SIZE / 2;
const LOW_HOP: usize = FFT_SIZE / 4;
/// 500 Hz and above have sufficiently wide third-octave bands for the short
/// window. Each band uses exactly one resolution; their powers are not added.
const FIRST_SHORT_BAND: usize = 14;
const ATTACK_SECONDS: f32 = 0.008;
const RELEASE_SECONDS: f32 = 0.150;
const PEAK_DECAY_DB_PER_SECOND: f32 = 36.0;
const FLOOR_POWER: f32 = 2.511_886_4e-10; // 10^(FLOOR_DB / 10).

fn hann(index: usize, size: usize) -> f32 {
    let phase = std::f64::consts::TAU * index as f64 / size as f64;
    (0.5 - 0.5 * phase.cos()) as f32
}

fn fft_twiddles(size: usize) -> Vec<(f32, f32)> {
    (0..size / 2)
        .map(|index| {
            let phase = -std::f64::consts::TAU * index as f64 / size as f64;
            (phase.cos() as f32, phase.sin() as f32)
        })
        .collect()
}

fn transform(re: &mut [f32], im: &mut [f32], twiddles: &[(f32, f32)]) {
    let n = re.len();
    debug_assert!(n.is_power_of_two() && im.len() == n && twiddles.len() == n / 2);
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
        let stride = n / length;
        let half = length / 2;
        let mut start = 0;
        while start < n {
            for offset in 0..half {
                let (w_re, w_im) = twiddles[offset * stride];
                let left = start + offset;
                let right = left + half;
                let t_re = re[right] * w_re - im[right] * w_im;
                let t_im = re[right] * w_im + im[right] * w_re;
                re[right] = re[left] - t_re;
                im[right] = im[left] - t_im;
                re[left] += t_re;
                im[left] += t_im;
            }
            start += length;
        }
        length <<= 1;
    }
}

struct MeasuredPower {
    mix: [f32; BAND_BINS],
    /// Left, right, mid, side; the first pair only on multichannel devices.
    stereo: [[f32; BAND_BINS]; 4],
}

/// FFT storage is allocated once. Two real channels share one complex FFT:
/// |Z[k]|² + |Z[N-k]|² is twice their summed spectral power, regardless of
/// phase. No PCM downmix, per-channel FFT copies, or processing-time allocation.
struct Resolution {
    window: Vec<f32>,
    re: Vec<f32>,
    im: Vec<f32>,
    /// Setup-only f64-generated rotations avoid both per-butterfly twiddle
    /// arithmetic and accumulated phase error in stereo null measurements.
    twiddles: Vec<(f32, f32)>,
    first_bin: usize,
    bin_band: Vec<usize>,
    calibration: f32,
    attack: f32,
    release: f32,
    peak_decay: f32,
}

impl Resolution {
    fn new(
        size: usize,
        hop: usize,
        sample_rate: f32,
        channels: usize,
        bands: std::ops::Range<usize>,
    ) -> Self {
        let mut resolution = Self {
            window: (0..size).map(|index| hann(index, size)).collect(),
            re: vec![0.0; size],
            im: vec![0.0; size],
            twiddles: fft_twiddles(size),
            first_bin: 0,
            bin_band: Vec::with_capacity(size / 2 + 1),
            // One-sided Hann power, averaged across channels. DC and Nyquist
            // get half this factor below because they have no mirrored bin.
            calibration: 2.0 / (size as f32 * size as f32 * 0.375 * channels as f32),
            attack: 0.0,
            release: 0.0,
            peak_decay: 0.0,
        };
        resolution.retune(hop, sample_rate, bands);
        resolution
    }

    fn retune(&mut self, hop: usize, sample_rate: f32, bands: std::ops::Range<usize>) {
        let edges: [f32; BAND_BINS - 1] = std::array::from_fn(|i| {
            (ISO_THIRD_OCTAVE[i] * ISO_THIRD_OCTAVE[i + 1]).sqrt()
        });
        let size = self.window.len();
        self.first_bin = 0;
        self.bin_band.clear();
        for bin in 0..=size / 2 {
            let freq = bin as f32 * sample_rate / size as f32;
            let band = edges.partition_point(|edge| *edge <= freq);
            if bands.contains(&band) {
                if self.bin_band.is_empty() { self.first_bin = bin; }
                self.bin_band.push(band);
            }
        }
        let seconds = hop as f32 / sample_rate;
        self.attack = 1.0 - (-seconds / ATTACK_SECONDS).exp();
        self.release = 1.0 - (-seconds / RELEASE_SECONDS).exp();
        self.peak_decay = PEAK_DECAY_DB_PER_SECOND * seconds;
    }

    fn measure(&mut self, history: &[f32], position: usize, channels: usize) -> MeasuredPower {
        let size = self.window.len();
        let start = position + FFT_SIZE - size;
        let mut power = MeasuredPower {
            mix: [0.0; BAND_BINS],
            stereo: [[0.0; BAND_BINS]; 4],
        };
        let channel_calibration = self.calibration * channels as f32;
        for channel in (0..channels).step_by(2) {
            for index in 0..size {
                let frame = ((start + index) % FFT_SIZE) * channels;
                self.re[index] = history[frame + channel] * self.window[index];
                self.im[index] = if channel + 1 < channels {
                    history[frame + channel + 1] * self.window[index]
                } else {
                    0.0
                };
            }
            transform(&mut self.re, &mut self.im, &self.twiddles);
            for (offset, &band) in self.bin_band.iter().enumerate() {
                let bin = self.first_bin + offset;
                let mirror = (size - bin) % size;
                let sum = self.re[bin] * self.re[bin] + self.im[bin] * self.im[bin]
                    + self.re[mirror] * self.re[mirror] + self.im[mirror] * self.im[mirror];
                let weight = if bin == 0 || bin == size / 2 { 0.25 } else { 0.5 };
                power.mix[band] += sum * weight * self.calibration;
                if channel == 0 && channels > 1 {
                    // Recover the two real transforms from the packed FFT.
                    let left_re = (self.re[bin] + self.re[mirror]) * 0.5;
                    let left_im = (self.im[bin] - self.im[mirror]) * 0.5;
                    let right_re = (self.im[bin] + self.im[mirror]) * 0.5;
                    let right_im = (self.re[mirror] - self.re[bin]) * 0.5;
                    // M=(L+R)/2 and S=(L-R)/2: M power + S power is
                    // exactly the mean channel power, not a +3 dB sum.
                    let components = [
                        (left_re, left_im),
                        (right_re, right_im),
                        ((left_re + right_re) * 0.5, (left_im + right_im) * 0.5),
                        ((left_re - right_re) * 0.5, (left_im - right_im) * 0.5),
                    ];
                    let calibration = 2.0 * weight * channel_calibration;
                    for (projection, (re, im)) in components.into_iter().enumerate() {
                        power.stereo[projection][band] += (re * re + im * im) * calibration;
                    }
                }
            }
        }
        if channels == 1 {
            // Mono's L, R and M are the identical measurement, not separately
            // rounded Hermitian reconstructions. Side remains exactly zero.
            power.stereo[0] = power.mix;
            power.stereo[1] = power.mix;
            power.stereo[2] = power.mix;
        }
        power
    }
}

pub struct Analyzer {
    sample_rate: f32,
    channels: usize,
    /// Interleaved original channels, never an amplitude-averaged downmix.
    history: Vec<f32>,
    position: usize,
    since_short: usize,
    since_low: usize,
    short: Resolution,
    low: Resolution,
    energy: [f32; BAND_BINS],
    bands: [f32; BAND_BINS],
    peaks: [f32; BAND_BINS],
    stereo_energy: [[f32; BAND_BINS]; 4],
    stereo_bands: [[f32; BAND_BINS]; 4],
    /// Rolling first-pair sums L, R, L², R², LR over the same 8192 recent
    /// samples. f64 keeps subtraction stable when old samples leave the ring.
    correlation_sums: [f64; 5],
    correlation_frames: usize,
    correlation: Option<f32>,
    frames: u64,
}

impl Analyzer {
    #[allow(dead_code)]
    pub fn new(sample_rate: f32) -> Self {
        Self::with_channels(sample_rate, 1)
    }

    pub fn with_channels(sample_rate: f32, channels: usize) -> Self {
        let sample_rate = if sample_rate.is_finite() && sample_rate > 0.0 {
            sample_rate
        } else {
            48_000.0
        };
        let channels = channels.max(1);
        Self {
            sample_rate,
            channels,
            history: vec![0.0; FFT_SIZE * channels],
            position: 0,
            since_short: 0,
            since_low: 0,
            short: Resolution::new(
                SHORT_SIZE, SHORT_HOP, sample_rate, channels, FIRST_SHORT_BAND..BAND_BINS,
            ),
            low: Resolution::new(
                FFT_SIZE, LOW_HOP, sample_rate, channels, 0..FIRST_SHORT_BAND,
            ),
            energy: [0.0; BAND_BINS],
            bands: [FLOOR_DB; BAND_BINS],
            peaks: [FLOOR_DB; BAND_BINS],
            stereo_energy: [[0.0; BAND_BINS]; 4],
            stereo_bands: [[FLOOR_DB; BAND_BINS]; 4],
            correlation_sums: [0.0; 5],
            correlation_frames: 0,
            correlation: None,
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
        if sample_rate.is_finite() && sample_rate > 0.0 && sample_rate != self.sample_rate {
            self.sample_rate = sample_rate;
            self.short.retune(SHORT_HOP, sample_rate, FIRST_SHORT_BAND..BAND_BINS);
            self.low.retune(LOW_HOP, sample_rate, 0..FIRST_SHORT_BAND);
            self.reset();
        }
    }

    /// Discard the previous measurement when switching between input and output.
    pub fn reset(&mut self) {
        self.history.fill(0.0);
        self.position = 0;
        self.since_short = 0;
        self.since_low = 0;
        self.energy = [0.0; BAND_BINS];
        self.bands = [FLOOR_DB; BAND_BINS];
        self.peaks = [FLOOR_DB; BAND_BINS];
        self.stereo_energy = [[0.0; BAND_BINS]; 4];
        self.stereo_bands = [[FLOOR_DB; BAND_BINS]; 4];
        self.correlation_sums = [0.0; 5];
        self.correlation_frames = 0;
        self.correlation = None;
        self.frames = 0;
    }

    /// Accept complete interleaved frames in the constructor's channel format.
    /// The zero-initialized history lets the short analyzer respond immediately
    /// at startup, without waiting for the entire bass window to fill.
    pub fn push(&mut self, interleaved: &[f32]) -> bool {
        debug_assert_eq!(interleaved.len() % self.channels, 0);
        let mut completed = false;
        for frame in interleaved.chunks_exact(self.channels) {
            let start = self.position * self.channels;
            let old_left = self.history[start] as f64;
            let old_right = self.history[start + usize::from(self.channels > 1)] as f64;
            for (slot, &sample) in self.history[start..start + self.channels].iter_mut().zip(frame) {
                *slot = if sample.is_finite() { sample } else { 0.0 };
            }
            let left = self.history[start] as f64;
            let right = self.history[start + usize::from(self.channels > 1)] as f64;
            let old = [old_left, old_right, old_left * old_left, old_right * old_right, old_left * old_right];
            let new = [left, right, left * left, right * right, left * right];
            for index in 0..5 {
                self.correlation_sums[index] += new[index] - old[index];
            }
            self.correlation_frames = (self.correlation_frames + 1).min(FFT_SIZE);
            self.position = (self.position + 1) % FFT_SIZE;
            self.since_short += 1;
            self.since_low += 1;
            if self.since_short == SHORT_HOP {
                let power = self.short.measure(&self.history, self.position, self.channels);
                self.update(
                    &power, FIRST_SHORT_BAND..BAND_BINS,
                    self.short.attack, self.short.release, self.short.peak_decay,
                );
                self.update_correlation();
                self.since_short = 0;
                self.frames += 1;
                completed = true;
            }
            if self.since_low == LOW_HOP {
                let power = self.low.measure(&self.history, self.position, self.channels);
                self.update(
                    &power, 0..FIRST_SHORT_BAND,
                    self.low.attack, self.low.release, self.low.peak_decay,
                );
                self.since_low = 0;
            }
        }
        completed
    }

    fn update(
        &mut self,
        power: &MeasuredPower,
        bands: std::ops::Range<usize>,
        attack: f32,
        release: f32,
        peak_decay: f32,
    ) {
        for band in bands {
            let target = power.mix[band].min(1.0);
            let rate = if target > self.energy[band] { attack } else { release };
            // A common coefficient for the stereo matrix preserves
            // M²+S²=(L²+R²)/2 through transients as well as steady tones.
            let pair_target = (power.stereo[0][band] + power.stereo[1][band]) * 0.5;
            let pair_current = (self.stereo_energy[0][band] + self.stereo_energy[1][band]) * 0.5;
            let pair_rate = if self.channels <= 2 {
                rate
            } else if pair_target > pair_current {
                attack
            } else {
                release
            };
            Self::smooth(&mut self.energy[band], &mut self.bands[band], target, rate);
            for projection in 0..4 {
                Self::smooth(
                    &mut self.stereo_energy[projection][band],
                    &mut self.stereo_bands[projection][band],
                    power.stereo[projection][band].min(1.0),
                    pair_rate,
                );
            }
            self.peaks[band] = (self.peaks[band] - peak_decay).max(self.bands[band]);
        }
    }

    fn smooth(current: &mut f32, level: &mut f32, target: f32, rate: f32) {
        let energy = *current + (target - *current) * rate;
        // Average power before taking its logarithm; stop exactly at the
        // measurement floor instead of leaving an asymptotic animation.
        if energy <= FLOOR_POWER {
            *current = 0.0;
            *level = FLOOR_DB;
        } else {
            *current = energy;
            *level = (10.0 * energy.log10()).clamp(FLOOR_DB, 0.0);
        }
    }

    fn update_correlation(&mut self) {
        let count = self.correlation_frames as f64;
        let [left, right, left_squared, right_squared, product] = self.correlation_sums;
        let left_variance = (left_squared - left * left / count).max(0.0);
        let right_variance = (right_squared - right * right / count).max(0.0);
        let floor = FLOOR_POWER as f64 * count;
        self.correlation = if left_variance <= floor || right_variance <= floor {
            None
        } else {
            let covariance = product - left * right / count;
            Some((covariance / (left_variance * right_variance).sqrt()).clamp(-1.0, 1.0) as f32)
        };
    }

    pub fn left(&self) -> &[f32; BAND_BINS] {
        &self.stereo_bands[0]
    }

    pub fn right(&self) -> &[f32; BAND_BINS] {
        &self.stereo_bands[1]
    }

    pub fn mid(&self) -> &[f32; BAND_BINS] {
        &self.stereo_bands[2]
    }

    pub fn side(&self) -> &[f32; BAND_BINS] {
        &self.stereo_bands[3]
    }

    /// Pearson correlation of the recent actual first-pair samples, with DC
    /// removed. No value is reported when either channel is below the floor.
    pub fn correlation(&self) -> Option<f32> {
        self.correlation
    }

    pub fn bands(&self) -> &[f32; BAND_BINS] {
        &self.bands
    }

    pub fn peaks(&self) -> &[f32; BAND_BINS] {
        &self.peaks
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
                amplitude * (std::f32::consts::TAU * freq * index as f32 / analyzer.sample_rate()).sin()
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
        // Independent 1024-sample upper-band hops continue throughout the bass
        // window: roughly 43 analyses per second at 44.1 kHz.
        let mut analyzer = Analyzer::new(44_100.0);
        feed(&mut analyzer, 1_000.0, 0.5, 44_100);
        assert!(
            analyzer.frames() >= 40,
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
    fn bass_mid_and_treble_are_located_and_calibrated_at_device_rates() {
        for rate in [44_100.0, 48_000.0] {
            for frequency in [63.0, 1_000.0, 8_000.0] {
                let mut analyzer = Analyzer::new(rate);
                feed(&mut analyzer, frequency, 0.5, FFT_SIZE * 3);
                let (index, level) = loudest(&analyzer);
                assert_eq!(band_freq(index), frequency, "{rate} Hz: wrong band");
                assert!((level + 9.0309).abs() < 0.5, "{frequency} Hz at {rate}: {level}");
            }
        }
    }

    #[test]
    fn stereo_power_is_phase_independent_and_averaged_not_summed() {
        for rate in [44_100.0, 48_000.0] {
            for frequency in [63.0, 1_000.0, 8_000.0] {
                let mut mono = Analyzer::new(rate);
                let mut in_phase = Analyzer::with_channels(rate, 2);
                let mut anti_phase = Analyzer::with_channels(rate, 2);
                let mut one_side = Analyzer::with_channels(rate, 2);
                for index in 0..FFT_SIZE * 3 {
                    let sample = 0.5 * (std::f32::consts::TAU * frequency * index as f32 / rate).sin();
                    mono.push(&[sample]);
                    in_phase.push(&[sample, sample]);
                    anti_phase.push(&[sample, -sample]);
                    one_side.push(&[sample, 0.0]);
                }
                let (band, level) = loudest(&mono);
                assert_eq!(band_freq(band), frequency);
                for analyzer in [&in_phase, &anti_phase] {
                    assert_eq!(loudest(analyzer).0, band);
                    assert!((analyzer.bands()[band] - level).abs() < 0.02);
                }
                assert!((one_side.bands()[band] - level + 3.0103).abs() < 0.02);
            }
        }
    }

    #[test]
    fn independent_channel_frequencies_and_an_unpaired_channel_keep_their_power() {
        let mut analyzer = Analyzer::with_channels(48_000.0, 3);
        for index in 0..FFT_SIZE * 3 {
            let phase = std::f32::consts::TAU * index as f32 / 48_000.0;
            analyzer.push(&[
                0.5 * (1_000.0 * phase).sin(),
                0.5 * (8_000.0 * phase).sin(),
                0.5 * (63.0 * phase).sin(),
            ]);
        }
        let expected = 10.0 * (0.125f32 / 3.0).log10();
        for band in [5, 17, 26] {
            assert!((analyzer.bands()[band] - expected).abs() < 0.5);
        }
    }

    #[test]
    fn short_bursts_rise_in_their_own_bands_without_the_bass_window_delay() {
        for rate in [44_100.0, 48_000.0] {
            for (frequency, duration, maximum_delay) in [
                (63.0, 0.160, 0.170),
                (1_000.0, 0.040, 0.060),
                (8_000.0, 0.040, 0.060),
            ] {
                let hop = if frequency < 500.0 { LOW_HOP } else { SHORT_HOP };
                let target_band = ISO_THIRD_OCTAVE.iter().position(|centre| *centre == frequency).unwrap();
                for offset in [0, hop / 2, hop - 1] {
                    let mut analyzer = Analyzer::new(rate);
                    analyzer.push(&vec![0.0; FFT_SIZE + offset]);
                    let mut first_half_power = None;
                    for index in 0..(rate * (duration + 0.020)) as usize {
                        let sample = if index < (rate * duration) as usize {
                            0.5 * (std::f32::consts::TAU * frequency * index as f32 / rate).sin()
                        } else {
                            0.0
                        };
                        if analyzer.push(&[sample]) {
                            let level = analyzer.bands()[target_band];
                            if level >= -12.0412 && first_half_power.is_none() {
                                assert_eq!(loudest(&analyzer).0, target_band);
                                first_half_power = Some((index + 1) as f32 / rate);
                            }
                        }
                    }
                    let delay = first_half_power.expect("the burst never reached half power");
                    assert!(
                        delay <= maximum_delay,
                        "{frequency} Hz at {rate}, hop offset {offset}: {delay}s",
                    );
                }
            }
        }
    }

    #[test]
    fn silence_decays_monotonically_to_an_exact_rest_including_peaks() {
        let mut analyzer = Analyzer::with_channels(44_100.0, 2);
        for index in 0..FFT_SIZE * 3 {
            let sample = 0.5 * (std::f32::consts::TAU * 1_000.0 * index as f32 / 44_100.0).sin();
            analyzer.push(&[sample, -sample]);
        }
        // The last physical sound must first leave both measurement windows.
        analyzer.push(&[0.0; FFT_SIZE * 2]);
        let mut previous = *analyzer.bands();
        let mut previous_peaks = *analyzer.peaks();
        let mut previous_stereo = analyzer.stereo_bands;
        for _ in 0..180 {
            analyzer.push(&[0.0; SHORT_HOP * 2]);
            for band in 0..BAND_BINS {
                assert!(analyzer.bands()[band] <= previous[band]);
                assert!(analyzer.peaks()[band] <= previous_peaks[band]);
                for projection in 0..4 {
                    assert!(analyzer.stereo_bands[projection][band] <= previous_stereo[projection][band]);
                }
            }
            previous = *analyzer.bands();
            previous_peaks = *analyzer.peaks();
            previous_stereo = analyzer.stereo_bands;
        }
        assert_eq!(analyzer.bands(), &[FLOOR_DB; BAND_BINS]);
        assert_eq!(analyzer.peaks(), &[FLOOR_DB; BAND_BINS]);
        analyzer.push(&[0.0; FFT_SIZE * 2]);
        assert_eq!(analyzer.bands(), &[FLOOR_DB; BAND_BINS]);
        assert_eq!(analyzer.peaks(), &[FLOOR_DB; BAND_BINS]);
        for projection in [analyzer.left(), analyzer.right(), analyzer.mid(), analyzer.side()] {
            assert_eq!(projection, &[FLOOR_DB; BAND_BINS]);
        }
        assert_eq!(analyzer.correlation(), None);
    }

    #[test]
    fn power_release_uses_elapsed_seconds_at_each_rate_and_resolution() {
        for rate in [44_100.0, 48_000.0] {
            for (frequency, band, hop) in [(63.0, 5, LOW_HOP), (1_000.0, 17, SHORT_HOP)] {
                let mut analyzer = Analyzer::new(rate);
                feed(&mut analyzer, frequency, 0.5, FFT_SIZE * 3);
                analyzer.push(&[0.0; FFT_SIZE]);
                let before = analyzer.bands()[band];
                let hops = (0.150 * rate / hop as f32).round() as usize;
                analyzer.push(&vec![0.0; hops * hop]);
                let elapsed = (hops * hop) as f32 / rate;
                let expected_drop = 10.0 * std::f32::consts::LOG10_E * elapsed / RELEASE_SECONDS;
                let actual_drop = before - analyzer.bands()[band];
                assert!((actual_drop - expected_drop).abs() < 0.02);
                let measured_tau = 10.0 * std::f32::consts::LOG10_E * elapsed / actual_drop;
                assert!((measured_tau - 0.150).abs() < 0.001);
            }
            for resolution in [
                Resolution::new(SHORT_SIZE, SHORT_HOP, rate, 1, FIRST_SHORT_BAND..BAND_BINS),
                Resolution::new(FFT_SIZE, LOW_HOP, rate, 1, 0..FIRST_SHORT_BAND),
            ] {
                let hop = if resolution.window.len() == SHORT_SIZE { SHORT_HOP } else { LOW_HOP };
                let measured_attack = -(hop as f32 / rate) / (1.0 - resolution.attack).ln();
                assert!((measured_attack - 0.008).abs() < 0.000_01);
            }
        }
    }

    #[test]
    fn stereo_projections_are_calibrated_and_phase_correct_at_both_rates() {
        for rate in [44_100.0, 48_000.0] {
            for (frequency, band) in [(63.0, 5), (1_000.0, 17), (8_000.0, 26)] {
                for polarity in [1.0, -1.0] {
                    let mut analyzer = Analyzer::with_channels(rate, 2);
                    for index in 0..FFT_SIZE * 3 {
                        let sample = 0.5 * (std::f32::consts::TAU * frequency * index as f32 / rate).sin();
                        analyzer.push(&[sample, sample * polarity]);
                    }
                    for projection in [analyzer.left(), analyzer.right()] {
                        assert!((projection[band] + 9.0309).abs() < 0.5);
                    }
                    let (active, null) = if polarity > 0.0 {
                        (analyzer.mid(), analyzer.side())
                    } else {
                        (analyzer.side(), analyzer.mid())
                    };
                    assert!((active[band] + 9.0309).abs() < 0.5);
                    assert!(null.iter().all(|level| *level == FLOOR_DB));
                    assert!((analyzer.correlation().unwrap() - polarity).abs() < 0.000_01);
                }
            }
        }
    }

    #[test]
    fn stereo_full_scale_tones_keep_the_rms_calibration_in_every_projection() {
        for rate in [44_100.0, 48_000.0] {
            let mut analyzer = Analyzer::with_channels(rate, 2);
            for index in 0..FFT_SIZE * 3 {
                let phase = std::f32::consts::TAU * index as f32 / rate;
                analyzer.push(&[(1_000.0 * phase).sin(), (8_000.0 * phase).sin()]);
            }
            assert!((analyzer.left()[17] + 3.0103).abs() < 0.5);
            assert!((analyzer.right()[26] + 3.0103).abs() < 0.5);
            for band in [17, 26] {
                assert!((analyzer.bands()[band] + 6.0206).abs() < 0.5);
                assert!((analyzer.mid()[band] + 9.0309).abs() < 0.5);
                assert!((analyzer.side()[band] + 9.0309).abs() < 0.5);
            }
        }
    }

    #[test]
    fn mono_projects_to_both_channels_and_mid_but_never_side() {
        for rate in [44_100.0, 48_000.0] {
            let mut analyzer = Analyzer::new(rate);
            feed(&mut analyzer, 1_000.0, 0.5, FFT_SIZE * 3);
            assert_eq!(analyzer.left(), analyzer.bands());
            assert_eq!(analyzer.right(), analyzer.bands());
            assert_eq!(analyzer.mid(), analyzer.bands());
            assert_eq!(analyzer.side(), &[FLOOR_DB; BAND_BINS]);
            assert_eq!(analyzer.correlation(), Some(1.0));
        }
    }

    #[test]
    fn separate_channel_tones_have_near_zero_correlation_and_conserve_mid_side_power() {
        for rate in [44_100.0, 48_000.0] {
            let mut analyzer = Analyzer::with_channels(rate, 2);
            for index in 0..FFT_SIZE * 3 {
                let phase = std::f32::consts::TAU * index as f32 / rate;
                if analyzer.push(&[
                    0.5 * (1_000.0 * phase).sin(),
                    0.5 * (8_000.0 * phase).sin(),
                ]) {
                    for band in 0..BAND_BINS {
                        let power = |level: f32| 10.0f32.powf(level / 10.0);
                        let pair = (power(analyzer.left()[band]) + power(analyzer.right()[band])) * 0.5;
                        let mid_side = power(analyzer.mid()[band]) + power(analyzer.side()[band]);
                        assert!((mid_side - pair).abs() < 0.000_002);
                        assert!((power(analyzer.bands()[band]) - pair).abs() < 0.000_002);
                    }
                }
            }
            assert!((analyzer.left()[17] + 9.0309).abs() < 0.5);
            assert!((analyzer.right()[26] + 9.0309).abs() < 0.5);
            assert!(analyzer.left()[26] < -60.0);
            assert!(analyzer.right()[17] < -60.0);
            for band in [17, 26] {
                assert!((analyzer.mid()[band] + 15.0515).abs() < 0.5);
                assert!((analyzer.side()[band] + 15.0515).abs() < 0.5);
            }
            assert!(analyzer.correlation().unwrap().abs() < 0.01);
        }
    }

    #[test]
    fn correlation_is_absent_for_silence_and_a_near_silent_channel() {
        let mut analyzer = Analyzer::with_channels(48_000.0, 2);
        assert_eq!(analyzer.correlation(), None);
        analyzer.push(&[0.0; FFT_SIZE * 2]);
        assert_eq!(analyzer.correlation(), None);
        for index in 0..FFT_SIZE * 2 {
            let sample = 0.5 * (std::f32::consts::TAU * 1_000.0 * index as f32 / 48_000.0).sin();
            analyzer.push(&[sample, sample * 0.000_001]);
        }
        assert_eq!(analyzer.correlation(), None);
        analyzer.push(&[0.0; FFT_SIZE * 2]);
        assert_eq!(analyzer.correlation(), None);
    }

    #[test]
    fn multichannel_mix_includes_all_channels_but_stereo_is_the_first_pair() {
        let mut analyzer = Analyzer::with_channels(48_000.0, 3);
        for index in 0..FFT_SIZE * 3 {
            let sample = 0.5 * (std::f32::consts::TAU * 1_000.0 * index as f32 / 48_000.0).sin();
            analyzer.push(&[0.0, 0.0, sample]);
        }
        assert!((analyzer.bands()[17] + 13.8021).abs() < 0.5);
        for projection in [analyzer.left(), analyzer.right(), analyzer.mid(), analyzer.side()] {
            assert_eq!(projection, &[FLOOR_DB; BAND_BINS]);
        }
        assert_eq!(analyzer.correlation(), None);
    }

    #[test]
    fn changing_sample_rate_preserves_the_channel_format_and_resets_history() {
        let mut analyzer = Analyzer::with_channels(48_000.0, 2);
        analyzer.push(&[0.5; SHORT_SIZE * 2]);
        analyzer.set_sample_rate(44_100.0);
        assert_eq!(analyzer.channels, 2);
        assert_eq!(analyzer.sample_rate(), 44_100.0);
        assert_eq!(analyzer.bands(), &[FLOOR_DB; BAND_BINS]);
        analyzer.push(&[0.0; FFT_SIZE * 2]);
        assert_eq!(analyzer.bands(), &[FLOOR_DB; BAND_BINS]);
    }

    #[test]
    fn a_transform_round_trips_a_known_bin() {
        let mut re = vec![0.0f32; 8];
        let mut im = vec![0.0f32; 8];
        for (index, value) in re.iter_mut().enumerate() {
            *value = (std::f32::consts::TAU * index as f32 / 8.0).cos();
        }
        transform(&mut re, &mut im, &fft_twiddles(8));
        assert!((re[1] - 4.0).abs() < 1e-4, "bin 1 real {}", re[1]);

        assert!((re[7] - 4.0).abs() < 1e-4, "bin 7 real {}", re[7]);
        assert!(im.iter().all(|part| part.abs() < 1e-4));
    }
}