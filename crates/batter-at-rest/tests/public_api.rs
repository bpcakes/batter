//! Exercises the public API as an external consumer of the crate.

use batter_at_rest::{
    BorrowedSealedPayload, ContentDescriptor, Context, Envelope, Error, FormatPolicy,
    FormatVersion, KeyId, Keyring, MAC_BYTES, MAC_SHA384_BYTES, MAC_SHA512_BYTES,
    MAX_ENVELOPE_BYTES, MacKey, MacKeySha384, MacKeySha512, SealedPayload, SealedPayloadRef,
    SecretKey, TAG_BYTES, WrappedKey, constant_time_eq,
};

const FIXTURE_V1: &str = include_str!("fixtures/envelope-v1.txt");
const FIXTURE_V2: &str = include_str!("fixtures/envelope-v2.txt");

fn fixture_bytes(source: &str, name: &str) -> Vec<u8> {
    let hex = source
        .lines()
        .filter_map(|line| line.split_once('='))
        .find_map(|(key, value)| (key == name).then_some(value))
        .expect("fixture field is present");
    hex.as_bytes()
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| {
            let digits = std::str::from_utf8(pair).expect("fixture hex digits are ASCII");
            u8::from_str_radix(digits, 16).expect("fixture byte has two hex digits")
        })
        .collect()
}

fn assert_split_rotation_opens(
    keyring: &Keyring,
    context: &Context,
    descriptor_bytes: &[u8],
    envelope: &Envelope,
    body: &[u8],
) -> Result<(), Error> {
    let descriptor = ContentDescriptor::decode(descriptor_bytes)?;
    let wrapper = WrappedKey::decode_for(&descriptor, &envelope.wrapped_key().encode())?;
    let reconstructed = Envelope::from_parts(descriptor, wrapper)?;
    assert_eq!(
        reconstructed, *envelope,
        "decoding the split fields must reconstruct the rotated envelope"
    );
    assert_eq!(
        keyring
            .open(context, SealedPayloadRef::new(&reconstructed, body)?)?
            .as_slice(),
        b"portable secret",
        "the reconstructed envelope must open the original body"
    );
    Ok(())
}

