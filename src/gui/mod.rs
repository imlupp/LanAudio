//! The optional Win32 tray and settings window.
//!
//! This module is deliberately outside the audio engine: the window thread
//! never touches a sample, and the audio threads never touch a window handle
//! except to post one "session finished" message.

#![allow(unsafe_code)]

pub mod config;
pub mod engine;
mod ui;

pub fn run() -> Result<(), String> {
    ui::run()
}
