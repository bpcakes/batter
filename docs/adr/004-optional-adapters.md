# ADR-004: Optional adapters and preserved upstream ownership

Accepted 2026-09-07.

Applications adopt adapters independently. Each adapter shares the core runtime contract while the application owns router assembly, database policy and domain errors. A stable adapter needs exercised startup and shutdown failure paths in independent application roots.
