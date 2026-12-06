//! Counters shared between the audio threads and the optional statistics
//! thread.
//!
//! All updates are relaxed atomic adds. They happen a few hundred times a
//! second at most and never decide anything, so no thread ever waits on them.

use std::sync::Arc;
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use crate::network::protocol::FRAMES_PER_MS;
use crate::say;
use crate::win;

/// Every counter the `--stats` line can show, for both roles.
#[derive(Debug, Default)]
pub struct Counters {
    // Receiver: socket.
    /// Every datagram taken off the socket, before any filtering.
    pub rx_datagrams: AtomicU64,
    /// Valid LanAudio datagrams, whatever their stream or source.
    pub rx_packets: AtomicU64,
    /// Bytes of the valid LanAudio datagrams, header included. This is the one
    /// definition used by every counter and by the statistics line; payload
    /// bytes are not added anywhere else.
    pub rx_bytes: AtomicU64,
    /// Datagrams that failed to decode.
    pub rx_invalid: AtomicU64,
    /// Datagrams from an address other than `--from`.
    pub rx_rejected: AtomicU64,
    /// Valid packets accepted for the stream that currently owns playback.
    pub rx_accepted: AtomicU64,
    /// Valid packets carrying a stream id that has already been replaced.
    pub rx_old_stream: AtomicU64,
    /// Valid packets from a source that does not own playback, or a stream
    /// still proving itself as a takeover candidate.
    pub rx_ignored_source: AtomicU64,
    pub rx_duplicates: AtomicU64,
    pub rx_reordered: AtomicU64,
    /// Arrived after the reader had already passed them.
    pub rx_late: AtomicU64,
    /// Dropped because the reader was more than a ring length behind.
    pub rx_full: AtomicU64,
    /// Arrived out of order but in time to be put back.
    pub rx_repaired: AtomicU64,
    /// Frames that did not arrive before the timeline passed them.
    pub lost_frames: AtomicU64,
    /// Frames of `lost_frames` that a late packet repaired afterwards.
    pub repaired_frames: AtomicU64,
    /// New sender sessions, and sender restarts.
    pub epochs: AtomicU64,

    // Receiver: playback.
    /// The buffer ran dry in the middle of a stream.
    pub underruns: AtomicU64,
    /// The buffer grew past its limit and was flushed down to the target.
    pub resyncs: AtomicU64,
    /// Frames of silence played where packets were missing.
    pub hole_frames: AtomicU64,
    /// Frames actually played from the buffer, as opposed to silence or the
    /// fade-out of an underrun.
    pub played_frames: AtomicU64,
    /// Last measured buffer depth, in frames.
    pub depth_frames: AtomicU64,
    /// Last resampling ratio, in parts per million.
    pub ratio_ppm: AtomicI64,
    /// Times the playback device was reopened.
    pub device_reopens: AtomicU64,
    /// Event waits that actually returned because something happened, as
    /// opposed to a one-second look-around timeout.
    pub render_wakeups: AtomicU64,
    pub udp_wakeups: AtomicU64,

    // Sender.
    pub tx_packets: AtomicU64,
    pub tx_bytes: AtomicU64,
    /// Packets the socket would not take because it was momentarily full.
    pub tx_dropped: AtomicU64,
    /// Packets the socket refused for any other reason.
    pub tx_send_errors: AtomicU64,
    /// Packets' worth of audio that the silence gate kept from being sent.
    pub tx_muted_packets: AtomicU64,
    /// Times the capture device was reopened.
    pub capture_reopens: AtomicU64,
    /// Capture event waits that actually returned for a device or change.
    pub capture_wakeups: AtomicU64,
}

/// Which role a statistics line describes.
#[derive(Clone, Copy)]
pub enum Role {
    Receiver,
    Sender,
}

/// Prints one line a second while `--stats` is on.
///
/// Nothing here is on the audio path: it reads the counters, asks Windows for
/// the process's CPU time and working set, and writes one line.
pub struct Reporter {
    counters: Arc<Counters>,
    role: Role,
    started: Instant,
    last: Instant,
    cpu: (u64, u64),
    packets: u64,
    bytes: u64,
    wakeups: u64,
}

impl Reporter {
    pub fn new(counters: Arc<Counters>, role: Role) -> Self {
        Self {
            counters,
            role,
            started: Instant::now(),
            last: Instant::now(),
            cpu: win::process_times().unwrap_or((0, 0)),
            packets: 0,
            bytes: 0,
            wakeups: 0,
        }
    }

