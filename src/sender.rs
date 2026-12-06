//! The sending end: what this machine is playing, in packets, on the wire.
//!
//! One thread captures the default playback device in loopback, converts what
//! it gets into the wire format, cuts it into packets and sends them. It waits
//! on the device's event and on nothing else, so it wakes once per capture
//! period and not at all while the machine is silent.

use std::net::{SocketAddr, ToSocketAddrs, UdpSocket};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::say;
use wasapi::{
    AudioCaptureClient, AudioClient, DeviceEnumerator, DeviceEventCallbacks,
    DeviceEventRegistration, DeviceState, Direction, Handle, StreamMode, initialize_mta,
};
use windows::Win32::Foundation::HANDLE;

use crate::audio::format::{Converter, Format, output_len};
use crate::network::protocol::{
    self, FRAMES_PER_MS, MAX_DATAGRAM_LEN, MAX_PAYLOAD_FRAMES, MAX_PAYLOAD_LEN, PacketHeader,
};
use crate::output;
use crate::stats::{Counters, Reporter, Role};
use crate::win::{self, Event, MmThread, StopOnDrop, StopSignal};

/// The port a receiver listens on unless it was told otherwise.
pub const DEFAULT_PORT: u16 = 47120;

/// Frames in one packet: 5 ms of the wire format.
const PACKET_FRAMES: usize = MAX_PAYLOAD_FRAMES;
const PACKET_SAMPLES: usize = PACKET_FRAMES * 2;

/// The longest a wait may last. With nothing to capture there is nothing to
/// do, so the thread is asleep for this long at a time and no more.
const LOOK_MS: u32 = 1_000;

/// How much silence in a row is enough to stop sending. Silence is free to
/// play, and a megabit of nothing is still nothing worth sending.
const MUTE_AFTER: Duration = Duration::from_millis(200);
const MUTE_FRAMES: u64 = 200 * FRAMES_PER_MS;

/// What the sender was asked to do.
#[derive(Clone)]
pub struct Options {
    /// `host:port`, or `host` for the default port.
    pub to: String,
    pub device: Option<String>,
    /// Send a sine wave of this frequency instead of the device's audio.
    pub tone: Option<f32>,
    pub stats: bool,
}

/// Send until the process is stopped.
pub fn run(
    options: Options,
    counters: Arc<Counters>,
    stop: Arc<dyn StopSignal>,
) -> Result<(), String> {
    let to = resolve(&options.to)?;
    let socket = UdpSocket::bind(("0.0.0.0", 0))
        .map_err(|error| format!("cannot open a socket: {error}"))?;
    // A packet the socket will not take right now is a packet too late: it is
    // dropped rather than waited for, so the stream never falls behind.
    socket
        .set_nonblocking(true)
        .map_err(|error| format!("cannot make the socket non-blocking: {error}"))?;
    say!("sending to {to}");

    let worker = {
        let (tone_hz, device) = (options.tone, options.device.clone());
        let (counters, stop) = (counters.clone(), stop.clone());
        let stop_on_drop = stop.clone();
        let error_stop = stop.clone();
        thread::Builder::new()
            .name("capture".to_owned())
            .spawn(move || {
                let _stop_on_drop = StopOnDrop(stop_on_drop);
                let result = match tone_hz {
                    Some(hz) => tone(&socket, to, hz, &counters, stop.as_ref()),
                    None => capture(&socket, to, device.as_deref(), &counters, stop.as_ref()),
                };
                if result.is_err() {
                    error_stop.set();
                }
                result
            })
            .map_err(|error| format!("cannot start the capture thread: {error}"))?
    };

    let mut reporter = Reporter::new(counters, Role::Sender);
    while !stop.is_stopped() && !worker.is_finished() {
        if options.stats {
            reporter.tick();
            win::wait_any(&[stop.handle()], LOOK_MS);
        } else {
            win::wait_any(&[stop.handle()], 5_000);
        }
    }
    let stopped = stop.is_stopped();
    stop.set();
    let result = join_worker(worker);
    if result.is_ok() && !stopped {
        return Err("the capture thread stopped without being asked to".to_owned());
    }
    result
}

fn join_worker(handle: thread::JoinHandle<Result<(), String>>) -> Result<(), String> {
    match handle.join() {
        Ok(result) => result,
        Err(payload) => Err(format!(
            "the capture thread panicked: {}",
            panic_message(payload)
        )),
    }
}

