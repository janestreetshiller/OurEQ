

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Biquad {
    b0: f64,
    b1: f64,
    b2: f64,
    a1: f64,
    a2: f64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct BiquadState {
    z1: f64,
    z2: f64,
}

impl BiquadState {
    #[allow(dead_code)]
    pub fn reset(&mut self) {
        self.z1 = 0.0;
        self.z2 = 0.0;
    }
}

fn clamp_gain(gain_db: f32) -> f64 {
    let gain = f64::from(gain_db);
    if gain.is_finite() {
        gain
    } else {
        0.0
    }
}

fn geometry(freq: f32, sample_rate: f32) -> Option<(f64, f64, f64)> {
    let rate = f64::from(sample_rate);
    let freq = f64::from(freq);
    if !(rate > 0.0) || !(freq > 1.0) || freq >= rate * 0.5 {
        return None;
    }
    let w0 = std::f64::consts::TAU * freq / rate;
    Some((w0, w0.cos(), w0.sin()))
}

fn normalized(b: [f64; 3], a: [f64; 3]) -> Biquad {
    let a0 = a[0];
    if !a0.is_finite() || a0.abs() < f64::EPSILON {
        return Biquad::IDENTITY;
    }
    let value = Biquad {
        b0: b[0] / a0,
        b1: b[1] / a0,
        b2: b[2] / a0,
        a1: a[1] / a0,
        a2: a[2] / a0,
    };
    let finite = [value.b0, value.b1, value.b2, value.a1, value.a2]
        .iter()
        .all(|coefficient| coefficient.is_finite());
    if finite { value } else { Biquad::IDENTITY }
}

impl Biquad {
    pub const IDENTITY: Self = Self {
        b0: 1.0,
        b1: 0.0,
        b2: 0.0,
        a1: 0.0,
        a2: 0.0,
    };

    #[allow(dead_code)]
    pub fn is_identity(&self) -> bool {
        self.b0 == 1.0 && self.b1 == self.a1 && self.b2 == self.a2
    }

    pub fn peaking(sample_rate: f32, freq: f32, gain_db: f32, q: f32) -> Self {
        let Some((_, cos_w0, sin_w0)) = geometry(freq, sample_rate) else {
            return Self::IDENTITY;
        };
        if gain_db == 0.0 {
            return Self::IDENTITY;
        }
        let q = f64::from(q).clamp(0.05, 24.0);
        let alpha = sin_w0 / (2.0 * q);
        let a = 10f64.powf(clamp_gain(gain_db) / 40.0);
        normalized(
            [1.0 + alpha * a, -2.0 * cos_w0, 1.0 - alpha * a],
            [1.0 + alpha / a, -2.0 * cos_w0, 1.0 - alpha / a],
        )
    }

    pub fn low_shelf(sample_rate: f32, freq: f32, gain_db: f32, q: f32) -> Self {
        let Some((_, cos_w0, sin_w0)) = geometry(freq, sample_rate) else {
            return Self::IDENTITY;
        };
        if gain_db == 0.0 {
            return Self::IDENTITY;
        }
        let slope = f64::from(q).clamp(0.05, 24.0);
        let a = 10f64.powf(clamp_gain(gain_db) / 40.0);
        let alpha = sin_w0 / 2.0 * ((a + 1.0 / a) * (1.0 / slope - 1.0) + 2.0).max(0.0).sqrt();
        let two_sqrt_a_alpha = 2.0 * a.sqrt() * alpha;
        normalized(
            [
                a * ((a + 1.0) - (a - 1.0) * cos_w0 + two_sqrt_a_alpha),
                2.0 * a * ((a - 1.0) - (a + 1.0) * cos_w0),
                a * ((a + 1.0) - (a - 1.0) * cos_w0 - two_sqrt_a_alpha),
            ],
            [
                (a + 1.0) + (a - 1.0) * cos_w0 + two_sqrt_a_alpha,
                -2.0 * ((a - 1.0) + (a + 1.0) * cos_w0),
                (a + 1.0) + (a - 1.0) * cos_w0 - two_sqrt_a_alpha,
            ],
        )
    }

    pub fn high_shelf(sample_rate: f32, freq: f32, gain_db: f32, q: f32) -> Self {
        let Some((_, cos_w0, sin_w0)) = geometry(freq, sample_rate) else {
            return Self::IDENTITY;
        };
        if gain_db == 0.0 {
            return Self::IDENTITY;
        }
        let slope = f64::from(q).clamp(0.05, 24.0);
        let a = 10f64.powf(clamp_gain(gain_db) / 40.0);
        let alpha = sin_w0 / 2.0 * ((a + 1.0 / a) * (1.0 / slope - 1.0) + 2.0).max(0.0).sqrt();
        let two_sqrt_a_alpha = 2.0 * a.sqrt() * alpha;
        normalized(
            [
                a * ((a + 1.0) + (a - 1.0) * cos_w0 + two_sqrt_a_alpha),
                -2.0 * a * ((a - 1.0) + (a + 1.0) * cos_w0),
                a * ((a + 1.0) + (a - 1.0) * cos_w0 - two_sqrt_a_alpha),
            ],
            [
                (a + 1.0) - (a - 1.0) * cos_w0 + two_sqrt_a_alpha,
                2.0 * ((a - 1.0) - (a + 1.0) * cos_w0),
                (a + 1.0) - (a - 1.0) * cos_w0 - two_sqrt_a_alpha,
            ],
        )
    }

    pub fn low_pass(sample_rate: f32, freq: f32, q: f32) -> Self {
        let Some((_, cos_w0, sin_w0)) = geometry(freq, sample_rate) else {
            return Self::IDENTITY;
        };
        let q = f64::from(q).clamp(0.05, 24.0);
        let alpha = sin_w0 / (2.0 * q);
        normalized(
            [(1.0 - cos_w0) / 2.0, 1.0 - cos_w0, (1.0 - cos_w0) / 2.0],
            [1.0 + alpha, -2.0 * cos_w0, 1.0 - alpha],
        )
    }

    pub fn high_pass(sample_rate: f32, freq: f32, q: f32) -> Self {
        let Some((_, cos_w0, sin_w0)) = geometry(freq, sample_rate) else {
            return Self::IDENTITY;
        };
        let q = f64::from(q).clamp(0.05, 24.0);
        let alpha = sin_w0 / (2.0 * q);
        normalized(
            [(1.0 + cos_w0) / 2.0, -(1.0 + cos_w0), (1.0 + cos_w0) / 2.0],
            [1.0 + alpha, -2.0 * cos_w0, 1.0 - alpha],
        )
    }

    pub fn magnitude_db(&self, freq: f32, sample_rate: f32) -> f32 {
        let Some((w0, _, _)) = geometry(freq, sample_rate) else {
            return 0.0;
        };
        let (b0, b1, b2) = (self.b0, self.b1, self.b2);
        let (a1, a2) = (self.a1, self.a2);
        let cos1 = w0.cos();
        let cos2 = (2.0 * w0).cos();
        let sin1 = w0.sin();
        let sin2 = (2.0 * w0).sin();
        let numerator = (b0 + b1 * cos1 + b2 * cos2).powi(2) + (b1 * sin1 + b2 * sin2).powi(2);
        let denominator = (1.0 + a1 * cos1 + a2 * cos2).powi(2) + (a1 * sin1 + a2 * sin2).powi(2);
        if !(numerator > 0.0) || !(denominator > 0.0) {
            return 0.0;
        }
        (10.0 * (numerator / denominator).log10()) as f32
    }

    pub fn unity_with_poles(self) -> Self {
        Self { b0: 1.0, b1: self.a1, b2: self.a2, ..self }
    }

    pub fn interpolate(self, target: Self, progress: f64) -> Self {
        Self {
            b0: (target.b0 - self.b0).mul_add(progress, self.b0),
            b1: (target.b1 - self.b1).mul_add(progress, self.b1),
            b2: (target.b2 - self.b2).mul_add(progress, self.b2),
            a1: (target.a1 - self.a1).mul_add(progress, self.a1),
            a2: (target.a2 - self.a2).mul_add(progress, self.a2),
        }
    }

    #[inline]
    pub fn process(&self, state: &mut BiquadState, input: f64) -> f64 {
        let output = self.b0.mul_add(input, state.z1);
        state.z1 = self.b1.mul_add(input, state.z2) - self.a1 * output;
        state.z2 = self.b2 * input - self.a2 * output;
        if output.is_finite() { output } else { 0.0 }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RATE: f32 = 48_000.0;

    fn measured_db(coefficients: Biquad, freq: f32) -> f32 {
        let frames = (RATE / freq * 32.0) as usize;
        let mut state = BiquadState::default();
        let mut peak: f64 = 0.0;
        for index in 0..frames {
            let phase = std::f32::consts::TAU * freq * index as f32 / RATE;
            let output = coefficients.process(&mut state, f64::from(phase.sin()));
            if index > frames / 2 {
                peak = peak.max(output.abs());
            }
        }
        (20.0 * peak.log10()) as f32
    }

    #[test]
    fn peaking_band_hits_its_gain_at_its_centre() {
        let band = Biquad::peaking(RATE, 1_000.0, 9.0, 1.4);
        assert!((band.magnitude_db(1_000.0, RATE) - 9.0).abs() < 0.1);
        let rendered = measured_db(band, 1_000.0);
        assert!((rendered - 9.0).abs() < 0.4, "rendered {rendered} dB");
    }

    #[test]
    fn peaking_band_leaves_far_frequencies_alone() {
        let band = Biquad::peaking(RATE, 1_000.0, -12.0, 1.4);
        assert!(band.magnitude_db(20.0, RATE).abs() < 0.4);
        assert!(band.magnitude_db(18_000.0, RATE).abs() < 0.4);
    }

    #[test]
    fn shelves_move_one_end_only() {
        let low = Biquad::low_shelf(RATE, 120.0, 6.0, 0.7);
        assert!((low.magnitude_db(30.0, RATE) - 6.0).abs() < 0.6);
        assert!(low.magnitude_db(8_000.0, RATE).abs() < 0.5);
        let high = Biquad::high_shelf(RATE, 8_000.0, -6.0, 0.7);
        assert!((high.magnitude_db(18_000.0, RATE) + 6.0).abs() < 0.6);
        assert!(high.magnitude_db(100.0, RATE).abs() < 0.5);
    }

    #[test]
    fn flat_gain_is_the_identity_section() {
        assert!(Biquad::peaking(RATE, 1_000.0, 0.0, 1.4).is_identity());
        assert!(Biquad::low_shelf(RATE, 120.0, 0.0, 0.7).is_identity());
    }

    #[test]
    fn frequencies_outside_the_band_stay_finite() {
        for freq in [0.0, -100.0, 24_000.0, 96_000.0, f32::NAN] {
            let band = Biquad::peaking(RATE, freq, 6.0, 1.0);
            assert!(band.is_identity(), "{freq} should be a flat section");
            assert_eq!(band.magnitude_db(freq, RATE), 0.0);
        }
    }

    #[test]
    fn narrow_bass_boosts_retain_the_requested_gain() {
        for rate in [44_100.0, 48_000.0, 96_000.0] {
            let section = Biquad::peaking(rate, 20.0, 18.0, 12.0);
            let mut state = BiquadState::default();
            let frames = (rate / 20.0 * 160.0) as usize;
            let mut peak = 0.0f64;
            for index in 0..frames {
                let input = 0.01 * (std::f64::consts::TAU * 20.0 * index as f64 / f64::from(rate)).sin();
                let output = section.process(&mut state, input);
                if index > frames * 3 / 4 { peak = peak.max(output.abs()); }
            }
            let gain = 20.0 * (peak / 0.01).log10();
            assert!((gain - 18.0).abs() < 0.05, "{rate} Hz: bass gain {gain}");
        }
    }

    #[test]
    fn a_section_never_emits_non_finite_samples() {
        let band = Biquad::peaking(RATE, 40.0, 18.0, 12.0);
        let mut state = BiquadState::default();
        let mut value = 1.0;
        for _ in 0..4_096 {
            value = band.process(&mut state, value);
            assert!(value.is_finite());
        }
    }
}
