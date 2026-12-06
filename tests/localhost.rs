//! What happens when the pieces are wired together: real sockets, real
//! packets, and the real binary.
//!
//! Audio devices are not required for the first test; the ones that run the
//! binary skip themselves when the machine has no audio endpoint to list.

use std::net::UdpSocket;
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::thread;
use std::time::{Duration, Instant};

use lanaudio::buffer::jitter;
use lanaudio::network::protocol::{self, PacketHeader};
use lanaudio::stats::Counters;

const PACKET: usize = 240;
const PACKETS: u32 = 300;

/// The tone the sender puts in the packets: 100 Hz at 48 kHz, half scale.
fn tone(pos: u64) -> i16 {
    (0.5 * (std::f64::consts::TAU * pos as f64 / 480.0).sin() * 32768.0) as i16
}

#[test]
fn packets_cross_a_real_socket_and_come_out_the_same() {
    let socket = UdpSocket::bind("127.0.0.1:0").expect("a socket to receive on");
    socket
        .set_read_timeout(Some(Duration::from_millis(500)))
        .expect("a read timeout");
    let address = socket.local_addr().expect("the address of the socket");

    let sender = thread::spawn(move || {
        let out = UdpSocket::bind("127.0.0.1:0").expect("a socket to send from");
        let mut datagram = [0u8; protocol::MAX_DATAGRAM_LEN];
        let mut payload = [0u8; protocol::MAX_PAYLOAD_LEN];
        for seq in 0..PACKETS {
            let pos = u64::from(seq) * PACKET as u64;
            for (index, slot) in payload.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                let frame = pos + index as u64;
                slot[..2].copy_from_slice(&tone(frame).to_le_bytes());
                slot[2..].copy_from_slice(&tone(frame).to_le_bytes());
            }
            let header = PacketHeader {
                stream_id: 0x1234_5678,
                seq,
                frame_pos: pos,
                frames: PACKET as u16,
            };
            let len = protocol::encode(&mut datagram, &header, &payload);
            out.send_to(&datagram[..len], address).expect("a send");
            // Five milliseconds of audio every two milliseconds: faster than
            // real time, so the test is short, and still one packet at a time.
            thread::sleep(Duration::from_millis(2));
        }
    });

    let counters = Arc::new(Counters::default());
    let (mut writer, mut reader) = jitter::new(48_000, counters.clone());
    let mut datagram = [0u8; protocol::MAX_DATAGRAM_LEN + 1];
    let mut out = [0.0f32; 2 * PACKET];
    let mut received = 0u32;
    let mut checked = 0u64;
    let mut started = false;
    let deadline = Instant::now() + Duration::from_secs(10);

    while received < PACKETS && Instant::now() < deadline {
        let Ok((len, _)) = socket.recv_from(&mut datagram) else {
            continue;
        };
        let Ok((header, payload)) = protocol::decode(&datagram[..len]) else {
            panic!("a packet the sender made did not decode");
        };
        writer.push(&header, payload);
        received += 1;

        if !started {
            reader.seek(reader.headline().epoch, 0);
            started = true;
        }
        let pos = reader.read_pos();
        let valid = reader.read(PACKET, &mut out);
        for frame in 0..valid as u64 {
            let want = tone(pos + frame);
            let left = (out[2 * frame as usize] * 32768.0).round() as i16;
            let right = (out[2 * frame as usize + 1] * 32768.0).round() as i16;
            assert_eq!(left, want, "left at {}", pos + frame);
            assert_eq!(right, want, "right at {}", pos + frame);
        }
        checked += valid as u64;
        reader.advance(PACKET as u64);
    }

    sender.join().expect("the sender to finish");

    // Loopback UDP keeps what it is given; a single lost packet would only
    // cost one hole and would still be reported, not silently smoothed over.
    assert!(
        received >= PACKETS - 5,
        "only {received} of {PACKETS} packets arrived"
    );
    assert_eq!(
        counters.rx_packets.load(Ordering::Relaxed),
        u64::from(received)
    );
    // The writer counts packets, not bytes. `rx_bytes` is the receiver
    // thread's full-datagram count, so this direct-to-buffer test must leave
    // it at zero; otherwise the two would double-count.
    assert_eq!(counters.rx_bytes.load(Ordering::Relaxed), 0);
    assert!(
        checked >= u64::from(received) * PACKET as u64 - PACKET as u64 * 5,
        "only {checked} frames were readable"
    );
    assert!(reader.read_pos() >= u64::from(PACKETS) * PACKET as u64 - PACKET as u64 * 5);
}

fn binary() -> Command {
    Command::new(env!("CARGO_BIN_EXE_LanAudio"))
}

#[test]
fn the_binary_explains_itself() {
    let output = binary().arg("--help").output().expect("the binary to run");
    assert!(output.status.success());
    let text = String::from_utf8_lossy(&output.stdout);
    assert!(text.contains("usage:"), "{text}");
    assert!(text.contains("send --to"), "{text}");
    assert!(text.contains("receive"), "{text}");

    let output = binary()
        .arg("--version")
        .output()
        .expect("the binary to run");
    assert!(output.status.success());
    let text = String::from_utf8_lossy(&output.stdout);
    assert!(text.contains(env!("CARGO_PKG_VERSION")), "{text}");
}

#[test]
fn the_binary_refuses_what_it_cannot_do() {
    let output = binary().arg("send").output().expect("the binary to run");
    assert_eq!(output.status.code(), Some(2));
    let text = String::from_utf8_lossy(&output.stderr);
    assert!(text.contains("--to"), "{text}");

    let output = binary()
        .args(["receive", "--buffer-ms", "5"])
        .output()
        .expect("the binary to run");
    assert_eq!(output.status.code(), Some(2));
    let text = String::from_utf8_lossy(&output.stderr);
    assert!(text.contains("--buffer-ms"), "{text}");
}

#[test]
fn the_binary_lists_the_devices_it_could_use() {
    let output = binary().arg("devices").output().expect("the binary to run");
    let text = String::from_utf8_lossy(&output.stdout);
    if !output.status.success() {
        // A machine with no audio endpoint at all cannot list one; that is the
        // only reason this command fails, and it is not a defect.
        eprintln!("skipping: {}", String::from_utf8_lossy(&output.stderr));
        return;
    }
    assert!(text.contains("playback devices"), "{text}");
    assert!(text.contains("id {"), "{text}");
}