/// The text a panicking thread left behind, for the process's error message.
fn panic_message(payload: Box<dyn std::any::Any + Send>) -> String {
    if let Some(text) = payload.downcast_ref::<&str>() {
        (*text).to_owned()
    } else if let Some(text) = payload.downcast_ref::<String>() {
        text.clone()
    } else {
        "no message".to_owned()
    }
}

/// Turn what `--to` says into an IPv4 address, defaulting the port.
///
/// The socket is IPv4, so an IPv6 result is never silently selected: a name
/// that resolves only to IPv6 gets a clear error instead of a socket that can
/// never send. A dual-stack name uses its IPv4 address.
fn resolve(to: &str) -> Result<SocketAddr, String> {
    let to = to.trim();
    if to.is_empty() {
        return Err("--to is empty".to_owned());
    }
    if let Ok(ip) = to.parse::<std::net::IpAddr>() {
        return match ip {
            std::net::IpAddr::V4(v4) => Ok(SocketAddr::new(v4.into(), DEFAULT_PORT)),
            std::net::IpAddr::V6(_) => Err(ipv6_error(to)),
        };
    }

    let text = with_default_port(to);
    let addresses = text
        .to_socket_addrs()
        .map_err(|error| format!("cannot resolve --to {to:?}: {error}"))?;
    let mut saw_ipv6 = false;
    for address in addresses {
        match address {
            SocketAddr::V4(_) => return Ok(address),
            SocketAddr::V6(_) => saw_ipv6 = true,
        }
    }
    if saw_ipv6 {
        Err(ipv6_error(to))
    } else {
        Err(format!("--to {to:?} names no IPv4 address"))
    }
}

/// Add the default port without mistaking the colons of an IPv6 literal for
/// a port separator.
fn with_default_port(to: &str) -> String {
    if let Some(rest) = to.strip_prefix('[') {
        return match rest.split_once(']') {
            Some((_, after)) if after.starts_with(':') => to.to_owned(),
            Some(_) => format!("{to}:{DEFAULT_PORT}"),
            None => to.to_owned(),
        };
    }
    if to.matches(':').count() == 1 {
        to.to_owned()
    } else if to.contains(':') {
        // A bare IPv6 literal, or something else with several colons. Let the
        // resolver produce its own error; if it succeeds it will be IPv6 and
        // be rejected above.
        to.to_owned()
    } else {
        format!("{to}:{DEFAULT_PORT}")
    }
}

fn ipv6_error(to: &str) -> String {
    format!(
        "--to {to:?} is IPv6; LanAudio V0.2 uses IPv4 only. \
         Give an IPv4 address or an IPv4-resolving host name"
    )
}

/// An open loopback stream on one playback device.
struct Source {
    /// The capture interface is released before the client that owns it.
    capture: AudioCaptureClient,
    /// Kept alive for as long as the stream is: it is the stream's owner.
    _client: AudioClient,
    event: Handle,
    format: Format,
    converter: Converter,
    /// The device's own bytes, and the same audio in the wire format.
    bytes: Vec<u8>,
    samples: Vec<i16>,
    id: String,
    name: String,
}

