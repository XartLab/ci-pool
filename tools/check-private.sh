#!/usr/bin/env bash
# check-private.sh: stops private names (account and repository names, the machine
# name, the e-mail of whoever runs the check) from entering the repository.
# The names are worked out on the machine at check time; none is written here.
#
#   tools/check-private.sh [--tree]              every tracked file (default)
#   tools/check-private.sh --staged [msgfile]    added lines of the index (+ message file)
#   tools/check-private.sh --range <git-range>   added lines and commit messages of a range
#
# Names come from git user.name/user.email, the gh login, the machine and OS user
# names, the accounts and repositories in this machine's pool config
# (`git config ci-pool.config <path>`), and $CI_POOL_PRIVATE_NAMES
# (or ~/.config/ci-pool/private-names).
# Words in tools/private-allow.txt are removed from that list.
set -u

usage() {
  echo "usage: tools/check-private.sh [--tree | --staged [msgfile] | --range <git-range>]" >&2
  exit 2
}

mode=tree
msgfile=""
range=""
case "${1:-}" in
  "" | --tree) mode=tree ;;
  --staged) mode=staged; msgfile="${2:-}" ;;
  --range) [ -n "${2:-}" ] || usage; mode=range; range="$2" ;;
  *) usage ;;
esac

top=$(git rev-parse --show-toplevel 2>/dev/null) || {
  echo "check-private: not inside a git repository" >&2
  exit 2
}
cd "$top" || exit 2

if [ "$mode" = staged ] && [ -n "$msgfile" ] && [ ! -r "$msgfile" ]; then
  echo "check-private: cannot read message file $msgfile" >&2
  exit 2
fi
if [ "$mode" = range ] && ! git rev-list "$range" >/dev/null 2>&1; then
  echo "check-private: not a valid git range: $range" >&2
  exit 2
fi

trim() {
  local s=$1
  s="${s#"${s%%[![:space:]]*}"}"
  s="${s%"${s##*[![:space:]]}"}"
  printf '%s' "$s"
}

# Collect candidate words: lower case, at least 4 characters, never printed.
RAW=()
add_word() {
  local w
  w=$(trim "$(printf '%s' "$1" | tr -d '\r' | tr 'A-Z' 'a-z')")
  [ "${#w}" -ge 4 ] && RAW+=("$w")
  return 0
}

add_word "$(git config user.name 2>/dev/null)"
email=$(git config user.email 2>/dev/null)
if [ -n "$email" ]; then
  add_word "$email"
  add_word "${email%%@*}"
fi

if command -v gh >/dev/null 2>&1; then
  add_word "$(gh api user --jq .login 2>/dev/null)"
fi

add_word "${COMPUTERNAME:-}"
add_word "$(hostname 2>/dev/null)"

for u in "${USERNAME:-}" "${USER:-}"; do
  lu=$(printf '%s' "$u" | tr 'A-Z' 'a-z')
  case "$lu" in
    "" | administrator | root | runner | user | admin) continue ;;
  esac
  add_word "$u"
done

# The accounts and repositories this machine's pool serves: every quoted name on the owners,
# orgs, repos, public_repos and health_repo lines of its config, and each half of owner/name.
# Where that file is: `git config ci-pool.config <path>` in this clone, or $CI_POOL_CONFIG.
pool_cfg="${CI_POOL_CONFIG:-$(git config --get ci-pool.config 2>/dev/null)}"
if [ -n "$pool_cfg" ] && [ -r "$pool_cfg" ]; then
  while IFS= read -r name; do
    add_word "$name"
    case "$name" in */*) add_word "${name%%/*}"; add_word "${name#*/}" ;; esac
  done < <(grep -E '^[[:space:]]*(owners|orgs|repos|public_repos|health_repo)[[:space:]]*=' "$pool_cfg" | grep -oE '"[^"]+"' | tr -d '"')
fi

names_file="${CI_POOL_PRIVATE_NAMES:-}"
if [ -z "$names_file" ] && [ -f "${HOME:-}/.config/ci-pool/private-names" ]; then
  names_file="$HOME/.config/ci-pool/private-names"
fi
if [ -n "$names_file" ]; then
  if [ ! -r "$names_file" ]; then
    echo "check-private: cannot read the private names file" >&2
    exit 2
  fi
  while IFS= read -r line || [ -n "$line" ]; do
    t=$(trim "$(printf '%s' "$line" | tr -d '\r')")
    case "$t" in "" | \#*) continue ;; esac
    add_word "$t"
  done < "$names_file"
fi

