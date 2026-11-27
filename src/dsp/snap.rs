//! Snapping for node drags.
//!
//! Dragging a node should land on the points an engineer reaches for: the
//! octave and third-octave centres, exactly 0 dB, and half-decibel steps. A
//! modifier (Alt, reported by the panel as "fine") turns all of it off and
//! hands the raw value back, which is what a small corrective move needs.

use super::eq::{FREQ_MAX, FREQ_MIN, GAIN_LIMIT};

/// Distance from a centre, in log-frequency terms, that still counts as "on"
/// it: a bit over a quarter tone, tight enough that a deliberate placement
/// between centres is kept.
const FREQ_TOLERANCE: f32 = 0.028;
const ZERO_TOLERANCE_DB: f32 = 0.4;
const GAIN_STEP_DB: f32 = 0.5;

/// The octave centres plus the third-octave centres between them, inside the
/// audible range: 20 Hz, 25, 31.5, ... 16 kHz, 20 kHz.
pub fn centres() -> Vec<f32> {
    let mut frequencies = vec![FREQ_MIN];
    let mut index = -17i32;
    loop {
        let frequency = 1_000.0 * 2f32.powf(index as f32 / 3.0);
        if frequency > FREQ_MAX {
            break;
        }
        if frequency > FREQ_MIN * 1.02 {
            frequencies.push(frequency);
        }
        index += 1;
    }
    frequencies.push(FREQ_MAX);
    frequencies
}

/// Snap a dragged frequency to the nearest third-octave centre, or leave it
/// alone when it is between centres.
pub fn frequency(frequency: f32, fine: bool) -> f32 {
    let frequency = frequency.clamp(FREQ_MIN, FREQ_MAX);
    if fine {
        return frequency;
    }
    let mut best: Option<(f32, f32)> = None;
    for centre in centres() {
        let distance = (frequency / centre).ln().abs();
        if best.is_none_or(|(_, closest)| distance < closest) {
            best = Some((centre, distance));
        }
    }
    match best {
        Some((centre, distance)) if distance <= FREQ_TOLERANCE => centre,
        _ => frequency,
    }
}

/// Snap a dragged gain to 0 dB or the nearest half-decibel step.
pub fn gain(gain_db: f32, fine: bool) -> f32 {
    let gain_db = gain_db.clamp(-GAIN_LIMIT, GAIN_LIMIT);
    if fine {
        // Fine drags still resolve to a tenth of a decibel, so a value can be
        // read off the panel and typed back in later.
        return (gain_db * 10.0).round() / 10.0;
    }
    if gain_db.abs() <= ZERO_TOLERANCE_DB {
        return 0.0;
    }
    (gain_db / GAIN_STEP_DB).round() * GAIN_STEP_DB
}

/// Snap a wheel or keyboard Q change to two decimal places, which is the
/// precision the readout shows.
pub fn q(value: f32) -> f32 {
    (value * 100.0).round() / 100.0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_centres_are_the_octave_and_third_octave_grid() {
        let centres = centres();
        for expected in [20.0, 31.5, 63.0, 125.0, 250.0, 500.0, 1_000.0, 2_000.0, 4_000.0, 8_000.0, 16_000.0] {
            assert!(
                centres
                    .iter()
                    .any(|centre| (centre - expected).abs() / expected < 0.02),
                "missing {expected} Hz"
            );
        }
        assert!(centres.windows(2).all(|pair| pair[0] < pair[1]));
    }

    #[test]
    fn a_nearby_frequency_snaps_to_its_centre() {
        assert!((frequency(1_012.0, false) - 1_000.0).abs() < 0.5);
        assert!((frequency(126.5, false) - 125.0).abs() < 0.5);
        assert!((frequency(3_980.0, false) - 4_000.0).abs() < 1.0);
    }

    #[test]
    fn a_frequency_between_centres_is_left_where_it_is() {
        let between = 1_180.0;
        assert_eq!(frequency(between, false), between);
    }

    #[test]
    fn fine_drags_keep_the_exact_frequency() {
        assert_eq!(frequency(1_012.0, true), 1_012.0);
        assert_eq!(frequency(1_180.0, true), 1_180.0);
    }

    #[test]
    fn gains_land_on_zero_and_half_decibel_steps() {
        assert_eq!(gain(0.21, false), 0.0);
        assert_eq!(gain(-0.3, false), 0.0);
        assert_eq!(gain(5.9, false), 6.0);
        assert_eq!(gain(-2.7, false), -2.5);
        assert_eq!(gain(3.24, false), 3.0);
    }

    #[test]
    fn fine_gains_keep_tenths() {
        assert_eq!(gain(5.87, true), 5.9);
        assert_eq!(gain(-2.74, true), -2.7);
    }

    #[test]
    fn snapping_never_leaves_the_range() {
        for frequency_value in [1.0, 19.0, 21.0, 21_000.0, 40_000.0] {
            let snapped = frequency(frequency_value, false);
            assert!((FREQ_MIN..=FREQ_MAX).contains(&snapped));
        }
        for gain_value in [-100.0, -18.2, 18.2, 100.0] {
            let snapped = gain(gain_value, false);
            assert!(snapped.abs() <= GAIN_LIMIT);
        }
    }
}
