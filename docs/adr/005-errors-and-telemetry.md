# ADR-005: Preserve causes internally; sanitize automatic outputs

Accepted 2026-09-07.

The caller that owns a diagnostic sink can inspect original failures. Automatic formatting must be safe in ordinary logs, including when a future is destroyed. Process-global tracing and panic-hook installation belong to the binary’s composition root.
