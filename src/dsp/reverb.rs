//! Parallel damped combs followed by four Schroeder allpasses per channel.
//! Delay lengths never change while rendering. Only bounded gains ramp, so
//! turning Decay cannot move a read head or pitch-shift/click the stored tail.

use super::eq::ReverbSettings;

const COMB_LENGTHS: [usize; 8] = [1116, 1188, 1277, 1356, 1422, 1491, 1557, 1617];
const DIFFUSER_LENGTHS: [usize; 4] = [556, 441, 341, 225];
const CAPACITY_RATE: f32 = 384_000.0;

struct Delay {
    samples: Box<[f64]>,
    cursor: usize,
    length: usize,
    reference_length: usize,
}

impl Delay {
    fn new(length: usize, channel: usize, sample_rate: f32) -> Self {
        // Decorrelate adjacent channels without summing them to mono. All times,
        // including stereo spread, scale from the 44.1 kHz reference tuning.
        let reference_length = length + 23 * (channel % 2);
        let scaled = |rate: f32| {
            ((reference_length as f64 * f64::from(rate) / 44_100.0).round() as usize).max(1)
        };
        Self {
            samples: vec![0.0; scaled(sample_rate.max(CAPACITY_RATE))].into_boxed_slice(),
            cursor: 0,
            length: scaled(sample_rate),
            reference_length,
        }
    }

    fn retune_rate(&mut self, sample_rate: f32) {
        // Native graph rate changes run in the audio callback too. Reserve for
        // at least 384 kHz at construction; above that ceiling the room's delay
        // times shorten rather than allocating. Feedback uses the actual length.
        self.length = ((self.reference_length as f64 * f64::from(sample_rate)
            / 44_100.0).round() as usize).clamp(1, self.samples.len());
        self.cursor = 0;
    }

    fn read(&self) -> f64 { self.samples[self.cursor] }

    fn push(&mut self, sample: f64) {
        // Subaudible tails must not leave denormals burning callback CPU.
        self.samples[self.cursor] = quiet(sample);
        self.cursor += 1;
        if self.cursor == self.length { self.cursor = 0; }
    }

    fn reset(&mut self) {
        self.samples.fill(0.0);
        self.cursor = 0;
    }
}

fn quiet(sample: f64) -> f64 {
    if sample.abs() < 1e-24 { 0.0 } else { sample }
}

struct Ramp {
    value: f64,
    target: f64,
    step: f64,
}

impl Ramp {
    fn new(value: f64) -> Self { Self { value, target: value, step: 0.0 } }

    fn set(&mut self, target: f64, frames: u32) {
        self.target = target;
        self.step = (target - self.value) / f64::from(frames);
    }

    fn advance(&mut self, remaining: u32) {
        self.value = if remaining == 0 { self.target } else { self.value + self.step };
    }
}

struct Comb {
    delay: Delay,
    lowpass: f64,
    feedback: Ramp,
}

impl Comb {
    fn feedback(&self, decay_seconds: f32, sample_rate: f32) -> f64 {
        // RT60: each traversal loses 60 dB over the requested decay time.
        // Damping is a convex lowpass and every feedback endpoint is < 1;
        // linear interpolation therefore cannot make a loop unstable.
        (-std::f64::consts::LN_10 * 3.0 * self.delay.length as f64
            / (f64::from(sample_rate) * f64::from(decay_seconds))).exp().min(0.9995)
    }

    fn process(&mut self, input: f64, damping: f64) -> f64 {
        self.lowpass = quiet(self.delay.read() * (1.0 - damping) + self.lowpass * damping);
        self.delay.push(input + self.lowpass * self.feedback.value);
        self.lowpass
    }
}

struct Channel {
    combs: [Comb; 8],
    diffusers: [Delay; 4],
    input_lowpass: f64,
}

pub(super) struct Reverb {
    channels: Vec<Channel>,
    sample_rate: f32,
    highpass: f64,
    mix: Ramp,
    damping: Ramp,
    ramp_frames: u32,
    remaining: u32,
}

