//! Wire format of a LanAudio datagram.
//!
//! Every datagram is one fixed header followed by a PCM payload. All integers are
//! little-endian.
//!
//! ```text
//! offset  size  field
//!      0     4  magic "LANA"
//!      4     1  protocol version (1)
//!      5     1  flags, reserved, must be 0
//!      6     2  payload length in bytes (4..=960, multiple of 4)
//!      8     2  sample rate (48000)
//!     10     1  channel count (2)
//!     11     1  sample format (1 = signed 16-bit little-endian PCM)
//!     12     4  stream id, random per sender session
//!     16     4  sequence number, wraps at 2^32
//!     20     8  sample frame position of the first payload frame
//!     28     4  CRC-32 (IEEE) over bytes 0..28 followed by the payload
//!     32   ...  payload: interleaved stereo frames, 4 bytes per frame
//! ```
//!
//! A "frame" is one sample for each channel, so the payload holds
//! `length / 4` frames. A full packet of 240 frames is 5 ms of audio and 992
//! bytes on the wire, which stays below the payload limit of a standard Ethernet
//! MTU, so datagrams are never fragmented.

use std::sync::OnceLock;

pub const MAGIC: [u8; 4] = *b"LANA";
pub const PROTOCOL_VERSION: u8 = 1;
pub const HEADER_LEN: usize = 32;
pub const MAX_PAYLOAD_LEN: usize = 960;
pub const SAMPLE_RATE: u32 = 48_000;
pub const CHANNELS: u16 = 2;
pub const SAMPLE_FORMAT_S16LE: u8 = 1;
pub const BYTES_PER_FRAME: usize = 4;
pub const MAX_PAYLOAD_FRAMES: usize = MAX_PAYLOAD_LEN / BYTES_PER_FRAME;
/// Sample frames per millisecond at the wire sample rate.
pub const FRAMES_PER_MS: u64 = SAMPLE_RATE as u64 / 1000;
/// Longest datagram that can ever be valid.
pub const MAX_DATAGRAM_LEN: usize = HEADER_LEN + MAX_PAYLOAD_LEN;

const CRC_OFFSET: usize = 28;

/// The header fields that carry information. Everything else in the header is
/// fixed by the protocol version and is only validated.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PacketHeader {
    pub stream_id: u32,
    pub seq: u32,
    pub frame_pos: u64,
    /// Number of stereo frames in the payload, 1..=240.
    pub frames: u16,
}

/// Why a datagram was rejected.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PacketError {
    /// Shorter than the header, so there is nothing to look at.
    TooShort,
    BadMagic,
    BadVersion(u8),
    BadFlags(u8),
    /// Payload length is zero, too large, not a whole number of frames, or does
    /// not match the size of the datagram.
    BadLength,
    /// Sample rate, channel count or sample format differ from the protocol.
    BadFormat,
    BadCrc,
}

/// Size of the datagram that carries `payload_len` payload bytes.
pub const fn datagram_len(payload_len: usize) -> usize {
    HEADER_LEN + payload_len
}

/// Write header and payload into `buf` and return the datagram length.
///
/// `buf` must be at least [`datagram_len`]`(payload.len())` bytes long, and the
/// payload must be 1..=[`MAX_PAYLOAD_LEN`] bytes and a whole number of frames.
/// Both are properties of the sender's own code, so violations panic.
pub fn encode(buf: &mut [u8], hdr: &PacketHeader, payload: &[u8]) -> usize {
    assert!(
        !payload.is_empty()
            && payload.len() <= MAX_PAYLOAD_LEN
            && payload.len().is_multiple_of(BYTES_PER_FRAME),
        "payload must be 1..={MAX_PAYLOAD_LEN} bytes and a whole number of frames"
    );
    let total = datagram_len(payload.len());
    let datagram = buf
        .get_mut(..total)
        .expect("encode buffer too small for the payload");

    datagram[0..4].copy_from_slice(&MAGIC);
    datagram[4] = PROTOCOL_VERSION;
    datagram[5] = 0;
    datagram[6..8].copy_from_slice(&(payload.len() as u16).to_le_bytes());
    datagram[8..10].copy_from_slice(&(SAMPLE_RATE as u16).to_le_bytes());
    datagram[10] = CHANNELS as u8;
    datagram[11] = SAMPLE_FORMAT_S16LE;
    datagram[12..16].copy_from_slice(&hdr.stream_id.to_le_bytes());
    datagram[16..20].copy_from_slice(&hdr.seq.to_le_bytes());
    datagram[20..28].copy_from_slice(&hdr.frame_pos.to_le_bytes());
    datagram[HEADER_LEN..].copy_from_slice(payload);

    let crc = crc32(&datagram[HEADER_LEN..], crc32(&datagram[..CRC_OFFSET], 0));
    datagram[CRC_OFFSET..HEADER_LEN].copy_from_slice(&crc.to_le_bytes());
    total
}

