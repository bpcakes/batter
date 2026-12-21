use super::*;

#[test]
fn deterministic_v2_envelope_matches_the_independent_node_fixture() {
    let fixture = fixture_v2();
    let master_key: [u8; SECRET_KEY_BYTES] = fixture["master_key"].as_slice().try_into().unwrap();
    let key_id = std::str::from_utf8(&fixture["key_id"]).unwrap();
    let keyring = Keyring::new(
        KeyId::new(key_id).unwrap(),
        [(
            KeyId::new(key_id).unwrap(),
            SecretKey::from_bytes(master_key),
        )],
        FormatPolicy::V2Only,
    )
    .unwrap();
    let context = row_context();
    assert_eq!(context.encoded(), fixture["context"]);
    let mut random = FixedRandom::new(
        [
            fixture["data_key"].as_slice(),
            fixture["payload_nonce"].as_slice(),
            fixture["wrapping_salt"].as_slice(),
            fixture["wrapping_nonce"].as_slice(),
        ]
        .concat(),
    );

    let sealed = keyring
        .seal_with_random(&context, &fixture["plaintext"], &mut random)
        .unwrap();
    assert!(random.is_exhausted());
    assert_eq!(
        sealed.envelope().content_descriptor().format_version(),
        FormatVersion::V2
    );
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
fn three_phase_rollout_policies_enforce_v1_and_v2_boundaries() {
    let context = row_context();
    let phase1_old = keyring_with_policy("old", &[("old", 7)], FormatPolicy::MigrateReadV2SealV1);
    let phase1_rotating = keyring_with_policy(
        "new",
        &[("old", 7), ("new", 9)],
        FormatPolicy::MigrateReadV2SealV1,
    );
    let phase2 = keyring_with_policy(
        "new",
        &[("old", 7), ("new", 9)],
        FormatPolicy::MigrateReadV1SealV2,
    );
    let phase3 = keyring("new", &[("old", 7), ("new", 9)]);

    let v1_record = phase1_old.seal(&context, b"live v1 secret").unwrap();
    assert_eq!(
        v1_record.envelope().content_descriptor().format_version(),
        FormatVersion::V1
    );
    let v1_rotated = phase1_rotating
        .rewrap_envelope(&context, v1_record.envelope())
        .unwrap();
    assert_eq!(
        v1_rotated.content_descriptor().format_version(),
        FormatVersion::V1
    );
    assert_eq!(v1_rotated.wrapped_key().key_id().as_str(), "new");
    assert_eq!(
        phase1_rotating
            .open(
                &context,
                SealedPayloadRef::new(&v1_rotated, v1_record.ciphertext()).unwrap(),
            )
            .unwrap()
            .as_slice(),
        b"live v1 secret"
    );

    let v2_record = phase2.seal(&context, b"fresh v2 secret").unwrap();
    assert_eq!(
        v2_record.envelope().content_descriptor().format_version(),
        FormatVersion::V2
    );
    assert_eq!(
        phase1_rotating
            .open(&context, v2_record.as_ref())
            .unwrap()
            .as_slice(),
        b"fresh v2 secret"
    );
    assert_eq!(
        phase2
            .open(&context, v1_record.as_ref())
            .unwrap()
            .as_slice(),
        b"live v1 secret"
    );
    assert_eq!(
        phase2
            .rewrap_envelope(&context, v1_record.envelope())
            .unwrap_err(),
        Error::LegacyFormatRequiresReseal
    );
    assert_eq!(
        phase2.rewrap(&context, v1_record.envelope()).unwrap_err(),
        Error::LegacyFormatRequiresReseal
    );

    let plaintext = phase2.open(&context, v1_record.as_ref()).unwrap();
    let resealed = phase2.seal(&context, &plaintext).unwrap();
    assert_eq!(
        resealed.envelope().content_descriptor().format_version(),
        FormatVersion::V2
    );

    assert_eq!(
        phase3.open(&context, v1_record.as_ref()).unwrap_err(),
        Error::LegacyFormatDisabled
    );
    assert_eq!(
        phase3
            .rewrap_envelope(&context, v1_record.envelope())
            .unwrap_err(),
        Error::LegacyFormatDisabled
    );
    assert_eq!(
        phase3.rewrap(&context, v1_record.envelope()).unwrap_err(),
        Error::LegacyFormatDisabled
    );
    assert_eq!(
        phase3.open(&context, resealed.as_ref()).unwrap().as_slice(),
        b"live v1 secret"
    );
    assert_eq!(
        phase3
            .open(&context, v2_record.as_ref())
            .unwrap()
            .as_slice(),
        b"fresh v2 secret"
    );
}

#[test]
fn v2_envelopes_rotate_under_both_migration_policies() {
    let context = row_context();
    let v2_from_old = keyring("old", &[("old", 7)])
        .seal(&context, b"v2 rotated during migration")
        .unwrap();
    for (policy, label) in [
        (FormatPolicy::MigrateReadV2SealV1, "phase1"),
        (FormatPolicy::MigrateReadV1SealV2, "phase2"),
    ] {
        let rotating = keyring_with_policy("new", &[("old", 7), ("new", 9)], policy);
        let new_only = keyring_with_policy("new", &[("new", 9)], policy);
        let rotated = rotating
            .rewrap_envelope(&context, v2_from_old.envelope())
            .unwrap();
        assert_eq!(
            rotated.content_descriptor().format_version(),
            FormatVersion::V2,
            "{label} rewrap preserves v2"
        );
        assert_eq!(rotated.wrapped_key().key_id().as_str(), "new");
        assert_eq!(
            new_only
                .open(
                    &context,
                    SealedPayloadRef::new(&rotated, v2_from_old.ciphertext()).unwrap(),
                )
                .unwrap()
                .as_slice(),
            b"v2 rotated during migration"
        );
    }
}

#[test]
fn policy_rejection_precedes_key_lookup_and_authentication_on_v1_open_and_rewrap() {
    let context = row_context();
    let phase1_old = keyring_with_policy("old", &[("old", 7)], FormatPolicy::MigrateReadV2SealV1);
    let v1_record = phase1_old.seal(&context, b"live v1 secret").unwrap();

    let mut damaged_v1_wrapper_bytes = v1_record.envelope().wrapped_key().encode();
    let last = damaged_v1_wrapper_bytes.len() - 1;
    damaged_v1_wrapper_bytes[last] ^= 0x01;
    let damaged_v1_wrapper = WrappedKey::decode_for(
        v1_record.envelope().content_descriptor(),
        &damaged_v1_wrapper_bytes,
    )
    .unwrap();
    let damaged_v1_envelope = v1_record
        .envelope()
        .with_wrapped_key(damaged_v1_wrapper)
        .unwrap();
    let mut damaged_v1_body = v1_record.ciphertext().to_vec();
    damaged_v1_body[0] ^= 0x01;
    let wrong_context = Context::for_row(
        "example-service",
        "private-record",
        b"account-99",
        b"record-17",
        "record-bytes-v1",
    )
    .unwrap();

    let v2_only_missing_key =
        keyring_with_policy("unrelated", &[("unrelated", 11)], FormatPolicy::V2Only);
    let v2_only_same_key = keyring_with_policy("old", &[("old", 7)], FormatPolicy::V2Only);
    assert_eq!(
        v2_only_missing_key
            .open(&context, v1_record.as_ref())
            .unwrap_err(),
        Error::LegacyFormatDisabled
    );
    assert_eq!(
        v2_only_same_key
            .open(&wrong_context, v1_record.as_ref())
            .unwrap_err(),
        Error::LegacyFormatDisabled
    );
    assert_eq!(
        v2_only_same_key
            .open(
                &context,
                SealedPayloadRef::new(&damaged_v1_envelope, v1_record.ciphertext()).unwrap(),
            )
            .unwrap_err(),
        Error::LegacyFormatDisabled
    );
    assert_eq!(
        v2_only_same_key
            .open(
                &context,
                SealedPayloadRef::new(v1_record.envelope(), &damaged_v1_body).unwrap(),
            )
            .unwrap_err(),
        Error::LegacyFormatDisabled
    );

    for (policy, expected_error) in [
        (
            FormatPolicy::MigrateReadV1SealV2,
            Error::LegacyFormatRequiresReseal,
        ),
        (FormatPolicy::V2Only, Error::LegacyFormatDisabled),
    ] {
        let missing_key_ring = keyring_with_policy("unrelated", &[("unrelated", 11)], policy);
        let same_key_ring = keyring_with_policy("old", &[("old", 7)], policy);
        assert_eq!(
            missing_key_ring
                .rewrap_envelope(&context, v1_record.envelope())
                .unwrap_err(),
            expected_error
        );
        assert_eq!(
            same_key_ring
                .rewrap_envelope(&context, &damaged_v1_envelope)
                .unwrap_err(),
            expected_error
        );
        assert_eq!(
            same_key_ring
                .rewrap(&wrong_context, &damaged_v1_envelope)
                .unwrap_err(),
            expected_error
        );
    }
}

#[test]
fn forged_wrapper_with_wrong_key_commitment_is_rejected_on_open_and_rewrap() {
    let context = row_context();
    let ring = keyring("primary", &[("primary", 7)]);
    let sealed = ring.seal(&context, b"committed payload").unwrap();

    let data_key = ring
        .unwrap_v2_data_key(&context, sealed.envelope())
        .unwrap();
    let DescriptorBody::V2 {
        payload_nonce,
        mut key_commitment,
    } = *sealed.envelope().content_descriptor().body()
    else {
        panic!("expected v2 descriptor");
    };
    key_commitment[0] ^= 0x80;
    let forged_descriptor = ContentDescriptor::new_v2(payload_nonce, key_commitment);
    let forged_wrapper = ring
        .wrap_v2_data_key(
            &context,
            &forged_descriptor,
            [0x66; WRAPPING_SALT_BYTES],
            [0x77; NONCE_BYTES],
            &data_key,
        )
        .unwrap();
    let forged_envelope = Envelope::from_parts(forged_descriptor, forged_wrapper).unwrap();

    assert_eq!(
        ring.open(
            &context,
            SealedPayloadRef::new(&forged_envelope, sealed.ciphertext()).unwrap(),
        )
        .unwrap_err(),
        Error::AuthenticationFailed
    );
    assert_eq!(
        ring.rewrap_envelope(&context, &forged_envelope)
            .unwrap_err(),
        Error::AuthenticationFailed
    );
    let rotating = keyring("new", &[("primary", 7), ("new", 9)]);
    assert_eq!(
        rotating
            .rewrap_envelope(&context, &forged_envelope)
            .unwrap_err(),
        Error::AuthenticationFailed
    );
}

#[test]
fn v2_randomness_exhaustion_fails_cleanly_at_every_draw_boundary() {
    let old = keyring("old", &[("old", 1)]);
    let rotating = keyring("new", &[("old", 1), ("new", 2)]);
    let context = row_context();

    for available in [
        0,
        SECRET_KEY_BYTES,
        SECRET_KEY_BYTES + NONCE_BYTES,
        SECRET_KEY_BYTES + NONCE_BYTES + WRAPPING_SALT_BYTES,
    ] {
        let mut random = FixedRandom::new(vec![0x42; available]);
        assert_eq!(
            old.seal_with_random(&context, b"payload", &mut random)
                .unwrap_err(),
            Error::RandomnessUnavailable
        );
        assert!(random.is_exhausted());
    }

    let sealed = old.seal(&context, b"payload").unwrap();
    for available in [0, WRAPPING_SALT_BYTES] {
        let mut random = FixedRandom::new(vec![0x33; available]);
        assert_eq!(
            rotating
                .rewrap_envelope_with_random(&context, sealed.envelope(), &mut random)
                .unwrap_err(),
            Error::RandomnessUnavailable
        );
        assert!(random.is_exhausted());
    }
}

#[test]
fn same_master_key_serves_v1_and_v2_concurrently_with_independent_wrapping_keys() {
    let context = row_context();
    let master = SecretKey::from_bytes([0x5a; SECRET_KEY_BYTES]);
    let v1_key = derive_v1_wrapping_key(&master, &context).unwrap();
    let v2_key_a = derive_v2_wrapping_key(&master, &[0x11; WRAPPING_SALT_BYTES], &context).unwrap();
    let v2_key_b = derive_v2_wrapping_key(&master, &[0x22; WRAPPING_SALT_BYTES], &context).unwrap();

    assert_ne!(&*v1_key, &*v2_key_a);
    assert_ne!(&*v2_key_a, &*v2_key_b);
}

#[test]
fn wrapping_hkdf_info_and_v2_aad_reserve_exact_capacity_for_maximum_labels() {
    let label = "x".repeat(crate::MAX_CONTEXT_LABEL_BYTES);
    let binding = vec![0x44; crate::MAX_BINDING_COMPONENT_BYTES];
    let context = Context::for_row(&label, &label, &binding, &binding, &label).unwrap();
    let max_id = KeyId::new(&"k".repeat(crate::MAX_KEY_ID_BYTES)).unwrap();
    let descriptor =
        ContentDescriptor::new_v2([0x11; NONCE_BYTES], [0x22; crate::KEY_COMMITMENT_BYTES]);

    for version in [crate::FORMAT_VERSION_V1, crate::FORMAT_VERSION_V2] {
        let info = primitives::wrapping_hkdf_info(version, &context);
        assert_eq!(info.len(), 10 + 2 * crate::MAX_CONTEXT_LABEL_BYTES);
        assert_eq!(
            info.capacity(),
            info.len(),
            "wrapping HKDF info must reserve exact capacity without reallocation"
        );
    }

    let aad = v2_wrapping_aad(&context, &descriptor, &max_id, &[0x33; WRAPPING_SALT_BYTES]);
    assert_eq!(
        aad.capacity(),
        aad.len(),
        "v2 wrapping AAD must reserve exact capacity without reallocation"
    );
}
