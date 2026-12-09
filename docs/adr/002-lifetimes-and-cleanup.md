# ADR-002: Explicit lifetimes and conservative asynchronous cleanup

Accepted 2026-09-07.

A task can outlive a dropped handle. Operation budgets, process supervision and durable jobs therefore have separate owners. After a panic, requested abort or unjoined direct task, releasing dependencies could invalidate work still using them. Shutdown skips those finalizers and retains the cause.
