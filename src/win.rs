//! The Win32 calls that neither `wasapi` nor `std` wrap.
//!
//! Events and the wait that blocks on several at once, the socket's own
//! readiness event, Ctrl+C, the audio work class, and the process's own CPU
//! and memory use. Nothing here touches audio: it is the plumbing the two
//! audio paths run on.
//!
//! This is the one module with `unsafe` in it, and every block is a call that
//! has no safe alternative. The wrappers themselves are safe to use: a handle
//! is owned by the value that holds it and closed when that value goes.

#![allow(unsafe_code)]

use std::ffi::c_void;
use std::io;
use std::mem::size_of;
use std::os::windows::io::AsRawSocket;
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicPtr, Ordering};

use windows::Win32::Foundation::{CloseHandle, FILETIME, HANDLE, WAIT_OBJECT_0, WAIT_TIMEOUT};
use windows::Win32::Networking::WinSock::{
    FD_CLOSE, FD_READ, SO_RCVBUF, SOCKET, SOL_SOCKET, WSACloseEvent, WSACreateEvent, WSAEVENT,
    WSAEnumNetworkEvents, WSAEventSelect, WSANETWORKEVENTS, setsockopt,
};
use windows::Win32::System::Console::{
    CTRL_BREAK_EVENT, CTRL_C_EVENT, CTRL_CLOSE_EVENT, CTRL_LOGOFF_EVENT, CTRL_SHUTDOWN_EVENT,
    PHANDLER_ROUTINE, SetConsoleCtrlHandler,
};
use windows::Win32::System::ProcessStatus::{GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
use windows::Win32::System::Threading::{
    AvRevertMmThreadCharacteristics, AvSetMmThreadCharacteristicsW, CreateEventW,
    GetCurrentProcess, GetCurrentThread, GetProcessTimes, SetEvent, SetThreadPriority,
    THREAD_PRIORITY_ABOVE_NORMAL, WaitForMultipleObjects, WaitForSingleObject,
};
use windows::core::{BOOL, PCWSTR};

/// `"Audio"` as a wide string: the work class for threads that play or
/// capture audio.
const AUDIO_TASK: [u16; 6] = [65, 117, 100, 105, 111, 0];

/// An auto-reset event: once set, one wait returns and it clears itself.
pub struct Event {
    handle: HANDLE,
}

// A kernel event is made to be shared: any thread may set it or wait on it.
unsafe impl Send for Event {}
unsafe impl Sync for Event {}

impl Event {
    pub fn new() -> io::Result<Self> {
        // Not manual reset, and not set to begin with.
        let handle = unsafe { CreateEventW(None, false, false, PCWSTR::null()) }
            .map_err(io::Error::other)?;
        Ok(Self { handle })
    }

    pub fn handle(&self) -> HANDLE {
        self.handle
    }

    /// Wake whoever waits on it next. Harmless when nobody does.
    pub fn set(&self) {
        unsafe {
            let _ = SetEvent(self.handle);
        }
    }

    /// Wait up to `ms` milliseconds for it to be set.
    pub fn wait(&self, ms: u32) -> bool {
        wait_any(&[self.handle], ms) == Some(0)
    }
}

impl Drop for Event {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.handle);
        }
    }
}

/// Wait for any of `handles` to be set, and say which one was. `None` when
/// the time ran out, or when the wait itself failed.
pub fn wait_any(handles: &[HANDLE], ms: u32) -> Option<usize> {
    let r = unsafe { WaitForMultipleObjects(handles, false, ms) };
    if r == WAIT_TIMEOUT {
        return None;
    }
    let index = r.0.wrapping_sub(WAIT_OBJECT_0.0) as usize;
    (index < handles.len()).then_some(index)
}

static STOP_FLAG: AtomicBool = AtomicBool::new(false);
static STOP_EVENT: AtomicPtr<c_void> = AtomicPtr::new(ptr::null_mut());

