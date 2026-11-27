

pub const FFT_SIZE: usize = 2048;

pub const BAND_BINS: usize = 48;

pub const FLOOR_DB: f32 = -96.0;

pub const SPAN_DB: f32 = 96.0;

const ATTACK: f32 = 0.55;
const RELEASE: f32 = 0.16;
const PEAK_DECAY_DB: f32 = 0.22;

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
    sample_rate: f32,
    window: Vec<f32>,
    buffer: Vec<f32>,
    re: Vec<f32>,
    im: Vec<f32>,
    edges: Vec<(usize, usize)>,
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
        let edges: Vec<(usize, usize)> = (0..BAND_BINS)
            .map(|band| {
                let position = band as f32 / BAND_BINS as f32;
                let next = (band + 1) as f32 / BAND_BINS as f32;
                let low = 20.0 * (1_000.0f32).powf(position);
                let high = 20.0 * (1_000.0f32).powf(next);
                (
                    bin_of(low, sample_rate),
                    bin_of(high, sample_rate).max(bin_of(low, sample_rate) + 1),
                )
            })
            .collect();
        Self {
            sample_rate,
            window,
            buffer: Vec::with_capacity(FFT_SIZE),
            re: vec![0.0; FFT_SIZE],
            im: vec![0.0; FFT_SIZE],
            edges,
            bands: [FLOOR_DB; BAND_BINS],
            peaks: [FLOOR_DB; BAND_BINS],
            frames: 0,
        }
    }

    pub fn sample_rate(&self) -> f32 {
        self.sample_rate
    }

    pub fn frames(&self) -> u64 {
        self.frames
    }

    pub fn set_sample_rate(&mut self, sample_rate: f32) {
        if sample_rate > 0.0 && sample_rate != self.sample_rate {
            *self = Self::new(sample_rate);
        }
    }

    pub fn push(&mut self, mono: &[f32]) -> bool {
        let mut completed = false;
        for &sample in mono {
            self.buffer.push(if sample.is_finite() { sample } else { 0.0 });
            if self.buffer.len() == FFT_SIZE {
                self.analyse();
                completed = true;
            }
        }
        completed
    }

    fn analyse(&mut self) {
        for index in 0..FFT_SIZE {
            self.re[index] = self.buffer[index] * self.window[index];
            self.im[index] = 0.0;
        }
        self.buffer.clear();
        let bin_count = FFT_SIZE / 2;
        transform(&mut self.re, &mut self.im);
        let scale = 4.0 / FFT_SIZE as f32;
        for (band, &(low, high)) in self.edges.iter().enumerate() {
            let high = high.min(bin_count);
            let low = low.min(high.saturating_sub(1));
            let mut power: f32 = 0.0;
            for bin in low..high {
                let re = self.re[bin];
                let im = self.im[bin];
                power = power.max(re * re + im * im);
            }
            let magnitude = power.sqrt() * scale;
            let target = if magnitude > 0.0 {
                (20.0 * magnitude.log10()).clamp(FLOOR_DB, 0.0)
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

fn bin_of(freq: f32, sample_rate: f32) -> usize {
    let bin = (freq as f64 * FFT_SIZE as f64 / sample_rate as f64).round();
    (bin.max(1.0) as usize).min(FFT_SIZE / 2 - 1)
}

pub fn band_freq(index: usize) -> f32 {
    20.0 * (1_000.0f32).powf((index as f32 + 0.5) / BAND_BINS as f32)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_sine_lands_in_the_band_around_its_frequency() {
        let mut analyzer = Analyzer::new(48_000.0);
        let sine: Vec<f32> = (0..FFT_SIZE * 10)
            .map(|index| (std::f32::consts::TAU * 1_000.0 * index as f32 / 48_000.0).sin() * 0.5)
            .collect();
        for chunk in sine.chunks(256) {
            analyzer.push(chunk);
        }
        let bands = analyzer.bands();
        let loudest = bands
            .iter()
            .enumerate()
            .max_by(|left, right| left.1.total_cmp(right.1))
            .map(|(index, _)| index)
            .unwrap();
        let centre = band_freq(loudest);
        assert!(
            (centre - 1_000.0).abs() < 260.0,
            "loudest band centred at {centre} Hz"
        );
        assert!(bands[loudest] > -12.0, "level {}", bands[loudest]);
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
        let loud: Vec<f32> = (0..FFT_SIZE * 3)
            .map(|index| (std::f32::consts::TAU * 100.0 * index as f32 / 44_100.0).sin())
            .collect();
        for chunk in loud.chunks(512) {
            analyzer.push(chunk);
        }
        assert!(analyzer.bands().iter().all(|band| *band <= 0.0));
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
