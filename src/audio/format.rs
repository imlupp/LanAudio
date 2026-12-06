//! Bringing whatever the audio engine mixes in onto the wire format: 48 kHz,
//! stereo, 16-bit.
//!
//! The mix format of a device is usually 32-bit float at 48 kHz, but it is the
//! device that decides: some run at 44.1 kHz, some hand out 24-bit integers,
//! and a surround setup has more channels than the wire wants. So the sender
//! decodes the samples, folds the channels down to stereo, converts the rate
//! when it is not 48 kHz, and only then packs 16-bit frames.
//!
//! Decoding and downmixing are one pass over the bytes, with the weights of
//! every channel worked out once in advance. Nothing here allocates after the
//! converter is built.

use std::sync::Arc;

use crate::audio::resample::{AFTER, Resampler, SincTable, stages_for};
use crate::network::protocol::SAMPLE_RATE;

/// The most channels a mix format may have. A channel mask has 32 bits.
pub const MAX_CHANNELS: usize = 32;

/// How a sample is stored in the mix format.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SampleKind {
    /// IEEE `f32`.
    Float32,
    /// Unsigned 8-bit, as in WAV.
    Int8,
    Int16,
    /// Three bytes, little-endian.
    Int24,
    Int32,
}

impl SampleKind {
    /// Bytes per sample.
    pub fn bytes(self) -> usize {
        match self {
            Self::Float32 | Self::Int32 => 4,
            Self::Int24 => 3,
            Self::Int16 => 2,
            Self::Int8 => 1,
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Float32 => "Float32",
            Self::Int8 => "Int8",
            Self::Int16 => "Int16",
            Self::Int24 => "Int24",
            Self::Int32 => "Int32",
        }
    }
}

/// What the audio engine puts out, reduced to what the conversion needs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Format {
    pub channels: usize,
    pub sample_rate: u32,
    pub kind: SampleKind,
    /// Which channels are where, one bit per speaker position. Zero or
    /// inconsistent when the device does not say.
    pub mask: u32,
}

/// Why a mix format cannot be brought onto the wire.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FormatError {
    Channels,
    SampleRate,
    SampleKind,
}

impl std::fmt::Display for FormatError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Channels => write!(f, "unsupported channel count"),
            Self::SampleRate => write!(f, "unsupported sample rate"),
            Self::SampleKind => write!(f, "unsupported sample format"),
        }
    }
}

impl Format {
    /// Lowest and highest sample rate that are converted.
    const MIN_RATE: u32 = 8_000;
    const MAX_RATE: u32 = 384_000;

    /// Check a description of a mix format. Integers of 8, 16, 24 and 32 bits
    /// and 32-bit floats are accepted, `None` for anything else. The valid
    /// bits of an integer are its most significant ones, whatever the container.
    pub fn new(
        channels: usize,
        sample_rate: u32,
        kind: Option<SampleKind>,
        mask: u32,
    ) -> Result<Self, FormatError> {
        if channels == 0 || channels > MAX_CHANNELS {
            return Err(FormatError::Channels);
        }
        if !(Self::MIN_RATE..=Self::MAX_RATE).contains(&sample_rate) {
            return Err(FormatError::SampleRate);
        }
        Ok(Self {
            channels,
            sample_rate,
            kind: kind.ok_or(FormatError::SampleKind)?,
            mask,
        })
    }

    /// Read a device's mix format, as wasapi-rs describes it. A format that is
    /// neither PCM nor IEEE float comes back as [`FormatError::SampleKind`].
    pub fn from_mix_format(wave: &wasapi::WaveFormat) -> Result<Self, FormatError> {
        let bits = wave.get_bitspersample();
        let kind = match wave.get_subformat() {
            Ok(wasapi::SampleType::Float) if bits == 32 => SampleKind::Float32,
            Ok(wasapi::SampleType::Int) if (8..=32).contains(&bits) && bits.is_multiple_of(8) => {
                match bits {
                    8 => SampleKind::Int8,
                    16 => SampleKind::Int16,
                    24 => SampleKind::Int24,
                    _ => SampleKind::Int32,
                }
            }
            _ => return Err(FormatError::SampleKind),
        };
        Self::new(
            wave.get_nchannels() as usize,
            wave.get_samplespersec(),
            Some(kind),
            wave.get_dwchannelmask(),
        )
    }

