use super::*;

#[test]
fn bodies_are_bounded_and_debug_output_is_redacted() {
    assert_eq!(
        SealedPayload::from_parts(envelope(), vec![0_u8; TAG_BYTES - 1]).unwrap_err(),
        Error::MalformedEncoding
    );
    assert_eq!(
        SealedPayloadRef::new(&envelope(), &[0_u8; TAG_BYTES - 1]).unwrap_err(),
        Error::MalformedEncoding
    );

    let oversized_envelope = envelope();
    let oversized = vec![0_u8; MAX_BODY_BYTES + 1];
    assert_eq!(
        SealedPayloadRef::new(&oversized_envelope, &oversized).unwrap_err(),
        Error::MalformedEncoding
    );
    assert_eq!(
        SealedPayload::from_parts(oversized_envelope, oversized).unwrap_err(),
        Error::MalformedEncoding
    );

    let desc = descriptor();
    let wrapper = wrapped_key();
    let env = Envelope::from_parts(desc.clone(), wrapper.clone()).unwrap();
    let sealed = SealedPayload::from_parts(env.clone(), vec![0x7a; TAG_BYTES]).unwrap();
    let encoded = sealed.encode();
    let borrowed = BorrowedSealedPayload::decode(&encoded).unwrap();
    let payload_ref = SealedPayloadRef::new(&env, sealed.ciphertext()).unwrap();

    let expected_descriptor =
        "ContentDescriptor { format_version: V1, payload_nonce: \"<redacted>\" }";
    let expected_wrapper = "WrappedKey { format_version: V1, key_id: \"<redacted>\", nonce: \"<redacted>\", encrypted_data_key: \"<redacted>\" }";
    let expected_envelope = format!(
        "Envelope {{ descriptor: {expected_descriptor}, wrapped_key: {expected_wrapper} }}"
    );

    assert_eq!(format!("{desc:?}"), expected_descriptor);
    assert_eq!(format!("{wrapper:?}"), expected_wrapper);
    assert_eq!(format!("{env:?}"), expected_envelope);
    assert_eq!(
        format!("{sealed:?}"),
        format!(
            "SealedPayload {{ envelope: {expected_envelope}, ciphertext: \"<redacted>\", ciphertext_len: {TAG_BYTES} }}"
        )
    );
    assert_eq!(
        format!("{borrowed:?}"),
        format!(
            "BorrowedSealedPayload {{ envelope: {expected_envelope}, ciphertext: \"<redacted>\", ciphertext_len: {TAG_BYTES} }}"
        )
    );
    let expected_ref = format!(
        "SealedPayloadRef {{ envelope: {expected_envelope}, ciphertext: \"<redacted>\", ciphertext_len: {TAG_BYTES} }}"
    );
    assert_eq!(format!("{payload_ref:?}"), expected_ref);
    assert_eq!(format!("{:?}", sealed.as_ref()), expected_ref);
    assert_eq!(format!("{:?}", borrowed.as_ref()), expected_ref);
}

#[test]
fn pretty_and_compact_debug_outputs_are_invariant_to_sensitive_fields() {
    let first_desc = descriptor();
    let first_wrapper = wrapped_key();
    let first_env = Envelope::from_parts(first_desc.clone(), first_wrapper.clone()).unwrap();
    let mut first_body = b"secret-01".to_vec();
    first_body.extend_from_slice(&[0x7a; TAG_BYTES]);
    let first_sealed = SealedPayload::from_parts(first_env.clone(), first_body).unwrap();
    let first_encoded = first_sealed.encode();
    let first_borrowed = BorrowedSealedPayload::decode(&first_encoded).unwrap();
    let first_ref = SealedPayloadRef::new(&first_env, first_sealed.ciphertext()).unwrap();

    let second_desc = ContentDescriptor::new_v1([0xaa; NONCE_BYTES]);
    let second_wrapper = WrappedKey::new_v1(
        KeyId::new("secondary-2027").unwrap(),
        [0xbb; NONCE_BYTES],
        [0xcc; WRAPPED_DATA_KEY_BYTES],
    );
    let second_env = Envelope::from_parts(second_desc.clone(), second_wrapper.clone()).unwrap();
    let mut second_body = b"hidden-02".to_vec();
    second_body.extend_from_slice(&[0xdd; TAG_BYTES]);
    let second_sealed = SealedPayload::from_parts(second_env.clone(), second_body).unwrap();
    let second_encoded = second_sealed.encode();
    let second_borrowed = BorrowedSealedPayload::decode(&second_encoded).unwrap();
    let second_ref = SealedPayloadRef::new(&second_env, second_sealed.ciphertext()).unwrap();

    assert_eq!(first_sealed.ciphertext().len(), TAG_BYTES + 9);
    assert_eq!(second_sealed.ciphertext().len(), TAG_BYTES + 9);

    let pairs = [
        (format!("{first_desc:?}"), format!("{second_desc:?}")),
        (format!("{first_desc:#?}"), format!("{second_desc:#?}")),
        (format!("{first_wrapper:?}"), format!("{second_wrapper:?}")),
        (
            format!("{first_wrapper:#?}"),
            format!("{second_wrapper:#?}"),
        ),
        (format!("{first_env:?}"), format!("{second_env:?}")),
        (format!("{first_env:#?}"), format!("{second_env:#?}")),
        (format!("{first_sealed:?}"), format!("{second_sealed:?}")),
        (format!("{first_sealed:#?}"), format!("{second_sealed:#?}")),
        (
            format!("{first_borrowed:?}"),
            format!("{second_borrowed:?}"),
        ),
        (
            format!("{first_borrowed:#?}"),
            format!("{second_borrowed:#?}"),
        ),
        (format!("{first_ref:?}"), format!("{second_ref:?}")),
        (format!("{first_ref:#?}"), format!("{second_ref:#?}")),
    ];

    for (first_rendered, second_rendered) in pairs {
        assert_eq!(
            first_rendered, second_rendered,
            "Debug output must depend only on public metadata, never on sensitive field bytes"
        );
        assert!(first_rendered.contains("<redacted>"));
        for sensitive in [
            "primary-2026",
            "secondary-2027",
            "secret-01",
            "hidden-02",
            "17",
            "34",
            "51",
            "122",
            "170",
            "187",
            "204",
            "221",
            "11",
            "22",
            "33",
            "7a",
            "7A",
            "aa",
            "AA",
            "bb",
            "BB",
            "cc",
            "CC",
            "dd",
            "DD",
        ] {
            assert!(
                !first_rendered.contains(sensitive),
                "redacted Debug output leaked {sensitive}: {first_rendered}"
            );
        }
    }
}
