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

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use crate::network::protocol::{self, PacketHeader, SeqEvent, SeqTracker};
use crate::stats::Counters;

/// Frames a packet holds at most.
pub const MAX_BLOCK: u64 = protocol::MAX_PAYLOAD_FRAMES as u64;
/// Frames the reader may read past its position in one go. The writer keeps
/// that much spare beyond the ring, so the reader never has a slot pulled out
/// from under it while it reads.
pub const PEEK: u64 = 2048;

/// A new stream from the same socket is accepted only after this much silence
/// from the current stream. Three packets are also required, so one very late
/// packet from a previous session cannot reset playback by itself.
const SAME_SOURCE_QUIET: Duration = Duration::from_millis(30);
/// A stream from another address must wait longer, so that two senders on the
/// same port cannot alternate control of the receiver every few packets.
const OTHER_SOURCE_QUIET: Duration = Duration::from_millis(750);
/// Packets a takeover candidate must contribute before it is believed. At five
/// milliseconds per packet this costs ten milliseconds, less than a prebuffer.
const TAKEOVER_PACKETS: u8 = 3;
/// After a sender from another address takes over, ignore other addresses for
/// this long unless the new stream itself has gone quiet. This is the anti-
/// flapping hold-down for two senders aimed at the same receiver.
const TAKEOVER_HOLD: Duration = Duration::from_millis(1_500);
/// A candidate that has not been seen for this long is forgotten.
const CANDIDATE_TIMEOUT: Duration = Duration::from_secs(2);
/// Old stream ids kept so that a delayed packet cannot take control back. The
/// array is fixed: this is the only per-sender history, and it never grows.
const RETIRED_STREAMS: usize = 16;

/// A stream id that has been replaced. Old packets carrying it are ignored.
#[derive(Clone, Copy)]
struct Retired {
    stream_id: u32,
    source: Option<SocketAddr>,
}

