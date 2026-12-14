# Batter CLI

Build the pinned tool with `cargo install --locked --path crates/batter-cli` from a Batter checkout. To share a lockfile with the [build helper](../batter-migrations/README.md), add `batter-cli` at the same revision as a direct dependency of a small tools package. Its executable owns the panic hook.

```rust
fn main() -> std::process::ExitCode {
    std::panic::set_hook(batter_cli::redacting_panic_hook());
    batter_cli::run(std::env::args_os(), std::env::vars_os().map(|(key, _)| key))
}
```

## Look up the current schema

Use `batter schema table public.accounts` for current columns and keys. Ask for `--references`, `--policies` or `--triggers` to investigate dependencies. [Configure a disposable setup](schema.md) and run `batter schema refresh` to build the local index. Lookups work offline and reject stale inputs.

## Read the complete migration history

Run in the consumer repository. Choose a different bundle with `--dir path/to/migrations` or use `--dir .` inside it. Git commands accept absolute paths and paths relative to the current directory, including `../../migrations`, within the worktree. Paths through symlinks in the checkout are rejected. Use `--at <git-ref>` to inspect an older checkout, including releases before adoption. The CLI reads raw Git blobs without switching branches. Legacy releases may contain regular non-SQL metadata alongside the migrations.

```sh
batter migrations list
batter migrations list --json
batter migrations show 20261024220000 --up
batter migrations show 20261024220000 --down
batter migrations search --limit 20 -- 'signup_follow_up_opt_outs'
batter migrations export target/complete-migrations
```

`show` writes the original bytes. `search` is a literal, case-sensitive search over both directions, with the original filename and line number. JSON includes version, direction, filename, byte count, SHA-384, pack membership and the pack inventory. Version allocators can use `list --archived` to read just the packs even while loose versions collide. `--archived` requires `history.json` both on disk and at the selected Git revision. A plain SQLx CLI or directory glob sees only loose files. Point external tools at a new export directory and regenerate it after changes.

## Pack a release

Land and deploy [reader support](../batter-migrations/README.md) before the first pack. Start from a clean migration tree with a known released ancestor. Retain the release commit in Git and fetch full history in the verification job.

```sh
batter migrations pack --revision <release-tag>
batter migrations verify --base HEAD
git diff --stat
git status --short migrations
```

The pack command selects the exact paths and bytes at that release, skipping files already packed. A later addition with a smaller numeric version stays loose. The command validates a staged catalog, publishes the archive and inventory, then moves each selected file to a private sibling directory. It deletes the moved file only after checking its bytes. It leaves Git staging and commits to you.

If packing stops, inspect the working tree and any `.batter-recovery-*` directories beside the bundle before restoring anything. Save unexpected edits from both locations. A changed file is retained at the reported recovery path. Restore the clean parent, remove only the newly created untracked pack and retry. Retry an overlapping build if it reports that the inventory changed.

Review the new `history/<digest>.tar.zst`, updated `history.json` and removed loose copies together. Keep new SQL in a separate change. Choose the release tag according to your deployment policy.

## Verify a packing commit

Before committing, `verify --base HEAD` compares the working tree with the committed parent. In CI, check out the candidate and compare **both committed revisions** so checkout conversions cannot hide a byte change.

```sh
batter migrations verify --at HEAD --base "$PARENT"
```

This checks that every migration filename and byte matches the parent, the adopted inventory and old packs survive, and each new pack matches its recorded ancestor. For ordinary changes, `batter migrations verify` validates the checked-out catalog.

A storage-only change can roll back to the reader-only release. Use the consumer's normal release compatibility checks for later schema changes.
