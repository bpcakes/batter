use std::sync::Arc;

use super::*;

mod constant_time;
mod hkdf;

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
    let segments = [b"".as_slice(), &message[..split], b"", &message[split..]];
    let mut tampered_tail = message[split..].to_vec();
    tampered_tail[0] ^= 0x01;

    for key in [&from_array, &from_slice] {
        assert_eq!(key.sign(&message), expected_tag);
        assert_eq!(key.sign_segments(segments), expected_tag);
        key.verify(&message, &expected_tag)
            .expect("independent 32-byte HMAC-SHA256 tag must verify");
        key.verify_segments(segments, &expected_tag)
            .expect("independent 32-byte segmented HMAC-SHA256 tag must verify");
        assert_eq!(
            key.verify_segments(
                [b"".as_slice(), &message[..split], b"", &tampered_tail],
                &expected_tag,
            ),
            Err(Error::AuthenticationFailed)
        );
    }
}

#[test]
fn empty_stream_and_zero_tail_tag_verify_and_reject_truncation() {
    let key = MacKey::try_from_slice(&fixture_bytes("mac_key")).expect("fixture key imports");
    let empty_tag: [u8; MAC_BYTES] = fixture_bytes("mac_empty_tag")
        .try_into()
        .expect("fixture empty-message MAC tag is 32 bytes");
    let zero_tail_message = fixture_bytes("mac_zero_tail_message");
    let zero_tail_tag: [u8; MAC_BYTES] = fixture_bytes("mac_zero_tail_tag")
        .try_into()
        .expect("fixture zero-tail MAC tag is 32 bytes");
    assert_eq!(
        zero_tail_tag[MAC_BYTES - 1],
        0,
        "zero-tail fixture tag must end in 0x00"
    );

    assert_eq!(key.sign(b""), empty_tag);
    assert_eq!(key.sign_segments(std::iter::empty::<&[u8]>()), empty_tag);
    assert_eq!(key.sign_segments([b"".as_slice(), b""]), empty_tag);
    key.verify(b"", &empty_tag)
        .expect("empty message must verify against independent tag");
    key.verify_segments(std::iter::empty::<&[u8]>(), &empty_tag)
        .expect("zero-segment stream must verify against independent tag");
    key.verify_segments([b"".as_slice(), b""], &empty_tag)
        .expect("all-empty segments must verify against independent tag");
    let mut mutated_empty_tag = empty_tag;
    mutated_empty_tag[0] ^= 0x01;
    assert_eq!(
        key.verify(b"", &mutated_empty_tag),
        Err(Error::AuthenticationFailed)
    );
    assert_eq!(
        key.verify_segments(std::iter::empty::<&[u8]>(), &mutated_empty_tag),
        Err(Error::AuthenticationFailed)
    );

    assert_eq!(key.sign(&zero_tail_message), zero_tail_tag);
    key.verify(&zero_tail_message, &zero_tail_tag)
        .expect("zero-tail tag must verify");
    key.verify_segments([zero_tail_message.as_slice()], &zero_tail_tag)
        .expect("segmented zero-tail tag must verify");
    assert_eq!(
        key.verify(&zero_tail_message, &zero_tail_tag[..MAC_BYTES - 1]),
        Err(Error::AuthenticationFailed)
    );
    assert_eq!(
        key.verify_segments(
            [zero_tail_message.as_slice()],
            &zero_tail_tag[..MAC_BYTES - 1],
        ),
        Err(Error::AuthenticationFailed)
    );
}

