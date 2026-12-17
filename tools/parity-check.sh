#!/usr/bin/env bash
# parity-check.sh: the two count tables at the top of a parity table (docs/parity/*.md) must say
# what its rows say. The counts are worked out from the rows; nobody adds them up by hand.
#
#   tools/parity-check.sh [file ...]            check (default: every docs/parity/*.md)
#   tools/parity-check.sh --write [file ...]    rewrite the two count tables from the rows
#   tools/parity-check.sh --write-baseline      rewrite tools/parity-baseline.txt from today's failures
#   tools/parity-check.sh --list [file ...]     every failing row with its kind, baseline or not
#   tools/parity-check.sh --self-test           run the checker against fixture rows
#
# A row is a table line under a chapter heading (`## <number> ...`) with six cells:
#   | name | what it does | source | status | ours | package |
# status is one of 有 部分 没有 不适用. A row that is 部分 or 没有 names a package (W<number>);
# a row that is 有 or 不适用 has — there.
#
# Claims: a row that is 有 or 部分 may not say more than the code shows. In its "ours" cell
#  - every `path:line` or `path:line-line,line` must name an existing file with that many lines;
#  - every backticked name that looks like ours (snake_case with an underscore, Type::name,
#    CamelCase with two humps) must occur as a word in src/ (any depth), merge-queue/src/ or deploy/*.toml,
#    unless the same text is in the row's first two cells (Mergify's own name, quoted);
#  - a name right after 测试 must exist as `fn name`;
#  - a backticked repository path (with / and .rs .toml .sh .ps1 .yml .md) must exist.
# A 有 row must pass at least one such check (a line reference, a name, a path).
# Rows that fail today are listed in tools/parity-baseline.txt (`<file>|<first cell>`); only rows
# not listed fail the check, and a listed row that passes must be removed: the list only shrinks.
set -u
mode=check
case "${1:-}" in
  --write) mode=write; shift ;;
  --write-baseline) mode=baseline; shift ;;
  --list) mode=list; shift ;;
  --self-test) mode=selftest; shift ;;
