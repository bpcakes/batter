use std::collections::BTreeMap;

use hkdf::Hkdf;
use sha2::{Sha256, Sha384};

use super::*;
use crate::{BorrowedSealedPayload, FormatVersion, KeyId, SecretKey, TAG_BYTES};

mod bindings;
mod errors;
mod fixed_buffers;
mod rewrap;
mod v2;
mod vectors;

const FIXTURE_V1: &str = include_str!("../../tests/fixtures/envelope-v1.txt");
const FIXTURE_V2: &str = include_str!("../../tests/fixtures/envelope-v2.txt");

fn key_id(value: &str) -> KeyId {
    KeyId::new(value).unwrap()
}

fn keyring(current: &str, entries: &[(&str, u8)]) -> Keyring {
    keyring_with_policy(current, entries, FormatPolicy::V2Only)
}

fn keyring_with_policy(current: &str, entries: &[(&str, u8)], policy: FormatPolicy) -> Keyring {
    Keyring::new(
        key_id(current),
        entries
            .iter()
            .map(|(id, byte)| (key_id(id), SecretKey::from_bytes([*byte; SECRET_KEY_BYTES]))),
        policy,
    )
    .unwrap()
}

fn row_context() -> Context {
    Context::for_row(
        "example-service",
        "private-record",
        b"account-42",
        b"record-17",
        "record-bytes-v1",
    )
    .unwrap()
}

const SEALING_POLICIES: [(FormatPolicy, FormatVersion); 2] = [
    (FormatPolicy::MigrateReadV2SealV1, FormatVersion::V1),
    (FormatPolicy::V2Only, FormatVersion::V2),
];

#[test]
fn seal_open_round_trip_empty_and_nonempty_plaintext_with_fresh_randomness() {
    let context = row_context();

    for (policy, expected_version) in SEALING_POLICIES {
        let keyring = keyring_with_policy("primary", &[("primary", 7)], policy);
        for plaintext in [b"".as_slice(), b"sensitive payload".as_slice()] {
            let first = keyring.seal(&context, plaintext).unwrap();
            let second = keyring.seal(&context, plaintext).unwrap();

            assert_eq!(
                first.envelope().content_descriptor().format_version(),
                expected_version
            );
            assert_ne!(first.encode(), second.encode());
            assert_eq!(
                keyring.open(&context, first.as_ref()).unwrap().as_slice(),
                plaintext
            );
            assert_eq!(
                keyring.open(&context, second.as_ref()).unwrap().as_slice(),
                plaintext
            );
        }
    }
}

#[test]
fn wrong_and_unavailable_master_keys_fail_without_plaintext() {
    let context = row_context();
    for (policy, _) in SEALING_POLICIES {
        let original = keyring_with_policy("primary", &[("primary", 7)], policy);
        let sealed = original.seal(&context, b"sensitive payload").unwrap();

        assert_eq!(
            keyring_with_policy("primary", &[("primary", 8)], policy)
                .open(&context, sealed.as_ref())
                .unwrap_err(),
            Error::AuthenticationFailed
        );
        assert_eq!(
            keyring_with_policy("replacement", &[("replacement", 9)], policy)
                .open(&context, sealed.as_ref())
                .unwrap_err(),
            Error::KeyUnavailable
        );
    }
}

#[test]
fn descriptor_wrapper_and_body_substitution_or_tampering_is_rejected() {
    let context = row_context();
    for (policy, version) in SEALING_POLICIES {
        let keyring = keyring_with_policy("primary", &[("primary", 7)], policy);
        let first = keyring.seal(&context, b"first payload").unwrap();
        let second = keyring.seal(&context, b"second payload").unwrap();

        let descriptor_swap = Envelope::from_parts(
            second.envelope().content_descriptor().clone(),
            first.envelope().wrapped_key().clone(),
        )
        .unwrap();
        assert_eq!(
            keyring
                .open(
                    &context,
                    SealedPayloadRef::new(&descriptor_swap, first.ciphertext()).unwrap(),
                )
                .unwrap_err(),
            Error::AuthenticationFailed
        );

        let wrapper_swap = Envelope::from_parts(
            first.envelope().content_descriptor().clone(),
            second.envelope().wrapped_key().clone(),
        )
        .unwrap();
        assert_eq!(
            keyring
                .open(
                    &context,
                    SealedPayloadRef::new(&wrapper_swap, first.ciphertext()).unwrap(),
                )
                .unwrap_err(),
            Error::AuthenticationFailed
        );
        assert_eq!(
            keyring
                .open(
                    &context,
                    SealedPayloadRef::new(first.envelope(), second.ciphertext()).unwrap(),
                )
                .unwrap_err(),
            Error::AuthenticationFailed
        );

        let descriptor_offsets: &[usize] = match version {
            FormatVersion::V1 => &[2],
            FormatVersion::V2 => &[2, 15],
        };
        for &offset in descriptor_offsets {
            let mut descriptor_bytes = first.envelope().content_descriptor().encode();
            descriptor_bytes[offset] ^= 1;
            let tampered_descriptor = ContentDescriptor::decode(&descriptor_bytes).unwrap();
            let tampered_envelope =
                Envelope::from_parts(tampered_descriptor, first.envelope().wrapped_key().clone())
                    .unwrap();
            assert_eq!(
                keyring
                    .open(
                        &context,
                        SealedPayloadRef::new(&tampered_envelope, first.ciphertext()).unwrap(),
                    )
                    .unwrap_err(),
                Error::AuthenticationFailed
            );
        }

        let wrapped_bytes = first.envelope().wrapped_key().encode();
        let last = wrapped_bytes.len() - 1;
        for offset in [1 + 7 + 1, last] {
            let mut mutated = wrapped_bytes.clone();
            mutated[offset] ^= 1;
            let tampered_wrapper =
                WrappedKey::decode_for(first.envelope().content_descriptor(), &mutated).unwrap();
            let tampered_envelope = first.envelope().with_wrapped_key(tampered_wrapper).unwrap();
            assert_eq!(
                keyring
                    .open(
                        &context,
                        SealedPayloadRef::new(&tampered_envelope, first.ciphertext()).unwrap(),
                    )
                    .unwrap_err(),
                Error::AuthenticationFailed
            );
        }

        let mut tampered_body = first.ciphertext().to_vec();
        tampered_body[0] ^= 1;
        assert_eq!(
            keyring
                .open(
                    &context,
                    SealedPayloadRef::new(first.envelope(), &tampered_body).unwrap(),
                )
                .unwrap_err(),
            Error::AuthenticationFailed
        );
    }
}

