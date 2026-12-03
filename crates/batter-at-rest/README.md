# batter-at-rest

`batter-at-rest` is a synchronous Rust library for portable application-layer envelope encryption and independently owned stable HMAC keys. It encrypts every payload with a random 32-byte data key, encrypts that data key under a purpose-derived master key, and authenticates an explicit application context. The same header-plus-body contract works for relational columns and object storage.

The envelope side deliberately has one format and three operations: seal, open, and metadata-only rewrap. `MacKey` separately signs stable application identities with HMAC-SHA256; it does not define their message encoding or rotation policy. The crate has no SQL, object-store, configuration, async-runtime, network, serde, Batter-runtime, or application dependency.

The fixed-byte encryption and MAC keys below are **demonstration-only**. Provision
independent high-entropy keys using an operating-system cryptographic random
source and load them through your application's protected key-management path.

```rust
use batter_at_rest::{Context, KeyId, Keyring, SecretKey};

let key_id = KeyId::new("primary-2026")?;
let keyring = Keyring::new(
    key_id.clone(),
    [(key_id, SecretKey::from_bytes([7_u8; 32]))],
)?;
let context = Context::for_row(
    "example-service",
    "private-record",
    b"account-42",
    b"record-17",
    "record-bytes-v1",
)?;

let sealed = keyring.seal(&context, b"sensitive bytes")?;
let plaintext = keyring.open(&context, sealed.as_ref())?;
assert_eq!(plaintext.as_slice(), b"sensitive bytes");
# Ok::<(), batter_at_rest::Error>(())
```

Rotate a stored header with `rewrap_envelope`. The returned `Envelope` already
contains the original content descriptor paired with the new wrapper; store its
encoded bytes as one replacement header while leaving the body untouched:

```rust
use batter_at_rest::{Context, Envelope, KeyId, Keyring, SealedPayloadRef, SecretKey};

let old_id = KeyId::new("old")?;
let new_id = KeyId::new("new")?;
let old = Keyring::new(old_id.clone(),
    [(old_id.clone(), SecretKey::from_bytes([7; 32]))])?;
let rotating = Keyring::new(new_id.clone(), [
    (old_id, SecretKey::from_bytes([7; 32])),
    (new_id, SecretKey::from_bytes([9; 32])),
])?;
let context = Context::for_row("example", "record", b"owner", b"item", "bytes-v1")?;
let original = old.seal(&context, b"payload")?;
let replacement = rotating.rewrap_envelope(&context, original.envelope())?;
let stored_header = replacement.encode();
let decoded_header = Envelope::decode(&stored_header)?;
let stored_view = SealedPayloadRef::new(&decoded_header, original.ciphertext())?;
assert_eq!(rotating.open(&context, stored_view)?.as_slice(), b"payload");
# Ok::<(), batter_at_rest::Error>(())
```

Replace an existing `rewrap` plus `with_wrapped_key` pair with this one call.
Existing wrapper-only and split-storage APIs remain for compatibility and
explicit reconstruction. Old and new callers use the same version 1 bytes, so
rollback needs no data conversion. Storage must compare-and-swap the complete
old header or a revision covering every header change, and must fence stale key
policy; the returned value does not prove those remote effects.

Stable keyed identities use final key material explicitly. Imported bytes are
never silently derived again, and segmented input is authenticated as exact
concatenation so the consuming application must supply canonical framing
(such as big-endian length prefixes) when authenticating multiple fields:

```rust
use batter_at_rest::{Error, MacKey};

let key = MacKey::from_bytes([9_u8; 32]);
let purpose = b"purpose";
let message = b"message";
let purpose_len = u32::try_from(purpose.len())?.to_be_bytes();
let message_len = u32::try_from(message.len())?.to_be_bytes();
let framed = [
    purpose_len.as_slice(),
    purpose.as_slice(),
    message_len.as_slice(),
    message.as_slice(),
];

let tag = key.sign_segments(framed);
key.verify_segments(framed, &tag)?;
assert_eq!(
    key.verify_segments(
        [
            3_u32.to_be_bytes().as_slice(),
            b"pur",
            11_u32.to_be_bytes().as_slice(),
            b"posemessage",
        ],
        &tag,
    ),
    Err(Error::AuthenticationFailed)
);
# Ok::<(), Box<dyn std::error::Error>>(())
```

