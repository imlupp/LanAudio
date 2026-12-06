//! Jitter buffer: a bounded ring of audio frames indexed by their position on
//! the sender's timeline.
//!
//! The writer (the socket thread) drops each packet's frames straight into the
//! slot their position maps to, so a packet that arrives late lands where it
//! belongs as long as the reader has not got there yet. The reader (the render
//! thread) reads forward from its own position and publishes it, which is what
//! bounds the writer: a packet is only written above the reader's position,
//! and within one ring length of it.
//!
//! Validity is one bit per frame. The bit is set after the frame is written,
//! and cleared when the timeline passes a frame that did not arrive, so a hole
//! reads as silence, never as stale audio from an earlier lap of the ring.
//!
//! Clearing can only reach as far as the reader's window. A packet that is
//! too far ahead is dropped and its region left as it is, and its slots may
//! still hold an earlier lap. So the writer also publishes how far it has got
//! preparing the ring, and the reader takes everything from there on as a
//! hole, whatever the bits say.
//!
//! Everything is atomics and preallocated: no lock, no allocation after
//! construction, no unsafe.

use std::sync::Arc;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};

use crate::network::protocol::{self, PacketHeader, SeqEvent, SeqTracker};
use crate::stats::Counters;

/// Frames a packet holds at most.
pub const MAX_BLOCK: u64 = protocol::MAX_PAYLOAD_FRAMES as u64;
/// Frames the reader may read past its position in one go. The writer keeps
/// that much spare beyond the ring, so the reader never has a slot pulled out
/// from under it while it reads.
pub const PEEK: u64 = 2048;

struct Shared {
    /// Interleaved stereo frames, the left sample in the low half.
    samples: Box<[AtomicU32]>,
    /// One bit per frame, set once the frame holds data for its position.
    valid: Box<[AtomicU64]>,
    /// Frames of storage. A multiple of 64.
    len: u64,
    /// First position past everything stored or given up on.
    frontier: AtomicU64,
    /// First position that has not been written or cleared in this lap of
    /// the ring. Everything below it, back to one ring length, is settled.
    ready: AtomicU64,
    /// Where the current timeline starts.
    base: AtomicU64,
    /// Bumped whenever the timeline restarts.
    epoch: AtomicU32,
    /// The reader's position, in the coordinates of `reader_epoch`.
    read_pos: AtomicU64,
    /// `u32::MAX` until the reader has picked up the writer's timeline.
    reader_epoch: AtomicU32,
}

/// The timeline as the writer publishes it, read at one instant.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Timeline {
    pub epoch: u32,
    /// First position past everything stored or given up on.
    pub frontier: u64,
    /// Position the timeline starts at.
    pub base: u64,
}

/// Build a ring that keeps `ring_frames` past the reader's position.
pub fn new(ring_frames: u64, counters: Arc<Counters>) -> (Writer, Reader) {
    let len = (ring_frames + PEEK).div_ceil(64) * 64;
    assert!(len >= PEEK + 2 * MAX_BLOCK, "ring too small");
    let shared = Arc::new(Shared {
        samples: (0..len).map(|_| AtomicU32::new(0)).collect(),
        valid: (0..len / 64).map(|_| AtomicU64::new(0)).collect(),
        len,
        frontier: AtomicU64::new(0),
        ready: AtomicU64::new(0),
        base: AtomicU64::new(0),
        epoch: AtomicU32::new(0),
        read_pos: AtomicU64::new(0),
        reader_epoch: AtomicU32::new(u32::MAX),
    });
    (
        Writer {
            shared: shared.clone(),
            counters,
            stream_id: 0,
            seq: SeqTracker::new(),
            frontier: 0,
            ready: 0,
            stored: 0,
            lost_before: 0,
            base: 0,
            epoch: 0,
        },
        Reader {
            shared,
            read_pos: 0,
            epoch: 0,
        },
    )
}

