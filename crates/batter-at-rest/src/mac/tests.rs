use std::sync::Arc;

use super::*;

const FIXTURE: &str = include_str!("../../tests/fixtures/envelope-v1.txt");

fn decode_hex<const N: usize>(value: &str) -> [u8; N] {
    assert_eq!(value.len(), N * 2);
    let mut output = [0_u8; N];
    for (index, byte) in output.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&value[index * 2..index * 2 + 2], 16).expect("valid hex");
    }
    output
}

fn fixture_bytes(name: &str) -> Vec<u8> {
    let hex = FIXTURE
        .lines()
        .filter_map(|line| line.split_once('='))
        .find_map(|(key, value)| (key == name).then_some(value))
        .expect("fixture field is present");
    assert_eq!(hex.len() % 2, 0);
    hex.as_bytes()
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| {
            let digits = std::str::from_utf8(pair).expect("fixture hex digits are ASCII");
            u8::from_str_radix(digits, 16).expect("valid fixture hex byte")
        })
        .collect()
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
fn full_32_byte_key_matches_independent_node_hmac_sha256_fixture() {
    let key_bytes = fixture_bytes("mac_key");
    let message = fixture_bytes("mac_message");
    let expected_tag: [u8; MAC_BYTES] = fixture_bytes("mac_tag")
        .try_into()
        .expect("fixture MAC tag is 32 bytes");
    let key_array: [u8; MAC_BYTES] = key_bytes
        .clone()
        .try_into()
        .expect("fixture MAC key is 32 bytes");
    assert_ne!(
        key_array[MAC_BYTES - 1],
        0,
        "independent 32-byte key fixture must have a non-zero tail byte"
    );

    let from_array = MacKey::from_bytes(key_array);
    let from_slice = MacKey::try_from_slice(&key_bytes).expect("32-byte MAC key slice must import");
    let split = message.len() / 2;
    let segments = [&message[..split], &message[split..]];

    for key in [&from_array, &from_slice] {
        assert_eq!(key.sign(&message), expected_tag);
        assert_eq!(key.sign_segments(segments), expected_tag);
        key.verify(&message, &expected_tag)
            .expect("independent 32-byte HMAC-SHA256 tag must verify");
        key.verify_segments(segments, &expected_tag)
            .expect("independent 32-byte segmented HMAC-SHA256 tag must verify");
    }
}

#[test]
fn verify_and_verify_segments_reject_wrong_keys_bit_flips_and_bad_tag_lengths() {
    let key_array: [u8; MAC_BYTES] = fixture_bytes("mac_key")
        .try_into()
        .expect("fixture MAC key is 32 bytes");
    let key = MacKey::from_bytes(key_array);
    let message = fixture_bytes("mac_message");
    let split = message.len() / 2;
    let segments = [&message[..split], &message[split..]];
    let tag = key.sign(&message);

    for changed_index in [0, MAC_BYTES / 2, MAC_BYTES - 1] {
        let mut wrong_key_bytes = key_array;
        wrong_key_bytes[changed_index] ^= 0x01;
        let wrong_key = MacKey::from_bytes(wrong_key_bytes);
        assert_eq!(
            wrong_key.verify(&message, &tag),
            Err(Error::AuthenticationFailed)
        );
        assert_eq!(
            wrong_key.verify_segments(segments, &tag),
            Err(Error::AuthenticationFailed)
        );
    }

    for byte_index in 0..MAC_BYTES {
        for mask in [0x01_u8, 0x80_u8] {
            let mut flipped = tag;
            flipped[byte_index] ^= mask;
            assert_eq!(
                key.verify(&message, &flipped),
                Err(Error::AuthenticationFailed)
            );
            assert_eq!(
                key.verify_segments(segments, &flipped),
                Err(Error::AuthenticationFailed)
            );
        }
    }

    let mut oversized_zero = tag.to_vec();
    oversized_zero.push(0x00);
    let mut oversized_ff = tag.to_vec();
    oversized_ff.push(0xff);
    for malformed_tag in [
        b"".as_slice(),
        &tag[..MAC_BYTES - 1],
        &oversized_zero,
        &oversized_ff,
    ] {
        assert_eq!(
            key.verify(&message, malformed_tag),
            Err(Error::AuthenticationFailed)
        );
        assert_eq!(
            key.verify_segments(segments, malformed_tag),
            Err(Error::AuthenticationFailed)
        );
    }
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
    let expected_key = MacKey::from_bytes(expected);
    let tag = key.sign(b"rfc-5869-case-1-message");
    assert_eq!(tag, expected_key.sign(b"rfc-5869-case-1-message"));
    key.verify(b"rfc-5869-case-1-message", &tag)
        .expect("derived RFC 5869 key must verify its own tag");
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
    let tag = without_salt.sign(b"rfc-5869-case-3-message");
    empty_salt
        .verify(b"rfc-5869-case-3-message", &tag)
        .expect("None and empty-slice HKDF salts must sign identically");
}

