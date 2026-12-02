#!/usr/bin/env bash
# Check the shutdown cleanup-authority model against the code it describes.
#
#   check.sh             anchors, drift notice, and the two reduced model checks:
#                        one runtime, then two runtimes of which one is a quiet
#                        peer (instants 0..1; about two minutes)
#   check.sh --anchors   baseline, anchors, and sync-commit check without Java/TLC
#   check.sh --mutants   also prove that each rule fails on a broken variant
#   check.sh --deep      also run the reduced checks with instants 0..2
#   check.sh --full      also explore two unrestricted runtimes (about an hour)
#
# Exit 0: every rule holds. Exit 1: a rule broke, or a broken variant passed.
# Exit 2: the model no longer matches the code (anchor), or the tools are missing.
set -euo pipefail

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd -P)"
root="$(cd "$here/../../.." && pwd -P)"
model="$here/model"
tlc_version="1.7.4"
tlc_sha256="936a262061c914694dfd669a543be24573c45d5aa0ff20a8b96b23d01e050e88"
tlc_url="https://github.com/tlaplus/tlaplus/releases/download/v${tlc_version}/tla2tools.jar"

run_anchors=false
run_mutants=false
run_deep=false
run_full=false
for arg in "$@"; do
  case "$arg" in
    --anchors) run_anchors=true ;;
    --mutants) run_mutants=true ;;
    --deep) run_deep=true ;;
    --full) run_full=true ;;
    *) echo "unknown argument: $arg" >&2; exit 2 ;;
  esac
done
if $run_anchors && { $run_mutants || $run_deep || $run_full; }; then
  echo "--anchors cannot be combined with model exploration options" >&2
  exit 2
fi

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
  !enabled && /^QuietPeers[[:space:]]*=[[:space:]]*[{][[:space:]]*[}]$/ { quiet++; next }
  !enabled && /^SYMMETRY[[:space:]]+ComponentSymmetry$/ { symmetry++; next }
  !enabled && /^INVARIANTS$/ { enabled = 1; next }
  enabled && /^[[:alpha:]][[:alnum:]_]*$/ { print $1; next }
  { exit 2 }
  END { if (spec != 1 || constants != 1 || components != 1 || bound != 1 ||
            mutation != 1 || quiet != 1 || symmetry != 1 || !enabled) exit 2 }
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
while IFS=$'\t' read -r file count text part || [ -n "$file" ]; do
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
if [ "${#covered[@]}" -eq 0 ]; then
  echo "FAIL: no source anchors in $here/anchors.tsv" >&2
  exit 2
fi
if [ "$anchor_failures" -gt 0 ]; then
  echo
  echo "FAIL: $anchor_failures anchored line(s) changed. The model may no longer describe"
  echo "the code. See 'Maintain the correspondence' in $here/SKILL.md."
  exit 2
fi
echo "ok   anchors: the code lines the model depends on are unchanged"

# --- 2. Drift since the last confirmed commit --------------------------------
sync_line="$(grep -E '^Sync commit:' "$here/SKILL.md" | head -1 || true)"
sync="$(sed -nE 's/^Sync commit: `([0-9a-f]{7,40})`$/\1/p' <<< "$sync_line")"
if [ -n "$sync_line" ] && [ -z "$sync" ]; then
  echo "FAIL: malformed Sync commit line in $here/SKILL.md: $sync_line" >&2
  exit 2
fi
drift=""
if [ -z "$sync" ]; then
  drift="(sync commit is not recorded in SKILL.md)"
elif [ ! -e "$root/.git" ]; then
  echo "skip sync-commit comparison: source tree has no Git metadata"
elif git -C "$root" cat-file -e "$sync^{commit}" 2>/dev/null; then
  if ! drift="$(git -C "$root" diff --name-only "$sync" -- "${covered[@]}")"; then
    echo "FAIL: cannot compare covered files with sync commit '$sync'" >&2
    exit 2
  fi
elif [ "$(git -C "$root" rev-parse --is-shallow-repository 2>/dev/null)" = "true" ]; then
  drift="(sync commit '$sync' is outside this shallow clone)"
else
  echo "FAIL: sync commit '$sync' in $here/SKILL.md is not in this repository" >&2
  exit 2
fi

report_drift() {
  if [ -n "$drift" ]; then
    echo
    echo "NOTE: covered files changed since sync commit ${sync:-unknown}:"
    while IFS= read -r line; do printf '  %s\n' "$line"; done <<< "$drift"
    echo "Compare the changed code with its actions in anchors.tsv before moving the sync commit."
  fi
}

if $run_anchors; then
  report_drift
  exit 0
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
  local components="$1" bound="$2" mutation="$3" quiet="$4" symmetry="$5" rules="$6"
  printf 'SPECIFICATION Spec\nCONSTANTS\n  Components = %s\n  MaxTime = %s\n  Mutation = "%s"\n  QuietPeers = %s\n' \
    "$components" "$bound" "$mutation" "$quiet"
  if [ "$symmetry" = on ]; then echo "SYMMETRY ComponentSymmetry"; fi
  echo "INVARIANTS"
  printf '%s\n' "$rules" | sed 's/^/  /'
}