#[test]
fn independent_consumer_can_persist_open_rewrap_and_verify_stable_macs() -> Result<(), Error> {
    assert_eq!(MAX_ENVELOPE_BYTES, 384);
    let old_key_id = KeyId::new("wrapping-2025")?;
    let old_keyring = Keyring::new(
        old_key_id.clone(),
        [(old_key_id.clone(), SecretKey::from_bytes([7_u8; 32]))],
        FormatPolicy::V2Only,
    )?;
    let context = Context::for_row(
        "example",
        "private-record",
        b"account-42",
        b"record-17",
        "record-bytes-v1",
    )?;

    let sealed = old_keyring.seal(&context, b"portable secret")?;
    assert_eq!(
        sealed.envelope().content_descriptor().format_version(),
        FormatVersion::V2
    );
    let stored_bytes = sealed.encode();
    let stored = SealedPayload::decode(&stored_bytes)?;
    let borrowed = BorrowedSealedPayload::decode(&stored_bytes)?;
    let body_offset = stored_bytes.len() - sealed.ciphertext().len();
    assert_eq!(borrowed.ciphertext().len(), sealed.ciphertext().len());
    assert!(std::ptr::eq(
        borrowed.ciphertext().as_ptr(),
        stored_bytes[body_offset..].as_ptr()
    ));
    assert_eq!(borrowed.envelope(), stored.envelope());
    assert_eq!(
        old_keyring.open(&context, borrowed.as_ref())?.as_slice(),
        b"portable secret"
    );
    let opened = old_keyring.open(&context, stored.as_ref())?;
    assert_eq!(opened.as_slice(), b"portable secret");

    let stored_header = stored.envelope().encode();
    let split_envelope = Envelope::decode(&stored_header)?;
    let split_storage = SealedPayloadRef::new(&split_envelope, stored.ciphertext())?;
    let opened_from_split_storage = old_keyring.open(&context, split_storage)?;
    assert_eq!(opened_from_split_storage.as_slice(), b"portable secret");

    let wrong_owner = Context::for_row(
        "example",
        "private-record",
        b"account-99",
        b"record-17",
        "record-bytes-v1",
    )?;
    assert_eq!(
        old_keyring.open(&wrong_owner, stored.as_ref()).err(),
        Some(Error::AuthenticationFailed)
    );

    let descriptor_before = stored.envelope().content_descriptor().encode();
    let body_before = stored.ciphertext().to_vec();
    let new_key_id = KeyId::new("wrapping-2026")?;
    let rotation_keyring = Keyring::new(
        new_key_id.clone(),
        [
            (old_key_id.clone(), SecretKey::from_bytes([7_u8; 32])),
            (new_key_id.clone(), SecretKey::from_bytes([19_u8; 32])),
        ],
        FormatPolicy::V2Only,
    )?;
    let rotated_envelope = rotation_keyring.rewrap_envelope(&context, stored.envelope())?;
    assert_eq!(rotated_envelope.wrapped_key().key_id(), &new_key_id);
    assert_eq!(
        rotated_envelope.content_descriptor().encode(),
        descriptor_before
    );
    let persisted_header = rotated_envelope.encode();
    let rotated = SealedPayload::decode(
        &SealedPayload::from_parts(rotated_envelope, body_before.clone())?.encode(),
    )?;
    assert_eq!(rotated.ciphertext(), body_before);
    assert_eq!(rotated.envelope().encode(), persisted_header);
    let new_only_keyring = Keyring::new(
        new_key_id.clone(),
        [(new_key_id, SecretKey::from_bytes([19_u8; 32]))],
        FormatPolicy::V2Only,
    )?;
    let opened_after_rotation = new_only_keyring.open(&context, rotated.as_ref())?;
    assert_eq!(opened_after_rotation.as_slice(), b"portable secret");
    let old_only_keyring = Keyring::new(
        old_key_id.clone(),
        [(old_key_id, SecretKey::from_bytes([7_u8; 32]))],
        FormatPolicy::V2Only,
    )?;
    assert_eq!(
        old_only_keyring.open(&context, rotated.as_ref()).err(),
        Some(Error::KeyUnavailable)
    );

    assert_split_rotation_opens(
        &new_only_keyring,
        &context,
        &descriptor_before,
        rotated.envelope(),
        &body_before,
    )?;

    Ok(())
}

#[test]
fn independent_consumer_can_sign_and_verify_all_stable_mac_variants() -> Result<(), Error> {
    let identity_mac = MacKey::from_bytes([41_u8; 32]);
    let identity_mac_384 = MacKeySha384::from_bytes([42_u8; MAC_SHA384_BYTES]);
    let identity_mac_512 = MacKeySha512::from_bytes([43_u8; MAC_SHA512_BYTES]);
    let identity = b"\x00\x00\x00\x0aaccount-42\x00\x00\x00\x09record-17";

    let stable_tag = identity_mac.sign(identity);
    let stable_tag_384 = identity_mac_384.sign(identity);
    let stable_tag_512 = identity_mac_512.sign(identity);

    assert_eq!(identity_mac.sign(identity), stable_tag);
    identity_mac.verify(identity, &stable_tag)?;
    assert_eq!(
        identity_mac.verify(b"different-record", &stable_tag),
        Err(Error::AuthenticationFailed)
    );
    identity_mac_384.verify(identity, &stable_tag_384)?;
    assert_eq!(
        identity_mac_384.verify(b"different-record", &stable_tag_384),
        Err(Error::AuthenticationFailed)
    );
    identity_mac_512.verify(identity, &stable_tag_512)?;
    assert_eq!(
        identity_mac_512.verify(b"different-record", &stable_tag_512),
        Err(Error::AuthenticationFailed)
    );
    Ok(())
}

