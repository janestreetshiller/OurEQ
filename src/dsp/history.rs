//! Undo and redo for the shape.
//!
//! Every committed shape is a step. A continuous gesture — dragging a node,
//! rolling Q — amends the step it started, so one drag is one undo rather than
//! forty.

use super::eq::EqSettings;

const LIMIT: usize = 80;

#[derive(Clone, Debug)]
pub struct History {
    entries: Vec<EqSettings>,
    index: usize,
    /// True while a drag or a wheel roll is still adding to one step.
    amending: bool,
}

impl History {
    pub fn new(settings: EqSettings) -> Self {
        Self {
            entries: vec![settings],
            index: 0,
            amending: false,
        }
    }

    pub fn current(&self) -> EqSettings {
        self.entries[self.index]
    }

    pub fn can_undo(&self) -> bool {
        self.index > 0
    }

    pub fn can_redo(&self) -> bool {
        self.index + 1 < self.entries.len()
    }

    /// Record a finished change. Returns whether anything was recorded.
    pub fn record(&mut self, settings: EqSettings) -> bool {
        self.amending = false;
        if settings == self.current() {
            return false;
        }
        self.entries.truncate(self.index + 1);
        self.entries.push(settings);
        if self.entries.len() > LIMIT {
            self.entries.remove(0);
        }
        self.index = self.entries.len() - 1;
        true
    }

    /// Add to the gesture in progress. The first call opens a new step (leaving
    /// the shape the gesture started from behind it); later calls replace that
    /// step, so one drag is one undo.
    pub fn amend(&mut self, settings: EqSettings) {
        if self.amending {
            self.entries[self.index] = settings;
            return;
        }
        if settings == self.current() {
            return;
        }
        self.amending = true;
        self.entries.truncate(self.index + 1);
        self.entries.push(settings);
        if self.entries.len() > LIMIT {
            self.entries.remove(0);
        }
        self.index = self.entries.len() - 1;
    }

    pub fn undo(&mut self) -> Option<EqSettings> {
        self.amending = false;
        if !self.can_undo() {
            return None;
        }
        self.index -= 1;
        Some(self.entries[self.index])
    }

    pub fn redo(&mut self) -> Option<EqSettings> {
        self.amending = false;
        if !self.can_redo() {
            return None;
        }
        self.index += 1;
        Some(self.entries[self.index])
    }

    pub fn reset(&mut self, settings: EqSettings) {
        self.entries = vec![settings];
        self.index = 0;
        self.amending = false;
    }

    #[allow(dead_code)]
    pub fn depth(&self) -> usize {
        self.entries.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dsp::eq::Band;

    fn shaped(gain: f32) -> EqSettings {
        let mut settings = EqSettings::flat();
        settings.bands[3].gain_db = gain;
        settings
    }

    #[test]
    fn a_step_can_be_undone_and_redone() {
        let mut history = History::new(shaped(0.0));
        assert!(!history.can_undo());
        assert!(history.record(shaped(3.0)));
        assert!(history.record(shaped(6.0)));
        assert_eq!(history.undo(), Some(shaped(3.0)));
        assert_eq!(history.undo(), Some(shaped(0.0)));
        assert_eq!(history.undo(), None);
        assert_eq!(history.redo(), Some(shaped(3.0)));
        assert_eq!(history.redo(), Some(shaped(6.0)));
        assert_eq!(history.redo(), None);
    }

    #[test]
    fn an_amended_gesture_is_one_step() {
        let mut history = History::new(shaped(0.0));
        for gain in [0.5, 1.0, 2.5, 4.0] {
            history.amend(shaped(gain));
        }
        assert_eq!(history.depth(), 2, "the start of the drag is kept");
        assert_eq!(history.current(), shaped(4.0));
        history.record(shaped(4.0));
        assert_eq!(history.depth(), 2);
        assert_eq!(history.undo(), Some(shaped(0.0)));
        assert_eq!(history.redo(), Some(shaped(4.0)));
    }

    #[test]
    fn a_new_change_after_undo_drops_the_redo_tail() {
        let mut history = History::new(shaped(0.0));
        history.record(shaped(3.0));
        history.record(shaped(6.0));
        history.undo();
        assert!(history.can_redo());
        history.record(shaped(-9.0));
        assert!(!history.can_redo());
        assert_eq!(history.current(), shaped(-9.0));
    }

    #[test]
    fn the_history_keeps_its_newest_steps() {
        let mut history = History::new(shaped(0.0));
        for step in 1..200 {
            history.record(shaped(step as f32 / 10.0));
        }
        assert!(history.depth() <= 80);
        assert_eq!(history.current(), shaped(19.9));
        assert!(history.can_undo());
    }

    #[test]
    fn a_band_solo_survives_undo() {
        let mut settings = EqSettings::flat();
        settings.bands[2] = Band::new(crate::dsp::eq::BandKind::Peaking, 500.0, 4.0, 1.0);
        let mut history = History::new(EqSettings::flat());
        let mut solo = settings;
        solo.solo = Some(2);
        history.record(solo);
        assert_eq!(history.undo(), Some(EqSettings::flat()));
        assert_eq!(history.redo(), Some(solo));
    }
}
