//! The command line: three commands, a handful of options, no dependencies.
//!
//! Parsing is kept apart from doing, so that what the user typed can be
//! checked without touching an audio device.

use std::net::IpAddr;

use crate::receiver;
use crate::sender;

/// How much audio the receiver keeps in hand, in milliseconds.
pub const MIN_BUFFER_MS: u64 = 20;
pub const MAX_BUFFER_MS: u64 = 150;
pub const DEFAULT_BUFFER_MS: u64 = 60;

/// What the volume option may ask for: unchanged, quieter, or a little louder.
pub const MAX_VOLUME: f32 = 2.0;

/// What the user asked for.
pub enum Command {
    Send(sender::Options),
    Receive(receiver::Options),
    Devices,
    Help,
    Version,
}

/// The usage text.
pub fn help() -> String {
    format!(
        "LanAudio {version} - audio from one machine to another over the local network

usage:
  LanAudio send --to <host>[:port] [--device <name>] [--tone <hz>] [--stats]
  LanAudio receive [--port <port>] [--device <name>] [--volume <gain>]
                   [--buffer-ms <ms>] [--from <ip>] [--stats]
  LanAudio devices
  LanAudio --help | --version

send:
  --to <host>[:port]  where to send it; the port defaults to {port}
                      IPv4 only; a name that resolves only to IPv6 is rejected
  --device <name>     capture what this playback device plays, by name or id
                      (the default playback device if not given; the default
                      follows Windows when it changes)
  --tone <hz>         send a test tone instead of the device's audio

receive:
  --port <port>       port to listen on (default {port})
  --device <name>     play on this device, by name or id
                      (the default playback device if not given)
  --volume <gain>     {zero} to {max}, where 1.0 is unchanged (default 1.0)
  --buffer-ms <ms>    audio to keep in hand, {min} to {max_buffer} (default {default_buffer})
  --from <ip>         only accept packets from this IPv4 address

both:
  --stats             print a line of statistics every second
  --help, --version

The receiver plays in its own audio session, so the game's audio and the
stream are mixed by the same device. Nothing is installed, no driver or
service is added, no setting is changed and nothing is written to disk.
",
        version = version(),
        port = sender::DEFAULT_PORT,
        zero = 0.0,
        max = MAX_VOLUME,
        min = MIN_BUFFER_MS,
        max_buffer = MAX_BUFFER_MS,
        default_buffer = DEFAULT_BUFFER_MS,
    )
}

/// The program's version, as the build knows it.
pub fn version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}

/// Read the command line, without the program's own name.
pub fn parse(args: impl IntoIterator<Item = String>) -> Result<Command, String> {
    let args: Vec<String> = args.into_iter().collect();
    let Some(first) = args.first() else {
        return Ok(Command::Help);
    };
    let rest = &args[1..];
    match first.as_str() {
        "send" => send(rest),
        "receive" => receive(rest),
        "devices" => no_options(rest, Command::Devices),
        "-h" | "--help" | "help" => Ok(Command::Help),
        "-V" | "--version" | "version" => Ok(Command::Version),
        other => Err(format!("unknown command {other:?}; try `LanAudio --help`")),
    }
}

fn no_options(args: &[String], command: Command) -> Result<Command, String> {
    match args.first() {
        None => Ok(command),
        Some(option) if option.starts_with('-') && is_help(option) => Ok(Command::Help),
        Some(other) => Err(format!("{other:?} is not something `devices` takes")),
    }
}

fn send(args: &[String]) -> Result<Command, String> {
    let mut to = None;
    let mut device = None;
    let mut tone = None;
    let mut stats = false;

    let mut at = 0;
    while at < args.len() {
        let (name, inline) = split(&args[at]);
        match name {
            "--to" => to = Some(value(args, &mut at, inline, name)?),
            "--device" => device = Some(value(args, &mut at, inline, name)?),
            "--tone" => {
                let text = value(args, &mut at, inline, name)?;
                let hz = number::<f32>(&text, name)?;
                if !(1.0..=20_000.0).contains(&hz) {
                    return Err(format!("--tone must be 1 to 20000 Hz, not {hz}"));
                }
                tone = Some(hz);
            }
            "--stats" => stats = flag(inline, name)?,
            other if is_help(other) => return Ok(Command::Help),
            other => return Err(unknown(other, "send")),
        }
        at += 1;
    }

    let Some(to) = to else {
        return Err("send needs --to <host>[:port]".to_owned());
    };
    Ok(Command::Send(sender::Options {
        to,
        device,
        tone,
        stats,
    }))
}

