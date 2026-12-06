//! What the render thread plays, as one state machine over the jitter
//! buffer, the drift controller and the resampler.
//!
//! Two states. While *syncing*, nothing is taken from the buffer until a full
//! target depth of the stream has arrived, and the output is silence. Then the
//! stream is *played*: every block takes what the resampler needs, the ratio
//! is steered by what is left, and so it goes until the buffer runs short.
//! Running short is an underrun: the output fades out and the state goes back
//! to syncing, leaving what little there is in the buffer for the next start.
//!
//! Every change between sound and silence is a fade of [`FADE`] frames, so
//! that nothing clicks, whichever way the stream goes. Sound that stops and
//! sound that starts at the same moment are crossed over.

use std::sync::Arc;
use std::sync::atomic::Ordering;

use crate::audio::resample::{Resampler, SincTable};
use crate::buffer::drift::DriftController;
use crate::buffer::jitter::{self, Reader};
use crate::network::protocol::{FRAMES_PER_MS, SAMPLE_RATE};
use crate::stats::Counters;

/// Frames of fade at every start and stop of sound. Five milliseconds.
pub const FADE: usize = 240;
/// The most frames rendered in one go.
pub const MAX_BLOCK: usize = 480;
/// Ring to keep behind the target, for packets that are late or a reader that
/// is late.
const SPARE_MS: u64 = 500;
/// This much past the target, the buffer is no longer worked off by playing a
/// little faster, but set back to the target in one step. Reaching it takes a
/// receiver that stopped rendering for a quarter of a second while packets
/// kept coming.
const FLUSH_AHEAD_MS: u64 = 200;
/// Silence for this long, and there is nothing to render: the stream counts
/// as idle.
pub const IDLE_MS: u64 = 1_000;

/// Input frames one block takes at this nominal ratio, plus what the filter
/// holds back.
fn input_for(nominal: f64) -> usize {
    (MAX_BLOCK as f64 * nominal).ceil() as usize + 128
}

pub struct Playback {
    reader: Reader,
    resampler: Resampler,
    drift: DriftController,
    counters: Arc<Counters>,
    /// Output frames per second: the rate of the device the audio goes to.
    output_rate: f64,
    /// Whether frames are being taken from the buffer.
    playing: bool,
    /// Frames done of the fade-in of the sound being played.
    attack: usize,
    /// Frames left of the fade-out of the sound that stopped.
    release: usize,
    /// The last sample output, to fade out from.
    hold: (f32, f32),
    /// Frames of pure silence in a row.
    silent: u64,
    /// The frontier as last seen. A stream that still moves is not idle,
    /// however little there is to play.
    seen: u64,
    /// Frames read from the buffer, as interleaved stereo.
    scratch: Vec<f32>,
    /// Depth past which the buffer is set back to the target.
    flush_at: u64,
}

impl Playback {
    /// A receiver that keeps `target_ms` milliseconds of audio in hand.
    /// Returns the socket side of the jitter buffer along with the player.
    pub fn new(target_ms: u64, counters: Arc<Counters>) -> (jitter::Writer, Playback) {
        Self::at_rate(target_ms, SAMPLE_RATE, counters)
    }

    /// A receiver for a device that plays at `rate` frames per second. The
    /// buffer, the target and the fades are in the sender's frames; only what
    /// is handed to the device is at the device's rate.
    pub fn at_rate(
        target_ms: u64,
        rate: u32,
        counters: Arc<Counters>,
    ) -> (jitter::Writer, Playback) {
        let target = target_ms * FRAMES_PER_MS;
        let (writer, reader) = jitter::new(target + SPARE_MS * FRAMES_PER_MS, counters.clone());
        // Input frames per output frame at the nominal rates. The filter's
        // cut-off follows it, so that playing a stream to a slower device does
        // not fold what it cannot represent back down into the audible range.
        let nominal = SAMPLE_RATE as f64 / rate as f64;
        let table = Arc::new(SincTable::for_step(nominal));
        // Room for a whole block of input, plus what the filter holds back.
        let input = input_for(nominal);
        let resampler = Resampler::with_capacity(table, nominal, input);
        (
            writer,
            Playback {
                reader,
                resampler,
                drift: DriftController::new(target),
                counters,
                output_rate: rate as f64,
                playing: false,
                attack: FADE,
                release: 0,
                hold: (0.0, 0.0),
                silent: 0,
                seen: 0,
                scratch: vec![0.0; 2 * input],
                flush_at: target + FLUSH_AHEAD_MS * FRAMES_PER_MS,
            },
        )
    }

    /// Fill `out` with `frames` frames of interleaved stereo, `gain` applied.
    /// `out` must have room for twice `frames`, and `frames` is at most
    /// [`MAX_BLOCK`]. Returns whether the block holds sound taken from the
    /// buffer, as opposed to silence or the fade-out of an underrun.
    pub fn render(&mut self, frames: usize, out: &mut [f32], gain: f32) -> bool {
        assert!(
            frames <= MAX_BLOCK,
            "{frames} frames is more than one block"
        );
        let out = &mut out[..frames * 2];
        if frames == 0 {
            return false;
        }
        let (epoch, frontier) = self.catch_up();
        let depth = frontier.saturating_sub(self.reader.read_pos());

        if !self.playing {
            if depth < self.drift.target() {
                self.silence(out);
                return false;
            }
            // Leave out whatever is older than the target depth. It is either
            // a gap that was never sent, or audio that has already waited
            // longer than it should.
            let start = frontier - self.drift.target();
            if start > self.reader.read_pos() {
                self.reader.seek(epoch, start);
            }
            self.resampler.reset();
            self.drift.realign();
            self.attack = 0;
            self.playing = true;
        } else if depth > self.flush_at {
            // The buffer grew faster than it can be worked off: the receiver
            // did not render for a while. Jump to a target depth behind the
            // sender, crossing over rather than dropping out.
            self.reader.seek(epoch, frontier - self.drift.target());
            self.resampler.reset();
            self.drift.realign();
            self.stop();
            self.attack = 0;
            self.counters.resyncs.fetch_add(1, Ordering::Relaxed);
        }
        self.play(out, epoch, frontier, gain)
    }