For unkeyed, domain-separated fixed-length digests, `constant_time_eq` compares
two byte slices without an HMAC key; see its rustdoc for the target-dependent
timing and length security boundary:

```rust
use batter_at_rest::constant_time_eq;

let stored_digest = [0x3a_u8; 32];
let candidate_digest = [0x3a_u8; 32];
assert!(constant_time_eq(&stored_digest, &candidate_digest));
```

The encoded `Envelope` contains metadata covered by authentication tags. Decoding
and construction validate structure only; `open` authenticates the wrapper and
body, while `rewrap_envelope` and the wrapper-only `rewrap` authenticate only
the input wrapper. Its `ContentDescriptor` is
immutable across rewrap and contains the format version and payload nonce. Its
`WrappedKey` contains the wrapping-key ID, wrapping nonce, and encrypted data key.
`SealedPayload` combines an envelope with the ciphertext body. Its owned decoder
copies the body after validating the complete encoding. For a stored composite,
`BorrowedSealedPayload::decode(&encoded)` owns the decoded header and borrows the
exact body slice from `encoded`; its `as_ref()` view opens through the same
`Keyring::open` operation while `encoded` remains alive. `SealedPayloadRef` also
lets a storage adapter decrypt borrowed split columns or an object body without
concatenating them. All three decoding/construction paths validate structure,
not authentication. The decoded header can allocate small fields, and `open`
allocates the authenticated plaintext buffer. Wrapping and unwrapping the
fixed-size data key use zeroized stack scratch rather than heap buffers; the
AAD and HKDF info buffers, the wrapper's key-ID copy and the owned outputs still
allocate, so `seal`, `open` and rewrap are not allocation-free.