# Words the repository explicitly allows, then de-duplicate.
declare -A allow=() seen=()
if [ -r tools/private-allow.txt ]; then
  while IFS= read -r line || [ -n "$line" ]; do
    t=$(trim "$(printf '%s' "$line" | tr -d '\r' | tr 'A-Z' 'a-z')")
    case "$t" in "" | \#*) continue ;; esac
    allow["$t"]=1
  done < tools/private-allow.txt
fi

WORDS=()
for w in "${RAW[@]}"; do
  [ -n "${allow["$w"]:-}" ] && continue
  [ -n "${seen["$w"]:-}" ] && continue
  seen["$w"]=1
  WORDS+=("$w")
done

N=${#WORDS[@]}
if [ "$N" -eq 0 ]; then
  echo "check-private: no names known on this machine, nothing checked"
  exit 0
fi

PATS="${TMPDIR:-/tmp}/check-private.$$"
trap 'rm -f "$PATS"' EXIT
(umask 077 && printf '%s\n' "${WORDS[@]}" > "$PATS") || {
  echo "check-private: cannot write a temporary file" >&2
  exit 2
}

# Stream of "label<TAB>text" for every added line of a diff or git log -p.
diff_lines() {
  awk '
    function parse_hunk(s,   parts, o, n) {
      split(s, parts, " ")
      split(substr(parts[2], 2), o, ",")
      oldc = (o[2] == "" ? 1 : o[2] + 0)
      split(substr(parts[3], 2), n, ",")
      ln = n[1] + 0
      newc = (n[2] == "" ? 1 : n[2] + 0)
    }
    {
      if (inh && (oldc > 0 || newc > 0)) {
        c = substr($0, 1, 1)
        if (c == "-") { oldc--; next }
        if (c == "+") {
          lab = (file == "" ? "?" : file) ":" ln
          if (cur != "") lab = lab " (commit " cur ")"
          print lab "\t" substr($0, 2)
          ln++; newc--
        }
        next
      }
      inh = 0
      if ($0 ~ /^commit [0-9a-f]+/) { cur = substr($2, 1, 7); file = ""; next }
      if ($0 ~ /^diff --git /) { file = ""; next }
      if ($0 ~ /^\+\+\+ /) {
        f = substr($0, 5); sub(/^b\//, "", f)
        file = (f == "/dev/null" ? "" : f)
        next
      }
      if ($0 ~ /^@@ /) { parse_hunk($0); inh = (oldc > 0 || newc > 0); next }
    }'
}

scan() {
  case "$mode" in
    tree)
      git ls-files -z | while IFS= read -r -d '' f; do
        [ -f "$f" ] || continue
        grep -I -n -i -F -f "$PATS" -- "$f" 2>/dev/null | while IFS= read -r l; do
          printf '%s:%s\t%s\n' "$f" "${l%%:*}" "${l#*:}"
        done
      done
      ;;
    staged)
      git -c color.ui=never diff --cached -U0 --no-ext-diff | diff_lines
      if [ -n "$msgfile" ]; then
        awk -v f="$msgfile" '{ printf "%s:%d\t%s\n", f, NR, $0 }' "$msgfile"
      fi
      ;;
    range)
      git -c color.ui=never log -p -U0 --no-ext-diff "$range" | diff_lines
      git rev-list --reverse "$range" | while read -r h; do
        git log -1 --format=%B "$h" |
          awk -v c="${h:0:7}" '{ printf "commit %s:%d\t%s\n", c, NR, $0 }'
      done
      ;;
  esac
}

# Reads "label<TAB>text" lines and prints one line per hit, naming no word.
# In tree mode grep has already chosen the hits, so a line that the shell
# match misses (non-ASCII case folding) is still reported.
report() {
  local label text w hit lc
  while IFS=$'\t' read -r label text; do
    lc=$(printf '%s' "$text" | tr 'A-Z' 'a-z')
    hit=""
    for w in "${WORDS[@]}"; do
      case "$lc" in *"$w"*) hit=$w; break ;; esac
    done
    if [ -n "$hit" ]; then
      printf '%s: contains a private name (%s***)\n' "$label" "${hit:0:2}"
    elif [ "$mode" = tree ]; then
      printf '%s: contains a private name (??***)\n' "$label"
    fi
  done
}

out=$(scan | report)
K=0
if [ -n "$out" ]; then
  printf '%s\n' "$out"
  K=$(printf '%s\n' "$out" | awk 'END { print NR }')
fi

if [ "$K" -eq 0 ]; then
  echo "check-private: clean ($N names checked)"
  exit 0
fi
echo "check-private: $K hits | remove them, or list a word that is not private in tools/private-allow.txt"
exit 1
