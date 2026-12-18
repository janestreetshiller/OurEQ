use super::{AudioEngine, CLIP_HOLD, Frame, MusicAttack, OutputFormat, PUBLISH,
    SIGNAL_THRESHOLD, fade_recovery, refresh_settings};
use crate::dsp::{Analysis, Analyzer, EqProcessor, EqSettings};
use crate::native_graph::MAX_CHANNELS;
use std::ffi::c_void;
use std::sync::{Arc, Mutex, atomic::{AtomicBool, AtomicU64, Ordering}};
use std::time::Instant;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Stage { Effects, Music, Master }

impl Stage {
    pub(super) fn settings(self, mut settings: EqSettings) -> EqSettings {
        if self == Self::Master {
            EqSettings {
                level_db: settings.level_db,
                limiter: settings.limiter,
                analyze: settings.analyze,
                ..EqSettings::flat()
            }
        } else {
            settings.level_db = 0.0;
            settings.limiter = false;
            settings
        }
    }
}

pub(super) struct Render {
    pub(super) serial: Arc<AtomicU64>,
    shared: Arc<Mutex<(u64, EqSettings)>>,
    revision: Arc<AtomicU64>,
    frame: Arc<Mutex<Frame>>,
    master_silent: Arc<AtomicBool>,
    processor: EqProcessor,
    analyzer: Option<Analyzer>,
    stage: Stage,
    analysis: Analysis,
    rate: u32,
    channels: usize,
    seen: u64,
    published: Instant,
    clip_until: Option<Instant>,
    signal_at: Option<Instant>,
    hold_until: Option<Instant>,
    held: f32,
    pending_reduction_db: f32,
    fade_remaining: usize,
    attack: Option<MusicAttack>,
    resume_epoch: u64,
    gate_gain: f32,
}

const CHUNK: usize = 256;

impl Render {
    pub(super) fn new(engine: &AudioEngine, format: OutputFormat, stage: Stage) -> Self {
        let music = stage == Stage::Music;
        Self {
            serial: Arc::new(AtomicU64::new(0)),
            shared: Arc::clone(&engine.shared),
            revision: Arc::clone(&engine.revision),
            frame: Arc::clone(&engine.frame),
            master_silent: Arc::clone(&engine.master_silent),
            processor: EqProcessor::new(stage.settings(engine.settings), format.channels, format.rate as f32),
            analyzer: (stage == Stage::Master).then(|| Analyzer::with_channels(format.rate as f32, format.channels)),
            stage,
            analysis: engine.settings.analyze,
            rate: format.rate,
            channels: format.channels,
            seen: 0,
            published: Instant::now(),
            clip_until: None,
            signal_at: None,
            hold_until: None,
            held: 0.0,
            pending_reduction_db: 0.0,
            fade_remaining: format.rate as usize * 3 / 1000,
            attack: music.then(|| MusicAttack::new(format.rate)),
            resume_epoch: crate::spotify_gate::resume_epoch(),
            gate_gain: 1.0,
        }
    }

    fn retune(&mut self, rate: u32) {
        self.rate = rate;
        self.processor.retune_rate(rate as f32);
        if let Some(analyzer) = &mut self.analyzer { analyzer.set_sample_rate(rate as f32); }
        self.fade_remaining = rate as usize * 3 / 1000;
        if let Some(attack) = &mut self.attack { *attack = MusicAttack::new(rate); }
    }

    fn process(&mut self, block: &mut [f32], now: Instant) {
        let muted = self.stage == Stage::Music
            && crate::spotify_gate::native_muted(self.serial.load(Ordering::Relaxed));
        self.process_with_gate(block, now, muted);
    }