impl Source {
    /// Open the named device, or the default one, and listen to what it plays.
    fn open(wanted: Option<&str>) -> Result<Self, OpenError> {
        let enumerator =
            DeviceEnumerator::new().map_err(|error| OpenError::TryAgain(error.to_string()))?;
        let (device, name) =
            output::pick(&enumerator, Direction::Render, wanted).map_err(|error| match &error {
                output::Error::NotFound(_) => OpenError::NoSuchDevice(error.to_string()),
                _ => OpenError::TryAgain(error.to_string()),
            })?;
        let id = device
            .get_id()
            .map_err(|error| OpenError::TryAgain(error.to_string()))?;
        let mut client = device
            .get_iaudioclient()
            .map_err(|error| OpenError::TryAgain(error.to_string()))?;
        let mix = client
            .get_mixformat()
            .map_err(|error| OpenError::TryAgain(error.to_string()))?;
        let format = Format::from_mix_format(&mix).map_err(|error| {
            OpenError::TryAgain(format!(
                "the device's format is not one I can read: {error}"
            ))
        })?;

        // A render device opened for capture is what WASAPI calls loopback:
        // the audio that device is playing, after the system has mixed it.
        client
            .initialize_client(
                &mix,
                Direction::Capture,
                StreamMode::EventsShared {
                    autoconvert: false,
                    buffer_duration_hns: 0,
                },
                None,
            )
            .map_err(|error| OpenError::TryAgain(error.to_string()))?;
        let event = client
            .set_get_eventhandle()
            .map_err(|error| OpenError::TryAgain(error.to_string()))?;
        let frames = client
            .get_buffer_size()
            .map_err(|error| OpenError::TryAgain(error.to_string()))? as usize;
        let capture = client
            .get_audiocaptureclient()
            .map_err(|error| OpenError::TryAgain(error.to_string()))?;

        // The device never hands over more than its buffer holds, so that is
        // all the room the conversion needs.
        let room = frames.max(1);
        let bytes = vec![0u8; room * format.block_align()];
        let samples = vec![0i16; output_len(room, format.sample_rate)];
        let converter = Converter::new(format, room);
        client
            .start_stream()
            .map_err(|error| OpenError::TryAgain(error.to_string()))?;

        Ok(Self {
            capture,
            _client: client,
            event,
            format,
            converter,
            bytes,
            samples,
            id,
            name,
        })
    }

    /// The handle that is set once per capture period.
    fn event(&self) -> HANDLE {
        self.event.as_handle()
    }

    /// Whether this source is still the device the user asked for. A named
    /// device is checked by id; the default mode follows the default render
    /// endpoint. The mix format is part of the check: a format change needs a
    /// new stream even when the endpoint is the same.
    fn still_current(&self, wanted: Option<&str>) -> bool {
        let Ok(enumerator) = DeviceEnumerator::new() else {
            return false;
        };
        let device = match wanted {
            Some(_) => enumerator.get_device(&self.id),
            None => enumerator.get_default_device(Direction::Render),
        };
        let Ok(device) = device else {
            return false;
        };
        if !device
            .get_state()
            .is_ok_and(|state| state == DeviceState::Active)
        {
            return false;
        }
        if wanted.is_none() && !device.get_id().is_ok_and(|id| id == self.id) {
            return false;
        }
        device
            .get_iaudioclient()
            .ok()
            .and_then(|client| client.get_mixformat().ok())
            .and_then(|mix| Format::from_mix_format(&mix).ok())
            .is_some_and(|format| format == self.format)
    }

    /// Read one packet of the device's audio, if there is one.
    fn read(&mut self) -> Result<usize, output::Error> {
        // WASAPI counts this one in frames, not bytes.
        let Some(frames) = self.capture.get_next_packet_size()? else {
            return Ok(0);
        };
        let frames = frames as usize;
        if frames == 0 {
            return Ok(0);
        }
        let want = (frames * self.format.block_align()).min(self.bytes.len());
        let (read, _info) = self.capture.read_from_device(&mut self.bytes[..want])?;
        Ok(read as usize)
    }

    /// The audio that was just read, in the wire format.
    fn convert(&mut self, frames: usize) -> &[i16] {
        let bytes = frames * self.format.block_align();
        let Self {
            converter,
            bytes: raw,
            samples,
            ..
        } = self;
        let written = converter.convert(&raw[..bytes], samples);
        &samples[..written]
    }

    fn describe(&self) -> String {
        format!(
            "capturing \"{}\" ({}) as 48000 Hz 16-bit stereo",
            self.name, self.format
        )
    }
}

impl Drop for Source {
    fn drop(&mut self) {
        // Stop the loopback stream before the interfaces are released. An
        // unplugged device may already refuse this; the error is irrelevant
        // when the object is going away.
        let _ = self._client.stop_stream();
    }
}

/// Why a capture device could not be opened.
enum OpenError {
    /// The name picks out no device: asking again will not help.
    NoSuchDevice(String),
    /// Anything else, worth another try: a device that went away, a driver
    /// that is still starting, a format that is busy for a moment.
    TryAgain(String),
}

impl std::fmt::Display for OpenError {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NoSuchDevice(why) | Self::TryAgain(why) => out.write_str(why),
        }
    }
}

