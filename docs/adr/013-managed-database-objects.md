# ADR-013: Managed database objects after migrations

Accepted 2026-10-15.

A forward migration is a poor editing surface for a frequently revised routine body. Applying consumer-declared routines and triggers after migrations on the same lease permits revision fencing and read-only verification. Application schema ownership, grants and incompatible signature changes stay with the consumer.

The ledger is the only record of an object that no manifest names. Apply therefore refuses to forget an object that still exists under its exact recorded identity (retire before renaming or moving across schemas/types). An entry leaves management by retirement, by a migration that drops it, or by a `to_regclass`-guarded migration that deletes its ledger row.
