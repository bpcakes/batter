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
    let env = Envelope::from_parts(desc.clone(), wrapper.clone());
    let sealed = SealedPayload::from_parts(env.clone(), vec![0x7a; TAG_BYTES]).unwrap();
    let encoded = sealed.encode();
    let borrowed = BorrowedSealedPayload::decode(&encoded).unwrap();
    let payload_ref = SealedPayloadRef::new(&env, sealed.ciphertext()).unwrap();

    let expected_descriptor =
        "ContentDescriptor { format_version: 1, payload_nonce: \"<redacted>\" }";
    let expected_wrapper = "WrappedKey { key_id: \"<redacted>\", nonce: \"<redacted>\", encrypted_data_key: \"<redacted>\" }";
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

    let rendered_outputs = [
        format!("{desc:?}"),
        format!("{desc:#?}"),
        format!("{wrapper:?}"),
        format!("{wrapper:#?}"),
        format!("{env:?}"),
        format!("{env:#?}"),
        format!("{sealed:?}"),
        format!("{sealed:#?}"),
        format!("{borrowed:?}"),
        format!("{borrowed:#?}"),
        format!("{payload_ref:?}"),
        format!("{payload_ref:#?}"),
    ];
    for rendered in rendered_outputs {
        assert!(rendered.contains("<redacted>"));
        for sensitive in ["primary-2026", "17", "34", "51", "122", "7a", "7A"] {
            assert!(
                !rendered.contains(sensitive),
                "redacted Debug output leaked {sensitive}: {rendered}"
            );
        }
    }
}
