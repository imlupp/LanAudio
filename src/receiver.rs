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
use crate::win::{self, Event, MmThread, SocketEvent, Stop};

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
pub fn run(options: Options, counters: Arc<Counters>, stop: Arc<Stop>) -> Result<(), String> {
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
        let (idle, wake, change) = (idle.clone(), wake.clone(), change.clone());
        let (stop, failure) = (stop.clone(), failure.clone());
        thread::Builder::new()
            .name("render".to_owned())
            .spawn(move || {
                render_thread(
                    options, counters, idle, wake, change, stop, failure, handoff,
                )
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
            let _ = render.join();
            return Err("the audio thread stopped before it started".to_owned());
        }
    };

    let udp = {
        let (counters, idle, wake) = (counters.clone(), idle.clone(), wake.clone());
        let (stop, failure) = (stop.clone(), failure.clone());
        let from = options.from;
        thread::Builder::new()
            .name("udp".to_owned())
            .spawn(move || {
                udp_thread(
                    socket, writer, &counters, &idle, &wake, &stop, from, &failure,
                );
            })
            .map_err(|error| error.to_string())?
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
    stop.set();
    let _ = udp.join();
    let _ = render.join();

    match failure.take() {
        Some(why) => Err(why),
        None => Ok(()),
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
    counters: Arc<Counters>,
    idle: Arc<AtomicBool>,
    wake: Arc<Event>,
    change: Arc<Event>,
    stop: Arc<Stop>,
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
    idle: Arc<AtomicBool>,
    wake: Arc<Event>,
    change: Arc<Event>,
    stop: Arc<Stop>,
    failure: Failure,
    handoff: mpsc::Sender<Result<jitter::Writer, String>>,
) -> Result<(), String> {
    // The audio objects are made and used on this thread alone.
    initialize_mta()
        .ok()
        .map_err(|error| format!("cannot start COM on the audio thread: {error}"))?;
    // Windows should schedule this thread as an audio thread, not as a game.
    let _mmcss = MmThread::audio();

    let sink = match open_sink(options.device.as_deref(), &stop, &change, false) {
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
    stop: &Stop,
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
            self.player
                .render(frames, &mut self.out, self.options.volume);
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
            &self.stop,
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

/// Take packets off the socket until the receiver is stopped.
#[allow(clippy::too_many_arguments)]
fn udp_thread(
    socket: UdpSocket,
    mut writer: jitter::Writer,
    counters: &Counters,
    idle: &AtomicBool,
    wake: &Event,
    stop: &Stop,
    from: Option<IpAddr>,
    failure: &Failure,
) {
    let watch = match SocketEvent::new(&socket) {
        Ok(watch) => watch,
        Err(error) => {
            failure.set(format!("cannot watch the socket: {error}"));
            stop.set();
            return;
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
            _ => continue,
        }
        // Take everything the socket has; the next recv is what says it is
        // empty again.
        while let Ok((len, from_addr)) = socket.recv_from(&mut datagram) {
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
            // One definition of received bytes: the whole LanAudio datagram,
            // header included, counted once here and nowhere else. The writer
            // counts the packet and decides whether the stream may have it.
            counters.rx_bytes.fetch_add(len as u64, Ordering::Relaxed);
            writer.push_from(&header, payload, from_addr);
            // The player may have let the device go: this is what brings it
            // back. Checking before and after the push closes the window
            // where the player goes idle between the two.
            if idle.load(Ordering::Acquire) {
                wake.set();
            }
        }
    }
}
