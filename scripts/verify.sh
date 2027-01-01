#!/usr/bin/env bash
# Runs the formal verification; see verification/README.md.
# Usage: scripts/verify.sh [kani|lean|tla]...  (default: all three)
#
# Needs cargo-kani 0.69.0 for `kani', elan for `lean' and Java for `tla'.
# Set TLA2TOOLS_JAR to reuse a downloaded tla2tools.jar.
set -euo pipefail

TLA_VERSION=1.7.4
TLA_SHA256=936a262061c914694dfd669a543be24573c45d5aa0ff20a8b96b23d01e050e88

root=$(cd "$(dirname "$0")/.." && pwd)
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT

timed() {
  local name=$1 start=$SECONDS
  shift
  echo "==> $name"
  "$@"
  echo "<== $name: $((SECONDS - start))s" | tee -a "$tmp/timings"
}

run_kani() {
  cd "$root"
  cargo kani --version
  timed "kani" cargo kani -p ghusage-core -p ghusage-app -p ghusage-github \
    -Z unstable-options --harness-timeout 15m
}

# Fails unless every `#print axioms' reports only Lean's standard axioms.
check_axioms() {
  local report expected reported axiom
  report=$(lake env lean Sanitize/Proofs.lean | tr '\n' ' ')
  echo "$report"
  expected=$(grep -c '^#print axioms' Sanitize/Proofs.lean)
  reported=$({ grep -oE 'depends on (axioms: \[[^]]*\]|any axioms)' <<<"$report" || true; } | wc -l)
  if [ "$expected" -eq 0 ] || [ "$reported" -ne "$expected" ]; then
    echo "expected $expected axiom reports, got $((reported))" >&2
    return 1
  fi
  for axiom in $(grep -oE 'axioms: \[[^]]*\]' <<<"$report" | sed 's/^axioms: \[//; s/\]$//' | tr ',' ' '); do
    case $axiom in
      propext | Classical.choice | Quot.sound) ;;
      *) echo "the proofs depend on $axiom" >&2 && return 1 ;;
    esac
  done
}

run_lean() {
  # Keeps cases.txt equal to what the Rust code does before Lean reads it.
  cd "$root"
  timed "lean: Rust cases" cargo test --locked -p ghusage-core --test sanitize_differential
  cd "$root/verification/lean"
  if grep -rnwE 'sorry|axiom|native_decide' Sanitize Sanitize.lean; then
    echo "the proofs must not assume anything" >&2
    return 1
  fi
  timed "lean: build" lake build --wfail
  timed "lean: axioms" check_axioms
  timed "lean: differential check" lake exe check
}

# tlc NAME CONFIG [VIOLATED_INVARIANT]
tlc() {
  local name=$1 config=$2 violated=${3:-} status=0
  java -XX:+UseParallelGC -cp "$jar" tlc2.TLC -workers auto \
    -metadir "$tmp/states-$name" -config "$config" Sync.tla >"$tmp/$name.log" 2>&1 || status=$?
  grep -E 'Error:|No error|distinct states found' "$tmp/$name.log" | tail -n 3
  if [ -z "$violated" ]; then
    [ "$status" -eq 0 ] && return
  elif [ "$status" -eq 12 ] && grep -q "Invariant $violated is violated" "$tmp/$name.log"; then
    return
  fi
  cat "$tmp/$name.log"
  echo "TLC $name: unexpected result (exit $status)" >&2
  return 1
}

# mutant MUTATION VIOLATED_INVARIANT
mutant() {
  sed "s/Mutation = \"none\"/Mutation = \"$1\"/" Sync.cfg >"$1.cfg"
  grep -q "\"$1\"" "$1.cfg"
  timed "tla: mutation $1" tlc "$1" "$1.cfg" "$2"
}

run_tla() {
  jar=${TLA2TOOLS_JAR:-}
  if [ -z "$jar" ]; then
    jar=$tmp/tla2tools.jar
    curl -fsSL -o "$jar" \
      "https://github.com/tlaplus/tlaplus/releases/download/v$TLA_VERSION/tla2tools.jar"
  fi
  echo "$TLA_SHA256  $jar" | shasum -a 256 -c -
  # TLC writes next to the spec, so it runs on a copy.
  mkdir "$tmp/tla"
  cp "$root"/verification/tla/*.tla "$root"/verification/tla/*.cfg "$tmp/tla"
  cd "$tmp/tla"
  timed "tla: Sync" tlc Sync Sync.cfg
  timed "tla: Future" tlc Future Future.cfg
  timed "tla: FutureOld" tlc FutureOld FutureOld.cfg NoFalseComplete
  mutant coverageFirst NoFalseComplete
  mutant cursorFirst CursorSafe
  mutant cursorOnPartial CursorSafe
  mutant noUnique NoDoubleCount
}

[ "$#" -gt 0 ] || set -- kani lean tla
for part in "$@"; do
  case $part in
    kani | lean | tla) "run_$part" ;;
    *) echo "usage: $0 [kani|lean|tla]..." >&2 && exit 2 ;;
  esac
done
cat "$tmp/timings"
