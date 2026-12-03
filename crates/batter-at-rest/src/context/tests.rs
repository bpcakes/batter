use super::*;

#[test]
fn row_context_has_one_canonical_encoding() {
    let context = Context::for_row(
        "example-service",
        "private-record",
        b"owner-7",
        b"document-9",
        "record-bytes-v1",
    )
    .unwrap();

    let mut expected = vec![CONTEXT_CODEC_VERSION, ROW_BINDING];
    for component in [
        b"example-service".as_slice(),
        b"private-record",
        b"owner-7",
        b"document-9",
        b"record-bytes-v1",
    ] {
        expected.extend_from_slice(&(component.len() as u16).to_be_bytes());
        expected.extend_from_slice(component);
    }

    assert_eq!(context.encoded(), expected);
    assert_eq!(context.encoded.capacity(), expected.len());
    assert_eq!(context.namespace(), b"example-service");
    assert_eq!(context.purpose(), b"private-record");
}

#[test]
fn tenant_token_context_has_a_distinct_canonical_shape() {
    let context = Context::for_tenant_token(
        "example-service",
        "external-token",
        b"account-4",
        "token-v1",
    )
    .unwrap();

    let mut expected = vec![CONTEXT_CODEC_VERSION, TENANT_TOKEN_BINDING];
    for component in [
        b"example-service".as_slice(),
        b"external-token",
        b"account-4",
        b"token-v1",
    ] {
        expected.extend_from_slice(&(component.len() as u16).to_be_bytes());
        expected.extend_from_slice(component);
    }

    assert_eq!(context.encoded(), expected);
    assert_eq!(context.encoded.capacity(), expected.len());
    assert_eq!(context.namespace(), b"example-service");
    assert_eq!(context.purpose(), b"external-token");
}

#[test]
fn context_factories_reject_missing_oversized_and_noncanonical_components() {
    let oversized_label = "x".repeat(MAX_CONTEXT_LABEL_BYTES + 1);
    let oversized_binding = vec![0_u8; MAX_BINDING_COMPONENT_BYTES + 1];

    for result in [
        Context::for_row("", "purpose", b"owner", b"resource", "schema"),
        Context::for_row("NameSpace", "purpose", b"owner", b"resource", "schema"),
        Context::for_row("namespace", "has space", b"owner", b"resource", "schema"),
        Context::for_row(&oversized_label, "purpose", b"owner", b"resource", "schema"),
        Context::for_row("namespace", "purpose", b"", b"resource", "schema"),
        Context::for_row("namespace", "purpose", b"owner", b"", "schema"),
        Context::for_row(
            "namespace",
            "purpose",
            &oversized_binding,
            b"resource",
            "schema",
        ),
        Context::for_row("namespace", "purpose", b"owner", b"resource", "SCHEMA"),
    ] {
        assert_eq!(result.unwrap_err(), Error::InvalidContext);
    }

    assert_eq!(
        Context::for_tenant_token("namespace", "purpose", b"", "schema").unwrap_err(),
        Error::InvalidContext
    );

    for result in [
        Context::for_tenant_token("NameSpace", "purpose", b"tenant", "schema"),
        Context::for_tenant_token("namespace", "has space", b"tenant", "schema"),
        Context::for_tenant_token("namespace", "purpose", b"tenant", "SCHEMA"),
        Context::for_tenant_token(&oversized_label, "purpose", b"tenant", "schema"),
        Context::for_tenant_token("namespace", "purpose", &oversized_binding, "schema"),
    ] {
        assert_eq!(result.unwrap_err(), Error::InvalidContext);
    }
}

#[test]
fn debug_redacts_every_context_component() {
    let context = Context::for_row(
        "secret-namespace",
        "secret-purpose",
        b"secret-owner",
        b"secret-resource",
        "secret-schema",
    )
    .unwrap();
    let rendered = format!("{context:?}");

    assert_eq!(rendered, "Context(<redacted>)");
    for value in ["namespace", "purpose", "owner", "resource", "schema"] {
        assert!(!rendered.contains(value));
    }
}