/// The socket side.
pub struct Writer {
    shared: Arc<Shared>,
    counters: Arc<Counters>,
    stream_id: u32,
    seq: SeqTracker,
    /// The writer's copy of the frontier.
    frontier: u64,
    /// The writer's copy of the ready mark.
    ready: u64,
    /// Frames put into the current timeline, from its base on.
    stored: u64,
    /// Frames missing from the timelines before the current one.
    lost_before: u64,
    /// Where the current timeline starts.
    base: u64,
    epoch: u32,
}

impl Writer {
    /// Put a verified packet in the ring. Packets may come in any order.
    pub fn push(&mut self, hdr: &PacketHeader, payload: &[u8]) {
        let frames = (hdr.frames as u64)
            .min(MAX_BLOCK)
            .min((payload.len() / 4) as u64);
        let p = hdr.frame_pos;
        let end = p.saturating_add(frames);
        let len = self.shared.len;

        // Another stream means the sender started over. Stream ids are random
        // per sender start, so that is all it takes; a packet that is merely
        // very late or very far ahead stays on the same timeline.
        if hdr.stream_id != self.stream_id {
            self.begin(hdr.stream_id, p);
        }

        let c = &self.counters;
        c.rx_packets.fetch_add(1, Ordering::Relaxed);
        c.rx_bytes
            .fetch_add(payload.len() as u64, Ordering::Relaxed);
        match self.seq.observe(hdr.seq) {
            SeqEvent::Duplicate | SeqEvent::TooOld => {
                c.rx_duplicates.fetch_add(1, Ordering::Relaxed);
                return;
            }
            SeqEvent::Reordered => {
                c.rx_reordered.fetch_add(1, Ordering::Relaxed);
            }
            _ => {}
        }

        let old = self.frontier;
        // The reader's position is only meaningful once it has picked up this
        // timeline. Until then the window starts at the base.
        let read = (self.shared.reader_epoch.load(Ordering::Acquire) == self.epoch)
            .then(|| self.shared.read_pos.load(Ordering::Acquire));
        let window = read.unwrap_or(self.base);
        // Already played, or so far back that its slot may hold newer data.
        let behind = read.is_some_and(|read| end <= read) || self.frontier.saturating_sub(p) > len;
        // Further ahead than the reader has room for.
        let ahead = end > window.saturating_add(len);
        let dropped = behind || ahead;
        if dropped {
            let counter = if behind { &c.rx_late } else { &c.rx_full };
            counter.fetch_add(1, Ordering::Relaxed);
        } else {
            // What lies between the settled range and this packet did not
            // arrive in time. Its slots may be left over from an earlier lap,
            // so they are cleared before the reader is let past them.
            if p > self.ready {
                self.clear(self.ready, p);
            }
            self.write(p, payload, frames);
            self.stored += frames.saturating_sub(self.base.saturating_sub(p));
            if end > self.ready {
                self.ready = end;
                self.shared.ready.store(end, Ordering::Release);
            }
            if end <= old {
                c.rx_repaired.fetch_add(1, Ordering::Relaxed);
                c.repaired_frames
                    .fetch_add(old.saturating_sub(p).min(frames), Ordering::Relaxed);
            }
        }

        if end > old {
            self.frontier = end;
            self.shared.frontier.store(end, Ordering::Release);
        }
        // What is missing from the stream is how far its timeline has moved
        // on, less what was put in. Counted this way, a packet that arrives
        // out of order is never lost, not even for a moment.
        let span = self.frontier.saturating_sub(self.base);
        let lost = self.lost_before + span - self.stored.min(span);
        c.lost_frames.store(lost, Ordering::Relaxed);
    }

    /// Start a new timeline at `base`. Everything in the ring is void.
    fn begin(&mut self, stream_id: u32, base: u64) {
        for word in &self.shared.valid {
            word.store(0, Ordering::Relaxed);
        }
        self.seq.reset();
        self.stream_id = stream_id;
        self.frontier = base;
        self.ready = base;
        self.stored = 0;
        // Nothing more will arrive for the timeline that is closing, so its
        // count as published is final.
        self.lost_before = self.counters.lost_frames.load(Ordering::Relaxed);
        self.base = base;
        self.epoch = self.epoch.wrapping_add(1);
        // The reader picks up the new epoch and reads the frontier and the
        // base after it, so they go first.
        self.shared.frontier.store(base, Ordering::Release);
        self.shared.base.store(base, Ordering::Release);
        self.shared.ready.store(base, Ordering::Release);
        self.shared.epoch.store(self.epoch, Ordering::Release);
        self.counters.epochs.fetch_add(1, Ordering::Relaxed);
    }

