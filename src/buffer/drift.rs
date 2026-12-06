//! Clock drift correction for the receiver.
//!
//! The sound card on the streaming PC and the one on the gaming PC never run
//! at quite the same rate. A difference of 100 parts per million, which is
//! ordinary, moves the jitter buffer by 4.8 frames every second: left alone, a
//! 60 ms buffer runs dry or overflows in under a minute, and dropping or
//! padding samples now and then is audible as a regular hiccup.
//!
//! So the audio is resampled by a ratio that is steered here. The controller
//! measures how much audio is buffered, compares it with the target depth, and
//! asks for a little more input per output frame when there is too much, and a
//! little less when there is too little. The ratio it settles on is exactly
//! the ratio of the two clocks, and the depth stays where it should be for as
//! long as the stream lasts.
//!
//! The law is proportional and integral, on a smoothed depth error:
//!
//! ```text
//! ratio - 1 = KP * smoothed + KI * integral(smoothed)
//! ```
//!
//! The smoothing keeps the arrival jitter of packets from becoming pitch
//! wobble. The integral is what removes a steady offset without leaving a
//! standing error in the depth.

use crate::network::protocol::SAMPLE_RATE;

/// Depth errors are averaged over this many seconds before they steer the
/// ratio. Packets come in bursts; a buffer that answered each burst would
/// stretch the audio with it.
pub const SMOOTHING_S: f64 = 0.5;
/// Proportional gain, per second. It damps the loop: without it the depth
/// would swing like a pendulum around the target.
const KP: f64 = 0.6;
/// Integral gain, per second squared. With `KP` it places the natural
/// frequency at 0.37 rad/s and the damping at 0.8.
const KI: f64 = 0.14;
/// The most the ratio is ever moved off one, either way. Real clocks differ by
/// a few hundred parts per million at most, so this bound only comes into play
/// while working off a backlog or a shortfall, and it keeps the pitch shift
/// under a sixth of a semitone even then.
pub const MAX_DEVIATION: f64 = 0.01;

#[derive(Debug)]
pub struct DriftController {
    /// Buffer depth to hold, in frames.
    target: u64,
    /// The depth error, low-pass filtered, in seconds.
    smoothed: f64,
    /// Its integral over time, in seconds times seconds.
    integral: f64,
}

impl DriftController {
    pub fn new(target_frames: u64) -> Self {
        Self {
            target: target_frames,
            smoothed: 0.0,
            integral: 0.0,
        }
    }

    /// The depth the controller holds, in frames.
    pub fn target(&self) -> u64 {
        self.target
    }

    /// Feed the depth of buffered audio as it is now, and the time in seconds
    /// since the last call. Returns the resampling ratio to use from here on:
    /// input frames per output frame.
    pub fn update(&mut self, depth_frames: u64, elapsed_s: f64) -> f64 {
        let error = (depth_frames as f64 - self.target as f64) / SAMPLE_RATE as f64;
        let blend = (elapsed_s / SMOOTHING_S).min(1.0);
        self.smoothed += blend * (error - self.smoothed);

        let mut integral = self.integral + self.smoothed * elapsed_s;
        let mut ratio = 1.0 + KP * self.smoothed + KI * integral;
        let low = 1.0 - MAX_DEVIATION;
        let high = 1.0 + MAX_DEVIATION;
        if ratio < low || ratio > high {
            // Saturated. Going on integrating in the same direction would only
            // pile up a correction to be unwound later.
            let pushing =
                (ratio > high && self.smoothed > 0.0) || (ratio < low && self.smoothed < 0.0);
            if pushing {
                integral = self.integral;
            }
            ratio = ratio.clamp(low, high);
        }
        self.integral = integral;
        ratio
    }

    /// The depth has just been set to the target by hand, as after a resync.
    /// The measured error starts from zero; the ratio found so far still
    /// describes the two clocks and is kept.
    pub fn realign(&mut self) {
        self.smoothed = 0.0;
    }