fn receive(args: &[String]) -> Result<Command, String> {
    let mut port = sender::DEFAULT_PORT;
    let mut device = None;
    let mut volume = 1.0f32;
    let mut buffer_ms = DEFAULT_BUFFER_MS;
    let mut from = None;
    let mut stats = false;

    let mut at = 0;
    while at < args.len() {
        let (name, inline) = split(&args[at]);
        match name {
            "--port" => {
                let text = value(args, &mut at, inline, name)?;
                port = number::<u16>(&text, name)?;
                if port == 0 {
                    return Err("--port must be 1 to 65535".to_owned());
                }
            }
            "--device" => device = Some(value(args, &mut at, inline, name)?),
            "--volume" => {
                let text = value(args, &mut at, inline, name)?;
                volume = number::<f32>(&text, name)?;
                if !(0.0..=MAX_VOLUME).contains(&volume) {
                    return Err(format!(
                        "--volume must be 0.0 to {MAX_VOLUME}, not {volume}"
                    ));
                }
            }
            "--buffer-ms" => {
                let text = value(args, &mut at, inline, name)?;
                buffer_ms = number::<u64>(&text, name)?;
                if !(MIN_BUFFER_MS..=MAX_BUFFER_MS).contains(&buffer_ms) {
                    return Err(format!(
                        "--buffer-ms must be {MIN_BUFFER_MS} to {MAX_BUFFER_MS}, not {buffer_ms}"
                    ));
                }
            }
            "--from" => {
                let text = value(args, &mut at, inline, name)?;
                let address = text
                    .parse::<IpAddr>()
                    .map_err(|_| format!("--from wants an address, not {text:?}"))?;
                if address.is_ipv6() {
                    return Err(
                        "--from wants an IPv4 address; LanAudio V0.2 uses IPv4 only".to_owned()
                    );
                }
                from = Some(address);
            }
            "--stats" => stats = flag(inline, name)?,
            other if is_help(other) => return Ok(Command::Help),
            other => return Err(unknown(other, "receive")),
        }
        at += 1;
    }

    Ok(Command::Receive(receiver::Options {
        port,
        device,
        buffer_ms,
        volume,
        from,
        stats,
    }))
}

/// Split `--name=value` into its two halves.
fn split(arg: &str) -> (&str, Option<&str>) {
    match arg.split_once('=') {
        Some((name, value)) => (name, Some(value)),
        None => (arg, None),
    }
}

/// The value of an option, either after an `=` or as the next argument.
fn value(
    args: &[String],
    at: &mut usize,
    inline: Option<&str>,
    name: &str,
) -> Result<String, String> {
    if let Some(value) = inline {
        return Ok(value.to_owned());
    }
    *at += 1;
    args.get(*at)
        .cloned()
        .ok_or_else(|| format!("{name} needs a value"))
}

/// A flag that takes no value, but may not be given one either.
fn flag(inline: Option<&str>, name: &str) -> Result<bool, String> {
    match inline {
        None => Ok(true),
        Some(value) => Err(format!("{name} takes no value, but got {value:?}")),
    }
}

fn number<T: std::str::FromStr>(text: &str, name: &str) -> Result<T, String> {
    text.parse::<T>()
        .map_err(|_| format!("{name} wants a number, not {text:?}"))
}

fn is_help(arg: &str) -> bool {
    matches!(arg, "-h" | "--help" | "help")
}

