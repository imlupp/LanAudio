//! Sample rate conversion by a windowed-sinc interpolation filter.
//!
//! The same filter serves two purposes. The sender uses it with a fixed step to
//! bring capture devices that do not run at 48 kHz onto the wire rate, when the
//! audio engine could not be asked to do that. The receiver uses it with a step
//! that drifts by a few parts per million, which is what keeps two sound cards
//! with slightly different clocks from slowly draining or flooding the jitter
//! buffer.
//!
//! The filter is a Kaiser windowed sinc, 64 taps wide with a cut-off a little
//! below Nyquist, tabulated at 64 phases per sample interval. An output frame
//! at a fractional position between two input frames is produced by linearly
//! interpolating between the two neighbouring phase rows and taking the dot
//! product with the last 64 input frames.
//!
//! All state is preallocated. `feed` does not allocate once the buffers have
//! grown to the largest block they have seen.

use std::sync::Arc;

/// Filter taps per output frame. Must be a multiple of 4.
pub const TAPS: usize = 64;
/// Phases per sample interval in the coefficient table.
pub const PHASES: usize = 64;
/// Input frames before the output position that the filter reaches back to.
pub const BEFORE: usize = TAPS / 2 - 1;
/// Input frames after the output position that the filter looks at.
pub const AFTER: usize = TAPS / 2;

/// Side lobes of the Kaiser window, in dB.
const STOPBAND_DB: f64 = 80.0;
/// Cut-off as a fraction of the sample rate, for a ratio of one.
const BASE_CUTOFF: f64 = 0.47;
/// Largest ratio a single filter decimates by. More is split into stages, each
/// of which keeps the passband flat to about 19 kHz.
const MAX_STAGE: f64 = 2.0;

/// Precomputed filter coefficients, shared between resamplers.
pub struct SincTable {
    /// `(PHASES + 1)` rows of `TAPS` coefficients. Row `p` is the filter for
    /// a position `p / PHASES` samples after an input frame.
    coefs: Vec<f32>,
    cutoff: f64,
}

impl SincTable {
    /// Cut-off for a given step, chosen so that decimation does not alias.
    ///
    /// `step` is input frames per output frame. When decimating (`step > 1`)
    /// the cut-off moves down with the step, so that it stays at the same
    /// absolute frequency in the output. When interpolating it stays put.
    pub fn cutoff_for(step: f64) -> f64 {
        BASE_CUTOFF / step.max(1.0)
    }

    /// Build a table for the cut-off that suits `step`.
    pub fn for_step(step: f64) -> Self {
        Self::new(Self::cutoff_for(step))
    }

    /// Build a table with an explicit cut-off in cycles per sample, `0 < cutoff <= 0.5`.
    pub fn new(cutoff: f64) -> Self {
        assert!(
            cutoff > 0.0 && cutoff <= 0.5,
            "cutoff must be in (0, 0.5], got {cutoff}"
        );
        let beta = 0.1102 * (STOPBAND_DB - 8.7);
        let center = (TAPS - 1) as f64 / 2.0;
        let half = TAPS as f64 / 2.0;
        let window: Vec<f64> = (0..TAPS)
            .map(|j| {
                let u = (j as f64 - center) / half;
                bessel_i0(beta * (1.0 - u * u).sqrt()) / bessel_i0(beta)
            })
            .collect();

        let mut coefs = Vec::with_capacity((PHASES + 1) * TAPS);
        for p in 0..=PHASES {
            // The window is symmetric about the middle of the filter. Only the
            // sinc moves, by up to half a sample either way, so the filter
            // stays linear phase at every phase.
            let shift = p as f64 / PHASES as f64 - 0.5;
            let mut row: Vec<f64> = (0..TAPS)
                .map(|j| {
                    let t = j as f64 - center - shift;
                    2.0 * cutoff * sinc(2.0 * cutoff * t) * window[j]
                })
                .collect();
            // Unity gain at DC for every row, so the phase does not show up
            // as a slow amplitude modulation.
            let sum: f64 = row.iter().sum();
            for c in &mut row {
                *c /= sum;
            }
            coefs.extend(row.iter().map(|&c| c as f32));
        }
        Self { coefs, cutoff }
    }