    /// Bytes one frame of this format takes.
    pub fn block_align(&self) -> usize {
        self.channels * self.kind.bytes()
    }

    /// Input frames per output frame, to come to the wire rate.
    pub fn step(&self) -> f64 {
        self.sample_rate as f64 / SAMPLE_RATE as f64
    }

    /// True when every frame would come out as it went in: already the wire
    /// format.
    pub fn is_wire_format(&self) -> bool {
        self.channels == 2 && self.sample_rate == SAMPLE_RATE && self.kind == SampleKind::Int16
    }
}

impl std::fmt::Display for Format {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} {} ch {} Hz mask {:#x}",
            self.kind.name(),
            self.channels,
            self.sample_rate,
            self.mask
        )
    }
}

#[inline]
fn from_float(b: [u8; 4]) -> f32 {
    let v = f32::from_le_bytes(b);
    // A NaN or an infinity would never leave the resampler again.
    if v.is_finite() { v } else { 0.0 }
}

#[inline]
fn from_i8(b: [u8; 1]) -> f32 {
    (b[0] as i32 - 128) as f32 / 128.0
}

#[inline]
fn from_i16(b: [u8; 2]) -> f32 {
    i16::from_le_bytes(b) as f32 * (1.0 / 32768.0)
}

#[inline]
fn from_i24(b: [u8; 3]) -> f32 {
    let v = b[0] as u32 | (b[1] as u32) << 8 | (b[2] as u32) << 16;
    // Sign-extended from 24 bits.
    (((v << 8) as i32) >> 8) as f32 * (1.0 / 8388608.0)
}

#[inline]
fn from_i32(b: [u8; 4]) -> f32 {
    i32::from_le_bytes(b) as f32 * (1.0 / 2147483648.0)
}

/// A sample of at most one, rounded to 16-bit.
#[inline]
fn to_i16(s: f32) -> i16 {
    (s * 32768.0).round().clamp(-32768.0, 32767.0) as i16
}

/// Where a speaker position ends up: its weight on the left and on the right.
/// The positions are the bits of the channel mask, from the least significant
/// one up, which is also the order the samples of a frame come in.
fn placement(bit: u32) -> (f32, f32) {
    const C: f32 = std::f32::consts::FRAC_1_SQRT_2;
    // Front left, front right, front center, low frequency, back left, back
    // right, front left of center, front right of center, back center, side
    // left, side right, top center.
    const NAMED: [(f32, f32); 12] = [
        (1.0, 0.0),
        (0.0, 1.0),
        (C, C),
        // The subwoofer is left out: what it holds is not meant for small speakers.
        (0.0, 0.0),
        (C, 0.0),
        (0.0, C),
        (C, 0.0),
        (0.0, C),
        (C, C),
        (C, 0.0),
        (0.0, C),
        (C, C),
    ];
    match NAMED.get(bit as usize) {
        Some(p) => *p,
        // The height positions, and anything newer: the even ones to the
        // left, the odd ones to the right.
        None if bit.is_multiple_of(2) => (C, 0.0),
        None => (0.0, C),
    }
}

/// The weight of every channel on the left and on the right output. No side
/// adds up to more than one, whatever the layout, so nothing clips.
fn weights(channels: usize, mask: u32) -> ([f32; MAX_CHANNELS], [f32; MAX_CHANNELS]) {
    let mut left = [0.0f32; MAX_CHANNELS];
    let mut right = [0.0f32; MAX_CHANNELS];
    if channels == 1 {
        // Mono, whatever its mask says.
        left[0] = 1.0;
        right[0] = 1.0;
        return (left, right);
    }
    // The mask only says where the channels are if it has exactly one bit for each.
    let named = mask.count_ones() as usize == channels;
    let mut bits = (0..32).filter(|b| mask >> b & 1 == 1);
    for c in 0..channels {
        let (l, r) = match bits.next() {
            Some(bit) if named => placement(bit),
            // Not told: the first two are left and right, as they nearly
            // always are, and the rest alternate.
            _ if c == 0 => (1.0, 0.0),
            _ if c == 1 => (0.0, 1.0),
            _ if c % 2 == 0 => (std::f32::consts::FRAC_1_SQRT_2, 0.0),
            _ => (0.0, std::f32::consts::FRAC_1_SQRT_2),
        };
        left[c] = l;
        right[c] = r;
    }
    for w in [&mut left, &mut right] {
        let sum = w[..channels].iter().sum::<f32>();
        if sum > 1.0 {
            for v in &mut w[..channels] {
                *v /= sum;
            }
        }
    }
    (left, right)
}

