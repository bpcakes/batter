# PostgreSQL lifecycle example

This executable opens a profiled pool, applies migrations and managed objects, then checks readiness. Set `DATABASE_URL` for a PostgreSQL 18 or newer database and run `cargo run -p batter-example-postgres-lifecycle --bin postgres_lifecycle`.