    /// Another stream, maybe another machine: forget the clocks.
    pub fn reset(&mut self) {
        self.smoothed = 0.0;
        self.integral = 0.0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const STEP: f64 = 0.01;

    /// Run the receiver against a sender whose clock runs at `offset` relative
    /// to it, for `seconds`, starting from the target depth. Returns the
    /// lowest and highest depth seen and the final ratio.
    fn run(offset: f64, seconds: f64) -> (f64, f64, f64) {
        let mut drift = DriftController::new(2_880);
        let mut depth = 2_880.0;
        let mut ratio = 1.0;
        let (mut low, mut high) = (depth, depth);
        for _ in 0..(seconds / STEP) as usize {
            // The sender makes one second of audio per second of its own
            // clock; the receiver spends `ratio` frames per frame it plays.
            depth += ((1.0 + offset) - ratio) * SAMPLE_RATE as f64 * STEP;
            ratio = drift.update(depth as u64, STEP);
            low = low.min(depth);
            high = high.max(depth);
        }
        (low, high, ratio)
    }

    #[test]
    fn ordinary_clock_offsets_hold_the_depth() {
        for offset in [-500.0, -100.0, -12.5, 37.0, 100.0, 500.0].map(|ppm| ppm * 1e-6) {
            let (low, high, ratio) = run(offset, 600.0);
            let target = 2_880.0;
            // A millisecond either way at the very most, over ten minutes.
            assert!(
                low > target - 48.0 && high < target + 48.0,
                "{offset}: {low}..{high}"
            );
            // And it ends up playing at the sender's rate.
            assert!((ratio - (1.0 + offset)).abs() < 1e-4, "{offset}: {ratio}");
        }
    }

    #[test]
    fn a_stream_that_outruns_the_buffer_finds_the_right_ratio() {
        // A sender that is fast has to be consumed faster: one input frame
        // more per output frame, in proportion.
        let (_, _, ratio) = run(300e-6, 120.0);
        assert!((ratio - 1.0003).abs() < 5e-5, "{ratio}");
        let (_, _, ratio) = run(-300e-6, 120.0);
        assert!((ratio - 0.9997).abs() < 5e-5, "{ratio}");
    }

    #[test]
    fn the_ratio_is_bounded() {
        for offset in [0.05, -0.05] {
            let (_, _, ratio) = run(offset, 60.0);
            assert!(
                (1.0 - MAX_DEVIATION..=1.0 + MAX_DEVIATION).contains(&ratio),
                "{offset}: {ratio}"
            );
        }
    }

    #[test]
    fn a_burst_of_packets_is_worked_off_gradually() {
        // 50 ms extra arrive at once. The ratio rises, but it does not throw
        // the excess away: it plays the audio a little faster until the
        // buffer is back at the target.
        let mut drift = DriftController::new(2_880);
        let mut ratio = 1.0;
        let mut peak = 0.0f64;
        let mut depth = 2_880.0 + 2_400.0;
        for _ in 0..3_000 {
            depth -= (ratio - 1.0) * SAMPLE_RATE as f64 * STEP;
            ratio = drift.update(depth as u64, STEP);
            peak = peak.max(ratio - 1.0);
        }
        assert!(peak <= MAX_DEVIATION + 1e-9, "{peak}");
        assert!((depth - 2_880.0).abs() < 1.0, "{depth}");
        assert!(peak > 0.002, "the excess was not worked off: {peak}");
    }

    #[test]
    fn jitter_does_not_become_pitch_wobble() {
        // The depth saws up and down with every packet, 200 times a second.
        // The ratio must stay put to within a part per million.
        let mut drift = DriftController::new(2_880);
        let (mut low, mut high) = (1.0f64, 0.0f64);
        for i in 0..10_000 {
            // Two packets at a time, every other period of 10 ms, around the
            // target on average.
            let depth = (2_880 + (i % 2) * 240 - 120) as u64;
            let ratio = drift.update(depth, STEP);
            if i > 1_000 {
                low = low.min(ratio);
                high = high.max(ratio);
            }
        }
        // Which is under a fifth of a cent of pitch.
        assert!(high - low < 1e-4, "{}..{low}", high);
        assert!((high - 1.0).abs() < 1e-4 && (low - 1.0).abs() < 1e-4);
    }

    #[test]
    fn realign_keeps_the_clocks_and_reset_forgets_them() {
        let mut drift = DriftController::new(2_880);
        let mut depth = 2_880.0;
        let mut ratio = 1.0;
        for _ in 0..6_000 {
            depth += (1.0002 - ratio) * SAMPLE_RATE as f64 * STEP;
            ratio = drift.update(depth as u64, STEP);
        }
        let found = ratio;
        assert!((found - 1.0002).abs() < 1e-4, "{found}");
        // A resync puts the depth at the target: the ratio carries over.
        drift.realign();
        let after = drift.update(2_880, STEP);
        assert!((after - found).abs() < 1e-3, "{after}");
        // A new stream starts from scratch.
        drift.reset();
        assert_eq!(drift.update(2_880, STEP), 1.0);
    }
}
