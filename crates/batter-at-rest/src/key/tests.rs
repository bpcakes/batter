use super::*;

fn key(byte: u8) -> SecretKey {
    SecretKey::from_bytes([byte; SECRET_KEY_BYTES])
}

#[test]
fn secret_keys_require_exact_length_and_have_redacted_debug() {
    assert_eq!(
        SecretKey::try_from_slice(b"").unwrap_err(),
        Error::InvalidSecretKey
    );
    assert_eq!(
        SecretKey::try_from_slice(&[7_u8; SECRET_KEY_BYTES - 1]).unwrap_err(),
        Error::InvalidSecretKey
    );
    assert_eq!(
        SecretKey::try_from_slice(&[7_u8; SECRET_KEY_BYTES + 1]).unwrap_err(),
        Error::InvalidSecretKey
    );

    let raw: [u8; SECRET_KEY_BYTES] =
        std::array::from_fn(|index| 0x40_u8.wrapping_add(index as u8));
    let from_slice = SecretKey::try_from_slice(&raw).unwrap();
    let from_array = SecretKey::from_bytes(raw);
    assert_eq!(from_slice.as_bytes(), &raw);
    assert_eq!(from_slice.as_bytes(), from_array.as_bytes());

    for secret in [key(7), from_slice, from_array] {
        let rendered = format!("{secret:?}");
        assert_eq!(rendered, "SecretKey(<redacted>)");
        assert!(!rendered.contains("64"));
        assert!(!rendered.contains("95"));
    }
}

#[test]
fn key_id_try_from_as_ref_and_case_sensitivity() {
    let from_try = KeyId::try_from("Primary-2026").unwrap();
    assert_eq!(from_try, KeyId::new("Primary-2026").unwrap());
    assert_eq!(AsRef::<str>::as_ref(&from_try), "Primary-2026");

    for rejected in ["", "has space", "slash/key"] {
        assert_eq!(KeyId::try_from(rejected).unwrap_err(), Error::InvalidKeyId);
    }

    let upper = KeyId::try_from("Key").unwrap();
    let lower = KeyId::try_from("key").unwrap();
    assert_ne!(upper, lower);

    let keyring = Keyring::new(
        upper.clone(),
        [(upper.clone(), key(1)), (lower.clone(), key(2))],
        FormatPolicy::V2Only,
    )
    .unwrap();
    assert_eq!(keyring.current_key_id(), &upper);
    assert_eq!(
        keyring.key(&upper).unwrap().as_bytes(),
        &[1; SECRET_KEY_BYTES]
    );
    assert_eq!(
        keyring.key(&lower).unwrap().as_bytes(),
        &[2; SECRET_KEY_BYTES]
    );

    let lower_only = Keyring::new(lower.clone(), [(lower, key(2))], FormatPolicy::V2Only).unwrap();
    assert_eq!(lower_only.key(&upper).unwrap_err(), Error::KeyUnavailable);
}

#[test]
fn key_ids_accept_only_bounded_safe_ascii() {
    for accepted in ["a", "PRIMARY-2026", "primary_2026.09:key-1"] {
        assert_eq!(KeyId::new(accepted).unwrap().as_str(), accepted);
    }

    for rejected in ["", "has space", "slash/key", "unicode-é", "line\nbreak"] {
        assert_eq!(KeyId::new(rejected).unwrap_err(), Error::InvalidKeyId);
    }
    assert_eq!(
        KeyId::new(&"x".repeat(MAX_KEY_ID_BYTES + 1)).unwrap_err(),
        Error::InvalidKeyId
    );
}

#[test]
fn keyring_rejects_empty_missing_current_and_duplicate_ids() {
    let current = KeyId::new("current").unwrap();
    assert_eq!(
        Keyring::new(current.clone(), [], FormatPolicy::V2Only).unwrap_err(),
        Error::CurrentKeyUnavailable
    );
    assert_eq!(
        Keyring::new(
            current.clone(),
            [(KeyId::new("old").unwrap(), key(1))],
            FormatPolicy::V2Only,
        )
        .unwrap_err(),
        Error::CurrentKeyUnavailable
    );
    assert_eq!(
        Keyring::new(
            current.clone(),
            [(current.clone(), key(1)), (current, key(2))],
            FormatPolicy::V2Only,
        )
        .unwrap_err(),
        Error::DuplicateKeyId
    );
}

#[test]
fn cloned_keyrings_share_long_lived_secret_ownership_and_preserve_policy() {
    let current = KeyId::new("current").unwrap();
    let keyring = Keyring::new(current.clone(), [(current, key(9))], FormatPolicy::V2Only).unwrap();
    let cloned = keyring.clone();

    assert!(Arc::ptr_eq(&keyring.keys, &cloned.keys));
    assert_eq!(keyring.current_key_id().as_str(), "current");
    assert_eq!(keyring.format_policy(), FormatPolicy::V2Only);
    assert_eq!(
        format!("{keyring:?}"),
        "Keyring { current_id: \"<redacted>\", key_count: 1, format_policy: V2Only }"
    );
}

#[test]
fn explicit_migration_policies_are_preserved_by_test_helpers() {
    let old = KeyId::new("old").unwrap();
    let new_id = KeyId::new("new").unwrap();
    for policy in [
        FormatPolicy::V2Only,
        FormatPolicy::MigrateReadV2SealV1,
        FormatPolicy::MigrateReadV1SealV2,
    ] {
        let keyring = Keyring::new(old.clone(), [(old.clone(), key(1))], policy).unwrap();
        assert_eq!(keyring.format_policy(), policy);
        let rotated = keyring.with_current_key_for_test(new_id.clone(), key(2));
        assert_eq!(rotated.format_policy(), policy);
        let retired = rotated.without_historical_key_for_test(&old);
        assert_eq!(retired.format_policy(), policy);
    }
}

#[test]
fn key_id_debug_does_not_echo_the_identifier() {
    let rendered = format!("{:?}", KeyId::new("sensitive-id").unwrap());
    assert_eq!(rendered, "KeyId(<redacted>)");
    assert!(!rendered.contains("sensitive-id"));
}