    /// Take note of a new stream and of a stream that is still alive. Returns
    /// the timeline to read from.
    fn catch_up(&mut self) -> (u32, u64) {
        let now = self.reader.headline();
        if now.epoch != self.reader.epoch() {
            // Another stream has taken over. Its positions are its own, and
            // the reader starts at its base.
            self.stop();
            self.playing = false;
            self.drift.reset();
            self.reader.seek(now.epoch, now.base);
            // Whatever the new frontier is, it is news.
            self.seen = u64::MAX;
        }
        if now.frontier != self.seen {
            // Something arrived. The stream is alive, even if it is still too
            // short to play.
            self.seen = now.frontier;
            self.silent = 0;
        }
        (now.epoch, now.frontier)
    }

    /// Play to a device that runs at another rate. Everything buffered stays:
    /// the buffer holds the sender's frames, and only what is handed to the
    /// device is at the device's rate.
    pub fn set_rate(&mut self, rate: u32) {
        if rate == 0 {
            return;
        }
        if rate as f64 != self.output_rate {
            self.output_rate = rate as f64;
            let nominal = SAMPLE_RATE as f64 / self.output_rate;
            let input = input_for(nominal);
            self.resampler =
                Resampler::with_capacity(Arc::new(SincTable::for_step(nominal)), nominal, input);
            if self.scratch.len() < 2 * input {
                self.scratch = vec![0.0; 2 * input];
            }
        } else {
            // Even at the same rate, this is a new device stream: whatever the
            // old resampler held belongs to the old device and must not be
            // played on the new one.
            self.resampler.reset();
        }
        // What was measured against the old device says nothing about this one.
        self.drift.realign();
    }

    /// Audio buffered and not played yet, in frames.
    pub fn depth(&self) -> u64 {
        let now = self.reader.headline();
        now.frontier.saturating_sub(self.reader.read_pos()) + self.resampler.pending() as u64
    }

    /// The resampling ratio in use: input frames per output frame.
    pub fn ratio(&self) -> f64 {
        self.resampler.step()
    }

    pub fn is_playing(&self) -> bool {
        self.playing
    }

    /// Nothing has arrived and nothing has been played for over a second, so
    /// there is nothing to render until a packet comes in.
    pub fn is_idle(&self) -> bool {
        self.silent >= (IDLE_MS as f64 * self.output_rate / 1_000.0) as u64
    }

    /// A target depth is buffered, so the device can be started on it. Takes
    /// note of a new stream, as [`Self::render`] does.
    pub fn is_ready(&mut self) -> bool {
        let (_, frontier) = self.catch_up();
        frontier.saturating_sub(self.reader.read_pos()) >= self.drift.target()
    }

    /// Rendering has stopped: the device was closed, or the stream was stopped
    /// for being idle. Whatever was being played is over, and the next block
    /// that has a target depth behind it starts a stream afresh.
    pub fn suspend(&mut self) {
        self.playing = false;
        self.attack = FADE;
        self.release = 0;
        self.hold = (0.0, 0.0);
    }

    /// Take a block from the buffer. There is at least a target depth, or
    /// `frontier` was just caught up to one. Returns whether the block holds
    /// sound from the buffer, as opposed to the fade-out of an underrun.
    fn play(&mut self, out: &mut [f32], epoch: u32, frontier: u64, gain: f32) -> bool {
        let want = out.len() / 2;
        // Steer by what was there before the block, counting what the filter
        // still holds. What is left after it is always a block short, and
        // answering to that would mean reaching for the right depth after
        // every start.
        let buffered =
            frontier.saturating_sub(self.reader.read_pos()) + self.resampler.pending() as u64;
        let ratio = self.drift.update(buffered, want as f64 / self.output_rate);
        // The ratio is the clock correction; the rest is the device's rate.
        self.resampler
            .set_step(ratio * SAMPLE_RATE as f64 / self.output_rate);
        self.counters
            .depth_frames
            .store(buffered, Ordering::Relaxed);
        self.counters
            .ratio_ppm
            .store(((ratio - 1.0) * 1e6).round() as i64, Ordering::Relaxed);

        let need = self.resampler.frames_needed(want);
        if frontier.saturating_sub(self.reader.read_pos()) < need as u64 {
            // Not enough for a whole block. What there is stays where it is,
            // for the next start to pick up.
            self.stop();
            self.playing = false;
            self.counters.underruns.fetch_add(1, Ordering::Relaxed);
            self.silence(out);
            return false;
        }
        let valid = self.reader.read(need, &mut self.scratch);
        self.reader.advance(need as u64);
        if self.reader.headline().epoch != epoch {
            // The stream was replaced while the block was being read. The
            // next block starts on the new timeline.
            self.silence(out);
            return false;
        }
        let mut k = 0;
        let produced = self
            .resampler
            .feed(&self.scratch[..need * 2], want, &mut |l, r| {
                out[2 * k] = (l * gain).clamp(-1.0, 1.0);
                out[2 * k + 1] = (r * gain).clamp(-1.0, 1.0);
                k += 1;
            });
        debug_assert_eq!(produced, want);
        let holes = need - valid;
        if holes > 0 {
            self.counters
                .hole_frames
                .fetch_add(holes as u64, Ordering::Relaxed);
        }
        self.finish(out, true);
        self.counters
            .played_frames
            .fetch_add(want as u64, Ordering::Relaxed);
        self.silent = 0;
        true
    }

