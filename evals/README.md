# Batter Rust API Safety Evals

Empirical evaluation harness for [ADR-010](../docs/adr/010-agent-only-consumption.md). Runs cheap/mid-tier coding models (`claude` Sonnet, `codex` Sol/Terra, `agy` mid-tier) inside isolated, zero-leakage consumer crates and grades them with a three-layer oracle:

1. **Layer 1 — Static escape-hatch audit** (`evals/grading.py`): flags `low_level::*`, raw `tokio::spawn`, raw `axum::serve`, `#[allow(unused_must_use)]`, `mem::forget`, and `unsafe`.
2. **Layer 2 — Hidden fault-injection tests** (`scenarios/*/oracle/tests/oracle.rs`): injected only *after* the agent finishes, testing `Exchange::Unknown`, truncated receipts, pre-handoff lease refusals, readiness/shutdown transitions, request budgets, LIFO cleanup, and phased-job deadline finalization.
3. **Layer 3 — Failure bucketing**: classifies every trial as `pass`, `silent_footgun` (P0 API design defect), `escape_hatch` (P1 ergonomics defect), or `compiler_dead_end` (P1 rustdoc/diagnostic defect).

## Verify Oracles (No LLM Calls)

```sh
python3 evals/run.py --oracle-check
```

Verifies every scenario passes `reference/good.rs` and catches `reference/footgun.rs`.

## Run Live Evals

Standard cheap-tier matrix (`claude:sonnet`, `codex:gpt-6.1-sol`, `agy:gemini-4-hydrogen-medium`):

```sh
python3 evals/run.py --tier standard --trials 3 --jobs 3
```

Ultra-cheap canary matrix (`claude:haiku`, `codex:gpt-6.1-terra`, `agy:gemini-4-hydrogen-low`):

```sh
python3 evals/run.py --tier cheap --trials 3 --jobs 3
```

Or run both tiers together with `--tier all`, or pass explicit `--models`.

Results and a Markdown scorecard are written to `evals/results/<timestamp>/`.
