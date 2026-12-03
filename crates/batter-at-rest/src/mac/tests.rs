use std::sync::Arc;

use super::*;

fn decode_hex<const N: usize>(value: &str) -> [u8; N] {
    assert_eq!(value.len(), N * 2);
    let mut output = [0_u8; N];
    for (index, byte) in output.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&value[index * 2..index * 2 + 2], 16).expect("valid hex");
    }
    output
}

#[test]
fn imported_key_matches_known_hmac_sha256_answer() {
    // The classic HMAC-SHA256 "key"/quick-brown-fox vector. HMAC pads keys
    // shorter than its 64-byte block with zeroes, so the required 32-byte
    // final key below has the same effective key block as the published key.
    let mut bytes = [0_u8; MAC_BYTES];
    bytes[..3].copy_from_slice(b"key");
    let key = MacKey::from_bytes(bytes);
    let expected =
        decode_hex::<MAC_BYTES>("f7bc83f430538424b13298e6aa6fb143ef4d59a14946175997479dbc2d1a3cd8");

    assert_eq!(
        key.sign(b"The quick brown fox jumps over the lazy dog"),
        expected
    );
    key.verify(b"The quick brown fox jumps over the lazy dog", &expected)
        .expect("published tag must verify");
}

#[test]
fn explicit_hkdf_matches_rfc_5869_case_one_prefix() {
    let input_key_material = [0x0b_u8; 22];
    let salt = decode_hex::<13>("000102030405060708090a0b0c");
    let info = decode_hex::<10>("f0f1f2f3f4f5f6f7f8f9");
    let expected =
        decode_hex::<MAC_BYTES>("3cb25f25faacd57a90434f64d0362f2a2d2d0a90cf1a5a4c5db02d56ecc4c5bf");

    let key = MacKey::derive_hkdf(&input_key_material, Some(&salt), &info)
        .expect("non-empty RFC 5869 IKM must derive");

    // The RFC vector publishes 42 output bytes. MacKey deliberately owns the
    // first 32 bytes because HMAC-SHA256 keys in this crate are fixed-size.
    assert_eq!(key.bytes.as_ref().as_ref(), &expected);
}

#[test]
fn explicit_hkdf_matches_rfc_5869_case_three_without_salt_or_info() {
    let input_key_material = [0x0b_u8; 22];
    let expected =
        decode_hex::<MAC_BYTES>("8da4e775a563c18f715f802a063c5a31b8a11f5c5ee1879ec3454e5f3c738d2d");

    let without_salt = MacKey::derive_hkdf(&input_key_material, None, b"")
        .expect("non-empty IKM with absent salt and empty info must derive");
    let empty_salt = MacKey::derive_hkdf(&input_key_material, Some(b""), b"")
        .expect("non-empty IKM with empty salt and empty info must derive");

    assert_eq!(without_salt.bytes.as_ref().as_ref(), &expected);
    assert_eq!(empty_salt.bytes.as_ref().as_ref(), &expected);
}

#[test]
fn derive_hkdf_rejects_empty_input_key_material() {
    assert_eq!(
        MacKey::derive_hkdf(b"", None, b"").err(),
        Some(Error::InvalidMacKey)
    );
    assert_eq!(
        MacKey::derive_hkdf(b"", Some(b""), b"").err(),
        Some(Error::InvalidMacKey)
    );
    assert_eq!(
        MacKey::derive_hkdf(b"", Some(b"salt"), b"info").err(),
        Some(Error::InvalidMacKey)
    );
    let rendered = format!("{} {:?}", Error::InvalidMacKey, Error::InvalidMacKey);
    assert_eq!(
        rendered,
        "invalid MAC key or derivation input InvalidMacKey"
    );
}

#[test]
fn length_prefixed_segments_prevent_boundary_collisions() {
    let key = MacKey::from_bytes([9_u8; MAC_BYTES]);
    let unframed_tag = key.sign_segments([b"purpose".as_slice(), b"message".as_slice()]);
    assert_eq!(
        unframed_tag,
        key.sign_segments([b"pur".as_slice(), b"posemessage".as_slice()])
    );

    let purpose = b"purpose";
    let message = b"message";
    let purpose_len = u32::try_from(purpose.len())
        .expect("purpose length fits u32")
        .to_be_bytes();
    let message_len = u32::try_from(message.len())
        .expect("message length fits u32")
        .to_be_bytes();
    let framed = [
        purpose_len.as_slice(),
        purpose.as_slice(),
        message_len.as_slice(),
        message.as_slice(),
    ];
    let framed_tag = key.sign_segments(framed);
    key.verify_segments(framed, &framed_tag)
        .expect("exact length-prefixed segments must verify");
    assert_eq!(
        key.verify_segments(
            [
                3_u32.to_be_bytes().as_slice(),
                b"pur",
                11_u32.to_be_bytes().as_slice(),
                b"posemessage",
            ],
            &framed_tag,
        ),
        Err(Error::AuthenticationFailed)
    );
}

#[test]
fn segments_are_exact_concatenation_and_verification_rejects_changes() {
    let key = MacKey::from_bytes([7_u8; MAC_BYTES]);
    let tag = key.sign_segments([b"alpha".as_slice(), b"beta".as_slice()]);

    assert_eq!(tag, key.sign(b"alphabeta"));
    key.verify_segments([b"alpha".as_slice(), b"beta".as_slice()], &tag)
        .expect("exact segments must verify");
    assert_eq!(
        key.verify_segments([b"alpha".as_slice(), b"betA".as_slice()], &tag),
        Err(Error::AuthenticationFailed)
    );
    assert_eq!(
        key.verify(b"alphabeta", &tag[..MAC_BYTES - 1]),
        Err(Error::AuthenticationFailed)
    );
}

#[test]
fn import_rejects_wrong_lengths_and_clone_shares_redacted_secret() {
    assert!(matches!(
        MacKey::try_from_slice(b""),
        Err(Error::InvalidMacKey)
    ));
    assert!(matches!(
        MacKey::try_from_slice(&[1_u8; MAC_BYTES - 1]),
        Err(Error::InvalidMacKey)
    ));
    assert!(matches!(
        MacKey::try_from_slice(&[1_u8; MAC_BYTES + 1]),
        Err(Error::InvalidMacKey)
    ));

    let key = MacKey::from_bytes([0xa5_u8; MAC_BYTES]);
    let clone = key.clone();
    assert!(Arc::ptr_eq(&key.bytes, &clone.bytes));
    assert_eq!(format!("{key:?}"), "MacKey(<redacted>)");
    assert!(!format!("{key:?}").contains("165"));
}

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