/// What the audio paths need from a stop signal.
///
/// The CLI's process-wide [`Stop`] and the GUI's per-session [`SessionStop`]
/// both provide it, so neither audio path has to know which one it is running
/// under.
pub trait StopSignal: Send + Sync {
    fn handle(&self) -> HANDLE;
    fn is_stopped(&self) -> bool;
    fn set(&self);
}

/// The one stop signal of the process: Ctrl+C, Ctrl+Break, the console
/// closing, or an error that leaves nothing to do.
///
/// Only one may exist at a time, since it is what the console handler sets.
pub struct Stop {
    event: Event,
}

impl Stop {
    /// Create the stop signal and start listening for the console's own ways
    /// of asking the program to end.
    pub fn install() -> io::Result<Self> {
        let event = Event::new()?;
        STOP_FLAG.store(false, Ordering::Release);
        STOP_EVENT.store(event.handle().0, Ordering::Release);
        let handler: PHANDLER_ROUTINE = Some(console_handler);
        unsafe { SetConsoleCtrlHandler(handler, true) }.map_err(io::Error::other)?;
        Ok(Self { event })
    }

    pub fn handle(&self) -> HANDLE {
        self.event.handle()
    }

    pub fn is_stopped(&self) -> bool {
        STOP_FLAG.load(Ordering::Acquire)
    }

    /// Stop everything, as Ctrl+C would.
    pub fn set(&self) {
        STOP_FLAG.store(true, Ordering::Release);
        self.event.set();
    }
}

impl StopSignal for Stop {
    fn handle(&self) -> HANDLE {
        self.event.handle()
    }

    fn is_stopped(&self) -> bool {
        STOP_FLAG.load(Ordering::Acquire)
    }

    fn set(&self) {
        STOP_FLAG.store(true, Ordering::Release);
        self.event.set();
    }
}

impl Drop for Stop {
    fn drop(&mut self) {
        STOP_EVENT.store(ptr::null_mut(), Ordering::Release);
        let handler: PHANDLER_ROUTINE = Some(console_handler);
        unsafe {
            let _ = SetConsoleCtrlHandler(handler, false);
        }
    }
}

/// A stop signal for one audio session, independent of the process.
///
/// The GUI can start, stop and start again without touching the console
/// handler's static state. Each session owns its own event and flag, so an
/// old session cannot stop a new one.
pub struct SessionStop {
    event: Event,
    stopped: AtomicBool,
}

impl SessionStop {
    pub fn new() -> io::Result<Self> {
        Ok(Self {
            event: Event::new()?,
            stopped: AtomicBool::new(false),
        })
    }
}

impl StopSignal for SessionStop {
    fn handle(&self) -> HANDLE {
        self.event.handle()
    }

    fn is_stopped(&self) -> bool {
        self.stopped.load(Ordering::Acquire)
    }

    fn set(&self) {
        self.stopped.store(true, Ordering::Release);
        self.event.set();
    }
}

/// Sets the session's stop signal if the thread unwinds from a panic.
///
/// A normal return must not look like an external stop: the controller uses
/// that difference to report a worker that ended without being asked to. A
/// worker that returns an error sets the signal itself before returning.
pub struct StopOnDrop(pub std::sync::Arc<dyn StopSignal>);

impl Drop for StopOnDrop {
    fn drop(&mut self) {
        if std::thread::panicking() {
            self.0.set();
        }
    }
}

/// Runs on a thread of the system's own. It may only touch atomics and one
/// event handle, and must not allocate or lock, so it does exactly that.
unsafe extern "system" fn console_handler(kind: u32) -> BOOL {
    match kind {
        CTRL_C_EVENT | CTRL_BREAK_EVENT | CTRL_CLOSE_EVENT | CTRL_LOGOFF_EVENT
        | CTRL_SHUTDOWN_EVENT => {
            STOP_FLAG.store(true, Ordering::Release);
            let handle = STOP_EVENT.load(Ordering::Acquire);
            if !handle.is_null() {
                unsafe {
                    let _ = SetEvent(HANDLE(handle));
                }
            }
            BOOL(1)
        }
        _ => BOOL(0),
    }
}