#[test]
fn multi_block_mac_authenticates_segments_across_sha256_block_boundary() {
    let key = MacKey::try_from_slice(&fixture_bytes("mac_key")).expect("fixture key imports");
    let message = fixture_bytes("mac_multiblock_message");
    let expected_tag: [u8; MAC_BYTES] = fixture_bytes("mac_multiblock_tag")
        .try_into()
        .expect("fixture multi-block MAC tag is 32 bytes");
    assert!(
        message.len() > 72,
        "multi-block fixture message must exceed 72 bytes to leave a nonempty trailing segment"
    );

    let segments = [
        &message[..40],
        b"".as_slice(),
        &message[40..72],
        &message[72..],
    ];
    assert!(!segments[3].is_empty());
    assert_eq!(key.sign(&message), expected_tag);
    assert_eq!(key.sign_segments(segments), expected_tag);
    key.verify(&message, &expected_tag)
        .expect("multi-block message must verify against independent tag");
    key.verify_segments(segments, &expected_tag)
        .expect("multi-block segmented message must verify against independent tag");

    for index in [64, message.len() - 1] {
        let mut tampered = message.clone();
        tampered[index] ^= 0x01;
        assert_eq!(
            key.verify(&tampered, &expected_tag),
            Err(Error::AuthenticationFailed)
        );
        assert_eq!(
            key.verify_segments(
                [
                    &tampered[..40],
                    b"".as_slice(),
                    &tampered[40..72],
                    &tampered[72..],
                ],
                &expected_tag,
            ),
            Err(Error::AuthenticationFailed)
        );
    }
}

