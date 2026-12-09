# ADR-012: Native Runlimit in the shared workspace

Accepted for source migration epic `batter-isdr`.

The Runlimit import made the native policy and storage packages locally buildable alongside the adapter. Quota algorithms and persisted key identities belong to Runlimit. The Batter adapter owns the ordering of quota checks and application work. [Import provenance](../../runlimit/IMPORT.md)