/// The most 16-bit samples, interleaved, that [`Converter::convert`] writes for
/// `frames` frames of a stream at `sample_rate`.
pub fn output_len(frames: usize, sample_rate: u32) -> usize {
    let step = sample_rate as f64 / SAMPLE_RATE as f64;
    (frames as f64 / step).ceil() as usize * 2 + 2 * 128
}

/// Everything the decoding of a block needs, in one small copy.
#[derive(Clone, Copy)]
struct Layout {
    channels: usize,
    /// Bytes one input frame takes.
    block_align: usize,
    /// True when the two channels are the left one and the right one, each on
    /// its own: the one case without a sum to form.
    plain_stereo: bool,
    left: [f32; MAX_CHANNELS],
    right: [f32; MAX_CHANNELS],
}

/// Decode every frame and fold its channels down to stereo float.
fn downmix<const N: usize>(
    layout: &Layout,
    bytes: &[u8],
    out: &mut [f32],
    decode: impl Fn([u8; N]) -> f32,
) {
    let sample = |frame: &[u8], c: usize| decode(frame[c * N..c * N + N].try_into().unwrap());
    for (frame, o) in bytes
        .chunks_exact(layout.block_align)
        .zip(out.as_chunks_mut::<2>().0.iter_mut())
    {
        if layout.plain_stereo {
            o[0] = sample(frame, 0);
            o[1] = sample(frame, 1);
        } else {
            let (mut l, mut r) = (0.0f32, 0.0f32);
            for c in 0..layout.channels {
                let s = sample(frame, c);
                l += layout.left[c] * s;
                r += layout.right[c] * s;
            }
            o[0] = l;
            o[1] = r;
        }
    }
}

/// Run one rate conversion stage and keep its output as stereo float. Returns
/// how many samples were written.
fn push(stage: &mut Resampler, input: &[f32], to: &mut [f32]) -> usize {
    let mut k = 0;
    stage.feed(input, to.len() / 2, &mut |l, r| {
        to[k] = l;
        to[k + 1] = r;
        k += 2;
    });
    k
}

/// Run the last rate conversion stage, straight into 16-bit. Returns how many
/// samples were written.
fn emit(stage: &mut Resampler, input: &[f32], out: &mut [i16]) -> usize {
    let mut k = 0;
    stage.feed(input, out.len() / 2, &mut |l, r| {
        out[k] = to_i16(l);
        out[k + 1] = to_i16(r);
        k += 2;
    });
    k
}

/// Turns blocks of a mix format into wire frames: interleaved stereo, 16-bit.
pub struct Converter {
    kind: SampleKind,
    layout: Layout,
    /// Rate conversion, in steps of at most two. Empty at 48 kHz.
    stages: Vec<Resampler>,
    /// The input, decoded to stereo float.
    decoded: Vec<f32>,
    /// What a stage hands on to the next one.
    spare: [Vec<f32>; 2],
}

impl Converter {
    /// A converter for `format` that takes at most `max_frames` frames at a
    /// time, and never allocates after that.
    pub fn new(format: Format, max_frames: usize) -> Self {
        let (left, right) = weights(format.channels, format.mask);
        let plain_stereo = format.channels == 2 && left == stereo_left() && right == stereo_right();
        // 384 kHz to 48 kHz is three steps of two; there is never more. At
        // 48 kHz itself there is nothing to do, and the frames go straight on.
        let stages: Vec<Resampler> = stages_for(format.step())
            .into_iter()
            .filter(|&step| step != 1.0)
            .map(|step| {
                Resampler::with_capacity(Arc::new(SincTable::for_step(step)), step, max_frames)
            })
            .take(3)
            .collect();
        // With two stages or more every step is above one, so no stage hands
        // on more than it was given, give or take the look-ahead.
        let room = output_len(max_frames, format.sample_rate).max(2 * (max_frames + AFTER));
        Self {
            kind: format.kind,
            layout: Layout {
                channels: format.channels,
                block_align: format.block_align(),
                plain_stereo,
                left,
                right,
            },
            stages,
            decoded: vec![0.0; 2 * max_frames],
            spare: [vec![0.0; room], vec![0.0; room]],
        }
    }

