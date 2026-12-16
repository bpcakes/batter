use super::*;

#[test]
#[ignore = "release microbenchmark"]
fn benchmark_encoding() {
    use std::{hint::black_box, time::Instant};

    fn measure(label: &str, count: u32, mut encode: impl FnMut() -> Vec<u8>) {
        let mut samples = Vec::new();
        for _ in 0..15 {
            let start = Instant::now();
            for _ in 0..count {
                black_box(encode());
            }
            samples.push(start.elapsed().as_secs_f64() * 1e9 / f64::from(count));
        }
        samples.sort_unstable_by(f64::total_cmp);
        println!("{label}: {:.2} ns per encoding (median of 15)", samples[7]);
    }

    let header = envelope();
    measure("header", 100_000, || black_box(&header).encode());
    for (size, count) in [(16, 100_000), (1024, 50_000), (65_536, 1000)] {
        let sealed = SealedPayload::from_parts(header.clone(), vec![0x44; size]).unwrap();
        measure(&format!("{size}-byte body"), count, || {
            black_box(&sealed).encode()
        });
    }
}
