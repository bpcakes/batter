# ADR-013: Managed database objects after migrations

Accepted 2026-10-15.

A forward migration is a poor editing surface for a frequently revised routine body. Applying consumer-declared routines and triggers after migrations on the same lease permits revision fencing and read-only verification. Application schema ownership, grants and incompatible signature changes stay with the consumer.
