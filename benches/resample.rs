//! Repeatable microbenchmarks for the receiver's hot paths.
//!
//! Run with:
//!
//!   cargo bench --bench resample
//!
//! No external benchmark crate is used: the output is a small table of real
//! measurements, not a statistical estimate. Each case runs long enough that
//! timer noise is a fraction of a percent.

use std::sync::Arc;
use std::time::Instant;

use lanaudio::audio::resample::{Resampler, SincTable};
use lanaudio::output::{self, Output};

const BLOCK: usize = 4_800;
const SECONDS: usize = 20;

fn input_frames() -> Vec<f32> {
    // A signal with content across the band, so the compiler cannot turn the
    // filter into a constant.
    let mut input = Vec::with_capacity(2 * 48_000);
    for n in 0..48_000 {
        let t = n as f64 / 48_000.0;
        let value = (0.4 * (std::f64::consts::TAU * 997.0 * t).sin()
            + 0.1 * (std::f64::consts::TAU * 9_700.0 * t).sin()) as f32;
        input.push(value);
        input.push(-value);
    }
    input
}

fn bench_resampler(step: f64) -> (f64, f64, f64) {
    let table = Arc::new(SincTable::for_step(step));
    let mut resampler = Resampler::with_capacity(table, step, BLOCK);
    let input = input_frames();
    let max_out = (BLOCK as f64 / step).ceil() as usize + 16;

    // Warm up, so the first run does not pay for page faults or branch
    // prediction settling.
    for _ in 0..3 {
        for chunk in input.chunks(BLOCK * 2) {
            resampler.feed(chunk, max_out, &mut |l, r| {
                std::hint::black_box(l + r);
            });
        }
    }

    let mut produced = 0u64;
    let start = Instant::now();
    for _ in 0..SECONDS {
        for chunk in input.chunks(BLOCK * 2) {
            produced += resampler.feed(chunk, max_out, &mut |l, r| {
                std::hint::black_box(l + r);
            }) as u64;
        }
    }
    let elapsed = start.elapsed().as_secs_f64();
    let output_frames = produced as f64;
    let ns_per_output = elapsed * 1e9 / output_frames;
    let frames_per_second = output_frames / elapsed;
    let realtime = frames_per_second / (48_000.0 / step);
    (ns_per_output, frames_per_second, realtime)
}

fn bench_encode() -> f64 {
    let audio = vec![0.25f32; 2 * 480];
    let mut scratch = vec![0u8; 480 * 2 * 4];
    let start = Instant::now();
    let mut bytes = 0usize;
    for _ in 0..200_000 {
        bytes += output::encode(&audio, 480, 2, Output::Float, &mut scratch);
    }
    let elapsed = start.elapsed().as_secs_f64();
    std::hint::black_box(bytes);
    elapsed * 1e9 / 200_000.0
}

fn main() {
    println!("LanAudio V0.2 hot-path microbenchmark");
    println!("CPU: build this with --release (cargo bench does that)");
    println!();
    println!(
        "{:<12} {:>14} {:>16} {:>12}",
        "case", "ns/output", "output frames/s", "x realtime"
    );
    for (name, step) in [
        ("48k  +0.2 ppm", 1.0 + 0.2e-6),
        ("48k  -0.2 ppm", 1.0 - 0.2e-6),
        ("44.1k -> 48k", 44_100.0 / 48_000.0),
        ("96k  -> 48k", 96_000.0 / 48_000.0),
        ("48k  -> 96k", 48_000.0 / 96_000.0),
    ] {
        let (ns, frames, realtime) = bench_resampler(step);
        println!("{name:<12} {ns:>14.1} {frames:>16.0} {realtime:>11.1}x");
    }
    println!();
    println!(
        "output::encode float32 stereo 480 frames: {:.1} ns/block",
        bench_encode()
    );
}
