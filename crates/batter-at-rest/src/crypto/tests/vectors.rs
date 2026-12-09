use super::*;

#[test]
fn aes_256_gcm_matches_the_nist_known_answer() {
    let encrypted = encrypt_bytes(&[0_u8; 32], &[0_u8; 12], &[], &[0_u8; 16]).unwrap();
    assert_eq!(
        encrypted,
        hex("cea7403d4d606b6e074ec5d3baf39d18d0d1c8a799996bf0265b98b5d48ab919")
    );
    assert_eq!(
        decrypt_bytes(&[0_u8; 32], &[0_u8; 12], &[], &encrypted)
            .unwrap()
            .as_slice(),
        &[0_u8; 16]
    );
}

#[test]
fn hkdf_sha256_matches_rfc_5869_appendix_a_one() {
    let ikm = vec![0x0b; 22];
    let salt = hex("000102030405060708090a0b0c");
    let info = hex("f0f1f2f3f4f5f6f7f8f9");
    let mut output = [0_u8; 42];
    Hkdf::<Sha256>::new(Some(&salt), &ikm)
        .expand(&info, &mut output)
        .unwrap();

    assert_eq!(
        output.as_slice(),
        hex("3cb25f25faacd57a90434f64d0362f2a2d2d0a90cf1a5a4c5db02d56ecc4c5bf34007208d5b887185865")
    );

    let mut sha384_out = [0_u8; 48];
    Hkdf::<Sha384>::new(Some(&salt), &ikm)
        .expand(&info, &mut sha384_out)
        .unwrap();
    assert_eq!(
        sha384_out.as_slice(),
        hex(
            "9b5097a86038b805309076a44b3a9f38063e25b516dcbf369f394cfab43685f748b6457763e4f0204fc5d95d1da3e625"
        )
    );
}

#[test]
fn deterministic_envelope_matches_the_independent_node_fixture() {
    let fixture = fixture_v1();
    let master_key: [u8; SECRET_KEY_BYTES] = fixture["master_key"].as_slice().try_into().unwrap();
    let key_id = std::str::from_utf8(&fixture["key_id"]).unwrap();
    let keyring = Keyring::new_with_policy(
        KeyId::new(key_id).unwrap(),
        [(
            KeyId::new(key_id).unwrap(),
            SecretKey::from_bytes(master_key),
        )],
        FormatPolicy::MigrateReadV2SealV1,
    )
    .unwrap();
    let context = row_context();
    assert_eq!(context.encoded(), fixture["context"]);
    let mut random = FixedRandom::new(
        [
            fixture["data_key"].as_slice(),
            fixture["payload_nonce"].as_slice(),
            fixture["wrapping_nonce"].as_slice(),
        ]
        .concat(),
    );

    let sealed = keyring
        .seal_with_random(&context, &fixture["plaintext"], &mut random)
        .unwrap();
    assert!(random.is_exhausted());
    assert_eq!(
        sealed.envelope().content_descriptor().encode().as_slice(),
        fixture["descriptor"]
    );
    assert_eq!(
        sealed.envelope().wrapped_key().encode(),
        fixture["wrapped_key"]
    );
    assert_eq!(sealed.envelope().encode(), fixture["envelope"]);
    assert_eq!(sealed.ciphertext(), fixture["body"]);
    assert_eq!(sealed.encode(), fixture["sealed_payload"]);

    let stored_descriptor = ContentDescriptor::decode(&fixture["descriptor"]).unwrap();
    let stored_wrapper =
        WrappedKey::decode_for(&stored_descriptor, &fixture["wrapped_key"]).unwrap();
    let stored_envelope = Envelope::from_parts(stored_descriptor, stored_wrapper).unwrap();
    assert_eq!(
        keyring
            .open(
                &context,
                SealedPayloadRef::new(&stored_envelope, &fixture["body"]).unwrap(),
            )
            .unwrap()
            .as_slice(),
        fixture["plaintext"]
    );

    let stored_composite = SealedPayload::decode(&fixture["sealed_payload"]).unwrap();
    assert_eq!(
        keyring
            .open(&context, stored_composite.as_ref())
            .unwrap()
            .as_slice(),
        fixture["plaintext"]
    );
    let borrowed_composite = BorrowedSealedPayload::decode(&fixture["sealed_payload"]).unwrap();
    assert_eq!(borrowed_composite.envelope(), stored_composite.envelope());
    assert_eq!(borrowed_composite.ciphertext(), fixture["body"]);
    assert_eq!(
        keyring
            .open(&context, borrowed_composite.as_ref())
            .unwrap()
            .as_slice(),
        fixture["plaintext"]
    );
}