fn unknown(option: &str, command: &str) -> String {
    format!("{option:?} is not an option of `{command}`; try `LanAudio --help`")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_args(args: &[&str]) -> Result<Command, String> {
        parse(args.iter().map(|arg| (*arg).to_owned()))
    }

    #[test]
    fn a_send_command_needs_somewhere_to_send_to() {
        let why = parse_args(&["send"]).err().expect("an error");
        assert!(why.contains("--to"), "{why}");
    }

    #[test]
    fn a_send_command_takes_a_destination_and_options() {
        let Ok(Command::Send(options)) = parse_args(&[
            "send",
            "--to",
            "192.168.1.100:47120",
            "--device",
            "CABLE Input",
            "--stats",
        ]) else {
            panic!("not a send command");
        };
        assert_eq!(options.to, "192.168.1.100:47120");
        assert_eq!(options.device.as_deref(), Some("CABLE Input"));
        assert_eq!(options.tone, None);
        assert!(options.stats);
    }

    #[test]
    fn a_receiver_has_defaults() {
        let Ok(Command::Receive(options)) = parse_args(&["receive"]) else {
            panic!("not a receive command");
        };
        assert_eq!(options.port, sender::DEFAULT_PORT);
        assert_eq!(options.buffer_ms, DEFAULT_BUFFER_MS);
        assert_eq!(options.volume, 1.0);
        assert_eq!(options.device, None);
        assert_eq!(options.from, None);
        assert!(!options.stats);
    }

    #[test]
    fn a_receiver_takes_every_option() {
        let Ok(Command::Receive(options)) = parse_args(&[
            "receive",
            "--port",
            "5000",
            "--device",
            "{0.0.0.00000000}.{abc}",
            "--volume",
            "0.5",
            "--buffer-ms",
            "80",
            "--from",
            "192.168.1.5",
            "--stats",
        ]) else {
            panic!("not a receive command");
        };
        assert_eq!(options.port, 5000);
        assert_eq!(options.device.as_deref(), Some("{0.0.0.00000000}.{abc}"));
        assert_eq!(options.volume, 0.5);
        assert_eq!(options.buffer_ms, 80);
        assert_eq!(
            options.from,
            Some("192.168.1.5".parse().expect("an address"))
        );
        assert!(options.stats);
    }

    #[test]
    fn an_option_may_carry_its_value_after_an_equals_sign() {
        let Ok(Command::Receive(options)) =
            parse_args(&["receive", "--buffer-ms=100", "--volume=0.25"])
        else {
            panic!("not a receive command");
        };
        assert_eq!(options.buffer_ms, 100);
        assert_eq!(options.volume, 0.25);
    }

    #[test]
    fn values_are_checked() {
        assert!(parse_args(&["receive", "--buffer-ms", "5"]).is_err());
        assert!(parse_args(&["receive", "--buffer-ms", "500"]).is_err());
        assert!(parse_args(&["receive", "--volume", "3"]).is_err());
        assert!(parse_args(&["receive", "--volume", "-1"]).is_err());
        assert!(parse_args(&["receive", "--port", "0"]).is_err());
        assert!(parse_args(&["receive", "--port", "70000"]).is_err());
        assert!(parse_args(&["receive", "--from", "here"]).is_err());
        assert!(parse_args(&["receive", "--from", "::1"]).is_err());
        assert!(parse_args(&["send", "--to", "host", "--tone", "0"]).is_err());
        assert!(parse_args(&["receive", "--volume"]).is_err());
        assert!(parse_args(&["receive", "--stats=1"]).is_err());
    }

    #[test]
    fn the_two_ends_of_the_buffer_range_are_allowed() {
        for ms in [MIN_BUFFER_MS.to_string(), MAX_BUFFER_MS.to_string()] {
            assert!(parse_args(&["receive", "--buffer-ms", &ms]).is_ok(), "{ms}");
        }
        assert!(parse_args(&["receive", "--volume", "0"]).is_ok());
        assert!(parse_args(&["receive", "--volume", "2"]).is_ok());
    }

    #[test]
    fn a_tone_is_a_send_command_too() {
        let Ok(Command::Send(options)) = parse_args(&["send", "--to", "10.0.0.2", "--tone", "440"])
        else {
            panic!("not a send command");
        };
        assert_eq!(options.tone, Some(440.0));
        assert_eq!(options.device, None);
    }

    #[test]
    fn the_commands_that_take_no_options_are_commands() {
        assert!(matches!(parse_args(&["devices"]), Ok(Command::Devices)));
        assert!(matches!(parse_args(&["--help"]), Ok(Command::Help)));
        assert!(matches!(parse_args(&["-h"]), Ok(Command::Help)));
        assert!(matches!(parse_args(&[]), Ok(Command::Help)));
        assert!(matches!(parse_args(&["--version"]), Ok(Command::Version)));
        assert!(matches!(
            parse_args(&["devices", "--help"]),
            Ok(Command::Help)
        ));
        assert!(parse_args(&["devices", "everything"]).is_err());
    }

    #[test]
    fn a_command_that_is_not_one_is_an_error() {
        let why = parse_args(&["recieve"]).err().expect("an error");
        assert!(why.contains("recieve"), "{why}");
        assert!(parse_args(&["receive", "--volum", "0.5"]).is_err());
        assert!(parse_args(&["send", "--to"]).is_err());
    }

    #[test]
    fn the_help_text_names_every_command() {
        let text = help();
        for word in [
            "send",
            "receive",
            "devices",
            "--buffer-ms",
            "--from",
            "--stats",
        ] {
            assert!(text.contains(word), "{word} is missing from the help");
        }
    }
}
