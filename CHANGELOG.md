# Changelog

All `batter*` workspace packages are currently pre-release (`0.0.1`, unpublished).

While unpublished, public API hard cuts ship without compatibility shims and
record upgrade instructions directly on the replacement item's rustdoc in a
sentence beginning with `Migration:` (see [AGENTS.md](AGENTS.md#changes-and-hard-cuts)).
Git history retains pre-release commit records; release entries will start at
the first crates.io publication.

**Breaking:** The SQLx adapter removed raw executor dispatch from
`PgNativeQuery`. The replacement methods carry the before/after examples.
[Transactional scopes](crates/batter-sqlx/src/native_query/scope.rs),
[pooled queries](crates/batter-sqlx/src/pooled_query.rs), and
[decision reads](crates/batter-sqlx/src/decision_read.rs).
