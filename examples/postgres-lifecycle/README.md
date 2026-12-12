# PostgreSQL lifecycle example

This executable opens a profiled pool, applies migrations and managed objects, then checks readiness. Set `DATABASE_URL` for a PostgreSQL 18 or newer database and run `cargo run -p batter-example-postgres-lifecycle --bin postgres_lifecycle`.

The [build script](build.rs) embeds the loose [migration catalog](../../crates/batter-migrations/README.md) with the application’s SQLx version. The empty history inventory is tracked from the first build.
