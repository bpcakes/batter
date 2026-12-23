# batter-at-rest

`batter-at-rest` is a synchronous Rust library for portable application-layer envelope encryption and independently owned stable HMAC keys. With `FormatPolicy::V2Only` (recommended for new stores), it seals every payload with format version 2: AES-256-GCM, HKDF-SHA384 with a 32-byte per-wrap random salt, and a 32-byte CMT-4 payload key commitment authenticating an explicit application context. Format version 1 remains readable behind explicit migration policies (`FormatPolicy`) for zero-downtime rollouts. The same header-plus-body contract works for relational columns and object storage.

The envelope side deliberately has fixed versioned suites (no in-band algorithm selector) and three operations: seal, open, and metadata-only rewrap. Separately, `MacKeySha384` (HMAC-SHA384, CNSA 1.0/2.0), `MacKeySha512` (HMAC-SHA512, CNSA 2.0), and `MacKey` (HMAC-SHA256, legacy/existing tags) sign stable application identities without defining their message encoding or rotation policy. The API is synchronous and has no SQL, object-store, configuration, network, serde, or application dependency. Its only Batter dependency is `batter-core`, for `RedactedDiagnostic` on `Error`; the crate is supported only as part of Batter.

The fixed-byte encryption and MAC keys below are **demonstration-only**. Provision
independent high-entropy keys using an operating-system cryptographic random
source and load them through your application's protected key-management path.

```rust
use batter_at_rest::{Context, FormatPolicy, FormatVersion, KeyId, Keyring, SecretKey};

let key_id = KeyId::new("primary-2026")?;
let keyring = Keyring::new(
    key_id.clone(),
    [(key_id, SecretKey::from_bytes([7_u8; 32]))],
    FormatPolicy::V2Only,
)?;
let context = Context::for_row(
    "example-service",
    "private-record",
    b"account-42",
    b"record-17",
    "record-bytes-v1",
)?;

let sealed = keyring.seal(&context, b"sensitive bytes")?;
assert_eq!(
    sealed.envelope().content_descriptor().format_version(),
    FormatVersion::V2
);
let plaintext = keyring.open(&context, sealed.as_ref())?;
assert_eq!(plaintext.as_slice(), b"sensitive bytes");
# Ok::<(), batter_at_rest::Error>(())
```

Rotate a stored header with `rewrap_envelope`. The returned `Envelope` already
contains the original content descriptor paired with the new wrapper; store its
encoded bytes as one replacement header while leaving the body untouched:

```rust
use batter_at_rest::{
    Context, Envelope, FormatPolicy, KeyId, Keyring, SealedPayloadRef, SecretKey,
};

let old_id = KeyId::new("old")?;
let new_id = KeyId::new("new")?;
let old = Keyring::new(
    old_id.clone(),
    [(old_id.clone(), SecretKey::from_bytes([7; 32]))],
    FormatPolicy::V2Only,
)?;
let rotating = Keyring::new(
    new_id.clone(),
    [
        (old_id, SecretKey::from_bytes([7; 32])),
        (new_id, SecretKey::from_bytes([9; 32])),
    ],
    FormatPolicy::V2Only,
)?;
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
explicit reconstruction (`Envelope::from_parts` and `with_wrapped_key` return
`Result` and reject cross-version descriptor/wrapper pairs). Storage must
compare-and-swap the complete old header or a revision covering every header
change, and must fence stale key policy; the returned value does not prove
those remote effects.

Services migrating live version-1 records advance through three explicit
`FormatPolicy` phases via `Keyring::new`:

1. **Readers first (`FormatPolicy::MigrateReadV2SealV1`):** widen persisted
   columns and size checks for v2 (47-byte `ContentDescriptor`, 98–225 byte
   split-storage `WrappedKey`, `Envelope` up to `MAX_ENVELOPE_BYTES` = 384
   bytes, composite +66 bytes) and deploy readers accepting both v1 and v2 while
   writers continue sealing v1 (preserving instant rollback for older readers).
2. **Cutover and backfill (`FormatPolicy::MigrateReadV1SealV2`):** cut all
   writers over to seal v2 while readers continue opening v1; `rewrap_envelope`
   rejects v1 headers with `Error::LegacyFormatRequiresReseal` so legacy records
   are upgraded via open-and-reseal.
3. **Sunset (`FormatPolicy::V2Only`):** drain or fence all Phase-1 writers
   (including in-flight transactions and background jobs) before the final v1
   inventory, then reject v1 once live stores and required backups no longer
   contain version-1 records.

```rust
use batter_at_rest::{Context, FormatPolicy, FormatVersion, KeyId, Keyring, SecretKey};