#[test]
fn binary_and_nul_binding_components_are_preserved_and_framed() {
    let owner = b"\x00\xffowner\x80\x00";
    let resource = b"\xfe\x00resource\x00\xff";
    let row = Context::for_row(
        "example-service",
        "binary-record",
        owner,
        resource,
        "record-v1",
    )
    .unwrap();

    let mut expected_row = vec![CONTEXT_CODEC_VERSION, ROW_BINDING];
    for component in [
        b"example-service".as_slice(),
        b"binary-record",
        owner.as_slice(),
        resource.as_slice(),
        b"record-v1",
    ] {
        expected_row.extend_from_slice(&(component.len() as u16).to_be_bytes());
        expected_row.extend_from_slice(component);
    }
    assert_eq!(row.encoded(), expected_row);
    assert_eq!(row.encoded.capacity(), expected_row.len());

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
    assert_ne!(nul_left.encoded(), nul_right.encoded());

    let tenant = b"\x00\xfftenant\x80\x00";
    let token =
        Context::for_tenant_token("example-service", "binary-token", tenant, "token-v1").unwrap();
    let mut expected_token = vec![CONTEXT_CODEC_VERSION, TENANT_TOKEN_BINDING];
    for component in [
        b"example-service".as_slice(),
        b"binary-token",
        tenant.as_slice(),
        b"token-v1",
    ] {
        expected_token.extend_from_slice(&(component.len() as u16).to_be_bytes());
        expected_token.extend_from_slice(component);
    }
    assert_eq!(token.encoded(), expected_token);
    assert_eq!(token.encoded.capacity(), expected_token.len());

    for rendered in [format!("{row:?}"), format!("{token:?}")] {
        assert_eq!(rendered, "Context(<redacted>)");
        for sensitive in ["owner", "resource", "tenant", "255", "128"] {
            assert!(!rendered.contains(sensitive));
        }
    }
}

#[test]
fn maximum_length_binary_bindings_encode_all_bytes_without_truncation() {
    assert_eq!(MAX_BINDING_COMPONENT_BYTES, 128);
    assert_eq!(MAX_CONTEXT_LABEL_BYTES, 64);
    assert_eq!(MAX_CONTEXT_BYTES, 512);

    let mut max_owner: Vec<u8> = (0..MAX_BINDING_COMPONENT_BYTES)
        .map(|index| if index % 2 == 0 { 0x00 } else { 0xff })
        .collect();
    let mut max_resource: Vec<u8> = (0..MAX_BINDING_COMPONENT_BYTES)
        .map(|index| if index % 2 == 0 { 0xfe } else { 0x80 })
        .collect();
    max_owner[MAX_BINDING_COMPONENT_BYTES - 1] = 0xab;
    max_resource[MAX_BINDING_COMPONENT_BYTES - 1] = 0xcd;

    let max_row = Context::for_row(
        "example-service",
        "binary-record",
        &max_owner,
        &max_resource,
        "record-v1",
    )
    .unwrap();
    let mut expected_row = vec![CONTEXT_CODEC_VERSION, ROW_BINDING];
    for component in [
        b"example-service".as_slice(),
        b"binary-record",
        max_owner.as_slice(),
        max_resource.as_slice(),
        b"record-v1",
    ] {
        expected_row.extend_from_slice(&(component.len() as u16).to_be_bytes());
        expected_row.extend_from_slice(component);
    }
    assert_eq!(max_row.encoded(), expected_row);
    assert_eq!(max_row.encoded.capacity(), expected_row.len());

    let mut tail_mutated_owner = max_owner.clone();
    tail_mutated_owner[MAX_BINDING_COMPONENT_BYTES - 1] ^= 0x01;
    let mutated_owner_row = Context::for_row(
        "example-service",
        "binary-record",
        &tail_mutated_owner,
        &max_resource,
        "record-v1",
    )
    .unwrap();
    assert_ne!(max_row.encoded(), mutated_owner_row.encoded());

    let mut tail_mutated_resource = max_resource.clone();
    tail_mutated_resource[MAX_BINDING_COMPONENT_BYTES - 1] ^= 0x01;
    let mutated_resource_row = Context::for_row(
        "example-service",
        "binary-record",
        &max_owner,
        &tail_mutated_resource,
        "record-v1",
    )
    .unwrap();
    assert_ne!(max_row.encoded(), mutated_resource_row.encoded());

    let max_token =
        Context::for_tenant_token("example-service", "binary-token", &max_owner, "token-v1")
            .unwrap();
    let mut expected_token = vec![CONTEXT_CODEC_VERSION, TENANT_TOKEN_BINDING];
    for component in [
        b"example-service".as_slice(),
        b"binary-token",
        max_owner.as_slice(),
        b"token-v1",
    ] {
        expected_token.extend_from_slice(&(component.len() as u16).to_be_bytes());
        expected_token.extend_from_slice(component);
    }
    assert_eq!(max_token.encoded(), expected_token);
    assert_eq!(max_token.encoded.capacity(), expected_token.len());

    let mutated_token = Context::for_tenant_token(
        "example-service",
        "binary-token",
        &tail_mutated_owner,
        "token-v1",
    )
    .unwrap();
    assert_ne!(max_token.encoded(), mutated_token.encoded());
}
