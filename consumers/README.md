# External consumer sources

Standalone Rust sources built by `scripts/check_single_facade_consumer.py` in
temporary Git-free manifests outside this workspace:

- `single_facade_consumer.rs` (plus `single_facade_completion*.rs` and
  `single_facade_quota*.rs`): verifies that a service declaring **only** `batter`
  (plus standard registry crates, with no direct `runledger-*` / `runlimit-*`
  dependencies or `[patch]` sections) composes protected startup, `PgProfiledPool`,
  Runledger `PhasedJob` execution, `HandlerInvocation` dev tests, and Runlimit
  quota admission/headers.
- `single_facade_harness.rs` (plus `single_facade_harness_*.rs`): provisions a
  disposable PostgreSQL 18 database through `batter/runledger-test-support` and
  drives the consumer binary end-to-end.

Direct native-package smoke consumers live separately in
[`runlimit/smoke`](../runlimit/smoke).
