//! Micro-benchmarks for the two structures on the hot path.
//!
//! Run with: `cargo bench -p torrus`
//! The harness is intentionally dependency-free so the benchmark builds on the
//! same toolchain as the server.

use std::time::Instant;

use bytes::Bytes;
use torrus::output::OutputRing;
use torrus::upload::RangeTracker;

fn main() {
    let iterations = 2_000_000u64;

    let mut ring = OutputRing::new(10 * 1024);
    let chunk = Bytes::from_static(b"0123456789abcdef0123456789abcdef");
    let start = Instant::now();
    for _ in 0..iterations {
        ring.append(chunk.clone());
    }
    let elapsed = start.elapsed();
    println!(
        "OutputRing::append  {iterations} ops in {elapsed:?} ({:.1} ns/op)",
        elapsed.as_nanos() as f64 / iterations as f64
    );

    let mut ranges = RangeTracker::default();
    let start = Instant::now();
    for index in 0..100_000u64 {
        ranges.add(
            (index * 4096) % 1_000_000,
            (index * 4096) % 1_000_000 + 2048,
        );
    }
    let elapsed = start.elapsed();
    println!(
        "RangeTracker::add   100000 ops in {elapsed:?} ({:.1} ns/op, {} spans)",
        elapsed.as_nanos() as f64 / 100_000.0,
        ranges.to_json().len()
    );
}
