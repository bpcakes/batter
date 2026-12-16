# Encoding nested v1 frames

Run `lean -DwarningAsError=true EnvelopeEncoding.lean` in this directory
with Lean 4.24.0 and its standard library.

The [v1 format](../../crates/batter-at-rest/docs/format-v1.md) frames each
nested value with its big-endian byte length. The reference forms the
wrapper and header as lists, measures them and then combines them. The
[writers](../../crates/batter-at-rest/src/format/encode.rs) calculate the
lengths first and append into a single preallocated destination.

## Derivation

* `wrapper_size` and `envelope_size` replace the lengths of materialized
  components with 64 plus the ID size and 22 plus the wrapper size.
  `bounded` checks the nested length bounds for IDs of 1 through 128 bytes.
* `append_wrapper` and `append_envelope` prove that the array writers
  preserve any destination prefix and append exactly the reference bytes.
  The latter theorem supplies the standalone header result at an empty prefix.
* `equivalent` composes both writers with the outer frame. `capacity`
  proves that the reserved byte count equals the final length.

The descriptor, nonce, encrypted key and body are opaque bytes. The Lean
model covers framing and lengths. It assumes the existing field validation,
including the Rust body length limit for the four-byte prefix. The Rust
tests compare all permitted key ID lengths to an independent byte layout
and retain the cross-language v1 fixture.

## Release measurement

Run from the repository root at the benchmark commit and the optimized commit.

```sh
cargo test --release --locked -p batter-at-rest --lib benchmark_encoding -- --ignored --nocapture
```

Apple M5 Ultra, Rust 1.100.0. Results include allocation and dropping the
encoded output. Each run takes the median of 15 batches. The table gives
the median of three runs of each binary, interleaved in the order baseline,
optimized, optimized, baseline, baseline, optimized.

| Encoded value | Nested vectors | Direct writes |
| --- | ---: | ---: |
| Header | 21.17 ns | 13.82 ns |
| Composite with 16-byte body | 33.45 ns | 17.08 ns |
| Composite with 1 KiB body | 47.03 ns | 30.52 ns |
| Composite with 64 KiB body | 855.62 ns | 721.25 ns |

The largest case is noisy (745–886 ns and 710–809 ns across runs).
The change removes one temporary vector for a header and two for a composite.
The body still requires a copy. No encryption or storage operation is timed.