#[test]
fn oversize_plaintext_and_randomness_failure_are_explicit() {
    let keyring = keyring("primary", &[("primary", 7)]);
    let context = row_context();
    let oversized = vec![0_u8; MAX_PLAINTEXT_BYTES + 1];
    let oversize_error = keyring.seal(&context, &oversized).unwrap_err();
    assert_eq!(oversize_error, Error::PlaintextTooLarge);
    errors::assert_value_free_error(
        oversize_error,
        &[
            "primary",
            "example-service",
            "account-42",
            "record-17",
            "67108865",
        ],
    );

    let mut failing = FailingRandom;
    assert_eq!(
        keyring
            .seal_with_random(&context, b"payload", &mut failing)
            .unwrap_err(),
        Error::RandomnessUnavailable
    );
}

#[test]
fn maximum_plaintext_size_is_accepted_exactly() {
    let keyring = keyring("primary", &[("primary", 7)]);
    let context = row_context();
    let plaintext = vec![0x5a; MAX_PLAINTEXT_BYTES];

    let sealed = keyring.seal(&context, &plaintext).unwrap();
    assert_eq!(sealed.ciphertext().len(), MAX_PLAINTEXT_BYTES + TAG_BYTES);
    assert_eq!(
        keyring.open(&context, sealed.as_ref()).unwrap().as_slice(),
        plaintext
    );
}

#[test]
fn maximum_context_and_key_id_seal_decode_and_open() {
    let key_id = "k".repeat(crate::MAX_KEY_ID_BYTES);
    let label = "x".repeat(crate::MAX_CONTEXT_LABEL_BYTES);
    let binding = vec![0x44; crate::MAX_BINDING_COMPONENT_BYTES];
    let context = Context::for_row(&label, &label, &binding, &binding, &label).unwrap();

    for (policy, expected_version) in SEALING_POLICIES {
        let keyring = Keyring::new(
            KeyId::new(&key_id).unwrap(),
            [(
                KeyId::new(&key_id).unwrap(),
                SecretKey::from_bytes([7_u8; SECRET_KEY_BYTES]),
            )],
            policy,
        )
        .unwrap();
        let encoded = keyring.seal(&context, b"payload").unwrap().encode();
        let decoded = SealedPayload::decode(&encoded).unwrap();
        assert_eq!(
            decoded.envelope().content_descriptor().format_version(),
            expected_version
        );
        assert_eq!(
            keyring.open(&context, decoded.as_ref()).unwrap().as_slice(),
            b"payload"
        );
    }
}

struct FailingRandom;

impl RandomSource for FailingRandom {
    fn fill(&mut self, destination: &mut [u8]) -> Result<(), Error> {
        let partial = destination.len() / 2;
        destination[..partial].fill(0xa5);
        Err(Error::RandomnessUnavailable)
    }
}

struct FixedRandom {
    bytes: Vec<u8>,
    position: usize,
}

impl FixedRandom {
    fn new(bytes: Vec<u8>) -> Self {
        Self { bytes, position: 0 }
    }

    fn is_exhausted(&self) -> bool {
        self.position == self.bytes.len()
    }
}

impl RandomSource for FixedRandom {
    fn fill(&mut self, destination: &mut [u8]) -> Result<(), Error> {
        let end = self.position + destination.len();
        let source = self
            .bytes
            .get(self.position..end)
            .ok_or(Error::RandomnessUnavailable)?;
        destination.copy_from_slice(source);
        self.position = end;
        Ok(())
    }
}

fn fixture_v1() -> BTreeMap<&'static str, Vec<u8>> {
    parse_fixture(FIXTURE_V1)
}

fn fixture_v2() -> BTreeMap<&'static str, Vec<u8>> {
    parse_fixture(FIXTURE_V2)
}

fn parse_fixture(source: &'static str) -> BTreeMap<&'static str, Vec<u8>> {
    source
        .lines()
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .map(|line| {
            let (name, value) = line.split_once('=').unwrap();
            (name, hex(value))
        })
        .collect()
}

fn hex(value: &str) -> Vec<u8> {
    assert_eq!(value.len() % 2, 0);
    value
        .as_bytes()
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| {
            let pair = std::str::from_utf8(pair).unwrap();
            u8::from_str_radix(pair, 16).unwrap()
        })
        .collect()
}
