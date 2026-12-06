//! The one piece of playback state that the UI may change at any time.
//!
//! The audio thread reads it once per block; the UI writes it on a slider
//! movement. There is no lock, no allocation, and no window message on the
//! audio path.

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

/// Highest gain the CLI has always allowed. The GUI only exposes 0–100%.
pub const MAX_GAIN: f32 = 2.0;

/// A finite gain in `0.0..=MAX_GAIN`, stored as the bits of an `f32`.
///
/// Every write is sanitised, and every read is sanitised again. A NaN or an
/// infinity therefore cannot reach the playback path even if a caller hands one
/// in by mistake.
pub struct VolumeControl {
    gain: AtomicU32,
    muted: AtomicBool,
}

impl VolumeControl {
    pub fn new(gain: f32) -> Self {
        Self {
            gain: AtomicU32::new(sanitize(gain).to_bits()),
            muted: AtomicBool::new(false),
        }
    }

    /// The user's chosen gain, ignoring mute.
    pub fn gain(&self) -> f32 {
        sanitize(f32::from_bits(self.gain.load(Ordering::Relaxed)))
    }

    /// What the audio thread should apply: zero while muted.
    pub fn effective_gain(&self) -> f32 {
        if self.muted.load(Ordering::Relaxed) {
            0.0
        } else {
            self.gain()
        }
    }

    pub fn set_gain(&self, gain: f32) {
        self.gain.store(sanitize(gain).to_bits(), Ordering::Relaxed);
    }

    pub fn muted(&self) -> bool {
        self.muted.load(Ordering::Relaxed)
    }

    pub fn set_muted(&self, muted: bool) {
        self.muted.store(muted, Ordering::Relaxed);
    }

    /// Mute without losing the gain that unmute will restore.
    pub fn toggle_muted(&self) -> bool {
        let muted = !self.muted();
        self.set_muted(muted);
        muted
    }
}

fn sanitize(gain: f32) -> f32 {
    if gain.is_finite() {
        gain.clamp(0.0, MAX_GAIN)
    } else {
        0.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_gain_is_clamped_and_a_bad_one_is_silence() {
        let v = VolumeControl::new(0.5);
        assert_eq!(v.gain(), 0.5);
        v.set_gain(9.0);
        assert_eq!(v.gain(), MAX_GAIN);
        v.set_gain(f32::NAN);
        assert_eq!(v.gain(), 0.0);
        v.set_gain(f32::INFINITY);
        assert_eq!(v.gain(), 0.0);
    }

    #[test]
    fn mute_does_not_lose_the_gain() {
        let v = VolumeControl::new(0.75);
        assert_eq!(v.effective_gain(), 0.75);
        assert!(v.toggle_muted());
        assert_eq!(v.effective_gain(), 0.0);
        assert_eq!(v.gain(), 0.75);
        assert!(!v.toggle_muted());
        assert_eq!(v.effective_gain(), 0.75);
    }
}