/// The audio work class, which keeps a thread's periods even when the machine
/// is busy. Reverted when the value goes, so it covers a thread's work.
pub struct MmThread {
    handle: HANDLE,
}

impl MmThread {
    /// Join the audio work class on this thread. `None` if the system does not
    /// offer it, which is not fatal: the thread then runs as an ordinary one.
    pub fn audio() -> Option<Self> {
        let mut index = 0u32;
        let handle =
            unsafe { AvSetMmThreadCharacteristicsW(PCWSTR(AUDIO_TASK.as_ptr()), &mut index) }
                .ok()?;
        Some(Self { handle })
    }
}

impl Drop for MmThread {
    fn drop(&mut self) {
        unsafe {
            let _ = AvRevertMmThreadCharacteristics(self.handle);
        }
    }
}

/// One step above normal, so that a period that is ready is not held back by
/// ordinary work. Not the highest: the audio engine and the game stay ahead.
pub fn raise_thread_priority() -> io::Result<()> {
    unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_ABOVE_NORMAL) }
        .map_err(io::Error::other)
}

/// CPU time the whole process has used, in 100 ns units: kernel and user.
pub fn process_times() -> io::Result<(u64, u64)> {
    let mut creation = FILETIME::default();
    let mut exit = FILETIME::default();
    let mut kernel = FILETIME::default();
    let mut user = FILETIME::default();
    unsafe {
        GetProcessTimes(
            GetCurrentProcess(),
            &mut creation,
            &mut exit,
            &mut kernel,
            &mut user,
        )
    }
    .map_err(io::Error::other)?;
    Ok((ticks(kernel), ticks(user)))
}

fn ticks(t: FILETIME) -> u64 {
    (t.dwHighDateTime as u64) << 32 | t.dwLowDateTime as u64
}

/// The process's working set now and the largest it has been, in bytes.
pub fn working_set() -> io::Result<(usize, usize)> {
    let (working, peak, _private) = memory_usage()?;
    Ok((working, peak))
}

/// Working set, peak working set, and private bytes (the commit charge), in
/// bytes. Private bytes is what the process has asked the system to back with
/// physical memory or the page file; it is a better long-run growth signal
/// than the working set, which the system may trim at any time.
pub fn memory_usage() -> io::Result<(usize, usize, usize)> {
    let mut counters = PROCESS_MEMORY_COUNTERS {
        cb: size_of::<PROCESS_MEMORY_COUNTERS>() as u32,
        ..Default::default()
    };
    unsafe { GetProcessMemoryInfo(GetCurrentProcess(), &mut counters, counters.cb) }
        .map_err(io::Error::other)?;
    Ok((
        counters.WorkingSetSize,
        counters.PeakWorkingSetSize,
        counters.PagefileUsage,
    ))
}

/// The socket's readiness event, as `WSAEventSelect` makes it: one wait that
/// covers every datagram that arrives, instead of a poll per packet.
pub struct SocketEvent {
    socket: SOCKET,
    event: WSAEVENT,
}

impl SocketEvent {
    /// Watch `socket` for arriving data and for the peer closing. The socket
    /// is put in non-blocking mode by the same call, so a read that has
    /// nothing to return fails with `WouldBlock`, which the read loop expects.
    pub fn new(socket: &std::net::UdpSocket) -> io::Result<Self> {
        let raw = SOCKET(socket.as_raw_socket() as usize);
        let event = unsafe { WSACreateEvent() }.map_err(io::Error::other)?;
        let r = unsafe { WSAEventSelect(raw, Some(event), FD_READ as i32 | FD_CLOSE as i32) };
        if r != 0 {
            unsafe {
                let _ = WSACloseEvent(event);
            }
            return Err(io::Error::last_os_error());
        }
        Ok(Self { socket: raw, event })
    }

    /// The event as a handle to wait on.
    pub fn handle(&self) -> HANDLE {
        HANDLE(self.event.0 as *mut c_void)
    }

