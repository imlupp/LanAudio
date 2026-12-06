//! One audio session at a time, controlled from the window thread.
//!
//! The engine owns the worker handle and the per-session stop event. It never
//! blocks the window thread: stopping asks the worker to leave, and the worker
//! posts [`SESSION_DONE`] when it has actually gone.

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::UI::WindowsAndMessaging::{PostMessageW, WM_APP};

use crate::receiver;
use crate::sender;
use crate::stats::Counters;
use crate::volume::VolumeControl;
use crate::win::{SessionStop, StopSignal};

use super::config::Role;

/// Posted to the window when the worker has returned, for any reason.
pub const SESSION_DONE: u32 = WM_APP + 2;

#[derive(Clone, Debug)]
pub enum RunSettings {
    Receive {
        port: u16,
        device: Option<String>,
        buffer_ms: u32,
    },
    Send {
        host: String,
        port: u16,
        device: Option<String>,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RunState {
    Stopped,
    Starting,
    Listening,
    Receiving,
    Sending,
    NoAudio,
    Stopping,
    Error,
}

#[derive(Clone, Debug)]
pub struct Snapshot {
    pub state: RunState,
    pub detail: String,
    pub elapsed: Option<Duration>,
    pub error: Option<String>,
}

pub struct Engine {
    role: Role,
    counters: Arc<Counters>,
    volume: Arc<VolumeControl>,
    thread: Option<JoinHandle<Result<(), String>>>,
    stop: Option<Arc<SessionStop>>,
    started: Option<Instant>,
    last_packets: u64,
    last_activity: Option<Instant>,
    last_error: Option<String>,
    stop_requested: bool,
}

impl Engine {
    pub fn new(role: Role, volume: Arc<VolumeControl>) -> Self {
        Self {
            role,
            counters: Arc::new(Counters::default()),
            volume,
            thread: None,
            stop: None,
            started: None,
            last_packets: 0,
            last_activity: None,
            last_error: None,
            stop_requested: false,
        }
    }

    pub fn role(&self) -> Role {
        self.role
    }

    pub fn volume(&self) -> Arc<VolumeControl> {
        self.volume.clone()
    }

    pub fn set_role(&mut self, role: Role) {
        if self.thread.is_some() {
            return;
        }
        if self.role != role {
            self.role = role;
            self.counters = Arc::new(Counters::default());
            self.last_packets = 0;
            self.last_activity = None;
        }
    }

    pub fn is_running(&self) -> bool {
        self.thread.is_some()
    }

    pub fn start(&mut self, settings: RunSettings, window: HWND) -> Result<(), String> {
        self.poll();
        if self.thread.is_some() {
            return Err("an audio session is already running".to_owned());
        }
        let stop = Arc::new(SessionStop::new().map_err(|error| error.to_string())?);
        let worker_stop = stop.clone();
        let counters = self.counters.clone();
        let volume = self.volume.clone();
        let hwnd = window.0 as isize;
        let role = self.role;
        let handle = thread::Builder::new()
            .name("audio-session".to_owned())
            .spawn(move || {
                let result = match (role, settings) {
                    (
                        Role::Receive,
                        RunSettings::Receive {
                            port,
                            device,
                            buffer_ms,
                        },
                    ) => receiver::run(
                        receiver::Options {
                            port,
                            device,
                            buffer_ms: buffer_ms as u64,
                            // The live control is authoritative; this is only
                            // the value a CLI-style start would have used.
                            volume: volume.gain(),
                            from: None,
                            stats: false,
                        },
                        counters,
                        worker_stop,
                        volume,
                    ),
                    (Role::Send, RunSettings::Send { host, port, device }) => sender::run(
                        sender::Options {
                            to: format!("{host}:{port}"),
                            device,
                            tone: None,
                            stats: false,
                        },
                        counters,
                        worker_stop,
                    ),
                    _ => Err("the selected mode does not match the settings".to_owned()),
                };
                // The window may already be gone during shutdown; a failed
                // post then simply means nobody needs the notification.
                unsafe {
                    let _ = PostMessageW(
                        Some(HWND(hwnd as *mut core::ffi::c_void)),
                        SESSION_DONE,
                        WPARAM(0),
                        LPARAM(0),
                    );
                }
                result
            })
            .map_err(|error| format!("cannot start the audio session: {error}"))?;
        self.thread = Some(handle);
        self.stop = Some(stop);
        self.started = Some(Instant::now());
        self.last_packets = 0;
        self.last_activity = None;
        self.last_error = None;
        self.stop_requested = false;
        Ok(())
    }

    pub fn stop(&mut self) {
        if let Some(stop) = &self.stop {
            self.stop_requested = true;
            stop.set();
        }
    }

    /// Join the worker if it has finished. Returns the result once, when the
    /// session actually ended.
    pub fn poll(&mut self) -> Option<Result<(), String>> {
        if !self.thread.as_ref().is_some_and(JoinHandle::is_finished) {
            return None;
        }
        let handle = self.thread.take()?;
        self.stop = None;
        let result = match handle.join() {
            Ok(result) => result,
            Err(payload) => Err(format!(
                "the audio session panicked: {}",
                panic_message(payload)
            )),
        };
        if let Err(why) = &result {
            self.last_error = Some(why.clone());
        } else if !self.stop_requested {
            self.last_error = Some("the audio session ended unexpectedly".to_owned());
        }
        self.stop_requested = false;
        Some(result)
    }

    /// Stop and wait. Used only when the process is leaving.
    pub fn shutdown(&mut self) {
        self.stop();
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
        self.stop = None;
    }

    pub fn snapshot(&mut self) -> Snapshot {
        let now = Instant::now();
        let packets = match self.role {
            // Only packets that belong to the stream currently playing count
            // as "receiving". Old-stream or rejected datagrams must not make
            // the window claim audio is arriving.
            Role::Receive => self.counters.rx_accepted.load(Ordering::Relaxed),
            Role::Send => self.counters.tx_packets.load(Ordering::Relaxed),
        };
        if packets != self.last_packets {
            self.last_packets = packets;
            self.last_activity = Some(now);
        }
        let elapsed = self
            .started
            .map(|start| now.saturating_duration_since(start));
        if let Some(error) = &self.last_error {
            return Snapshot {
                state: RunState::Error,
                detail: error.clone(),
                elapsed,
                error: Some(error.clone()),
            };
        }
        if self.thread.is_none() {
            return Snapshot {
                state: RunState::Stopped,
                detail: "未启动".to_owned(),
                elapsed: None,
                error: None,
            };
        }
        if self.stop_requested {
            return Snapshot {
                state: RunState::Stopping,
                detail: "正在停止".to_owned(),
                elapsed,
                error: None,
            };
        }
        let recent = self
            .last_activity
            .is_some_and(|at| now.saturating_duration_since(at) < Duration::from_secs(2));
        if packets == 0 && elapsed.is_some_and(|e| e < Duration::from_secs(1)) {
            return Snapshot {
                state: RunState::Starting,
                detail: "正在启动".to_owned(),
                elapsed,
                error: None,
            };
        }
        match self.role {
            Role::Receive if packets == 0 => Snapshot {
                state: RunState::Listening,
                detail: "正在监听，等待发送端".to_owned(),
                elapsed,
                error: None,
            },
            Role::Receive if recent => Snapshot {
                state: RunState::Receiving,
                detail: "正在接收音频".to_owned(),
                elapsed,
                error: None,
            },
            Role::Send if packets == 0 => Snapshot {
                state: RunState::NoAudio,
                detail: "已启动，等待音频".to_owned(),
                elapsed,
                error: None,
            },
            Role::Send if recent => Snapshot {
                state: RunState::Sending,
                detail: "正在发送".to_owned(),
                elapsed,
                error: None,
            },
            _ => Snapshot {
                state: RunState::NoAudio,
                detail: "暂无音频数据".to_owned(),
                elapsed,
                error: None,
            },
        }
    }

    pub fn counters(&self) -> Arc<Counters> {
        self.counters.clone()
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