    fn write(&self, p: u64, payload: &[u8], frames: u64) {
        let len = self.shared.len as usize;
        let start = (p % len as u64) as usize;
        let first = (start + frames as usize).min(len);
        let mut bytes = payload.as_chunks::<4>().0.iter();
        for slot in &self.shared.samples[start..first] {
            let b = bytes.next().unwrap();
            slot.store(u32::from_le_bytes(*b), Ordering::Relaxed);
        }
        for slot in &self.shared.samples[..start + frames as usize - first] {
            let b = bytes.next().unwrap();
            slot.store(u32::from_le_bytes(*b), Ordering::Relaxed);
        }
        // Publishing the bits makes the samples visible.
        self.mark(start, start + frames as usize, |word, mask| {
            word.fetch_or(mask, Ordering::Release);
        });
    }

    /// Clear every frame in `[a, b)`, however long that is.
    fn clear(&self, a: u64, b: u64) {
        if b - a >= self.shared.len {
            // More than a lap: every slot, once.
            for word in &self.shared.valid {
                word.store(0, Ordering::Relaxed);
            }
            return;
        }
        let start = (a % self.shared.len) as usize;
        self.mark(start, start + (b - a) as usize, |word, mask| {
            word.fetch_and(!mask, Ordering::Relaxed);
        });
    }

    /// Call `f` on every bitmap word that the frame range touches. The range
    /// starts at a slot and wraps around the ring at most once.
    fn mark(&self, start: usize, end: usize, f: impl Fn(&AtomicU64, u64)) {
        let len = self.shared.len as usize;
        let mut pos = start;
        let mut left = end - start;
        while left > 0 {
            let run = left.min(len - pos);
            let lo = pos % 64;
            let bits = run.min(64 - lo);
            f(&self.shared.valid[pos / 64], u64::MAX >> (64 - bits) << lo);
            pos = (pos + bits) % len;
            left -= bits;
        }
    }
}

/// The render side.
pub struct Reader {
    shared: Arc<Shared>,
    read_pos: u64,
    epoch: u32,
}

impl Reader {
    /// The timeline as published now: its epoch, its frontier and its base.
    pub fn headline(&self) -> Timeline {
        let epoch = self.shared.epoch.load(Ordering::Acquire);
        Timeline {
            epoch,
            frontier: self.shared.frontier.load(Ordering::Acquire),
            base: self.shared.base.load(Ordering::Acquire),
        }
    }

    /// The epoch the reader is on.
    pub fn epoch(&self) -> u32 {
        self.epoch
    }

    pub fn read_pos(&self) -> u64 {
        self.read_pos
    }

    /// Move to a position on the given timeline, whatever epoch it is.
    /// Publishing it is what lets the writer reuse the frames before it.
    pub fn seek(&mut self, epoch: u32, pos: u64) {
        self.epoch = epoch;
        self.read_pos = pos;
        self.publish();
    }

    fn publish(&self) {
        // Position first: once the writer sees the epoch, it must find a
        // position that belongs to it.
        self.shared.read_pos.store(self.read_pos, Ordering::Release);
        self.shared
            .reader_epoch
            .store(self.epoch, Ordering::Release);
    }

