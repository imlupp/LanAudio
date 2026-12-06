//! LanAudio: audio from one machine to another over the local network.
//!
//! `send` captures what a playback device plays and sends it as raw PCM over
//! UDP; `receive` plays what arrives in its own audio session on another
//! machine. Nothing is installed and nothing is written to disk.

use std::process::ExitCode;
use std::sync::Arc;

use wasapi::{DeviceEnumerator, Direction, initialize_mta};

use lanaudio::cli::{self, Command};
use lanaudio::receiver;
use lanaudio::sender;
use lanaudio::stats::Counters;
use lanaudio::win::{Stop, StopSignal};
use lanaudio::{say, say_raw};

fn main() -> ExitCode {
    let command = match cli::parse(std::env::args().skip(1)) {
        Ok(command) => command,
        Err(why) => {
            eprintln!("LanAudio: {why}");
            return ExitCode::from(2);
        }
    };

    let outcome = match command {
        Command::Help => {
            say_raw!("{}", cli::help());
            Ok(())
        }
        Command::Version => {
            say!("LanAudio {}", cli::version());
            Ok(())
        }
        Command::Devices => devices(),
        Command::Send(options) => {
            let stop = match install_stop() {
                Ok(stop) => stop,
                Err(why) => {
                    eprintln!("LanAudio: {why}");
                    return ExitCode::FAILURE;
                }
            };
            sender::run(options, Arc::new(Counters::default()), stop)
        }
        Command::Receive(options) => {
            let stop = match install_stop() {
                Ok(stop) => stop,
                Err(why) => {
                    eprintln!("LanAudio: {why}");
                    return ExitCode::FAILURE;
                }
            };
            let volume = Arc::new(lanaudio::volume::VolumeControl::new(options.volume));
            receiver::run(options, Arc::new(Counters::default()), stop, volume)
        }
    };

    match outcome {
        Ok(()) => ExitCode::SUCCESS,
        Err(why) => {
            eprintln!("LanAudio: {why}");
            ExitCode::FAILURE
        }
    }
}

fn install_stop() -> Result<Arc<dyn StopSignal>, String> {
    let stop = Stop::install().map_err(|error| format!("cannot watch for Ctrl+C: {error}"))?;
    Ok(Arc::new(stop))
}

/// List the playback devices: what `send` can capture from and what `receive`
/// can play on.
fn devices() -> Result<(), String> {
    initialize_mta()
        .ok()
        .map_err(|error| format!("cannot start COM: {error}"))?;
    let enumerator =
        DeviceEnumerator::new().map_err(|error| format!("cannot list devices: {error}"))?;
    let default = enumerator
        .get_default_device(Direction::Render)
        .ok()
        .and_then(|device| device.get_id().ok());
    let collection = enumerator
        .get_device_collection(Direction::Render)
        .map_err(|error| format!("cannot list devices: {error}"))?;
    let count = collection
        .get_nbr_devices()
        .map_err(|error| format!("cannot list devices: {error}"))?;

    say!("playback devices (send captures what they play, receive plays on them):");
    for index in 0..count {
        let Ok(device) = collection.get_device_at_index(index) else {
            continue;
        };
        let name = device
            .get_friendlyname()
            .unwrap_or_else(|_| "unnamed".to_owned());
        let id = device.get_id().unwrap_or_default();
        let state = device
            .get_state()
            .map(|state| format!("{state:?}"))
            .unwrap_or_else(|_| "unknown".to_owned());
        let format = device
            .get_iaudioclient()
            .ok()
            .and_then(|client| client.get_mixformat().ok())
            .map(|format| format.to_string())
            .unwrap_or_else(|| "no format".to_owned());
        let mark = if Some(&id) == default.as_ref() {
            "*"
        } else {
            " "
        };
        say!("{mark} \"{name}\"");
        say!("    id {id}");
        say!("    {format}  [{state}]");
    }
    Ok(())
}
