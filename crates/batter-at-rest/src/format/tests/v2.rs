use super::*;

fn descriptor_v2() -> ContentDescriptor {
    ContentDescriptor::new_v2([0x11; NONCE_BYTES], [0x44; KEY_COMMITMENT_BYTES])
}

fn wrapped_key_v2() -> WrappedKey {
    WrappedKey::new_v2(
        KeyId::new("primary-2026").unwrap(),
        [0x55; WRAPPING_SALT_BYTES],
        [0x22; NONCE_BYTES],
        [0x33; WRAPPED_DATA_KEY_BYTES],
    )
}

fn envelope_v2() -> Envelope {
    Envelope::from_parts(descriptor_v2(), wrapped_key_v2()).unwrap()
}

#[test]
fn v2_descriptor_codec_is_exact_and_canonical() {
    let encoded = descriptor_v2().encode();
    assert_eq!(encoded.len(), V2_DESCRIPTOR_BYTES);
    assert_eq!(encoded[0], FORMAT_VERSION_V2);
    assert_eq!(encoded[1], NONCE_BYTES as u8);
    assert_eq!(&encoded[2..14], &[0x11; NONCE_BYTES]);
    assert_eq!(encoded[14], KEY_COMMITMENT_BYTES as u8);
    assert_eq!(&encoded[15..], &[0x44; KEY_COMMITMENT_BYTES]);
    assert_eq!(descriptor_v2().format_version(), FormatVersion::V2);
    assert_eq!(FormatVersion::V1 as u8, FORMAT_VERSION_V1);
    assert_eq!(FormatVersion::V2 as u8, FORMAT_VERSION_V2);
    assert_eq!(FormatVersion::V1.as_u8(), FORMAT_VERSION_V1);
    assert_eq!(FormatVersion::V2.as_u8(), FORMAT_VERSION_V2);
    assert_eq!(
        ContentDescriptor::decode(&encoded).unwrap(),
        descriptor_v2()
    );

    let mut bad_commitment_len = encoded.clone();
    bad_commitment_len[14] = (KEY_COMMITMENT_BYTES - 1) as u8;
    assert_eq!(
        ContentDescriptor::decode(&bad_commitment_len).unwrap_err(),
        Error::MalformedEncoding
    );
    assert_eq!(
        ContentDescriptor::decode(&encoded[..encoded.len() - 1]).unwrap_err(),
        Error::MalformedEncoding
    );
    assert_eq!(
        ContentDescriptor::decode(&[encoded.as_slice(), &[0]].concat()).unwrap_err(),
        Error::TrailingData
    );
}

#[test]
fn v2_wrapped_key_codec_is_exact_and_canonical() {
    let encoded = wrapped_key_v2().encode();
    assert_eq!(encoded[0], 12);
    assert_eq!(&encoded[1..13], b"primary-2026");
    assert_eq!(encoded[13], WRAPPING_SALT_BYTES as u8);
    assert_eq!(&encoded[14..46], &[0x55; WRAPPING_SALT_BYTES]);
    assert_eq!(encoded[46], NONCE_BYTES as u8);
    assert_eq!(&encoded[47..59], &[0x22; NONCE_BYTES]);
    assert_eq!(
        &encoded[59..61],
        &(WRAPPED_DATA_KEY_BYTES as u16).to_be_bytes()
    );
    assert_eq!(&encoded[61..], &[0x33; WRAPPED_DATA_KEY_BYTES]);
    assert_eq!(wrapped_key_v2().format_version(), FormatVersion::V2);
    assert_eq!(
        WrappedKey::decode_for(&descriptor_v2(), &encoded).unwrap(),
        wrapped_key_v2()
    );

    let mut bad_salt_len = encoded.clone();
    bad_salt_len[13] = (WRAPPING_SALT_BYTES - 1) as u8;
    assert_eq!(
        WrappedKey::decode_for(&descriptor_v2(), &bad_salt_len).unwrap_err(),
        Error::MalformedEncoding
    );
    let mut bad_nonce_len = encoded.clone();
    bad_nonce_len[46] = (NONCE_BYTES - 1) as u8;
    assert_eq!(
        WrappedKey::decode_for(&descriptor_v2(), &bad_nonce_len).unwrap_err(),
        Error::MalformedEncoding
    );
    let mut bad_wrapped_len = encoded.clone();
    bad_wrapped_len[60] = (WRAPPED_DATA_KEY_BYTES - 1) as u8;
    assert_eq!(
        WrappedKey::decode_for(&descriptor_v2(), &bad_wrapped_len).unwrap_err(),
        Error::MalformedEncoding
    );
    assert_eq!(
        WrappedKey::decode_for(&descriptor_v2(), &encoded[..encoded.len() - 1]).unwrap_err(),
        Error::MalformedEncoding
    );
    assert_eq!(
        WrappedKey::decode_for(&descriptor_v2(), &[encoded.as_slice(), &[0]].concat()).unwrap_err(),
        Error::TrailingData
    );
}