    pub fn cutoff(&self) -> f64 {
        self.cutoff
    }

    #[inline]
    fn row(&self, phase: usize) -> &[f32] {
        &self.coefs[phase * TAPS..phase * TAPS + TAPS]
    }
}

/// Split a conversion ratio into the steps of a chain of filters.
///
/// `step` is input frames per output frame. Ratios up to two are one filter.
/// Decimating by more in one go would need a longer filter for the same
/// passband, so it is done in steps of two instead. The product of the
/// returned steps is `step`.
pub fn stages_for(step: f64) -> Vec<f64> {
    let mut stages = Vec::new();
    let mut left = step;
    while left > MAX_STAGE {
        stages.push(MAX_STAGE);
        left /= MAX_STAGE;
    }
    stages.push(left);
    stages
}

fn sinc(x: f64) -> f64 {
    if x == 0.0 {
        1.0
    } else {
        let px = std::f64::consts::PI * x;
        px.sin() / px
    }
}

/// Modified Bessel function of the first kind, order zero, by its power series.
fn bessel_i0(x: f64) -> f64 {
    let mut term = 1.0;
    let mut sum = 1.0;
    let half_sq = (x / 2.0) * (x / 2.0);
    for k in 1.. {
        term *= half_sq / (k as f64 * k as f64);
        sum += term;
        if term < sum * 1e-17 {
            return sum;
        }
    }
    sum
}

/// Streaming resampler for interleaved stereo `f32` audio.
///
/// `step` is the distance in input frames between two output frames: less
/// than one to interpolate, more than one to decimate. It can be changed at
/// any time, which is how the receiver tracks clock drift.
///
/// Input is pushed in with [`Self::feed`] and fully accepted: whatever no
/// output has needed yet, about 32 frames, stays inside until a later call
/// can use it. So the caller may feed blocks of any size, at any rate, and
/// never has to re-send anything. Output frame `k` of an uninterrupted stream
/// sits at input time `k * step` frames.
pub struct Resampler {
    table: Arc<SincTable>,
    step: f64,
    /// Position of the next output frame, counted from the first pending
    /// input frame. Less than one between calls.
    x: f64,
    /// Input frames that were fed but that no output has passed yet.
    pending: usize,
    /// Planar scratch: the `BEFORE` frames of history, then the pending input.
    buf_l: Vec<f32>,
    buf_r: Vec<f32>,
}

impl Resampler {
    /// `step` must be positive and at most [`AFTER`], so that one output never
    /// skips past the frames the filter needs to keep as history.
    pub fn new(table: Arc<SincTable>, step: f64) -> Self {
        Self::with_capacity(table, step, 0)
    }

    /// Like [`Self::new`], with room for `capacity` input frames before the
    /// first allocation. The audio paths know their block size up front and so
    /// never allocate at all.
    pub fn with_capacity(table: Arc<SincTable>, step: f64, capacity: usize) -> Self {
        assert!(
            step > 0.0 && step <= AFTER as f64,
            "step must be in (0, {AFTER}], got {step}"
        );
        let len = BEFORE + capacity;
        Self {
            table,
            step,
            x: 0.0,
            pending: 0,
            buf_l: vec![0.0; len],
            buf_r: vec![0.0; len],
        }
    }

    pub fn set_step(&mut self, step: f64) {
        assert!(
            step > 0.0 && step <= AFTER as f64,
            "step must be in (0, {AFTER}], got {step}"
        );
        self.step = step;
    }

    pub fn step(&self) -> f64 {
        self.step
    }

    /// Forget all history and start again at the next input frame. The step
    /// is kept.
    pub fn reset(&mut self) {
        self.x = 0.0;
        self.pending = 0;
        self.buf_l[..BEFORE].fill(0.0);
        self.buf_r[..BEFORE].fill(0.0);
    }

    /// Input frames that have been fed but not used by an output yet.
    pub fn pending(&self) -> usize {
        self.pending
    }

    /// Position of the next output frame, counted in input frames from the
    /// first pending one. Less than one between calls.
    pub fn next_output(&self) -> f64 {
        self.x
    }

