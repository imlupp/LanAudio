//! The device the receiver plays to.
//!
//! The stream is opened in the device's own mix format whenever that is a
//! format we can write, which is float or 16/32 bit integers with a sensible
//! channel count. The audio engine then has nothing to convert, which is both
//! the cheapest and the most predictable thing to ask of it. When the mix
//! format is something else, the stream is opened as float stereo at the wire
//! rate and the engine converts.

use std::fmt;

use wasapi::{
    AudioClient, AudioRenderClient, Device, DeviceEnumerator, Direction, Handle, SampleType,
    StreamMode, WasapiError, WaveFormat,
};
use windows::Win32::Foundation::HANDLE;

use crate::audio::format::{Format, SampleKind};
use crate::network::protocol::SAMPLE_RATE;

/// More channels than this and a plain stereo stream is the better bet.
const MAX_OUTPUT_CHANNELS: usize = 8;

/// `AUDCLNT_E_DEVICE_INVALIDATED`: the device this stream was on has gone.
const DEVICE_INVALIDATED: i32 = 0x8889_0004u32 as i32;

/// The sample format a device stream was opened with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Output {
    /// 32 bit float, which is what the engine itself mixes in.
    Float,
    /// 16 bit PCM, for a device set to 16 bit in its own properties.
    Int16,
    /// 32 bit PCM, which also covers 24 bit samples stored in 32 bits.
    Int32,
}

impl Output {
    /// Bytes one sample takes.
    pub fn bytes(self) -> usize {
        match self {
            Self::Float | Self::Int32 => 4,
            Self::Int16 => 2,
        }
    }

    /// The device format for a decoded format, if we can write it.
    fn of(kind: SampleKind) -> Option<Self> {
        match kind {
            SampleKind::Float32 => Some(Self::Float),
            SampleKind::Int16 => Some(Self::Int16),
            SampleKind::Int32 => Some(Self::Int32),
            SampleKind::Int8 | SampleKind::Int24 => None,
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Float => "float32",
            Self::Int16 => "int16",
            Self::Int32 => "int32",
        }
    }
}

/// Why a stream could not be opened or used.
#[derive(Debug)]
pub enum Error {
    /// The audio system refused.
    Audio(WasapiError),
    /// The device we were told to use is not there.
    NotFound(String),
    /// The device went away while the stream was open on it.
    Gone,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Audio(e) => write!(f, "{e}"),
            Self::NotFound(what) => write!(f, "{what}"),
            Self::Gone => write!(f, "the device went away"),
        }
    }
}

impl std::error::Error for Error {}

impl From<WasapiError> for Error {
    fn from(error: WasapiError) -> Self {
        if let WasapiError::Windows(windows) = &error
            && windows.code().0 == DEVICE_INVALIDATED
        {
            return Self::Gone;
        }
        Self::Audio(error)
    }
}

impl Error {
    /// Whether the device this stream was on is gone, so that the only thing
    /// left to do is open another one.
    pub fn device_gone(&self) -> bool {
        matches!(self, Self::Gone)
    }
}

/// An open playback stream on one device.
pub struct Sink {
    /// The render interface is released before the client that owns it.
    render: AudioRenderClient,
    client: AudioClient,
    event: Handle,
    /// Frames the device's buffer holds.
    pub frames: u32,
    /// Frames in one period, the amount one wake-up is worth.
    pub period: u32,
    /// Channels the stream was opened with.
    pub channels: usize,
    /// Sample format the stream was opened with.
    pub kind: Output,
    /// Frames per second the stream plays at.
    pub rate: u32,
    /// The device's mix format as it was when the stream was opened, when it
    /// was a format we understand. A change means a new stream is needed.
    pub mix: Option<Format>,
    /// Id of the device, so that we can tell when it is no longer the one to use.
    pub id: String,
    /// Name of the device, for the console.
    pub name: String,
}

