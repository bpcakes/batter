use super::*;

#[test]
fn composite_decoder_rejects_bad_magic_and_every_truncation() {
    let sealed = SealedPayload::from_parts(envelope(), vec![0x44; TAG_BYTES + 3]).unwrap();
    let encoded = sealed.encode();

    let mut bad_magic = encoded.clone();
    bad_magic[0] ^= 1;
    assert_composite_error(&bad_magic, Error::MalformedEncoding);
    for length in 0..encoded.len() {
        assert_composite_error(&encoded[..length], Error::MalformedEncoding);
    }
}

fn encode_envelope_frame(descriptor_bytes: &[u8], wrapped_bytes: &[u8]) -> Vec<u8> {
    let mut encoded = Vec::from(ENVELOPE_MAGIC.as_slice());
    push_u16_length(&mut encoded, descriptor_bytes);
    push_u16_length(&mut encoded, wrapped_bytes);
    encoded
}

fn encode_composite_frame(envelope_bytes: &[u8], body: &[u8]) -> Vec<u8> {
    let mut encoded = Vec::from(SEALED_MAGIC.as_slice());
    push_u16_length(&mut encoded, envelope_bytes);
    encoded.extend_from_slice(&u32::try_from(body.len()).unwrap().to_be_bytes());
    encoded.extend_from_slice(body);
    encoded
}

#[test]
fn inflated_nested_lengths_return_malformed_encoding_not_trailing_data() {
    let descriptor_bytes = descriptor().encode();
    let wrapped_bytes = wrapped_key().encode();
    let envelope_bytes = envelope().encode();
    let body = vec![0x44; TAG_BYTES + 3];
    let composite = SealedPayload::from_parts(envelope(), body.clone())
        .unwrap()
        .encode();

    // 1. Inflated descriptor_length inside Envelope (in-place +1 bump, aligned +1 frame, empty).
    let mut inflated_descriptor_len = envelope_bytes.clone();
    inflated_descriptor_len[4..6]
        .copy_from_slice(&u16::try_from(DESCRIPTOR_BYTES + 1).unwrap().to_be_bytes());
    assert_eq!(
        Envelope::decode(&inflated_descriptor_len).unwrap_err(),
        Error::MalformedEncoding
    );

    let padded_descriptor = [descriptor_bytes.as_slice(), &[0x00]].concat();
    let padded_descriptor_envelope = encode_envelope_frame(&padded_descriptor, &wrapped_bytes);
    assert_eq!(
        Envelope::decode(&padded_descriptor_envelope).unwrap_err(),
        Error::MalformedEncoding
    );
    assert_eq!(
        Envelope::decode(&encode_envelope_frame(&[], &wrapped_bytes)).unwrap_err(),
        Error::MalformedEncoding
    );

    let mut composite_inflated_descriptor = composite.clone();
    composite_inflated_descriptor[10..12]
        .copy_from_slice(&u16::try_from(DESCRIPTOR_BYTES + 1).unwrap().to_be_bytes());
    assert_composite_error(&composite_inflated_descriptor, Error::MalformedEncoding);
    assert_composite_error(
        &encode_composite_frame(&padded_descriptor_envelope, &body),
        Error::MalformedEncoding,
    );

    // 2. Inflated and deflated wrapped_key_length inside Envelope and composite ATRS.
    let padded_wrapper = [wrapped_bytes.as_slice(), &[0x00]].concat();
    let padded_wrapper_envelope = encode_envelope_frame(&descriptor_bytes, &padded_wrapper);
    assert_eq!(
        Envelope::decode(&padded_wrapper_envelope).unwrap_err(),
        Error::MalformedEncoding
    );
    assert_composite_error(
        &encode_composite_frame(&padded_wrapper_envelope, &body),
        Error::MalformedEncoding,
    );

    let mut short_wrapper_len = envelope_bytes.clone();
    let wrapper_len_offset = 4 + 2 + DESCRIPTOR_BYTES;
    short_wrapper_len[wrapper_len_offset..wrapper_len_offset + 2].copy_from_slice(
        &u16::try_from(wrapped_bytes.len() - 1)
            .unwrap()
            .to_be_bytes(),
    );
    assert_eq!(
        Envelope::decode(&short_wrapper_len).unwrap_err(),
        Error::MalformedEncoding
    );

    // 3. Inflated and deflated envelope_length inside composite ATRS (in-place +1, aligned +1, max).
    let mut composite_inflated_envelope = composite.clone();
    composite_inflated_envelope[4..6].copy_from_slice(
        &u16::try_from(envelope_bytes.len() + 1)
            .unwrap()
            .to_be_bytes(),
    );
    assert_composite_error(&composite_inflated_envelope, Error::MalformedEncoding);

    let padded_envelope = [envelope_bytes.as_slice(), &[0x00]].concat();
    assert_composite_error(
        &encode_composite_frame(&padded_envelope, &body),
        Error::MalformedEncoding,
    );

    let mut max_len_padded_envelope = envelope_bytes.clone();
    max_len_padded_envelope.resize(MAX_ENVELOPE_BYTES, 0x00);
    assert_composite_error(
        &encode_composite_frame(&max_len_padded_envelope, &body),
        Error::MalformedEncoding,
    );

    let mut composite_short_envelope = composite;
    composite_short_envelope[4..6].copy_from_slice(
        &u16::try_from(envelope_bytes.len() - 1)
            .unwrap()
            .to_be_bytes(),
    );
    assert_composite_error(&composite_short_envelope, Error::MalformedEncoding);
}

#[test]
fn unknown_version_descriptor_with_different_length_reports_unsupported_version() {
    let mut future_descriptor = vec![FORMAT_VERSION + 1, 24];
    future_descriptor.extend_from_slice(&[0x55; 24]);
    assert_ne!(future_descriptor.len(), DESCRIPTOR_BYTES);
    assert_eq!(
        ContentDescriptor::decode(&future_descriptor).unwrap_err(),
        Error::UnsupportedVersion
    );

    let future_envelope = encode_envelope_frame(&future_descriptor, &wrapped_key().encode());
    assert_eq!(
        Envelope::decode(&future_envelope).unwrap_err(),
        Error::UnsupportedVersion
    );

    let future_composite = encode_composite_frame(&future_envelope, &[0x44; TAG_BYTES]);
    assert_composite_error(&future_composite, Error::UnsupportedVersion);
}

#[test]
fn composite_byte_mutations_either_reject_or_round_trip_canonically() {
    let sealed = SealedPayload::from_parts(envelope(), vec![0x44; TAG_BYTES + 3]).unwrap();
    let encoded = sealed.encode();
    let body_len_offset = 6 + envelope().encode().len();
    for offset in 0..encoded.len() {
        for replacement in 0..=u8::MAX {
            let mut candidate = encoded.clone();
            candidate[offset] = replacement;
            let borrowed_err = BorrowedSealedPayload::decode(&candidate).err();
            let owned_err = SealedPayload::decode(&candidate).err();
            assert_eq!(borrowed_err, owned_err);
            if offset < body_len_offset {
                assert_ne!(borrowed_err, Some(Error::TrailingData));
            }
            if let Ok(decoded) = SealedPayload::decode(&candidate) {
                assert_eq!(decoded.encode(), candidate);
            }
        }
    }
}
