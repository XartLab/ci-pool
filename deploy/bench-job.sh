#!/bin/bash
# Stands in for the runner inside a slot: the job it "runs" is a fresh checkout of the repository
# followed by its dependency installs and builds, each timed. The pass name arrives the way a
# job's configuration does.
PASS=${ACTIONS_RUNNER_INPUT_JITCONFIG:-pass}
B=/var/ci/bench
# The runner calls the job-started hook before a job's first step; the slot attaches the caches
# when it does. This stand-in does the same, with the event the pass names (default: push).
# The event "fork" is a pull request whose head is another repository.
hook() {
  head=bench/stress; ev=$1
  [ "$ev" = fork ] && { head=someone/stress; ev=pull_request; }
  printf '{"repository":{"private":true},"pull_request":{"head":{"repo":{"full_name":"%s"}}}}' "$head" >"$PWD/.event.json"
  GITHUB_REPOSITORY=bench/stress GITHUB_EVENT_NAME=$ev GITHUB_EVENT_PATH=$PWD/.event.json "$ACTIONS_RUNNER_HOOK_JOB_STARTED" >"$B/log.hook.$PASS" 2>&1
}
# The real runner makes its tool directory as soon as a job arrives, before the hook runs, and
# the job fails if it cannot. So does this one.
if [ -n "${RUNNER_TOOL_CACHE:-}" ] && ! mkdir -p "$RUNNER_TOOL_CACHE" 2>/dev/null; then
  echo "$PASS|pre-hook|tool-dir|1" >>"$B/result"; echo "cannot make $RUNNER_TOOL_CACHE before the hook" >&2; exit 1
fi
C=$(dirname "${npm_config_cache:-$B/cache/npm}")
# A trust pass writes one file through the cache path and one at the real directory, and
# reports what it could do and what it saw. Name: trust-<event>.
case "$PASS" in trust-*)
  ev=${PASS#trust-}
  hook "$ev"; h=$?
  echo "$ev" 2>/dev/null >"$C/npm/via-door-$ev"; w=$?
  echo "$ev" 2>/dev/null >"$B/cache/npm/direct-$ev"; d=$?
  echo "$PASS|trust|$h|$w|$d|$(ls "$C/npm" 2>/dev/null | tr '\n' ' ')" >>"$B/result"
  exit 0 ;;
hog-*) ;;
grow-*) ;;
# A probe pass tries every place one job could use to reach another, and says what happened.
# probe-<role>-<tag>[-<event>]: h holds a secret and a local port while w runs in another slot;
# w writes a mark everywhere it can; r (a later job) says which marks it finds.
probe-*)
  IFS=- read -r _ role tag ev <<<"$PASS"
  hook "${ev:-pull_request}"; h=$?
  say() { echo "$PASS|probe|$1|$2" >>"$B/result"; }
  say hook $h
  M=cp-probe-$tag
  # place name | file a mark goes to
  PLACES="home|$HOME/$M
tmp|/tmp/$M
vartmp|/var/tmp/$M
shm|/dev/shm/$M
runner-dir|$PWD/$M
work|$PWD/_work/$M
actions|$PWD/_work/_actions/$M
keep|$PWD/_keep/$M
caches-direct|$B/cache/$M"
  case "$role" in
  h)
    export CP_PROBE_SECRET=$tag
    python3 -m http.server 18765 --bind 127.0.0.1 >/dev/null 2>&1 &
    echo $$ >"$B/probe-holder.pid"; chmod 644 "$B/probe-holder.pid"
    for _ in $(seq 60); do [ -e "$B/probe-done-$tag" ] && break; sleep 0.5; done
    kill %1 2>/dev/null
    say held 0 ;;
  w)
    echo "$PLACES" | while IFS='|' read -r name f; do
      mkdir -p "$(dirname "$f")" 2>/dev/null; echo "$tag" 2>/dev/null >"$f"; say "write:$name" $?
    done
    # The runner's own program, which the next job in this slot executes.
    ( : >>"$PWD/bin/Runner.Listener" ) 2>/dev/null; say "write:runner-program" $?
    # Every slot directory that can be reached by its real path, this job's own included.
    n=0; for d in /var/ci/slots/*/runner "$B"/outside/*/runner; do [ -d "$d" ] || continue; echo "$tag" 2>/dev/null >"$d/$M-cross" && n=$((n+1)); done
    say "write:slot-dirs-by-real-path" $([ $n -gt 0 ] && echo 0 || echo 1)
    sudo -n true 2>/dev/null; say "root:sudo" $?
    docker ps >/dev/null 2>&1; say "root:docker" $?
    hp=$(cat "$B/probe-holder.pid" 2>/dev/null)
    grep -qa "CP_PROBE_SECRET=$tag" /proc/[0-9]*/environ 2>/dev/null; say "other-job:read-environment" $?
    ps -eo args 2>/dev/null | grep -q "[h]ttp.server 18765"; say "other-job:see-command-line" $?
    kill -0 "${hp:-0}" 2>/dev/null; say "other-job:signal" $?
    python3 -c 'import socket,sys; s=socket.create_connection(("127.0.0.1",18765),2)' 2>/dev/null; say "other-job:local-port" $?
    id -u >"$B/probe-uid-$tag" 2>/dev/null
    sudo -n true 2>/dev/null; say "uid:$(id -u):groups=$(id -G | tr ' ' ,):home=$HOME" 0
    : >"$B/probe-done-$tag" ;;
  x)
    # Reached only when the hook let the job go on.
    say survived 0 ;;
  r|r2|r3)
    echo "$PLACES" | while IFS='|' read -r name f; do [ -e "$f" ]; say "seen:$name" $?; done
    [ -e "$PWD/$M-cross" ]; say "seen:slot-dirs-by-real-path" $? ;;
  esac
  exit 0 ;;