# The shapes the model is explored in. A quiet peer is the second runtime with
# choices removed (QuietStep in the model), so the first two are subsets of the
# third and a rule they break is broken in the unrestricted model too.
shape_components() { if [ "$1" = one ]; then echo "{a}"; else echo "{a, b}"; fi; }
shape_quiet() { if [ "$1" = quiet ]; then echo "{b}"; else echo "{}"; fi; }
shape_label() {
  case "$1" in
    one) echo "one runtime" ;;
    quiet) echo "two runtimes, one a quiet peer" ;;
    full) echo "two unrestricted runtimes" ;;
  esac
}

# check_shape <one|quiet|full> <last instant>
check_shape() {
  local shape="$1" bound="$2" symmetry=off label
  if [ "$shape" = full ]; then symmetry=on; fi
  label="$(shape_label "$1") (instants 0..$2)"
  local config="$work/$label.cfg" out="$work/$label.out" code=0
  write_config "$(shape_components "$shape")" "$bound" none "$(shape_quiet "$shape")" "$symmetry" \
    "$baseline_rules" > "$config"
  tlc "$config" "$out" || code=$?
  if [ "$code" -eq 0 ]; then
    echo "ok   $label: $(grep -E 'distinct states found, 0 states left' "$out" | sed -E 's/^[0-9]+ states generated, //; s/, 0 states left on queue\.//')"
  elif [ "$code" -eq 12 ]; then
    local rule replay
    rule="$(violated_rule "$out")"
    replay="$(mktemp -d "$here/last-failure.XXXXXX")"
    cp "$out" "$replay/tlc.out"
    write_config "$(shape_components "$shape")" "$bound" none "$(shape_quiet "$shape")" off \
      "$baseline_rules" > "$replay/Trace.cfg"
    echo "FAIL $label: rule $rule is broken. Steps (model action names):"
    show_path "$out"
    echo "     Full TLC output: $replay/tlc.out"
    case "$shape" in
      one) echo "     Replay this violation with one runtime using $replay/Trace.cfg." ;;
      quiet)
        echo "     The one-runtime check passed. Replay this violation with the quiet peer"
        echo "     using $replay/Trace.cfg."
        ;;
      full)
        echo "     The reduced checks passed. Replay this violation with two unrestricted"
        echo "     runtimes and without symmetry using $replay/Trace.cfg."
        ;;
    esac
    status=1
  else
    cp "$out" "$here/last-failure.out"
    echo "FAIL $label: TLC stopped with exit code $code; see $here/last-failure.out"
    status=2
  fi
}

# The cheap one-runtime check goes first: a violation it finds is the shortest
# to read, and the two-runtime checks are skipped.
check_reduced() {
  check_shape one "$1"
  if [ "$status" -eq 0 ]; then check_shape quiet "$1"; fi
}

check_reduced 1

# --- 5. Each rule can fail ---------------------------------------------------
# A broken variant counts as caught when a reduced check breaks its rule. Most
# need one runtime; the rest need a peer that reveals an earlier stop clock.
if $run_mutants && [ "$status" -eq 0 ]; then
  for entry in "${mutants[@]}"; do
    mutation="${entry%% *}"
    rule="${entry##* }"
    caught=""
    for shape in one quiet; do
      config="$work/$mutation.$rule.$shape.cfg"
      out="$work/$mutation.$rule.$shape.out"
      write_config "$(shape_components "$shape")" 1 "$mutation" "$(shape_quiet "$shape")" off \
        "$rule" > "$config"
      code=0
      tlc "$config" "$out" || code=$?
      if [ "$code" -eq 12 ] && [ "$(violated_rule "$out")" = "$rule" ]; then
        caught="$shape"
        break
      elif [ "$code" -ne 0 ] && [ "$code" -ne 12 ]; then
        evidence="$(mktemp -d "$here/last-failure.XXXXXX")"
        cp "$config" "$evidence/Mutation.cfg"
        cp "$out" "$evidence/tlc.out"
        echo "FAIL broken variant $mutation: TLC stopped with exit code $code; see $evidence/tlc.out"
        status=2
        break 2
      fi
    done
    if [ -n "$caught" ]; then
      echo "ok   broken variant $mutation is caught by $rule ($(shape_label "$caught"))"
    else
      echo "FAIL broken variant $mutation was not caught by $rule in either reduced check"
      status=1
    fi
  done
fi

# --- 6. Larger explorations --------------------------------------------------
if $run_deep && [ "$status" -eq 0 ]; then
  check_reduced 2
fi

if $run_full && [ "$status" -eq 0 ]; then
  check_shape full 1
elif [ "$status" -eq 0 ]; then
  echo "skip $(shape_label full) (instants 0..1): add --full; it takes about an hour"
fi

report_drift
exit "$status"