impl Reverb {
    pub(super) fn new(settings: ReverbSettings, channels: usize, sample_rate: f32) -> Self {
        let channels = (0..channels).map(|channel| Channel {
            combs: std::array::from_fn(|index| {
                let mut comb = Comb {
                    delay: Delay::new(COMB_LENGTHS[index], channel, sample_rate),
                    lowpass: 0.0,
                    feedback: Ramp::new(0.0),
                };
                comb.feedback = Ramp::new(comb.feedback(settings.decay_seconds, sample_rate));
                comb
            }),
            diffusers: std::array::from_fn(|index| Delay::new(DIFFUSER_LENGTHS[index], channel, sample_rate)),
            input_lowpass: 0.0,
        }).collect();
        Self {
            channels,
            sample_rate,
            highpass: (-std::f64::consts::TAU * 150.0 / f64::from(sample_rate)).exp(),
            mix: Ramp::new(f64::from(settings.mix)),
            damping: Ramp::new(Self::damping(settings.tone, sample_rate)),
            ramp_frames: (sample_rate * 0.030).round().max(1.0) as u32,
            remaining: 0,
        }
    }

    // The owner resets signal storage after retuning, together with its EQ state.
    pub(super) fn retune_rate(&mut self, settings: ReverbSettings, sample_rate: f32) {
        self.sample_rate = sample_rate;
        self.highpass = (-std::f64::consts::TAU * 150.0 / f64::from(sample_rate)).exp();
        self.damping = Ramp::new(Self::damping(settings.tone, sample_rate));
        self.mix = Ramp::new(f64::from(settings.mix));
        self.ramp_frames = (sample_rate * 0.030).round().max(1.0) as u32;
        self.remaining = 0;
        for channel in &mut self.channels {
            for comb in &mut channel.combs {
                comb.delay.retune_rate(sample_rate);
                comb.feedback = Ramp::new(comb.feedback(settings.decay_seconds, sample_rate));
            }
            for diffuser in &mut channel.diffusers { diffuser.retune_rate(sample_rate); }
        }
    }

    fn damping(tone: f32, sample_rate: f32) -> f64 {
        let cutoff = (1_200.0 * 10f64.powf(f64::from(tone))).min(f64::from(sample_rate) * 0.45);
        (-std::f64::consts::TAU * cutoff / f64::from(sample_rate)).exp()
    }

    pub(super) fn set_settings(&mut self, settings: ReverbSettings) {
        self.mix.set(f64::from(settings.mix), self.ramp_frames);
        self.damping.set(Self::damping(settings.tone, self.sample_rate), self.ramp_frames);
        for channel in &mut self.channels {
            for comb in &mut channel.combs {
                comb.feedback.set(comb.feedback(settings.decay_seconds, self.sample_rate), self.ramp_frames);
            }
        }
        self.remaining = self.ramp_frames;
    }

    pub(super) fn advance_frame(&mut self) {
        if self.remaining == 0 { return; }
        self.remaining -= 1;
        self.mix.advance(self.remaining);
        self.damping.advance(self.remaining);
        for channel in &mut self.channels {
            for comb in &mut channel.combs { comb.feedback.advance(self.remaining); }
        }
        // Zero mix is an exact, idle dry path. Once its fade finishes, discard
        // the inaudible tail so switching back on cannot resurrect old audio.
        if self.remaining == 0 && self.mix.value == 0.0 { self.reset(); }
    }

    pub(super) fn process(&mut self, channel: usize, input: f64) -> f64 {
        if self.mix.value == 0.0 { return input; }
        let channel = &mut self.channels[channel];
        channel.input_lowpass = quiet(input * (1.0 - self.highpass) + channel.input_lowpass * self.highpass);
        let excitation = input - channel.input_lowpass;
        let mut wet = 0.0;
        for comb in &mut channel.combs { wet += comb.process(excitation, self.damping.value); }
        wet *= 0.125;
        for diffuser in &mut channel.diffusers {
            // True unity-magnitude allpass (not a feedback comb approximation).
            let output = diffuser.read() - 0.5 * wet;
            diffuser.push(wet + 0.5 * output);
            wet = output;
        }
        input + (wet - input) * self.mix.value
    }

    pub(super) fn reset(&mut self) {
        for channel in &mut self.channels {
            channel.input_lowpass = 0.0;
            for comb in &mut channel.combs {
                comb.delay.reset();
                comb.lowpass = 0.0;
            }
            for diffuser in &mut channel.diffusers { diffuser.reset(); }
        }
    }
}
