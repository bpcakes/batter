# ADR-007: Unix-only platform scope

Accepted 2026-09-08.

The owner chose Linux and macOS because process shutdown depends on Unix signals and observed process exit. Adding another platform would require its own termination contract. The supported toolchain is recorded in [rust-toolchain.toml](../../rust-toolchain.toml).
