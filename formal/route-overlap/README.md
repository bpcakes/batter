# Route overlap during HTTP boundary assembly

From this directory, run `lean -DwarningAsError=true RouteOverlap.lean`
with the pinned Lean 4.24.0 toolchain. The proof uses the standard library.
The guards on the six axiom reports check their exact dependencies.
Only `propext` and `Quot.sound` occur across those reports.

## What must stay the same

[Assembly](../../crates/batter-axum/src/boundary/assembly.rs) first checks
each declared inventory and the probes. After that, a route must not share
a path with a route in another group. Within a group, each declaration
must be disjoint from guarded paths and from later declarations.

[The specification](RouteOverlap.lean) describes this order in `plan`.
Cross-group checks come first, with declared routes before guarded routes
on each side. Within each group, a declaration is checked against guarded
routes before later declarations. The left route is the outer loop.
`reference` parses both strings on every pair and produces an ordered
list of observations. Each records the error to report, both original
paths, and an unknown result, a disjoint result or the precise candidate
bytes to confirm. `firstConflict` takes the first failure. Unknown patterns
still fail conservatively.

## Calculation

1. In the [witness builder](../../crates/batter-axum/src/boundary/pattern.rs),
   a pair of equal literal segments appends a slash and their bytes to the
   accumulator. Unequal literals force failure independently of the bytes
   so far. `different_disjoint` proves that fact by induction, with the
   entire remaining matcher as an arbitrary function. `screened_eq`
   permits checking for such a mismatch before allocating any path.
   The screen stops at the first nonliteral pair.
2. In [the inventory](../../crates/batter-axum/src/boundary/inventory.rs),
   each input occurrence retains its original path and one parse result.
   `routes_map` distributes that operation over concatenation and flattening.
   `pairs_map`, `across_map` and `within_map` move it outside the nested
   loops. `plan_map` combines these steps without changing pair order.
3. `single_pair` connects the prepared comparison to the reference.
   `trace_eq` proves equality of all observations. Applying the same
   first-conflict selection to both sides gives `equivalent`, including
   the exact group names and priority when several conflicts exist.
   `across_before_within` independently pins cross-group precedence over
   within-group conflicts on `plan`.
4. `slots` proves there is one parse slot per input occurrence. Rust uses
   a local `OnceLock` per borrowed path, including negative results. A slot
   is filled only if a comparison reaches it. The list of observations is
   a specification device. Rust stops at the first conflict and never
   materializes that list.

The proof is parametric in the parser, the rest of the matcher, and
confirmation of the original path pair against candidate bytes. It
assumes they are deterministic. UTF-8 conversion, request construction
and native Axum routing keep their existing implementations. Rust tests
compare exact classifications against unscreened witness construction
on 1,089 ordered pairs, exercise native routing, and check which entries
were reached before early termination.

For P pairs inspected, the old overlap phase made 2P parser calls. With
N input paths, the new phase parses at most N times. It retains the
parsed segments for reached entries until validation finishes. Pair
enumeration can still be quadratic. No parsed entries are shared across
assemblies or retained for request handling.

## Release benchmark

Run the release benchmark for the current implementation from the
repository root:

```sh
cargo test --release --locked -p batter-axum --lib \
  benchmark_route_validation -- --ignored --nocapture
```

[The benchmark](../../crates/batter-axum/src/boundary/assembly/benchmark.rs)
times `validate` on declared Axum routers with one probe, including native
inventory validation and all disjointness checks. Routes share a literal
prefix and include a capture. All groups are disjoint.

Historical comparison from the original PR branch (Apple M5 Ultra, Rust
1.100.0, comparing baseline benchmark commit `41b9bc8e` against the
optimized revision). The table gives the median of 20 runs of each release
binary, alternating which ran first. Each run takes the median of 15
batches. The four batch sizes are 20, 200, 3 and 1 validations. Machine
load and pattern distribution affect absolute timings.

| Routes per group | Before | After | Speedup |
| --- | ---: | ---: | ---: |
| 100 in one group | 81.825 µs | 81.502 µs | 1.00× |
| 4 and 2 | 9.695 µs | 7.917 µs | 1.22× |
| 390, 2, 1, 5, 1, 1 | 1.467 ms | 0.375 ms | 3.91× |
| 50 in each of 8 groups | 20.195 ms | 0.953 ms | 21.19× |

The first case has no cross-router pairs. The last case inspects 70,000
pairs, formerly 140,000 parses, now 400. These are startup measurements.
Router construction, middleware installation and request service are
outside the timer.