#[test]
fn empty_plaintext_opens_from_both_composite_decoders() -> Result<(), Error> {
    let key_id = KeyId::new("primary")?;
    let keyring = Keyring::new(
        key_id.clone(),
        [(key_id, SecretKey::from_bytes([7_u8; 32]))],
        FormatPolicy::V2Only,
    )?;
    let context = Context::for_row(
        "example",
        "private-record",
        b"account-42",
        b"record-17",
        "record-bytes-v1",
    )?;
    let encoded = keyring.seal(&context, b"")?.encode();
    let borrowed = BorrowedSealedPayload::decode(&encoded)?;
    let owned = SealedPayload::decode(&encoded)?;
    assert_eq!(borrowed.ciphertext().len(), TAG_BYTES);
    assert_eq!(owned.ciphertext().len(), TAG_BYTES);
    assert_eq!(keyring.open(&context, borrowed.as_ref())?.as_slice(), b"");
    assert_eq!(keyring.open(&context, owned.as_ref())?.as_slice(), b"");
    Ok(())
}

#[test]
fn independent_v2_fixture_opens_and_rejects_tampering() -> Result<(), Error> {
    let encoded = fixture_bytes(FIXTURE_V2, "sealed_payload");
    let expected_body = fixture_bytes(FIXTURE_V2, "body");
    let expected_plaintext = fixture_bytes(FIXTURE_V2, "plaintext");
    let key_id = KeyId::try_from("primary-2026")?;
    assert_eq!(key_id.as_ref(), "primary-2026");
    let master_key = SecretKey::try_from_slice(&fixture_bytes(FIXTURE_V2, "master_key"))?;
    let keyring = Keyring::new(key_id.clone(), [(key_id, master_key)], FormatPolicy::V2Only)?;
    let context = Context::for_row(
        "example-service",
        "private-record",
        b"account-42",
        b"record-17",
        "record-bytes-v1",
    )?;

    let borrowed = BorrowedSealedPayload::decode(&encoded)?;
    let owned = SealedPayload::decode(&encoded)?;
    assert_eq!(
        borrowed.envelope().content_descriptor().format_version(),
        FormatVersion::V2
    );
    assert_eq!(
        borrowed.envelope().content_descriptor().payload_nonce(),
        fixture_bytes(FIXTURE_V2, "payload_nonce").as_slice()
    );
    let body_offset = encoded.len() - expected_body.len();
    assert!(expected_body.len() > TAG_BYTES);
    assert_eq!(borrowed.ciphertext(), expected_body);
    assert_eq!(borrowed.envelope(), owned.envelope());
    assert!(std::ptr::eq(
        borrowed.ciphertext().as_ptr(),
        encoded[body_offset..].as_ptr()
    ));
    assert_eq!(
        keyring.open(&context, borrowed.as_ref())?.as_slice(),
        expected_plaintext
    );
    assert_eq!(
        keyring.open(&context, owned.as_ref())?.as_slice(),
        expected_plaintext
    );

    for offset in [body_offset, encoded.len() - 1] {
        let mut tampered = encoded.clone();
        tampered[offset] ^= 1;
        let borrowed_tampered = BorrowedSealedPayload::decode(&tampered)?;
        let owned_tampered = SealedPayload::decode(&tampered)?;
        for view in [borrowed_tampered.as_ref(), owned_tampered.as_ref()] {
            assert_eq!(
                keyring.open(&context, view).err(),
                Some(Error::AuthenticationFailed)
            );
        }
    }
    let wrong_context = Context::for_row(
        "example-service",
        "private-record",
        b"different-owner",
        b"record-17",
        "record-bytes-v1",
    )?;
    assert_eq!(
        keyring.open(&wrong_context, borrowed.as_ref()).err(),
        Some(Error::AuthenticationFailed)
    );
    let missing_id = KeyId::new("unrelated-key")?;
    let missing_keyring = Keyring::new(
        missing_id.clone(),
        [(missing_id, SecretKey::from_bytes([9_u8; 32]))],
        FormatPolicy::V2Only,
    )?;
    assert_eq!(
        missing_keyring.open(&context, borrowed.as_ref()).err(),
        Some(Error::KeyUnavailable)
    );
    Ok(())
}

