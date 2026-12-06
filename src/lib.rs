//! LanAudio: ultra-lightweight LAN audio streaming for Windows.
//!
//! The crate is a library so that the integration tests can reach the individual
//! stages. The `LanAudio` binary in `main.rs` is a thin shell around it.

#![deny(unsafe_code)]

pub mod audio;
pub mod buffer;
pub mod cli;
pub mod gui;
pub mod network;
pub mod output;
pub mod receiver;
pub mod say;
pub mod sender;
pub mod stats;
pub mod volume;
pub mod win;

pub use network::protocol;