#[test]
fn derived_hkdf_keys_match_independent_node_hmac_fixture() {
    let ikm = fixture_bytes("mac_hkdf_ikm");
    let salt = fixture_bytes("mac_hkdf_salt");
    let info = fixture_bytes("mac_hkdf_info");
    let message = fixture_bytes("mac_message");
    let expected_salted_tag: [u8; MAC_BYTES] = fixture_bytes("mac_hkdf_tag")
        .try_into()
        .expect("fixture salted derived tag is 32 bytes");
    let expected_unsalted_tag: [u8; MAC_BYTES] = fixture_bytes("mac_hkdf_unsalted_tag")
        .try_into()
        .expect("fixture unsalted derived tag is 32 bytes");

    let salted =
        MacKey::derive_hkdf(&ikm, Some(&salt), &info).expect("salted HKDF fixture key must derive");
    let unsalted_none =
        MacKey::derive_hkdf(&ikm, None, b"").expect("unsalted HKDF fixture key must derive");
    let unsalted_empty =
        MacKey::derive_hkdf(&ikm, Some(b""), b"").expect("empty-salt HKDF fixture key must derive");

    let split = message.len() / 2;
    let segments = [&message[..split], &message[split..]];

    assert_eq!(salted.sign(&message), expected_salted_tag);
    salted
        .verify(&message, &expected_salted_tag)
        .expect("salted derived key must verify independent tag");
    salted
        .verify_segments(segments, &expected_salted_tag)
        .expect("salted derived key must verify segmented independent tag");

    for unsalted in [&unsalted_none, &unsalted_empty] {
        assert_eq!(unsalted.sign(&message), expected_unsalted_tag);
        unsalted
            .verify(&message, &expected_unsalted_tag)
            .expect("unsalted derived key must verify independent tag");
        unsalted
            .verify_segments(segments, &expected_unsalted_tag)
            .expect("unsalted derived key must verify segmented independent tag");
        assert_eq!(
            unsalted.verify(&message, &expected_salted_tag),
            Err(Error::AuthenticationFailed)
        );
    }
    assert_eq!(
        salted.verify(&message, &expected_unsalted_tag),
        Err(Error::AuthenticationFailed)
    );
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

    let key_bytes = [0xa5_u8; MAC_BYTES];
    let key = MacKey::from_bytes(key_bytes);
    let imported = MacKey::try_from_slice(&key_bytes).expect("32-byte slice must import");
    assert_eq!(imported.sign(b"check"), key.sign(b"check"));
    let clone = key.clone();
    assert!(Arc::ptr_eq(&key.bytes, &clone.bytes));
    assert_eq!(format!("{key:?}"), "MacKey(<redacted>)");
    assert_eq!(format!("{imported:?}"), "MacKey(<redacted>)");
    assert!(!format!("{key:?}").contains("165"));
    assert!(!format!("{imported:?}").contains("165"));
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