/// A stream that is trying to take over from the current one.
///
/// The sequence tracker is what makes the packet count mean "distinct packets
/// that advance the candidate", not "datagrams that happened to arrive". A
/// duplicate cannot vote twice, and a small reorder still advances the count.
struct Candidate {
    stream_id: u32,
    source: SocketAddr,
    packets: u8,
    started: Instant,
    last_seen: Instant,
    seq: SeqTracker,
}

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
            started: false,
            source: None,
            last_seen: Instant::now(),
            candidate: None,
            retired: [None; RETIRED_STREAMS],
            retired_next: 0,
            last_takeover: None,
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
    /// Whether a timeline has been opened. Kept apart from `stream_id` so that
    /// a perfectly valid stream id of zero is not mistaken for "no stream".
    started: bool,
    /// Where the current stream's packets come from, when the caller knows.
    source: Option<SocketAddr>,
    /// When a packet of the current stream was last accepted.
    last_seen: Instant,
    /// The one stream that may take over, if any.
    candidate: Option<Candidate>,
    /// Recently replaced streams, in a fixed ring.
    retired: [Option<Retired>; RETIRED_STREAMS],
    retired_next: usize,
    /// When a sender from another address last took over.
    last_takeover: Option<Instant>,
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
    /// Put a verified packet in the ring, without a source address.
    ///
    /// This is the direct path used by the buffer tests and by callers that
    /// have already decided which stream owns the timeline. The receiver uses
    /// [`Self::push_from`] so that the takeover policy has an address to work
    /// with.
    pub fn push(&mut self, hdr: &PacketHeader, payload: &[u8]) {
        self.push_at(hdr, payload, None, Instant::now());
    }

    /// Put a verified packet from `source` in the ring, applying the stream
    /// takeover policy.
    pub fn push_from(&mut self, hdr: &PacketHeader, payload: &[u8], source: SocketAddr) {
        self.push_at(hdr, payload, Some(source), Instant::now());
    }

    /// [`Self::push_from`] with an explicit clock, so that the policy can be
    /// tested without sleeping.
    pub fn push_from_at(
        &mut self,
        hdr: &PacketHeader,
        payload: &[u8],
        source: SocketAddr,
        now: Instant,
    ) {
        self.push_at(hdr, payload, Some(source), now);
    }

    fn push_at(
        &mut self,
        hdr: &PacketHeader,
        payload: &[u8],
        source: Option<SocketAddr>,
        now: Instant,
    ) {
        self.counters.rx_packets.fetch_add(1, Ordering::Relaxed);

        let accepted = match (self.started, source) {
            (false, _) => {
                self.begin(hdr.stream_id, hdr.frame_pos, source, now);
                true
            }
            (true, None) => {
                // The direct path has no address to arbitrate with. A new id
                // is taken as a deliberate restart, as before.
                if hdr.stream_id == self.stream_id {
                    true
                } else {
                    self.retire_current();
                    self.begin(hdr.stream_id, hdr.frame_pos, None, now);
                    true
                }
            }
            (true, Some(source)) => {
                if hdr.stream_id == self.stream_id && self.source == Some(source) {
                    true
                } else {
                    self.consider(hdr, source, now)
                }
            }
        };
        if !accepted {
            return;
        }
        self.last_seen = now;
        self.accept(hdr, payload);
    }

    /// Decide whether a packet with another stream id, or from another source,
    /// may take over. A candidate must contribute several packets and the
    /// current stream must have gone quiet first.
    fn consider(&mut self, hdr: &PacketHeader, source: SocketAddr, now: Instant) -> bool {
        let c = &self.counters;
        if self.is_retired(hdr.stream_id, source) {
            c.rx_old_stream.fetch_add(1, Ordering::Relaxed);
            return false;
        }
        let same_source = self.source == Some(source);
        if !same_source
            && self
                .last_takeover
                .is_some_and(|at| now.saturating_duration_since(at) < TAKEOVER_HOLD)
        {
            // Two senders on one port: after one has taken over, do not let
            // the other take it straight back. The hold only applies to a
            // different address; a sender restarting its own stream is free.
            c.rx_ignored_source.fetch_add(1, Ordering::Relaxed);
            return false;
        }

        let fresh = |hdr: &PacketHeader, now: Instant| Candidate {
            stream_id: hdr.stream_id,
            source,
            packets: 1,
            started: now,
            last_seen: now,
            seq: SeqTracker::new(),
        };
        let known = self.candidate.as_ref().is_some_and(|candidate| {
            candidate.stream_id == hdr.stream_id
                && candidate.source == source
                && now.saturating_duration_since(candidate.started) <= CANDIDATE_TIMEOUT
                && now.saturating_duration_since(candidate.last_seen) <= CANDIDATE_TIMEOUT
        });
        let mut candidate = if known {
            self.candidate.take().expect("checked just above")
        } else {
            let mut candidate = fresh(hdr, now);
            candidate.seq.observe(hdr.seq);
            self.candidate = Some(candidate);
            c.rx_ignored_source.fetch_add(1, Ordering::Relaxed);
            return false;
        };

        match candidate.seq.observe(hdr.seq) {
            SeqEvent::Duplicate | SeqEvent::TooOld => {
                // A repeated datagram is not a second packet of the stream.
                // It also must not keep a stale candidate alive.
                self.candidate = Some(candidate);
                c.rx_ignored_source.fetch_add(1, Ordering::Relaxed);
                return false;
            }
            _ => {
                candidate.packets = candidate.packets.saturating_add(1);
                candidate.last_seen = now;
            }
        }
        self.candidate = Some(candidate);

        let quiet = if same_source {
            SAME_SOURCE_QUIET
        } else {
            OTHER_SOURCE_QUIET
        };
        let candidate = self.candidate.as_ref().expect("stored just above");
        if candidate.packets < TAKEOVER_PACKETS
            || now.saturating_duration_since(self.last_seen) < quiet
        {
            c.rx_ignored_source.fetch_add(1, Ordering::Relaxed);
            return false;
        }

        self.retire_current();
        if !same_source {
            self.last_takeover = Some(now);
        }
        self.begin(hdr.stream_id, hdr.frame_pos, Some(source), now);
        true
    }

    fn is_retired(&self, stream_id: u32, source: SocketAddr) -> bool {
        self.retired
            .iter()
            .flatten()
            .any(|old| old.stream_id == stream_id && old.source == Some(source))
    }

    /// Remember the stream that is being replaced. The ring is fixed size: an
    /// ancient packet may eventually fall out of it. That is the unavoidable
    /// ambiguity of a stateless protocol: a continuous burst from an evicted
    /// old stream, arriving during a quiet gap, looks exactly like a new
    /// stream that started mid-sequence.
    fn retire_current(&mut self) {
        if !self.started {
            return;
        }
        self.retired[self.retired_next] = Some(Retired {
            stream_id: self.stream_id,
            source: self.source,
        });
        self.retired_next = (self.retired_next + 1) % RETIRED_STREAMS;
    }

    /// Put a packet that has been accepted for the current timeline into the
    /// ring, and update the sequence and loss counters.
    fn accept(&mut self, hdr: &PacketHeader, payload: &[u8]) {
        let frames = (hdr.frames as u64)
            .min(MAX_BLOCK)
            .min((payload.len() / 4) as u64);
        let p = hdr.frame_pos;
        let end = p.saturating_add(frames);
        let len = self.shared.len;

        let c = &self.counters;
        c.rx_accepted.fetch_add(1, Ordering::Relaxed);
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
    fn begin(&mut self, stream_id: u32, base: u64, source: Option<SocketAddr>, now: Instant) {
        for word in &self.shared.valid {
            word.store(0, Ordering::Relaxed);
        }
        self.seq.reset();
        self.stream_id = stream_id;
        self.started = true;
        self.source = source;
        self.last_seen = now;
        self.candidate = None;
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

    fn source(port: u16) -> SocketAddr {
        SocketAddr::from(([127, 0, 0, 1], port))
    }

    fn push_at(
        w: &mut Writer,
        stream_id: u32,
        seq: u32,
        pos: u64,
        source: SocketAddr,
        at: Instant,
    ) {
        let (hdr, payload) = packet(stream_id, seq, pos, 240);
        w.push_from_at(&hdr, &payload, source, at);
    }

    #[test]
    fn an_old_stream_cannot_take_back_after_a_new_one() {
        let counters = Arc::new(Counters::default());
        let (mut w, mut r) = new(48_000, counters.clone());
        let at = Instant::now();
        let a = source(40_001);
        push_at(&mut w, 1, 0, 0, a, at);
        push_at(&mut w, 1, 1, 240, a, at + Duration::from_millis(5));
        let first = r.headline().epoch;
        r.seek(first, 0);

        // The new stream needs three packets and a quiet current stream.
        for (i, ms) in [(0u32, 10u64), (1, 15), (2, 20)] {
            push_at(
                &mut w,
                2,
                i,
                i as u64 * 240,
                a,
                at + Duration::from_millis(ms),
            );
        }
        assert_eq!(r.headline().epoch, first, "switched too early");
        push_at(&mut w, 2, 3, 720, a, at + Duration::from_millis(40));
        let second = r.headline().epoch;
        assert_ne!(second, first);

        // A packet from the replaced stream, delayed on the wire, must not
        // reset the timeline a third time.
        push_at(&mut w, 1, 2, 480, a, at + Duration::from_millis(45));
        assert_eq!(r.headline().epoch, second);
        assert_eq!(counters.rx_old_stream.load(Ordering::Relaxed), 1);

        push_at(&mut w, 2, 4, 960, a, at + Duration::from_millis(50));
        assert_eq!(r.headline().epoch, second);
        assert_eq!(r.headline().frontier, 1_200);
        r.seek(second, 720);
        let mut buf = vec![0.0; 2 * 480];
        assert_eq!(r.read(480, &mut buf), 480);
        for k in 0..480 {
            assert_eq!(value(buf[2 * k], buf[2 * k + 1]), code(720 + k as u64));
        }
    }

    #[test]
    fn reordering_and_duplicates_inside_a_stream_do_not_switch() {
        let counters = Arc::new(Counters::default());
        let (mut w, r) = new(48_000, counters.clone());
        let at = Instant::now();
        let a = source(40_002);
        push_at(&mut w, 7, 0, 0, a, at);
        let epoch = r.headline().epoch;
        push_at(&mut w, 7, 2, 480, a, at + Duration::from_millis(10));
        push_at(&mut w, 7, 1, 240, a, at + Duration::from_millis(15));
        push_at(&mut w, 7, 1, 240, a, at + Duration::from_millis(20));
        push_at(&mut w, 7, 0, 0, a, at + Duration::from_millis(25));
        assert_eq!(r.headline().epoch, epoch);
        assert_eq!(counters.rx_reordered.load(Ordering::Relaxed), 1);
        assert_eq!(counters.rx_duplicates.load(Ordering::Relaxed), 2);
        assert_eq!(counters.epochs.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn a_new_stream_survives_losing_its_first_packets() {
        let counters = Arc::new(Counters::default());
        let (mut w, mut r) = new(48_000, counters.clone());
        let at = Instant::now();
        let a = source(40_003);
        push_at(&mut w, 1, 0, 0, a, at);
        let first = r.headline().epoch;

        // The sender restarted, but the first three packets were lost. The
        // first one seen is sequence 3.
        for (seq, ms) in [(3u32, 40u64), (4, 45), (5, 50)] {
            push_at(
                &mut w,
                2,
                seq,
                seq as u64 * 240,
                a,
                at + Duration::from_millis(ms),
            );
        }
        let second = r.headline().epoch;
        assert_ne!(second, first);
        assert_eq!(counters.epochs.load(Ordering::Relaxed), 2);
        assert_eq!(r.headline().frontier, 6 * 240);
        r.seek(second, 5 * 240);
        let mut buf = vec![0.0; 2 * 240];
        assert_eq!(r.read(240, &mut buf), 240);
        for k in 0..240 {
            assert_eq!(value(buf[2 * k], buf[2 * k + 1]), code(5 * 240 + k as u64));
        }
    }

    fn takes_over_from(seq: u32) {
        let counters = Arc::new(Counters::default());
        let (mut w, r) = new(48_000, counters.clone());
        let at = Instant::now();
        let a = source(40_030);
        push_at(&mut w, 1, 0, 0, a, at);
        let first = r.headline().epoch;
        // The sender has been running for a while before the receiver hears
        // it: the first packets are not merely a few milliseconds late.
        for i in 0..3u32 {
            push_at(
                &mut w,
                2,
                seq + i,
                (seq + i) as u64 * 240,
                a,
                at + Duration::from_millis(40 + 5 * i as u64),
            );
        }
        assert_ne!(r.headline().epoch, first, "seq {seq} did not take over");
        assert_eq!(counters.epochs.load(Ordering::Relaxed), 2);
        assert_eq!(r.headline().frontier, (seq + 3) as u64 * 240);
    }

    #[test]
    fn a_new_stream_that_starts_at_two_hundred_takes_over() {
        takes_over_from(200);
    }

    #[test]
    fn a_new_stream_that_starts_at_one_thousand_takes_over() {
        takes_over_from(1_000);
    }

    #[test]
    fn a_candidate_made_only_of_duplicates_never_takes_over() {
        let counters = Arc::new(Counters::default());
        let (mut w, r) = new(48_000, counters.clone());
        let at = Instant::now();
        let a = source(40_031);
        push_at(&mut w, 1, 0, 0, a, at);
        let first = r.headline().epoch;
        // Three copies of one datagram are one packet, not three.
        for ms in [40u64, 45, 50] {
            push_at(&mut w, 2, 10, 2_400, a, at + Duration::from_millis(ms));
        }
        assert_eq!(r.headline().epoch, first);
        assert_eq!(counters.epochs.load(Ordering::Relaxed), 1);
        // Once real packets advance the candidate, it is believed.
        push_at(&mut w, 2, 11, 2_640, a, at + Duration::from_millis(55));
        push_at(&mut w, 2, 12, 2_880, a, at + Duration::from_millis(60));
        assert_ne!(r.headline().epoch, first);
    }

    #[test]
    fn a_candidate_counts_reordering_but_not_the_repeated_packet() {
        let counters = Arc::new(Counters::default());
        let (mut w, r) = new(48_000, counters.clone());
        let at = Instant::now();
        let a = source(40_032);
        push_at(&mut w, 1, 0, 0, a, at);
        let first = r.headline().epoch;
        for (seq, ms) in [(10u32, 40u64), (10, 45), (11, 50), (12, 55)] {
            push_at(
                &mut w,
                2,
                seq,
                seq as u64 * 240,
                a,
                at + Duration::from_millis(ms),
            );
        }
        assert_ne!(r.headline().epoch, first);
    }

    #[test]
    fn a_candidate_accepts_a_small_reorder() {
        let counters = Arc::new(Counters::default());
        let (mut w, r) = new(48_000, counters.clone());
        let at = Instant::now();
        let a = source(40_033);
        push_at(&mut w, 1, 0, 0, a, at);
        let first = r.headline().epoch;
        for (seq, ms) in [(10u32, 40u64), (12, 45), (11, 50)] {
            push_at(
                &mut w,
                2,
                seq,
                seq as u64 * 240,
                a,
                at + Duration::from_millis(ms),
            );
        }
        assert_ne!(r.headline().epoch, first);
    }

    #[test]
    fn a_candidate_that_times_out_starts_again() {
        let counters = Arc::new(Counters::default());
        let (mut w, r) = new(48_000, counters.clone());
        let at = Instant::now();
        let a = source(40_034);
        push_at(&mut w, 1, 0, 0, a, at);
        let first = r.headline().epoch;
        push_at(&mut w, 2, 10, 2_400, a, at + Duration::from_millis(40));
        // More than CANDIDATE_TIMEOUT later: the old vote is gone.
        push_at(&mut w, 2, 11, 2_640, a, at + Duration::from_millis(2_100));
        push_at(&mut w, 2, 12, 2_880, a, at + Duration::from_millis(2_105));
        assert_eq!(r.headline().epoch, first, "two votes must not be enough");
        push_at(&mut w, 2, 13, 3_120, a, at + Duration::from_millis(2_110));
        assert_ne!(r.headline().epoch, first);
    }

    #[test]
    fn a_candidate_from_another_source_starts_over() {
        let counters = Arc::new(Counters::default());
        let (mut w, r) = new(48_000, counters.clone());
        let at = Instant::now();
        let a = source(40_035);
        let b = source(40_036);
        let c = source(40_037);
        push_at(&mut w, 1, 0, 0, a, at);
        let first = r.headline().epoch;
        push_at(&mut w, 2, 10, 2_400, b, at + Duration::from_millis(40));
        // A packet from a third address replaces the candidate, so the two
        // packets from b never add up with c's.
        push_at(&mut w, 3, 10, 2_400, c, at + Duration::from_millis(800));
        push_at(&mut w, 3, 11, 2_640, c, at + Duration::from_millis(805));
        assert_eq!(r.headline().epoch, first);
        push_at(&mut w, 3, 12, 2_880, c, at + Duration::from_millis(810));
        assert_ne!(r.headline().epoch, first);
    }

    #[test]
    fn a_candidate_survives_sequence_wrap() {
        let counters = Arc::new(Counters::default());
        let (mut w, r) = new(48_000, counters.clone());
        let at = Instant::now();
        let a = source(40_038);
        push_at(&mut w, 1, 0, 0, a, at);
        let first = r.headline().epoch;
        for (i, seq) in [u32::MAX - 1, u32::MAX, 0].into_iter().enumerate() {
            push_at(
                &mut w,
                2,
                seq,
                (seq as u64) * 240,
                a,
                at + Duration::from_millis(40 + 5 * i as u64),
            );
        }
        assert_ne!(r.headline().epoch, first);
    }

    #[test]
    fn a_restart_from_another_port_waits_for_the_old_source_to_go_quiet() {
        let counters = Arc::new(Counters::default());
        let (mut w, r) = new(48_000, counters.clone());
        let at = Instant::now();
        let a = source(40_004);
        let b = source(40_005);
        push_at(&mut w, 1, 0, 0, a, at);
        let first = r.headline().epoch;

        // The sender process restarted and bound another ephemeral port.
        for i in 0..151u32 {
            push_at(
                &mut w,
                2,
                i,
                i as u64 * 240,
                b,
                at + Duration::from_millis(100 + i as u64 * 5),
            );
        }
        let second = r.headline().epoch;
        assert_ne!(second, first);
        assert_eq!(counters.epochs.load(Ordering::Relaxed), 2);

        // A packet still in flight from the old socket is retired too.
        push_at(&mut w, 1, 1, 240, a, at + Duration::from_millis(860));
        assert_eq!(r.headline().epoch, second);
        assert_eq!(counters.rx_old_stream.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn two_senders_cannot_alternate_control() {
        let counters = Arc::new(Counters::default());
        let (mut w, r) = new(48_000, counters.clone());
        let at = Instant::now();
        let a = source(40_006);
        let b = source(40_007);
        push_at(&mut w, 1, 0, 0, a, at);
        let first = r.headline().epoch;

        // Both send continuously for 200 ms. A owns playback; B is only a
        // candidate and may not reset the timeline.
        for i in 1..=40u32 {
            let ms = i as u64 * 5;
            push_at(
                &mut w,
                1,
                i,
                i as u64 * 240,
                a,
                at + Duration::from_millis(ms),
            );
            push_at(
                &mut w,
                2,
                i - 1,
                (i - 1) as u64 * 240,
                b,
                at + Duration::from_millis(ms + 1),
            );
        }
        assert_eq!(r.headline().epoch, first, "the other sender took over");
        assert!(counters.rx_ignored_source.load(Ordering::Relaxed) > 30);

        // A stops. B is still there, and after the other-source quiet period
        // it takes over once, not repeatedly.
        for (seq, ms) in [(40u32, 960u64), (41, 965), (42, 970)] {
            push_at(
                &mut w,
                2,
                seq,
                seq as u64 * 240,
                b,
                at + Duration::from_millis(ms),
            );
        }
        let second = r.headline().epoch;
        assert_ne!(second, first);
        push_at(&mut w, 1, 41, 41 * 240, a, at + Duration::from_millis(975));
        assert_eq!(r.headline().epoch, second);
        assert_eq!(counters.rx_old_stream.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn a_stream_that_was_silent_for_thirty_seconds_comes_back() {
        let counters = Arc::new(Counters::default());
        let (mut w, r) = new(48_000, counters.clone());
        let at = Instant::now();
        let a = source(40_008);
        push_at(&mut w, 1, 0, 0, a, at);
        let first = r.headline().epoch;
        for (seq, ms) in [(0u32, 0u64), (1, 5), (2, 10)] {
            push_at(
                &mut w,
                2,
                seq,
                seq as u64 * 240,
                a,
                at + Duration::from_secs(30) + Duration::from_millis(ms),
            );
        }
        assert_ne!(r.headline().epoch, first);
        assert_eq!(counters.epochs.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn a_sequence_number_wrap_does_not_switch_the_stream() {
        let counters = Arc::new(Counters::default());
        let (mut w, r) = new(48_000, counters.clone());
        let at = Instant::now();
        let a = source(40_009);
        let first_seq = u32::MAX - 1;
        for (i, seq) in [first_seq, u32::MAX, 0, 1].into_iter().enumerate() {
            push_at(
                &mut w,
                9,
                seq,
                i as u64 * 240,
                a,
                at + Duration::from_millis(i as u64 * 5),
            );
        }
        assert_eq!(r.headline().epoch, 1);
        assert_eq!(counters.rx_duplicates.load(Ordering::Relaxed), 0);
        assert_eq!(counters.epochs.load(Ordering::Relaxed), 1);
        assert_eq!(r.headline().frontier, 4 * 240);
    }
}