impl Sink {
    /// Open the named device, or the default one, and set a stream going on it
    /// in its own format where possible.
    pub fn open(wanted: Option<&str>) -> Result<Self, Error> {
        let enumerator = DeviceEnumerator::new()?;
        let (device, name) = pick(&enumerator, Direction::Render, wanted)?;
        let id = device.get_id()?;
        let mut client = device.get_iaudioclient()?;
        let mix = client.get_mixformat()?;
        let mix_format = Format::from_mix_format(&mix).ok();

        // The device's own format if we can write it, otherwise float stereo
        // at the wire rate, letting the engine do the conversion.
        let (wave, kind, autoconvert) = match own_format(&mix) {
            Some(kind) => (mix, kind, false),
            None => (
                WaveFormat::new(32, 32, SampleType::Float, SAMPLE_RATE as usize, 2, None),
                Output::Float,
                true,
            ),
        };
        let channels = wave.get_nchannels() as usize;
        let rate = wave.get_samplespersec();

        client.initialize_client(
            &wave,
            Direction::Render,
            StreamMode::EventsShared {
                autoconvert,
                buffer_duration_hns: 0,
            },
            None,
        )?;
        // Name the session, so that the volume mixer shows who is playing.
        if let Ok(session) = client.get_audiosessioncontrol() {
            let _ = session.set_display_name("LanAudio");
        }
        let event = client.set_get_eventhandle()?;
        let frames = client.get_buffer_size()?;
        let (period_hns, _min) = client.get_device_period()?;
        let period = frames_per(period_hns, rate).max(1).min(frames.max(1));
        let render = client.get_audiorenderclient()?;

        Ok(Self {
            render,
            client,
            event,
            frames,
            period,
            channels,
            kind,
            rate,
            mix: mix_format,
            id,
            name,
        })
    }

    /// The handle that is set once per period, when the device wants more.
    pub fn event(&self) -> HANDLE {
        self.event.as_handle()
    }

    /// How many frames the device can take right now.
    pub fn free(&self) -> Result<u32, Error> {
        let padding = self.client.get_current_padding()?;
        Ok(self.frames.saturating_sub(padding))
    }

    /// Hand `frames` frames of stereo audio to the device.
    pub fn write(&self, frames: usize, audio: &[f32], scratch: &mut [u8]) -> Result<(), Error> {
        let bytes = encode(audio, frames, self.channels, self.kind, scratch);
        self.render.write_to_device(&scratch[..bytes], None)?;
        Ok(())
    }

    pub fn start(&self) -> Result<(), Error> {
        self.client.start_stream()?;
        Ok(())
    }

    pub fn stop(&self) -> Result<(), Error> {
        self.client.stop_stream()?;
        Ok(())
    }

    /// Clear the buffer after a stop, so that nothing left over is played when
    /// the stream starts again.
    pub fn reset(&self) -> Result<(), Error> {
        self.client.reset_stream()?;
        Ok(())
    }

    /// A line for the console saying what was opened.
    pub fn describe(&self) -> String {
        format!(
            "playing on \"{}\" ({} Hz, {} ch, {}, {} ms buffer, {} frames per period)",
            self.name,
            self.rate,
            self.channels,
            self.kind.name(),
            self.frames as u64 * 1000 / self.rate as u64,
            self.period
        )
    }
}

impl Drop for Sink {
    fn drop(&mut self) {
        // Release the device's stream before the COM interfaces go. Stopping
        // an already-invalidated stream is harmless.
        let _ = self.client.stop_stream();
    }
}

/// Frames in a period given in 100 ns units.
fn frames_per(hns: i64, rate: u32) -> u32 {
    let frames = (hns as i128 * rate as i128) / 10_000_000;
    frames.clamp(0, u32::MAX as i128) as u32
}

/// The sample format of the device's own mix, if it is one we can write.
fn own_format(mix: &WaveFormat) -> Option<Output> {
    let format = Format::from_mix_format(mix).ok()?;
    let kind = Output::of(format.kind)?;
    (format.channels <= MAX_OUTPUT_CHANNELS).then_some(kind)
}