esac
write=0
[ "$mode" = write ] && write=1
if [ -n "${PARITY_ROOT:-}" ]; then top=$PARITY_ROOT
else top=$(git rev-parse --show-toplevel 2>/dev/null) || { echo "parity-check: not inside a git repository" >&2; exit 2; }
fi
cd "$top" || exit 2
baseline=${PARITY_BASELINE:-tools/parity-baseline.txt}
[ "$#" -gt 0 ] || set -- docs/parity/*.md

# Prints the two generated blocks, or "ERR <line>: <what>" lines for rows it cannot count.
blocks() {
  awk '
    function trim(s) { gsub(/^[ \t]+|[ \t]+$/, "", s); return s }
    function share(a, b, c,   n) { n = a + b + c; return n ? sprintf("%.0f%%", 100 * a / n) : "—" }
    /^## [0-9]/ { ch = substr($0, 4); if (!(ch in seen)) { seen[ch] = 1; order[++nch] = ch } next }
    /^## / { ch = ""; next }
    ch != "" && /^\|/ {
      n = split($0, c, "|")
      name = trim(c[2])
      if (name == "功能原名" || name ~ /^[-: ]+$/) next
      if (n != 8) { printf "ERR %d: a row needs 6 cells, this one has %d\n", NR, n - 2; next }
      st = trim(c[5]); p = trim(c[7])
      if (st != "有" && st != "部分" && st != "没有" && st != "不适用") { printf "ERR %d: status is not one of 有 部分 没有 不适用\n", NR; next }
      gap = (st == "部分" || st == "没有")
      if (gap && p !~ /^W[0-9]+$/) { printf "ERR %d: a 部分 or 没有 row needs a package (W<number>)\n", NR; next }
      if (!gap && p != "—") { printf "ERR %d: a 有 or 不适用 row has — as its package\n", NR; next }
      cnt[ch, st]++; tot[st]++
      if (gap) { pk[p, st]++; if (!(p in pseen)) { pseen[p] = 1; if (substr(p, 2) + 0 > pmax) pmax = substr(p, 2) + 0 } }
    }
    END {
      print "<!-- stats:begin -->"
      print "| 章 | 有 | 部分 | 没有 | 不适用 | 合计 | 有 ÷ (有+部分+没有) |"
      print "| --- | --- | --- | --- | --- | --- | --- |"
      for (i = 1; i <= nch; i++) {
        k = order[i]; a = cnt[k, "有"] + 0; b = cnt[k, "部分"] + 0; d = cnt[k, "没有"] + 0; e = cnt[k, "不适用"] + 0
        printf "| %s | %d | %d | %d | %d | %d | %s |\n", k, a, b, d, e, a + b + d + e, share(a, b, d)
      }
      a = tot["有"] + 0; b = tot["部分"] + 0; d = tot["没有"] + 0; e = tot["不适用"] + 0
      printf "| **合计** | %d | %d | %d | %d | %d | %s |\n", a, b, d, e, a + b + d + e, share(a, b, d)
      print "<!-- stats:end -->"
      print "<!-- packages:begin -->"
      print "| 工作包 | 部分 | 没有 | 合计 |"
      print "| --- | --- | --- | --- |"
      for (i = 1; i <= pmax; i++) {
        p = "W" i
        if (!(p in pseen)) continue
        printf "| %s | %d | %d | %d |\n", p, pk[p, "部分"] + 0, pk[p, "没有"] + 0, pk[p, "部分"] + pk[p, "没有"]
      }
      print "<!-- packages:end -->"
    }' "$1"
}

# The same two blocks as the file has them now.
current() {
  awk '/^<!-- (stats|packages):begin -->$/ { on = 1 } on { print } /^<!-- (stats|packages):end -->$/ { on = 0 }' "$1"
}

# Prints "<key>\t<kind>\t<what is wrong>" for every 有 or 部分 row that claims more than the code shows.
# kind: stale-line (reference past the end of the file), missing-file, missing-name, missing-test,
# nothing-checkable (a 有 row that names no line, name or path).
fails() {
  srcs=$(find src merge-queue/src merge-queue/settings/src merge-queue/http/src -name '*.rs' 2>/dev/null | sort; ls deploy/*.toml 2>/dev/null)
  srcs=$(echo $srcs)
  awk -v srclist="$srcs" -v fname="$(basename "$1")" '
    function trim(s) { gsub(/^[ \t]+|[ \t]+$/, "", s); return s }
    function nlines(path,   n, l, r) {
      if (path in lc) return lc[path]
      n = 0
      while ((r = (getline l < path)) > 0) n++
      close(path)
      lc[path] = (r < 0) ? -1 : n
      return lc[path]
    }
    function bad(kind, what) { if (rowkind == "") rowkind = kind; rowwhat = rowwhat (rowwhat == "" ? "" : "; ") what }
    function ours_like(w) {
      return w ~ /^[a-z][a-z0-9]*(_[a-z0-9]+)+$/ || w ~ /^_[a-z0-9_]+$/ || w ~ /^[A-Z][a-z0-9]+([A-Z][a-z0-9]*)+$/
    }
    BEGIN {
      n = split(srclist, sf, " ")
      for (i = 1; i <= n; i++) {
        while ((getline line < sf[i]) > 0) {
          gsub(/[^A-Za-z0-9_]/, " ", line)
          m = split(line, w, " ")
          for (j = 1; j <= m; j++) { words[w[j]] = 1; if (j > 1 && w[j-1] == "fn") fns[w[j]] = 1 }
          prev = (m > 0) ? w[m] : ""
        }
        close(sf[i])
      }
    }
    /^## [0-9]/ { ch = 1; next }
    /^## / { ch = 0; next }
    ch && /^\|/ {
      n = split($0, c, "|")
      name = trim(c[2])
      if (name == "功能原名" || name ~ /^[-: ]+$/ || n != 8) next
      st = trim(c[5])
      if (st != "有" && st != "部分") next
      key = fname "|" name
      if (key in seen) key = key " #" (++seen[key])
      else seen[key] = 1
      rowkind = ""; rowwhat = ""; checked = 0
      t = c[6]; quoted = c[2] " " c[3]
      # path:line references, backticked or not
      while (match(t, /[A-Za-z0-9_.\/-]+\.(rs|toml|sh|ps1|yml):[0-9]+(-[0-9]+)?(,[0-9]+(-[0-9]+)?)*/)) {
        ref = substr(t, RSTART, RLENGTH)
        t = substr(t, 1, RSTART - 1) " " substr(t, RSTART + RLENGTH)
        p = index(ref, ":"); path = substr(ref, 1, p - 1); spec = substr(ref, p + 1)
        have = nlines(path)
        if (have < 0) { bad("missing-file", path " does not exist"); continue }
        top = 0; k = split(spec, parts, /[-,]/)
        for (q = 1; q <= k; q++) if (parts[q] + 0 > top) top = parts[q] + 0
        if (top > have) bad("stale-line", ref " but " path " has " have " lines")
        else checked++
      }
      # backticked spans
      lasttest = 0; rest = t
      while ((a = index(rest, "`")) > 0) {
        before = substr(rest, 1, a - 1); rest = substr(rest, a + 1)
        b = index(rest, "`"); if (b == 0) break
        span = substr(rest, 1, b - 1); rest = substr(rest, b + 1)
        istest = (before ~ /测试[ ]*$/) || (lasttest && before ~ /^[ 、,和]*$/)
        lasttest = 0
        sub(/\(\)$/, "", span)
        if (span == "" || index(quoted, span) > 0) continue
        if (span ~ /^[A-Za-z0-9_.\/-]+\/[A-Za-z0-9_.-]+\.(rs|toml|sh|ps1|yml|md)$/) {
          if (nlines(span) < 0) bad("missing-file", span " does not exist"); else checked++
          continue
        }
        word = span
        if (span ~ /^[A-Za-z_][A-Za-z0-9_]*(::[A-Za-z_][A-Za-z0-9_]*)+$/) {
          if (span ~ /^std::/) continue
          k = split(span, segs, "::"); word = segs[k]
          if (!ours_like(word)) continue
        } else if (!ours_like(span)) {
          if (!(istest && span ~ /^[a-z_][a-z0-9_]*$/)) continue
        }
        if (istest) {
          lasttest = 1
          if (word in fns) checked++; else bad("missing-test", "test `" word "` has no fn " word)
        } else if (word in words) checked++
        else bad("missing-name", "`" word "` is not in src/, merge-queue/src/ or deploy/*.toml")
      }
      if (st == "有" && checked == 0 && rowkind == "") bad("nothing-checkable", "a 有 row names no function, test, file or file:line")
      if (rowkind != "") printf "%s\t%s\t%s\n", key, rowkind, rowwhat
    }' "$1"
}