    /// Copy `frames` frames from the reader's position into interleaved
    /// stereo. The caller makes sure they lie below the frontier. Frames that
    /// did not arrive are zeros, and so is everything the writer has not
    /// settled in this lap of the ring. Returns how many frames hold audio.
    pub fn read(&self, frames: usize, out: &mut [f32]) -> usize {
        debug_assert!(frames <= PEEK as usize);
        let len = self.shared.len;
        // Loaded first: a packet that arrives from here on is not counted on,
        // whatever bits the loop below may already see.
        let ready = self.shared.ready.load(Ordering::Acquire);
        let settled = ready.saturating_sub(len)..ready;
        let out = &mut out[..frames * 2];
        let mut valid = 0;
        for (k, o) in out.as_chunks_mut::<2>().0.iter_mut().enumerate() {
            let pos = self.read_pos + k as u64;
            let idx = (pos % len) as usize;
            // The bit is loaded before the sample it stands for.
            let bit = self.shared.valid[idx / 64].load(Ordering::Acquire) >> (idx % 64) & 1;
            let (l, r) = if bit == 1 && settled.contains(&pos) {
                let v = self.shared.samples[idx].load(Ordering::Relaxed);
                valid += 1;
                (v as u16 as i16 as i32, (v >> 16) as u16 as i16 as i32)
            } else {
                (0, 0)
            };
            o[0] = l as f32 * (1.0 / 32768.0);
            o[1] = r as f32 * (1.0 / 32768.0);
        }
        valid
    }

