#!/bin/bash
# Writes the --help text of every command to a folder, so two builds can be compared:
#   tools/help-check.sh BIN OUTDIR        (run it for the old and the new build, same file name)
#   diff -r OLD_OUTDIR NEW_OUTDIR
# The binary must have the same file name in both runs: the usage lines carry it.
set -u
bin=$1; out=$2
rm -rf "$out"; mkdir -p "$out"
"$bin" --help > "$out/_root.txt" 2>&1; echo "exit $?" >> "$out/_root.txt"
"$bin" --version > "$out/_version.txt" 2>&1
"$bin" help > "$out/_help.txt" 2>&1
# Every name of both halves; one that this half does not have records its error, which is stable too.
names="setup run once add discover queue clean enter bench why explain note runner-update doctor config report mcp status health cleanup selftest win-check scaleset-check scaleset-e2e scaleset-rm queue-info win-slot win-in win-hook slot-exec slot-enter topo gc guest-clean guest-forget guest-reclaim guest-sessions guest-info guest-check guest-config guest-install reclaim stamp hook-start tests"
for n in $names; do "$bin" $n --help > "$out/$n.txt" 2>&1; echo "exit $?" >> "$out/$n.txt"; done
for s in validate schema simulate; do "$bin" config $s --help > "$out/config-$s.txt" 2>&1; echo "exit $?" >> "$out/config-$s.txt"; done
for s in status show; do "$bin" queue $s --help > "$out/queue-$s.txt" 2>&1; echo "exit $?" >> "$out/queue-$s.txt"; done
for s in show settings quarantine "quarantine add" "quarantine rm" "quarantine list" "quarantine log" "quarantine prune"; do f=$(echo "$s" | tr ' ' -); "$bin" tests $s --help > "$out/tests-$f.txt" 2>&1; echo "exit $?" >> "$out/tests-$f.txt"; done
echo "$(ls "$out" | wc -l) files in $out"
