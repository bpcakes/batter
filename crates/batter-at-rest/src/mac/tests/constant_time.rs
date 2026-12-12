use super::*;

#[test]
fn constant_time_eq_compares_equal_mismatched_and_empty_slices() {
    assert!(constant_time_eq(b"", b""));

    for len in [1_usize, 7, 8, 15, 31, MAC_BYTES, 33, 64] {
        let base: Vec<u8> = (0..len)
            .map(|index| u8::try_from((index * 37 + 11) % 256).expect("byte value"))
            .collect();
        let copy = base.clone();
        assert!(constant_time_eq(&base, &copy));

        let mut first_diff = base.clone();
        first_diff[0] ^= 0x01;
        assert!(!constant_time_eq(&base, &first_diff));

        let mut first_msb_diff = base.clone();
        first_msb_diff[0] ^= 0x80;
        assert!(!constant_time_eq(&base, &first_msb_diff));

        let mut last_diff = base.clone();
        last_diff[len - 1] ^= 0x01;
        assert!(!constant_time_eq(&base, &last_diff));

        let mut middle_diff = base.clone();
        middle_diff[len / 2] ^= 0x40;
        assert!(!constant_time_eq(&base, &middle_diff));
    }
}

#[test]
fn constant_time_eq_rejects_different_lengths_even_with_matching_prefix() {
    let digest = [0x5c_u8; MAC_BYTES];

    assert!(!constant_time_eq(&digest, b""));
    assert!(!constant_time_eq(b"", &digest));
    assert!(!constant_time_eq(&digest, &digest[..1]));
    assert!(!constant_time_eq(&digest[..1], &digest));
    assert!(!constant_time_eq(&digest, &digest[..MAC_BYTES - 1]));
    assert!(!constant_time_eq(&digest[..MAC_BYTES - 1], &digest));

    let mut extended = digest.to_vec();
    extended.push(0x5c);
    assert!(!constant_time_eq(&digest, &extended));
    assert!(!constant_time_eq(&extended, &digest));
}
