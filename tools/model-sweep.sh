#!/usr/bin/env bash
# model-sweep.sh: run the merge queue's model (merge-queue/src/core/tests/model.rs) over a range of seeds, once for
# each named set of knobs, and say how many seeds broke a guarantee, by class. The sets are the ones the model's
# header lists; a reviewer runs these, so what is run is written down in one place.
#
#   tools/model-sweep.sh --list                 the sets and their knobs (long: run over 0..1500000, short: 0..200000)
#   tools/model-sweep.sh --long | --short       the names of those sets, one a line
#   tools/model-sweep.sh 0 200000 $(tools/model-sweep.sh --short); tools/model-sweep.sh 0 1500000 $(tools/model-sweep.sh --long)
#   tools/model-sweep.sh LO HI [SET ...]        seeds LO..HI for each SET (no SET: every set), the sets side by side
#
# The release build is used. The target directory is cargo's own (CARGO_TARGET_DIR if set); the output of each
# set is kept in ${MODEL_SWEEP_OUT:-${TMPDIR:-/tmp}}/model-sweep-<set>.out (a failing seed with its trace is in
# it: MQ_SHOW=<n> failing seeds are printed, MQ_LINES=<n> trace lines each). A seed alone: tools/model-sweep.sh
# SEED SEED+1 SET. Exit status is 0 only when every set held.
set -u
cd "$(dirname "$0")/.." || exit 2

ORDER=(default cap indep wipe redbase pause freeze nojoin-indep indep-lie-wipe lostff-indep redbase-lie-indep pause-freeze-lostff-indep all everything)
declare -A KNOBS=(
  [default]=""
  [cap]="MQ_CAP=1"
  [indep]="MQ_INDEP=1"
  [wipe]="MQ_WIPE=1"
  [redbase]="MQ_REDBASE=1"
  [indep-lie-wipe]="MQ_INDEP=1 MQ_LIE=1 MQ_WIPE=1"
  [lostff-indep]="MQ_LOSTFF=1 MQ_INDEP=1"
  [redbase-lie-indep]="MQ_REDBASE=1 MQ_LIE=1 MQ_INDEP=1"
  [pause]="MQ_PAUSE=1"
  [freeze]="MQ_FREEZE=1"
  [nojoin-indep]="MQ_NOJOIN=1 MQ_INDEP=1"
  [pause-freeze-lostff-indep]="MQ_PAUSE=1 MQ_FREEZE=1 MQ_LOSTFF=1 MQ_INDEP=1"
  [all]="MQ_REDBASE=1 MQ_WIPE=1 MQ_INDEP=1 MQ_LOSTFF=1 MQ_LIE=1"
  [everything]="MQ_REDBASE=1 MQ_WIPE=1 MQ_INDEP=1 MQ_LOSTFF=1 MQ_LIE=1 MQ_PAUSE=1 MQ_FREEZE=1 MQ_NOJOIN=1"
)

# The sets with LIE or LOSTFF are the ones that are run over the long range (0..1500000); the others over 0..200000.
long_set() { [[ " ${KNOBS[$1]} " == *" MQ_LIE=1 "* || " ${KNOBS[$1]} " == *" MQ_LOSTFF=1 "* ]]; }

if [ "${1:-}" = "--list" ]; then
  for s in "${ORDER[@]}"; do printf '%-27s %-6s %s\n' "$s" "$(long_set "$s" && echo long || echo short)" "${KNOBS[$s]:-(none)}"; done
  exit 0
fi
if [ "${1:-}" = "--long" ] || [ "${1:-}" = "--short" ]; then
  # Names only, for a script: the sets run over the long range (LIE or LOSTFF) or the short one.
  for s in "${ORDER[@]}"; do if long_set "$s"; then [ "$1" = "--long" ] && echo "$s"; else [ "$1" = "--short" ] && echo "$s"; fi; done
  exit 0
fi
if [ $# -lt 2 ]; then
  echo "usage: tools/model-sweep.sh LO HI [SET ...] | --list" >&2
  exit 2
fi
lo=$1; hi=$2; shift 2
sets=("$@")
[ ${#sets[@]} -eq 0 ] && sets=("${ORDER[@]}")
for s in "${sets[@]}"; do
  [[ -v KNOBS[$s] ]] || { echo "model-sweep: no set named $s (tools/model-sweep.sh --list)" >&2; exit 2; }
done

out=${MODEL_SWEEP_OUT:-${TMPDIR:-/tmp}}
mkdir -p "$out"
# One build, then the sets side by side.
cargo test --release --locked --manifest-path merge-queue/Cargo.toml --lib --no-run >/dev/null 2>&1 || cargo test --release --locked --manifest-path merge-queue/Cargo.toml --lib --no-run || exit 2
for s in "${sets[@]}"; do
  (
    # shellcheck disable=SC2086
    env ${KNOBS[$s]} MQ_LO="$lo" MQ_HI="$hi" MQ_SHOW="${MQ_SHOW:-3}" \
      cargo test --release --locked --manifest-path merge-queue/Cargo.toml --lib the_model_holds_over_a_range -- --ignored --nocapture \
      > "$out/model-sweep-$s.out" 2>&1
    echo "exit=$?" >> "$out/model-sweep-$s.out"
  ) &
done
wait
bad=0
for s in "${sets[@]}"; do
  f="$out/model-sweep-$s.out"
  printf '== %s (%s)\n' "$s" "${KNOBS[$s]:-no knobs}"
  grep -E '^seeds |^  kind ' "$f" | cut -c1-300
  grep -q '^exit=0' "$f" || { echo "   NOT CLEAN: see $f"; bad=1; }
done
exit $bad
