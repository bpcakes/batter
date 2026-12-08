# ADR-016: Workspace packages ship only as part of Batter

Accepted 2026-12-08.

No workspace package is supported without Batter, including `batter-at-rest` and the native Runlimit and Runledger packages. They may therefore depend on `batter-core` and implement its traits, such as `RedactedDiagnostic`, on their own types, where Rust's orphan rule requires those implementations to live. The following rules cover normal and build dependencies; dev-dependencies are exempt. `batter-core` depends on no other workspace package, and no library package under `crates/`, `runledger/` or `runlimit/` depends on the `batter` facade, although examples do. `batter-at-rest` may depend on no workspace package except `batter-core`, and the Runlimit packages, directly or transitively, on no `batter` or `batter-*` package except `batter-core`. [Workspace contracts](../../scripts/check_workspace_contracts.py) · [Runlimit graph](../../scripts/check_runlimit_workspace.py)
