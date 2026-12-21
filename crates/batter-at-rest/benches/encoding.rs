//! Release microbenchmark for v1 and v2 envelope header and composite payload encoding.
#![allow(clippy::unwrap_used, reason = "setup panics before measuring")]
#![allow(
    clippy::missing_assert_message,
    reason = "setup panics before measuring"
)]

use batter_at_rest::{Context, Envelope, FormatPolicy, KeyId, Keyring, SealedPayload, SecretKey};
use std::{hint::black_box, time::Instant};

const SAMPLES: usize = 15;

fn sample_header(policy: FormatPolicy) -> Envelope {
    let key_id = KeyId::new("primary-2026").unwrap();
    let keyring = Keyring::new(
        key_id.clone(),
        [(key_id, SecretKey::from_bytes([7_u8; 32]))],
        policy,
    )
    .unwrap();
    let context = Context::for_row(
        "bench",
        "envelope-encoding",
        b"owner-1",
        b"record-1",
        "record-v1",
    )
    .unwrap();
    keyring.seal(&context, b"seed").unwrap().envelope().clone()
}

fn measure(label: &str, count: u32, mut encode: impl FnMut() -> Vec<u8>) {
    for _ in 0..count / 10 {
        black_box(encode());
    }
    let mut samples = Vec::with_capacity(SAMPLES);
    for _ in 0..SAMPLES {
        let start = Instant::now();
        for _ in 0..count {
            black_box(encode());
        }
        samples.push(start.elapsed().as_secs_f64() * 1e9 / f64::from(count));
    }
    samples.sort_unstable_by(f64::total_cmp);
    println!(
        "{label}: {:.2} ns per encoding (median of {SAMPLES})",
        samples[SAMPLES / 2]
    );
}

fn main() {
    let bench = std::env::args().any(|argument| argument == "--bench");
    let headers = [
        ("v1", sample_header(FormatPolicy::MigrateReadV2SealV1)),
        ("v2", sample_header(FormatPolicy::V2Only)),
    ];
    let cases = [(16, 100_000_u32), (1024, 50_000), (65_536, 1000)];
    if !bench {
        for (_, header) in &headers {
            let header_bytes = header.encode();
            assert_eq!(header_bytes.capacity(), header_bytes.len());
            assert_eq!(Envelope::decode(&header_bytes).unwrap(), *header);
            for (size, _) in cases {
                let sealed = SealedPayload::from_parts(header.clone(), vec![0x44; size]).unwrap();
                let encoded = sealed.encode();
                assert_eq!(encoded.capacity(), encoded.len());
                assert_eq!(SealedPayload::decode(&encoded).unwrap(), sealed);
            }
        }
        return;
    }

    for (version, header) in &headers {
        measure(&format!("{version} header"), 100_000, || {
            black_box(header).encode()
        });
        for (size, count) in cases {
            let sealed = SealedPayload::from_parts(header.clone(), vec![0x44; size]).unwrap();
            measure(&format!("{version} {size}-byte body"), count, || {
                black_box(&sealed).encode()
            });
        }
    }
}