/// Ask Windows to wake the capture thread when devices come and go.
///
/// The callback does one thing: set an event. All COM work, and every decision
/// to rebuild a stream, happens on the capture thread. The registration owns
/// the callback, so dropping it unregisters the notifications.
fn watch_devices(change: &Arc<Event>) -> Option<DeviceEventRegistration> {
    let enumerator = DeviceEnumerator::new().ok()?;
    let mut callbacks = DeviceEventCallbacks::new();
    let notify = change.clone();
    callbacks.set_default_device_callback(move |direction, _role, _id| {
        if matches!(direction, Direction::Render) {
            notify.set();
        }
    });
    let notify = change.clone();
    callbacks.set_device_state_callback(move |_id, _state| notify.set());
    let notify = change.clone();
    callbacks.set_device_removed_callback(move |_id| notify.set());
    enumerator.register_notification_callback(callbacks).ok()
}

/// Open a capture device, waiting for one to appear if need be.
///
/// `had_device` separates a typo at startup from a device that has been in use
/// and is temporarily gone. The first is reported; the second is waited for.
fn open_source(
    wanted: Option<&str>,
    stop: &dyn StopSignal,
    change: &Event,
    had_device: bool,
) -> Result<Option<Source>, String> {
    let mut tries = 0u32;
    loop {
        if stop.is_stopped() {
            return Ok(None);
        }
        match Source::open(wanted) {
            Ok(source) => return Ok(Some(source)),
            Err(OpenError::NoSuchDevice(why)) if !had_device => return Err(why),
            Err(error) => {
                // Once every ten seconds is enough to be told, and often
                // enough to notice when it starts working. A device event
                // wakes the wait at once, so recovery does not wait ten
                // seconds.
                if tries.is_multiple_of(10) {
                    say!("cannot capture from a device: {error}; still trying");
                }
                tries = tries.wrapping_add(1);
                win::wait_any(&[stop.handle(), change.handle()], LOOK_MS);
            }
        }
    }
}

/// Capture the device's audio and send it until the process is stopped.
fn capture(
    socket: &UdpSocket,
    to: SocketAddr,
    wanted: Option<&str>,
    counters: &Counters,
    stop: &dyn StopSignal,
) -> Result<(), String> {
    initialize_mta()
        .ok()
        .map_err(|error| format!("cannot start COM on the capture thread: {error}"))?;
    let _mmcss = MmThread::audio();
    let change = Arc::new(Event::new().map_err(|error| error.to_string())?);
    // Declared after `change`, so it is dropped first: unregistering the
    // callbacks before the event they point at goes away.
    let _devices = watch_devices(&change);
    let mut sender = Sender::new(socket, to, counters);
    let mut had_device = false;

    'device: loop {
        let Some(mut source) = open_source(wanted, stop, &change, had_device)? else {
            return Ok(());
        };
        had_device = true;
        say!("{}", source.describe());
        // A new device is a new stream: the receiver has never seen this one.
        sender.restart();
        let mut silent = 0u64;
        let mut muted = false;
        let mut last = Instant::now();
        let mut looked = Instant::now();

        loop {
            if stop.is_stopped() {
                return Ok(());
            }
            let reason = win::wait_any(&[source.event(), stop.handle(), change.handle()], LOOK_MS);
            if reason.is_some() {
                counters.capture_wakeups.fetch_add(1, Ordering::Relaxed);
            }
            if reason == Some(1) {
                return Ok(());
            }
            if reason == Some(2) {
                // A notification only says "something changed". Most are for
                // another endpoint; only rebuild when this stream's device is
                // no longer the right one, or its format has changed.
                if !source.still_current(wanted) {
                    counters.capture_reopens.fetch_add(1, Ordering::Relaxed);
                    say!("the playback device changed; opening it again");
                    continue 'device;
                }
                continue;
            }
            if reason.is_none() {
                // Nothing at all is playing: loopback then sends nothing, so
                // silence has to be noticed by the absence of packets.
                if !muted && last.elapsed() >= MUTE_AFTER {
                    muted = true;
                    say!("nothing is playing; not sending");
                }
                // A backstop for a notification that never arrived. Five
                // seconds of COM work is cheap; a rebuild on a real change is
                // not delayed by more than that.
                if looked.elapsed() >= Duration::from_secs(5) {
                    looked = Instant::now();
                    if !source.still_current(wanted) {
                        counters.capture_reopens.fetch_add(1, Ordering::Relaxed);
                        say!("the playback device changed; opening it again");
                        continue 'device;
                    }
                }
                continue;
            }
            loop {
                match source.read() {
                    // Nothing left in the device.
                    Ok(0) => break,
                    Ok(frames) => {
                        last = Instant::now();
                        let samples = source.convert(frames);
                        if samples.iter().all(|&sample| sample == 0) {
                            silent += frames as u64;
                            if !muted && silent >= MUTE_FRAMES {
                                muted = true;
                                say!("the audio is silent; not sending");
                            }
                        } else {
                            silent = 0;
                            if muted {
                                muted = false;
                                // The receiver will have stopped by now, so
                                // start a stream it has not seen rather than
                                // jump in one it is no longer following.
                                sender.restart();
                                say!("sending again");
                            }
                        }
                        if muted {
                            let packets = (samples.len() / 2 / PACKET_FRAMES) as u64;
                            counters
                                .tx_muted_packets
                                .fetch_add(packets, Ordering::Relaxed);
                        } else {
                            sender.push(samples);
                        }
                    }
                    Err(error) => {
                        if error.device_gone() {
                            counters.capture_reopens.fetch_add(1, Ordering::Relaxed);
                            say!("the device went away; opening it again");
                            continue 'device;
                        }
                        return Err(error.to_string());
                    }
                }
            }
        }
    }
}