/// The device to use: the named one, or the default one in `direction`.
///
/// A name may be the id `devices` prints or the friendly name; a device that
/// is not there at all is an error the caller can report as it likes.
pub fn pick(
    enumerator: &DeviceEnumerator,
    direction: Direction,
    wanted: Option<&str>,
) -> Result<(Device, String), Error> {
    if let Some(wanted) = wanted {
        // An id first, then the name that `devices` prints, then any part of
        // that name as long as it picks out exactly one device.
        if let Ok(device) = enumerator.get_device(wanted) {
            let name = device.get_friendlyname()?;
            return Ok((device, name));
        }
        let all = enumerator.get_device_collection(direction)?;
        if let Ok(device) = all.get_device_with_name(wanted) {
            let name = device.get_friendlyname()?;
            return Ok((device, name));
        }
        let count = all.get_nbr_devices()?;
        let wanted_lower = wanted.to_lowercase();
        let mut found: Vec<(String, String)> = Vec::new();
        for index in 0..count {
            let Ok(device) = all.get_device_at_index(index) else {
                continue;
            };
            let Ok(name) = device.get_friendlyname() else {
                continue;
            };
            if name.to_lowercase().contains(&wanted_lower) {
                let id = device.get_id()?;
                found.push((name, id));
            }
        }
        let (name, id) = match found.len() {
            1 => found.remove(0),
            0 => {
                return Err(Error::NotFound(format!(
                    "no device called {wanted:?}; run `LanAudio devices` to see them"
                )));
            }
            _ => {
                let names: Vec<String> = found.iter().map(|(name, _)| name.clone()).collect();
                return Err(Error::NotFound(format!(
                    "{wanted:?} matches {} devices: {}; give more of the name or the id",
                    found.len(),
                    names.join(", ")
                )));
            }
        };
        return Ok((enumerator.get_device(&id)?, name));
    }
    let device = enumerator.get_default_device(direction)?;
    let name = device.get_friendlyname()?;
    Ok((device, name))
}

/// A playback endpoint, for the settings window's device list.
#[derive(Clone, Debug)]
pub struct DeviceInfo {
    pub name: String,
    pub id: String,
}

/// Every render endpoint Windows currently lists, in a stable order.
pub fn playback_devices() -> Result<Vec<DeviceInfo>, String> {
    let enumerator = DeviceEnumerator::new().map_err(|error| error.to_string())?;
    let all = enumerator
        .get_device_collection(Direction::Render)
        .map_err(|error| error.to_string())?;
    let count = all.get_nbr_devices().map_err(|error| error.to_string())?;
    let mut devices = Vec::new();
    for index in 0..count {
        let Ok(device) = all.get_device_at_index(index) else {
            continue;
        };
        let Ok(name) = device.get_friendlyname() else {
            continue;
        };
        let Ok(id) = device.get_id() else {
            continue;
        };
        devices.push(DeviceInfo { name, id });
    }
    devices.sort_by_key(|a| a.name.to_lowercase());
    Ok(devices)
}

/// Turn the player's stereo floats into the bytes the device wants.
///
/// Channel 0 is left and channel 1 is right; any further channels are silent.
/// A mono stream is given the average of the two. Returns the number of bytes
/// written, which is whole frames.
pub fn encode(
    audio: &[f32],
    frames: usize,
    channels: usize,
    kind: Output,
    out: &mut [u8],
) -> usize {
    let step = kind.bytes();
    let want = frames * channels * step;
    assert!(out.len() >= want, "scratch buffer too small");
    assert!(audio.len() >= frames * 2, "not enough audio");

    let mut at = 0;
    for frame in 0..frames {
        let left = audio[2 * frame];
        let right = audio[2 * frame + 1];
        for channel in 0..channels {
            let value = match (channels, channel) {
                (1, _) => (left + right) * 0.5,
                (_, 0) => left,
                (_, 1) => right,
                _ => 0.0,
            };
            match kind {
                Output::Float => out[at..at + 4].copy_from_slice(&value.to_le_bytes()),
                Output::Int16 => out[at..at + 2].copy_from_slice(&to_i16(value).to_le_bytes()),
                Output::Int32 => out[at..at + 4].copy_from_slice(&to_i32(value).to_le_bytes()),
            }
            at += step;
        }
    }
    at
}

