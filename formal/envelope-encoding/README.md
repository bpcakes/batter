# Encoding nested v1 frames

Run `python3 check.py /path/to/lean` (or `lean -DwarningAsError=true EnvelopeEncoding.lean`)
in this directory with Lean 4.24.0 and its standard library.

The [v1 format](../../crates/batter-at-rest/docs/format-v1.md) frames each
nested value with its big-endian byte length. The reference model forms the
wrapper and header as lists, measures them and then combines them. The
[Rust writers](../../crates/batter-at-rest/src/format/encode.rs) calculate the
lengths first and append into a single preallocated destination.

## Derivation

* `be16_roundtrip` and `be32_roundtrip` prove that `be16` and `be32` encode
  every representable length without loss (`max_body_fits_u32` checks the
  64 MiB + 16-byte ciphertext bound).
* `wrapper_size` and `envelope_size` replace the lengths of materialized
  components with 64 plus the ID size and 22 plus the wrapper size.
  `bounded` checks the nested length bounds for IDs of 1 through 128 bytes.
* `append_wrapper` and `append_envelope` prove that the array writers
  preserve any destination prefix and append exactly the reference bytes.
  The latter theorem supplies the standalone header result at an empty prefix.
* `equivalent` composes both writers with the outer frame. `encoded_size`
  proves that the final byte count equals `sealedSize` (the same formula passed
  to `Array.emptyWithCapacity`); Lean's `Array` model erases runtime capacity,
  so Rust `debug_assert_eq!` checks verify exact length reservations
  (`encoded.len() == reserved`), while Rust unit tests assert exact output
  capacities (`capacity() == len()`) and pointer-stable non-reallocation in
  `encode_into`.

The descriptor, nonce, encrypted key and body are opaque bytes. The Lean
model covers v1 framing and lengths only and assumes the existing field
validation. The v2 direct-write branches in
`crates/batter-at-rest/src/format/encode.rs` are not yet modeled in Lean; they
are verified by exhaustive Rust tests across all permitted key ID lengths,
compile-time size assertions, `debug_assert_eq!` reservation checks, and the
independent Node.js v2 fixture.
The Rust tests compare all permitted key ID lengths to an independent byte
layout, assert exact capacities and prefix-preserving non-reallocation, and
retain the cross-language v1 fixture. `check.py` runs in CI with a SHA-256
pinned Lean 4.24.0 binary, audits all six top-level theorems against the
standard axiom allowlist, and verifies two negative mutation controls.

## Release measurement

Run the standalone release benchmark for the current direct-write encoder from
the repository root:

```sh
cargo bench --locked -p batter-at-rest --bench encoding
```

Historical comparison from the original implementation (Apple M5 Ultra, Rust
1.100.0, comparing baseline commit `98047176` with nested vectors against
direct-write commit `ac53477e` under the earlier release-mode test harness).
Results include allocation and dropping the encoded output. Each run takes the
median of 15 batches. The table gives the median of three runs of each binary,
interleaved in the order baseline, optimized, optimized, baseline, baseline,
optimized.

| Encoded value | Nested vectors | Direct writes |
| --- | ---: | ---: |
| Header | 21.17 ns | 13.82 ns |
| Composite with 16-byte body | 33.45 ns | 17.08 ns |
| Composite with 1 KiB body | 47.03 ns | 30.52 ns |
| Composite with 64 KiB body | 855.62 ns | 721.25 ns |

The largest case is noisy (745–886 ns and 710–809 ns across runs).
The change removes one temporary vector for a header and two for a composite.
The body still requires a copy. No encryption or storage operation is timed.
