#!/usr/bin/env bash
# Check the shutdown cleanup-authority model against the code it describes.
#
#   check.sh             anchors, drift notice, model check (instants 0..1)
#   check.sh --mutants   also prove that each rule fails on a broken variant
#   check.sh --deep      also run the model with instants 0..2 (slow)
#
# Exit 0: every rule holds. Exit 1: a rule broke, or a broken variant passed.
# Exit 2: the model no longer matches the code (anchor), or the tools are missing.
set -euo pipefail

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
root="$(git -C "$here" rev-parse --show-toplevel)"
model="$here/model"
tlc_version="1.7.4"
tlc_sha256="936a262061c914694dfd669a543be24573c45d5aa0ff20a8b96b23d01e050e88"
tlc_url="https://github.com/tlaplus/tlaplus/releases/download/v${tlc_version}/tla2tools.jar"

run_mutants=false
run_deep=false
for arg in "$@"; do
  case "$arg" in
    --mutants) run_mutants=true ;;
    --deep) run_deep=true ;;
    *) echo "unknown argument: $arg" >&2; exit 2 ;;
  esac
done

# Each broken variant of the code, and the rule that must catch it.
mutants=(
  "no_core_reconcile FinalizersRunOnlyWhenProvenStopped"
  "no_core_reconcile OutcomeMatchesWhatHappened"
  "reconcile_strict_gt FinalizersRunOnlyWhenProvenStopped"
  "no_fail_on_tighten OverlapClosesAdmission"
  "support_without_settled_work SupportStopsEarlyOnlyWhenProvenStopped"
  "cleanup_ignores_abort FinalizersRequireObservedWrappers"
  "conservative_permits_prior FinalizersRunOnlyWhenProvenStopped"
  "native_reconcile_le RuntimeReportHonorsEnclosingClock"
  "native_ignores_enclosing RuntimeReportHonorsEnclosingClock"
  "native_snapshot_only RuntimeReportHonorsEnclosingClock"
  "per_record_cutoff FrozenRecordsHonorClock"
)

# --- 1. The model still describes the code -----------------------------------
anchor_failures=0
covered=()
while IFS=$'\t' read -r file count text part; do
  case "$file" in ''|\#*) continue ;; esac
  covered+=("$file")
  if [ ! -f "$root/$file" ]; then
    echo "ANCHOR  $file is missing (model element: $part)"
    anchor_failures=$((anchor_failures + 1))
    continue
  fi
  got="$(grep -cF -- "$text" "$root/$file" || true)"
  if [ "$got" != "$count" ]; then
    echo "ANCHOR  $file: expected $count line(s) containing"
    echo "          $text"
    echo "        found $got. Model element to re-confirm: $part"
    anchor_failures=$((anchor_failures + 1))
  fi
done < "$here/anchors.tsv"
if [ "$anchor_failures" -gt 0 ]; then
  echo
  echo "FAIL: $anchor_failures anchored line(s) changed. The model may no longer describe"
  echo "the code. Follow 'When an anchor fails' in $here/SKILL.md."
  exit 2
fi
echo "ok   anchors: the code lines the model depends on are unchanged"

# --- 2. Drift since the last confirmed commit --------------------------------
sync="$(sed -n 's/^Sync commit: `\([0-9a-f]*\)`.*/\1/p' "$here/SKILL.md" | head -1)"
drift=""
if [ -n "$sync" ] && git -C "$root" cat-file -e "$sync^{commit}" 2>/dev/null; then
  drift="$(git -C "$root" diff --name-only "$sync" -- $(printf '%s\n' "${covered[@]}" | sort -u) || true)"
else
  drift="(sync commit '$sync' is not in this repository)"
fi

# --- 3. Tools ----------------------------------------------------------------
if [ -n "${JAVA:-}" ]; then
  java_cmd=("$JAVA")
elif java -version >/dev/null 2>&1; then
  java_cmd=(java)
elif command -v mise >/dev/null 2>&1; then
  java_cmd=(mise exec java@temurin-25 -- java)
else
  echo "FAIL: no Java runtime. Install Java 11 or later, or set JAVA." >&2
  exit 2
fi

