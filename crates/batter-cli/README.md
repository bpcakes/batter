# Batter CLI

Build the pinned tool with `cargo install --locked --path crates/batter-cli` from a Batter checkout. A consumer can instead depend on `batter-cli` in a small tools package and call `batter_cli::run(std::env::args_os(), std::env::vars_os().map(|(key, _)| key))` from its entrypoint. This keeps the tool and [build helper](../batter-migrations/README.md) on the same lockfile.

## Look up the current schema

Use `batter schema table public.accounts` for current columns and keys. Ask for `--references`, `--policies` or `--triggers` to investigate dependencies. [Configure a disposable setup](schema.md) and run `batter schema refresh` to build the local index. Lookups work offline and reject stale inputs.

## Read the complete migration history

Run in the consumer repository. Choose a different bundle with `--dir path/to/migrations`. Use `--at <git-ref>` to inspect an older checkout, including releases before adoption. The CLI reads raw Git blobs without switching branches.

```sh
batter migrations list
batter migrations list --json
batter migrations show 20261024220000 --up
batter migrations show 20261024220000 --down
batter migrations search --limit 20 -- 'signup_follow_up_opt_outs'
batter migrations export target/complete-migrations
```

`show` writes the original bytes. `search` is a literal, case-sensitive search over both directions, with the original filename and line number. JSON includes version, direction, filename, byte count, SHA-384, pack membership and the pack inventory. Version allocators can use `list --archived` to read just the packs even while loose versions collide. A plain SQLx CLI or directory glob sees only loose files. Point external tools at a new export directory and regenerate it after changes.

## Pack a release

Land and deploy [reader support](../batter-migrations/README.md) before the first pack. Start from a clean migration tree with a known released ancestor. Retain the release commit in Git and fetch full history in the verification job.

```sh
batter migrations pack --revision <release-tag>
batter migrations verify --base HEAD
git diff --stat
git status --short migrations
```

The pack command selects the exact paths and bytes at that release, skipping files already packed. A later addition with a smaller numeric version stays loose. The command stages and validates the new catalog, writes the archive and inventory, then removes only the corresponding loose copies. It leaves Git staging and commits to you. If interrupted, restore the migration tree from the clean parent, remove only the newly created untracked pack and retry.

Review the new `history/<digest>.tar.zst`, updated `history.json` and removed loose copies together. Keep new SQL in a separate change. In CI, run `batter migrations verify --base "$PARENT"` on a packing change. This proves that every filename and byte matches the parent, old packs are intact and each new pack matches its recorded ancestor. Choose the release tag according to your deployment policy. On ordinary changes `batter migrations verify` validates the catalog itself.

A storage-only change can roll back to the reader-only release. Use the consumer's normal release compatibility checks for later schema changes.