/// Send a sine wave instead of the device's audio, for trying a receiver out
/// without a sound source.
fn tone(
    socket: &UdpSocket,
    to: SocketAddr,
    hz: f32,
    counters: &Counters,
    stop: &dyn StopSignal,
) -> Result<(), String> {
    let mut sender = Sender::new(socket, to, counters);
    let mut samples = [0i16; PACKET_SAMPLES];
    let mut phase = 0.0f64;
    let step = std::f64::consts::TAU * hz as f64 / 48_000.0;
    let started = Instant::now();
    let mut sent = 0u64;
    say!("sending a {hz} Hz test tone");

    while !stop.is_stopped() {
        // A sleep is not accurate enough to pace 5 ms packets, so the number
        // that should have gone out by now is worked out from the clock and
        // sent in one go. The receiver's buffer takes up the difference.
        let due = (started.elapsed().as_secs_f64() * 200.0) as u64;
        while sent < due {
            if stop.is_stopped() {
                return Ok(());
            }
            for frame in samples.as_chunks_mut::<2>().0 {
                let value = (0.25 * phase.sin() * 32767.0) as i16;
                frame[0] = value;
                frame[1] = value;
                phase += step;
            }
            phase %= std::f64::consts::TAU;
            sender.push(&samples);
            sent += 1;
        }
        win::wait_any(&[stop.handle()], 5);
    }
    Ok(())
}

/// Cuts the wire format into packets and holds the timeline that the receiver
/// puts them back together with.
struct Sender<'a> {
    socket: &'a UdpSocket,
    to: SocketAddr,
    counters: &'a Counters,
    /// The stream this epoch belongs to.
    stream: u32,
    seq: u32,
    /// Frames sent since the start of the stream.
    pos: u64,
    /// Samples that do not fill a packet yet.
    carry: [i16; PACKET_SAMPLES],
    filled: usize,
    datagram: [u8; MAX_DATAGRAM_LEN],
    payload: [u8; MAX_PAYLOAD_LEN],
    /// When the last send error was reported, so a broken route does not fill
    /// the console once per packet.
    last_error_log: Option<Instant>,
}

impl<'a> Sender<'a> {
    fn new(socket: &'a UdpSocket, to: SocketAddr, counters: &'a Counters) -> Self {
        Self {
            socket,
            to,
            counters,
            stream: new_stream_id(),
            seq: 0,
            pos: 0,
            carry: [0; PACKET_SAMPLES],
            filled: 0,
            datagram: [0; MAX_DATAGRAM_LEN],
            payload: [0; MAX_PAYLOAD_LEN],
            last_error_log: None,
        }
    }

    /// Start a new epoch: a stream the receiver has not seen before, from
    /// position zero. The receiver starts a fresh buffer on it, so a long
    /// silence or a change of device costs one prebuffer and nothing else.
    fn restart(&mut self) {
        self.stream = new_stream_id();
        self.seq = 0;
        self.pos = 0;
        self.filled = 0;
    }