fn to_i16(value: f32) -> i16 {
    (value * 32768.0).round().clamp(-32768.0, 32767.0) as i16
}

fn to_i32(value: f32) -> i32 {
    (value as f64 * 2147483648.0)
        .round()
        .clamp(-2147483648.0, 2147483647.0) as i32
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stereo(samples: &[f32]) -> Vec<f32> {
        samples.to_vec()
    }

    #[test]
    fn float_samples_are_copied_through() {
        let audio = stereo(&[0.5, -0.25, 0.0, 1.0]);
        let mut out = [0u8; 64];
        let n = encode(&audio, 2, 2, Output::Float, &mut out);
        assert_eq!(n, 16);
        let mut got = Vec::new();
        for pair in out[..n].as_chunks::<4>().0 {
            got.push(f32::from_le_bytes(*pair));
        }
        assert_eq!(got, [0.5, -0.25, 0.0, 1.0]);
    }

    #[test]
    fn integers_are_scaled_and_clipped() {
        let audio = stereo(&[0.0, 0.5, -0.5, 1.5]);
        let mut out = [0u8; 64];
        let n = encode(&audio, 2, 2, Output::Int16, &mut out);
        assert_eq!(n, 8);
        let got: Vec<i16> = out[..n]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|b| i16::from_le_bytes(*b))
            .collect();
        assert_eq!(got, [0, 16384, -16384, 32767]);

        let n = encode(&audio, 2, 2, Output::Int32, &mut out);
        assert_eq!(n, 16);
        let got: Vec<i32> = out[..n]
            .as_chunks::<4>()
            .0
            .iter()
            .map(|b| i32::from_le_bytes(*b))
            .collect();
        assert_eq!(got, [0, 1073741824, -1073741824, 2147483647]);
    }

    #[test]
    fn a_mono_device_gets_the_two_sides_mixed() {
        let audio = stereo(&[0.5, -0.5, 1.0, 1.0]);
        let mut out = [0u8; 64];
        let n = encode(&audio, 2, 1, Output::Int16, &mut out);
        assert_eq!(n, 4);
        let got: Vec<i16> = out[..n]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|b| i16::from_le_bytes(*b))
            .collect();
        assert_eq!(got, [0, 32767]);
    }

    #[test]
    fn a_surround_device_gets_silence_in_the_other_channels() {
        let audio = stereo(&[0.25, -0.25]);
        let mut out = [0u8; 64];
        let n = encode(&audio, 1, 6, Output::Int16, &mut out);
        assert_eq!(n, 12);
        let got: Vec<i16> = out[..n]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|b| i16::from_le_bytes(*b))
            .collect();
        assert_eq!(got, [8192, -8192, 0, 0, 0, 0]);
    }

    #[test]
    fn a_period_is_turned_into_frames() {
        assert_eq!(frames_per(100_000, 48_000), 480);
        assert_eq!(frames_per(100_000, 44_100), 441);
        assert_eq!(frames_per(0, 48_000), 0);
        assert_eq!(frames_per(-10, 48_000), 0);
    }

    #[test]
    fn the_stream_format_is_chosen_from_the_mix_format() {
        let float = WaveFormat::new(32, 32, SampleType::Float, 48_000, 2, None);
        assert_eq!(own_format(&float), Some(Output::Float));
        let pcm16 = WaveFormat::new(16, 16, SampleType::Int, 44_100, 2, None);
        assert_eq!(own_format(&pcm16), Some(Output::Int16));
        let pcm24 = WaveFormat::new(32, 24, SampleType::Int, 48_000, 2, None);
        assert_eq!(own_format(&pcm24), Some(Output::Int32));
        let wide = WaveFormat::new(32, 32, SampleType::Float, 48_000, 16, None);
        assert_eq!(own_format(&wide), None);
    }
}
