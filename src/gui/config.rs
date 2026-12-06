//! A small, human-readable configuration next to the executable.
//!
//! It is a line-based format, not JSON, so the program needs no serialization
//! dependency and a damaged file is easy to inspect. Unknown keys are ignored;
//! a bad value falls back to its default and produces a warning rather than
//! stopping the program.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use windows::Win32::Storage::FileSystem::{
    MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW,
};
use windows::core::PCWSTR;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    Receive,
    Send,
}

#[derive(Clone, Debug)]
pub struct ReceiverConfig {
    pub port: u16,
    pub device: Option<String>,
    pub buffer_ms: u32,
    pub volume: f32,
    pub muted: bool,
}

#[derive(Clone, Debug)]
pub struct SenderConfig {
    pub host: String,
    pub port: u16,
    pub device: Option<String>,
}

#[derive(Clone, Debug)]
pub struct Config {
    pub role: Role,
    pub receiver: ReceiverConfig,
    pub sender: SenderConfig,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            role: Role::Receive,
            receiver: ReceiverConfig {
                port: 47120,
                device: None,
                buffer_ms: 60,
                volume: 1.0,
                muted: false,
            },
            sender: SenderConfig {
                host: String::new(),
                port: 47120,
                device: None,
            },
        }
    }
}

impl Config {
    /// Load `config.ini` beside the executable.
    ///
    /// A missing file is normal. A damaged one is not fatal: the caller gets
    /// the defaults plus a warning it can show in the window.
    pub fn load() -> (Self, Option<String>) {
        let path = config_path();
        match fs::read_to_string(&path) {
            Ok(text) => match Self::parse(&text) {
                Ok(config) => (config, None),
                Err(warning) => (Self::default(), Some(warning)),
            },
            Err(error) if error.kind() == io::ErrorKind::NotFound => (Self::default(), None),
            Err(error) => (
                Self::default(),
                Some(format!("cannot read {}: {error}", path.display())),
            ),
        }
    }

    pub fn parse(text: &str) -> Result<Self, String> {
        let mut config = Self::default();
        let mut warning = None;
        for (number, raw) in text.lines().enumerate() {
            let line = raw.trim();
            if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
                continue;
            }
            let Some((key, value)) = line.split_once('=') else {
                warning.get_or_insert_with(|| {
                    format!("line {} is not key=value; ignored", number + 1)
                });
                continue;
            };
            let (key, value) = (key.trim(), value.trim());
            let bad = |what: &str, value: &str| {
                format!(
                    "line {}: bad {what} \"{value}\"; using the default",
                    number + 1
                )
            };
            match key {
                "role" => match value {
                    "receive" => config.role = Role::Receive,
                    "send" => config.role = Role::Send,
                    _ => {
                        warning.get_or_insert_with(|| bad("role", value));
                    }
                },
                "receiver.port" => match value.parse::<u16>() {
                    Ok(port) if port != 0 => config.receiver.port = port,
                    _ => {
                        warning.get_or_insert_with(|| bad("port", value));
                    }
                },
                "receiver.device" => config.receiver.device = optional(value),
                "receiver.buffer_ms" => match value.parse::<u32>() {
                    Ok(ms) if (20..=150).contains(&ms) => config.receiver.buffer_ms = ms,
                    _ => {
                        warning.get_or_insert_with(|| bad("buffer", value));
                    }
                },
                "receiver.volume" => match value.parse::<f32>() {
                    Ok(volume) if volume.is_finite() && (0.0..=1.0).contains(&volume) => {
                        config.receiver.volume = volume;
                    }
                    _ => {
                        warning.get_or_insert_with(|| bad("volume", value));
                    }
                },
                "receiver.muted" => match value {
                    "true" | "1" => config.receiver.muted = true,
                    "false" | "0" => config.receiver.muted = false,
                    _ => {
                        warning.get_or_insert_with(|| bad("mute", value));
                    }
                },
                "sender.host" => config.sender.host = value.to_owned(),
                "sender.port" => match value.parse::<u16>() {
                    Ok(port) if port != 0 => config.sender.port = port,
                    _ => {
                        warning.get_or_insert_with(|| bad("port", value));
                    }
                },
                "sender.device" => config.sender.device = optional(value),
                _ => {}
            }
        }
        match warning {
            Some(warning) => Err(warning),
            None => Ok(config),
        }
    }

    pub fn save(&self) -> Result<(), String> {
        self.save_to(&config_path())
    }

    pub fn save_to(&self, path: &Path) -> Result<(), String> {
        let text = self.to_text();
        let temporary = path.with_extension("ini.tmp");
        fs::write(&temporary, text)
            .map_err(|error| format!("cannot write {}: {error}", temporary.display()))?;
        let from = wide(temporary.as_os_str());
        let to = wide(path.as_os_str());
        let moved = unsafe {
            MoveFileExW(
                PCWSTR(from.as_ptr()),
                PCWSTR(to.as_ptr()),
                MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
            )
        };
        if moved.is_err() {
            let error = io::Error::last_os_error();
            let _ = fs::remove_file(&temporary);
            return Err(format!("cannot replace {}: {error}", path.display()));
        }
        Ok(())
    }

    pub fn to_text(&self) -> String {
        let mut text = String::new();
        text.push_str("# LanAudio settings. Written only when Save is pressed.\n");
        text.push_str(match self.role {
            Role::Receive => "role=receive\n",
            Role::Send => "role=send\n",
        });
        text.push_str(&format!("receiver.port={}\n", self.receiver.port));
        text.push_str(&format!(
            "receiver.device={}\n",
            self.receiver.device.as_deref().unwrap_or("")
        ));
        text.push_str(&format!("receiver.buffer_ms={}\n", self.receiver.buffer_ms));
        text.push_str(&format!("receiver.volume={:.3}\n", self.receiver.volume));
        text.push_str(&format!(
            "receiver.muted={}\n",
            if self.receiver.muted { "true" } else { "false" }
        ));
        text.push_str(&format!("sender.host={}\n", self.sender.host));
        text.push_str(&format!("sender.port={}\n", self.sender.port));
        text.push_str(&format!(
            "sender.device={}\n",
            self.sender.device.as_deref().unwrap_or("")
        ));
        text
    }
}

