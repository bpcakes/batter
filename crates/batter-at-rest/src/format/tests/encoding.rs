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

#[test]
fn nested_lengths_and_bytes_match_v1_for_every_key_id_size() {
    for size in 1..=128u8 {
        let id = "k".repeat(usize::from(size));
        let wrapper = WrappedKey::new(KeyId::new(&id).unwrap(), [0x22; 12], [0x33; 48]);
        let mut expected = vec![size];
        expected.extend_from_slice(id.as_bytes());
        expected.push(12);
        expected.extend_from_slice(&[0x22; 12]);
        expected.extend_from_slice(&[0, 48]);
        expected.extend_from_slice(&[0x33; 48]);
        assert_eq!(wrapper.encode(), expected);

        let header = Envelope::from_parts(descriptor(), wrapper);
        let mut frame = b"ATRE\x00\x0e\x01\x0c".to_vec();
        frame.extend_from_slice(&[0x11; 12]);
        frame.extend_from_slice(&[0, 64 + size]);
        frame.extend_from_slice(&expected);
        assert_eq!(header.encode(), frame);

        let sealed = SealedPayload::from_parts(header, vec![0x44; 257]).unwrap();
        let mut composite = b"ATRS".to_vec();
        composite.extend_from_slice(&[0, 86 + size]);
        composite.extend_from_slice(&frame);
        composite.extend_from_slice(&[0, 0, 1, 1]);
        composite.extend_from_slice(&[0x44; 257]);
        assert_eq!(sealed.encode(), composite);
    }
}
