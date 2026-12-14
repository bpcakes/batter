# Batter migration catalogs

Keep new SQL reviewable and move released SQL into small, immutable archives. Each build recreates the exact flat input to the application's own `sqlx::migrate!`. Existing databases keep their installation timestamps and checksums. The application still controls ledger names, dependency order, deployment and rollback. This crate has no runtime role in the service.

## Adopt the reader first

The build host needs a C toolchain for the Zstandard decoder (`zstd-sys`), including when this crate is used only in `[build-dependencies]`. The optional `pack` feature adds the publication code and `tempfile` for tools.

1. Add `batter-migrations` under `[build-dependencies]`, pinned to the same Batter revision as the [CLI](../batter-cli/README.md).
2. Run `batter migrations init --dir migrations` once. Commit `migrations/history.json` even while its pack list is empty. A missing inventory fails the build.
3. In `build.rs` create one `Embedder` from `env!("CARGO_MANIFEST_DIR")` and `OUT_DIR`, then call `embed` once per SQLx bundle. Relative paths use the manifest directory. Reusing a name in the same build fails before replacing the earlier export. Give each bundle a distinct name using only lowercase ASCII letters, digits and underscores so build outputs stay distinct on case-insensitive filesystems.

```rust
fn main() {
    let out = std::env::var_os("OUT_DIR").expect("Cargo sets OUT_DIR");
    batter_migrations::Embedder::new(env!("CARGO_MANIFEST_DIR"), out)
        .expect("invalid Cargo build directories")
        .embed("../../migrations", "application")
        .expect("invalid application migrations");
}
```

4. Keep the existing migrator and any application-specific configuration. Replace its macro expression with the generated expression.

```rust
pub static MIGRATOR: sqlx::migrate::Migrator =
    include!(concat!(env!("OUT_DIR"), "/application.rs"));
```

5. Include the whole migration directory in source snapshots, container builds and compiler cache keys. The helper registers the directory with Cargo. Switch test fixtures, version allocators, policy checks and release evidence to the same catalog. Inspect embedded migrations through the application's migrator, use `Catalog::load` or `ArchivedCatalog::load` for file identities, implement `BundleSource` for non-filesystem readers, or [export](../batter-cli/README.md) a temporary directory.
6. Verify fresh, already-current and upgrade databases before packing anything. Check SQLx descriptions, transaction markers and all ledger rows, including installation timestamps on rerun. Compare schema definitions and any separate managed-object state.

Readers can share a bundle while a publisher stages its changes. If the publisher holds the directory lock or the inventory changes during resolution, the reader returns `Error::InventoryChanged`. Reload the catalog after the pack finishes. Inspect other errors before retrying.

The [lifecycle example](../../examples/postgres-lifecycle) shows the reader-only state.

## Bundle contract

The root holds `history.json`, loose SQLx files and an optional `history/` directory. Regular files in the root whose names do not end in `.sql` are ignored, as SQLx ignores them, so notes, `.gitkeep`, `.DS_Store` and editor swap or backup files do not affect the catalog. A pre-adoption release may not contain the reserved paths `history` and `history.json`. `history/` holds only the packs listed in the inventory. `.gitkeep` and `.DS_Store` are ignored there and any other entry fails resolution.

Migration filenames use a nonnegative decimal `i64` version, an underscore, an ASCII description made of letters, digits, dots, underscores or hyphens, and `.sql`. Reversible files end in `.up.sql` and `.down.sql`. A forward file may stand alone. A rollback must have its matching up file in the same source. Duplicate numeric versions in either direction, directories in place of files, links and invalid UTF-8 SQL fail resolution.

Inventory format 1 records the release commit, compressed SHA-256 and member count for each append-only pack. A pack is a sorted, canonical GNU tar of regular files with fixed headers, compressed with Zstandard. Format 1 uses a GNU long-name record for filenames over 100 bytes, zero padding and exactly two final zero blocks. The reader checks headers and boundaries as it decompresses each pack. It validates all members before writing any file and never extracts archive paths directly. Original paths and SQL bytes, including line endings, remain unchanged.

Both compressed and expanded sizes are limited to 64 MiB **per pack**. Choose smaller release steps when needed. A catalog retains the SQL of all its files in memory, so total memory use grows with the complete migration history.

The inventory detects a missing `history.json` or missing, extra, or corrupt packs under `history/`; like stock SQLx, standalone catalog resolution cannot detect an individually omitted loose `.sql` file. In CI, run `batter migrations verify --at HEAD --base <parent>` on the committed packing change to compare the inventory and SQL with the parent. Keep the existing append-only policy on ordinary SQL changes. A pack is a storage change only. It never authorizes removing a migration from a ledger or editing SQL that a shared database has applied.

## Publish from a tool

Enable the `pack` feature for a writer. Load the adopted directory with `Catalog::load`, resolve the released catalog, then call `current.prepare_pack(&release, revision)?`. Check the proposed path with `pending.pack().filename()` before calling `pending.publish(root)?`. The [CLI](../batter-cli/README.md) handles Git ancestry, cleanliness and ignore rules.

Publication needs directory locks, hard links and renames on one filesystem. It validates a private staging directory, locks the bundle, checks the live snapshot again and publishes the verified archive before retiring any loose file. An interrupted change can leave duplicate inputs or unlisted history. Save any edits reported by `Error::Recovery` before restoring the clean bundle. Keep private `.batter-*` directories out of source packages.