#[test]
fn independent_v1_fixture_migrates_through_three_rollout_phases() -> Result<(), Error> {
    let encoded_v1 = fixture_bytes(FIXTURE_V1, "sealed_payload");
    let expected_plaintext = fixture_bytes(FIXTURE_V1, "plaintext");
    let key_id = KeyId::new("primary-2026")?;
    let master_bytes = fixture_bytes(FIXTURE_V1, "master_key");
    let context = Context::for_row(
        "example-service",
        "private-record",
        b"account-42",
        b"record-17",
        "record-bytes-v1",
    )?;

    let decoded_v1 = BorrowedSealedPayload::decode(&encoded_v1)?;
    assert_eq!(
        decoded_v1.envelope().content_descriptor().format_version(),
        FormatVersion::V1
    );

    // Phase 1: readers accept v1 + v2 while continuing to seal v1.
    let phase1 = Keyring::new(
        key_id.clone(),
        [(key_id.clone(), SecretKey::try_from_slice(&master_bytes)?)],
        FormatPolicy::MigrateReadV2SealV1,
    )?;
    assert_eq!(
        phase1.open(&context, decoded_v1.as_ref())?.as_slice(),
        expected_plaintext
    );
    let still_v1 = phase1.seal(&context, b"phase1 write")?;
    assert_eq!(
        still_v1.envelope().content_descriptor().format_version(),
        FormatVersion::V1
    );

    // Phase 2: writers emit v2 and reseal v1 -> v2; v1 rewrap is rejected.
    let phase2 = Keyring::new(
        key_id.clone(),
        [(key_id.clone(), SecretKey::try_from_slice(&master_bytes)?)],
        FormatPolicy::MigrateReadV1SealV2,
    )?;
    assert_eq!(
        phase2
            .rewrap_envelope(&context, decoded_v1.envelope())
            .err(),
        Some(Error::LegacyFormatRequiresReseal)
    );
    let body_offset = encoded_v1.len() - decoded_v1.ciphertext().len();
    for offset in [body_offset, encoded_v1.len() - 1] {
        let mut tampered = encoded_v1.clone();
        tampered[offset] ^= 1;
        let borrowed_tampered = BorrowedSealedPayload::decode(&tampered)?;
        assert_eq!(
            phase2.open(&context, borrowed_tampered.as_ref()).err(),
            Some(Error::AuthenticationFailed)
        );
    }
    let plaintext = phase2.open(&context, decoded_v1.as_ref())?;
    let resealed_v2 = phase2.seal(&context, &plaintext)?;
    assert_eq!(
        resealed_v2.envelope().content_descriptor().format_version(),
        FormatVersion::V2
    );

    // Phase 3: default V2Only opens resealed v2 and rejects legacy v1.
    let phase3 = Keyring::new(
        key_id.clone(),
        [(key_id, SecretKey::try_from_slice(&master_bytes)?)],
        FormatPolicy::V2Only,
    )?;
    assert_eq!(
        phase3.open(&context, decoded_v1.as_ref()).err(),
        Some(Error::LegacyFormatDisabled)
    );
    assert_eq!(
        phase3.open(&context, resealed_v2.as_ref())?.as_slice(),
        expected_plaintext
    );
    Ok(())
}

#[test]
fn independent_consumer_can_compare_fixed_length_digests_without_a_key() {
    let expected = [0x9e_u8; 32];
    let matching = [0x9e_u8; 32];
    let mut first_byte_mismatch = expected;
    first_byte_mismatch[0] ^= 0x01;
    let mut last_byte_mismatch = expected;
    last_byte_mismatch[31] ^= 0x01;

    assert!(constant_time_eq(&expected, &matching));
    assert!(!constant_time_eq(&expected, &first_byte_mismatch));
    assert!(!constant_time_eq(&expected, &last_byte_mismatch));
    assert!(!constant_time_eq(&expected, &expected[..31]));
    assert!(!constant_time_eq(&expected[..31], &expected));
    assert!(constant_time_eq(b"", b""));
    assert!(!constant_time_eq(b"", &expected));
}