#[test]
fn binary_non_utf8_mac_message_matches_independent_node_fixture() {
    let key = MacKey::try_from_slice(&fixture_bytes("mac_key")).expect("fixture key imports");
    let message = fixture_bytes("mac_binary_message");
    let expected_tag: [u8; MAC_BYTES] = fixture_bytes("mac_binary_tag")
        .try_into()
        .expect("fixture binary MAC tag is 32 bytes");
    assert!(
        std::str::from_utf8(&message).is_err(),
        "binary MAC fixture message must contain invalid UTF-8 bytes"
    );

    let segments = [
        &message[..3],
        &message[3..message.len() - 3],
        &message[message.len() - 3..],
    ];
    assert_eq!(key.sign(&message), expected_tag);
    assert_eq!(key.sign_segments(segments), expected_tag);
    key.verify(&message, &expected_tag)
        .expect("binary MAC message must verify against independent tag");
    key.verify_segments(segments, &expected_tag)
        .expect("segmented binary MAC message must verify against independent tag");

    let mut tampered = message.clone();
    tampered[1] ^= 0x01;
    assert_eq!(
        key.verify(&tampered, &expected_tag),
        Err(Error::AuthenticationFailed)
    );
    assert_eq!(
        key.verify_segments(
            [
                &tampered[..3],
                &tampered[3..tampered.len() - 3],
                &tampered[tampered.len() - 3..],
            ],
            &expected_tag,
        ),
        Err(Error::AuthenticationFailed)
    );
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
        for bit in 0_u8..8 {
            let mut flipped = tag;
            flipped[byte_index] ^= 1_u8 << bit;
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
fn sha384_mac_key_matches_known_hmac_and_hkdf_answers() {
    // SHA-384 uses a 128-byte HMAC block, so zero-padding "key" to 48 bytes
    // yields the same effective key block as the unpadded "key".
    let mut bytes = [0_u8; MAC_SHA384_BYTES];
    bytes[..3].copy_from_slice(b"key");
    let key = MacKeySha384::from_bytes(bytes);
    let expected_tag = decode_hex::<MAC_SHA384_BYTES>(
        "d7f4727e2c0b39ae0f1e40cc96f60242d5b7801841cea6fc592c5d3e1ae50700582a96cf35e1e554995fe4e03381c237",
    );
    assert_eq!(
        key.sign(b"The quick brown fox jumps over the lazy dog"),
        expected_tag
    );
    key.verify(
        b"The quick brown fox jumps over the lazy dog",
        &expected_tag,
    )
    .expect("published SHA-384 tag must verify");

    let ikm = [0x0b_u8; 22];
    let salt = decode_hex::<13>("000102030405060708090a0b0c");
    let info = decode_hex::<10>("f0f1f2f3f4f5f6f7f8f9");
    let expected_derived = decode_hex::<MAC_SHA384_BYTES>(
        "9b5097a86038b805309076a44b3a9f38063e25b516dcbf369f394cfab43685f748b6457763e4f0204fc5d95d1da3e625",
    );
    let derived = MacKeySha384::derive_hkdf(&ikm, Some(&salt), &info)
        .expect("non-empty HKDF-SHA384 IKM must derive");
    assert_eq!(derived.bytes.as_ref().as_ref(), &expected_derived);
    assert_eq!(
        MacKeySha384::derive_hkdf(b"", Some(&salt), &info).err(),
        Some(Error::InvalidMacKey)
    );

    let segmented = derived.sign_segments([b"alpha".as_slice(), b"beta".as_slice()]);
    assert_eq!(segmented, derived.sign(b"alphabeta"));
    derived
        .verify_segments([b"alpha".as_slice(), b"beta".as_slice()], &segmented)
        .expect("SHA-384 segments must verify");
    assert_eq!(
        derived.verify_segments([b"alpha".as_slice(), b"betA".as_slice()], &segmented),
        Err(Error::AuthenticationFailed)
    );
    assert_eq!(
        derived.verify(b"alphabeta", &segmented[..MAC_SHA384_BYTES - 1]),
        Err(Error::AuthenticationFailed)
    );
    assert!(matches!(
        MacKeySha384::try_from_slice(&[1_u8; MAC_SHA384_BYTES - 1]),
        Err(Error::InvalidMacKey)
    ));
    assert!(matches!(
        MacKeySha384::try_from_slice(&[1_u8; MAC_SHA384_BYTES + 1]),
        Err(Error::InvalidMacKey)
    ));
    let imported = MacKeySha384::try_from_slice(&[0xa5_u8; MAC_SHA384_BYTES]).unwrap();
    let cloned = imported.clone();
    assert!(Arc::ptr_eq(&imported.bytes, &cloned.bytes));
    assert_eq!(format!("{imported:?}"), "MacKeySha384(<redacted>)");

    let full_key_bytes = decode_hex::<MAC_SHA384_BYTES>(
        "071a2d405366798c9fb2c5d8ebfe1124374a5d708396a9bccfe2f5081b2e4154677a8da0b3c6d9ecff1225384b5e7184",
    );
    assert_ne!(full_key_bytes[MAC_SHA384_BYTES - 1], 0);
    let expected_full_tag = decode_hex::<MAC_SHA384_BYTES>(
        "4e8e1262d09829e43896ff9b98bdb69c739b00271966bbbf487e4485a6f3b0a8731914e39f053dae774d0f00de0acdd8",
    );
    let full_key = MacKeySha384::from_bytes(full_key_bytes);
    assert_eq!(
        full_key.sign(b"full-width-key-mac-message"),
        expected_full_tag
    );
    full_key
        .verify(b"full-width-key-mac-message", &expected_full_tag)
        .expect("full-width 48-byte HMAC-SHA384 tag must verify");
    let mut tail_mutated = full_key_bytes;
    tail_mutated[MAC_SHA384_BYTES - 1] ^= 0x01;
    assert_eq!(
        MacKeySha384::from_bytes(tail_mutated)
            .verify(b"full-width-key-mac-message", &expected_full_tag),
        Err(Error::AuthenticationFailed)
    );
}

#[test]
fn sha512_mac_key_matches_known_hmac_and_hkdf_answers() {
    // SHA-512 uses a 128-byte HMAC block, so zero-padding "key" to 64 bytes
    // yields the same effective key block as the unpadded "key".
    let mut bytes = [0_u8; MAC_SHA512_BYTES];
    bytes[..3].copy_from_slice(b"key");
    let key = MacKeySha512::from_bytes(bytes);
    let expected_tag = decode_hex::<MAC_SHA512_BYTES>(
        "b42af09057bac1e2d41708e48a902e09b5ff7f12ab428a4fe86653c73dd248fb82f948a549f7b791a5b41915ee4d1ec3935357e4e2317250d0372afa2ebeeb3a",
    );
    assert_eq!(
        key.sign(b"The quick brown fox jumps over the lazy dog"),
        expected_tag
    );
    key.verify(
        b"The quick brown fox jumps over the lazy dog",
        &expected_tag,
    )
    .expect("published SHA-512 tag must verify");

    let ikm = [0x0b_u8; 22];
    let salt = decode_hex::<13>("000102030405060708090a0b0c");
    let info = decode_hex::<10>("f0f1f2f3f4f5f6f7f8f9");
    let expected_derived = decode_hex::<MAC_SHA512_BYTES>(
        "832390086cda71fb47625bb5ceb168e4c8e26a1a16ed34d9fc7fe92c1481579338da362cb8d9f925d7cbcce0dff7098769cf15959867d571c1715450cb530137",
    );
    let derived = MacKeySha512::derive_hkdf(&ikm, Some(&salt), &info)
        .expect("non-empty HKDF-SHA512 IKM must derive");
    assert_eq!(derived.bytes.as_ref().as_ref(), &expected_derived);
    assert_eq!(
        MacKeySha512::derive_hkdf(b"", Some(&salt), &info).err(),
        Some(Error::InvalidMacKey)
    );

    let segmented = derived.sign_segments([b"alpha".as_slice(), b"beta".as_slice()]);
    assert_eq!(segmented, derived.sign(b"alphabeta"));
    derived
        .verify_segments([b"alpha".as_slice(), b"beta".as_slice()], &segmented)
        .expect("SHA-512 segments must verify");
    assert_eq!(
        derived.verify_segments([b"alpha".as_slice(), b"betA".as_slice()], &segmented),
        Err(Error::AuthenticationFailed)
    );
    assert_eq!(
        derived.verify(b"alphabeta", &segmented[..MAC_SHA512_BYTES - 1]),
        Err(Error::AuthenticationFailed)
    );
    assert!(matches!(
        MacKeySha512::try_from_slice(&[1_u8; MAC_SHA512_BYTES - 1]),
        Err(Error::InvalidMacKey)
    ));
    assert!(matches!(
        MacKeySha512::try_from_slice(&[1_u8; MAC_SHA512_BYTES + 1]),
        Err(Error::InvalidMacKey)
    ));
    let imported = MacKeySha512::try_from_slice(&[0xa5_u8; MAC_SHA512_BYTES]).unwrap();
    let cloned = imported.clone();
    assert!(Arc::ptr_eq(&imported.bytes, &cloned.bytes));
    assert_eq!(format!("{imported:?}"), "MacKeySha512(<redacted>)");

    let full_key_bytes = decode_hex::<MAC_SHA512_BYTES>(
        "0b223950677e95acc3daf1081f364d647b92a9c0d7ee051c334a61788fa6bdd4eb021930475e758ca3bad1e8ff162d445b7289a0b7cee5fc132a41586f869db4",
    );
    assert_ne!(full_key_bytes[MAC_SHA512_BYTES - 1], 0);
    let expected_full_tag = decode_hex::<MAC_SHA512_BYTES>(
        "a9fa77a9ac84c1263cf5a1f3630a5f4793efd215c90e929e3ef334a8e9bc8b9c86bca61adf2354827e7ec19a736666843dcb05a6d8b18368c15136f46ec7ac14",
    );
    let full_key = MacKeySha512::from_bytes(full_key_bytes);
    assert_eq!(
        full_key.sign(b"full-width-key-mac-message"),
        expected_full_tag
    );
    full_key
        .verify(b"full-width-key-mac-message", &expected_full_tag)
        .expect("full-width 64-byte HMAC-SHA512 tag must verify");
    let mut tail_mutated = full_key_bytes;
    tail_mutated[MAC_SHA512_BYTES - 1] ^= 0x01;
    assert_eq!(
        MacKeySha512::from_bytes(tail_mutated)
            .verify(b"full-width-key-mac-message", &expected_full_tag),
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