/// Validate a datagram and return its header and payload.
///
/// The cheap structural checks run first, so garbage is rejected without
/// paying for the CRC. Nothing from the datagram is trusted until all of
/// them pass.
pub fn decode(datagram: &[u8]) -> Result<(PacketHeader, &[u8]), PacketError> {
    let header = datagram.get(..HEADER_LEN).ok_or(PacketError::TooShort)?;
    if header[0..4] != MAGIC {
        return Err(PacketError::BadMagic);
    }
    if header[4] != PROTOCOL_VERSION {
        return Err(PacketError::BadVersion(header[4]));
    }
    if header[5] != 0 {
        return Err(PacketError::BadFlags(header[5]));
    }
    let len = u16::from_le_bytes([header[6], header[7]]) as usize;
    if len == 0 || len > MAX_PAYLOAD_LEN || !len.is_multiple_of(BYTES_PER_FRAME) {
        return Err(PacketError::BadLength);
    }
    if datagram.len() != datagram_len(len) {
        return Err(PacketError::BadLength);
    }
    if u16::from_le_bytes([header[8], header[9]]) != SAMPLE_RATE as u16
        || header[10] != CHANNELS as u8
        || header[11] != SAMPLE_FORMAT_S16LE
    {
        return Err(PacketError::BadFormat);
    }

    let mut crc = crc32(&datagram[..CRC_OFFSET], 0);
    crc = crc32(&datagram[HEADER_LEN..], crc);
    if crc != u32::from_le_bytes([header[28], header[29], header[30], header[31]]) {
        return Err(PacketError::BadCrc);
    }

    let hdr = PacketHeader {
        stream_id: u32::from_le_bytes([header[12], header[13], header[14], header[15]]),
        seq: u32::from_le_bytes([header[16], header[17], header[18], header[19]]),
        frame_pos: u64::from_le_bytes([
            header[20], header[21], header[22], header[23], header[24], header[25], header[26],
            header[27],
        ]),
        frames: (len / BYTES_PER_FRAME) as u16,
    };
    Ok((hdr, &datagram[HEADER_LEN..]))
}

/// CRC-32 as used by Ethernet and PNG, polynomial 0xEDB88320.
/// `init` continues an earlier computation, start one with 0.
pub fn crc32(data: &[u8], init: u32) -> u32 {
    static TABLE: OnceLock<[u32; 256]> = OnceLock::new();
    let table = TABLE.get_or_init(|| {
        let mut table = [0u32; 256];
        for (i, slot) in table.iter_mut().enumerate() {
            let mut c = i as u32;
            for _ in 0..8 {
                c = if c & 1 != 0 {
                    0xEDB8_8320 ^ (c >> 1)
                } else {
                    c >> 1
                };
            }
            *slot = c;
        }
        table
    });

    let mut c = init ^ 0xFFFF_FFFF;
    for &byte in data {
        c = table[((c ^ byte as u32) & 0xFF) as usize] ^ (c >> 8);
    }
    c ^ 0xFFFF_FFFF
}

