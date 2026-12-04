# ADR-006: Separate adoption packages in a virtual workspace

Accepted 2026-09-08.

A virtual workspace lets an application adopt the core without compiling HTTP or PostgreSQL. The facade gives single-dependency consumers access to the same native type identities. A source-copy consumer exercises that boundary outside the workspace. [Consumer check](../../scripts/check_single_facade_consumer.py)
