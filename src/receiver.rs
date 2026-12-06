//! The receiving end: packets off the network, audio onto a device.
//!
//! Two threads do the work. One takes datagrams off the socket and puts them
//! into the jitter buffer; it only runs when the socket says there is
//! something to read. The other owns the playback device and sleeps until the
//! device wants more audio, or until a packet arrives while it has let the
//! device go. Neither of them polls, allocates, locks or logs while playing.

use std::net::{IpAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use crate::say;
use wasapi::{
    DeviceEnumerator, DeviceEventCallbacks, DeviceEventRegistration, DeviceState, Direction,
    initialize_mta,
};

use crate::audio::format::Format;
use crate::buffer::jitter;
use crate::buffer::playback::{MAX_BLOCK, Playback};
use crate::network::protocol::{self, MAX_DATAGRAM_LEN};
use crate::output::{self, Sink};
use crate::stats::{Counters, Reporter, Role};
use crate::volume::VolumeControl;
use crate::win::{self, Event, MmThread, SocketEvent, StopOnDrop, StopSignal};

/// The receive buffer asked of the socket: a quarter of a second of audio at
/// the default packet size, so that a burst of packets is never dropped by the
/// kernel while this thread is busy with the previous one.
const SOCKET_BUFFER: u32 = 256 * 1024;

/// The longest a wait may last before the loop looks around again. With
/// nothing arriving and nothing playing, this is the only wake-up there is.
const LOOK_MS: u32 = 1_000;

/// What the receiver was asked to do.
#[derive(Clone)]
pub struct Options {
    pub port: u16,
    pub device: Option<String>,
    pub buffer_ms: u64,
    pub volume: f32,
    pub from: Option<IpAddr>,
    pub stats: bool,
}

/// Receive until the process is stopped.
///
/// Returns an error only if the receiver cannot be set up or the audio device
/// fails in a way that trying again cannot mend.
pub fn run(
    options: Options,
    counters: Arc<Counters>,
    stop: Arc<dyn StopSignal>,
    volume: Arc<VolumeControl>,
) -> Result<(), String> {
    let socket = bind(options.port)?;
    say!(
        "listening on port {}{}",
        options.port,
        match options.from {
            Some(from) => format!(", taking audio from {from} only"),
            None => String::new(),
        }
    );

    let failure = Failure::default();
    let idle = Arc::new(AtomicBool::new(true));
    let wake = Arc::new(Event::new().map_err(|error| error.to_string())?);
    let change = Arc::new(Event::new().map_err(|error| error.to_string())?);

    // The device is opened, used and closed on one thread. It hands back the
    // writing end of the jitter buffer once it knows what rate it plays at,
    // because the buffer is measured in the sender's frames.
    let (handoff, first) = mpsc::channel();
    let render = {
        let (options, counters) = (options.clone(), counters.clone());
        let volume = volume.clone();
        let (idle, wake, change) = (idle.clone(), wake.clone(), change.clone());
        let (stop, failure) = (stop.clone(), failure.clone());
        let stop_on_drop = stop.clone();
        let error_stop = stop.clone();
        thread::Builder::new()
            .name("render".to_owned())
            .spawn(move || {
                let _stop_on_drop = StopOnDrop(stop_on_drop);
                let result = render_thread(
                    options, counters, volume, idle, wake, change, stop, failure, handoff,
                );
                if result.is_err() {
                    error_stop.set();
                }
                result
            })
            .map_err(|error| error.to_string())?
    };

    let writer = match first.recv() {
        Ok(Ok(writer)) => writer,
        Ok(Err(why)) => {
            stop.set();
            let _ = render.join();
            return Err(why);
        }
        Err(_) => {
            stop.set();
            return match render.join() {
                Ok(Ok(())) => Err("the audio thread stopped before it started".to_owned()),
                Ok(Err(why)) => Err(why),
                Err(payload) => Err(format!(
                    "the audio thread panicked before it started: {}",
                    panic_message(payload)
                )),
            };
        }
    };

    let udp = {
        let (counters, idle, wake) = (counters.clone(), idle.clone(), wake.clone());
        let (worker_stop, failure) = (stop.clone(), failure.clone());
        let stop_on_drop = worker_stop.clone();
        let from = options.from;
        match thread::Builder::new()
            .name("udp".to_owned())
            .spawn(move || {
                let _stop_on_drop = StopOnDrop(stop_on_drop);
                let result = udp_thread(
                    socket,
                    writer,
                    &counters,
                    &idle,
                    &wake,
                    worker_stop.as_ref(),
                    from,
                    &failure,
                );
                if result.is_err() {
                    worker_stop.set();
                }
                result
            }) {
            Ok(handle) => handle,
            Err(error) => {
                // The render thread is already running. Do not detach it:
                // signal it and wait, or a failed start would leave a live
                // audio thread behind.
                stop.set();
                let _ = render.join();
                return Err(format!("cannot start the network thread: {error}"));
            }
        }
    };

    // Wait for either thread to stop, which means the receiver is over.
    let mut reporter = Reporter::new(counters, Role::Receiver);
    while !stop.is_stopped() && !render.is_finished() && !udp.is_finished() {
        if options.stats {
            reporter.tick();
            win::wait_any(&[stop.handle()], LOOK_MS);
        } else {
            // A worker that fails sets the stop event, so the main thread does
            // not need to poll for one. Five seconds is only a backstop.
            win::wait_any(&[stop.handle()], 5_000);
        }
    }
    let stopped = stop.is_stopped();
    stop.set();
    let result = finish_workers(udp, render, &failure);
    if result.is_ok() && !stopped {
        return Err("the receiver stopped without being asked to".to_owned());
    }
    result
}

/// Join both workers and turn a panic into an error.
///
/// A business error recorded by a worker is reported first: it says more than
/// "the thread panicked". Only when no worker recorded one does a panic or a
/// bare `Err` become the process's error.
fn finish_workers(
    udp: thread::JoinHandle<Result<(), String>>,
    render: thread::JoinHandle<Result<(), String>>,
    failure: &Failure,
) -> Result<(), String> {
    let udp_result = join_worker("network", udp);
    let render_result = join_worker("audio", render);
    if let Some(why) = failure.take() {
        return Err(why);
    }
    udp_result?;
    render_result?;
    Ok(())
}

fn join_worker(name: &str, handle: thread::JoinHandle<Result<(), String>>) -> Result<(), String> {
    match handle.join() {
        Ok(result) => result,
        Err(payload) => Err(format!(
            "the {name} thread panicked: {}",
            panic_message(payload)
        )),
    }
}

fn panic_message(payload: Box<dyn std::any::Any + Send>) -> String {
    if let Some(text) = payload.downcast_ref::<&str>() {
        (*text).to_owned()
    } else if let Some(text) = payload.downcast_ref::<String>() {
        text.clone()
    } else {
        "no message".to_owned()
    }
}

/// Bind the port on every interface.
fn bind(port: u16) -> Result<UdpSocket, String> {
    let socket = UdpSocket::bind(("0.0.0.0", port))
        .map_err(|error| format!("cannot listen on port {port}: {error}"))?;
    // A bigger buffer is a nicety, not a requirement: the receiver works with
    // whatever the system grants.
    let _ = win::set_receive_buffer(&socket, SOCKET_BUFFER);
    Ok(socket)
}

/// The first thing that went wrong, if anything did.
#[derive(Clone, Default)]
struct Failure(Arc<Mutex<Option<String>>>);

impl Failure {
    fn set(&self, what: String) {
        let mut slot = self.0.lock().expect("the failure slot is never poisoned");
        if slot.is_none() {
            *slot = Some(what);
        }
    }

    fn take(&self) -> Option<String> {
        self.0
            .lock()
            .expect("the failure slot is never poisoned")
            .take()
    }
}

/// Everything the render thread owns. All of it is made on that thread.
struct Render {
    /// Declared first so that it is dropped before the events it points at.
    _devices: Option<DeviceEventRegistration>,
    options: Options,
    sink: Sink,
    player: Playback,
    volume: Arc<VolumeControl>,
    /// The gain last written to the device, for the short ramp to a new one.
    gain: f32,
    counters: Arc<Counters>,
    idle: Arc<AtomicBool>,
    wake: Arc<Event>,
    change: Arc<Event>,
    stop: Arc<dyn StopSignal>,
    /// Whether a device has ever opened. A named device that was never found
    /// is a typo; one that disappears later is waited for.
    opened_once: bool,
    /// Stereo frames from the player, and the bytes the device is handed.
    out: Vec<f32>,
    bytes: Vec<u8>,
}

#[allow(clippy::too_many_arguments)]
fn render_thread(
    options: Options,
    counters: Arc<Counters>,
    volume: Arc<VolumeControl>,
    idle: Arc<AtomicBool>,
    wake: Arc<Event>,
    change: Arc<Event>,
    stop: Arc<dyn StopSignal>,
    failure: Failure,
    handoff: mpsc::Sender<Result<jitter::Writer, String>>,
) -> Result<(), String> {
    // The audio objects are made and used on this thread alone.
    initialize_mta()
        .ok()
        .map_err(|error| format!("cannot start COM on the audio thread: {error}"))?;
    // Windows should schedule this thread as an audio thread, not as a game.
    let _mmcss = MmThread::audio();

    let sink = match open_sink(options.device.as_deref(), stop.as_ref(), &change, false) {
        Ok(Some(sink)) => sink,
        Ok(None) => return Ok(()),
        Err(why) => {
            let _ = handoff.send(Err(why.clone()));
            return Err(why);
        }
    };
    say!("{}", sink.describe());
    let (writer, player) = Playback::at_rate(options.buffer_ms, sink.rate, counters.clone());
    if handoff.send(Ok(writer)).is_err() {
        // Nobody is going to feed this player.
        return Ok(());
    }
    let devices = watch_devices(&change);

    let out = vec![0.0f32; 2 * MAX_BLOCK];
    let bytes = vec![0u8; MAX_BLOCK * sink.channels * sink.kind.bytes()];
    let mut render = Render {
        _devices: devices,
        options,
        sink,
        player,
        gain: volume.effective_gain(),
        volume,
        counters,
        idle,
        wake,
        change,
        stop: stop.clone(),
        opened_once: true,
        out,
        bytes,
    };
    let result = render.run();
    if let Err(why) = &result {
        failure.set(why.clone());
        stop.set();
    }
    result
}

/// Ask to be told when the devices change.
///
/// Failure is not fatal: the render thread looks at the device once a second
/// anyway, so a missed notification only delays a reopen.
fn watch_devices(change: &Arc<Event>) -> Option<DeviceEventRegistration> {
    let enumerator = DeviceEnumerator::new().ok()?;
    let mut callbacks = DeviceEventCallbacks::new();
    let notify = change.clone();
    callbacks.set_default_device_callback(move |_, _, _| notify.set());
    let notify = change.clone();
    callbacks.set_device_state_callback(move |_, _| notify.set());
    enumerator.register_notification_callback(callbacks).ok()
}

/// Open the playback device, waiting for one to be free if need be.
///
/// A name that picks out no device at startup is the user's mistake and is
/// reported at once. Once a device has opened, its disappearance is treated as
/// temporary: the receiver waits, with a throttled message, until it comes
/// back or another one becomes the default.
fn open_sink(
    wanted: Option<&str>,
    stop: &dyn StopSignal,
    change: &Event,
    had_device: bool,
) -> Result<Option<Sink>, String> {
    let mut tries = 0u32;
    loop {
        match Sink::open(wanted) {
            Ok(sink) => return Ok(Some(sink)),
            Err(error @ output::Error::NotFound(_)) if !had_device => return Err(error.to_string()),
            Err(error) => {
                if tries.is_multiple_of(10) {
                    say!("cannot open a playback device: {error}; still trying");
                }
                tries = tries.wrapping_add(1);
                if stop.is_stopped() {
                    return Ok(None);
                }
                win::wait_any(&[stop.handle(), change.handle()], LOOK_MS);
            }
        }
    }
}

impl Render {
    /// Play until the receiver is stopped.
    fn run(&mut self) -> Result<(), String> {
        let mut looked = Instant::now();
        'device: loop {
            if self.stop.is_stopped() {
                return Ok(());
            }
            // Nothing is playing while there is too little to play.
            self.player.suspend();
            self.idle.store(true, Ordering::Release);

            // Wait for a target depth of audio, looking at the device now and
            // then in case it is no longer the one to play to.
            loop {
                if self.stop.is_stopped() {
                    return Ok(());
                }
                if self.player.is_ready() {
                    break;
                }
                let reason = win::wait_any(
                    &[self.wake.handle(), self.stop.handle(), self.change.handle()],
                    LOOK_MS,
                );
                if reason.is_some() {
                    self.counters.render_wakeups.fetch_add(1, Ordering::Relaxed);
                }
                if reason == Some(1) {
                    return Ok(());
                }
                if self.time_to_look(reason, &mut looked) && !self.device_ok() {
                    if !self.reopen()? {
                        return Ok(());
                    }
                    continue 'device;
                }
            }

            // Start with one period of audio already in the device, so that
            // the first thing heard is the stream and not a hole. The whole
            // buffer is not pre-rolled: that would add its full length to the
            // latency for no protection.
            if let Err(error) = self.prefill() {
                if error.device_gone() {
                    if !self.reopen()? {
                        return Ok(());
                    }
                    continue 'device;
                }
                return Err(error.to_string());
            }
            if let Err(error) = self.sink.start() {
                if error.device_gone() {
                    if !self.reopen()? {
                        return Ok(());
                    }
                    continue 'device;
                }
                return Err(error.to_string());
            }
            self.idle.store(false, Ordering::Release);
            say!("the stream is playing");

            loop {
                let reason = win::wait_any(
                    &[self.sink.event(), self.stop.handle(), self.change.handle()],
                    LOOK_MS,
                );
                if reason.is_some() {
                    self.counters.render_wakeups.fetch_add(1, Ordering::Relaxed);
                }
                if reason == Some(1) {
                    let _ = self.sink.stop();
                    return Ok(());
                }
                if self.time_to_look(reason, &mut looked) && !self.device_ok() {
                    let _ = self.sink.stop();
                    if !self.reopen()? {
                        return Ok(());
                    }
                    continue 'device;
                }
                if reason != Some(0) {
                    // A notification, or a look that found nothing to do.
                    continue;
                }
                if let Err(error) = self.fill() {
                    let _ = self.sink.stop();
                    if error.device_gone() {
                        if !self.reopen()? {
                            return Ok(());
                        }
                        continue 'device;
                    }
                    return Err(error.to_string());
                }
                if self.player.is_idle() {
                    // Nothing has come in for a second: let the device go and
                    // wait for the stream to come back.
                    let _ = self.sink.stop();
                    let _ = self.sink.reset();
                    say!("the stream stopped; letting the device go");
                    continue 'device;
                }
            }
        }
    }

    /// Fill one device period before starting. WASAPI's event-driven shared
    /// mode signals when a period of space is available; starting with a
    /// period of data in the buffer means the first event does not find an
    /// empty device. More than one period here would only add latency.
    fn prefill(&mut self) -> Result<(), output::Error> {
        self.fill_up_to(Some(self.sink.period))
    }

    /// Give the device all the space it says it has.
    ///
    /// The event is a hint that at least one period is free, not a limit on
    /// how much may be written. If the thread was delayed, `GetCurrentPadding`
    /// can show several periods of space; writing only one would leave the
    /// device short and make the next wake-up late. Writing the real free
    /// space, in bounded blocks, catches up in one pass. The device buffer
    /// itself is the upper bound, so no latency is invented here.
    fn fill(&mut self) -> Result<(), output::Error> {
        self.fill_up_to(None)
    }

    fn fill_up_to(&mut self, limit: Option<u32>) -> Result<(), output::Error> {
        let free = self.sink.free()?;
        let mut left = limit.map_or(free, |limit| free.min(limit)) as usize;
        while left > 0 {
            let frames = left.min(MAX_BLOCK);
            let target = self.volume.effective_gain();
            if (target - self.gain).abs() <= 1e-6 {
                self.player.render(frames, &mut self.out, target);
            } else {
                // One block is 10 ms at 48 kHz: short enough not to be heard
                // as a step, long enough not to be a click. The buffer keeps
                // playing; nothing is reset and the device is not touched.
                self.player.render(frames, &mut self.out, 1.0);
                ramp_gain(&mut self.out, frames, self.gain, target);
                self.gain = target;
            }
            self.sink.write(frames, &self.out, &mut self.bytes)?;
            left -= frames;
        }
        Ok(())
    }

    /// Whether it is time to look at the device: a notification came in, or
    /// five seconds have passed since the last look.
    ///
    /// The look costs a few milliseconds of COM work, so it is a backstop for
    /// a notification that never came, not something to do every second.
    fn time_to_look(&mut self, reason: Option<usize>, looked: &mut Instant) -> bool {
        let now = Instant::now();
        let notified = reason == Some(2);
        let due = notified || now.duration_since(*looked) >= Duration::from_secs(5);
        if due {
            *looked = now;
        }
        due
    }

    /// Whether the device the stream is on is still the one to play to.
    ///
    /// A named device stays the one to use for as long as it is there; an
    /// unnamed one follows the default device.
    fn device_ok(&self) -> bool {
        let Ok(enumerator) = DeviceEnumerator::new() else {
            return false;
        };
        let named = self.options.device.is_some();
        let device = if named {
            enumerator.get_device(&self.sink.id)
        } else {
            enumerator.get_default_device(Direction::Render)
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
        let same_device = named || device.get_id().is_ok_and(|id| id == self.sink.id);
        if !same_device {
            return false;
        }
        // A format change on the same endpoint also needs a new stream: the
        // one open now was initialized for the old mix format.
        device
            .get_iaudioclient()
            .ok()
            .and_then(|client| client.get_mixformat().ok())
            .and_then(|mix| Format::from_mix_format(&mix).ok())
            == self.sink.mix
    }

    /// Open a playback device again, waiting for one to appear if need be.
    ///
    /// False means the receiver was stopped while waiting.
    fn reopen(&mut self) -> Result<bool, String> {
        self.counters.device_reopens.fetch_add(1, Ordering::Relaxed);
        let _ = self.sink.stop();
        let _ = self.sink.reset();
        // No sound from the old stream may survive the switch.
        self.player.suspend();
        let Some(sink) = open_sink(
            self.options.device.as_deref(),
            self.stop.as_ref(),
            &self.change,
            self.opened_once,
        )?
        else {
            return Ok(false);
        };
        self.opened_once = true;
        // The old device's rate and channel layout say nothing about this one.
        self.player.set_rate(sink.rate);
        let room = MAX_BLOCK * sink.channels * sink.kind.bytes();
        if self.bytes.len() < room {
            self.bytes.resize(room, 0);
        }
        say!("{}", sink.describe());
        self.sink = sink;
        Ok(true)
    }
}

/// Ramp every frame from `from` to `to`, with the last frame reaching `to`.
///
/// A volume move is spread over the block that is being written, so it is a
/// slope rather than a step. The clamp is the same one the playback path uses,
/// so a GUI gain of 1.0 can never leave the device's range.
fn ramp_gain(out: &mut [f32], frames: usize, from: f32, to: f32) {
    let step = (to - from) / frames as f32;
    for (k, frame) in out[..frames * 2]
        .as_chunks_mut::<2>()
        .0
        .iter_mut()
        .enumerate()
    {
        let gain = from + step * (k + 1) as f32;
        frame[0] = (frame[0] * gain).clamp(-1.0, 1.0);
        frame[1] = (frame[1] * gain).clamp(-1.0, 1.0);
    }
}

/// Take packets off the socket until the receiver is stopped.
#[allow(clippy::too_many_arguments)]
fn udp_thread(
    socket: UdpSocket,
    mut writer: jitter::Writer,
    counters: &Counters,
    idle: &AtomicBool,
    wake: &Event,
    stop: &dyn StopSignal,
    from: Option<IpAddr>,
    failure: &Failure,
) -> Result<(), String> {
    let watch = match SocketEvent::new(&socket) {
        Ok(watch) => watch,
        Err(error) => {
            let why = format!("cannot watch the socket: {error}");
            failure.set(why.clone());
            stop.set();
            return Err(why);
        }
    };
    let mut datagram = [0u8; MAX_DATAGRAM_LEN + 1];

    while !stop.is_stopped() {
        // One wait for whatever has arrived, then take all of it: a wait per
        // packet would be a wake-up per packet.
        let woken = watch.wait(LOOK_MS);
        if woken.is_some() {
            counters.udp_wakeups.fetch_add(1, Ordering::Relaxed);
        }
        match woken {
            Some((true, _)) => {}
            Some((false, true)) => {
                let why = "the UDP socket closed".to_owned();
                failure.set(why.clone());
                stop.set();
                return Err(why);
            }
            _ => continue,
        }
        // Take everything the socket has; the next recv is what says it is
        // empty again.
        loop {
            match socket.recv_from(&mut datagram) {
                Ok((len, from_addr)) => {
                    counters.rx_datagrams.fetch_add(1, Ordering::Relaxed);
                    if let Some(wanted) = from
                        && from_addr.ip() != wanted
                    {
                        counters.rx_rejected.fetch_add(1, Ordering::Relaxed);
                        continue;
                    }
                    let Ok((header, payload)) = protocol::decode(&datagram[..len]) else {
                        counters.rx_invalid.fetch_add(1, Ordering::Relaxed);
                        continue;
                    };
                    // One definition of received bytes: the whole LanAudio
                    // datagram, header included, counted once here and nowhere
                    // else. The writer counts the packet and decides whether
                    // the stream may have it.
                    counters.rx_bytes.fetch_add(len as u64, Ordering::Relaxed);
                    writer.push_from(&header, payload, from_addr);
                    // The player may have let the device go: this is what
                    // brings it back. Checking before and after the push closes
                    // the window where the player goes idle between the two.
                    if idle.load(Ordering::Acquire) {
                        wake.set();
                    }
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(error) => {
                    let why = format!("cannot receive audio: {error}");
                    failure.set(why.clone());
                    stop.set();
                    return Err(why);
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ok_worker() -> thread::JoinHandle<Result<(), String>> {
        thread::spawn(|| Ok(()))
    }

    #[test]
    fn a_clean_stop_is_not_an_error() {
        let failure = Failure::default();
        assert!(finish_workers(ok_worker(), ok_worker(), &failure).is_ok());
    }

    #[test]
    fn a_panicking_network_thread_is_an_error() {
        let failure = Failure::default();
        let udp = thread::spawn(|| -> Result<(), String> { panic!("network exploded") });
        let why = finish_workers(udp, ok_worker(), &failure).unwrap_err();
        assert!(why.contains("network thread panicked"), "{why}");
        assert!(why.contains("network exploded"), "{why}");
    }

    #[test]
    fn a_panicking_audio_thread_is_an_error() {
        let failure = Failure::default();
        let render = thread::spawn(|| -> Result<(), String> { panic!("audio exploded") });
        let why = finish_workers(ok_worker(), render, &failure).unwrap_err();
        assert!(why.contains("audio thread panicked"), "{why}");
        assert!(why.contains("audio exploded"), "{why}");
    }

    #[test]
    fn a_worker_error_is_an_error_even_without_a_failure_slot() {
        let failure = Failure::default();
        let udp = thread::spawn(|| Err("socket broke".to_owned()));
        let why = finish_workers(udp, ok_worker(), &failure).unwrap_err();
        assert_eq!(why, "socket broke");
    }

    #[test]
    fn a_volume_ramp_is_continuous_and_ends_at_the_target() {
        let mut out = vec![0.5f32; 2 * 480];
        ramp_gain(&mut out, 480, 0.0, 1.0);
        assert!((out[0] - 0.5 / 480.0).abs() < 1e-6, "{}", out[0]);
        assert!((out[2 * 479] - 0.5).abs() < 1e-6, "{}", out[2 * 479]);
        let mut last = 0.0;
        for frame in out.as_chunks::<2>().0 {
            assert!(frame[0] >= last - 1e-6);
            last = frame[0];
        }
    }

    #[test]
    fn a_volume_ramp_can_go_to_silence() {
        let mut out = vec![1.0f32; 2 * 480];
        ramp_gain(&mut out, 480, 1.0, 0.0);
        assert_eq!(out[0], 1.0 - 1.0 / 480.0);
        assert_eq!(out[2 * 479], 0.0);
    }

    #[test]
    fn a_recorded_business_error_wins_over_a_panic() {
        let failure = Failure::default();
        let slot = failure.clone();
        let render = thread::spawn(move || {
            slot.set("the playback device failed".to_owned());
            Err("the playback device failed".to_owned())
        });
        let udp = thread::spawn(|| -> Result<(), String> { panic!("network exploded") });
        let why = finish_workers(udp, render, &failure).unwrap_err();
        assert_eq!(why, "the playback device failed");
    }
}