    fn process_with_gate(&mut self, block: &mut [f32], now: Instant, muted: bool) {
        if let Some(attack) = &mut self.attack {
            let epoch = crate::spotify_gate::resume_epoch();
            if epoch != self.resume_epoch {
                self.resume_epoch = epoch;
                attack.resume();
            }
        }
        // Stop queued music before the effects, not after them. A paused
        // source is silent while an existing reverb tail can decay naturally.
        if self.stage == Stage::Music {
            let goal = if muted { 0.0 } else { 1.0 };
            if self.gate_gain == goal {
                if muted { block.fill(0.0); }
            } else {
                let step = if muted { -1.0 / 0.005 } else { 1.0 / 0.012 } / self.rate as f32;
                for frame in block.chunks_exact_mut(self.channels) {
                    self.gate_gain = (self.gate_gain + step).clamp(0.0, 1.0);
                    for sample in frame { *sample *= self.gate_gain; }
                }
            }
        }
        if let Some(attack) = &mut self.attack {
            attack.apply(block, self.channels);
            if muted && self.gate_gain == 0.0 { attack.arm(); }
        }
        let analysis = self.processor.settings().analyze;
        let input_active = self.stage == Stage::Master && analysis == Analysis::Pre
            && block.iter().any(|sample| sample.abs() >= SIGNAL_THRESHOLD);
        if let Some(analyzer) = &mut self.analyzer {
            if analysis != self.analysis {
                analyzer.reset();
                self.analysis = analysis;
            }
            if analysis == Analysis::Pre { analyzer.push(block); }
        }
        self.processor.process_interleaved(block);
        if self.fade_remaining != 0 {
            fade_recovery(block, self.channels, self.rate as usize * 3 / 1000, &mut self.fade_remaining);
        }
        let Some(analyzer) = &mut self.analyzer else { return; };
        if analysis == Analysis::Post { analyzer.push(block); }
        let output_peak = block.iter().fold(0.0f32, |peak, sample| peak.max(sample.abs()));
        let report = self.processor.take_report();
        self.pending_reduction_db = self.pending_reduction_db.max(report.reduction_db);
        if input_active || (analysis == Analysis::Post && output_peak >= SIGNAL_THRESHOLD) {
            self.signal_at = Some(now);
        }
        if output_peak >= 0.999 { self.clip_until = Some(now + CLIP_HOLD); }
        if output_peak >= self.held || self.hold_until.is_none_or(|until| now > until) {
            self.held = output_peak;
            self.hold_until = Some(now + CLIP_HOLD);
        }
        if now.duration_since(self.published) >= PUBLISH {
            if let Ok(mut frame) = self.frame.try_lock() {
                self.published = now;
                frame.update_spectrum(analyzer);
                frame.spectrum_at = Some(now);
                frame.signal_at = self.signal_at;
                frame.level = output_peak.min(1.2);
                frame.peak_hold = self.held.min(1.2);
                frame.clipping = self.clip_until.is_some_and(|until| now < until);
                frame.limiting = self.pending_reduction_db;
                self.pending_reduction_db = 0.0;
            }
        }

    }
}

