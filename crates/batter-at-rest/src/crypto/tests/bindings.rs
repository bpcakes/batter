use super::*;

#[test]
fn every_row_context_component_is_authenticated() {
    let mismatches = [
        Context::for_row(
            "another",
            "private-record",
            b"account-42",
            b"record-17",
            "record-bytes-v1",
        )
        .unwrap(),
        Context::for_row(
            "example-service",
            "other-purpose",
            b"account-42",
            b"record-17",
            "record-bytes-v1",
        )
        .unwrap(),
        Context::for_row(
            "example-service",
            "private-record",
            b"account-43",
            b"record-17",
            "record-bytes-v1",
        )
        .unwrap(),
        Context::for_row(
            "example-service",
            "private-record",
            b"account-42",
            b"record-18",
            "record-bytes-v1",
        )
        .unwrap(),
        Context::for_row(
            "example-service",
            "private-record",
            b"account-42",
            b"record-17",
            "record-bytes-v2",
        )
        .unwrap(),
    ];

    for (policy, _) in SEALING_POLICIES {
        let keyring = keyring_with_policy("primary", &[("primary", 7)], policy);
        let sealed = keyring.seal(&row_context(), b"sensitive payload").unwrap();
        for mismatch in &mismatches {
            assert_eq!(
                keyring.open(mismatch, sealed.as_ref()).unwrap_err(),
                Error::AuthenticationFailed
            );
        }
    }
}

#[test]
fn tenant_token_binding_authenticates_tenant_and_schema_and_differs_from_row_binding() {
    let context = Context::for_tenant_token(
        "example-service",
        "external-token",
        b"account-42",
        "token-v1",
    )
    .unwrap();
    assert_eq!(context.encoded(), fixture_v1()["tenant_context"]);
    let mismatches = [
        Context::for_tenant_token("another", "external-token", b"account-42", "token-v1").unwrap(),
        Context::for_tenant_token(
            "example-service",
            "other-purpose",
            b"account-42",
            "token-v1",
        )
        .unwrap(),
        Context::for_tenant_token(
            "example-service",
            "external-token",
            b"account-43",
            "token-v1",
        )
        .unwrap(),
        Context::for_tenant_token(
            "example-service",
            "external-token",
            b"account-42",
            "token-v2",
        )
        .unwrap(),
        Context::for_row(
            "example-service",
            "external-token",
            b"account-42",
            b"token-row",
            "token-v1",
        )
        .unwrap(),
    ];

    for (policy, _) in SEALING_POLICIES {
        let keyring = keyring_with_policy("primary", &[("primary", 7)], policy);
        let sealed = keyring.seal(&context, b"bearer-token").unwrap();
        assert_eq!(
            keyring.open(&context, sealed.as_ref()).unwrap().as_slice(),
            b"bearer-token"
        );
        for mismatch in &mismatches {
            assert_eq!(
                keyring.open(mismatch, sealed.as_ref()).unwrap_err(),
                Error::AuthenticationFailed
            );
        }
    }
}

#[test]
fn wrapper_key_id_substitution_fails_even_when_both_ids_have_identical_key_bytes() {
    let context = row_context();
    for (policy, _) in SEALING_POLICIES {
        let keyring = keyring_with_policy("primary", &[("primary", 7), ("another", 7)], policy);
        let sealed = keyring.seal(&context, b"payload").unwrap();
        let mut wrapped_bytes = sealed.envelope().wrapped_key().encode();
        assert_eq!(wrapped_bytes[0], 7);
        wrapped_bytes[1..8].copy_from_slice(b"another");
        let substituted =
            WrappedKey::decode_for(sealed.envelope().content_descriptor(), &wrapped_bytes).unwrap();
        let substituted_envelope = sealed.envelope().with_wrapped_key(substituted).unwrap();

        assert_eq!(
            keyring
                .open(
                    &context,
                    SealedPayloadRef::new(&substituted_envelope, sealed.ciphertext()).unwrap(),
                )
                .unwrap_err(),
            Error::AuthenticationFailed
        );
    }
}