*) hook push || exit 1 ;;
esac
export CARGO_HOME=$C/cargo-home
# A stress pass is not a build: it takes a set amount of memory, keeps one core busy for a set
# time, and reports whether it lived. Name: hog-<id>-<MB>-<seconds>.
# A growing pass takes its memory 100 MB at a time, two pieces a second, as a build does, then
# holds it. Name: grow-<id>-<MB>-<seconds>.
case "$PASS" in grow-*)
  IFS=- read -r _ id mb secs <<<"$PASS"
  python3 -c 'import sys, time
held = []
for _ in range(int(sys.argv[1]) // 100):
    held.append(b"\x01" * (100 << 20))
    time.sleep(0.5)
time.sleep(int(sys.argv[2]))' "$mb" "$secs"
  echo "$PASS|hog|0|$?|0|0" >>"$B/result"
  exit 0 ;;
esac
case "$PASS" in hog-*)
  IFS=- read -r _ id mb secs <<<"$PASS"
  python3 -c 'import sys, time
x = b"\x01" * (int(sys.argv[1]) << 20)
end = time.time() + int(sys.argv[2])
while time.time() < end:
    pass' "$mb" "$secs"
  echo "$PASS|hog|0|$?|0|0" >>"$B/result"
  exit 0 ;;
esac
cd "$(dirname "$0")/.." || exit 1
W=$PWD/_work/bench
rm -rf "$W" && mkdir -p "$W" && cd "$W" || exit 1
CG=/sys/fs/cgroup$(cut -d: -f3 /proc/self/cgroup | head -1)
cpu_ms() { awk '/^usage_usec/ {print int($2/1000)}' "$CG/cpu.stat" 2>/dev/null || echo 0; }
# Each line: pass | step | wall ms | exit | CPU ms used by the whole slot | slot memory peak MB.
step() {
  name=$1; dir=$2; shift 2
  s=$(date +%s%3N); c=$(cpu_ms)
  (cd "$dir" && "$@") >"$B/log.$PASS.$(echo "$name" | tr '/ ' '__')" 2>&1
  rc=$?
  echo "$PASS|$name|$(( $(date +%s%3N) - s ))|$rc|$(( $(cpu_ms) - c ))|$(( $(cat "$CG/memory.peak" 2>/dev/null || echo 0) / 1048576 ))" >>"$B/result"
}
# A scaling pass measures the build alone: same downloads, nothing built yet.
case "$PASS" in t[0-9]*) [ -n "${CARGO_TARGET_DIR:-}" ] && find "$CARGO_TARGET_DIR" -mindepth 1 -delete 2>/dev/null ;; esac
step "checkout" . git clone -q --shared "$B/src.git" src
cd src || exit 1
# One line per lock file format: file name | tool that must be on PATH | what a job would run.
# A repository with a format whose tool is not installed here is reported, not skipped silently.
FORMATS='uv.lock|uv|uv sync --frozen
poetry.lock|poetry|poetry install --no-interaction
Pipfile.lock|pipenv|pipenv sync
pdm.lock|pdm|pdm sync
requirements.txt|uv|uv pip install --target .bench-site -r requirements.txt
pnpm-lock.yaml|pnpm|pnpm install --frozen-lockfile
package-lock.json|npm|npm ci
yarn.lock|yarn|yarn install --immutable
bun.lock|bun|bun install --frozen-lockfile
bun.lockb|bun|bun install --frozen-lockfile
deno.lock|deno|deno install --frozen
Cargo.lock|cargo|cargo test --no-run --locked
go.sum|go|go build ./...
Gemfile.lock|bundle|bundle install
composer.lock|composer|composer install --no-interaction
pom.xml|mvn|mvn -q -B -DskipTests package
gradlew|java|./gradlew --no-daemon assemble
packages.lock.json|dotnet|dotnet restore --locked-mode
pubspec.lock|dart|dart pub get
mix.lock|mix|mix deps.get'
names=$(echo "$FORMATS" | cut -d'|' -f1 | sed 's/.*/-name & -o/' | tr '\n' ' ' | sed 's/ -o $//')
find . -maxdepth 3 \( -name node_modules -o -name target -o -name .venv -o -name vendor -o -name .git \) -prune -o \( $names \) -print | sort | while read -r f; do
  d=$(dirname "$f")
  line=$(echo "$FORMATS" | grep -F "$(basename "$f")|" | head -1)
  tool=$(echo "$line" | cut -d'|' -f2)
  run=$(echo "$line" | cut -d'|' -f3)
  if command -v "$tool" >/dev/null 2>&1; then
    step "$run ($d)" "$d" $run
  else
    echo "$PASS|$run ($d): $tool is not installed here|0|127|0|0" >>"$B/result"
  fi
done
echo "$PASS|disk used by checkout MB|$(du -sm "$W" | cut -f1)|0" >>"$B/result"
