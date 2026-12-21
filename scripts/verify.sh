#!/usr/bin/env bash
# --bootstrap intentionally formats the initial authored snapshot and resolves
# dependencies. Later runs require and preserve the resulting Cargo.lock.
set -euo pipefail
cd "$(dirname "$0")/.."

usage() {
  printf 'Usage: %s [--bootstrap] [--suite checks|workspace|features|consumers]\n' "$0" >&2
  exit 2
}

bootstrap=false
suite=all
while [[ $# -gt 0 ]]; do
  case "$1" in
    --bootstrap) bootstrap=true; shift ;;
    --suite)
      case "${2:-}" in
        checks|workspace|features|consumers) suite="$2"; shift 2 ;;
        *) usage ;;
      esac
      ;;
    *) usage ;;
  esac
done
for tool in cargo rustc rustfmt python3; do
  if ! command -v "$tool" >/dev/null 2>&1; then
    printf 'Required tool missing: %s. No Rust checks were run.\n' "$tool" >&2
    exit 127
  fi
done
python3 -c 'import sys; sys.exit("Python 3.9 or newer is required; no Rust checks were run." if sys.version_info < (3, 9) else 0)'
rustc --version --verbose
cargo --version
if [[ "$bootstrap" == true ]]; then
  printf 'Bootstrap: formatting sources and generating a lockfile if absent.\n'
  cargo fmt --all
  if [[ ! -f Cargo.lock ]]; then
    cargo generate-lockfile
  fi
fi
if [[ ! -f Cargo.lock ]]; then
  printf 'Cargo.lock is absent. Run this script with --bootstrap once; review and commit the result.\n' >&2
  exit 2
fi
printf 'Workspace tests require loopback TCP sockets, Unix subprocess permissions and a host certificate store.\n'
if [[ "$suite" == all || "$suite" == checks ]]; then
  cargo fmt --all -- --check
  bash scripts/check_file_budget.sh
  python3 scripts/check_workspace_contracts.py
  # Changing Clippy arguments between selections invalidates shared dependency fingerprints.
  lint_flags=(-D warnings -D clippy::mod_module_files)
  cargo clippy --workspace --all-targets --all-features --locked -- "${lint_flags[@]}"
  cargo clippy -p runlimit-core -p runlimit-memory -p runlimit-postgres -p runlimit-http -p runlimit-axum --all-targets --locked -- "${lint_flags[@]}"
  # The quota recorder is optional when using native backends without HTTP.
  cargo clippy -p batter-runlimit --all-targets --no-default-features --features memory,postgres --locked -- "${lint_flags[@]}"
  # The reader build dependency compiles without the optional `pack` feature.
  cargo clippy -p batter-migrations --all-targets --no-default-features --locked -- "${lint_flags[@]}"
  # The reference package's default build excludes its opt-in metrics exporter.
  cargo clippy -p batter-example-reference-service --all-targets --locked -- "${lint_flags[@]}"
  # Feature-gated flags code the all-features workspace run cannot see: the bare
  # catalog crate, and the adapter declared-only, with the store, and with the
  # HTTP and job integrations but no store.
  cargo clippy -p batter-flags-core --all-targets --no-default-features --locked -- "${lint_flags[@]}"
  cargo clippy -p batter-flags --all-targets --no-default-features --locked -- "${lint_flags[@]}"
  cargo clippy -p batter-flags --all-targets --no-default-features --features postgres --locked -- "${lint_flags[@]}"
  cargo clippy -p batter-flags --all-targets --no-default-features --features axum,runledger --locked -- "${lint_flags[@]}"
fi
case "$suite" in
  all) python3 scripts/test_matrix.py workspace ;;
  workspace) python3 scripts/test_matrix.py workspace-debug ;;
esac
if [[ "$suite" == all || "$suite" == checks ]]; then
  python3 scripts/test_matrix.py no-default-features
fi
case "$suite" in
  all) python3 scripts/test_matrix.py doctests features sources runlimit ;;
  features) python3 scripts/test_matrix.py features ;;
  consumers) python3 scripts/test_matrix.py doctests sources runlimit release ;;
esac
if [[ "$suite" == all || "$suite" == features ]]; then
  python3 scripts/test_matrix.py flags
fi
if [[ "$suite" == all || "$suite" == checks ]]; then
  python3 scripts/test_matrix.py scripts
  RUSTDOCFLAGS="${RUSTDOCFLAGS:-} -D warnings" cargo doc --workspace --all-features --no-deps --locked
  RUSTDOCFLAGS="${RUSTDOCFLAGS:-} -D warnings" cargo doc -p batter-outbound-http --no-default-features --no-deps --locked
  python3 scripts/check_http_smokes.py
fi