    /// Print a line if a second has passed since the last one.
    pub fn tick(&mut self) {
        let now = Instant::now();
        let span = now.duration_since(self.last);
        if span < Duration::from_secs(1) {
            return;
        }
        self.last = now;

        // CPU time comes in 100 ns units. Two shares are useful: of one core,
        // which is what a game's frame budget competes with, and of the whole
        // machine, which is what Task Manager shows. They differ by the number
        // of logical processors.
        let times = win::process_times().unwrap_or(self.cpu);
        let used = times.0.saturating_sub(self.cpu.0) + times.1.saturating_sub(self.cpu.1);
        self.cpu = times;
        let cpu = used as f64 / 10_000_000.0 / span.as_secs_f64() * 100.0;
        let machine_cpu = cpu / logical_processors() as f64;
        let (working, private) = match win::memory_usage() {
            Ok((working, _peak, private)) => (
                working as f64 / (1024.0 * 1024.0),
                private as f64 / (1024.0 * 1024.0),
            ),
            Err(_) => (0.0, 0.0),
        };
        let seconds = now.duration_since(self.started).as_secs_f64();

        let (packets, bytes) = match self.role {
            Role::Receiver => (
                self.counters.rx_packets.load(Ordering::Relaxed),
                self.counters.rx_bytes.load(Ordering::Relaxed),
            ),
            Role::Sender => (
                self.counters.tx_packets.load(Ordering::Relaxed),
                self.counters.tx_bytes.load(Ordering::Relaxed),
            ),
        };
        let rate = |now: u64, before: u64| now.saturating_sub(before) as f64 / span.as_secs_f64();
        let packet_rate = rate(packets, self.packets);
        let byte_rate = rate(bytes, self.bytes);
        self.packets = packets;
        self.bytes = bytes;
        let wakeups = match self.role {
            Role::Receiver => {
                self.counters.render_wakeups.load(Ordering::Relaxed)
                    + self.counters.udp_wakeups.load(Ordering::Relaxed)
            }
            Role::Sender => self.counters.capture_wakeups.load(Ordering::Relaxed),
        };
        let wake_rate = rate(wakeups, self.wakeups);
        self.wakeups = wakeups;

        match self.role {
            Role::Receiver => say!(
                "[{seconds:>6.1} s] buffer {:>3} ms | ratio {:+} ppm | {packet_rate:>4.0} pkt/s \
                 {byte_rate:>7.0} B/s | lost {} ms | late {} | dup {} | old {} | ign {} | full {} | \
                 under {} | resync {} | \
                 played {:.1} s | wake {wake_rate:>4.0}/s | cpu {cpu:.2}% of one core \
                 ({machine_cpu:.3}% of machine) | ws {working:.1} MB | private {private:.1} MB",
                self.frames(&self.counters.depth_frames),
                self.counters.ratio_ppm.load(Ordering::Relaxed),
                self.frames(&self.counters.lost_frames),
                self.counters.rx_late.load(Ordering::Relaxed),
                self.counters.rx_duplicates.load(Ordering::Relaxed),
                self.counters.rx_old_stream.load(Ordering::Relaxed),
                self.counters.rx_ignored_source.load(Ordering::Relaxed),
                self.counters.rx_full.load(Ordering::Relaxed),
                self.counters.underruns.load(Ordering::Relaxed),
                self.counters.resyncs.load(Ordering::Relaxed),
                self.counters.played_frames.load(Ordering::Relaxed) as f64
                    / crate::network::protocol::SAMPLE_RATE as f64,
            ),
            Role::Sender => say!(
                "[{seconds:>6.1} s] sent {packet_rate:>4.0} pkt/s {byte_rate:>7.0} B/s | \
                 muted {} | dropped {} | errors {} | wake {wake_rate:>4.0}/s | cpu {cpu:.2}% of one core \
                 ({machine_cpu:.3}% of machine) | ws {working:.1} MB | private {private:.1} MB",
                self.counters.tx_muted_packets.load(Ordering::Relaxed),
                self.counters.tx_dropped.load(Ordering::Relaxed),
                self.counters.tx_send_errors.load(Ordering::Relaxed),
            ),
        }
    }

    /// A frame count as milliseconds of the stream.
    fn frames(&self, counter: &AtomicU64) -> u64 {
        counter.load(Ordering::Relaxed) / FRAMES_PER_MS
    }
}

/// Logical processors in the machine. Windows sets `NUMBER_OF_PROCESSORS` for
/// every process; the standard-library fallback is affinity-aware, which is
/// still a useful denominator when the variable is missing.
fn logical_processors() -> usize {
    std::env::var("NUMBER_OF_PROCESSORS")
        .ok()
        .and_then(|text| text.parse().ok())
        .filter(|&n: &usize| n > 0)
        .or_else(|| std::thread::available_parallelism().ok().map(Into::into))
        .unwrap_or(1)
}
