# ADR-009: Measure HTTP connection lifetimes without extending request ownership

Accepted 2026-09-10.

An idle connection can close while another body is still held. A socket observation alone cannot establish that the handler, body and server have all exited. Real HTTP/1.1 connections and held-work controls distinguish those events. [Observation tests](../../crates/batter-axum/tests/http_lifetime_observations.rs)
