# ADR-003: One total deadline; replay must be authorized

Accepted 2026-09-07.

A timeout can leave a remote mutation committed. Replay authority belongs to the caller that knows the operation’s semantics. Every authorized attempt and its backoff consume the same deadline.