# Reads baseline keys (file 1, only this table's) then failures (stdin): prints what is new or stale.
# Exit status 1 when a row fails that is not in the baseline or a baseline row passes.
judge() {
  awk -F'\t' -v fname="$(basename "$1")" -v base="$baseline" '
    BEGIN {
      while ((getline l < base) > 0) {
        if (l ~ /^#/ || l == "") continue
        if (index(l, fname "|") == 1) inbase[l] = 1
      }
      nb = 0; for (k in inbase) nb++
    }
    {
      failing[$1] = 1
      if ($1 in inbase) { held++; next }
      printf "parity-check: %s: %s | name the function or test that shows it, or set the status back (a stale line number: point at the function instead)\n", $1, $3
      newbad++
    }
    END {
      for (k in inbase) if (!(k in failing)) {
        printf "parity-check: %s: now passes | delete this line from %s (the baseline only shrinks)\n", k, base
        stale++
      }
      printf "parity-check: %s claims: %d failing rows in the baseline, %d new failures, %d baseline rows now pass\n", fname, held + 0, newbad + 0, stale + 0
      exit (newbad + stale > 0)
    }'
}

# Runs the claims check against fixture rows in a scratch repository.
self_test() {
  here=$(pwd); me="$here/tools/parity-check.sh"
  tmp=$(mktemp -d "${TMPDIR:-/tmp}/parity-selftest.XXXXXX") || return 2
  mkdir -p "$tmp/src" "$tmp/merge-queue/src" "$tmp/deploy" "$tmp/docs/parity" "$tmp/tools"
  printf 'pub fn real_step() {}\n#[test]\nfn a_real_test() {}\nstruct SomeType;\n' > "$tmp/src/a.rs"
  printf 'one\ntwo\nthree\n' > "$tmp/merge-queue/src/b.rs"
  printf 'free_floor_mb = 1\n' > "$tmp/deploy/defaults.toml"
  row() { printf '| %s | %s | x:1 | %s | %s | %s |\n' "$1" "$2" "$3" "$4" "$5"; }
  {
    echo "## 1 fixture"
    echo "| 功能原名 | 做什么 | 出处 | 状态 | 我们这边 | 工作包 |"
    echo "| --- | --- | --- | --- | --- | --- |"
    row ok-name d 有 '`real_step` and 测试 `a_real_test`' —
    row ok-line d 有 'merge-queue/src/b.rs:2-3 and src/a.rs:1' —
    row ok-config d 部分 '`free_floor_mb` and `SomeType`' W1
    row ok-quoted 'Mergify `max_parallel_checks`' 有 '`max_parallel_checks` is theirs; src/a.rs:1' —
    row ok-prose d 没有 '`nothing_here` no check on 没有' W1
    row bad-name d 有 '`ghost_function` in src/a.rs:1' —
    row bad-line d 有 'merge-queue/src/b.rs:9' —
    row bad-file d 部分 'src/none.rs:1' W1
    row bad-test d 有 '测试 `real_step`, `a_real_test`, `no_such_test`' —
    row bad-nothing d 有 'works by construction' —
    row baselined d 有 'works by construction too' —
    row passes-now d 有 'src/a.rs:2' —
  } > "$tmp/docs/parity/t.md"
  exp='bad-name bad-line bad-file bad-test bad-nothing baselined'
  got=$(PARITY_ROOT=$tmp bash "$me" --list docs/parity/t.md | cut -f1 | sed 's/^t.md|//' | tr '\n' ' ')
  rc=0
  [ "$got" = "bad-name bad-line bad-file bad-test bad-nothing baselined " ] || { echo "self-test: failing rows were: $got"; rc=1; }
  # baseline: everything failing but one row listed, plus one that passes
  printf 't.md|bad-name\nt.md|bad-line\nt.md|bad-file\nt.md|bad-test\nt.md|baselined\nt.md|passes-now\n' > "$tmp/tools/parity-baseline.txt"
  out=$(PARITY_ROOT=$tmp bash "$me" docs/parity/t.md 2>&1); st=$?
  [ "$st" -ne 0 ] || { echo "self-test: exit code should be non-zero"; rc=1; }
  case "$out" in *"t.md|bad-nothing: a 有 row names no"*) ;; *) echo "self-test: bad-nothing not reported: $out"; rc=1 ;; esac
  case "$out" in *"t.md|passes-now: now passes"*) ;; *) echo "self-test: stale baseline row not reported: $out"; rc=1 ;; esac
  case "$out" in *"t.md|bad-name:"*) echo "self-test: a baseline row was reported as new"; rc=1 ;; esac
  # a row that is only in the baseline and still fails keeps the check green once the others are fixed
  printf 't.md|bad-name\nt.md|bad-line\nt.md|bad-file\nt.md|bad-test\nt.md|baselined\nt.md|bad-nothing\n' > "$tmp/tools/parity-baseline.txt"
  out=$(PARITY_ROOT=$tmp bash "$me" docs/parity/t.md 2>&1); st=$?
  case "$out" in *"6 failing rows in the baseline, 0 new failures, 0 baseline rows now pass"*) ;; *) echo "self-test: expected a clean run against the full baseline, got: $out"; rc=1 ;; esac
  # a file whose count tables are right but whose rows claim something new is not "clean", whatever its last line says
  {
    echo "## 1 fixture"
    echo "| 功能原名 | 做什么 | 出处 | 状态 | 我们这边 | 工作包 |"
    echo "| --- | --- | --- | --- | --- | --- |"
    row bad-new d 有 '`ghost_function` in src/a.rs:1' —
    echo '<!-- stats:begin -->'; echo '<!-- stats:end -->'; echo '<!-- packages:begin -->'; echo '<!-- packages:end -->'
  } > "$tmp/docs/parity/u.md"
  PARITY_ROOT=$tmp bash "$me" --write docs/parity/u.md > /dev/null 2>&1
  out=$(PARITY_ROOT=$tmp bash "$me" docs/parity/u.md 2>&1); st=$?
  [ "$st" -ne 0 ] || { echo "self-test: a file with a new failure must exit non-zero"; rc=1; }
  case "$out" in *"u.md|bad-new:"*) ;; *) echo "self-test: the new failure is not named: $out"; rc=1 ;; esac
  case "$out" in *" clean "*|*" clean("*) echo "self-test: a file with a new failure was called clean: $out"; rc=1 ;; esac
  rm -rf "$tmp"
  [ "$rc" -eq 0 ] && echo "parity-check: self-test passed"
  return "$rc"
}