/// What a newly received sequence number tells about the packet.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SeqEvent {
    /// First packet of a stream.
    First,
    /// Next in sequence.
    InOrder,
    /// Older than the highest seen so far, and not received before.
    Reordered,
    /// Sequence number seen before.
    Duplicate,
    /// Older than the tracking window, so it cannot be told from a duplicate.
    TooOld,
    /// New highest number, skipping `missing` numbers in between.
    Advanced { missing: u32 },
}

/// Tracks received sequence numbers for statistics.
///
/// It keeps a 64 packet history behind the highest number seen, in the manner
/// of an RTP reception report. Wrapping at 2^32 is handled by doing all
/// comparisons with wrapping differences.
#[derive(Debug)]
pub struct SeqTracker {
    highest: u32,
    base: u32,
    /// Bit `i` is set when packet `highest - 1 - i` has been received.
    window: u64,
    started: bool,
    received: u64,
}

impl Default for SeqTracker {
    fn default() -> Self {
        Self::new()
    }
}

impl SeqTracker {
    pub const fn new() -> Self {
        Self {
            highest: 0,
            base: 0,
            window: 0,
            started: false,
            received: 0,
        }
    }

    /// Forget everything, as when a new stream id appears.
    pub fn reset(&mut self) {
        *self = Self::new();
    }
    pub fn observe(&mut self, seq: u32) -> SeqEvent {
        if !self.started {
            self.started = true;
            self.highest = seq;
            self.base = seq;
            self.received = 1;
            return SeqEvent::First;
        }
        let diff = seq.wrapping_sub(self.highest) as i32;
        if diff == 0 {
            return SeqEvent::Duplicate;
        }
        if diff > 0 {
            let event = if diff == 1 {
                SeqEvent::InOrder
            } else {
                SeqEvent::Advanced {
                    missing: diff as u32 - 1,
                }
            };
            let diff = diff as u32;
            self.window = if diff >= 64 { 0 } else { self.window << diff };
            if diff <= 64 {
                // The old highest packet was received, and is now `diff - 1` back.
                self.window |= 1u64 << (diff - 1);
            }
            self.highest = seq;
            self.received += 1;
            return event;
        }
        let back = (-(diff as i64)) as u32 - 1;
        if back >= 64 {
            return SeqEvent::TooOld;
        }
        let mask = 1u64 << back;
        if self.window & mask != 0 {
            return SeqEvent::Duplicate;
        }
        self.window |= mask;
        self.received += 1;
        SeqEvent::Reordered
    }