#[test]
fn binary_and_nul_context_bindings_authenticate_without_boundary_collisions() {
    let row = Context::for_row(
        "example-service",
        "binary-record",
        b"\x00\xffowner\x80\x00",
        b"\xfe\x00resource\x00\xff",
        "record-v1",
    )
    .unwrap();
    let row_flipped = Context::for_row(
        "example-service",
        "binary-record",
        b"\x00\xfeowner\x80\x00",
        b"\xfe\x00resource\x00\xff",
        "record-v1",
    )
    .unwrap();
    let nul_left = Context::for_row(
        "example-service",
        "binary-record",
        b"a\x00",
        b"b",
        "record-v1",
    )
    .unwrap();
    let nul_right = Context::for_row(
        "example-service",
        "binary-record",
        b"a",
        b"\x00b",
        "record-v1",
    )
    .unwrap();
    let token = Context::for_tenant_token(
        "example-service",
        "binary-token",
        b"\x00\xfftenant\x80\x00",
        "token-v1",
    )
    .unwrap();
    let token_flipped = Context::for_tenant_token(
        "example-service",
        "binary-token",
        b"\x00\xfftenant\x81\x00",
        "token-v1",
    )
    .unwrap();

    for (policy, _) in SEALING_POLICIES {
        let keyring = keyring_with_policy("primary", &[("primary", 7)], policy);
        let sealed_row = keyring.seal(&row, b"binary-row-payload").unwrap();
        assert_eq!(
            keyring.open(&row, sealed_row.as_ref()).unwrap().as_slice(),
            b"binary-row-payload"
        );
        assert_eq!(
            keyring.open(&row_flipped, sealed_row.as_ref()).unwrap_err(),
            Error::AuthenticationFailed
        );

        let sealed_left = keyring.seal(&nul_left, b"nul-boundary").unwrap();
        assert_eq!(
            keyring.open(&nul_right, sealed_left.as_ref()).unwrap_err(),
            Error::AuthenticationFailed
        );

        let sealed_token = keyring.seal(&token, b"binary-token-payload").unwrap();
        assert_eq!(
            keyring
                .open(&token, sealed_token.as_ref())
                .unwrap()
                .as_slice(),
            b"binary-token-payload"
        );
        assert_eq!(
            keyring
                .open(&token_flipped, sealed_token.as_ref())
                .unwrap_err(),
            Error::AuthenticationFailed
        );
    }
}

#[test]
fn key_id_case_sensitivity_is_enforced_during_open_and_wrapping_aad() {
    let context = row_context();
    for (policy, _) in SEALING_POLICIES {
        let mixed_distinct = keyring_with_policy("Key", &[("Key", 7), ("key", 8)], policy);
        let lower_only = keyring_with_policy("key", &[("key", 7)], policy);
        let sealed = mixed_distinct.seal(&context, b"case-sensitive").unwrap();

        assert_eq!(
            mixed_distinct
                .open(&context, sealed.as_ref())
                .unwrap()
                .as_slice(),
            b"case-sensitive"
        );
        assert_eq!(
            lower_only.open(&context, sealed.as_ref()).unwrap_err(),
            Error::KeyUnavailable
        );

        let mixed_same_bytes = keyring_with_policy("Key", &[("Key", 7), ("key", 7)], policy);
        let mut wrapped_bytes = sealed.envelope().wrapped_key().encode();
        assert_eq!(wrapped_bytes[0], 3);
        assert_eq!(&wrapped_bytes[1..4], b"Key");
        wrapped_bytes[1..4].copy_from_slice(b"key");
        let substituted =
            WrappedKey::decode_for(sealed.envelope().content_descriptor(), &wrapped_bytes).unwrap();
        let substituted_envelope = sealed.envelope().with_wrapped_key(substituted).unwrap();
        assert_eq!(
            mixed_same_bytes
                .open(
                    &context,
                    SealedPayloadRef::new(&substituted_envelope, sealed.ciphertext()).unwrap(),
                )
                .unwrap_err(),
            Error::AuthenticationFailed
        );
    }
}