#[test]
fn deterministic_binary_tenant_body_matches_independent_node_fixture() {
    let fixture = fixture_v1();
    let master_key: [u8; SECRET_KEY_BYTES] = fixture["master_key"].as_slice().try_into().unwrap();
    let key_id = std::str::from_utf8(&fixture["key_id"]).unwrap();
    let original = Keyring::new_with_policy(
        KeyId::new(key_id).unwrap(),
        [(
            KeyId::new(key_id).unwrap(),
            SecretKey::from_bytes(master_key),
        )],
        FormatPolicy::MigrateReadV2SealV1,
    )
    .unwrap();
    let binary_tenant = &fixture["binary_tenant"];
    assert!(
        std::str::from_utf8(binary_tenant).is_err(),
        "binary tenant fixture must contain invalid UTF-8 bytes"
    );
    let context = Context::for_tenant_token(
        "example-service",
        "external-token",
        binary_tenant,
        "token-v1",
    )
    .unwrap();
    assert_eq!(context.encoded(), fixture["binary_tenant_context"]);

    let mut random = FixedRandom::new(
        [
            fixture["data_key"].as_slice(),
            fixture["payload_nonce"].as_slice(),
            fixture["wrapping_nonce"].as_slice(),
        ]
        .concat(),
    );
    let sealed = original
        .seal_with_random(&context, &fixture["plaintext"], &mut random)
        .unwrap();
    assert!(random.is_exhausted());
    assert_eq!(
        sealed.envelope().wrapped_key().encode(),
        fixture["binary_tenant_wrapped_key"],
        "wrapping AAD tag must authenticate raw non-UTF-8 tenant bytes identically to Node"
    );
    assert_eq!(
        sealed.ciphertext(),
        fixture["binary_tenant_body"],
        "payload AAD tag must authenticate raw non-UTF-8 tenant bytes identically to Node"
    );
    let node_descriptor = ContentDescriptor::decode(&fixture["descriptor"]).unwrap();
    let node_wrapper =
        WrappedKey::decode_for(&node_descriptor, &fixture["binary_tenant_wrapped_key"]).unwrap();
    let node_envelope = Envelope::from_parts(node_descriptor, node_wrapper).unwrap();
    assert_eq!(
        original
            .open(
                &context,
                SealedPayloadRef::new(&node_envelope, &fixture["binary_tenant_body"]).unwrap(),
            )
            .unwrap()
            .as_slice(),
        fixture["plaintext"]
    );

    let rotating = original.with_current_key_for_test(
        KeyId::new("rotated-2027").unwrap(),
        SecretKey::from_bytes([0x99; SECRET_KEY_BYTES]),
    );
    let rotated = rotating.rewrap_envelope(&context, &node_envelope).unwrap();
    let new_only = rotating.without_historical_key_for_test(original.current_key_id());
    assert_eq!(
        new_only
            .open(
                &context,
                SealedPayloadRef::new(&rotated, &fixture["binary_tenant_body"]).unwrap(),
            )
            .expect("the rewrapped Node fixture should open after the original key is retired")
            .as_slice(),
        fixture["plaintext"]
    );
}
