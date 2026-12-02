#!/usr/bin/env bash
# Exercise shutdown verification from the two source distributions.
set -euo pipefail
cd "$(dirname "$0")/.."
work="$(mktemp -d "${TMPDIR:-/tmp}/batter-shutdown-packages.XXXXXX")"
trap 'rm -rf -- "$work"' EXIT

python3 scripts/package.py --output "$work/source.zip"
python3 -m zipfile -e "$work/source.zip" "$work/source"
bash "$work/source/batter/.claude/skills/verify-shutdown-cleanup-authority/check.sh" --anchors

# Test the development dependency from the same package build as batter-core.
cargo package --locked --offline --allow-dirty --no-verify -p batter-test-support -p batter-core \
  --target-dir "$work/build"
for package in batter-test-support batter-core; do
  mkdir "$work/$package"
  tar -xf "$work"/build/package/"$package"-*.crate -C "$work/$package" --strip-components=1
done
# Give Cargo a workspace boundary even when TMPDIR is inside another checkout.
cat > "$work/Cargo.toml" <<'TOML'
[workspace]
members = ["batter-core", "batter-test-support"]
resolver = "3"

[patch.crates-io]
batter-test-support = { path = "batter-test-support" }
TOML
cp "$work/batter-core/Cargo.lock" "$work/Cargo.lock"
cp rust-toolchain.toml "$work/"
(
  cd "$work/batter-core"
  cargo test --offline --lib --test earlier_callback_interruptions
)
