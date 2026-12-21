# Consumers

The root source files exercise the facade and native crates from Git-free source copies outside the workspace. [Facade check](../scripts/check_single_facade_consumer.py) · [Runledger check](../scripts/check_runledger_consumer.py) · [Runlimit check](../scripts/check_runlimit_consumer.py)

`migrations/` is a workspace member that compiles frozen format-1 fixtures through `batter-migrations`'s build helper and `sqlx::migrate!`. [Migration consumer](migrations/Cargo.toml)