#[test]
fn cross_version_envelope_construction_is_rejected() {
    assert_eq!(
        Envelope::from_parts(descriptor(), wrapped_key_v2()).unwrap_err(),
        Error::VersionMismatch
    );
    assert_eq!(
        Envelope::from_parts(descriptor_v2(), wrapped_key()).unwrap_err(),
        Error::VersionMismatch
    );
    assert_eq!(
        envelope().with_wrapped_key(wrapped_key_v2()).unwrap_err(),
        Error::VersionMismatch
    );
    assert_eq!(
        envelope_v2().with_wrapped_key(wrapped_key()).unwrap_err(),
        Error::VersionMismatch
    );
}

#[test]
fn maximum_valid_key_id_v2_envelope_is_exactly_280_bytes_and_decodes() {
    let wrapper = WrappedKey::new_v2(
        KeyId::new(&"k".repeat(MAX_KEY_ID_BYTES)).unwrap(),
        [0x55; WRAPPING_SALT_BYTES],
        [0x22; NONCE_BYTES],
        [0x33; WRAPPED_DATA_KEY_BYTES],
    );
    let envelope = Envelope::from_parts(descriptor_v2(), wrapper).unwrap();
    let encoded = envelope.encode();
    assert_eq!(encoded.len(), MAX_V2_CANONICAL_ENVELOPE_BYTES);
    assert_eq!(encoded.len(), 280);
    assert!(encoded.len() <= MAX_ENVELOPE_BYTES);
    assert_eq!(Envelope::decode(&encoded).unwrap(), envelope);

    let mut at_max_limit = encoded.clone();
    at_max_limit.resize(MAX_ENVELOPE_BYTES, 0);
    assert_eq!(
        Envelope::decode(&at_max_limit).unwrap_err(),
        Error::TrailingData
    );
    let mut over_max_limit = encoded;
    over_max_limit.resize(MAX_ENVELOPE_BYTES + 1, 0);
    assert_eq!(
        Envelope::decode(&over_max_limit).unwrap_err(),
        Error::MalformedEncoding
    );

    let composite = SealedPayload::from_parts(envelope, vec![0_u8; TAG_BYTES])
        .unwrap()
        .encode();
    assert_eq!(
        BorrowedSealedPayload::decode(&composite)
            .unwrap()
            .envelope()
            .content_descriptor()
            .format_version(),
        FormatVersion::V2
    );
}

#[test]
fn v2_debug_output_redacts_salt_commitment_and_secrets() {
    let rendered = format!("{:?}", envelope_v2());
    assert!(rendered.contains("V2"));
    assert!(rendered.contains("key_commitment: \"<redacted>\""));
    assert!(rendered.contains("salt: \"<redacted>\""));
    assert!(!rendered.contains("primary-2026"));
}

#[test]
fn v2_composite_byte_mutations_either_reject_or_round_trip_canonically() {
    let sealed = SealedPayload::from_parts(envelope_v2(), vec![0x44; TAG_BYTES + 3]).unwrap();
    let encoded = sealed.encode();
    for offset in 0..encoded.len() {
        for replacement in [0_u8, 1, 2, 12, 32, 48, 128, 255] {
            let mut candidate = encoded.clone();
            candidate[offset] = replacement;
            assert_eq!(
                BorrowedSealedPayload::decode(&candidate).err(),
                SealedPayload::decode(&candidate).err()
            );
            if let Ok(decoded) = SealedPayload::decode(&candidate) {
                assert_eq!(decoded.encode(), candidate);
            }
        }
    }
}