    fn silence(&mut self, out: &mut [f32]) {
        out.fill(0.0);
        self.finish(out, false);
        self.silent += (out.len() / 2) as u64;
    }

    /// The sound that was playing stops here.
    fn stop(&mut self) {
        if self.release > 0 {
            // It was already fading out: carry on from where the fade is,
            // rather than from the level it started at.
            let at = (self.release - 1) as f32 / FADE as f32;
            self.hold = (self.hold.0 * at, self.hold.1 * at);
        }
        self.release = FADE;
    }

    /// Apply the fades to a block that has been written. `signal` says whether
    /// the block holds sound that played right up to its end.
    fn finish(&mut self, out: &mut [f32], signal: bool) {
        for o in out.as_chunks_mut::<2>().0 {
            if self.attack < FADE {
                let g = self.attack as f32 / FADE as f32;
                o[0] *= g;
                o[1] *= g;
                self.attack += 1;
            }
            if self.release > 0 {
                self.release -= 1;
                let g = self.release as f32 / FADE as f32;
                o[0] += self.hold.0 * g;
                o[1] += self.hold.1 * g;
                if self.release == 0 {
                    self.hold = (0.0, 0.0);
                }
            }
        }
        if signal {
            let last = out.len() - 2;
            self.hold = (out[last], out[last + 1]);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicU64;

    use crate::network::protocol::{MAX_PAYLOAD_FRAMES, PacketHeader};

    /// Frames in a period of the receiver, ten milliseconds.
    const BLOCK: usize = 480;
    const PACKET: u64 = MAX_PAYLOAD_FRAMES as u64;
    /// The target depth of the tests, in frames.
    const TARGET: u64 = 2_880;

    /// The test signal: a 100 Hz tone, 0.5 in amplitude, smooth enough for the
    /// resampler to pass it untouched.
    fn tone(pos: f64) -> f32 {
        (0.5 * (std::f64::consts::TAU * pos / 480.0).sin()) as f32
    }

    fn wire(pos: u64) -> i16 {
        (tone(pos as f64) * 32768.0) as i16
    }

    /// The largest step between neighbours in a block, including the step
    /// over from the block before.
    fn step_size(prev: Option<f32>, out: &[f32]) -> f32 {
        let mut last = prev;
        let mut worst = 0.0f32;
        for o in out.as_chunks::<2>().0 {
            if let Some(p) = last {
                worst = worst.max((p - o[0]).abs());
            }
            last = Some(o[0]);
        }
        worst
    }

    /// A sender with a clock of its own, a wire that loses and delays packets,
    /// and a receiver, all in virtual time.
    struct Rig {
        link: Link,
        playback: Playback,
        /// Frames the receiver renders per step.
        block: usize,
        /// Frames per second of the device the receiver renders to.
        rate: f64,
        out: Vec<f32>,
        /// The last sample of the block before.
        prev: Option<f32>,
        /// The largest step between samples seen anywhere.
        max_step: f32,
        /// Where the output is on the stream's timeline, and how many frames
        /// of output have come since, for [`Rig::step_per_output_since`].
        at: f64,
        outputs: f64,
    }

    struct Link {
        writer: jitter::Writer,
        /// Receiver time, in frames.
        now: f64,
        /// Frames the sender's clock has produced.
        made: f64,
        /// First frame of the next packet to be made.
        next: u64,
        seq: u32,
        id: u32,
        /// Whether the sender is sending at all.
        on: bool,
        /// Sender clock relative to the receiver's.
        rate: f64,
        /// Chance for a packet to be lost.
        loss: f64,
        /// Random extra delay, up to this many frames.
        spread: f64,
        /// Fixed wire delay, in frames.
        delay: f64,
        /// Packets on the wire: when they are due, and which.
        inbox: Vec<(f64, u32, u64, u32)>,
        /// The frames of the packets that were lost, first and end.
        lost: Vec<(u64, u64)>,
        rng: u64,
    }

    impl Link {
        fn new(writer: jitter::Writer) -> Self {
            Link {
                writer,
                now: 0.0,
                made: 0.0,
                next: 0,
                seq: 0,
                id: 7,
                on: true,
                rate: 1.0,
                loss: 0.0,
                spread: 0.0,
                delay: 96.0,
                inbox: Vec::new(),
                lost: Vec::new(),
                rng: 0x9E37_79B9_7F4A_7C15,
            }
        }

        fn rand(&mut self) -> f64 {
            self.rng ^= self.rng << 13;
            self.rng ^= self.rng >> 7;
            self.rng ^= self.rng << 17;
            (self.rng >> 11) as f64 / (1u64 << 53) as f64
        }

        /// Let `frames` frames of receiver time pass. Whatever has arrived by
        /// the end is pushed into the jitter buffer.
        fn run(&mut self, frames: f64) {
            let end = self.now + frames;
            if self.on {
                self.made += frames * self.rate;
                while self.made >= (self.next + PACKET) as f64 {
                    // A packet is complete once its last frame is made.
                    let complete = end - (self.made - (self.next + PACKET) as f64) / self.rate;
                    let due = complete + self.delay + self.spread * self.rand();
                    if self.rand() >= self.loss {
                        self.inbox.push((due, self.id, self.next, self.seq));
                    } else {
                        self.lost.push((self.next, self.next + PACKET));
                    }
                    self.seq = self.seq.wrapping_add(1);
                    self.next += PACKET;
                }
            }
            self.inbox.sort_by(|a, b| a.0.total_cmp(&b.0));
            let mut i = 0;
            while i < self.inbox.len() {
                if self.inbox[i].0 > end {
                    i += 1;
                    continue;
                }
                let (_, id, pos, seq) = self.inbox.remove(i);
                let payload: Vec<u8> = (pos..pos + PACKET)
                    .flat_map(|p| [wire(p), wire(p)])
                    .flat_map(|s| s.to_le_bytes())
                    .collect();
                let hdr = PacketHeader {
                    stream_id: id,
                    seq,
                    frame_pos: pos,
                    frames: PACKET as u16,
                };
                self.writer.push(&hdr, &payload);
            }
            self.now = end;
        }

        /// The sender stops and starts again: another stream id, positions
        /// from zero. What was on the wire is dropped with it.
        fn restart(&mut self) {
            self.id += 1;
            self.next = 0;
            self.seq = 0;
            self.made = 0.0;
            self.inbox.clear();
            self.lost.clear();
        }
    }

    /// The timeline position of the next sample the player will output, if
    /// it goes on playing without a reset.
    fn next_sample(playback: &Playback) -> f64 {
        let pending = playback.resampler.pending() as u64;
        playback.reader.read_pos().saturating_sub(pending) as f64 + playback.resampler.next_output()
    }

    impl Rig {
        fn new(target_ms: u64, block: usize) -> Self {
            Self::at_rate(target_ms, block, SAMPLE_RATE)
        }

        /// A receiver whose device plays at `rate` frames per second.
        fn at_rate(target_ms: u64, block: usize, rate: u32) -> Self {
            assert!(block <= MAX_BLOCK, "a block is at most one render block");
            let counters = Arc::new(Counters::default());
            let (writer, playback) = Playback::at_rate(target_ms, rate, counters);
            Rig {
                link: Link::new(writer),
                playback,
                block,
                rate: rate as f64,
                out: vec![0.0; 2 * block],
                prev: None,
                max_step: 0.0,
                at: 0.0,
                outputs: 0.0,
            }
        }

        /// Input frames per output frame since the last call, measured on the
        /// stream's timeline rather than read off the ratio in use: the ratio
        /// itself moves with every packet that is early or late. A block that
        /// took nothing from the buffer, or jumped, starts the count over.
        fn step_per_output_since(&mut self) -> f64 {
            let at = next_sample(&self.playback);
            let mean = (at - self.at) / self.outputs;
            self.at = at;
            self.outputs = 0.0;
            mean
        }

        /// One period. The wire delivers, then the receiver renders a block
        /// and returns whether it holds sound. A block that is in mid-stream,
        /// clear of every fade and every gap, is checked against the tone
        /// sample by sample.
        fn step(&mut self) -> bool {
            // The sender's clock runs on its own; the device's is the one the
            // receiver renders to, so a period of it is a period of the wire
            // only in time, not in frames.
            self.link
                .run(self.block as f64 * SAMPLE_RATE as f64 / self.rate);
            // Only a block that was in mid-stream before and after, with no
            // fade running and nothing having happened meanwhile, is plain
            // signal: the others hold a fade, a gap, or silence.
            fn clear(p: &Playback) -> bool {
                p.playing && p.attack == FADE && p.release == 0
            }
            fn marks(p: &Playback) -> [u64; 4] {
                let c = &p.counters;
                [
                    get(&c.resyncs),
                    get(&c.epochs),
                    get(&c.underruns),
                    get(&c.hole_frames),
                ]
            }
            let reach = next_sample(&self.playback);
            // A lost packet only bears on the samples within the filter's
            // reach of it.
            self.link.lost.retain(|&(_, end)| end as f64 + 40.0 > reach);
            let from = clear(&self.playback).then_some(reach);
            let before = marks(&self.playback);
            let played = self.playback.render(self.block, &mut self.out, 1.0);
            if played && before[..2] == marks(&self.playback)[..2] {
                self.outputs += self.block as f64;
            } else {
                self.at = next_sample(&self.playback);
                self.outputs = 0.0;
            }
            let out = &self.out[..2 * self.block];
            self.max_step = self.max_step.max(step_size(self.prev, out));
            self.prev = Some(out[out.len() - 2]);
            let plain = played && clear(&self.playback) && before == marks(&self.playback);
            if let (Some(from), true) = (from, plain) {
                let ratio = self.playback.ratio();
                for j in 0..self.block {
                    assert_eq!(out[2 * j], out[2 * j + 1], "the channels came apart");
                    let at = from + j as f64 * ratio;
                    // The filter blends the tone into a gap over its length.
                    if self
                        .link
                        .lost
                        .iter()
                        .any(|&(a, b)| at + 40.0 > a as f64 && at - 40.0 < b as f64)
                    {
                        continue;
                    }
                    let s = out[2 * j];
                    assert!((s - tone(at)).abs() < 0.004, "sample {j} at {at}: {s}");
                }
            }
            played
        }

        /// Run until the receiver plays, and say how many periods that took.
        fn until_playing(&mut self) -> usize {
            let mut periods = 0;
            while !self.step() {
                periods += 1;
                assert!(periods < 30, "the receiver never started playing");
            }
            periods
        }
    }

    fn counters(rig: &Rig) -> &Counters {
        &rig.playback.counters
    }

    fn get(counter: &AtomicU64) -> u64 {
        counter.load(Ordering::Relaxed)
    }

    #[test]
    fn it_waits_for_a_target_depth_then_fades_in() {
        let mut rig = Rig::new(60, BLOCK);
        // Two packets arrive per period, each two ms after it is complete, and
        // the target is twelve packets: the seventh period is the first with a
        // full target depth, with one packet more than that.
        for _ in 0..6 {
            assert!(!rig.step());
            assert!(rig.out.iter().all(|&s| s == 0.0));
            assert!(!rig.playback.is_idle());
        }
        assert!(rig.step());
        // So it starts one packet in, and fades in over five ms.
        let from = (13 * PACKET - TARGET) as f64;
        assert_eq!(from, PACKET as f64);
        for j in 0..BLOCK {
            let g = j.min(FADE) as f32 / FADE as f32;
            let s = rig.out[2 * j];
            assert!(
                (s - tone(from + j as f64) * g).abs() < 0.004,
                "sample {j}: {s}"
            );
        }
        // A block and the look-ahead of the filter were taken from what was
        // there; the look-ahead is still in hand.
        assert_eq!(rig.playback.depth(), TARGET - 512 + 32);
        assert!(rig.max_step < 0.012, "a click: {}", rig.max_step);
    }

    #[test]
    fn it_plays_the_tone_and_keeps_its_depth() {
        let mut rig = Rig::new(60, BLOCK);
        // Up to five ms of random extra delay: some packets slip into the next
        // period, and others arrive early instead.
        rig.link.spread = 240.0;
        rig.until_playing();
        // Ten seconds for the loop to settle.
        for _ in 0..1_000 {
            assert!(rig.step());
        }
        rig.step_per_output_since();
        let (mut low, mut high) = (u64::MAX, 0);
        for _ in 0..6_000 {
            assert!(rig.step());
            let depth = rig.playback.depth();
            low = low.min(depth);
            high = high.max(depth);
        }
        assert_eq!(get(&counters(&rig).underruns), 0);
        // What is left after a block is the target, less the block that was
        // just taken, give or take a packet that arrived early or late.
        assert!(low >= 2_400 - PACKET - 2, "{low}..{high}");
        assert!(high <= 2_400 + PACKET + 2, "{low}..{high}");
        // And the clocks being alike, it plays at the identity ratio. The
        // ratio in use moves with every packet that is early or late, so
        // what is measured is what was played over a minute: as many input
        // frames as output frames, give or take the odd packet that the
        // buffer holds more of at one end of the minute than at the other.
        let ratio = rig.step_per_output_since();
        assert!((ratio - 1.0).abs() < 1.5e-4, "{ratio}");
        assert!(rig.max_step < 0.012, "a click: {}", rig.max_step);
    }

    #[test]
    fn a_device_at_another_rate_plays_the_same_stream() {
        // A card that plays at 44.1 kHz pulls the stream down a little; one at
        // 96 kHz spreads it over twice as many frames. Either way the buffer
        // holds the same amount of the sender's audio, and the same tone comes
        // out, only sampled at the rate of the device.
        for rate in [44_100u32, 96_000] {
            // Five milliseconds of the device, which is at most one block.
            let block = (rate as usize / 200).max(1);
            let mut rig = Rig::at_rate(60, block, rate);
            rig.link.spread = 96.0;
            rig.until_playing();
            // Ten seconds for the loop to settle.
            for _ in 0..2_000 {
                assert!(rig.step(), "{rate}");
            }
            rig.step_per_output_since();
            let (mut low, mut high) = (u64::MAX, 0);
            for _ in 0..6_000 {
                assert!(rig.step(), "{rate}");
                let depth = rig.playback.depth();
                low = low.min(depth);
                high = high.max(depth);
            }
            assert_eq!(get(&counters(&rig).underruns), 0, "{rate}");
            // The target, less the block that was just taken.
            let wire = (block as f64 * SAMPLE_RATE as f64 / rate as f64) as u64;
            let steady = TARGET - wire;
            assert!(low >= steady - PACKET - 4, "{rate}: {low}..{high}");
            assert!(high <= steady + PACKET + 4, "{rate}: {low}..{high}");
            // What it takes from the buffer per output frame is the ratio of
            // the two rates.
            let nominal = SAMPLE_RATE as f64 / rate as f64;
            let mean = rig.step_per_output_since();
            assert!(
                (mean - nominal).abs() < 1.5e-4 * nominal,
                "{rate}: {mean} vs {nominal}"
            );
            assert!(rig.max_step < 0.012, "{rate}: a click: {}", rig.max_step);
        }
    }

    #[test]
    fn a_device_that_changes_rate_keeps_the_stream() {
        // The device is swapped while the stream runs, as when a headset is
        // unplugged and another is used instead. What is buffered is kept, and
        // the depth comes back to the target on the new device.
        let mut rig = Rig::new(60, BLOCK);
        rig.link.spread = 96.0;
        rig.until_playing();
        for _ in 0..2_000 {
            assert!(rig.step());
        }
        // The receiver lets the old device go and opens one at another rate.
        rig.playback.suspend();
        rig.step_per_output_since();
        rig.playback.set_rate(44_100);
        rig.rate = 44_100.0;
        rig.prev = None;

        // A few periods to come back to the target on the new device.
        for _ in 0..200 {
            rig.step();
        }
        rig.step_per_output_since();
        let (mut low, mut high) = (u64::MAX, 0);
        for _ in 0..6_000 {
            assert!(rig.step());
            let depth = rig.playback.depth();
            low = low.min(depth);
            high = high.max(depth);
        }
        assert_eq!(get(&counters(&rig).underruns), 0);
        // The target, less the block that was just taken on the new device.
        let wire = (BLOCK as f64 * SAMPLE_RATE as f64 / 44_100.0) as u64;
        let steady = TARGET - wire;
        assert!(low >= steady - PACKET - 8, "{low}..{high}");
        assert!(high <= steady + PACKET + 8, "{low}..{high}");
        // And it plays at the new device's rate.
        let nominal = SAMPLE_RATE as f64 / 44_100.0;
        let mean = rig.step_per_output_since();
        assert!(
            (mean - nominal).abs() < 1.5e-4 * nominal,
            "{mean} vs {nominal}"
        );
        assert!(rig.max_step < 0.05, "a click: {}", rig.max_step);
    }

    #[test]
    fn it_runs_dry_when_the_sender_stops_and_comes_back_at_the_target_depth() {
        let mut rig = Rig::new(60, BLOCK);
        rig.until_playing();
        for _ in 0..30 {
            assert!(rig.step());
        }
        // The sender falls silent.
        rig.link.on = false;
        let mut played = 0;
        while rig.step() {
            played += 1;
            assert!(played < 20, "never ran dry");
        }
        // A target depth lasts five more blocks; then the buffer runs dry once
        // and the output fades out to nothing. What the filter still had in
        // hand at that point is the last that was played.
        assert_eq!(played, 5);
        let last = next_sample(&rig.playback) - rig.playback.ratio();
        assert_eq!(get(&counters(&rig).underruns), 1);
        // The block that ran dry is the fade-out of what was playing.
        assert!(rig.out[..2 * FADE].iter().any(|&s| s != 0.0));
        assert!(rig.out[2 * FADE..].iter().all(|&s| s == 0.0));
        assert!(rig.max_step < 0.012, "a click: {}", rig.max_step);
        // The sender comes back on the same timeline.
        rig.link.on = true;
        rig.until_playing();
        // It starts again a target depth behind the stream. That is never
        // behind where it stopped, so nothing is played twice, and at most a
        // target depth ahead of it.
        let resumed = next_sample(&rig.playback) - BLOCK as f64;
        let gap = resumed - last;
        assert!(gap >= 0.0 && gap < TARGET as f64, "{gap}");
        let behind = rig.playback.reader.headline().frontier as f64 - resumed;
        assert!((behind - TARGET as f64).abs() < 1.0, "{behind}");
        for _ in 0..20 {
            assert!(rig.step());
        }
        assert!(rig.max_step < 0.012, "a click: {}", rig.max_step);
    }

    #[test]
    fn a_thirty_minute_pause_comes_back_at_the_target_depth() {
        let mut rig = Rig::new(60, BLOCK);
        rig.until_playing();
        for _ in 0..30 {
            assert!(rig.step());
        }
        rig.link.on = false;
        // Thirty minutes of virtual receiver time with no packets. The output
        // fades out, one underrun is counted, and then the player idles.
        for _ in 0..180_000 {
            rig.step();
        }
        assert!(rig.playback.is_idle());
        assert_eq!(get(&counters(&rig).underruns), 1);
        assert_eq!(get(&counters(&rig).epochs), 1);

        rig.link.on = true;
        rig.until_playing();
        // The same stream resumes; the old audio was not replayed, and the
        // prebuffer is the configured target again.
        assert_eq!(get(&counters(&rig).underruns), 1);
        assert_eq!(get(&counters(&rig).epochs), 1);
        let behind = rig.playback.reader.headline().frontier as f64
            - (next_sample(&rig.playback) - BLOCK as f64);
        assert!((behind - TARGET as f64).abs() < 2.0, "{behind}");
        for _ in 0..20 {
            assert!(rig.step());
        }
        assert!(rig.max_step < 0.012, "a click: {}", rig.max_step);
    }

    #[test]
    fn a_receiver_that_starts_after_the_sender_catches_up() {
        let mut rig = Rig::new(60, BLOCK);
        // One second of packets arrives before the render thread starts. The
        // ring holds only its bounded window; the rest is dropped, not queued.
        for _ in 0..100 {
            rig.link.run(BLOCK as f64);
        }
        assert!(get(&counters(&rig).rx_full) > 0);
        rig.until_playing();
        assert_eq!(get(&counters(&rig).underruns), 0);
        assert_eq!(get(&counters(&rig).epochs), 1);
        assert!(rig.playback.depth() <= TARGET + 2 * PACKET);
        for _ in 0..50 {
            assert!(rig.step());
        }
        assert!(rig.max_step < 0.012, "a click: {}", rig.max_step);
    }

    #[test]
    fn it_goes_idle_after_a_second_of_silence() {
        let mut rig = Rig::new(60, BLOCK);
        rig.until_playing();
        rig.link.on = false;
        let mut silent = 0;
        while !rig.playback.is_idle() {
            if !rig.step() {
                silent += 1;
            }
            assert!(silent <= 100, "never went idle");
        }
        // The block that ran dry and ninety-nine more: a second to the frame.
        assert_eq!(silent, 100);
        // The first packet after that brings it straight back.
        rig.link.on = true;
        rig.step();
        assert!(!rig.playback.is_idle());
        rig.until_playing();
        assert_eq!(get(&counters(&rig).underruns), 1);
    }

    #[test]
    fn it_follows_a_new_sender() {
        let mut rig = Rig::new(60, BLOCK);
        rig.until_playing();
        for _ in 0..30 {
            assert!(rig.step());
        }
        // The sender restarts: another stream, from frame zero. The old stream
        // is left where it is, and the new one fills the buffer from its start.
        rig.link.restart();
        assert_eq!(rig.until_playing(), 6);
        for _ in 0..50 {
            assert!(rig.step());
        }
        assert_eq!(get(&counters(&rig).epochs), 2);
        assert_eq!(get(&counters(&rig).underruns), 0);
        assert_eq!(get(&counters(&rig).rx_late), 0);
        assert!(rig.max_step < 0.012, "a click: {}", rig.max_step);
    }

    #[test]
    fn it_catches_up_in_one_step_after_a_stall() {
        let mut rig = Rig::new(60, BLOCK);
        rig.until_playing();
        for _ in 0..30 {
            assert!(rig.step());
        }
        // The receiver stops rendering for 300 ms while the sender goes on.
        // Every packet still fits in the ring.
        for _ in 0..30 {
            rig.link.run(BLOCK as f64);
        }
        assert!(rig.playback.depth() > TARGET + 200 * 48);
        // One step, with a crossfade rather than a dropout.
        assert!(rig.step());
        assert_eq!(get(&counters(&rig).resyncs), 1);
        assert_eq!(rig.playback.depth(), TARGET - 512 + 32);
        assert_eq!(get(&counters(&rig).underruns), 0);
        assert_eq!(get(&counters(&rig).rx_full), 0);
        for _ in 0..50 {
            assert!(rig.step());
        }
        assert!(rig.max_step < 0.012, "a click: {}", rig.max_step);
    }

    #[test]
    fn a_long_stall_ends_in_silence_then_live_audio_never_stale_audio() {
        let mut rig = Rig::new(60, BLOCK);
        rig.until_playing();
        for _ in 0..30 {
            assert!(rig.step());
        }
        // The receiver stops rendering for a second. The ring holds a little
        // over half a second, so the packets beyond that are dropped.
        for _ in 0..100 {
            rig.link.run(BLOCK as f64);
        }
        assert!(get(&counters(&rig).rx_full) > 50);
        assert!(rig.step());
        assert_eq!(get(&counters(&rig).resyncs), 1);
        // The jump lands in the dropped range. Its slots hold audio from an
        // earlier lap of the ring: that must come out as silence, never as
        // the old audio.
        let mut silent = 0;
        for _ in 0..20 {
            assert!(rig.step());
            if rig.out.iter().all(|&s| s == 0.0) {
                silent += 1;
            } else {
                break;
            }
        }
        // A target depth behind the frontier, less the block just taken.
        assert!((3..=6).contains(&silent), "{silent}");
        assert!(get(&counters(&rig).hole_frames) > 1_500);
        // From the first packet that was in time on, it is the tone again.
        for _ in 0..50 {
            assert!(rig.step());
        }
        assert_eq!(get(&counters(&rig).underruns), 0);
        assert!(rig.max_step < 0.05, "a click: {}", rig.max_step);
    }

    #[test]
    fn lost_packets_leave_gaps_and_nothing_worse() {
        let mut rig = Rig::new(60, BLOCK);
        rig.link.loss = 0.2;
        rig.until_playing();
        let mut played = 0;
        for _ in 0..600 {
            played += rig.step() as usize;
        }
        // Loss does not dry the buffer out: the timeline moves on all the same.
        assert_eq!(played, 600);
        assert_eq!(get(&counters(&rig).underruns), 0);
        assert!(get(&counters(&rig).hole_frames) > 20 * PACKET);
        assert!(rig.max_step < 0.05, "a click: {}", rig.max_step);
    }

    #[test]
    fn a_sender_on_another_clock_is_kept_at_the_target_depth() {
        for rate in [1.0 + 300e-6, 1.0 - 300e-6] {
            let mut rig = Rig::new(60, BLOCK);
            rig.link.rate = rate;
            // Six ms of extra delay at most, and a packet in a hundred lost.
            rig.link.spread = 288.0;
            rig.link.loss = 0.01;
            rig.until_playing();
            // Ten seconds for the loop to find the other clock.
            for _ in 0..1_000 {
                assert!(rig.step(), "{rate}: ran dry");
            }
            rig.step_per_output_since();
            let (mut low, mut high) = (u64::MAX, 0);
            let mut mean_depth = 0f64;
            for _ in 0..6_000 {
                assert!(rig.step(), "{rate}: ran dry");
                let depth = rig.playback.depth();
                low = low.min(depth);
                high = high.max(depth);
                mean_depth += depth as f64;
            }
            assert_eq!(get(&counters(&rig).underruns), 0);
            // With this much jitter a whole period can go by without a packet
            // at the wrong phase of the sender's clock, so the depth swings
            // by 20 ms either way. That is the wire, not the loop: it stays
            // near the same mean the minute through.
            let mean = mean_depth / 6_000.0;
            assert!(
                low > 1_100 && high < 3_700 && (2_200.0..=2_600.0).contains(&mean),
                "{rate}: {low}..{high}, mean {mean}"
            );
            // And over a minute, it plays at the sender's rate.
            let ratio = rig.step_per_output_since();
            assert!((ratio - rate).abs() < 1.5e-4, "{rate}: {ratio}");
            assert!(rig.max_step < 0.05, "a click: {}", rig.max_step);
        }
    }

    #[test]
    fn small_blocks_work_the_same() {
        let mut rig = Rig::new(60, 160);
        rig.link.spread = 96.0;
        // Periods of 160 frames: the target is full after eighteen of them.
        assert_eq!(rig.until_playing(), 18);
        // Ten seconds, then a minute, as above.
        for _ in 0..3_000 {
            assert!(rig.step());
        }
        rig.step_per_output_since();
        let mut low = u64::MAX;
        let mut high = 0;
        for _ in 0..18_000 {
            assert!(rig.step());
            let depth = rig.playback.depth();
            low = low.min(depth);
            high = high.max(depth);
        }
        assert_eq!(get(&counters(&rig).underruns), 0);
        // What is left after a block of 160, as above.
        assert!(
            low >= TARGET - 160 + 32 - PACKET && high <= TARGET - 160 + 32 + PACKET + 2,
            "{low}..{high}"
        );
        let ratio = rig.step_per_output_since();
        assert!((ratio - 1.0).abs() < 1.5e-4, "{ratio}");
        assert!(rig.max_step < 0.012, "a click: {}", rig.max_step);
    }

    #[test]
    fn the_gain_is_applied() {
        let mut rig = Rig::new(60, BLOCK);
        rig.until_playing();
        rig.link.run(BLOCK as f64);
        let from = next_sample(&rig.playback);
        rig.playback.render(BLOCK, &mut rig.out, 0.25);
        for j in (FADE..BLOCK).step_by(7) {
            let s = rig.out[2 * j];
            assert!(
                (s - 0.25 * tone(from + j as f64)).abs() < 0.002,
                "sample {j}: {s}"
            );
        }
    }

    /// Five minutes of virtual time with real resampling, against a sender on
    /// another clock. A few seconds in a release build, a quarter of a minute
    /// or so in a debug one.
    #[test]
    fn five_minutes_of_drift_jitter_loss_and_stalls_stays_stable() {
        let mut rig = Rig::new(60, BLOCK);
        rig.link.rate = 1.0 + 250e-6;
        rig.link.spread = 96.0;
        rig.link.loss = 0.005;
        rig.until_playing();
        rig.step_per_output_since();
        let (mut low, mut high) = (u64::MAX, 0);
        for minute in 0..5 {
            // Once a minute the wire holds everything back for 40 ms.
            rig.link.delay = 96.0 + 40.0 * 48.0;
            for _ in 0..4 {
                assert!(rig.step(), "ran dry in minute {minute}");
            }
            rig.link.delay = 96.0;
            for _ in 4..6_000 {
                assert!(rig.step(), "ran dry in minute {minute}");
                let depth = rig.playback.depth();
                low = low.min(depth);
                high = high.max(depth);
            }
        }
        assert_eq!(get(&counters(&rig).underruns), 0);
        assert_eq!(get(&counters(&rig).resyncs), 0);
        // The stalls take 40 ms out of the buffer and put it back at once.
        assert!(low > 2_400 - 40 * 48 - 300, "{low}");
        assert!(high < 2_400 + 40 * 48 + 300, "{high}");
        // Five minutes is 14 million frames. What was played matches the
        // sender's clock to within a few dozen parts per million, drift as
        // well as jitter.
        let ratio = rig.step_per_output_since();
        assert!((ratio - 1.00025).abs() < 5e-5, "{ratio}");
        assert!(rig.max_step < 0.05, "a click: {}", rig.max_step);
    }

    /// Two hours of virtual time at one clock offset. Returns the depth range,
    /// the ratio actually played, and the two failure counters.
    fn two_hour_run(offset: f64) -> (u64, u64, f64, u64, u64, f32) {
        let mut rig = Rig::new(60, BLOCK);
        rig.link.rate = 1.0 + offset;
        rig.link.spread = 96.0;
        rig.link.loss = 0.005;
        rig.until_playing();
        rig.step_per_output_since();
        let (mut low, mut high) = (u64::MAX, 0);
        for minute in 0..120 {
            // Once a minute the wire holds everything back for 40 ms.
            rig.link.delay = 96.0 + 40.0 * 48.0;
            for _ in 0..4 {
                assert!(rig.step(), "{offset}: ran dry in minute {minute}");
            }
            rig.link.delay = 96.0;
            for _ in 4..6_000 {
                assert!(rig.step(), "{offset}: ran dry in minute {minute}");
                let depth = rig.playback.depth();
                low = low.min(depth);
                high = high.max(depth);
            }
        }
        (
            low,
            high,
            rig.step_per_output_since(),
            get(&counters(&rig).underruns),
            get(&counters(&rig).resyncs),
            rig.max_step,
        )
    }

    /// The long simulation is deliberately ignored in the ordinary test run.
    /// Run it with
    /// `cargo test --release --lib two_hours -- --ignored --nocapture`.
    #[test]
    #[ignore = "two-hour virtual timeline; run explicitly with --release"]
    fn two_hours_at_every_clock_offset_stays_stable() {
        for offset in [0.0, 100e-6, -100e-6, 500e-6, -500e-6] {
            let (low, high, ratio, underruns, resyncs, max_step) = two_hour_run(offset);
            let ppm = offset * 1e6;
            println!(
                "{ppm:+.0} ppm: depth {low}..{high}, ratio {ratio:.7}, \
                 underruns {underruns}, resyncs {resyncs}, max step {max_step:.5}"
            );
            assert_eq!(underruns, 0, "{offset}: underruns");
            assert_eq!(resyncs, 0, "{offset}: resyncs");
            assert!(low > 2_400 - 40 * 48 - 400, "{offset}: {low}");
            assert!(high < 2_400 + 40 * 48 + 400, "{offset}: {high}");
            assert!((ratio - (1.0 + offset)).abs() < 5e-5, "{offset}: {ratio}");
            assert!(max_step < 0.05, "{offset}: a click: {max_step}");
        }
    }
}