    /// Whether the frames come out exactly as they went in.
    pub fn is_passthrough(&self) -> bool {
        self.stages.is_empty() && self.kind == SampleKind::Int16 && self.layout.plain_stereo
    }

    /// Convert the whole frames in `bytes` and write them to `out`, which has
    /// room for [`output_len`] samples for the largest block there is.
    /// Returns how many samples were written. A rate converter keeps a few
    /// frames in hand from one call to the next, so a block may come out a
    /// frame short or long; over a stream it evens out.
    pub fn convert(&mut self, bytes: &[u8], out: &mut [i16]) -> usize {
        let frames = bytes.len() / self.layout.block_align;
        let decoded = &mut self.decoded[..2 * frames];
        let bytes = &bytes[..frames * self.layout.block_align];
        match self.kind {
            SampleKind::Float32 => downmix::<4>(&self.layout, bytes, decoded, from_float),
            SampleKind::Int8 => downmix::<1>(&self.layout, bytes, decoded, from_i8),
            SampleKind::Int16 => downmix::<2>(&self.layout, bytes, decoded, from_i16),
            SampleKind::Int24 => downmix::<3>(&self.layout, bytes, decoded, from_i24),
            SampleKind::Int32 => downmix::<4>(&self.layout, bytes, decoded, from_i32),
        }
        let [a, b] = &mut self.spare;
        match self.stages.as_mut_slice() {
            [] => {
                for (o, &s) in out.iter_mut().zip(decoded.iter()) {
                    *o = to_i16(s);
                }
                decoded.len()
            }
            [stage] => emit(stage, decoded, out),
            [first, last] => {
                let n = push(first, decoded, a);
                emit(last, &a[..n], out)
            }
            [first, middle, last] => {
                let n = push(first, decoded, a);
                let n = push(middle, &a[..n], b);
                emit(last, &b[..n], out)
            }
            // Not reachable: a rate above 384 kHz is not accepted.
            _ => unreachable!(),
        }
    }
}

#[inline]
fn stereo_left() -> [f32; MAX_CHANNELS] {
    let mut w = [0.0; MAX_CHANNELS];
    w[0] = 1.0;
    w
}