#[test]
fn independent_consumer_derives_mac_key_and_frames_segments() -> Result<(), Error> {
    assert_eq!(
        MacKey::derive_hkdf(b"", None, b"").err(),
        Some(Error::InvalidMacKey)
    );
    assert_eq!(
        MacKey::derive_hkdf(b"", Some(b"salt"), b"info").err(),
        Some(Error::InvalidMacKey)
    );

    let ikm = [0x3c_u8; 32];
    let identity_key = MacKey::derive_hkdf(&ikm, Some(b"example-salt"), b"identity:v1")?;
    let other_purpose_key = MacKey::derive_hkdf(&ikm, Some(b"example-salt"), b"identity:v2")?;
    let unsalted_key = MacKey::derive_hkdf(&ikm, None, b"")?;

    let owner = b"account-42";
    let resource = b"record-17";
    let owner_len = u32::try_from(owner.len())
        .expect("owner length fits u32")
        .to_be_bytes();
    let resource_len = u32::try_from(resource.len())
        .expect("resource length fits u32")
        .to_be_bytes();
    let framed = [
        owner_len.as_slice(),
        owner.as_slice(),
        resource_len.as_slice(),
        resource.as_slice(),
    ];

    let tag = identity_key.sign_segments(framed);
    assert_eq!(
        tag,
        identity_key.sign(b"\x00\x00\x00\x0aaccount-42\x00\x00\x00\x09record-17"),
        "length-prefixed segments must match the canonical concatenated bytes"
    );
    identity_key.verify_segments(framed, &tag)?;
    assert_eq!(
        identity_key.verify_segments(
            [
                9_u32.to_be_bytes().as_slice(),
                b"account-4",
                10_u32.to_be_bytes().as_slice(),
                b"2record-17",
            ],
            &tag,
        ),
        Err(Error::AuthenticationFailed)
    );
    assert_eq!(
        other_purpose_key.verify_segments(framed, &tag),
        Err(Error::AuthenticationFailed)
    );
    let unsalted_tag = unsalted_key.sign_segments(framed);
    unsalted_key.verify_segments(framed, &unsalted_tag)?;
    assert_eq!(
        unsalted_key.verify_segments(framed, &tag),
        Err(Error::AuthenticationFailed)
    );
    Ok(())
}

#[test]
fn independent_consumer_verifies_node_mac_fixture_and_slice_import() -> Result<(), Error> {
    let raw_key = fixture_bytes(FIXTURE_V1, "mac_key");
    let message = fixture_bytes(FIXTURE_V1, "mac_message");
    let expected_tag = fixture_bytes(FIXTURE_V1, "mac_tag");
    let key = MacKey::try_from_slice(&raw_key)?;
    assert_eq!(key.sign(&message).as_slice(), expected_tag.as_slice());
    key.verify(&message, &expected_tag)?;

    let mut tail_mutated_key = raw_key;
    tail_mutated_key[MAC_BYTES - 1] ^= 0x01;
    assert_eq!(
        MacKey::try_from_slice(&tail_mutated_key)?.verify(&message, &expected_tag),
        Err(Error::AuthenticationFailed)
    );
    let mut flipped_tag = expected_tag.clone();
    flipped_tag[MAC_BYTES - 1] ^= 0x01;
    let mut oversized_tag = expected_tag;
    oversized_tag.push(0);
    for bad_tag in [b"".as_slice(), &flipped_tag, &oversized_tag] {
        assert_eq!(
            key.verify(&message, bad_tag),
            Err(Error::AuthenticationFailed)
        );
    }

    let ikm = fixture_bytes(FIXTURE_V1, "mac_hkdf_ikm");
    let salt = fixture_bytes(FIXTURE_V1, "mac_hkdf_salt");
    let info = fixture_bytes(FIXTURE_V1, "mac_hkdf_info");
    let salted = MacKey::derive_hkdf(&ikm, Some(&salt), &info)?;
    let unsalted = MacKey::derive_hkdf(&ikm, None, &info)?;
    let expected_salted_tag = fixture_bytes(FIXTURE_V1, "mac_hkdf_tag");
    let expected_unsalted_tag = fixture_bytes(FIXTURE_V1, "mac_hkdf_unsalted_tag");
    assert_eq!(
        salted.sign(&message).as_slice(),
        expected_salted_tag.as_slice()
    );
    assert_eq!(
        unsalted.sign(&message).as_slice(),
        expected_unsalted_tag.as_slice()
    );
    salted.verify(&message, &expected_salted_tag)?;
    unsalted.verify(&message, &expected_unsalted_tag)?;
    assert_eq!(
        MacKey::derive_hkdf(&ikm, None, b"")?.verify(&message, &expected_unsalted_tag),
        Err(Error::AuthenticationFailed)
    );
    Ok(())
}