/// The native filter serializes calls. Each non-null port points to one
/// planar float buffer of `frames` samples, valid for this cycle only.
pub(super) unsafe extern "C" fn process(data: *mut c_void, rate: u32, frames: u32,
    input: *const *const f32, output: *const *mut f32,
) {
    let render = unsafe { &mut *data.cast::<Render>() };
    let channels = render.channels;
    if rate != render.rate { render.retune(rate); }
    refresh_settings(&mut render.processor, &render.shared, &render.revision, &mut render.seen, render.stage);
    let silent_cycle = render.stage == Stage::Master && render.processor.master_is_silent();
    let input = unsafe { std::slice::from_raw_parts(input, channels) };
    let output = unsafe { std::slice::from_raw_parts(output, channels) };
    let mut scratch = [0.0; CHUNK * MAX_CHANNELS];
    let now = Instant::now();
    for start in (0..frames as usize).step_by(CHUNK) {
        let count = (frames as usize - start).min(CHUNK);
        let block = &mut scratch[..count * channels];
        for (channel, port) in input.iter().enumerate() {
            if port.is_null() {
                block[channel..].iter_mut().step_by(channels).for_each(|sample| *sample = 0.0);
            } else {
                let samples = unsafe { std::slice::from_raw_parts(port.add(start), count) };
                for (frame, &sample) in block.chunks_exact_mut(channels).zip(samples) {
                    frame[channel] = sample;
                }
            }
        }
        render.process(block, now);
        for (channel, port) in output.iter().enumerate() {
            if !port.is_null() {
                let samples = unsafe { std::slice::from_raw_parts_mut(port.add(start), count) };
                for (sample, frame) in samples.iter_mut().zip(block.chunks_exact(channels)) {
                    *sample = frame[channel];
                }
            }
        }
    }
    if render.stage == Stage::Master {
        render.master_silent.store(silent_cycle, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dsp::{BAND_BINS, Band, BandKind, DISPLAY_FLOOR_DB, ISO_THIRD_OCTAVE};
    use std::time::Duration;

    fn render(settings: EqSettings, rate: u32) -> Render {
        Render {
            serial: Arc::new(AtomicU64::new(0)),
            shared: Arc::new(Mutex::new((1, settings))),
            revision: Arc::new(AtomicU64::new(1)),
            frame: Arc::new(Mutex::new(Frame::default())),
            master_silent: Arc::new(AtomicBool::new(false)),
            processor: EqProcessor::new(settings, 2, rate as f32),
            analyzer: Some(Analyzer::with_channels(rate as f32, 2)),
            stage: Stage::Master,
            analysis: settings.analyze, rate, channels: 2, seen: 0,
            published: Instant::now(), clip_until: None, signal_at: None,
            hold_until: None, held: 0.0, fade_remaining: 0,
            pending_reduction_db: 0.0,
            attack: None, resume_epoch: 0, gate_gain: 1.0,
        }
    }

    fn feed(render: &mut Render, frequency: f32, amplitude: f32, frames: usize, offset: usize) {
        let start = render.published;
        for first in (0..frames).step_by(CHUNK) {
            let count = (frames - first).min(CHUNK);
            let mut block = [0.0; CHUNK * 2];
            for (index, frame) in block[..count * 2].chunks_exact_mut(2).enumerate() {
                let phase = std::f32::consts::TAU * frequency * (offset + first + index) as f32 / render.rate as f32;
                frame.fill(phase.sin() * amplitude);
            }
            let now = start + Duration::from_secs_f64((first + count) as f64 / render.rate as f64);
            render.process(&mut block[..count * 2], now);
        }
    }

    #[test]
    fn published_spectrum_places_sub_bass_mids_and_highs_at_their_measured_frequencies() {
        for rate in [44_100, 48_000] {
            for frequency in [20.0, 31.5, 63.0, 1_000.0, 8_000.0] {
                let mut settings = EqSettings::flat();
                settings.analyze = Analysis::Post;
                let mut render = render(settings, rate);
                feed(&mut render, frequency, 0.1, 8_192 * 6, 0);
                let frame = render.frame.lock().unwrap();
                let peak = frame.bands.iter().enumerate().max_by(|a, b| a.1.total_cmp(b.1)).unwrap().0;
                let wanted = ISO_THIRD_OCTAVE.iter().position(|value| *value == frequency).unwrap();
                assert_eq!(peak, wanted, "{frequency} Hz at {rate}");
                assert!((frame.bands[peak] + 23.0103).abs() < 3.0,
                    "{frequency} Hz at {rate}: {} dBFS", frame.bands[peak]);
            }
        }
    }

    #[test]
    fn output_spectrum_tracks_a_real_bass_boost_while_input_spectrum_does_not() {
        for rate in [44_100, 48_000] {
            let mut settings = EqSettings::flat();
            settings.analyze = Analysis::Post;
            let mut flat = render(settings, rate);
            settings.bands[0] = Band::new(BandKind::Peaking, 63.0, 6.0, 1.0);
            let mut boosted = render(settings, rate);
            settings.analyze = Analysis::Pre;
            let mut input = render(settings, rate);
            for processor in [&mut flat, &mut boosted, &mut input] {
                feed(processor, 63.0, 0.05, 8_192 * 6, 0);
            }
            let original = flat.frame.lock().unwrap().bands[5];
            let processed = boosted.frame.lock().unwrap().bands[5];
            let untouched = input.frame.lock().unwrap().bands[5];
            assert!((processed - original - 6.0).abs() < 0.7, "{rate}: boost was {} dB", processed - original);
            assert!((untouched - original).abs() < 0.1);
        }
    }

    #[test]
    fn summed_branches_share_one_master_and_linked_limiter() {
        for (level_db, expected) in [(0.0, 1.0), (-12.0, 2.4 * 10f32.powf(-12.0 / 20.0)), (-60.0, 0.0)] {
            let settings = EqSettings { level_db, ..EqSettings::flat() };
            let mut effects = EqProcessor::new(Stage::Effects.settings(settings), 2, 48_000.0);
            let mut music = EqProcessor::new(Stage::Music.settings(settings), 2, 48_000.0);
            let mut master = render(Stage::Master.settings(settings), 48_000);
            let mut left = [0.8, -0.4].repeat(256);
            let mut right = left.clone();
            effects.process_interleaved(&mut left);
            music.process_interleaved(&mut right);
            // Excluded audio bypasses both texture processors, not the master.
            for (index, sample) in left.iter_mut().enumerate() {
                *sample += right[index] + if index % 2 == 0 { 0.8 } else { -0.4 };
            }
            let now = master.published + PUBLISH;
            master.process(&mut left, now);
            for frame in left.chunks_exact(2) {
                assert!((frame[0] - expected).abs() < 1e-6);
                assert!((frame[1] + expected * 0.5).abs() < 1e-6);
            }
            let meter = master.frame.lock().unwrap();
            assert!((meter.level - expected).abs() < 1e-6);
            if level_db == 0.0 { assert!(meter.limiting > 7.0); }
        }
    }

    #[test]
    fn pausing_cuts_queued_music_without_erasing_the_reverb_tail() {
        for mix in [0.0, 1.0] {
            let mut settings = EqSettings::flat();
            settings.reverb = crate::dsp::eq::ReverbSettings {
                mix, decay_seconds: 1.0, tone: 0.5,
            };
            let settings = Stage::Music.settings(settings);
            let mut paused = render(settings, 48_000);
            let mut silent_source = render(settings, 48_000);
            for renderer in [&mut paused, &mut silent_source] {
                renderer.stage = Stage::Music;
                renderer.attack = Some(MusicAttack::new(48_000));
                feed(renderer, 1_000.0, 0.2, 32_768, 0);
                let now = renderer.published + PUBLISH;
                renderer.process_with_gate(&mut [0.0; CHUNK * 2], now, true);
                assert_eq!(renderer.gate_gain, 0.0);
            }
            let mut tail_energy = 0.0;
            for index in 0..50 {
                let now = paused.published + PUBLISH;
                let mut queued = [0.8; CHUNK * 2];
                let mut quiet = [0.0; CHUNK * 2];
                paused.process_with_gate(&mut queued, now, true);
                silent_source.process_with_gate(&mut quiet, now, true);
                assert_eq!(queued, quiet, "queued input leaked through pause at block {index}");
                tail_energy += queued.iter().map(|sample| sample * sample).sum::<f32>();
            }
            if mix == 0.0 { assert_eq!(tail_energy, 0.0); }
            else { assert!(tail_energy > 1e-4, "pause erased the wet tail"); }
            let now = paused.published + PUBLISH;
            let mut resumed = [0.8, -0.4];
            let mut tail_only = [0.0, 0.0];
            paused.process_with_gate(&mut resumed, now, false);
            silent_source.process_with_gate(&mut tail_only, now, true);
            assert_eq!(resumed, tail_only, "resume attack must start at zero even over a wet tail");
        }
    }

    #[test]
    fn handoff_waits_for_a_complete_silent_master_block() {
        let mut settings = EqSettings::flat();
        let mut render = render(settings, 48_000);
        settings.level_db = -60.0;
        render.shared.lock().unwrap().1 = settings;
        render.revision.fetch_add(1, Ordering::Relaxed);
        let input = [0.5; 1_024];
        let inputs = [input.as_ptr(); 2];
        let mut output = [[0.0; 1_024]; 2];
        for cycle in 0..2 {
            let outputs = [output[0].as_mut_ptr(), output[1].as_mut_ptr()];
            unsafe {
                process((&mut render as *mut Render).cast(), 48_000, 1_024,
                    inputs.as_ptr(), outputs.as_ptr());
            }
            assert_eq!(render.master_silent.load(Ordering::Relaxed), cycle == 1);
            if cycle == 0 { assert!(output[0][0] > 0.49); }
            else { assert!(output.iter().flatten().all(|sample| *sample == 0.0)); }
        }
    }

    #[test]
    fn limiter_peak_survives_nonpublishing_chunks_and_a_busy_reader() {
        let mut render = render(EqSettings::flat(), 48_000);
        let start = render.published;
        render.process(&mut [2.0, -1.0], start);
        let frame = Arc::clone(&render.frame);
        let reader = frame.lock().unwrap();
        render.process(&mut [0.0; CHUNK * 2], start + PUBLISH);
        drop(reader);
        render.process(&mut [0.0; CHUNK * 2], start + PUBLISH * 2);
        assert!(frame.lock().unwrap().limiting > 6.0);
    }

    #[test]
    fn published_spectrum_falls_to_silence_without_fabricated_motion() {
        let mut settings = EqSettings::flat();
        settings.analyze = Analysis::Post;
        let mut render = render(settings, 48_000);
        feed(&mut render, 63.0, 0.1, 8_192 * 6, 0);
        feed(&mut render, 63.0, 0.0, 48_000 * 2, 8_192 * 6);
        let frame = render.frame.lock().unwrap();
        assert_eq!(frame.bands.len(), BAND_BINS);
        assert!(frame.bands.iter().all(|value| *value < DISPLAY_FLOOR_DB));
        assert_eq!(frame.level, 0.0);
    }
}
