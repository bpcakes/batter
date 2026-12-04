use super::*;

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
        MacKey::derive_hkdf(&ikm, None, &info).expect("unsalted HKDF fixture key must derive");
    let unsalted_empty = MacKey::derive_hkdf(&ikm, Some(b""), &info)
        .expect("empty-salt HKDF fixture key must derive");
    let unsalted_empty_info =
        MacKey::derive_hkdf(&ikm, None, b"").expect("unsalted empty-info HKDF key must derive");

    let split = message.len() / 2;
    let segments = [&message[..split], b"", &message[split..]];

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
        unsalted_empty_info.verify(&message, &expected_unsalted_tag),
        Err(Error::AuthenticationFailed)
    );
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