sha256_of() {
  if command -v sha256sum >/dev/null 2>&1; then sha256sum "$1" | cut -d' ' -f1
  else shasum -a 256 "$1" | cut -d' ' -f1; fi
}
jar="${TLA2TOOLS_JAR:-${XDG_CACHE_HOME:-$HOME/.cache}/batter-formal/tla2tools-${tlc_version}.jar}"
case "$jar" in /*) ;; *) jar="$PWD/$jar" ;; esac
if [ ! -f "$jar" ]; then
  mkdir -p "$(dirname "$jar")"
  echo "fetching TLC $tlc_version to $jar"
  curl -fsSL -o "$jar.part" "$tlc_url"
  mv "$jar.part" "$jar"
fi
if [ "$(sha256_of "$jar")" != "$tlc_sha256" ]; then
  echo "FAIL: $jar is not tla2tools $tlc_version (sha256 mismatch)." >&2
  exit 2
fi

work="$(mktemp -d "${TMPDIR:-/tmp}/cleanup-authority.XXXXXX")"
trap 'rm -rf "$work"' EXIT

# tlc <config file> <output file>; returns TLC's exit code (0 pass, 12 rule broken)
tlc() {
  local meta="$work/meta.$RANDOM"
  mkdir -p "$meta"
  (cd "$model" && "${java_cmd[@]}" -XX:+UseParallelGC -cp "$jar" tlc2.TLC \
    -workers auto -metadir "$meta" -config "$1" CleanupAuthority.tla) > "$2" 2>&1
}

show_path() {
  grep -E '^State [0-9]+: ' "$1" | sed -E 's/^State 1: <Initial predicate>/  1. (start)/; s/^State ([0-9]+): <([A-Za-z]+) .*/  \1. \2/'
}

# --- 4. The rules hold -------------------------------------------------------
status=0
check_config() {
  local label="$1" config="$2" out="$work/$1.out"
  local code=0
  tlc "$config" "$out" || code=$?
  if [ "$code" -eq 0 ]; then
    echo "ok   $label: $(grep -E 'distinct states found, 0 states left' "$out" | sed -E 's/^[0-9]+ states generated, //; s/, 0 states left on queue\.//')"
  elif [ "$code" -eq 12 ]; then
    local rule
    rule="$(sed -n 's/^Error: Invariant \(.*\) is violated\./\1/p' "$out" | head -1)"
    cp "$out" "$here/last-failure.out"
    echo "FAIL $label: rule $rule is broken. Steps (model action names):"
    show_path "$out"
    echo "     Full TLC output: $here/last-failure.out"
    local one=0
    tlc "$model/TraceOne.cfg" "$work/one.out" || one=$?
    if [ "$one" -eq 12 ]; then
      echo "     A rule also breaks with one runtime. Read it with the pstack /statechart"
      echo "     skill on model/TraceOne.cfg, which takes seconds (see SKILL.md)."
    else
      echo "     It needs two runtimes. Read it with the pstack /statechart skill on"
      echo "     model/Trace.cfg, which can take more than 15 minutes (see SKILL.md)."
    fi
    status=1
  else
    cp "$out" "$here/last-failure.out"
    echo "FAIL $label: TLC stopped with exit code $code; see $here/last-failure.out"
    status=2
  fi
}

check_config "model (instants 0..1)" "$model/CleanupAuthority.cfg"

if $run_deep && [ "$status" -eq 0 ]; then
  sed 's/MaxTime = 1/MaxTime = 2/' "$model/CleanupAuthority.cfg" > "$work/deep.cfg"
  check_config "model (instants 0..2)" "$work/deep.cfg"
fi

# --- 5. Each rule can fail ---------------------------------------------------
if $run_mutants && [ "$status" -eq 0 ]; then
  for entry in "${mutants[@]}"; do
    mutation="${entry%% *}"
    rule="${entry##* }"
    config="$work/$mutation.$rule.cfg"
    printf 'SPECIFICATION Spec\nCONSTANTS\n  Components = {a, b}\n  MaxTime = 1\n  Mutation = "%s"\nSYMMETRY ComponentSymmetry\nINVARIANTS\n  %s\n' \
      "$mutation" "$rule" > "$config"
    code=0
    tlc "$config" "$work/$mutation.$rule.out" || code=$?
    if [ "$code" -eq 12 ] && grep -q "Invariant $rule is violated" "$work/$mutation.$rule.out"; then
      echo "ok   broken variant $mutation is caught by $rule"
    else
      echo "FAIL broken variant $mutation was not caught by $rule (TLC exit $code)"
      status=1
    fi
  done
fi

if [ -n "$drift" ]; then
  echo
  echo "NOTE: covered files changed since sync commit ${sync:-unknown}:"
  printf '  %s\n' $drift
  echo "Confirm the model still describes them (SKILL.md, 'Coverage'), then move the sync commit."
fi
exit "$status"