let id = KeyId::new("primary-2026")?;
let context = Context::for_row("example", "record", b"owner", b"item", "bytes-v1")?;
let phase1 = Keyring::new(
    id.clone(),
    [(id.clone(), SecretKey::from_bytes([7; 32]))],
    FormatPolicy::MigrateReadV2SealV1,
)?;
let legacy_v1 = phase1.seal(&context, b"live secret")?;
assert_eq!(
    legacy_v1.envelope().content_descriptor().format_version(),
    FormatVersion::V1
);

let phase2 = Keyring::new(
    id.clone(),
    [(id.clone(), SecretKey::from_bytes([7; 32]))],
    FormatPolicy::MigrateReadV1SealV2,
)?;
let plaintext = phase2.open(&context, legacy_v1.as_ref())?;
let upgraded_v2 = phase2.seal(&context, &plaintext)?;
assert_eq!(
    upgraded_v2.envelope().content_descriptor().format_version(),
    FormatVersion::V2
);

let phase3 = Keyring::new(
    id.clone(),
    [(id, SecretKey::from_bytes([7; 32]))],
    FormatPolicy::V2Only,
)?;
assert_eq!(phase3.open(&context, upgraded_v2.as_ref())?.as_slice(), b"live secret");
# Ok::<(), batter_at_rest::Error>(())
```

Unlike metadata-only rewrap, resealing produces a fresh data key, nonce, header,
and ciphertext body. Persist both the replacement header and replacement body
atomically (for example, in one row update or by writing a new immutable object
before flipping the pointer) and compare-and-swap against the observed record
revision or complete old header so a stale backfill read cannot overwrite a
newer application write or expose a mismatched header/body pair.

Stable keyed identities use final key material explicitly. Imported bytes are
never silently derived again, and segmented input is authenticated as exact
concatenation so the consuming application must supply canonical framing
(such as big-endian length prefixes) when authenticating multiple fields; see
[`MacKey::sign_segments`](https://github.com/bpcakes/batter/blob/master/crates/batter-at-rest/src/mac.rs)
for an executable length-prefixed framing example and
[`MacKey::derive_hkdf`](https://github.com/bpcakes/batter/blob/master/crates/batter-at-rest/src/mac.rs)
for explicit HKDF key derivation. Prefer `MacKeySha384` (48-byte, CNSA 1.0/2.0)
or `MacKeySha512` (64-byte, CNSA 2.0) for new identities; retain `MacKey`
(32-byte HMAC-SHA256) for existing SHA-256 identity contracts:

```rust
use batter_at_rest::{MAC_SHA384_BYTES, MAC_SHA512_BYTES, MacKeySha384, MacKeySha512};

let key384 = MacKeySha384::from_bytes([9_u8; MAC_SHA384_BYTES]);
let purpose = b"purpose";
let message = b"message";
let purpose_len = u32::try_from(purpose.len())
    .expect("purpose fits u32")
    .to_be_bytes();
let message_len = u32::try_from(message.len())
    .expect("message fits u32")
    .to_be_bytes();