    /// Input frames that [`Self::feed`] still needs to produce exactly `n_out`
    /// frames. Feeding fewer gives fewer frames, feeding more leaves the rest
    /// pending.
    pub fn frames_needed(&self, n_out: usize) -> usize {
        if n_out == 0 {
            return 0;
        }
        ((self.x + (n_out - 1) as f64 * self.step).floor() as usize + AFTER + 1)
            .saturating_sub(self.pending)
    }

    /// Accept `input` and produce output frames from it and whatever was
    /// pending, at most `max_out`.
    ///
    /// Every output is passed to `emit` as a left/right pair. The return value
    /// is how many were produced; fewer than `max_out` when the filter ran out
    /// of input, which leaves about [`AFTER`] frames pending for the next call.
    pub fn feed(
        &mut self,
        input: &[f32],
        max_out: usize,
        emit: &mut impl FnMut(f32, f32),
    ) -> usize {
        let n = input.len() / 2;
        let total = self.pending + n;
        self.grow(total);
        let base = BEFORE + self.pending;
        for (i, frame) in input.as_chunks::<2>().0.iter().enumerate() {
            self.buf_l[base + i] = frame[0];
            self.buf_r[base + i] = frame[1];
        }
        self.pending = total;

        // The position of each output is computed from where the call started,
        // not by adding the step up as the loop goes, so that it never drifts
        // away from what `frames_needed` promised.
        let at = |k: usize| self.x + k as f64 * self.step;
        let mut produced = 0;
        let mut coef = [0f32; TAPS];
        while produced < max_out {
            let x = at(produced);
            // The last tap reaches `AFTER` frames past the output position.
            if x + AFTER as f64 >= total as f64 {
                break;
            }
            let i = x as usize;
            let phase = (x - i as f64) * PHASES as f64;
            // Rounding could take the phase to a full sample interval.
            let p0 = (phase as usize).min(PHASES - 1);
            let between = (phase - p0 as f64) as f32;
            interpolate(
                self.table.row(p0),
                self.table.row(p0 + 1),
                between,
                &mut coef,
            );
            emit(
                dot(&self.buf_l[i..i + TAPS], &coef),
                dot(&self.buf_r[i..i + TAPS], &coef),
            );
            produced += 1;
        }

        // Everything before the next output position has been passed. The
        // `BEFORE` frames up to it are the history for the next call.
        let end = at(produced);
        let consumed = end.floor() as usize;
        debug_assert!(
            consumed <= total,
            "history must stay inside the scratch buffer"
        );
        self.x = end - consumed as f64;
        self.pending = total - consumed;
        if consumed > 0 {
            let keep = BEFORE + self.pending;
            self.buf_l.copy_within(consumed..consumed + keep, 0);
            self.buf_r.copy_within(consumed..consumed + keep, 0);
        }
        produced
    }

    fn grow(&mut self, frames: usize) {
        let needed = BEFORE + frames;
        if self.buf_l.len() < needed {
            // Double, so steady state never reallocates, but do not grow
            // without bound for a single huge block.
            let len = needed
                .max(self.buf_l.len().saturating_mul(2))
                .max(BEFORE + 1024);
            self.buf_l.resize(len, 0.0);
            self.buf_r.resize(len, 0.0);
        }
    }
}

/// Linear interpolation between two neighbouring phase rows.
#[inline]
fn interpolate(r0: &[f32], r1: &[f32], between: f32, out: &mut [f32; TAPS]) {
    for j in 0..TAPS {
        out[j] = r0[j] + between * (r1[j] - r0[j]);
    }
}

