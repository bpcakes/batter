Start with `bead prime`. Commit, push, or publish only when the user explicitly asks.

For local iteration, `python3 scripts/test.py -q` runs the locked default tests and doctests in parallel with full logs on failure. Use `-p <package>` to narrow the run or `cargo test --locked -p <package> --test <target> <filter>` for one case.

Rust comments and docs:
- No `//!` or `///` in tests, examples, benchmarks, or private/`pub(crate)` items (except a 1-line `//!` crate header where `missing_docs` requires it).
- No `//` step narration in tests or code that restates what the code or types already say; keep `//` strictly for non-obvious invariants (`SAFETY:`, drop/lock order, protocol/DB quirks, anti-flake traps).
- Keep public `///` and `//!` contracts to 1–3 lines (plus concise `# Errors` / `# Panics` / `# Safety` only when needed); no multi-paragraph prose essays or duplicated field/variant tables.