let framed = [
    purpose_len.as_slice(),
    purpose.as_slice(),
    message_len.as_slice(),
    message.as_slice(),
];
let tag384 = key384.sign_segments(framed);
key384.verify_segments(framed, &tag384)?;

let key512 = MacKeySha512::from_bytes([11_u8; MAC_SHA512_BYTES]);
let tag512 = key512.sign(b"message");
key512.verify(b"message", &tag512)?;
# Ok::<(), batter_at_rest::Error>(())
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
and construction validate structure only; `open` authenticates the wrapper,
version-2 key commitment, and body, while `rewrap_envelope` and the
wrapper-only `rewrap` authenticate the input wrapper (and version-2 key
commitment) without reading the body. `ContentDescriptor` is immutable across
rewrap and contains the format version, payload nonce, and (in version 2) the
32-byte key commitment. `WrappedKey` contains the wrapping-key ID, (in version
2) the 32-byte wrapping salt, the wrapping nonce, and the encrypted data key.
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

The [version 2 format specification](https://github.com/bpcakes/batter/blob/master/crates/batter-at-rest/docs/format-v2.md)
and [version 1 format specification](https://github.com/bpcakes/batter/blob/master/crates/batter-at-rest/docs/format-v1.md)
define the normative bytes and limits.


## Security and lifecycle boundary

The protected data is recoverable secrets and sensitive consumer content persisted in PostgreSQL, object storage, or backups. The in-scope attacker can read one of those stores or accidentally substitute ciphertext, wrappers, or descriptors between application owners, resources, purposes, and payload schemas. The trust boundary is the trusted application process, which holds keys and plaintext, to storage adapters, which hold authenticated metadata and ciphertext. AES-256-GCM prevents plaintext recovery from a read-only disclosure and rejects accidental cross-context or cross-part substitution. Version 2 derives single-use wrapping keys and key-committed payload encryption keys via HKDF-SHA384; version 1 derives wrapping keys by namespace and purpose via HKDF-SHA256.

**Post-quantum, CNSA 2.0, and FIPS boundary:** `batter-at-rest` uses purely
symmetric cryptography (no RSA, ECC, DH, or lattice primitives). Format version
2 (`AES-256-GCM` + `HKDF-SHA384`), `MacKeySha384` (`HMAC-SHA384`), and
`MacKeySha512` (`HMAC-SHA512`) align with CNSA 2.0 symmetric and hash
algorithms. However, this pure-Rust crate is **not** a FIPS 140-3 validated
cryptographic module or a NIAP-evaluated National Security System component;
deployments requiring CNSSP 11 / FIPS 140-3 module validation must execute
primitives inside a validated cryptographic module or HSM. In addition,
symmetric at-rest encryption does not protect master keys in transit: operators
must provision master keys and transport plaintext over post-quantum-protected
TLS / KMS / HSM channels to mitigate harvest-now-decrypt-later collection.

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

Version 2 derives a fresh single-use wrapping key per wrap using a 32-byte random salt, removing version 1's `2^32` wrapping-nonce ceiling. Whenever sealing or rewrapping version 1 (`FormatPolicy::MigrateReadV2SealV1`), version 1's cumulative lifetime budget across pre-migration and Phase-1 wraps still requires staying below `2^32` wrapper encryptions per `(master-key, namespace, purpose)` across all processes sharing those master bytes (same-key rewrap does not consume the budget; this stateless crate keeps no durable count, so rotate before the limit—see [format-v1.md](https://github.com/bpcakes/batter/blob/master/crates/batter-at-rest/docs/format-v1.md)). Payload encryption uses a fresh random data key for each seal in both versions.

This crate does not protect against a compromised application process, live-memory or allocator forensics, a root-equivalent host or deployment operator, a malicious database superuser able to rewrite the complete graph and observe application behavior, a compromised build/dependency path, or data already sent to an external provider. Zeroizing directly owned buffers does not claim erasure of copies in callers, crypto libraries, allocators, kernels, storage drivers, or backups.