    /// Send the audio as packets, keeping whatever does not fill one.
    fn push(&mut self, samples: &[i16]) {
        let mut rest = samples;
        while !rest.is_empty() {
            let room = PACKET_SAMPLES - self.filled;
            let take = room.min(rest.len());
            self.carry[self.filled..self.filled + take].copy_from_slice(&rest[..take]);
            self.filled += take;
            rest = &rest[take..];
            if self.filled == PACKET_SAMPLES {
                self.send();
                self.filled = 0;
            }
        }
    }

    /// Send the packet that fills the carry.
    fn send(&mut self) {
        for (at, sample) in self.carry.iter().enumerate() {
            self.payload[2 * at..2 * at + 2].copy_from_slice(&sample.to_le_bytes());
        }
        let header = PacketHeader {
            stream_id: self.stream,
            seq: self.seq,
            frame_pos: self.pos,
            frames: PACKET_FRAMES as u16,
        };
        let len = protocol::encode(&mut self.datagram, &header, &self.payload);
        match self.socket.send_to(&self.datagram[..len], self.to) {
            Ok(_) => {
                self.counters.tx_packets.fetch_add(1, Ordering::Relaxed);
                self.counters
                    .tx_bytes
                    .fetch_add(len as u64, Ordering::Relaxed);
                self.last_error_log = None;
            }
            // The socket would not take it, so the packet is late: the
            // receiver puts silence where it was. Its place in the timeline is
            // still used up, so that the stream never falls behind the clock.
            Err(error) => {
                if error.kind() == std::io::ErrorKind::WouldBlock {
                    self.counters.tx_dropped.fetch_add(1, Ordering::Relaxed);
                } else {
                    self.counters.tx_send_errors.fetch_add(1, Ordering::Relaxed);
                    let now = Instant::now();
                    let due = self
                        .last_error_log
                        .is_none_or(|last| now.duration_since(last) >= Duration::from_secs(10));
                    if due {
                        self.last_error_log = Some(now);
                        say!("cannot send to {}: {error}; still trying", self.to);
                    }
                }
            }
        }
        self.seq = self.seq.wrapping_add(1);
        self.pos += PACKET_FRAMES as u64;
    }
}

/// A stream id that differs from the last one's. It only has to be different,
/// not unguessable: it tells the receiver that this is a new stream.
fn new_stream_id() -> u32 {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|since| since.subsec_nanos())
        .unwrap_or(0);
    let id = nanos.wrapping_mul(2_654_435_761) ^ std::process::id().wrapping_mul(0x9e37_79b9);
    if id == 0 { 1 } else { id }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ipv4_targets_take_the_default_port() {
        let address = resolve("192.168.1.20").expect("an IPv4 address");
        assert_eq!(address, "192.168.1.20:47120".parse().unwrap());
        let address = resolve("192.168.1.20:5000").expect("an IPv4 address and port");
        assert_eq!(address, "192.168.1.20:5000".parse().unwrap());
        let address = resolve("localhost").expect("localhost");
        assert!(address.is_ipv4(), "{address}");
        assert_eq!(address.port(), DEFAULT_PORT);
    }

    #[test]
    fn ipv6_is_rejected_in_words() {
        for target in ["::1", "[::1]", "[::1]:5000"] {
            let why = resolve(target).expect_err(target);
            assert!(why.contains("IPv6"), "{target}: {why}");
        }
        assert!(resolve("").is_err());
    }

    #[test]
    fn a_bad_name_says_which_name_failed() {
        let why = resolve("not a host name").expect_err("a bad name");
        assert!(why.contains("not a host name"), "{why}");
    }

    #[test]
    fn a_bracket_keeps_its_port() {
        assert_eq!(with_default_port("[::1]"), "[::1]:47120");
        assert_eq!(with_default_port("[::1]:5000"), "[::1]:5000");
        assert_eq!(with_default_port("host"), "host:47120");
        assert_eq!(with_default_port("host:5000"), "host:5000");
    }

    #[test]
    fn a_panicking_capture_thread_is_an_error() {
        let handle = thread::spawn(|| -> Result<(), String> { panic!("capture exploded") });
        let why = join_worker(handle).unwrap_err();
        assert!(why.contains("capture thread panicked"), "{why}");
        assert!(why.contains("capture exploded"), "{why}");
    }
}
