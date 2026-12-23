use std::error::Error as StdError;

use super::*;
use crate::MacKey;

const ERROR_VARIANT_COUNT: usize = 17;

const fn error_metadata(error: Error) -> (usize, &'static str, &'static str) {
    match error {
        Error::InvalidSecretKey => (0, "invalid secret-key length", "InvalidSecretKey"),
        Error::InvalidMacKey => (1, "invalid MAC key or derivation input", "InvalidMacKey"),
        Error::InvalidKeyId => (2, "invalid key identifier", "InvalidKeyId"),
        Error::DuplicateKeyId => (3, "duplicate key identifier", "DuplicateKeyId"),
        Error::CurrentKeyUnavailable => (4, "current key is unavailable", "CurrentKeyUnavailable"),
        Error::KeyUnavailable => (5, "required key is unavailable", "KeyUnavailable"),
        Error::InvalidContext => (6, "invalid encryption context", "InvalidContext"),
        Error::PlaintextTooLarge => (
            7,
            "plaintext exceeds the supported limit",
            "PlaintextTooLarge",
        ),
        Error::MalformedEncoding => (8, "malformed at-rest encoding", "MalformedEncoding"),
        Error::UnsupportedVersion => (
            9,
            "unsupported at-rest format version",
            "UnsupportedVersion",
        ),
        Error::VersionMismatch => (
            10,
            "mismatched at-rest envelope component versions",
            "VersionMismatch",
        ),
        Error::LegacyFormatDisabled => (
            11,
            "legacy at-rest format version 1 is disabled",
            "LegacyFormatDisabled",
        ),
        Error::LegacyFormatRequiresReseal => (
            12,
            "legacy at-rest format version 1 requires open-and-reseal under the active policy",
            "LegacyFormatRequiresReseal",
        ),
        Error::TrailingData => (13, "trailing data after at-rest encoding", "TrailingData"),
        Error::AuthenticationFailed => {
            (14, "at-rest authentication failed", "AuthenticationFailed")
        }
        Error::RandomnessUnavailable => (
            15,
            "operating-system randomness is unavailable",
            "RandomnessUnavailable",
        ),
        Error::CryptographicFailure => (
            16,
            "at-rest cryptographic operation failed",
            "CryptographicFailure",
        ),
    }
}

pub(super) fn assert_value_free_error(error: Error, sensitive_values: &[&str]) -> usize {
    let (index, expected_display, expected_debug) = error_metadata(error);

    let display = error.to_string();
    let debug = format!("{error:?}");
    let pretty_debug = format!("{error:#?}");
    assert_eq!(display, expected_display);
    assert_eq!(debug, expected_debug);
    assert_eq!(pretty_debug, expected_debug);
    assert!(error.source().is_none());

    for sensitive in sensitive_values {
        assert!(
            !display.contains(sensitive),
            "Display leaked {sensitive}: {display}"
        );
        assert!(
            !debug.contains(sensitive),
            "Debug leaked {sensitive}: {debug}"
        );
    }
    index
}

fn assert_redacted_error(
    error: Error,
    sensitive_values: &[&str],
    seen: &mut [bool; ERROR_VARIANT_COUNT],
) {
    let index = assert_value_free_error(error, sensitive_values);
    seen[index] = true;
}