bad=0
if [ "$mode" = selftest ]; then self_test; exit $?; fi
if [ "$mode" = baseline ]; then
  {
    echo "# Rows of docs/parity/*.md whose claims tools/parity-check.sh cannot find in the code today."
    echo "# One '<file>|<first cell>' per line. The list only shrinks: fix the row, then delete its line."
    for f in "$@"; do fails "$f" | cut -f1; done
  } > "$baseline"
  echo "parity-check: $baseline written ($(grep -vc '^#' "$baseline") rows)"
  for f in "$@"; do fails "$f" | cut -f2 | sort | uniq -c | sed 's/^ */  /'; done
  exit 0
fi
if [ "$mode" = list ]; then
  for f in "$@"; do fails "$f"; done
  exit 0
fi
for f in "$@"; do
  [ -r "$f" ] || { echo "parity-check: cannot read $f" >&2; bad=1; continue; }
  ok=1
  if [ "$write" -eq 0 ]; then
    fails "$f" | judge "$f" || { bad=1; ok=0; }
  fi
  want=$(blocks "$f")
  if printf '%s\n' "$want" | grep -q '^ERR '; then
    printf '%s\n' "$want" | grep '^ERR ' | sed "s|^ERR |$f:|"
    echo "parity-check: $f has rows that cannot be counted | fix the lines named above"
    bad=1
    continue
  fi
  if [ "$(grep -c -E '^<!-- (stats|packages):(begin|end) -->$' "$f")" -ne 4 ]; then
    echo "parity-check: $f lacks its count tables | put '<!-- stats:begin -->', '<!-- stats:end -->', '<!-- packages:begin -->', '<!-- packages:end -->' each on a line of its own, then run tools/parity-check.sh --write $f"
    bad=1
    continue
  fi
  if [ "$write" -eq 1 ]; then
    tmp="$f.parity.$$"
    printf '%s\n' "$want" | awk -v src="$f" '
      BEGIN {
        while ((getline line < "-") > 0) {
          if (line ~ /^<!-- stats:begin -->$/) which = "stats"
          if (line ~ /^<!-- packages:begin -->$/) which = "packages"
          gen[which] = gen[which] line "\n"
        }
        while ((getline line < src) > 0) {
          if (line ~ /^<!-- stats:begin -->$/) { printf "%s", gen["stats"]; skip = 1 }
          if (line ~ /^<!-- packages:begin -->$/) { printf "%s", gen["packages"]; skip = 1 }
          if (!skip) print line
          if (line ~ /^<!-- (stats|packages):end -->$/) skip = 0
        }
      }' > "$tmp" && mv "$tmp" "$f"
    if [ "$?" -ne 0 ]; then
      rm -f "$tmp" 2>/dev/null
      echo "parity-check: $f could not be rewritten, its count tables are unchanged | make $(dirname "$f") writable and free some disk space, then run tools/parity-check.sh --write $f"
      bad=1
      continue
    fi
    echo "parity-check: $f count tables written"
    continue
  fi
  if [ "$want" != "$(current "$f")" ]; then
    diff <(current "$f") <(printf '%s\n' "$want") | sed 's/^/  /'
    echo "parity-check: the count tables of $f do not match its rows | run tools/parity-check.sh --write $f"
    bad=1
    continue
  fi
  if [ "$ok" -eq 0 ]; then
    echo "parity-check: $f is NOT clean: rows whose claims the code does not show are named above"
    continue
  fi
  echo "parity-check: $f clean ($(printf '%s\n' "$want" | awk -F'|' '/\*\*合计\*\*/ { gsub(/ /, "", $7); print $7 }') rows)"
done
exit "$bad"
