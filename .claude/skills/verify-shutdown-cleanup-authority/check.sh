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
  "no_record_prior OverlapClosesAdmission"
  "wait_for_wrapper_join OverlapClosesAdmission"
  "admission_ignores_failure OverlapClosesAdmission"
  "support_without_settled_work SupportStopsEarlyOnlyWhenProvenStopped"
  "support_uses_finished SupportStopsEarlyOnlyWhenProvenStopped"
  "cleanup_ignores_abort FinalizersRequireObservedWrappers"
  "cleanup_ignores_unjoined FinalizersRequireObservedWrappers"
  "closed_support_is_finished SupportNeedsCancellation"
  "native_stop_as_prior RuntimeReportHonorsEnclosingClock"
  "joined_failure_as_clean OutcomeMatchesWhatHappened"
  "unexpected_exit_as_success OutcomeMatchesWhatHappened"
  "wrapper_rejects_prior OutcomeMatchesWhatHappened"
  "conservative_permits_prior FinalizersRunOnlyWhenProvenStopped"
  "native_reconcile_le RuntimeReportHonorsEnclosingClock"
  "native_ignores_enclosing RuntimeReportHonorsEnclosingClock"
  "native_snapshot_only RuntimeReportHonorsEnclosingClock"
  "per_record_cutoff FrozenRecordsHonorClock"
)

# Every mutant expectation must also be an enabled invariant of the good
# model. Read the maintained one-identifier-per-line TLC configuration.
baseline="$model/CleanupAuthority.cfg"
baseline_rules="$(awk '
  index($0, "(*") { exit 2 }
  { sub(/\\\*.*/, ""); gsub(/^[[:space:]]+|[[:space:]]+$/, "") }
  !length { next }
  !enabled && /^SPECIFICATION[[:space:]]+Spec$/ { spec++; next }
  !enabled && /^CONSTANTS$/ { constants++; next }
  !enabled && /^Components[[:space:]]*=[[:space:]]*[{][[:space:]]*a[[:space:]]*,[[:space:]]*b[[:space:]]*[}]$/ { components++; next }
  !enabled && /^MaxTime[[:space:]]*=[[:space:]]*1$/ { bound++; next }
  !enabled && /^Mutation[[:space:]]*=[[:space:]]*"none"$/ { mutation++; next }
  !enabled && /^SYMMETRY[[:space:]]+ComponentSymmetry$/ { symmetry++; next }
  !enabled && /^INVARIANTS$/ { enabled = 1; next }
  enabled && /^[[:alpha:]][[:alnum:]_]*$/ { print $1; next }
  { exit 2 }
  END { if (spec != 1 || constants != 1 || components != 1 || bound != 1 ||
            mutation != 1 || symmetry != 1 || !enabled) exit 2 }
' "$baseline")" || { echo "Invalid baseline bounds or invariant inventory in $baseline" >&2; exit 2; }
for entry in TypeOK "${mutants[@]}"; do
  rule="${entry##* }"
  if ! grep -Fxq "$rule" <<< "$baseline_rules"; then
    echo "Missing required baseline invariant: $rule" >&2
    exit 2
  fi
done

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
  echo "the code. See 'Maintain the correspondence' in $here/SKILL.md."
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
absolute_path() {
  case "$1" in /*) printf '%s\n' "$1" ;; *) printf '%s/%s\n' "$PWD" "$1" ;; esac
}
if [ -n "${JAVA:-}" ]; then
  executable="$(command -v "$JAVA")" || { echo "FAIL: cannot locate JAVA=$JAVA" >&2; exit 2; }
  java_cmd=("$(absolute_path "$executable")")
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
jar="$(absolute_path "$jar")"
verify_jar() {
  if [ "$(sha256_of "$1")" != "$tlc_sha256" ]; then
    echo "$1 is not tla2tools $tlc_version (sha256 mismatch)." >&2
    return 2
  fi
}
# User-supplied files must match the pin. The managed cache can recover a
# corrupt file left by an interrupted download with an earlier checker.
ensure_jar() {
  if [ -f "$jar" ]; then
    if verify_jar "$jar"; then return 0; fi
    if [ -n "${TLA2TOOLS_JAR:-}" ]; then return 2; fi
  fi
  mkdir -p "$(dirname "$jar")" || exit 2
  echo "fetching TLC $tlc_version to $jar"
  (
    part="$(mktemp "$jar.part.XXXXXX")" || exit 2
    trap 'rm -f "$part"' EXIT
    curl -fsSL -o "$part" "$tlc_url" || exit 2
    verify_jar "$part"
    mv -f "$part" "$jar" || exit 2
  )
}
ensure_jar

export TMPDIR="$(absolute_path "${TMPDIR:-/tmp}")"
work="$(mktemp -d "$TMPDIR/cleanup-authority.XXXXXX")" || exit 2
trap 'rm -rf "$work"' EXIT

# tlc <config file> <output file>; returns TLC's exit code (0 pass, 12 rule broken)
tlc() {
  local meta="$work/meta.$RANDOM"
  mkdir -p "$meta"
  (cd "$model" && "${java_cmd[@]}" -XX:+UseParallelGC -cp "$jar" tlc2.TLC \
    -workers auto -metadir "$meta" -config "$1" CleanupAuthority.tla) > "$2" 2>&1 || return $?
  if ! grep -Eq '^[0-9]+ states generated, [1-9][0-9]* distinct states found, 0 states left on queue\.$' "$2"; then
    echo "Missing TLC completion summary with a nonempty explored state space." >> "$2"
    return 2
  fi
}

violated_rule() {
  sed -nE 's/^Error: Invariant ([^ ]+) is violated(\.| by the initial state:).*$/\1/p' "$1" | head -1
}

show_path() {
  sed -nE '/^State [0-9]+: /{
    s/^State 1: <Initial predicate>/  1. (start)/
    s/^State ([0-9]+): <([A-Za-z]+) .*/  \1. \2/
    p
  }' "$1"
}