/// Dot product of two `TAPS` long slices.
///
/// Four independent accumulators keep the floating point add latency from
/// serialising the loop, which matters more than the multiplications.
#[inline]
fn dot(a: &[f32], c: &[f32]) -> f32 {
    debug_assert_eq!(a.len(), TAPS);
    debug_assert_eq!(c.len(), TAPS);
    let mut s0 = 0f32;
    let mut s1 = 0f32;
    let mut s2 = 0f32;
    let mut s3 = 0f32;
    let mut i = 0;
    while i + 4 <= TAPS {
        s0 += a[i] * c[i];
        s1 += a[i + 1] * c[i + 1];
        s2 += a[i + 2] * c[i + 2];
        s3 += a[i + 3] * c[i + 3];
        i += 4;
    }
    let mut rest = s0 + s1 + s2 + s3;
    while i < TAPS {
        rest += a[i] * c[i];
        i += 1;
    }
    rest
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::f64::consts::{SQRT_2, TAU};

    fn rms(samples: impl Iterator<Item = f64>) -> f64 {
        let mut sum = 0.0;
        let mut n = 0;
        for s in samples {
            sum += s * s;
            n += 1;
        }
        (sum / n as f64).sqrt()
    }

    /// Resample a whole stream in blocks of `block` frames.
    fn run(res: &mut Resampler, input: &[f32], block: usize) -> Vec<(f32, f32)> {
        let mut out = Vec::new();
        for chunk in input.chunks(2 * block) {
            res.feed(chunk, usize::MAX, &mut |l, r| out.push((l, r)));
        }
        out
    }

    /// A chain of filters, as the sender fallback uses it.
    fn run_chain(steps: &[f64], input: &[f32], block: usize) -> Vec<(f32, f32)> {
        let mut cur: Vec<f32> = input.to_vec();
        for &s in steps {
            let table = Arc::new(SincTable::new(SincTable::cutoff_for(s)));
            let mut res = Resampler::new(table, s);
            let mut next: Vec<f32> = Vec::new();
            for chunk in cur.chunks(2 * block) {
                res.feed(chunk, usize::MAX, &mut |l, r| next.extend([l, r]));
            }
            cur = next;
        }
        cur.as_chunks::<2>()
            .0
            .iter()
            .map(|c| (c[0], c[1]))
            .collect()
    }

    /// Resample a sine and compare with the sine the ideal converter would give.
    /// Returns the error relative to the signal in dB, over the whole run and
    /// over the worst window of 256 frames.
    fn sine_error(rate_in: f64, steps: &[f64], freq: f64, block: usize) -> (f64, f64) {
        let frames = 20_000;
        let input: Vec<f32> = (0..frames)
            .flat_map(|i| {
                let v = (TAU * freq * i as f64 / rate_in).sin() as f32;
                [v, v]
            })
            .collect();
        let out = if steps.len() == 1 {
            let table = Arc::new(SincTable::new(SincTable::cutoff_for(steps[0])));
            run(&mut Resampler::new(table, steps[0]), &input, block)
        } else {
            run_chain(steps, &input, block)
        };
        // Output k sits at input time k * step.
        let step: f64 = steps.iter().product();
        let skip = TAPS * 2;
        let err: Vec<f64> = out
            .iter()
            .enumerate()
            .skip(skip)
            .take(out.len() - 2 * skip)
            .map(|(k, &(o, _))| o as f64 - (TAU * freq * (k as f64 * step) / rate_in).sin())
            .collect();
        let to_db = |e: f64| 20.0 * (e * SQRT_2).log10();
        let worst = err
            .chunks(256)
            .map(|w| rms(w.iter().copied()))
            .fold(0.0, f64::max);
        (to_db(rms(err.iter().copied())), to_db(worst))
    }

    #[test]
    fn table_rows_have_unit_gain_and_the_right_shape() {
        let t = SincTable::for_step(1.0);
        assert_eq!(t.coefs.len(), (PHASES + 1) * TAPS);
        assert!((t.cutoff() - 0.47).abs() < 1e-12);
        for p in 0..=PHASES {
            let sum: f32 = t.row(p).iter().sum();
            assert!((sum - 1.0).abs() < 1e-4, "row {p} sums to {sum}");
        }
        // Phase 0.5 is the symmetric middle of the window, so its row must be.
        let mid = t.row(PHASES / 2);
        for j in 0..TAPS / 2 {
            assert!((mid[j] - mid[TAPS - 1 - j]).abs() < 1e-6);
        }
        assert_eq!(SincTable::cutoff_for(1.0), 0.47);
        assert!((SincTable::cutoff_for(2.0) - 0.235).abs() < 1e-12);
        assert_eq!(SincTable::cutoff_for(0.5), 0.47);
    }

    /// Gain in dB of a full scale sine through one filter.
    fn response_db(rate_in: f64, step: f64, freq: f64) -> f64 {
        let table = Arc::new(SincTable::new(SincTable::cutoff_for(step)));
        let mut res = Resampler::new(table, step);
        // At least 200 periods, whatever the rate.
        let frames = 20_000.max((200.0 * rate_in / freq) as usize);
        let input: Vec<f32> = (0..frames)
            .flat_map(|i| {
                let v = (TAU * freq * i as f64 / rate_in).sin() as f32;
                [v, v]
            })
            .collect();
        let out = run(&mut res, &input, 960);
        let skip = TAPS * 2;
        let body = out
            .iter()
            .skip(skip)
            .take(out.len().saturating_sub(2 * skip))
            .map(|o| o.0 as f64);
        20.0 * (rms(body) * SQRT_2).log10()
    }

    #[test]
    fn converts_between_common_rates() {
        // (input rate, steps = in / 48 kHz, tones that must come through
        // untouched). The filter passes what is flat at the input rate: up to
        // about 0.43 of it, so 18 kHz from 44.1 kHz but only 6 kHz from 16 kHz.
        let cases: [(f64, Vec<f64>, f64); 7] = [
            (44_100.0, vec![44_100.0 / 48_000.0], 18_000.0),
            (88_200.0, stages_for(88_200.0 / 48_000.0), 18_000.0),
            (96_000.0, stages_for(2.0), 18_000.0),
            (192_000.0, stages_for(4.0), 18_000.0),
            (32_000.0, vec![32_000.0 / 48_000.0], 13_000.0),
            (22_050.0, vec![22_050.0 / 48_000.0], 9_000.0),
            (16_000.0, vec![16_000.0 / 48_000.0], 6_500.0),
        ];
        for (rate_in, steps, flat_to) in cases {
            let span: f64 = (flat_to / 5.0).min(1_000.0);
            for freq in [span, 2.0 * span, 4.0 * span, flat_to] {
                let (all, worst) = sine_error(rate_in, &steps, freq, 480);
                println!("{rate_in} Hz {steps:?} at {freq} Hz: {all:.1} dB, worst {worst:.1}");
                assert!(
                    worst < -75.0,
                    "{rate_in} Hz {steps:?} at {freq} Hz sine: error {worst:.1} dB"
                );
            }
        }
    }

    #[test]
    fn passband_scales_with_the_input_rate() {
        // Flat up to 0.43 of the input rate, well down by 0.49 of it.
        for (rate_in, step) in [
            (44_100.0, 44_100.0 / 48_000.0),
            (32_000.0, 32_000.0 / 48_000.0),
            (22_050.0, 22_050.0 / 48_000.0),
            (16_000.0, 16_000.0 / 48_000.0),
        ] {
            let flat = response_db(rate_in, step, 0.43 * rate_in);
            let edge = response_db(rate_in, step, 0.46 * rate_in);
            let down = response_db(rate_in, step, 0.49 * rate_in);
            println!("{rate_in} Hz: 0.43 {flat:.3} dB, 0.46 {edge:.2} dB, 0.49 {down:.1} dB");
            assert!(flat.abs() < 0.05, "{rate_in} Hz at 0.43: {flat:.3} dB");
            assert!(down < -10.0, "{rate_in} Hz at 0.49: {down:.1} dB");
        }
    }

    #[test]
    fn large_decimation_keeps_a_flat_passband() {
        assert_eq!(stages_for(1.088), vec![1.088]);
        assert_eq!(stages_for(2.0), vec![2.0]);
        assert_eq!(stages_for(4.0), vec![2.0, 2.0]);
        assert_eq!(stages_for(8.0), vec![2.0, 2.0, 2.0]);
        assert!((stages_for(3.0).iter().product::<f64>() - 3.0).abs() < 1e-12);
        for steps in [vec![4.0], stages_for(4.0)] {
            for freq in [18_000.0, 19_500.0, 20_000.0] {
                let (all, _) = sine_error(192_000.0, &steps, freq, 480);
                println!("192 kHz {steps:?} at {freq} Hz: {all:.1} dB");
            }
        }
        // Two stages: flat to 18 kHz, and hardly down at 20 kHz.
        for (freq, limit) in [(18_000.0, -75.0), (19_500.0, -40.0), (20_000.0, -30.0)] {
            let (all, _) = sine_error(192_000.0, &stages_for(4.0), freq, 480);
            assert!(all < limit, "{freq} Hz through two stages: {all:.1} dB");
        }
    }

    #[test]
    fn drift_ratios_are_transparent_in_the_passband() {
        // Step changes a receiver would make, around a ratio of one.
        for step in [0.995, 0.9995, 1.0, 1.0005, 1.005] {
            for freq in [20.0, 1_000.0, 10_000.0, 18_000.0, 19_500.0, 20_000.0] {
                let (all, worst) = sine_error(48_000.0, &[step], freq, 240);
                println!("step {step} at {freq} Hz: {all:.1} dB, worst {worst:.1}");
                assert!(
                    worst < -70.0,
                    "step {step}, {freq} Hz sine: error {worst:.1} dB"
                );
            }
        }
    }

    #[test]
    fn every_phase_is_accurate() {
        // A row that is not normalised would show up as an error that comes and
        // goes while the phase drifts through all values, as it does under clock
        // drift. These steps stay inside the receiver's range of one percent and
        // walk through every phase at different rates.
        for step in [
            1.0 + 1.0 / 1024.0,
            1.0 + 7.0 / 1024.0,
            1.0 - 3.0 / 1024.0,
            1.0007,
            0.99,
        ] {
            for freq in [19_000.0, 20_000.0] {
                let (all, worst) = sine_error(48_000.0, &[step], freq, 240);
                println!("phase step {step} at {freq} Hz: {all:.1} dB, worst {worst:.1}");
                assert!(worst < -70.0, "step {step}, {freq} Hz: worst {worst:.1} dB");
            }
        }
    }

    #[test]
    fn frequency_response_at_ratio_near_one() {
        // Output RMS in dB for a unit sine, for a step the receiver might use.
        let step = 1.0007;
        let mut curve = Vec::new();
        for freq in [
            1_000.0, 10_000.0, 18_000.0, 20_000.0, 20_500.0, 21_000.0, 22_000.0, 22_500.0,
            23_000.0, 23_500.0, 24_000.0,
        ] {
            let db = response_db(48_000.0, step, freq);
            curve.push(format!("{freq} Hz: {db:.3} dB"));
        }
        println!("response: {curve:#?}");
        for freq in [1_000.0, 10_000.0, 18_000.0, 20_000.0, 20_500.0] {
            let db = response_db(48_000.0, step, freq);
            assert!((-0.05..=0.05).contains(&db), "{freq} Hz: {db:.3} dB");
        }
        for (freq, limit) in [(22_000.0, -0.5), (23_000.0, -10.0), (24_000.0, -30.0)] {
            let db = response_db(48_000.0, step, freq);
            assert!(db <= limit, "{freq} Hz: {db:.1} dB");
        }
    }

    #[test]
    fn direct_current_is_untouched() {
        let table = Arc::new(SincTable::for_step(2.0));
        let mut res = Resampler::new(table, 2.0);
        let input = vec![0.75f32; 2_000];
        let out = run(&mut res, &input, 1);
        let body = &out[2 * TAPS..out.len() - 2 * TAPS];
        assert!(
            body.iter()
                .all(|&(l, r)| (l - 0.75).abs() < 1e-5 && (r - 0.75).abs() < 1e-5)
        );
    }

    #[test]
    fn step_changes_are_continuous() {
        let table = Arc::new(SincTable::for_step(1.0));
        let mut res = Resampler::new(table, 1.0);
        let freq = 1_000.0;
        let mut out: Vec<(f64, f64)> = Vec::new();
        let mut t_in = 0usize;
        for b in 0..20 {
            // Drift around by up to half a percent, every block.
            res.set_step(1.0 + [0.0, 0.005, -0.003, 0.0002, -0.005][b % 5]);
            let input: Vec<f32> = (0..480)
                .flat_map(|i| {
                    let v = (TAU * freq * (t_in + i) as f64 / 48_000.0).sin() as f32;
                    [v, -v]
                })
                .collect();
            t_in += 480;
            res.feed(&input, usize::MAX, &mut |l, r| {
                out.push((l as f64, r as f64))
            });
        }
        // A 1 kHz sine moves by at most 2*pi*1000/48000 = 0.13 per sample. A
        // jump in the filter state would exceed that, and a time warp of half
        // a percent cannot.
        let max_delta = out
            .windows(2)
            .skip(TAPS)
            .map(|w| (w[1].0 - w[0].0).abs())
            .fold(0.0, f64::max);
        assert!(max_delta < 0.135, "max sample delta {max_delta}");
        // The right channel is the mirror of the left, all the way.
        assert!(out.iter().all(|(l, r)| (l + r).abs() < 1e-5));
        assert!(out.len() > 9_000);
    }

    #[test]
    fn identity_table_reproduces_samples_exactly() {
        // With a cut-off at exactly Nyquist the sinc is zero at every integer
        // but the centre, so a step of one is a plain copy. This is the
        // property the ring buffer stress test relies on to check that every
        // sample arrives untouched.
        let table = Arc::new(SincTable::new(0.5));
        let mut state = 0xACE1_2345u32;
        let mut next = move || {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            state as i16
        };
        let input: Vec<i16> = (0..20_000).map(|_| next()).collect();
        let stereo: Vec<f32> = input.iter().flat_map(|&s| [s as f32, s as f32]).collect();
        for block in [1usize, 33, 317, 20_000] {
            let mut res = Resampler::new(table.clone(), 1.0);
            let out = run(&mut res, &stereo, block);
            assert_eq!(out.len(), input.len() - AFTER, "block {block}");
            for (k, &(l, r)) in out.iter().enumerate() {
                assert_eq!(l as i16, input[k], "block {block}, frame {k}");
                assert_eq!(r as i16, input[k], "block {block}, frame {k}");
            }
        }
    }

    #[test]
    fn frames_needed_is_exactly_enough() {
        for step in [0.5, 0.91875, 1.0, 1.0005, 1.088, 2.0, 8.0, 31.5] {
            let table = Arc::new(SincTable::for_step(step));
            for n_out in [1, 7, 240, 480, 1_001] {
                for warmup in [0usize, 1, 5, 240, 1_000] {
                    let mut res = Resampler::new(table.clone(), step);
                    let mut sink = 0.0;
                    // Warm up with an odd number of frames to get a fractional position.
                    if warmup > 0 {
                        let pad: Vec<f32> = vec![0.0; 2 * warmup];
                        res.feed(&pad, usize::MAX, &mut |l, _r| sink += l);
                    }
                    // A drained run leaves just the frames the next output waits for.
                    assert!(
                        res.pending() <= AFTER + 1,
                        "step {step}: {} pending",
                        res.pending()
                    );
                    let need = res.frames_needed(n_out);
                    let input: Vec<f32> = (0..need * 2).map(|i| (i % 7) as f32 - 3.0).collect();
                    let got = res.feed(&input, n_out, &mut |l, _r| sink += l);
                    assert_eq!(got, n_out, "step {step}, {n_out} out, warmup {warmup}");
                    assert!(sink.is_finite());
                }
            }
        }
    }

    #[test]
    fn a_full_buffer_needs_no_new_input() {
        let table = Arc::new(SincTable::for_step(1.0));
        let mut res = Resampler::new(table, 1.0007);
        let input: Vec<f32> = (0..2 * 1_000).map(|i| (i % 5) as f32).collect();
        res.feed(&input, 0, &mut |_, _| {});
        assert_eq!(res.pending(), 1_000);
        assert_eq!(res.frames_needed(500), 0);
        assert_eq!(res.frames_needed(968), 0);
        assert_eq!(res.frames_needed(969), 1);
        let mut sink = Vec::new();
        let got = res.feed(&[], 968, &mut |l, _r| sink.push(l));
        assert_eq!(got, 968);
        assert_eq!(sink.len(), 968);
    }

    #[test]
    fn blocks_of_any_size_give_the_same_output() {
        let step = 48_000.0 / 44_100.0;
        let table = Arc::new(SincTable::for_step(step));
        let input: Vec<f32> = (0..10_000)
            .flat_map(|i| {
                let v = (TAU * 3_000.0 * i as f64 / 48_000.0).sin() as f32;
                [v, -v]
            })
            .collect();
        let reference = run(&mut Resampler::new(table.clone(), step), &input, 10_000);
        for block in [1usize, 2, 3, 7, 31, 32, 33, 64, 241, 480, 10_000] {
            let out = run(&mut Resampler::new(table.clone(), step), &input, block);
            assert_eq!(out.len(), reference.len(), "block {block}");
            assert_eq!(out, reference, "block {block}");
            // Right is the mirror of left.
            assert!(out.iter().all(|(l, r)| (l + r).abs() < 1e-5));
        }
        // Limited output leaves the rest pending and nothing is lost.
        let mut res = Resampler::new(table, step);
        let mut out = Vec::new();
        let mut pos = 0;
        while pos < input.len() || res.pending() > AFTER {
            let end = (pos + 2 * 137).min(input.len());
            let produced = res.feed(&input[pos..end], 50, &mut |l, r| out.push((l, r)));
            pos = end;
            if produced == 0 && pos == input.len() {
                break;
            }
        }
        assert_eq!(out, reference);
    }

    #[test]
    fn a_steady_stream_never_reallocates() {
        let table = Arc::new(SincTable::for_step(1.0002));
        let mut res = Resampler::with_capacity(table, 1.0002, 4_800);
        let input: Vec<f32> = (0..2 * 4_800)
            .map(|i| ((i % 101) as f32 - 50.0) / 100.0)
            .collect();
        // A few blocks settle the history and the pending look-ahead.
        for _ in 0..4 {
            res.feed(&input, 4_810, &mut |l, r| {
                std::hint::black_box(l + r);
            });
        }
        let cap = res.buf_l.capacity();
        for _ in 0..1_000 {
            res.feed(&input, 4_810, &mut |l, r| {
                std::hint::black_box(l + r);
            });
        }
        assert_eq!(res.buf_l.capacity(), cap);
        assert_eq!(res.buf_r.capacity(), cap);
    }

    #[test]
    fn reset_restarts_cleanly() {
        let table = Arc::new(SincTable::for_step(1.0));
        let frames: Vec<f32> = (0..2_000).map(|i| (i % 13) as f32 / 13.0).collect();
        let mut res = Resampler::new(table, 1.0);
        let mut first = run(&mut res, &frames, 333);
        first.extend(run(&mut res, &frames, 79));

        res.reset();
        assert_eq!(res.pending(), 0);
        let mut again = run(&mut res, &frames, 480);
        again.extend(run(&mut res, &frames, 480));
        assert_eq!(first, again);
    }

    #[test]
    #[should_panic(expected = "step must be in")]
    fn rejects_zero_step() {
        let _ = Resampler::new(Arc::new(SincTable::for_step(1.0)), 0.0);
    }

    #[test]
    #[should_panic(expected = "step must be in")]
    fn rejects_step_wider_than_lookahead() {
        let _ = Resampler::new(Arc::new(SincTable::for_step(1.0)), AFTER as f64 + 1.0);
    }

    #[test]
    #[should_panic(expected = "cutoff must be in")]
    fn rejects_out_of_range_cutoff() {
        let _ = SincTable::new(0.75);
    }

    #[test]
    fn bessel_matches_tabulated_values() {
        assert!((bessel_i0(0.0) - 1.0).abs() < 1e-15);
        assert!((bessel_i0(1.0) / 1.266_065_877_752_008_4 - 1.0).abs() < 1e-12);
        assert!((bessel_i0(2.0) / 2.279_585_302_336_067_3 - 1.0).abs() < 1e-12);
        // Against its integral, 1/pi * exp(x cos t) over 0..pi, by Simpson's rule.
        for x in [0.7, 3.0, 3.75, 7.857] {
            let n = 20_000;
            let h = std::f64::consts::PI / n as f64;
            let mut sum = 0.0;
            for k in 0..=n {
                let w = if k == 0 || k == n {
                    1.0
                } else if k % 2 == 1 {
                    4.0
                } else {
                    2.0
                };
                sum += w * (x * (k as f64 * h).cos()).exp();
            }
            sum *= h / 3.0 / std::f64::consts::PI;
            assert!(
                (bessel_i0(x) / sum - 1.0).abs() < 1e-9,
                "I0({x}) = {}",
                bessel_i0(x)
            );
        }
    }
}
