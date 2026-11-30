#!/usr/bin/env bash
# Model-check the runledger-postgres expired-lease handoff (LeaseHandoff.tla)
# with a pinned TLC, and compare every config with expected.tsv.
#
#   check.sh                 run every config in expected.tsv
#   check.sh NAME [NAME...]  run only these configs (file names without .cfg)
#
# A violation is recorded with the last step of TLC's shortest counterexample
# and its length in states (violates:<Invariant>@<Step>#<states>), so a new,
# shorter path to a known violation still shows up as UNEXPECTED. Exit 0 only
# when every run matches. TLC output for each run is kept under
# $LEASE_HANDOFF_OUT (default: a fresh temp directory).
# Overrides: TLA2TOOLS=/path/to/tla2tools.jar, JAVA=/path/to/java (Java 11+).
set -euo pipefail

here="$(cd "$(dirname "$0")" && pwd)"
tlc_version="1.7.4"
tlc_sha256="936a262061c914694dfd669a543be24573c45d5aa0ff20a8b96b23d01e050e88"
tlc_url="https://github.com/tlaplus/tlaplus/releases/download/v${tlc_version}/tla2tools.jar"
tlc_tool="http:tla2tools[url=${tlc_url},checksum=sha256:${tlc_sha256}]@${tlc_version}"
java_tool="java@temurin-25"

if [[ -z "${TLA2TOOLS:-}" || -z "${JAVA:-}" ]]; then
  command -v mise >/dev/null || {
    echo "mise is required (or set TLA2TOOLS and JAVA)" >&2
    exit 2
  }
  mise install --quiet "$java_tool" "$tlc_tool" >&2
fi
jar="${TLA2TOOLS:-$(mise where "$tlc_tool")/tla2tools.jar}"
java="${JAVA:-$(mise which java --tool "$java_tool")}"
[[ "$jar" = /* ]] || jar="$PWD/$jar"
case "$java" in
  /*) ;;
  */*) java="$PWD/$java" ;;
esac
if command -v sha256sum >/dev/null; then
  actual_sha="$(sha256sum "$jar" | cut -d' ' -f1)"
else
  actual_sha="$(shasum -a 256 "$jar" | cut -d' ' -f1)"
fi
if [[ "$actual_sha" != "$tlc_sha256" ]]; then
  echo "tla2tools.jar checksum mismatch: $actual_sha" >&2
  exit 2
fi

out="${LEASE_HANDOFF_OUT:-$(mktemp -d "${TMPDIR:-/tmp}/lease-handoff.XXXXXX")}"
mkdir -p "$out"
out="$(cd "$out" && pwd)"

expected_for() {
  awk -F'\t' -v name="$1" '$1 == name { print $2; found = 1 } END { if (!found) print "unrecorded" }' \
    "$here/expected.tsv"
}

if (($# > 0)); then
  names=("$@")
else
  names=()
  while IFS=$'\t' read -r name _; do
    [[ -z "$name" || "$name" == \#* ]] && continue
    names+=("$name")
  done <"$here/expected.tsv"
fi

status=0
for name in "${names[@]}"; do
  want="$(expected_for "$name")"
  log="$out/$name.out"
  (cd "$out" && "$java" -XX:+UseParallelGC -cp "$jar" tlc2.TLC \
    -workers 1 -metadir "$out/$name.states" \
    -config "$here/$name.cfg" "$here/LeaseHandoff.tla") >"$log" 2>&1 || true
  if grep -q "Model checking completed. No error has been found." "$log"; then
    got="pass"
  elif invariant="$(grep -o 'Invariant [A-Za-z]* is violated' "$log" | head -1)" && [[ -n "$invariant" ]]; then
    last_state="$(grep -o 'State [0-9]*: <[A-Za-z]*' "$log" | tail -1)"
    last_step="${last_state##*<}"
    trace_states="$(echo "$last_state" | sed 's/State \([0-9]*\):.*/\1/')"
    got="violates:$(echo "$invariant" | cut -d' ' -f2)@${last_step}#${trace_states}"
  else
    got="error"
  fi
  states="$(grep -o '[0-9,]* distinct states found' "$log" | tail -1 || true)"
  if [[ "$got" == "$want" ]]; then
    printf 'ok          %-40s %-46s %s\n' "$name" "$got" "$states"
  else
    printf 'UNEXPECTED  %-40s expected %-23s got %s  (%s)\n' "$name" "$want" "$got" "$log"
    status=1
  fi
done
echo "TLC output: $out"
exit "$status"