    /// Step over `frames` frames that were read.
    pub fn advance(&mut self, frames: u64) {
        self.read_pos += frames;
        self.publish();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Each test frame carries its position, plus one so that no frame is zero.
    fn code(pos: u64) -> u32 {
        (pos as u32).wrapping_add(1)
    }

    fn packet(stream_id: u32, seq: u32, pos: u64, frames: u16) -> (PacketHeader, Vec<u8>) {
        let hdr = PacketHeader {
            stream_id,
            seq,
            frame_pos: pos,
            frames,
        };
        let payload: Vec<u8> = (pos..pos + frames as u64)
            .flat_map(|p| code(p).to_le_bytes())
            .collect();
        let mut datagram = vec![0u8; protocol::datagram_len(payload.len())];
        let n = protocol::encode(&mut datagram, &hdr, &payload);
        datagram.truncate(n);
        let (hdr, payload) = protocol::decode(&datagram).unwrap();
        (hdr, payload.to_vec())
    }

    fn value(l: f32, r: f32) -> u32 {
        (l * 32768.0) as i32 as u16 as u32 | ((r * 32768.0) as i32 as u16 as u32) << 16
    }

    fn push(w: &mut Writer, seq: u32, pos: u64, frames: u16) {
        let (hdr, payload) = packet(7, seq, pos, frames);
        w.push(&hdr, &payload);
    }

    /// Read what is available down to `keep` frames and check every frame.
    fn drain(r: &mut Reader, frontier: u64, keep: u64, buf: &mut [f32]) -> (u64, u64) {
        let mut good = 0;
        let mut holes = 0;
        while frontier - r.read_pos() > keep {
            let n = (frontier - r.read_pos() - keep).min(500) as usize;
            let valid = r.read(n, buf);
            let mut seen = 0;
            for k in 0..n {
                let v = value(buf[2 * k], buf[2 * k + 1]);
                if v == 0 {
                    holes += 1;
                } else {
                    assert_eq!(v, code(r.read_pos() + k as u64), "frame moved");
                    seen += 1;
                }
            }
            assert_eq!(seen, valid);
            good += valid as u64;
            r.advance(n as u64);
        }
        (good, holes)
    }

    #[test]
    fn in_order_packets_read_back_untouched() {
        let (mut w, mut r) = new(48_000, Arc::new(Counters::default()));
        let mut buf = vec![0.0; 2 * 700];
        push(&mut w, 0, 0, 240);
        r.seek(r.headline().epoch, 0);
        // Eight laps of the ring.
        for (i, pos) in (240..2_000_000u64).step_by(240).enumerate() {
            let frontier = r.headline().frontier;
            let (_, holes) = drain(&mut r, frontier, 1_000, &mut buf);
            assert_eq!(holes, 0, "hole at {pos}");
            push(&mut w, i as u32 + 1, pos, 240);
        }
        let frontier = r.headline().frontier;
        let (good, holes) = drain(&mut r, frontier, 0, &mut buf);
        assert_eq!(holes, 0);
        assert_eq!(r.read_pos(), frontier);
        assert_eq!(good, 1_240);
    }

    #[test]
    fn a_late_packet_lands_in_its_hole() {
        let counters = Arc::new(Counters::default());
        let (mut w, mut r) = new(48_000, counters.clone());
        let mut buf = vec![0.0; 2 * 720];
        // Packets 1 and 2 come after 3.
        push(&mut w, 0, 0, 240);
        r.seek(r.headline().epoch, 0);
        push(&mut w, 3, 960, 240);
        assert_eq!(counters.lost_frames.load(Ordering::Relaxed), 720);
        let frontier = r.headline().frontier;
        assert_eq!(frontier, 1_200);
        assert_eq!(r.read(240, &mut buf), 240);
        r.advance(240);
        // The holes read as zeros.
        assert_eq!(r.read(480, &mut buf), 0);
        push(&mut w, 1, 240, 240);
        push(&mut w, 2, 480, 240);
        assert_eq!(counters.rx_repaired.load(Ordering::Relaxed), 2);
        assert_eq!(counters.repaired_frames.load(Ordering::Relaxed), 480);
        // And of what was missing, only the packet that was never sent is
        // still missing: late is not lost.
        assert_eq!(counters.lost_frames.load(Ordering::Relaxed), 240);
        // 240 frames of audio, then the 240 that were never sent.
        assert_eq!(r.read(720, &mut buf), 480);
        for k in 0..720 {
            let want = if k < 480 { code(240 + k as u64) } else { 0 };
            assert_eq!(value(buf[2 * k], buf[2 * k + 1]), want);
        }
        r.advance(720);
        assert_eq!(r.read(240, &mut buf), 240);
        for k in 0..240 {
            assert_eq!(value(buf[2 * k], buf[2 * k + 1]), code(960 + k as u64));
        }
    }

    #[test]
    fn a_packet_after_the_reader_passed_it_is_too_late() {
        let counters = Arc::new(Counters::default());
        let (mut w, mut r) = new(48_000, counters.clone());
        let mut buf = vec![0.0; 2 * 700];
        // 1 and 3 are missing so far.
        push(&mut w, 0, 0, 240);
        r.seek(r.headline().epoch, 0);
        push(&mut w, 2, 480, 240);
        push(&mut w, 4, 960, 240);
        // In time: the reader has not got there yet.
        push(&mut w, 1, 240, 240);
        assert_eq!(counters.rx_late.load(Ordering::Relaxed), 0);
        assert_eq!(counters.rx_repaired.load(Ordering::Relaxed), 1);
        // Too late: the reader is past it.
        r.seek(r.headline().epoch, 960);
        push(&mut w, 3, 720, 240);
        assert_eq!(counters.rx_late.load(Ordering::Relaxed), 1);
        assert_eq!(counters.rx_repaired.load(Ordering::Relaxed), 1);
        assert_eq!(r.read(240, &mut buf), 240);
        for k in 0..240 {
            assert_eq!(value(buf[2 * k], buf[2 * k + 1]), code(960 + k as u64));
        }
    }

    #[test]
    fn holes_do_not_turn_into_stale_audio_on_the_next_lap() {
        // A frame of the previous lap leaves its bit set; the same slot one
        // ring later is lost. It must read as a hole, not as the old frame.
        // 832 frames of ring plus the peek reserve is exactly 12 packets.
        let (mut w, mut r) = new(832, Arc::new(Counters::default()));
        let len = r.shared.len;
        assert_eq!(len, 2_880);
        push(&mut w, 0, 0, 240);
        r.seek(r.headline().epoch, 0);
        // One full lap, written in order.
        for (i, pos) in (240..len).step_by(240).enumerate() {
            push(&mut w, i as u32 + 1, pos, 240);
        }
        let frontier = r.headline().frontier;
        let mut buf = vec![0.0; 2 * 500];
        let (good, holes) = drain(&mut r, frontier, 0, &mut buf);
        assert_eq!((good, holes), (len, 0));
        // Second lap: every other packet is lost.
        for i in 0..12 {
            if i % 2 == 0 {
                push(&mut w, 12 + i, len + i as u64 * 240, 240);
            }
        }
        let frontier = r.headline().frontier;
        // Six packets made it; the five between them are holes. The last odd
        // slot is still ahead of the frontier, waiting.
        let (good, holes) = drain(&mut r, frontier, 0, &mut buf);
        assert_eq!((good, holes), (len / 2, 5 * 240));
    }

    #[test]
    fn a_reader_that_falls_behind_loses_whole_packets_not_pieces() {
        let counters = Arc::new(Counters::default());
        let (mut w, mut r) = new(48_000, counters.clone());
        let mut seq = 0;
        let mut pos = 0;
        push(&mut w, seq, pos, 240);
        r.seek(r.headline().epoch, 0);
        // Fill the ring and keep going while the reader sits still.
        while counters.rx_full.load(Ordering::Relaxed) == 0 {
            assert!(
                pos < 10 * protocol::SAMPLE_RATE as u64,
                "nothing was ever dropped"
            );
            seq += 1;
            pos += 240;
            push(&mut w, seq, pos, 240);
        }
        let frontier = r.headline().frontier;
        // The frontier moves on even for dropped packets.
        assert_eq!(frontier, pos + 240);
        assert_eq!(counters.lost_frames.load(Ordering::Relaxed), 240);
        // Everything the reader can still reach is intact, right up to the
        // packet before the dropped one.
        let mut buf = vec![0.0; 2 * 500];
        let (good, holes) = drain(&mut r, frontier, 1_000, &mut buf);
        assert_eq!(holes, 0);
        assert_eq!(good + 1_000, frontier);
    }

    #[test]
    fn a_new_stream_restarts_the_timeline() {
        let counters = Arc::new(Counters::default());
        let (mut w, mut r) = new(48_000, counters.clone());
        let mut buf = vec![0.0; 2 * 700];
        push(&mut w, 0, 100_000, 240);
        push(&mut w, 1, 100_240, 240);
        let epoch = r.headline().epoch;
        r.seek(epoch, 100_480);
        // The same stream never starts over, whatever a packet claims: an old
        // sequence number is something that was sent before.
        push(&mut w, 0, 0, 240);
        assert_eq!(r.headline().epoch, epoch);
        assert_eq!(counters.rx_duplicates.load(Ordering::Relaxed), 1);
        // Another stream id: the sender started again. It picks a new id at
        // every start.
        let (hdr, payload) = packet(9, 0, 50, 120);
        w.push(&hdr, &payload);
        assert_ne!(r.headline().epoch, epoch);
        assert_eq!(counters.epochs.load(Ordering::Relaxed), 2);
        let now = r.headline();
        let (epoch, frontier) = (now.epoch, now.frontier);
        assert_eq!(frontier, 170);
        // The reader is still on the old timeline, far ahead: that must not
        // count against the new packets.
        let (hdr, payload) = packet(9, 1, 170, 240);
        w.push(&hdr, &payload);
        assert_eq!(counters.rx_late.load(Ordering::Relaxed), 0);
        r.seek(epoch, 50);
        assert_eq!(r.read(360, &mut buf), 360);
        for k in 0..360 {
            assert_eq!(value(buf[2 * k], buf[2 * k + 1]), code(50 + k as u64));
        }
    }

    #[test]
    fn a_huge_forward_jump_stays_on_the_timeline() {
        // A long network outage leaves a hole, however long. It must not take
        // forever to clear and must not leave stale bits behind.
        let counters = Arc::new(Counters::default());
        let (mut w, mut r) = new(48_000, counters.clone());
        let mut buf = vec![0.0; 2 * 500];
        push(&mut w, 0, 0, 240);
        r.seek(r.headline().epoch, 0);
        let epoch = r.headline().epoch;
        push(&mut w, 1, 1 << 40, 240);
        assert_eq!(r.headline().epoch, epoch);
        let now = r.headline();
        let (epoch, frontier) = (now.epoch, now.frontier);
        assert_eq!(frontier, (1 << 40) + 240);
        r.seek(epoch, frontier);
        push(&mut w, 2, (1 << 40) + 240, 240);
        assert_eq!(r.read(240, &mut buf), 240);
        for k in 0..240 {
            assert_eq!(value(buf[2 * k], buf[2 * k + 1]), code(frontier + k as u64));
        }
        // A packet from before the outage is too old to keep.
        push(&mut w, 3, 240, 240);
        assert_eq!(counters.rx_late.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn duplicates_and_replays_are_ignored() {
        let counters = Arc::new(Counters::default());
        let (mut w, r) = new(48_000, counters.clone());
        push(&mut w, 0, 0, 240);
        push(&mut w, 0, 0, 240);
        push(&mut w, 1, 240, 240);
        push(&mut w, 0, 0, 240);
        assert_eq!(counters.rx_duplicates.load(Ordering::Relaxed), 2);
        assert_eq!(r.headline().frontier, 480);
    }

    #[test]
    fn short_and_odd_packets_find_their_place() {
        let counters = Arc::new(Counters::default());
        let (mut w, mut r) = new(48_000, counters.clone());
        let mut buf = vec![0.0; 2 * 1_000];
        push(&mut w, 0, 0, 1);
        r.seek(r.headline().epoch, 0);
        push(&mut w, 1, 1, 239);
        push(&mut w, 2, 240, 240);
        // 3 (200 frames) comes after 4.
        push(&mut w, 4, 680, 240);
        assert_eq!(counters.lost_frames.load(Ordering::Relaxed), 200);
        push(&mut w, 3, 480, 200);
        let now = r.headline();
        let (epoch, frontier) = (now.epoch, now.frontier);
        assert_eq!(frontier, 920);
        assert_eq!(counters.repaired_frames.load(Ordering::Relaxed), 200);
        r.seek(epoch, 0);
        assert_eq!(r.read(920, &mut buf), 920);
        for k in 0..920 {
            assert_eq!(value(buf[2 * k], buf[2 * k + 1]), code(k as u64));
        }
    }

    /// Push a packet, and say whether the reader can still get to it.
    fn deliver(
        w: &mut Writer,
        r: &mut Reader,
        model: &mut [bool],
        len: u64,
        seq: u32,
        pos: u64,
    ) -> bool {
        let in_time = pos + 240 > r.read_pos()
            && pos + 240 <= r.read_pos() + len
            && w.frontier.saturating_sub(pos) <= len;
        push(w, seq, pos, 240);
        if in_time {
            model[pos as usize..pos as usize + 240].fill(true);
        }
        in_time
    }

    /// A scripted run against a reference model: the model decides, from the
    /// reader's position at the time, whether a packet can be stored, and the
    /// ring must agree frame for frame.
    #[test]
    fn random_loss_and_reorder_matches_the_model() {
        let mut rng = 0x1234_5678u32;
        let mut next = move || {
            rng ^= rng << 13;
            rng ^= rng >> 17;
            rng ^= rng << 5;
            rng
        };
        for &ring in &[1_000u64, 48_000, 100_000] {
            let counters = Arc::new(Counters::default());
            let (mut w, mut r) = new(ring, counters.clone());
            let len = r.shared.len;
            let keep = (ring / 4).max(1);
            // Whether each frame was stored before the reader reached it.
            let mut model: Vec<bool> = Vec::new();
            // Packets held back to be delivered late.
            let mut held: Vec<(u32, u64)> = Vec::new();
            let mut buf = vec![0.0; 2 * 700];
            push(&mut w, 0, 0, 240);
            r.seek(r.headline().epoch, 0);
            model.resize(240, true);
            let mut stored = 240u64;
            for i in 1..4_000u32 {
                let pos = i as u64 * 240;
                model.resize(model.len() + 240, false);
                let fate: u32 = next() % 100;
                if (12..30).contains(&fate) {
                    held.push((i, pos));
                } else if fate >= 30 && deliver(&mut w, &mut r, &mut model, len, i, pos) {
                    stored += 240;
                }
                // Release the oldest held packet half the time.
                if !held.is_empty() && next() % 2 == 0 {
                    let (seq, pos) = held.remove(0);
                    if deliver(&mut w, &mut r, &mut model, len, seq, pos) {
                        stored += 240;
                    }
                }
                let frontier = r.headline().frontier;
                while frontier - r.read_pos() > keep {
                    let n = (frontier - r.read_pos() - keep).min(500) as usize;
                    let from = r.read_pos() as usize;
                    let valid = r.read(n, &mut buf);
                    let expect: usize = model[from..from + n].iter().filter(|m| **m).count();
                    assert_eq!(valid, expect, "ring {ring} at {from}");
                    for k in 0..n {
                        if model[from + k] {
                            assert_eq!(value(buf[2 * k], buf[2 * k + 1]), code((from + k) as u64));
                        }
                    }
                    r.advance(n as u64);
                }
            }
            // Every frame the model says was stored in time was read as audio.
            let frontier = r.headline().frontier;
            while frontier > r.read_pos() {
                let n = (frontier - r.read_pos()).min(500) as usize;
                let from = r.read_pos() as usize;
                let valid = r.read(n, &mut buf);
                let expect: usize = model[from..from + n].iter().filter(|m| **m).count();
                assert_eq!(valid, expect, "ring {ring} at {from}");
                r.advance(n as u64);
            }
            let read: u64 = model.iter().filter(|m| **m).count() as u64;
            assert_eq!(read, stored, "ring {ring}");
            // Nothing was dropped for lack of room with this much in hand.
            assert_eq!(counters.rx_full.load(Ordering::Relaxed), 0, "ring {ring}");
        }
    }

    #[test]
    fn two_threads_agree_on_every_frame() {
        // The writer streams identity frames in bursts, with a reader on
        // another thread that keeps up more or less, over a hundred and
        // fifty laps of the ring. Whatever the reader gets as valid must be
        // the frame of that position, and it must never wait forever.
        let counters = Arc::new(Counters::default());
        let (mut w, mut r) = new(28_800, counters.clone());
        assert_eq!(r.shared.len, 30_848);
        let packets = 20_000u64;
        let total = packets * 240;
        let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let finished = done.clone();
        let writer = std::thread::Builder::new()
            .spawn(move || {
                let mut payload = vec![0u8; 960];
                for i in 0..packets {
                    let pos = i * 240;
                    for (j, b) in payload.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                        b.copy_from_slice(&code(pos + j as u64).to_le_bytes());
                    }
                    w.push(
                        &PacketHeader {
                            stream_id: 1,
                            seq: i as u32,
                            frame_pos: pos,
                            frames: 240,
                        },
                        &payload,
                    );
                    // A burst of fifty packets, then a pause.
                    if i % 50 == 0 {
                        std::thread::sleep(std::time::Duration::from_micros(300));
                    }
                    if i % 97 == 0 {
                        std::thread::yield_now();
                    }
                }
                finished.store(true, Ordering::Release);
            })
            .unwrap();
        // The first packet opens the timeline.
        while r.headline().frontier == 0 {
            std::thread::sleep(std::time::Duration::from_micros(200));
        }
        r.seek(r.headline().epoch, 0);
        let mut buf = vec![0.0; 2 * 2_000];
        let mut checked = 0u64;
        let (mut holes, mut skipped) = (0u64, 0u64);
        loop {
            let now = r.headline();
            let avail = now.frontier.saturating_sub(r.read_pos());
            if avail == 0 {
                if done.load(Ordering::Acquire) {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_micros(200));
                continue;
            }
            if avail > 24_000 {
                // Fallen more than half a second behind, as a render thread
                // that was held up would be: skip to a target depth.
                let to = now.frontier - 24_000;
                skipped += to - r.read_pos();
                r.seek(now.epoch, to);
                continue;
            }
            let n = avail.min(2_000) as usize;
            let valid = r.read(n, &mut buf);
            let mut seen = 0;
            for k in 0..n {
                let v = value(buf[2 * k], buf[2 * k + 1]);
                if v != 0 {
                    assert_eq!(v, code(r.read_pos() + k as u64), "frame corrupted");
                    seen += 1;
                }
            }
            assert_eq!(seen, valid);
            checked += valid as u64;
            holes += (n - valid) as u64;
            r.advance(n as u64);
        }
        writer.join().unwrap();
        // Every frame sent was either checked, read as a hole, or jumped over.
        assert_eq!(checked + holes + skipped, total);
        assert!(checked > total / 2, "{checked} of {total}");
    }
}