# --- 4. The rules hold -------------------------------------------------------
status=0
write_config() {
  local components="$1" bound="$2" mutation="$3" symmetry="$4" rules="$5"
  printf 'SPECIFICATION Spec\nCONSTANTS\n  Components = %s\n  MaxTime = %s\n  Mutation = "%s"\n' \
    "$components" "$bound" "$mutation"
  if [ "$symmetry" = on ]; then echo "SYMMETRY ComponentSymmetry"; fi
  echo "INVARIANTS"
  printf '%s\n' "$rules" | sed 's/^/  /'
}

check_config() {
  local bound="$1" config="$2" label="model (instants 0..$1)" out="$work/model (instants 0..$1).out"
  local code=0
  tlc "$config" "$out" || code=$?
  if [ "$code" -eq 0 ]; then
    echo "ok   $label: $(grep -E 'distinct states found, 0 states left' "$out" | sed -E 's/^[0-9]+ states generated, //; s/, 0 states left on queue\.//')"
  elif [ "$code" -eq 12 ]; then
    local rule
    rule="$(violated_rule "$out")"
    local replay one=0
    replay="$(mktemp -d "$here/last-failure.XXXXXX")"
    cp "$out" "$replay/tlc.out"
    write_config "{a, b}" "$bound" none off "$baseline_rules" > "$replay/Trace.cfg"
    write_config "{a}" "$bound" none off "$baseline_rules" > "$replay/TraceOne.cfg"
    echo "FAIL $label: rule $rule is broken. Steps (model action names):"
    show_path "$out"
    echo "     Full TLC output: $replay/tlc.out"
    tlc "$replay/TraceOne.cfg" "$replay/one.out" || one=$?
    if [ "$one" -eq 12 ] && [ "$(violated_rule "$replay/one.out")" = "$rule" ]; then
      echo "     Replay this violation with one runtime using $replay/TraceOne.cfg."
    elif [ "$one" -eq 0 ]; then
      echo "     The one-runtime check passed. Replay using $replay/Trace.cfg."
    else
      echo "     The one-runtime check did not reproduce $rule. See $replay/one.out."
      echo "     Replay the original configuration without symmetry using $replay/Trace.cfg."
    fi
    status=1
  else
    cp "$out" "$here/last-failure.out"
    echo "FAIL $label: TLC stopped with exit code $code; see $here/last-failure.out"
    status=2
  fi
}

check_config 1 "$baseline"

if $run_deep && [ "$status" -eq 0 ]; then
  write_config "{a, b}" 2 none on "$baseline_rules" > "$work/deep.cfg"
  check_config 2 "$work/deep.cfg"
fi

# --- 5. Each rule can fail ---------------------------------------------------
if $run_mutants && [ "$status" -eq 0 ]; then
  for entry in "${mutants[@]}"; do
    mutation="${entry%% *}"
    rule="${entry##* }"
    config="$work/$mutation.$rule.cfg"
    write_config "{a, b}" 1 "$mutation" on "$rule" > "$config"
    code=0
    tlc "$config" "$work/$mutation.$rule.out" || code=$?
    if [ "$code" -eq 12 ] && [ "$(violated_rule "$work/$mutation.$rule.out")" = "$rule" ]; then
      echo "ok   broken variant $mutation is caught by $rule"
    elif [ "$code" -eq 0 ] || [ "$code" -eq 12 ]; then
      echo "FAIL broken variant $mutation was not caught by $rule (TLC exit $code)"
      status=1
    else
      evidence="$(mktemp -d "$here/last-failure.XXXXXX")"
      cp "$config" "$evidence/Mutation.cfg"
      cp "$work/$mutation.$rule.out" "$evidence/tlc.out"
      echo "FAIL broken variant $mutation: TLC stopped with exit code $code; see $evidence/tlc.out"
      status=2
      break
    fi
  done
fi

if [ -n "$drift" ]; then
  echo
  echo "NOTE: covered files changed since sync commit ${sync:-unknown}:"
  printf '  %s\n' $drift
  echo "Compare the changed code with its actions in anchors.tsv before moving the sync commit."
fi
exit "$status"