    /// Wait for something to read or for the socket to go, and say which:
    /// `(readable, closed)`. `None` if nothing happened within `ms`.
    pub fn wait(&self, ms: u32) -> Option<(bool, bool)> {
        if unsafe { WaitForSingleObject(self.handle(), ms) } != WAIT_OBJECT_0 {
            return None;
        }
        let mut events = WSANETWORKEVENTS::default();
        if unsafe { WSAEnumNetworkEvents(self.socket, self.event, &mut events) } != 0 {
            return None;
        }
        let flags = events.lNetworkEvents;
        // An error on a reported event means the socket is no use any more.
        let error = |index: usize| events.iErrorCode[index] != 0;
        let readable = flags & FD_READ as i32 != 0;
        let closed = flags & FD_CLOSE as i32 != 0;
        let broken = (readable && error(0)) || (closed && error(5));
        Some((readable && !broken, closed || broken))
    }
}

impl Drop for SocketEvent {
    fn drop(&mut self) {
        unsafe {
            let _ = WSAEventSelect(self.socket, None, 0);
            let _ = WSACloseEvent(self.event);
        }
    }
}

/// Ask for a bigger receive buffer on a socket, so that a burst of packets is
/// held rather than dropped. Best effort: the system may clamp it, and a small
/// buffer only costs packets in a burst.
pub fn set_receive_buffer(socket: &std::net::UdpSocket, bytes: u32) -> io::Result<()> {
    let raw = SOCKET(socket.as_raw_socket() as usize);
    let value = bytes.to_ne_bytes();
    let r = unsafe { setsockopt(raw, SOL_SOCKET, SO_RCVBUF, Some(&value)) };
    if r != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_event_wakes_one_wait_and_clears_itself() {
        let event = Event::new().unwrap();
        assert!(!event.wait(0));
        event.set();
        assert!(event.wait(0));
        // Auto-reset: the next wait has to be told again.
        assert!(!event.wait(0));
    }

    #[test]
    fn a_wait_says_which_handle_was_set() {
        let a = Event::new().unwrap();
        let b = Event::new().unwrap();
        b.set();
        assert_eq!(wait_any(&[a.handle(), b.handle()], 100), Some(1));
        assert_eq!(wait_any(&[a.handle(), b.handle()], 0), None);
        a.set();
        assert_eq!(wait_any(&[a.handle(), b.handle()], 0), Some(0));
    }

    #[test]
    fn a_stop_is_announced_through_its_event() {
        let stop = Stop::install().expect("a console handler");
        assert!(!stop.is_stopped());
        assert_eq!(wait_any(&[stop.handle()], 50), None);
        stop.set();
        assert!(stop.is_stopped());
        // Whoever is waiting for the stop is woken at once, not after a look.
        assert_eq!(wait_any(&[stop.handle()], 1_000), Some(0));
    }

    #[test]
    fn a_socket_event_wakes_for_a_datagram() {
        let rx = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let tx = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        let watch = SocketEvent::new(&rx).unwrap();
        assert_eq!(watch.wait(0), None);
        tx.send_to(b"hello", rx.local_addr().unwrap()).unwrap();
        let mut woken = None;
        for _ in 0..100 {
            if let Some(state) = watch.wait(10) {
                woken = Some(state);
                break;
            }
        }
        assert_eq!(woken, Some((true, false)));
        let mut buf = [0u8; 16];
        let (n, from) = rx.recv_from(&mut buf).unwrap();
        assert_eq!(&buf[..n], b"hello");
        assert_eq!(from, tx.local_addr().unwrap());
        // The queue is empty again, and the event does not stay set.
        assert_eq!(watch.wait(0), None);
    }

    #[test]
    fn the_process_knows_its_own_time_and_memory() {
        // A process that has only just started is still at zero, so give it
        // something to have spent time on.
        let mut x = 0u64;
        for i in 0..20_000_000u64 {
            x = x.wrapping_add(i ^ (x >> 3));
        }
        assert!(x != 0);
        let (kernel, user) = process_times().unwrap();
        assert!(kernel + user > 0, "no CPU time: {kernel} {user}");
        let (ws, peak) = working_set().unwrap();
        assert!(ws > 0 && peak >= ws, "{ws} {peak}");
    }
}
