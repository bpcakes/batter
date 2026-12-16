# ADR-015: Outbound transport evidence

Accepted 2026-11-02.

The experimental outbound HTTP package owns a single connection through request handoff so it can distinguish an unsent request from an uncertain remote effect. Only the application can interpret the provider response or authorize replay. The stable-promotion decision is recorded separately. [ADR-014](014-reuse-after-two-consumers.md#stable-adapter-promotion)

## Decision gate placement (2026-11-30)

A decision before connection setup can expire during setup. A pre-handoff check inside the exchange lets the application make that decision at the last owned boundary. [Operation entry points](../../crates/batter-outbound-http/src/operation.rs), [low-level entry points](../../crates/batter-outbound-http/src/low_level.rs)

## Response completeness and cancellation boundary (2026-12-16)

Detectably truncated or over-limit bodies (close-delimited bodies cannot detect truncation) are split into `Exchange::PartialResponse` / `Handed::PartialResponse` with a flat `IncompleteBody` reason so `Response` always owns a complete redacted `ResponseBody`. Bare-`Instant` sends live in `low_level`, leaving cancellation-propagating `send_in` and `send_decided_in` as the sole send methods on `PreparedRequest`.
