# ADR-011: Native Runledger in the shared workspace

Accepted for the source migration owned by `batter-biqv`.

The Runledger import put durable jobs and Batter’s process adapter in one checkout so they can share one SQLx foundation and evolve together. Native consumers retain independent access to leasing, persistence and worker supervision. [Import provenance](../../runledger/IMPORT.md)