    /// Packets of the sequence that have not been received so far.
    ///
    /// A packet that is late by more than 64 positions counts as lost even if
    /// it arrives later.
    pub fn missing(&self) -> u64 {
        if !self.started {
            return 0;
        }
        let expected = self.highest.wrapping_sub(self.base) as u64 + 1;
        expected.saturating_sub(self.received)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_packet() -> (PacketHeader, Vec<u8>) {
        let payload: Vec<u8> = (0..MAX_PAYLOAD_LEN as u16)
            .map(|i| (i.wrapping_mul(31) ^ 0x5A) as u8)
            .collect();
        let hdr = PacketHeader {
            stream_id: 0xDEAD_BEEF,
            seq: 0xFFFF_FFFE,
            frame_pos: 0x0102_0304_0506_0708,
            frames: MAX_PAYLOAD_FRAMES as u16,
        };
        (hdr, payload)
    }

    #[test]
    fn roundtrip_full_packet() {
        let (hdr, payload) = sample_packet();
        let mut buf = [0u8; MAX_DATAGRAM_LEN];
        let len = encode(&mut buf, &hdr, &payload);
        assert_eq!(len, MAX_DATAGRAM_LEN);
        let (got, got_payload) = decode(&buf).unwrap();
        assert_eq!(got, hdr);
        assert_eq!(got_payload, payload.as_slice());
    }

    #[test]
    fn roundtrip_short_packet_and_extreme_values() {
        for frames in [1u16, 2, 239, 240] {
            for (seq, pos, id) in [
                (0u32, 0u64, 0u32),
                (u32::MAX, u64::MAX, u32::MAX),
                (0x8000_0000, 1 << 63, 7),
            ] {
                let hdr = PacketHeader {
                    stream_id: id,
                    seq,
                    frame_pos: pos,
                    frames,
                };
                let payload = vec![0x7Fu8; frames as usize * BYTES_PER_FRAME];
                let mut buf = [0u8; MAX_DATAGRAM_LEN];
                let len = encode(&mut buf, &hdr, &payload);
                assert_eq!(len, datagram_len(payload.len()));
                let (got, got_payload) = decode(&buf[..len]).unwrap();
                assert_eq!(got, hdr);
                assert_eq!(got_payload, payload.as_slice());
            }
        }
    }

    #[test]
    fn header_layout_is_as_documented() {
        let (hdr, payload) = sample_packet();
        let mut buf = [0u8; MAX_DATAGRAM_LEN];
        encode(&mut buf, &hdr, &payload);
        assert_eq!(&buf[0..4], b"LANA");
        assert_eq!(buf[4], 1);
        assert_eq!(buf[5], 0);
        assert_eq!(
            u16::from_le_bytes([buf[6], buf[7]]) as usize,
            MAX_PAYLOAD_LEN
        );
        assert_eq!(u16::from_le_bytes([buf[8], buf[9]]), 48000);
        assert_eq!((buf[10], buf[11]), (2, 1));
        assert_eq!(
            u32::from_le_bytes([buf[12], buf[13], buf[14], buf[15]]),
            hdr.stream_id
        );
        assert_eq!(
            u32::from_le_bytes([buf[16], buf[17], buf[18], buf[19]]),
            hdr.seq
        );
        assert_eq!(
            u64::from_le_bytes([
                buf[20], buf[21], buf[22], buf[23], buf[24], buf[25], buf[26], buf[27]
            ]),
            hdr.frame_pos
        );
        assert_eq!(&buf[HEADER_LEN..], payload.as_slice());
    }

    #[test]
    fn crc_matches_reference_vector() {
        assert_eq!(crc32(b"123456789", 0), 0xCBF4_3926);
        assert_eq!(crc32(b"", 0), 0);
        let whole = crc32(b"hello world", 0);
        let split = crc32(b"world", crc32(b"hello ", 0));
        assert_eq!(whole, split);
    }

    #[test]
    fn rejects_truncated_and_oversized_datagrams() {
        let (hdr, payload) = sample_packet();
        let mut buf = [0u8; MAX_DATAGRAM_LEN];
        let len = encode(&mut buf, &hdr, &payload);
        for cut in 0..HEADER_LEN {
            assert_eq!(decode(&buf[..cut]), Err(PacketError::TooShort), "len {cut}");
        }
        for cut in HEADER_LEN..len {
            assert_eq!(
                decode(&buf[..cut]),
                Err(PacketError::BadLength),
                "len {cut}"
            );
        }
        let mut long = buf.to_vec();
        long.extend_from_slice(&[0, 0, 0, 0]);
        assert_eq!(decode(&long), Err(PacketError::BadLength));
    }

    #[test]
    fn rejects_wrong_header_fields() {
        let (hdr, payload) = sample_packet();
        let mut buf = [0u8; MAX_DATAGRAM_LEN];
        encode(&mut buf, &hdr, &payload);
        let good = buf;

        buf[0] = b'X';
        assert_eq!(decode(&buf), Err(PacketError::BadMagic));
        buf[0] = b'L';

        buf[4] = 2;
        assert_eq!(decode(&buf), Err(PacketError::BadVersion(2)));
        buf[4] = 1;

        buf[5] = 1;
        assert_eq!(decode(&buf), Err(PacketError::BadFlags(1)));
        buf[5] = 0;

        // A length field that disagrees with the datagram is caught before the CRC.
        buf[6] = 0;
        assert_eq!(decode(&buf), Err(PacketError::BadLength));
        buf = good;
        buf[6] = 0xF1; // 964 bytes: too long
        assert_eq!(decode(&buf), Err(PacketError::BadLength));
        buf = good;
        buf[6] = 3; // not a whole frame
        assert_eq!(decode(&buf), Err(PacketError::BadLength));

        buf = good;
        buf[9] = 0x7B; // 44100 Hz
        assert_eq!(decode(&buf), Err(PacketError::BadFormat));
        buf = good;
        buf[10] = 6;
        assert_eq!(decode(&buf), Err(PacketError::BadFormat));
        buf = good;
        buf[11] = 3;
        assert_eq!(decode(&buf), Err(PacketError::BadFormat));

        // Everything structurally fine, but the checksum does not match.
        buf = good;
        buf[40] ^= 0xFF;
        assert_eq!(decode(&buf), Err(PacketError::BadCrc));
        buf = good;
        buf[27] ^= 0x01;
        assert_eq!(decode(&buf), Err(PacketError::BadCrc));
        buf = good;
        buf[30] ^= 0x80; // the CRC itself
        assert_eq!(decode(&buf), Err(PacketError::BadCrc));
    }

    #[test]
    fn empty_and_tiny_inputs_are_rejected() {
        assert_eq!(decode(&[]), Err(PacketError::TooShort));
        assert_eq!(decode(b"L"), Err(PacketError::TooShort));
        assert_eq!(decode(b"LANA"), Err(PacketError::TooShort));
        let zeros = [0u8; MAX_DATAGRAM_LEN];
        assert_eq!(decode(&zeros), Err(PacketError::BadMagic));
        let mut garbage = [0xFFu8; 2048];
        garbage[..4].copy_from_slice(&MAGIC);
        assert_eq!(decode(&garbage), Err(PacketError::BadVersion(0xFF)));
    }

    #[test]
    #[should_panic(expected = "whole number of frames")]
    fn encode_refuses_partial_frames() {
        let hdr = PacketHeader {
            stream_id: 1,
            seq: 1,
            frame_pos: 0,
            frames: 1,
        };
        let _ = encode(&mut [0u8; 64], &hdr, &[0, 0, 0]);
    }

    #[test]
    #[should_panic(expected = "whole number of frames")]
    fn encode_refuses_empty_payload() {
        let hdr = PacketHeader {
            stream_id: 1,
            seq: 1,
            frame_pos: 0,
            frames: 1,
        };
        let _ = encode(&mut [0u8; 64], &hdr, &[]);
    }

    #[test]
    #[should_panic(expected = "whole number of frames")]
    fn encode_refuses_oversized_payload() {
        let hdr = PacketHeader {
            stream_id: 1,
            seq: 1,
            frame_pos: 0,
            frames: 1,
        };
        let payload = vec![0u8; MAX_PAYLOAD_LEN + BYTES_PER_FRAME];
        let _ = encode(&mut [0u8; 2048], &hdr, &payload);
    }

    #[test]
    fn sequence_tracker_counts_in_order_and_gaps() {
        let mut t = SeqTracker::new();
        assert_eq!(t.missing(), 0);
        assert_eq!(t.observe(10), SeqEvent::First);
        assert_eq!(t.observe(11), SeqEvent::InOrder);
        assert_eq!(t.observe(12), SeqEvent::InOrder);
        assert_eq!(t.missing(), 0);
        assert_eq!(t.observe(15), SeqEvent::Advanced { missing: 2 });
        assert_eq!(t.missing(), 2);
        assert_eq!(t.observe(16), SeqEvent::InOrder);
        assert_eq!(t.missing(), 2);
        // The lost ones come back late.
        assert_eq!(t.observe(13), SeqEvent::Reordered);
        assert_eq!(t.observe(14), SeqEvent::Reordered);
        assert_eq!(t.missing(), 0);
        assert_eq!(t.observe(14), SeqEvent::Duplicate);
        assert_eq!(t.observe(16), SeqEvent::Duplicate);
        assert_eq!(t.missing(), 0);
    }

    #[test]
    fn sequence_tracker_handles_wraparound() {
        let mut t = SeqTracker::new();
        assert_eq!(t.observe(u32::MAX - 1), SeqEvent::First);
        assert_eq!(t.observe(u32::MAX), SeqEvent::InOrder);
        assert_eq!(t.observe(0), SeqEvent::InOrder);
        assert_eq!(t.observe(2), SeqEvent::Advanced { missing: 1 });
        assert_eq!(t.missing(), 1);
        assert_eq!(t.observe(1), SeqEvent::Reordered);
        assert_eq!(t.missing(), 0);
        assert_eq!(t.observe(u32::MAX), SeqEvent::Duplicate);
        assert_eq!(t.observe(3), SeqEvent::InOrder);
        assert_eq!(t.missing(), 0);
    }

    #[test]
    fn sequence_tracker_window_is_bounded() {
        let mut t = SeqTracker::new();
        t.observe(1000);
        // A jump of exactly 64 clears the window, except for the old highest.
        assert_eq!(t.observe(1064), SeqEvent::Advanced { missing: 63 });
        assert_eq!(t.observe(1000), SeqEvent::Duplicate);
        assert_eq!(t.observe(1005), SeqEvent::Reordered);
        assert_eq!(t.observe(1005), SeqEvent::Duplicate);
        // Push the window forward, then look further back than 64.
        t.observe(2000);
        assert_eq!(t.observe(1999), SeqEvent::Reordered);
        assert_eq!(t.observe(1005), SeqEvent::TooOld);
        // A jump larger than the window leaves nothing to reorder.
        assert_eq!(t.observe(5000), SeqEvent::Advanced { missing: 2999 });
        assert_eq!(t.observe(4999), SeqEvent::Reordered);
        assert_eq!(t.observe(4999), SeqEvent::Duplicate);
        t.reset();
        assert_eq!(t.missing(), 0);
        assert_eq!(t.observe(9), SeqEvent::First);
    }

    #[test]
    fn sequence_tracker_matches_a_reference_model() {
        // Tiny PRNG, so the test does not depend on a crate.
        let mut state = 0x1234_5678u32;
        let mut next = move || {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            state
        };
        let mut t = SeqTracker::new();
        let mut received: Vec<u32> = Vec::new();
        let mut base = 0u32;
        let mut highest = 0u32;
        let mut reordered = 0u64;
        let mut duplicates = 0u64;
        for _ in 0..20_000 {
            let seq = if received.is_empty() {
                base = next();
                base
            } else {
                let r = next() % 100;
                if r < 70 {
                    highest.wrapping_add(1)
                } else if r < 85 {
                    highest.wrapping_add(2 + next() % 5)
                } else {
                    // Up to 80 back, some beyond the window.
                    highest.wrapping_sub(1 + next() % 80)
                }
            };
            let is_new = !received.contains(&seq);
            let event = t.observe(seq);
            if seq as i64 - highest as i64 > 0 || received.is_empty() {
                highest = seq;
            }
            // The model counts a packet as received in exactly the cases the
            // tracker does. A packet too old for the window counts as lost in
            // both, whether or not it ever arrived.
            match event {
                SeqEvent::First => {
                    assert!(is_new);
                    received.push(seq);
                }
                SeqEvent::Reordered => {
                    assert!(is_new);
                    received.push(seq);
                    reordered += 1;
                }
                SeqEvent::Duplicate => {
                    assert!(!is_new);
                    duplicates += 1;
                }
                SeqEvent::TooOld => {}
                SeqEvent::InOrder | SeqEvent::Advanced { .. } => {
                    assert!(is_new);
                    received.push(seq);
                }
            }
        }
        let expected = highest.wrapping_sub(base) as u64 + 1;
        assert_eq!(
            t.missing(),
            expected - received.len() as u64,
            "tracker must agree with a set based model"
        );
        assert!(
            reordered > 100 && duplicates > 100,
            "the test must exercise both paths"
        );
    }
}