The [version 1 format specification](https://github.com/bpcakes/batter/blob/master/crates/batter-at-rest/docs/format-v1.md) defines the normative bytes and limits.

## Detached portability and packaging

From the Batter checkout, run the complete standalone-package gate with:

```console
scripts/check-batter-at-rest-portability.sh
```

The command requires Rustup, `jq`, Node.js, and Python 3.11 or newer (for the
standard library's TOML parser). It uses the repository's pinned toolchain,
which is also the crate's minimum. Install it with Clippy using
`rustup toolchain install 1.100.0 --profile minimal --component clippy`.

The gate selects the exact Rust 1.100.0 minimum explicitly, copies the tracked
and unignored `crates/batter-at-rest` commit candidate to a fresh directory under
`TMPDIR` (defaulting to `/tmp`) outside the checkout and any Cargo project,
checks the manifest, lint policy, and detached dependency metadata, runs the
independent Node.js fixed-vector generator, and creates a standalone lockfile.
It runs all-feature tests, then runs the doctests and an all-target check with
default features. Clippy checks all targets, and both Clippy and rustdoc cover
every feature and treat warnings as errors.
It repeats these checks on the unpacked `.crate` after packaging.
A separate consumer manifest then runs public-API tests against only
the unpacked artifact, with default features and without package dev-dependencies.
Negative probes also prove that workspace-inherited metadata, dependency
source overrides, and a parent-relative dependency fail for their intended
reasons, and that crate/caller Cargo configuration cannot enter the isolated
build.

The directory is therefore the complete package unit: copy it without the
repository root manifest, lockfile, toolchain file, Cargo configuration, source,
or fixtures. The gate launches Cargo from a neutral temporary directory with
an isolated Cargo home, environment, and target directory, and refuses Cargo
configuration on that launch directory's ancestor path. In the detached
directory the corresponding manual commands are:

```console
cargo +1.100.0 generate-lockfile
cargo +1.100.0 test --all-features --locked
cargo +1.100.0 test --doc --locked
cargo +1.100.0 check --all-targets --locked
cargo +1.100.0 clippy --all-targets --all-features --locked -- -D warnings
RUSTDOCFLAGS="-D warnings" cargo +1.100.0 doc --all-features --no-deps --locked
cargo +1.100.0 package --allow-dirty
```

Packageability is local validation, not evidence of a registry upload. Version
0.0.1 targets crates.io and is licensed under the MIT license carried in its
crate-local `LICENSE`. Consumers may store `Envelope::encode()` and
the ciphertext body in separate row columns or store `SealedPayload::encode()`
as one external object. Both layouts use the same authenticated format and
must reconstruct only through the public decoders.

## Security and lifecycle boundary

The protected data is recoverable secrets and sensitive consumer content persisted in PostgreSQL, object storage, or backups. The in-scope attacker can read one of those stores or accidentally substitute ciphertext, wrappers, or descriptors between application owners, resources, purposes, and payload schemas. The trust boundary is the trusted application process, which holds keys and plaintext, to storage adapters, which hold authenticated metadata and ciphertext. AES-256-GCM prevents plaintext recovery from a read-only disclosure and rejects accidental cross-context or cross-part substitution. HKDF-SHA256 separates wrapping keys by namespace and purpose.

Authorization must succeed before decryption. Database constraints, transactions, retention, deletion, access control, and storage encryption remain necessary; this crate does not replace them. Storage-only encryption cannot authenticate the application's owner/resource/schema meaning and does not mitigate a store disclosure at the application boundary, which is why this control exists.

Reconstruct the expected context from the authenticated principal and authoritative
application state, not solely from metadata stored alongside ciphertext. Define
canonical identifier bytes and separate purposes or resource-bound contexts for
credential slots that must not be interchangeable. Tenant-token binding does not
distinguish slots sharing tenant, namespace, purpose, and schema. Authentication
does not establish freshness: rollback-sensitive records need an independently
trusted expected revision. Schema changes require explicit old-context reads and
resealing under the new context; never reinterpret a persisted schema label.

Persist rewrap results using a compare-and-swap against the complete old envelope
or a revision covering every envelope update. Comparing only the content
descriptor misses competing rotations. Also fence obsolete key policies using a
checked generation or exclusive maintenance that excludes stale writers. Reload
both the record and current key policy after conflict. Track wrapper migration
separately from body authentication; metadata-only rewrap cannot attest to a body
it never reads.

Apply application-specific input limits before buffering and bound concurrent
synchronous crypto work by bytes and execution capacity. The crate's 64 MiB
plaintext limit is a format ceiling, not an endpoint default. Retaining encoded
input, decoded ciphertext, and plaintext can use roughly three payload-sized
buffers. Borrowed composite decoding avoids the decoded ciphertext-sized copy;
borrowed split storage avoids concatenating the header and body. Bound deserialization and
decompression after authentication as well.

Operators must provision a nonempty keyring, retain old keys until no wrapper or recoverable backup references them, rewrap metadata before retirement, and preserve keys needed for backup recovery. Losing a referenced key makes the payload unavailable. Stable MAC keys are a separate lifecycle: changing one changes every derived identity, and importing a replacement cannot recover identities whose original input no longer exists. Historical format migration, identity message contracts, configuration update safety, retirement audits, deletion, and recovery orchestration belong to consuming systems.

A key ID is a permanent name for one exact master-key value. Never replace the bytes behind an existing ID or reuse that ID for another key: old wrappers select solely by ID and become unavailable if the binding changes. Rotation adds a fresh ID and key, rewraps and audits references, and only then retires the old binding. The consuming configuration or secret-management owner must reject same-ID/different-key updates across process restarts; one in-memory `Keyring` cannot validate historical configurations.

Rewrap is routine key-rotation metadata work, not master-key compromise recovery: it preserves the existing data key and ciphertext body. If a master key is disclosed, an attacker with an old wrapper copy can still recover that data key after rewrap. Recovery therefore requires authorized open-and-reseal under an uncompromised master, producing a fresh data key and body, plus explicit handling of replicas, snapshots, and backups that retain old wrappers or plaintext.

Version 1 uses random 96-bit GCM nonces. A consuming system must keep wrapper encryptions below `2^32` for each derived wrapping key—that is, each master-key, namespace, and purpose combination—and rotate the master key before reaching that bound. Aliases containing identical master bytes share one budget. Seal and different-key rewrap each perform one wrapper encryption; same-key rewrap performs none. This is an operational counter across every process using the same derived key, not a per-process allowance. The crate does not keep durable counts: the consuming key-configuration and provisioning boundary must assign and enforce a conservative lifetime or traffic ceiling before enabling writers. Payload encryption uses a fresh random data key for each seal.

This crate does not protect against a compromised application process, live-memory or allocator forensics, a root-equivalent host or deployment operator, a malicious database superuser able to rewrite the complete graph and observe application behavior, a compromised build/dependency path, or data already sent to an external provider. Zeroizing directly owned buffers does not claim erasure of copies in callers, crypto libraries, allocators, kernels, storage drivers, or backups.