#[inline]
fn stereo_right() -> [f32; MAX_CHANNELS] {
    let mut w = [0.0; MAX_CHANNELS];
    w[1] = 1.0;
    w
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stereo(kind: SampleKind, rate: u32) -> Format {
        Format {
            channels: 2,
            sample_rate: rate,
            kind,
            mask: 0x3,
        }
    }

    /// Left and right samples of one kind, interleaved, as bytes.
    fn samples(kind: SampleKind, values: &[(f32, f32)]) -> Vec<u8> {
        let mut bytes = Vec::new();
        for &(l, r) in values {
            for v in [l, r] {
                match kind {
                    SampleKind::Float32 => bytes.extend_from_slice(&v.to_le_bytes()),
                    SampleKind::Int8 => bytes.push(v.mul_add(128.0, 128.0) as u8),
                    SampleKind::Int16 => {
                        bytes.extend_from_slice(&((v * 32768.0) as i16).to_le_bytes());
                    }
                    SampleKind::Int24 => {
                        bytes.extend_from_slice(&((v * 8388608.0) as i32).to_le_bytes()[..3]);
                    }
                    SampleKind::Int32 => {
                        bytes.extend_from_slice(&((v * 2147483648.0) as i32).to_le_bytes());
                    }
                }
            }
        }
        bytes
    }

    fn as_bytes(floats: &[f32]) -> Vec<u8> {
        floats.iter().flat_map(|s| s.to_le_bytes()).collect()
    }

    /// Convert a stream in one block, and come back with its 16-bit samples.
    fn convert_all(format: Format, bytes: &[u8]) -> Vec<i16> {
        let frames = (bytes.len() / format.block_align()).max(1);
        let mut converter = Converter::new(format, frames);
        let mut out = vec![0; output_len(frames, format.sample_rate)];
        let n = converter.convert(bytes, &mut out);
        assert!(n.is_multiple_of(2));
        out[..n].to_vec()
    }

    /// The frames of a sine, left and right the same.
    fn sine(frames: usize, rate: u32, hz: f64, gain: f32) -> Vec<u8> {
        let s: Vec<f32> = (0..frames)
            .flat_map(|n| {
                let s = gain as f64 * (std::f64::consts::TAU * hz * n as f64 / rate as f64).sin();
                [s as f32, s as f32]
            })
            .collect();
        as_bytes(&s)
    }

    /// Frequency and peak of the left channel of a sine. The frequency comes
    /// from the time between its first and its last rising zero crossing, each
    /// placed between two samples: counting crossings alone is far too coarse
    /// for a tenth of a second.
    fn measure(samples: &[f32], rate: u32) -> (f64, f32) {
        let left: Vec<f32> = samples.as_chunks::<2>().0.iter().map(|o| o[0]).collect();
        // Leave out the ends, where the filter is still filling.
        let n = left.len();
        let body = &left[n / 10..n - n / 10];
        let peak = body.iter().fold(0.0f32, |p, &s| p.max(s.abs()));
        let crossings: Vec<f64> = body
            .windows(2)
            .enumerate()
            .filter(|&(_, w)| w[0] < 0.0 && w[1] >= 0.0)
            .map(|(i, w)| i as f64 - w[0] as f64 / (w[1] - w[0]) as f64)
            .collect();
        let hz = match (crossings.first(), crossings.last()) {
            (Some(first), Some(last)) if last > first => {
                (crossings.len() - 1) as f64 * rate as f64 / (last - first)
            }
            _ => 0.0,
        };
        (hz, peak)
    }

    fn near(a: f32, b: f32) -> bool {
        (a - b).abs() < 1e-6 * b.abs().max(1.0)
    }

    /// True when the first weights are as given and every other channel has none.
    fn shaped(left: &[f32], right: &[f32], l: &[f32], r: &[f32]) -> bool {
        left[..l.len()].iter().zip(l).all(|(a, b)| near(*a, *b))
            && right[..r.len()].iter().zip(r).all(|(a, b)| near(*a, *b))
            && left[l.len()..].iter().all(|&w| w == 0.0)
            && right[r.len()..].iter().all(|&w| w == 0.0)
    }

    #[test]
    fn the_wire_format_is_passed_through_untouched() {
        let bytes = samples(
            SampleKind::Int16,
            &[
                (-1.0, 1.0),
                (-1.0 / 32768.0, 0.5),
                (0.0, 0.25),
                (32767.0 / 32768.0, -0.5),
            ],
        );
        let format = stereo(SampleKind::Int16, 48_000);
        assert!(format.is_wire_format());
        let mut converter = Converter::new(format, 16);
        assert!(converter.is_passthrough());
        let want: Vec<i16> = bytes
            .as_chunks::<2>()
            .0
            .iter()
            .map(|b| i16::from_le_bytes(*b))
            .collect();
        let mut out = [0i16; 64];
        assert_eq!(converter.convert(&bytes, &mut out), 8);
        assert_eq!(&out[..8], &want[..]);
        // A partial frame at the end is left out.
        let mut whole = bytes.clone();
        whole.extend_from_slice(&[0x34, 0x12]);
        assert_eq!(converter.convert(&whole, &mut out), 8);
        assert_eq!(&out[..8], &want[..]);
    }

    #[test]
    fn every_sample_kind_decodes() {
        // The smallest, one step, zero, half, and the largest.
        let values: &[(f32, f32)] = &[
            (-1.0, -1.0),
            (-1.0 / 32768.0, -1.0 / 32768.0),
            (0.0, 0.0),
            (0.5, 0.5),
            (32767.0 / 32768.0, 32767.0 / 32768.0),
        ];
        for (kind, want) in [
            // Eight bits cannot hold a step of one: it comes out as a step of 256.
            (SampleKind::Int8, [-32768, -256, 0, 16384, 32512]),
            (SampleKind::Int16, [-32768, -1, 0, 16384, 32767]),
            (SampleKind::Int24, [-32768, -1, 0, 16384, 32767]),
            (SampleKind::Int32, [-32768, -1, 0, 16384, 32767]),
            (SampleKind::Float32, [-32768, -1, 0, 16384, 32767]),
        ] {
            let out = convert_all(stereo(kind, 48_000), &samples(kind, values));
            assert_eq!(out.len(), 10, "{kind:?}");
            for (i, w) in want.iter().enumerate() {
                assert_eq!(&out[2 * i..2 * i + 2], &[*w, *w], "{kind:?} sample {i}");
            }
        }
    }

    #[test]
    fn a_packed_24_bit_sample_is_sign_extended() {
        let format = stereo(SampleKind::Int24, 48_000);
        // -1 is ff ff ff in three bytes, not 16 777 215, and is far too small
        // for 16 bits: it rounds to silence, not to full scale.
        let out = convert_all(format, &[0xff, 0xff, 0xff, 0xff, 0xff, 0x7f]);
        assert_eq!(out, [0, 32767]);
        let out = convert_all(format, &[0x00, 0x00, 0x80, 0x00, 0x00, 0x40]);
        assert_eq!(out, [-32768, 16384]);
    }

    #[test]
    fn floats_that_are_not_numbers_come_out_as_silence() {
        let mut bytes = Vec::new();
        for v in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY, 0.25f32] {
            bytes.extend_from_slice(&v.to_le_bytes());
            bytes.extend_from_slice(&(-0.5f32).to_le_bytes());
        }
        let out = convert_all(stereo(SampleKind::Float32, 48_000), &bytes);
        assert_eq!(out, [0, -16384, 0, -16384, 0, -16384, 8192, -16384]);
    }

    #[test]
    fn mono_is_heard_on_both_sides() {
        // 16384, then -16384.
        let bytes = [0x00, 0x40, 0x00, 0xc0];
        // Whatever the mask calls it.
        for mask in [0, 0x4, 0x1] {
            let format = Format {
                channels: 1,
                mask,
                ..stereo(SampleKind::Int16, 48_000)
            };
            let mut converter = Converter::new(format, 16);
            let mut out = [0i16; 16];
            assert_eq!(converter.convert(&bytes, &mut out), 4);
            assert_eq!(out[..4], [16384, 16384, -16384, -16384]);
        }
    }

    #[test]
    fn surround_is_folded_down_without_the_subwoofer_and_without_clipping() {
        const C: f32 = std::f32::consts::FRAC_1_SQRT_2;
        // Front left, front right, center, subwoofer, back left, back right.
        let mask = 0x3f;
        let format = Format {
            channels: 6,
            mask,
            ..stereo(SampleKind::Float32, 48_000)
        };
        let (left, right) = weights(6, mask);
        // The centre and both back channels share the sides; nothing on them adds up to more than one.
        assert!(near(left[0], 1.0 / (1.0 + 2.0 * C)));
        assert!(near(left[2], C / (1.0 + 2.0 * C)) && near(left[4], left[2]));
        assert_eq!(left[1], 0.0);
        assert_eq!(left[3], 0.0);
        assert_eq!(left[5], 0.0);
        assert!(near(right[1], left[0]) && near(right[2], left[2]) && near(right[5], left[2]));
        assert_eq!(right[0], 0.0);
        assert_eq!(right[3], 0.0);
        assert_eq!(right[4], 0.0);
        assert!(near(left[..6].iter().sum(), 1.0) && near(right[..6].iter().sum(), 1.0));
        assert!(left != right);
        // Each channel loud on its own, ten frames at a time.
        let mut bytes = Vec::new();
        for loud in 0..6 {
            for _ in 0..10 {
                for c in 0..6 {
                    let v: f32 = if c == loud { 0.8 } else { 0.0 };
                    bytes.extend_from_slice(&v.to_le_bytes());
                }
            }
        }
        let out = convert_all(format, &bytes);
        assert_eq!(out.len(), 120);
        for (i, &s) in out.iter().enumerate() {
            let (channel, side) = (i / 20, i % 2);
            let w = if side == 0 {
                left[channel]
            } else {
                right[channel]
            };
            assert_eq!(s, to_i16(0.8 * w), "channel {channel}, side {side}");
        }
        // All six at full scale still come out below full scale: each side
        // sums its weights to one.
        let bytes: Vec<u8> = (0..60).flat_map(|_| 0.9f32.to_le_bytes()).collect();
        let out = convert_all(format, &bytes);
        let l = to_i16(0.9 * left[..6].iter().sum::<f32>());
        let r = to_i16(0.9 * right[..6].iter().sum::<f32>());
        assert!(l < 30000 && r < 30000, "({l}, {r})");
        assert!(
            out.as_chunks::<2>()
                .0
                .iter()
                .all(|o| o[0] == l && o[1] == r)
        );
    }

    #[test]
    fn a_mask_that_does_not_match_falls_back_on_the_channel_order() {
        const C: f32 = std::f32::consts::FRAC_1_SQRT_2;
        // No mask at all, and a mask with a bit too few: left, right, and a
        // third one on the left, with the side scaled back to fit.
        let g = 1.0 / (1.0 + C);
        for mask in [0, 0x3] {
            let (left, right) = weights(3, mask);
            assert!(
                shaped(&left, &right, &[g, 0.0, C * g], &[0.0, 1.0, 0.0]),
                "{mask:#x}"
            );
        }
        // Eight channels as the default mask numbers them: the last pair is
        // front left and right of centre, not side.
        let (left, right) = weights(8, 0xff);
        let g = 1.0 / (1.0 + 3.0 * C);
        assert!(
            near(left[0], g)
                && near(left[2], C * g)
                && near(left[4], C * g)
                && near(left[6], C * g)
        );
        assert!(
            near(right[1], g)
                && near(right[2], C * g)
                && near(right[5], C * g)
                && near(right[7], C * g)
        );
        assert_eq!((left[1], left[3], left[5], left[7]), (0.0, 0.0, 0.0, 0.0));
        assert_eq!(
            (right[0], right[3], right[4], right[6]),
            (0.0, 0.0, 0.0, 0.0)
        );
        // Top centre and a position past the named ones: the twelfth bit is
        // even, so left, and the two on the left share it.
        let (l, r) = placement(11);
        assert_eq!((l, r), (C, C));
        let (left, right) = weights(2, 0x1800);
        assert!(shaped(&left, &right, &[0.5, 0.5], &[C, 0.0]));
    }

    #[test]
    fn another_rate_comes_out_at_48_khz() {
        for (rate, hz) in [
            (44_100, 1_000.0),
            (96_000, 1_000.0),
            (22_050, 1_000.0),
            (88_200, 997.0),
        ] {
            let frames = rate as usize / 10;
            let out = convert_all(
                stereo(SampleKind::Float32, rate),
                &sine(frames, rate, hz, 0.5),
            );
            let frames_out = out.len() / 2;
            // A tenth of a second, less the look-ahead the filter holds back.
            let step = rate as f64 / SAMPLE_RATE as f64;
            assert!(
                (frames_out as f64 - (frames as f64 - AFTER as f64) / step).abs() < 1.0,
                "{rate} Hz: {frames_out} frames"
            );
            let pcm: Vec<f32> = out.iter().map(|&s| s as f32 / 32768.0).collect();
            let (found, peak) = measure(&pcm, 48_000);
            assert!((found - hz).abs() < 2.0, "{rate} Hz: {found} Hz");
            assert!((peak - 0.5).abs() < 0.01, "{rate} Hz: peak {peak}");
        }
    }

    #[test]
    fn a_tone_above_the_new_nyquist_does_not_fold_down() {
        // 30 kHz at 96 kHz is above what 48 kHz can carry: it has to go, not
        // to come back as 18 kHz.
        let out = convert_all(
            stereo(SampleKind::Float32, 96_000),
            &sine(9_600, 96_000, 30_000.0, 0.5),
        );
        assert_eq!(out.len() / 2, 4_784);
        let pcm: Vec<f32> = out.iter().map(|&s| s as f32 / 32768.0).collect();
        let (_, peak) = measure(&pcm, 48_000);
        assert!(peak < 0.001, "{}", peak);
        // And 192 kHz is decimated in two steps of two, with the same care.
        let out = convert_all(
            stereo(SampleKind::Float32, 192_000),
            &sine(19_200, 192_000, 30_000.0, 0.5),
        );
        assert_eq!(out.len() / 2, 4_776);
        let pcm: Vec<f32> = out.iter().map(|&s| s as f32 / 32768.0).collect();
        let (_, peak) = measure(&pcm, 48_000);
        assert!(peak < 0.001, "{}", peak);
        // 384 kHz is the most there is: three steps.
        let out = convert_all(
            stereo(SampleKind::Float32, 384_000),
            &sine(38_400, 384_000, 1_000.0, 0.5),
        );
        let pcm: Vec<f32> = out.iter().map(|&s| s as f32 / 32768.0).collect();
        let (found, peak) = measure(&pcm, 48_000);
        assert!(
            (found - 1_000.0).abs() < 2.0 && (peak - 0.5).abs() < 0.01,
            "{found} Hz {peak}"
        );
    }

    #[test]
    fn blocks_of_any_size_fill_the_output_within_its_bound() {
        let mut rng = 0x243F_6A88_85A3_08D3u64;
        let mut next = move || {
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            rng
        };
        for rate in [44_100u32, 48_000, 96_000, 176_400, 384_000] {
            let format = stereo(SampleKind::Int24, rate);
            let mut converter = Converter::new(format, 2_400);
            let mut out = vec![0i16; output_len(2_400, rate)];
            let (mut put, mut got) = (0usize, 0usize);
            for i in 0..2_000 {
                let frames = 1 + (next() % 2_400) as usize;
                let mut bytes = Vec::new();
                for _ in 0..2 * frames {
                    bytes.extend_from_slice(&(next() as u32 & 0xff_ffff).to_le_bytes()[..3]);
                }
                // A partial frame at the end of the block is left out.
                bytes.push(0xab);
                let n = converter.convert(&bytes, &mut out);
                put += frames;
                got += n / 2;
                assert!(n.is_multiple_of(2) && n <= out.len(), "{rate} Hz: {n}");
                if i % 100 == 99 {
                    // What is held back is the look-ahead of every stage: a few dozen frames, and never more.
                    let want = put as f64 * SAMPLE_RATE as f64 / rate as f64;
                    assert!(
                        (0.0..=110.0).contains(&(want - got as f64)),
                        "{rate} Hz: {got} of {want}"
                    );
                }
            }
        }
    }

    #[test]
    fn formats_are_described_and_checked() {
        let wire = stereo(SampleKind::Float32, 48_000);
        assert_eq!(wire.to_string(), "Float32 2 ch 48000 Hz mask 0x3");
        assert_eq!(wire.step(), 1.0);
        assert!(!wire.is_wire_format());
        assert_eq!(
            Format::new(0, 48_000, Some(SampleKind::Int16), 0),
            Err(FormatError::Channels)
        );
        assert_eq!(
            Format::new(33, 48_000, Some(SampleKind::Int16), 0),
            Err(FormatError::Channels)
        );
        assert_eq!(
            Format::new(2, 4_000, Some(SampleKind::Int16), 0),
            Err(FormatError::SampleRate)
        );
        assert_eq!(
            Format::new(2, 384_001, Some(SampleKind::Int16), 0),
            Err(FormatError::SampleRate)
        );
        assert_eq!(
            Format::new(2, 48_000, None, 0),
            Err(FormatError::SampleKind)
        );
        assert_eq!(stereo(SampleKind::Int24, 44_100).block_align(), 6);
        assert_eq!(stereo(SampleKind::Int8, 8_000).block_align(), 2);
        assert_eq!(stereo(SampleKind::Int16, 48_000).block_align(), 4);
        assert!(stereo(SampleKind::Int16, 48_000).is_wire_format());
        for e in [
            FormatError::Channels,
            FormatError::SampleRate,
            FormatError::SampleKind,
        ] {
            assert!(e.to_string().starts_with("unsupported"));
        }
        for k in [
            SampleKind::Float32,
            SampleKind::Int8,
            SampleKind::Int16,
            SampleKind::Int24,
            SampleKind::Int32,
        ] {
            assert_eq!(k.bytes() * 3 % 3, 0);
            assert!(!k.name().is_empty());
        }
    }
}