fn optional(value: &str) -> Option<String> {
    (!value.is_empty()).then(|| value.to_owned())
}

fn config_path() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|path| path.parent().map(Path::to_path_buf))
        .unwrap_or_else(|| PathBuf::from("."))
        .join("config.ini")
}

fn wide(text: &std::ffi::OsStr) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    text.encode_wide().chain(std::iter::once(0)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_round_trip() {
        let config = Config::default();
        let parsed = Config::parse(&config.to_text()).unwrap();
        assert_eq!(parsed.role, Role::Receive);
        assert_eq!(parsed.receiver.port, 47120);
        assert_eq!(parsed.receiver.buffer_ms, 60);
        assert_eq!(parsed.receiver.volume, 1.0);
        assert_eq!(parsed.sender.port, 47120);
    }

    #[test]
    fn a_sender_config_round_trips() {
        let mut config = Config {
            role: Role::Send,
            ..Config::default()
        };
        config.sender.host = "192.168.1.50".to_owned();
        config.sender.port = 47121;
        config.sender.device = Some("Speakers".to_owned());
        let parsed = Config::parse(&config.to_text()).unwrap();
        assert_eq!(parsed.role, Role::Send);
        assert_eq!(parsed.sender.host, "192.168.1.50");
        assert_eq!(parsed.sender.device.as_deref(), Some("Speakers"));
    }

    #[test]
    fn a_bad_value_is_a_warning_not_a_crash() {
        let why = Config::parse("receiver.port=not-a-port\n").unwrap_err();
        assert!(why.contains("bad port"), "{why}");
    }

    #[test]
    fn gui_volume_is_limited_to_full_scale() {
        let why = Config::parse("receiver.volume=1.5\n").unwrap_err();
        assert!(why.contains("bad volume"), "{why}");
    }

    #[test]
    fn comments_and_unknown_keys_are_ignored() {
        let config = Config::parse("# comment\nunknown=1\nreceiver.port=47122\n").unwrap();
        assert_eq!(config.receiver.port, 47122);
    }

    #[test]
    fn a_temporary_file_is_replaced() {
        let dir = std::env::temp_dir().join(format!("lanaudio-config-{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let path = dir.join("config.ini");
        let mut config = Config::default();
        config.receiver.port = 47123;
        config.save_to(&path).unwrap();
        config.receiver.port = 47124;
        config.save_to(&path).unwrap();
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.contains("receiver.port=47124"));
        let _ = fs::remove_dir_all(&dir);
    }
}