fn collect_real_errors() -> Vec<Error> {
    let source = keyring("sensitive-key-id", &[("sensitive-key-id", 7)]);
    let context = row_context();
    let sealed = source.seal(&context, b"sensitive-plaintext").unwrap();
    let wrong_context = Context::for_row(
        "example-service",
        "private-record",
        b"sensitive-owner",
        b"sensitive-resource",
        "record-bytes-v1",
    )
    .unwrap();
    let duplicate_id = key_id("sensitive-key-id");
    let mut unsupported_descriptor = sealed.envelope().content_descriptor().encode();
    unsupported_descriptor[0] = crate::FORMAT_VERSION_V2 + 1;
    let phase1 = keyring_with_policy(
        "sensitive-key-id",
        &[("sensitive-key-id", 7)],
        FormatPolicy::MigrateReadV2SealV1,
    );
    let phase2 = keyring_with_policy(
        "sensitive-key-id",
        &[("sensitive-key-id", 7)],
        FormatPolicy::MigrateReadV1SealV2,
    );
    let legacy_v1 = phase1.seal(&context, b"sensitive-plaintext").unwrap();
    let trailing_envelope = [
        sealed.envelope().encode().as_slice(),
        b"sensitive-trailing-bytes",
    ]
    .concat();
    let mac_key = MacKey::from_bytes([0x5a_u8; crate::MAC_BYTES]);

    vec![
        SecretKey::try_from_slice(b"sensitive-secret-key").unwrap_err(),
        MacKey::try_from_slice(b"sensitive-mac-key").unwrap_err(),
        MacKey::derive_hkdf(b"", Some(b"sensitive-salt"), b"sensitive-info").unwrap_err(),
        KeyId::new("sensitive/key/id").unwrap_err(),
        KeyId::try_from("sensitive/key/id").unwrap_err(),
        Keyring::new(
            duplicate_id.clone(),
            [
                (duplicate_id.clone(), SecretKey::from_bytes([1; 32])),
                (duplicate_id, SecretKey::from_bytes([2; 32])),
            ],
            FormatPolicy::V2Only,
        )
        .unwrap_err(),
        Keyring::new(
            key_id("sensitive-current-id"),
            [(key_id("other-id"), SecretKey::from_bytes([1; 32]))],
            FormatPolicy::V2Only,
        )
        .unwrap_err(),
        keyring("another", &[("another", 8)])
            .open(&context, sealed.as_ref())
            .unwrap_err(),
        Context::for_row(
            "Sensitive-Namespace",
            "purpose",
            b"sensitive-owner",
            b"sensitive-resource",
            "schema",
        )
        .unwrap_err(),
        // Real `seal` production of `PlaintextTooLarge` is checked in
        // `oversize_plaintext_and_randomness_failure_are_explicit` to avoid a
        // concurrent duplicate 64 MiB allocation.
        Error::PlaintextTooLarge,
        Envelope::decode(b"sensitive-malformed-encoding").unwrap_err(),
        ContentDescriptor::decode(&unsupported_descriptor).unwrap_err(),
        Envelope::from_parts(
            legacy_v1.envelope().content_descriptor().clone(),
            sealed.envelope().wrapped_key().clone(),
        )
        .unwrap_err(),
        source.open(&context, legacy_v1.as_ref()).unwrap_err(),
        phase2
            .rewrap_envelope(&context, legacy_v1.envelope())
            .unwrap_err(),
        Envelope::decode(&trailing_envelope).unwrap_err(),
        source.open(&wrong_context, sealed.as_ref()).unwrap_err(),
        mac_key
            .verify(b"sensitive-mac-message", b"sensitive-mac-tag")
            .unwrap_err(),
        source
            .seal_with_random(&context, b"sensitive-plaintext", &mut FailingRandom)
            .unwrap_err(),
        Error::CryptographicFailure,
    ]
}

#[test]
fn all_error_variants_and_real_error_paths_are_exhaustive_and_redacted() {
    let sensitive_values = [
        "sensitive-secret-key",
        "sensitive-mac-key",
        "sensitive-salt",
        "sensitive-info",
        "sensitive/key/id",
        "sensitive-key-id",
        "sensitive-current-id",
        "Sensitive-Namespace",
        "sensitive-owner",
        "sensitive-resource",
        "sensitive-plaintext",
        "sensitive-malformed-encoding",
        "sensitive-trailing-bytes",
        "sensitive-mac-message",
        "sensitive-mac-tag",
    ];
    let mut seen = [false; ERROR_VARIANT_COUNT];

    for error in collect_real_errors() {
        assert_redacted_error(error, &sensitive_values, &mut seen);
    }

    assert!(
        seen.iter().all(|&covered| covered),
        "every Error variant must be exercised by the exhaustive redaction test: {seen:?}"
    );
}
