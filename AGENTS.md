# ci-pool: operating notes for agents

A generic self-hosted GitHub Actions runner pool (Windows host + one WSL distro) and a merge-queue
bot. Nothing here is specific to a repository: fix problems in the tool, not per project.

## Deploy or repair (three steps, safe to repeat)

An agent installs, repairs or updates a pool from one file, `skills/ci-pool-install/SKILL.md`. Send your agent the `SKILL.md` of the latest release: the release publishes it as an asset with its one `$repo` line filled (`ci-pool.exe skill --repo "$GITHUB_REPOSITORY" > SKILL.md`, a hidden command that fills the one line and checks the name; in the tree the line keeps a placeholder), so it works for a private repository too. Its step 1 downloads `ci-pool.exe` and `ci-pool.exe.sha256` from the latest release and verifies the checksum and the attestation (`gh attestation verify` pinned to the release workflow and the tag) before the program is run; when the repository has published no release it builds the program from the checkout with `pwsh deploy/build.ps1` (the file's "No release" paragraph says when and what to tell the person). It names only commands the program has (a test checks that, and a second test binds step 1 to `.github/workflows/release.yml`: the assets, the attested files, the checksum form and the attestation arguments), and a service another account installed is never taken over: setup stops and names that account. By hand it is three steps:

1. Install GitHub CLI from a trusted package manager and run `gh auth login --web --scopes 'repo,workflow'` before looking for a release. In a checkout replace the repository placeholder first.
2. Download `ci-pool.exe` and `ci-pool.exe.sha256` from the latest stable release. Verify the SHA-256, resolve `$commit` with `gh api repos/OWNER/NAME/commits/refs/tags/vX.Y.Z --jq .sha`, then run `gh attestation verify ci-pool.exe --repo OWNER/NAME --signer-workflow OWNER/NAME/.github/workflows/release.yml --source-ref refs/tags/vX.Y.Z --source-digest $commit`. Stop on any error. Only a successful authenticated empty release list permits a source build. Set `$target = Join-Path $env:LOCALAPPDATA 'ci-pool-target'`, run `pwsh deploy/build.ps1 -Distro '<distro>' -User '<user>' -TargetDir $target` from the trusted checkout and use `Join-Path $target 'release\ci-pool.exe'` after success.
3. `ci-pool.exe setup` from an elevated prompt.

With no config at all, `setup` serves the account `gh` is logged in as, makes its home on the fixed
drive with the most free space that is not the system drive (`--home DIR` overrides), makes the WSL
distro itself when the machine has none, and ends with a stand-in job through the real chain before it
says `READY:` and what to write in a workflow (`runs-on: cp`). Every choice it makes is shown with its
reason (`ci-pool setup --plan`) and overridden by an argument; nothing is asked interactively.

On a machine that already has an install, `setup` finds it from the registered service and brings
that one up to date, wherever the new program was built; `--config FILE` names another. When the
service's config cannot be found it stops and asks for `--config`.
A registered task that would not bring a dead supervisor back (no repeating trigger, too long an interval, disabled, a policy that ends a running one: what `setup::restart_problem` names) is work for `setup`: it writes the task again in place, from an elevated prompt like a first registration, and the running supervisor is not stopped.

`setup` first looks at everything it needs (`gh` installed and logged in, with the scope `repo`, which
blocks when it is missing; a token without `workflow` only gets a WARN, because only `ci-pool add` needs it; WSL; an elevated prompt unless `--no-task`; room on the drive of the image, 20 GB; a config
that names something to serve) and prints every missing one at once, with its fix, before it changes
anything. Then it prints one `PASS`/`FAIL`/`SKIP` line per step; a `FAIL` line ends with `| <how to
fix>`, a `SKIP` line says why (an option left it out, or a step it needs did not pass). Fix that and run
it again. `--no-task` installs without registering the service; `--no-start` registers it without
starting it; `--no-verify` leaves the final proof out (the output says so).

A `setup` run ends in one of three ways: `program: '<path>'` as the last line means the program that ran setup is installed there (use that path from then on); a step that did not pass puts exactly one line `blocked: <step>: <why>` before it (`doctor` finding problems is `blocked: doctor: N problem(s), ...`, so exit 1 always has a `blocked:` line, `--guest-only` included; `--plan` is not a run: it exits 1 only when no plan could be made, with `FAIL config:` and no `blocked:` line); and when the program that ran is not installed (an earlier step blocked) the `blocked:` line is the last and the agent keeps the program it started from (`blocked: config: ...` when the install could not be read at all). A command with no `--config` and no `ci-pool.toml` beside the program takes the registered service's config only when it changes nothing (`status`, `doctor`, `discover`, `report` without `--post`, `tests` listings, `queue --once`, `clean` without `--apply`, `add --dry-run`, `why`, `explain` without `--send` (which posts a log), `mcp`, `setup --plan`); every other command refuses and names that config so it can be passed with `--config`. `setup` has its own lookup. `--gh PATH` names a `gh.exe` that is not on `PATH`; it is kept as `[host] gh` (a full path; a copy under the temporary folder is first copied to `<home>\tools\gh`, and the pool does not update that copy) and every `gh` call of the pool, the MCP tools and `add` runs it; without `--gh`, `setup` uses the `[host] gh` of the config it updates. Whose the service is must be read: a query that fails, or a task with no account, makes the run read-only and names the one elevated command to run. A distro restart that running jobs put off is recorded in the state folder (`restart-pending`); the supervisor does it through the one question every stop of the distro goes through (`wsl::may_stop_distro` as a restart, then `close_distro`, `terminate_distro` and a new claim of the guest), looking at the marker every 30 seconds, and only when the distro may be asked at all (`Pool::distro_reachable`: not while its image is being compacted). The refusals that cost nothing come first: a job of this supervisor runs in the distro, what an earlier supervisor left in it is not known yet or still runs, the pool stopped the distro less than 10 minutes ago. Only then the distro is asked how many commands of someone else (a `ci-pool enter` shell, a command of their own) run in it (`guest-sessions`, which only counts; the pool's own keep-up command is ended first), and a count above 0, or one that cannot be read, is a no (a guest older than this program says to run `ci-pool setup`). Two missing sync answers in a row (`restart_due`) trigger the same checks. If the guest cannot count, the supervisor leaves the distro running. A no keeps the marker, is in `status.json` (`distro_pending_restart_wait`, which `doctor` shows beside the marker) and once in the log, and is asked again at the next look. A stop by any path (this restart, the restart of a distro that does not answer, compacting its image) removes the marker; one that cannot be removed is an entry that needs a person (`distro:marker`) and no stop is made for it again. `doctor` names the marker (after a day as needing a person). `ci-pool setup --plan` prints what `setup` would do on this machine and changes nothing; `--json` is
the same as JSON (`deploy/setup-plan-example.json` is the recorded shape) and the read-only MCP tool
`setup_plan` returns it. Each step is `done`, `todo`, `blocked` or `skipped`; a blocked one carries `fix`
(one runnable PowerShell line, or empty when no command exists) and `who` (`agent` can run it, `person` must: a browser sign-in, an elevated prompt, a
restart). The exit code is 0 when nothing blocks, 1 when no plan could be made (`--json` then prints `{"error", "fix", "who", "note"}`), 2 when blocked by what an agent can fix, 3 when a
person must act. The plan and the run are the same code: one table of steps (`src/setup/steps.rs`),
each with a `check` and an `apply`, walked with or without the switch that applies. The steps reach
the machine only through the `Machine` trait (`src/setup/machine.rs`): the real one (`real.rs`) does not exist
in a test build, tests get `fake.rs`, and `guard.rs` fails a test when `steps.rs` names anything outside a
short allow-list. A run exits 0 (ready, or installed and not proven), 1 (a step failed) or 4 (installed, only
the proof failed); the proof runs on a first install and with `--prove`, not on every repair.
`ci-pool setup --guest-only` puts this program's Linux half into the install's distro and checks it answers
with this program's protocol, and does nothing else.

The distro: when no WSL distro of the configured name exists, `setup` imports one (`--distro NAME`,
default `ci-pool` for a new install; an existing config keeps the name it has, and a config that never
named one on a machine with `rocky10` and no `ci-pool` keeps `rocky10`). The root filesystem is
`--rootfs FILE`, or a download of the Rocky Linux WSL image the provisioning scripts are written for,
pinned by address and SHA-256 in `src/setup/rootfs.rs` (read from the distribution's own download site;
the file says where and when), size- and time-bounded and checked before anything is imported. The
image goes to `--distro-dir` (default `<home>/distro/<name>`). A distro that exists is used as it is.
WSL itself missing, or virtualization off, is a `FAIL` with the one command to run; `setup` does not
switch WSL on or touch firmware.

The home is the folder of the config `setup` chose (the registered service's, or `--config`, or the new one `--home` names),
whichever folder the program runs from; a build folder never gets a `current.json` (`home_dir` in `src/config/mod.rs` is
the one place a program's home is found: a program in `versions\<name>\` belongs to the folder above `versions`). Two steps
of the table are the launcher's: `binary` and `launcher` (`src/update/install.rs`, driven through the `Machine` trait:
`place_binary`, `home_current`, `launcher_runs`, `bring_up`). `binary` takes the update lock of the home's state folder (no
`ci-pool update` runs beside it, and none is being tried by the service: refused with the version named), checks that this
program answers `--version`, then decides ONE value before anything is touched, `will_run`, the version `current.json` will
name afterwards. Only a supervisor that is not that version under a launcher (or that sits on the file to be copied) is asked to
finish its jobs and leave. Setup writes the drain marker and reports any write or cleanup error. When `--wait-secs`
expires, setup stops the replacement and leaves the jobs running. A setup that changes nothing drains nothing. A guard starts the service
again however setup ends (a failed step, a panic, Ctrl-C) and says so. Then the copy, and `current.json`. `launcher` comes
after `service`: it starts the service when no launcher runs, and reads back that a launcher holds `launcher.lock` and that the
supervisor under it is `will_run` (its PASS line says which version runs; otherwise the FAIL line carries the one command).
Setup never stops the distro for the launcher: a new guest is put in by the supervisor once no job runs in the distro, and a
restart the distro needs goes through `restart-pending` and the supervisor's `may_stop_distro`. `run` in a folder without
`current.json` (and without `versions\`) is a plain supervisor, a development run.


Only a tag push in the upstream repository publishes. Tag `vX.Y.Z` matching `Cargo.toml` on the default branch's history after a completed push run of `ci.yml` passed both `test` and `test-windows` on the commit. If tagged too early, wait for CI and tag again. The workflow
publishes a release through `.github/workflows/release.yml` on GitHub-hosted runners: `ci-pool.exe` (the Linux
half built in a pinned Rocky Linux 9 container and embedded by `deploy/build.ps1 -GuestBin FILE`),
`ci-pool.exe.sha256`, the SBOM, `SKILL.md` (required, made by `ci-pool.exe skill --repo OWNER/NAME`) and build attestations of `ci-pool.exe`, the SBOM and `SKILL.md`. Both guest consumers check the producing job's SHA-256 and attestation before use. Supported distros for the Linux half include Rocky Linux 9 and 10
(and the Red Hat family releases with glibc 2.34 or newer); the workflow runs the built guest on both before it
publishes. `rust-toolchain.toml` pins the toolchain the release is built with; `deploy/build.ps1` copies it into the distro build, where rustup fetches that toolchain on the first build. On a machine that has the pool, `ci-pool update --check` says whether a newer release exists and
`ci-pool update` hands it to the service: the SHA-256 is compared and the attestation is verified
(`gh attestation verify`, before the downloaded program is run at all), the program goes into its own folder
`versions\<version>-<sha8>\ci-pool.exe` beside `ci-pool.exe` (a folder is written once and never changed; a
program file is never renamed, replaced or removed), it must read the install's config, and `current.json` gets
`trying`. `<home>\ci-pool.exe` is the launcher: any command it is given runs the program `current.json` names (the
exception is `setup`, which runs as itself and, when it replaced the launcher, makes the launcher's own program
current), and `run` is the service loop: it starts `trying` when the supervisor has left (the update asked it to
finish its jobs, `--stop-jobs` is the only way jobs are ended), calls it good when it has been up 60 s and has written
`status.json` twice itself, with the distro's guest in place or `status.json` saying why it is not (`distro_closed`, `distro_stop_wait`, `distro_pending_restart_wait`, `distro_rival`: a distro closed for compacting, which an earlier run's `diskpart` can keep for up to two hours across a start, is a healthy supervisor and not a failed start; `guest_settled` in `src/update/launcher.rs` is the one place that reads it; `setup`'s read-back reads only the supervisor's lock and the version in its status) (a program from before that: a fresh file and 90 s), and starts the current program
again, with the version in `failed`, when it exits, never writes, or hangs. The launcher calls nothing of `schtasks`;
`update --wait` follows the trial and exits by what the service decided. The Linux half follows the program that runs: the
supervisor puts its own guest binary in the distro at its start when the versions differ and no job runs there.
The launcher never reads the config: `current.json` carries the state folder and the config path (written by
`setup` and `update`; with no `current.json` one loose read of the config file takes `state_dir`, unknown keys
ignored). `run` from a home (a folder that has `current.json` or `versions\`) is the launcher loop, a missing
`current.json` meaning the program beside it. One launcher runs per home, by a lock: `serve` holds `launcher.lock` in
the state folder open for its life; a second `run` there writes nothing (no log line, no state folder, no
`launcher.json`), prints who runs to stderr and exits 0. The launcher owns ONE file, `launcher.json`, rewritten
atomically on every change and every pass: `pid`, `since`, `running`, `child_started`, `trying`, `blocked`
(`reason`, `since`, `tries`) and `handover` (`to`, `jobs`). Everything that reads it (`ci-pool`, `doctor`, `update
--wait`, `setup`'s read-back) tries the lock first and shows nothing from the file when no launcher holds it, so a
reused pid is no launcher and no sentence outlives the launcher or the state it described. `update` hands a trial only
to a live launcher; for a plain service it says the exact `ci-pool setup --config "<home>\ci-pool.toml"` (true from any
folder) before it downloads anything (every refusal that needs no download comes before the download, and a person's
update clears a rollback's `declined` only after they have passed); `doctor` warns about a plain service whenever the
home has a program. The launcher starts a trial with `CI_POOL_TRIAL=<folder>`: that supervisor admits no job until
`current.json` names the folder as current. At 900 seconds it reports the delay once and continues to hold jobs until
promotion. The old supervisor drains for as long as its jobs run (no cap:
self-hosted jobs run for days); meanwhile `ci-pool`, `doctor` and `update --wait` say "version X waits for N job(s)
of the old one to end". To set a deadline, specify `ci-pool update --stop-jobs` when starting the update. A promoted version that leaves
without being asked 3 times in 10 minutes gives way to `previous` (tried like any trial, the bad one listed as
failed); with no previous it is started again with a wait that grows to 5 minutes. Exits that are the machine's state,
not the version's (the config does not load, no token, the lock is held: the typed `exitcode::Exit`, codes 12, 13 and
14, shared by the supervisor and the launcher; a supervisor that is not under a launcher and finds the lock held still exits 0, as before) are never counted: the launcher waits with the same growing wait and
says once (log, attention, and `blocked` in `launcher.json`, shown by `ci-pool` and `doctor` as "the supervisor cannot
start: <reason>"; the field is cleared once a child has stayed up 60 s); a trial that ends with one is not judged
(recorded like a timeout), never `failed`, and `previous` is never marked failed. An exit 0 with a stop marker present
is a stop, not a crash. A trial that is up but not judged good in `LIMIT_SECS` = 600 s has timed out, and so has one
that was not judged because of machine state. `Current::auto_may_try` checks the failure history in `current.json`.
Automatic updates skip failed versions and retry unjudged versions after 24 hours, at most three attempts in total.
`doctor` names exhausted versions. A successful trial clears its timeout history. `update.json` records the latest
attempt and the version declined by a rollback. Promotion preserves that refusal for the daily check and its worker.
`current.json` keeps the full SHA-256 of every program it names; the launcher checks it before it starts a version as
the service (commands check size and time), a folder of an existing name with another program is never reused (a
16-digit name is used), and the program beside the launcher is kept under `versions\` before the first update.
Whatever goes wrong with the launcher or a version, `CI_POOL_RAW=1` runs the program beside the launcher as itself
(every launcher message that falls back or cannot start says so). `doctor` warns when the home can be written by
accounts other than its owner, administrators and SYSTEM (and prints the `icacls` line; it changes no rights).
The launcher keeps a hard link to the old `ci-pool.exe` and replaces the scheduled path in one `FileRenameInfoEx` operation only when a release requires a newer launcher and that
release is proven good. `ci-pool update --rollback` tries the previous version the same way; a version rolled back
from is never installed by `auto`, nor one in `failed` (a person's `ci-pool update` installs it). The supervisor's upkeep keeps the current, the previous and
one more version folder; `ci-pool clean` lists the rest and the files an earlier scheme left (`.prev`, `.prev2`,
`.new`, `.failed`, `ci-pool.update.json`), which nothing reads. `doctor` (read-only) says what is wrong with the layout.
`[update] auto = true` makes the supervisor
do this once a day when no job runs and only with a verified attestation; `ci-pool doctor` (no network) says what
the last look and the last update found.

Trust: whoever can publish a release of the repository that `[update] repo` names (and so run its release
workflow) controls every machine that updates from it. The checksum says the download is the release's file; the
attestation, checked with `--repo`, `--signer-workflow <repo>/.github/workflows/release.yml`,
`--source-ref refs/tags/v<version>` and `--source-digest` for the current tag commit, identifies the workflow and source. Nothing
checks that the repository is the right one, nor that the tag's code is good. Keep the
repository's tag and workflow permissions as tight as the machines it updates.

## Serve a repository

Nothing is registered. The config lists accounts (`owners = ["me", "my-org"]`); a repository joins
by writing `runs-on: cp` in a workflow (`cp-docker` for jobs that start containers), and leaves by
removing it. The supervisor looks every 10 minutes; `ci-pool discover` shows what it would serve
right now. Whether a repository is public is read from GitHub, and public repositories get their
own caches.

A job that needs Windows itself writes `runs-on: cp-win`. It runs on the host inside a Windows
job object that holds its memory limit and ends every process of the job with the slot. Jobs on
Windows share a user and the files, so a fork's pull request is never run there. `ci-pool
win-check` runs stand-in jobs through the real Windows slot (limit, CPUs, caches, leftovers, idle,
refusal). `ci-pool enter owner/name --win` opens the scene of its last Windows job; `ci-pool clean`
lists what Windows jobs keep.

Discovery does not see two cases, which go into `repos` by hand (`ci-pool add owner/name`):
- forks (their workflow files were written upstream);
- a repository of a person's account before its default branch names the pool: the pull request
  that joins it would get no runner. `ci-pool add` lists it for that reason;
- workflows that take the runner name from a repository variable instead of writing it.

A job can tell the pool two things about itself by writing a file `.ci-pool-job` at the root of its
checkout (one `key = value` per line): `rerun = off` (a failed run is never run again for flaky
tests because of this job) and `name = X` (its test history is kept under X, not under the name
GitHub shows, so shards or a renamed job keep one history). A line the pool does not understand
is named in the slot's log (`slot-exec: .ci-pool-job not understood`), not applied.

The whole config is a few lines (`deploy/template.toml`); every other setting has a built-in
default listed in `deploy/defaults.toml`.

`ci-pool add owner/name` also writes the pull request that moves the repository's self-hosted
jobs to the pool (`--dry-run` prints the edit). Lines it marks `yours` are left for a person: a
`runs-on` that is an expression, or a workflow with no `push` trigger for the queue's test branch.

## Merge queue

Part of the same program and config; it has no list of repositories. It follows one label
(`[queue] label`, default `ready-to-merge`) on pull requests in every repository of the owners.
`ci-pool queue --once` says what it would do and changes nothing. It lands pull requests only
with `[queue] enabled = true` (inside the supervisor) or `ci-pool queue --write`.

What a pull request has to meet is fixed typed settings, not a condition language: `[queue.enter]` (to enter,
besides the label) and `[queue.land]` (to land; checks are read on the tested result), and the merge protections as named
switches in `[queue.protections]`. `merge-queue/src/rules.rs` judges them in one pure function over a plain `Facts`
struct and says each unmet requirement in words; `gh/facts.rs` is the one place that fills the facts. With nothing
written, the label is the only entry condition. Unmet ones are shown by `queue --once` and in the status comment;
protections are reported as the check run `ci-pool merge protections` (`gh/protections_io.rs`). Unusable settings are
reported by `ci-pool config validate` with key and line.

Which pull requests carry the label is read once per repository per pass and shared by all its queues (`merge-queue/src/gh/labelled.rs`; its header says which question sees what). An unchanged pass costs two conditional requests that GitHub answers 304: the most recently updated labelled item (it sees pushes, edits, comments, reviews: anything that touches a member) and the page of 10 newest events of `issues/events` (it sees a member leaving, labels on and off, closes, merges, reopenings, force pushes, retargets, draft toggles; a plain push is in no feed). On a busy repository the feed moves at almost every pass (measured: about 6 events a minute, mostly `subscribed` and `mentioned`; a 10-event page is 96 KB, 20 is 204 KB, 100 is 826 KB), so a moved feed is not a read: its events that were not on the last page (by id, not by order: ids are not in the order of time) are judged one by one (`labelled/feed.rs`) and the listing is read only when one can change it (a label event of this label, a reopening, or a close, merge, force push, retarget, draft toggle or rename of a pull request that is listed), or when more events came than the page holds. A change is read as only what changed (back to the newest `updated` GitHub itself gave, never one `fresh` wrote; merged into the kept listing, checked against GraphQL's `totalCount`, a full read when the sizes differ), and the whole listing is read again every 5 minutes. A full read whose count and list differ, or whose list says none while the REST list has a pull request (or the reverse), is an error that keeps the listing; the third uneven one in a row is said. A listing that drops to nothing, or by more than 5 and a fifth, or that lacks a pull request a queue has in a batch under test or waiting (each queue tells the reader at the end of its pass, `Hub::in_flight`; what the queue itself took out does not count), is not believed until a full read 30 s later says the same and the label still exists (`GET /repos/{repo}/labels/{label}`); the first read after a restart is held against what the queues' saved state lists (`Shared::seed`), and with no listing a held read is an error, never an empty list. When the label does not exist the queue holds what it has, `status.json` `error` and `doctor` say so with the time it gives up, and after 6 hours it is treated as gone: batches are called off, test branches deleted, the queue closed, each pull request told "the label `x` no longer exists in this repository" once (as many a pass as the pass's one budget of writes, `[queue] status_writes_per_pass`, lets: the same budget a pause or a freeze spends; the queue stays open for the rest, and is closed only when all are told); if the label is created again, what carries it enters as new (the 6 hours count from when it was found, in memory: a restart counts them again). A repository that cannot be reached (404 for the labelled question and for `GET /repos/{repo}`: gone, or this token cannot see it; or a 301, which the agents do not follow: the error names the new repository, and the configuration has to name it) is said in `status.json` `error` and `doctor` with the time it was found and the time it is given up, is asked again every 5 minutes instead of every pass, and after 6 hours is treated like a gone label except that nothing is written to it (no branch deleted, nobody told): the queue is closed here (by the loop, before the pass steps it, whatever it holds in flight; it is not opened again until the 5-minute question is due) and its saved state kept aside as `*.json.lost` (`keep::Keep::open_aside`: a dry run moves nothing). Pull requests the queue itself landed or took out, or `fresh` found out of the set, stay out of the listing until GitHub's agrees. What is acted on is not read from that memory: `Hub::fresh(&[numbers])` asks GitHub for pull requests by number (one request per 50) just before a batch's commit is built and just before the base branch moves, and returns the facts of every number that exists, whatever its label, base and state (`Labelled::state`: open, closed, merged); `core::gate::fresh_split` judges them against `Hub::base_branch()` and `Hub::queue_label()` and leaves out a member that changed. A read that failed or was cut is an error that keeps the last good listing and closes no queue (`status.json` carries it as `error`, which `doctor` prints, and GitHub's rate limits (in the crate `queue-http`, `merge-queue/http/src/limit.rs`) hold the whole pass and are shown as `waiting`; times there are monotonic, `merge-queue/http/src/clock.rs`; the cache of conditional answers is keyed by token and API host). For code that builds on it, `Reader::labelled_all()` (every labelled pull request of the repository, any base) and `Reader::labelled_base()` (those of this queue's base), also on `Hub`, return `Labelled` records (number, head, base, author, fork, draft, updated, all labels (up to 100; more fails the read), body, `review_decision`, `milestone`, `state`, and more): a new fact is added in five places (the field in `core::Labelled`; `fields!` and `parse` in `gh/labelled/list.rs`; the fake's `Pull` and `node()` in `gh/fake.rs`; the one test that spells a `Labelled` out in full, in `gh/labelled/tests.rs`), a field that is a connection (a list with `first:N`) costs rate-limit points of its own (`assignees(first:100)` made a page of 100 cost 2 points instead of 1, measured with `rateLimit { cost }`), and a `step` is handed the pass's one ready list instead of asking for it. A hub that holds another hub (`gh::scoped::Scoped`) writes every method of `Hub` itself and forwards it, because a method left to its default body compiles and drops the call (a queue behind `Scoped` once never told the reader what it had in flight), and `tests/layering/hubs.rs` fails with the missing names until it does.

A queue that writes also shows each pull request where it stands (`merge-queue/src/surface.rs`,
`[queue] show_state`): a check run `ci-pool merge queue` (a GitHub App token is needed; with a
personal token the queue says so once and keeps its commit status), labels `queued_label`,
`checking_label`, `dequeued_label`, and one comment edited in place (`status_comments`) that ends
in `<!-- ci-pool:report {json} -->`. It writes only what changed since the last pass. Telling pull requests something that only a hold or a label that is gone says is bounded: at
most `TELL_PER_STEP` (20) writes in a step, spent from one `core::Budget` by the step's own tellings
(`core/gate.rs::announce`) and the pass over what each pull request shows (`shown.rs`); the rest follow in
the steps after, and the queue stays open for them. A dry run
(`ci-pool queue --once`, MCP `queue_plan`) prints and returns what each pull request would show.
A dry run writes nothing on this machine either: no state, no status, no list of open queues, no
holds, no event log, no record of the config, not even a missing directory. It cannot: everything the
loop keeps goes through `merge-queue/src/keep.rs` (what the conflict passes remember too:
`Keep::conflicts`), whose `Disk` writes and whose `Look` (what a dry
run is given) has nothing in it that can; a test runs a dry pass over a lived-in directory and
compares every file's bytes and time, and another reads `lib.rs` for a write that goes round `Keep`.
Every writer asks `keep::writable` first (`Disk`, and the files of `holds.rs`): it refuses a write to an
empty path (its temporary file would land in the folder the program runs in) and, in a test, one inside
the crate folder, where the test that wrote it panics with its own name (a test that needs a path takes
one under `std::env::temp_dir()`). Nothing compares the crate folder with git, so a developer's own
untracked `notes.md` there fails no test.

What the queue reads of a pull request is remembered by what moves it (`merge-queue/src/gh/facts.rs`):
the pull request itself (title, labels, base, files, reviews as submitted) by head and `updated_at`;
the checks of its head on a timer (20 s while something runs or is missing, backing off to 5 min;
only for `[queue.enter]` checks, and only inside the front window, `batch_max` x 3 at least 20,
further back they are read once per head); who a person is (write permission, team members) for ten
minutes, shared. Each landing reads fresh facts and shares tested checks only within that attempt. Entry can reuse the readability of up to 50 tested commits within one `holds` call. First looks at pull requests not seen before
share `[queue] requests_per_minute` (default 300) per process; a limit answer is recorded in one place, inside the crate `merge-queue/http` (`queue-http`: `limit.rs`, `budget.rs`, `clock.rs`).

Requests and child processes (what is enforced, and by what; nothing else is claimed):
- Every request of the queue goes through `queue_http::Client` (`get`, `graphql`, `send`). It takes the process's one record of limits itself (`Limits::of_process()`; `Limits` has no `Default` and no constructor; a `Client` is made with `Client::new(token)`, with no way to give it another record), asks it before it sends and tells it the answer after, also when the body of the answer cannot be read. Outside test builds this is the compiler's doing (`compile_fail` doctests in `merge-queue/http/src/lib.rs`). `send` knows `POST`, `PATCH` and `DELETE` and refuses any other word; a write that failed after it may have left says "the request may have been sent". Time limit 30 s, size of an answer 16 MiB, set in the crate; the token is taken out of every error text.
- Test builds (the crate's own tests, and `merge-queue`'s through the feature `loopback-only`) have one record per test thread, can aim a client elsewhere only through `Client::at_local` (which exists only in those builds), and panic on any host that is not this machine (`127.0.0.1`, `localhost`, `[::1]`; an address with user information such as `http://localhost:1@host` is refused). The root crate's tests do not turn the feature on: they do not run the queue's requests.
- Only `queue-http` of the queue's crates depends on an HTTP or TLS client: test `merge-queue/src/gh/boundary_tests.rs` reads the resolved packages of the three lockfiles (`merge-queue`, `merge-queue/settings`, `merge-queue/http`), so a table dependency, a renamed `package` or a path dependency on a crate that has one shows up; the direct dependencies of each of the three crates are an allow-list there. The root crate's own `ureq` (the scale-set client) is not part of the queue and is not covered.
- Only `gh/` and `webhook.rs` (the webhooks of `notify_url`/`notify_slack_url`, which are not GitHub requests but are held and limited by the same record) may name `queue_http` (the layering test).
- `#![forbid(unsafe_code)]` stands first in the `lib.rs` of `queue-settings` and `queue-http`, and `#![deny(unsafe_code)]` in `merge-queue`'s (tested): the queue crate needs `unsafe` in exactly one file, `notify/command.rs` (it stops every process a `notify_command` started: `kill` on a process group, a job object), which lifts the denial for itself; a denial can be lifted, a prohibition cannot, so the test lists that file as the only one that lifts it and the token test counts its `unsafe` blocks.
- The token test (`boundary_tests.rs`) is a tripwire for ordinary code: these identifiers, outside the listed lines, fail the test. It is not a proof against code written to evade it (a macro can build a name from parts; a dependency can do the work). What holds the boundary is: only `queue-http` has an HTTP or TLS client among the queue's crates' dependencies (the lockfile test), each crate's direct dependencies are an allow-list, and the denial of unsafe code. The test splits every `.rs` file under `src`, `tests`, `benches` and `examples` of the three crates (folders called `target` or `.tmp` inside them too) and each `build.rs` into tokens, so comments, the insides of strings and characters, and white space do not matter; and it fails on the names for starting a program, `TcpStream`, `TcpListener`, `UdpSocket`, `UnixStream`, `UnixListener`, `UnixDatagram`, `unsafe`, `include` followed by `!`, `std::os` (also inside `std::{..}`), `extern` followed by a string, and a key `path` inside any attribute (`r#path` and nested `cfg_attr(..)` too), unless they stand inside an allowance: `allowances()` gives, for each, the file, the token sequence, how many times it occurs and what it may do (`gh auth token` in `gh/http.rs`, `git` in `info.rs`, and in tests the local server and the programs `scopes/tests.rs` runs in temporary directories). Occurrences of a listed sequence are not looked at, and a listed sequence that occurs another number of times fails. `info.rs` also refuses at run time every `git` call but reading a batch's note and fetching its notes ref (`info::allowed`).
- The writes the queue repeats are ones where a repeat does no harm or where the caller looks first: commit statuses (the same context replaces), labels, forced branch updates, deletes (a 404 is accepted), the queue's comment (found again by its marker before another is made); a check run may be made twice.

The queue reads limit headers on every HTTP status, including 2xx. `x-ratelimit-remaining: 0` with `x-ratelimit-reset` holds only that resource until reset, measured against GitHub's `Date`. `Retry-After` holds every request in the process. Only a 403 or 429 can start a hold from rate limit or abuse detection text, regardless of content type. When headers and text both signal a limit, the queue waits once until the later deadline. A bare 429 or a text-only limit holds every request for a minute. Waits without a stated time double on repeats, and all waits are capped at an hour.

A write the hold keeps back stays owed. A time limit of the queue counts only time it knows it could not look: the stretch from the last good look to the next good look when a step failed or was held by the rate limit, and from the saved `State.seen_at` to the first good look of a restarted process; every running clock moves forward by it. Two good looks are never a blind stretch however far apart (a slow pass is not a blind one); `State.looked` is set only by a step that ended well and `begin_pass` takes it at the start of every pass for every queue (`pass::start_pass`), so a pass that ends early (a whole-pass hold, a failed read of the list, a panic) is not a look without any of those paths having to say so; it is false in a new process.

A queue whose steps keep failing is counted only over passes that really tried a step (`core/failing.rs`, kept in the saved state): a pass the rate limit held, a panic or an early return neither extends the run nor counts in it, and the seconds are summed only across tried failures that followed each other (`status.json` `queues[].error`, `error_secs`, `error_steps`, and the typed cause `error_kind`, `error_repo`, `error_label`). `doctor` FAILs after 10 minutes of those seconds (a pass held by a limit is said as a wait, never as a failure, in `doctor` and the overview; a `status.json` older than the supervisor's staleness rule is not believed). What to do is chosen by the typed cause the reader knows (`core::failing::Cause`, made where the cause is found: the label does not exist, the repository answers 404 or moved, anything else), by one function (`core::failing::remedy`) used by `doctor`, the overview and the members' words: a label that does not exist says to create it (`gh label create`) or set `[queue] label`, a repository that cannot be reached says to look at the token's or App's access to it, anything else the token and the network. A label that does not exist tells nobody and is one `doctor` WARN (deleting it on purpose is not a failure). Once there are at least `TELL_AFTER_STEPS` (20) tried failures and an hour of failing steps, each member of the batch under test is told once, in `telling::in_turn` order within the remaining `status_writes_per_pass` allowance: its commit status says one short sentence per kind that fits GitHub's 140 characters whole (`status_words`), pointing to the queue's own comment when `status_comments = "all"`, else to the check run when check runs are written, else (with `show_state = false`, a dry run, or neither written) saying in its short form what to do; the comment and the check run's summary say the whole words with the remedy (`Stage::Failing`); the error and cause at the moment of the first telling are the words of every later member. A member counts as told only when the write worked; who was told survives a restart.

A write that tells a pull request something (`core::tell`, `core/telling.rs`) that GitHub refuses is not repeated at every step. Refusals are of three kinds (`telling::about`). About the pull request (409, 422 and the other refusals of one write): its own wait only (30 s doubling to half an hour; after 6 tries it is counted once in `status.json` `tells_given_up` and waits an hour), never re-armed by another pull request's success; a new head commit or a new reason is a new key, and the entries of the old one go. About the repository or GitHub at once (no answer, 5xx, 401, 429, and a 403 that comes with a limit, which the writer reads as a 429): the same waits, and also a hold on every telling on the repository (`State::write_block`) for a wait of its own that grows the same way (so fifty held pull requests cost one request each wait); `doctor` says once per queue "cannot write statuses on this repository" with the status it got. Doubtful (a 403 without a limit, a 404 on a pull request's write or on the read of it): the pull request's own refusal first; when three different pull requests in a row (`State::streak`, at most three kept) got the same status (the count starts again at a write that works or at a different doubtful status; a 422 or a 5xx between does not reset it), they are counted for the repository and a suspected hold is set: it blocks only tellings that were refused before, while tellings never tried still go on (each costs one write, once), and `doctor` says "N pull requests are refused (403): if it is the token, ..." instead. A write that works ends the hold, whatever its kind; when the hold was only suspected and the write that worked was for a pull request never tried before, the entries counted for the repository go back to being their pull requests' own, with their own waits (a few pull requests whose head commit is gone are not an outage), otherwise what was refused for the repository is due. One drain rule for every way a hold ends: `State::draining` (saved, so a restart in the middle keeps the spread) tries at most `TELL_STEP_MAX` (20) tellings a step, retries taking at most half of a step, until a step needs fewer. Gate announcements and failing batches use `telling::in_turn`. Untried requests alternate between the oldest and newest first-wanted times, starting with the oldest. Ties keep queue order. Retries follow, fewest refusals first. Every refusal is kept with its wait, whatever its kind, by one function (`record`): in `State::tell_refused`, or when that holds `REFUSED_MAX` (1000) in `State::overflow` with a wait of at least half an hour and at most `OVERFLOW_PER_STEP` (10) of them tried in a step; nothing is dropped, and a refused telling is never read as one never tried. Both the request budget and the per-pass limit on distinct pull requests apply even to first attempts. A request never sent because a limit holds it is not a refusal and is not counted (`Wrote::Held`). Waits go when the pull request leaves the queue, or (for those told by the gate) when it is still queued but no longer held. A hold whose wait is over, with nothing refused for the repository left waiting or with every pull request gone, ends. A refusal's counters are not what a restart needs, so they are saved on the throttled path (once a minute), not at every step; `draining` is. A held pull request whose telling has not got through is shown as held, with "the reason is not yet written to the pull request", from the queue's own facts (`pass::held_view`), not as queued.

Passes that panicked are counted apart (`status.json` `queues[].panics`, `panic` with the message and place; a restarted process reads them back from the file): after 3 in a row (`QUEUE_PANIC_FAIL_PASSES`, in `vitals.rs`) `doctor` FAILs with them and the overview says it, and one pass that does not panic clears them. The saved state is written when a restart needs it (the batch, the start of the run, its becoming due, who was told, whether a hold is being drained) and otherwise at most once a minute (`pass::save_due`).

A queue closed after its repository was lost for 6 hours has its state kept as `*.json.lost`. The saved state names its repository (GitHub's node id and creation time, `State::repo_id`): when the repository answers again the `.lost` state is taken back (one log line) only if no newer state exists and it is of the same repository (a state with no id, from an older version, only if it is younger than a day); a live state of another repository is set aside as `*.json.other`; a `.lost` state beside a newer state is listed as left over by `ci-pool clean`.

The pull requests' part is kept in `<state_dir>/facts/<repo>@<base>.json`
(titles, labels, branch names, author logins, file paths, review states; no descriptions) at most every
5 minutes and at most 8 MiB; delete it to forget.

A queue that writes keeps an append-only event log per queue in the queue's state directory
(`merge-queue/src/events.rs`, written from `tick`; 4 MiB and 90 days at most). `ci-pool queue
--stats [--days N] [--json]` reads those logs (no GitHub call) and shows merged rate, queue time and
what it is spent on, CI runs and runtime, exits by reason, CI failure rate, bisections, reruns, queue
and batch size, Fail First stops and the time they saved, and what size and number of checks those
numbers call for (`merge-queue/src/stats.rs`; MCP tool `queue_stats`). A dry run writes no log.
`ci-pool queue --advise CI_MINUTES PASS_RATE MERGES_PER_HOUR USAGE_PCT` gives the same advice for
numbers of your own.

How batches are scheduled is `[queue]` settings (`merge-queue/settings/src/lib.rs`, every default
in `deploy/defaults.toml` keeps one batch of up to four, tested alone, cut in halves when it fails):
`batch_min` and `batch_sizing` (`fixed`, `backlog`, `results`), `batch_max_wait_secs`, `split`
(`bisect`, `multiway`, `one-by-one`), `batch_max_failure_resolution_attempts`, `fail_first` and
`fail_first_skip`, and, to test several batches at once, `max_parallel_checks` (or
`parallel_checks_follow_pool`: no more than the runners the pool has free) with `mode` (`serial`
stacks each on the last, `parallel` stacks batches that share a scope, `isolated` builds each on
the base) and `scopes` (`[queue.scopes.files.<name>]` patterns, `[queue.scopes.barrier_files]`: the
same keys the scopes part of the queue reads), `capacities`, `default_capacity`,
`skip_intermediate_results`, `group_batches`. `ci-pool config validate` refuses a combination that
cannot work and says how to fix it (`schedule_problem`). The choosing, sizing and cutting are pure functions in
`merge-queue/src/core/` (`batch.rs`, `sizing.rs`, `shape.rs`, `split.rs`, `speculate.rs`,
`failfirst.rs`, `stale.rs`, `inference.rs`) tested without GitHub, and `core/tests/model.rs` runs the
whole of it against a hub that knows the truth over random configurations and stories (a fixed
set of seeds in `cargo test`; `tools/model-sweep.sh LO HI [SET...]` for the long run, over the named sets of knobs
the model's header lists: `--list` shows them (pause, freeze and a method that makes no merge commit are knobs of it: `MQ_PAUSE`,
`MQ_FREEZE`, `MQ_NOJOIN`). The oracle's carve-outs are four, each a design decision with its
reason in the model's header, and only configurations `config validate` accepts are run); test branches beyond the first are `merge-queue/test/<base>@N`
and are deleted when the queue empties.

Two things the scheduling does not do for you, in plain words:

- `mode = "parallel"` and `"isolated"` (off by default, refused by `config validate` unless
  `[queue.scopes.files]` names the parts of the repository; barrier files alone are not enough) land
  batches that share no scope **without having been tested together**. What is still guaranteed:
  each batch passed on the base it was built on; and what reached the base since is worked out from
  the base itself, never from the moment of a landing (`core/stale.rs`): the queue keeps the moves of
  the base it made (the commit it moved from, the one it made, what and which pull requests it landed;
  kept back to the oldest base a batch in flight stands on, at most 2048, in the state) and follows them
  back from the base as it is. A base commit they do not explain (an outside push, a
  landing whose record the state lost, a record cut short) counts as touching every scope. On every pass
  for every batch in test, and again when it lands, a batch that shares a scope with that (or says
  nothing of what it touches) is stopped and built again on the base as it is: it is never merged, so an
  outside push builds everything in test again; a batch is not stacked on a batch built before such a
  landing, it waits. Only a batch whose scopes reached the base in nothing is merged into the moved base,
  and that is atomic like a fast-forward: the merge commit is made off to the side on the base that was
  read (a private ref `merge-queue/land/<base>`, a prefix of its own, kept until the base has moved or the
  preparation is dropped and swept with the other queue branches when a queue empties, so the commit is
  never unreferenced; its parents are that base and the batch tip, and its message ends in a line
  `Queue-Members: 12 15 19` naming every member, at most 256; noted in `State.prepared`; 3 requests; a ref left under
  the old name `<build branch>-land` is swept with the others), and the base moves to
  it by a fast-forward in the next step, in the same pass (1 request). `core/land.rs::move_base` is the
  one place in the core that calls `Hub::fast_forward`, and it makes the last looks first (a freeze or a
  hold now, a pull request pushed to since, the refusal wait, the listing's `fresh_split`); the compiler holds
  it (`Hub::fast_forward` takes a `MoveToken` that only `land` can make) and a test
  (`the_base_moves_in_one_place_only`) fails when a second caller or a second maker of tokens appears. GitHub
  refuses the move when the base is no longer what was read: nothing landed, and the next pass judges the
  new base. While a landing waits (a refusal that passes, an answer that is lost) the queue does not stop:
  other batches go on being built and tested (they do not land), and every pull request that waits is told
  why nothing lands, from the one budget of the step, in every step (a free place is not needed to tell, and the
  words are taken back at the same pace when the reason is gone). A batch started while a landing waits records it
  (`Build.started_under`), and a red read on it, or on a base that is not the one the merge was made on, blames nobody
  until the landing is settled (`State::unsettled`): once recorded the base is in doubt as for any landing by merge,
  once given up the red is of the base as it is; a green stands. A merge that cannot be moved to for an hour
  (`PREPARED_MAX_SECS`, in the time the queue saw) is given up, said in the log and on each member, and a
  commit GitHub no longer has is dropped and the batch built again; before giving up on a merge whose
  place in the base cannot be read, the members are asked of GitHub: all merged is a landing (told and
  counted once; so is a force push that took the merge out while GitHub shows them merged; not a pull request
  GitHub says was merged as a commit that is not the queue's). A refusal that
  is a property of the repository (the base's protection asks checks of the commit, a pull request, a
  signature, linear history: `refuse.rs` classifies the text and keeps it) is not retried for an hour: the
  queue marks the repository "landing several batches by one merge is refused here", `doctor` says so once
  with the reason and the fix (let the queue's identity bypass, or accept one batch at a time), and from
  then it lands batch by batch by fast-forward to the tested tip for an hour (then it asks again; a reload
  does too). A refusal whose words the list does not know is given up after an hour as ever, and after three
  give-ups in a row it is treated as a property (kept until a reload, the raw text for `doctor`, said on the
  members). When even the fast-forward is refused with such words, nothing can land here: every waiting pull
  request is told so and `doctor` says the queue cannot land here at all. The base is never
  merged into. A landing is recorded as a move, told on each pull request ("not tested together with what
  landed meanwhile"), written to the event log as `combined` and counted by `ci-pool queue --stats`
  however it went: the answer lost (the base is read and is the commit that was made, or has moved on
  and one compare says the merge is in its history: an outside push on top of an applied move is a
  landing and then an ordinary outside move; a compare that cannot be read keeps the preparation and
  asks again), a later write of the step failing, or the process stopping right after the move
  (`prepared` is in the state before the move: the next pass finds the base at or above the commit and
  tells and counts it; a queue that starts from a wiped state reads the land ref (up to 6 times when the reads
  fail): its head in the base's history is a landing, its members from the message (believed only on a merge
  commit of two parents whose second the queue built) confirmed by GitHub, told and counted, the ref deleted; the log is reconciled with the state at start, so a landing told and not logged is written once).
  Only `mode = "serial"` lands exactly what was tested. Two queues of one base branch of one repository are
  refused at open with a line saying which.
  What a batch lands as follows `[queue] merge_method` (`Plan::merge_commits`, from `MergeMethod::merge_commits`), and every
  one of them moves the base in `land::move_base`, so what `[queue.land]` and the merge protections ask (judged by
  `rules::` through `gate::merge_gate`, on the commit that was tested, for every member of the chain at once; what is
  said to a member that waits comes out of the step's one budget, `State::telling.left`), a pause, a freeze, a closed
  window, what holds a member, a push to a member and a refusal's wait are looked at first: `merge` lands the chain of merge commits the batch was tested as
  (one per pull request, on the base it was built on); `merge-batch` lands the one merge commit of the batch; both may be
  joined to a base that moved since by the merge commit above (independent modes, disjoint scopes). `squash`
  lands the last commit tested (one new commit per pull request, `Queue-Landed: #N <head>` trailer) and
  the queue closes the pull requests itself afterwards (`owe`); `rebase` and `fast-forward` land the head GitHub
  rebased the branch to, which is what was tested, one pull request at a time (`batch_max` 1). These three never
  make a commit CI did not see: a base that moved means the batch is built again. A pause stops all of
  it at the top of the step, before anything is built, tested or moved, a landing that waits included; a freeze stops only
  the move, and held pull requests are tested.
  Where the scopes are wrong a pair that lands by merge can make the base red. A batch that fails (CI
  says red) on a base that holds such a merge no batch built since has passed (`core/doubt.rs`) is not
  blamed: its members wait, the base is tested once as it is; green ends the doubt. A red base is not a
  dead end: while it is known red (or its test said nothing: an unsure base is treated like a red one) the queue
  goes on testing, one batch at a time (no speculation, no parallel batches; the size is the settings' and a
  failure is bisected as usual), each on the base as it is, and every waiting pull request is told so.
  A batch that is green lands (it showed the base plus itself passes, which ends the doubt). A batch
  that is red on a red base takes nobody out and blames nobody: its members are told once "the base
  branch is red since the merge of #a, #b; tested with it and still red", and that their own change may be
  at fault as well, which is found out when the base is green again (they are tested once more); they wait
  and are not tested again on the same base and head. `ci-pool` and `ci-pool doctor` say so; the bare base is
  tested again after 15 minutes, then twice as long, at most 6 hours (a flaky red heals by itself), in the
  background: the re-test of a commit the test branch is at makes no push event, so it re-runs the earlier
  run through the API when it exists (GitHub allows it for 30 days, 50 attempts), and otherwise deletes and
  creates the ref. A test of the base that says nothing (no CI answer) is not green: the doubt stays, nobody
  is blamed and the queue goes on one batch at a time while it is asked again with the same back-off. A result
  is not held against anyone when it was produced on a base that is not the base now: a red batch whose root
  was built on an older base is built again on the present one first (once per members and base), and a
  split's inference does not stand when a batch that was not of the split landed meanwhile. What the queue knows
  of such merges is in its state: a queue that starts empty because its state could not be read
  (`State::lost`) doubts the first failure it finds on the base in the same way, and looks for a landing a
  stopped queue left open (a state file that is not there at all is a first start and does the second only).
- A split that sets the last pull request aside (`multiway`, `one-by-one`) keeps one `Inference`
  (`core/inference.rs`): the commit every pull request had in the failed batch and the commits the parts
  landed with. It ejects the one set aside as the culprit only when the batch failed on a CI verdict
  (not a timeout, a silence or a cancelled run) and `Inference::stands`: the parts that landed are
  exactly the parts of the cut, each with the commit it had in the failed batch, and the one set aside
  still has its commit. A new commit on any of them, a part that failed, a member that left or a part built
  again on another base makes that false. In any other case it goes back to the queue and is tested;
  nobody is ejected on inference alone.
  The ones a last round of a split leaves untested (`drop_after`, with the commit each had in `State::dropped`)
  leave only for a red that is the content's (not on a base in question, not a cancelled or silent run), and a
  pull request that was pushed to since (read from GitHub when the batch is resolved, `inference::still_at`) is
  neither dropped nor named the culprit of its old commit.
- What the queue lands is what was tested as it lands: the last read at the move is always fresh (no shortcut on
  an identical tree), `land::settle` decides the mode, method and scopes again before `move_base`, a merge made off
  to the side is believed only with the parents `[base, tip]`, the batch's scopes are those of all its members
  (an unknown one overlaps everything), a rebase method with `max_parallel_checks` above 1 needs `mode = "isolated"`
  (`config validate` says so), and a pause is looked at once more before every test, run again and move of the
  base. Only the queue's own pushes to its test branch count as its runs (`Reader::test_runs`).
- A failure that says nothing of the content (a cancelled or silent run, a timeout, a red read on a base that
  moved again after the rebuilds were used up) blames nobody: the batch is held and tried again after
  `STUCK_WAIT_SECS` (doubling), `STUCK_TRIES` times, then held for good until a commit is pushed, and its pull
  requests are told so with the command (`core/stuck.rs`; at most `STUCK_MAX` are kept). A pull request that was
  red on a base known red, or one whose test said nothing, is tested again each time that base is tested again and
  is still not green, `doubt::TRIED_MAX` times at one head, then left with the same words and command. A state
  whose `doubt` key is the older list of numbers is read, and a dry run never moves a state file aside.
- A green batch that a freeze or a closed window holds back lets the batches beside it land and a free place start
  what the freeze lets through (in a queue where a batch stands on the one before, it gives way as it does when
  every place is taken). A landing found open from GitHub alone is recognised by the queue's own merge title (it
  names the second parent) whatever the commit templates say, and is given up after `TRIES_MAX` reads when GitHub
  never shows its members merged. The test branch of a base is spelt with `@` and `%` as `%40` and `%25`, so no
  base shares a name with the slot (`name@1`) of another. Fail First names only the checks of runs nobody is about
  to run again.
- `reuse_red` remembers a red by its tree only when it is red after the `retries` the settings allow
  (a failure that may still be run again is not a verdict). With `retries = 0` a single flaky red is
  remembered and ejects; set `retries`, or leave `reuse_red` off, where CI is flaky.
- A state file the queue cannot read is moved to `<file>.unread` (`doctor` warns while one lies
  there) and the queue starts empty; a file with a newer `version` than the program knows keeps the
  queue closed instead, with the fix in the message.

## Comment commands and workflow actions

`[queue] commands = true` (off by default) makes the queue read comments on the open pull requests of
the owners' repositories: `@<bot> queue|dequeue|requeue|refresh|update|rebase|squash [format]|backport <branch>...|copy <branch>...`
(`bot_name`, default the account of the token). The parser, who may run what (`commands_permission`,
`command_permissions`, `fork_author_commands`) and what a command does to the queue are pure
(`merge-queue/src/commands.rs`); the reader asks for the comments updated since the last look with a
conditional request (an unchanged list costs no rate limit), remembers what it handled per repository in
`<state>/commands/<repo>.json` and logs each command in `commands.log` there; it answers with a +1 reaction
and a short reply. A repository never looked at starts from now: old comments are not run. A comment is
kept as owed work in the memory (`cmds`) until its action is done: a failure is tried again (a minute
doubling to an hour), and after five tries it is given up, said once in a reply and to `doctor`. A pull request
that cannot be read waits the same way; a command on an issue that is not a pull request is ignored without a
word or a retry. A fork's pull request takes only the commands in `fork_author_commands` from its author, whatever access the
author's account has (the command itself is checked, nothing else). Text of a comment is never
echoed; someone who may not give commands gets no reply. A ticked check box is taken once (`Memory::ticked`, the comment's `updated_at`) as an owed command (`CmdOwed::tick`) saved before anything is done for it, its box is unchecked first (a reset that fails keeps it owed and runs nothing), and it runs only what write access may
run (the box comment is posted only on pull requests carrying the queue's label, `queue_controls_comment`,
off by default). A memory file that cannot be read is synced and moved aside as `.json.unread` (a dry run moves nothing) and `doctor` says so; commands newer than the last line of `commands.log` are served, never the whole history.
An event a switch saw is written into the memory as work the pull request still owes (only when the settings call for an action on it at all, `switches::can_apply`: an opening no switch is set for costs no read) and leaves only when each
action is done or has failed for good (retried five times, a minute doubling to an hour; then said in one comment
edited in place on the pull request, in the log, and by `doctor`; a read that a rate limit held is put off and costs no try; `SERVE_OWED_PER_PASS` pull requests are served in a pass, the ones due longest ago first). A decision about a push or a dismissal is made
by content, never by who pushed: the change of a head is the set of (path, mode, blob) that differ between its tree
and its merge base's tree (git trees, recursive); two heads are the same change when the sets are equal, and
anything unreadable or cut short by GitHub is a different change. A set of blob ids cannot be fooled by how a
patch is cut, a mode change or a moved hunk. A person
without permission gets no reply and no reaction, and costs one permission lookup (kept ten minutes, at most 500 kept; for what writes to a branch: squash,
rebase, update, backport, copy, queue, requeue, a lookup no older than 30 seconds). A comment is a command only if it was never edited after it was made
(`created_at` equals `updated_at`; an edited one is answered once, never obeyed) and its author is a person: a bot other than the
queue's own account is never heard, whatever `command_permissions` says. A command that waited (the budget, a limit) or that
waits for the merge (`backport`) is judged again in full when it is run (`issued::judge`, one pure function): the comment is read
again (deleted or edited: not run), the author's permission is read in that pass (unreadable: not run, said once), and a command
that acts on the head (`queue`, `requeue`, `update`, `rebase`, `squash`, `copy`) runs only on the head the pull request had when
it was seen (`dequeue`, `refresh` and `backport` are not tied to one; a retry after its own push is). A panic is
caught per comment and per pull request (the pull request is set aside at that head and said once, in the log
and to `doctor`; the rest of the pass and the pass's memory are kept). Every list is read to its end up to `LIST_PAGES_MAX` pages of 100 (`gh/actions_io.rs`: 10 000 pages, a million entries; a longer one is an error that names the list, never a shorter list; the branches a `*` pattern of `copy` or `backport` is matched against are limited to `BRANCH_PAGES_MAX` pages, 1000 branches, and a longer list refuses the command in words), and a `backport` or `copy` names at most `MAX_TARGET_ARGS` (20) branches or patterns; the comments are not paged by position (a list that moves under the reader would lose a command): each next request starts again from the update time of the last comment read, a comment seen twice is the later reading, and `since` (exclusive on GitHub) goes one second behind the oldest comment not yet dealt with. The cursor is the id of the last comment below every one that was put off or not reached (`Memory::advance`), so a permission that cannot be read or a pass that ran out of reads loses no command and no answer. The cost of a pass follows what changed, not how many pull
requests are open: comments are read with `since`, oldest first, and the pull requests that changed come from one
listing sorted by update time that is read only down to the time last seen (`feed_upto` in the memory); the first
look, and turning the switches on, read the open ones once. A pull request missing from the listing did not
change and is never taken for closed. The pull requests that changed are read from 60 seconds before the newest time seen; one that cannot be dealt
with five passes running is set aside and said. A queued pull request whose base moved is read again for conflicts (50 a pass).
Every write these commands and switches make (labels, branch updates, reviewers, dispatches, comments, reactions,
refs) counts against one budget per repository: `writes_per_minute` (default 20) and `writes_per_hour` (default 400,
under GitHub's 500 content-creating requests an hour). The times of the last hour's writes are kept in the memory file,
so a restart does not begin with an empty budget. The queue's own writes (merging, its test branches, its check run,
its labels and status comment) are outside this budget. What does not fit is kept (`cmds`, `owed`, `outbox`) and
done on later passes without a try counted. A 429, or a 403 that names the rate limit or carries `Retry-After`,
stops every write until the time GitHub names; the deadline is kept in the memory file (`paused_until`), so a
restart waits it out too.
Each person has an allowance: `commands_per_ten_minutes` (default 10) commands in ten minutes across the repository
(`fork_author_commands_per_ten_minutes`, default 3, for the author of a fork's pull request without write access). A
command past it is not run and not postponed: it gets one thumbs-down at most once a window for that person, is forgotten
and is written in the command log as refused (`owed::allow`); one person's flood leaves no backlog. Each pass serves every
`dequeue` first (it is the stop button: first in the order, but it counts in the person's allowance and waits for room in the write ceiling like every write), then the
other commands one person at a time in turn and each person's oldest first (`owed::service_order`), never in plain
comment order. Of the budget per minute and per hour half is for actions and failure notices and half for
acknowledgements, and an acknowledgement never takes from the first half; the commands' reads in a pass are limited to
`COMMAND_READS_PER_PASS` (300), the rest wait for the next pass in the same order. A `queue`, `requeue` or `dequeue` is written down as started (`CmdOwed::started`) and saved before its label request, and nothing is sent when that save fails; one found started after a stop reads the pull request's events (our account, the label, after the comment) and is run again only if they show the request did not go through. A command's result is its reaction
(thumbs-up, or thumbs-down when refused or failed); a comment is written only where a person must read something: a
failure with its reason, the number of a pull request `copy` or `backport` opened, conflicts per branch, the old head
of a squash, "taken out of the queue", a refusal. Results are never merged or dropped; when the budget is short they wait
in order, one result comment at most for a command.
What an action came to is a value, never a text read for its first word (`gh/fail.rs`: `Act::Done`,
`Noted` (looked, nothing to do, say why), `Later(Fail)` (a limit stopped it before it consumed anything: the
command stays owed, no try counted, nothing said until it has lasted `owed::HELD_SAYS_AFTER`, then one comment),
`Failed(Fail)`); a failure carries its kind from where it is made (`Kind::Budget`, `RateLimited`, `Refused(4xx)`,
`Server(5xx)`, `Network`, `Identity`, `Dry`, `Declined`), and a test (`no_code_decides_by_looking_into_the_words_of_a_failure`)
fails on any `starts_with("failed")`-style decision in `merge-queue/src`. An action that needs several writes asks
for the room it needs before the first (`Io::room_for(n)`, `n` cut to what a minute can hold); `copy` and `backport`
keep the tree and the commit they made (`Memory::made`, at most `MADE_KEPT`) and go on from them, the branch and the
pull request when a limit stops them half way, so they finish at any budget. `dequeue` has the same allowance and
write ceiling as every command (its exemption is its place first in the order, not a budget of its own); the commands of one
pull request count in the order of their comments (`Memory::overtaken`: a `queue` or `requeue` that a newer `dequeue`, owed or obeyed, came after is
not obeyed, and nothing older than the last one obeyed, `Memory::obeyed`, is). Answers (comments and reactions) are not
written while the account of the token is unknown (`Kind::Identity`): the login read from `/user` is kept in the
memory file (`login`), `bot_name` stands for it when it was never read, and a reaction or comment is the queue's
own when its author is that account (`actions_io::is_account`: `name` and `name[bot]`), never because of its type.
What one repository's memory holds is bounded (`owed.rs`: `CMDS_MAX` commands owed, `OUTBOX_MAX` answers, `RETRIES_MAX`,
`GIVEN_MAX`, `WAITING_PER_PR` and `WAITING_MAX` commands kept for a merge; what is refused for a full memory is said once a window and not kept; an answer once made is never dropped: a comment that is to be answered is taken up only while fewer than `OUTBOX_MAX` answers wait (a `dequeue`, the stop button, while fewer than `OUTBOX_MAX` + `OUTBOX_STOP_RESERVE`; the comments not taken up wait unhandled and the pull request's cursor stays behind the oldest of them), and a stop's answers are written first), `given` is pruned every pass, and
the reads that handling new comments makes (a permission, a pull request) are limited to `HANDLE_READS_PER_PASS` a
pass, the rest waiting in order. Saves of the memory: the commands of a pass and the marks that their comments are
handled are saved together, once, before the first action of the pass is tried; a command that sent a write is saved
before the next starts; an answer is marked as being sent and saved before its request, and the save after the last
request of a pass holds what the others left (a stop in between leaves an entry marked, which looks first whether it
went through). A pull request's facts come from the pass's shared labelled list and `Shared::fresh` (`gh/labelled.rs`).
Nothing is done twice when an answer is lost or the process stops between an action and the save. Every write of the
outbox is marked as being sent and saved before the request, and removed and saved after it; one found marked after a
stop first looks whether it went through (a reply by its marker among the comments written since, a reaction among the
comment's reactions). A reply's marker (`<!-- ci-pool:reply ... -->`) is made from the comment that asked for it and the
text, not from a counter, so it is the same after a lost memory file. A switch's comment carries
`<!-- ci-pool:action ... -->` with the key of its action (pull request, firing, event, action name, position among the
actions of that name: nothing of the settings' text, so a configuration edit or an upgrade between the firing and the
serving does not make an action look new; the firing's id starts above the clock, so a lost file does not reuse one); the
first try posts without looking, one marked as possibly sent looks only at the comments written since (our own comment is the
one by the token's login; when that cannot be read, the one a bot or GitHub App wrote with the marker, never a person's). Reviewers already
requested are not requested again (`random_count` counts them). A workflow dispatch is marked as sent before the request
and never repeated: when the answer was lost the report says the request "may not have been sent" and how to send it again
(at most once). The command that gives an action is saved after it ran, so a stop right after does not run it again.
`ci-pool queue --write` takes the lock the supervisor holds (`ci-pool.lock` in the state directory) and refuses to start
beside it: one writer per state directory.
What the commands go through, not around (`merge-queue/src/gh/actions_io.rs`, `gate_io.rs`): every request is a typed `wire::Path` (an action names its call with `actions::Route`, `Io::route` turns it into a `Path`) sent by `Reader::write` / the reader's `Wire`, whose real transport is `queue_http::Client`, so the one record of rate limits holds and tells every command (`Io::stand_in` puts a fake behind the same `Wire` in tests, nothing is sent around it); state is written through `Keep` (`commands`, `commands_log`: a dry run's `Look` writes nothing); who the queue is comes from `who.rs`; facts are the one `core::facts::Facts` filled in `gh/facts.rs`; and the loop runs the comment commands from `queue_loop.rs` (`World::commands`, once a pass, under `guard`). Holds and requirements are the queue's own questions: `update`, `rebase` and `squash` write into a pull request's branch, so `Io::push_held` asks `core::pushes_held` / `push_held_now` (through the `core::Stopping` view of the reader) and a pause, a freeze or a closed window answers "not done: <why>" with nothing written; `queue` and `requeue` put the label on and, when `[queue.enter]`, the protections or the rules say the pull request does not meet what the queue asks, say so in the answer (`Io::entry_unmet`, `rules::`), the queue alone decides when it enters; `dequeue` and `refresh` land and push nothing; `backport` and `copy` write only new branches and pull requests, never a pull request's branch or a base, so no hold applies. The replies of the commands are not told through `state.telling` (that budget is for the queue's own tellings about a held pull request): they are one comment or reaction a command, owed in the outbox (bounded by `OUTBOX_MAX`), spent from the commands' own `writes_per_minute`/`writes_per_hour` in two halves, and held with every other write by the one record of limits. Tests: `merge-queue/tests/gates.rs`.
`merge-queue/tests/flows.rs`, `rounds.rs` and `outbox.rs` run these paths against a small GitHub in memory (`tests/fake_github`) with a failure at every request. The memory keeps entries only for open pull requests (snapshots), pull
requests with a command waiting or queued, and at most 1000 handled-comment marks. `ci-pool queue --once` prints the commands of the last day and what each
would do, how many commands wait for a merge (a `backport` asked before it: when the pull request merges they become commands owed, run, retried and answered like the rest), and changes nothing.

The workflow actions (`merge-queue/src/actions.rs`: label, assign, request_reviews, comment, edit,
delete_head_branch, dismiss_reviews, github_actions, queue, dequeue, update, rebase, squash, backport, copy)
turn an action and a pull request's facts into the GitHub calls (`gh/actions_io.rs` sends them). A write that
replaces a ref re-reads the head first and refuses if it moved; `backport` and `copy` never overwrite a branch;
a branch is deleted only after every check passed. A write into a pull request's branch (`update`, `rebase`, `squash`) asks `Io::before_branch_write` (`gh/gate_io.rs`) as the last question before it: the branch is not the base or default branch of the repository under any spelling and is not protected, and the queue holds neither the base the pull request goes into nor its head branch taken as a base (a pause, a freeze, a closed window, read again at that moment); `squash` asks it before it reads the branch tip, so the check does not widen the window for a push. `squash` first writes `refs/ci-pool/squashed/<n>/<old sha>` (a
ref that is no branch) and reads it back: without the old head kept there it refuses and moves nothing. It then reads the
branch tip and refuses when it is not the head the squash was built from. GitHub cannot move a ref only if it is still at a
given commit, so a push in the instant between that last read and the move is overwritten (the backup holds the head the
squash was made from, not that push). The refs are removed after 30 days, five a pass at most; they are found by listing `refs/ci-pool/squashed/` after a
lost memory file and before each squash, so a stop between making a ref and writing it down leaks nothing. `copy` of a fork's pull request is refused unless `copy_fork_pull_requests` is on. There is no condition language and no rule list. The common
"when X, do Y" cases are fixed switches in `[queue]`, all off by default (`merge-queue/src/switches.rs`: events
from the change between two looks, one action each): `enter_add` `enter_remove` `leave_add` `leave_remove`
`land_add` `land_remove` (labels), `delete_head_after_landing`, `comment_on_conflict` and `draft_on_conflict`
(once per head), `review_users` and `review_teams` and `assign_author_on_open` (when a pull request is opened),
`dismiss_stale_reviews` (approvals stay when the commit they were given on changes the same (path, mode, blob) set against its merge base as the head does, whoever pushed it; a tree that cannot be read counts as a different change, so the approval is dismissed),
`dispatch_on_landing`, `backport_label_prefix` (only a label added by someone who may give `backport`). A pull
request missing from a listing is read, never taken for closed. The first look at a repository only notes the
state.
`ci-pool queue status [--repo R] [--branch B] [--json]` is each queue as it stands (batch under
test, who waits and for what, estimated time to merge) and `ci-pool queue show <PR>` one pull
request's history; both read the queue's files only (`merge-queue/src/views.rs`; MCP tools
`queue_status`, `queue_show`). `queue --stats --dogstatsd [--to HOST:PORT]` gives the numbers as
DogStatsD gauges, and `[queue] dogstatsd` has the queue send them every minute
(`merge-queue/src/metrics.rs`). `[queue] notify_url`, `notify_slack_url`, `notify_command` send
each event of the log as it happens, on a thread that never holds the queue
(`merge-queue/src/notify.rs`, `docs/notifications.md`). What is promised about these shapes:
`docs/stability.md`, changes in `CHANGELOG.md`.

Conflicts settled by rule (`[queue] conflict_resolvers`, `merge-queue/src/conflict/`; off while the list
is empty). When GitHub refuses to merge a pull request into the batch (it conflicts with the base
branch or with one ahead of it), the queue merges it itself, file by file, over GitHub's git objects
(no clone): a file only one side changed is taken, a file both changed is merged by the strategy of
its rule (`manual`, `ours`, `theirs`, `union`, `text`, `markdown`, `lockfile`, `manifest`, `python`,
`github-actions`; `auto = true` picks by file name, `paths`, `language` and `package_manager` rules name
files, the last non-`auto` rule wins). All or nothing: one file left means nothing is merged, the pull
request is taken out as before, and the check `ci-pool conflict resolution` plus one comment name each
file, why, and (for `ours`/`theirs`) which side was dropped. An entry both sides changed (a lockfile
package, a workflow job) is a conflict left to the author, never mixed field by field. A file whose
text could take the process down is left to its author too, never parsed: a YAML, JSON or TOML file
nested deeper than 64 levels, a YAML file with an anchor or an alias, a file over 4 MiB (`conflict_max_bytes`
is at most that, `config validate` refuses more), a side of a strategy that cuts a file into entries with
more than 100000 of them, or one with more than 400000 YAML events is refused by a scan of its text before anything builds a tree
(`conflict/guard.rs`). The settling of each file runs on its own plain thread with a stack of its own,
behind `catch_unwind`, and the caller waits for it only as long as the budget (5 s): a thread that
ignores its budget is left to finish alone, the file is left to its author, at most 2 settle threads
exist at a time for one repository and 8 in the process (a place is taken in one step before a thread
starts, so callers at the same moment cannot take more; while a repository's two are taken none of its
files is settled, those of other repositories still are until the 8 are, and the pull request waits for a
later pass, unblamed; `status.json` shows `conflict_settlings_over` and `ci-pool doctor` says so), and
a head whose file ran over is not settled again until the head or the base moves. All the time the
files of one pass may take is `conflict_seconds_per_pass` (20; the rest waits, one pull request is
always started). The mergers (`conflict/strategy/`) are private modules of `strategy`, whose
`merge_file` is the one way in and always goes through the guard: nothing outside it can call a parse
or a merge of the author's text. With
`conflict_push = true` it also merges the base branch into the pull requests that carry the queue's label
and that GitHub says conflict, and pushes the merge commit. The scan lists no
pull requests of its own: it is handed the pass's shared list (`core::Labelled`, `Hub::labelled_all()`,
the same read every queue of the repository uses, every label of each pull request included) and
`Gh::open_set` (`gh/conflict_io/listing.rs`) adds the repository's own facts (default branch, the
merge methods it allows: one `GET /repos/{repo}` that GitHub answers 304 when nothing changed). A list
that could not be read is an error that skips the pass and forgets nothing. `mergeable` is not in the
shared list (GitHub works it out for each pull request, which is what makes a listing dear), so the scan
asks for it itself, in one GraphQL question per 50 pull requests, only for those it is about to work on,
and not again while the head and the base commit stand (`Memory::seen`, kept for this run only); an
answer for another head than the list's is not taken. Before a push to a pull request's branch the pull
request is read again by number (`Reader::fresh`, the same call as `Hub::fresh`: its true state, head,
base and labels) and pushed into only while it is still open, still labelled (and not with the opt-out
label), still on the base and at the head the merge was built on. Every request of the scan goes through
the one limit mechanism (`gh/limit.rs`): an answer that says to wait is recorded there, once, and holds
the requests of every reader of the process, this pass included; the per-pass request budget below
counts only what the scan itself sends. The work follows the labelled pull requests
whose head or base moved, at most `conflict_push_per_pass` per pass, `conflict_push_per_hour` pushes an
hour and `conflict_requests_per_pass` requests to GitHub in a pass (what is left waits for the next
pass, in turn: the one worked on longest ago first, `Memory.last`, so that a base branch that moves every
minute does not give every push to the lowest numbers; one is always started), one pull request's branch
takes at most `conflict_push_per_pr_per_hour` (2) pushes an hour and `conflict_push_per_pr_per_day` (6) a
day (`Memory.pushes`; a pull request that gets there is told once, in a neutral check, and the pass says
`waits`), and never again before the last pushed merge is
tested: the wait ends at the queue's `timeout_secs` for checks that never end, and a branch on which a
push starts no workflow run is remembered as such. A failure that may pass (GitHub did not answer) is
tried again after 1, 2, 4, 8 minutes and then said to need a person. What the passes remember is one
versioned file a queue (`<state_dir>/conflicts/<queue>.json`, written whole and synced before the
rename): a file that cannot be read (damaged, empty, from a newer build) is set aside beside it as
`.unread.<time>` (the newest three are kept), the queue goes on from nothing, and holds its pushes
into pull requests for an hour (batches are still settled; the hold is written in the same step as the
move, so a restart at once holds too), which `ci-pool doctor` and the overview say, since what was
pushed last is not known. A start from nothing (no file, or one that could not be read) also looks, a
few pull requests each pass within the pass's requests (`Memory.sweep`, kept across restarts), at the
head of each labelled pull request for conflict checks of its own left in progress and finishes those
nothing in memory owns; a check opened on a head the queue then pushed over is on no head and is left
for GitHub to stale (the look takes a quarter of the pass's requests at most, so the pass still
pushes). Never into drafts, Dependabot or
Renovate pull requests, forks (a fork's conflict is settled only in the batch's build branch), the base
or default branch under any spelling, the queue's own `merge-queue/` build, test and probe branches, or
a branch a protection rule or ruleset covers (any active ruleset that blocks the push stays as it is,
bypass or not) or that could not be read; the pull request is read again right before the push
(`conflict_skip_label` opts a pull request out; `conflict_update_method = "rebase"` turns it all off).
A push also waits while the queue itself holds the pull request back: the queue is paused, a freeze names
it (a freezing issue stops every pull request), or a merge window that governs it is closed. The pass asks
the same `rules`/`stops_for` the queue asks (`core::pushes_held`, once for the pull requests it would push
into, `core::push_held_now` right before the push, which reads the rules again, `Hub::rules_now`, so a pause
made while the files were settled stops it before any commit or check is made); rules that cannot be read
hold every push and say so. A held pull request is said (`would wait` in a dry run) and remembered as
nothing, so it is looked at again in the pass after the hold lifts. Batches are settled as before.
Every request path is a `gh::wire::Path`, which only `wire` can make (`Path::repo(..).then(..).branch(..)`,
`seg`, `num`, `query`: each name is encoded as it goes in, and a segment that is nothing, `.` or `..` is
written so that it names nothing), and the reader's request functions take
nothing else: a branch or label name written into a path by hand does not compile. Every path shown to
a person goes through `conflict::code`, which also writes out every invisible or format character and
the comment markers. Rules are `[queue]
conflict_resolvers` for every repository, then `[queue.repo_conflict_resolvers]` `"owner/name" = [..]`
(an empty list there ignores the shared ones). Nothing a model writes: the rules decide everything.
`ci-pool queue --stats` shows what it did (files by what the rules do with them, with the rule that
would settle a file left; attempts by where the resolution landed). What the passes remember (what was
tried, pushed, waited for, failed and how often, and the checks they left in progress) is
`<state_dir>/queue/conflicts/<queue>.json`, written when a merge is pushed and when a check is opened, so a
restart pushes into nobody twice and finishes a check the last run left open; it is kept for as long as
a pull request carries the label and dropped when a complete read of the labelled set says it left.
The update of the branch (`PATCH refs`) is asked of the queue's rules once more right before it is sent
(`Gh::push`): a pause made after the last look holds it, the merge commit made stays on no branch, and
the pass says `waits`. Its answer is told apart: 5xx, 429 and a 403 that carries a rate-limit header are
GitHub not answering now (the same bounded retry as the creation of the tree and the commit); only a 403
without one, 404, 409 and 422 are answers about the branch. A path that is a file on one side and a
folder on the other is left to the author (`LeftCode::Layout`, nothing is pushed): GitHub's
documentation of `POST /git/trees` says only that an entry overwrites one of the same path, so what it
does with a file where a folder is (drop one, or answer 422) is not promised. The merge commit keeps its
first line and adds fixed trailers: `Conflicts-Settled-By: ci-pool merge queue` and one
`Rule: <rule> <path>` per settled file (20 at most, then `Rule: ... and N more`; a control character in
a path is written escaped). It has no author or committer of its own: GitHub gives it the identity of
the token the queue acts as, and the queue invents none. Who writes the queue's comments is not read
from `GET /user` alone, which an App installation's token cannot ask (403): the account comes from
`GET /user` when it answers (one request for each run of the process, never the two of `actor`), else
from the answer to the first comment the queue wrote (`user.login`, `user.id`, kept in the conflict
memory and in the memory of what is shown, `who.rs`), and while neither is known a comment that
carries the mark is the queue's when its author is a `Bot` or the author of the queue's own status on
that head; the others are tried with an edit (at most 3: a 403 says it is not ours) before a second
comment is written, so a lost id never makes a second comment. After the token's account changes, the
comment it can no longer edit is left as it is and one new comment is written, once, and remembered.

Stopping the queue (`merge-queue/src/core/{rules,freeze}.rs`, `schedule.rs`, `holds.rs`):
- `ci-pool queue pause --reason R [--repo o/r [--base B]] [--force]` / `queue resume`: nothing is
  tested or landed, the batch under test is cancelled and keeps its place, new pull requests keep
  joining. A repository or branch the queue does not serve is refused with the list of what it
  serves (`--force` sets it anyway). Repositories are compared without regard to case.
- A freeze holds back landing only; testing goes on and a green batch lands when it lifts, with no
  second test. Freezes are `[[queue.freeze]]` in the config or `ci-pool queue freeze
  create|update|delete|list`; the old `merge-freeze` issue is one more freeze. A freeze has `reason`,
  `starts`, `ends`, `timezone`, `repos` and the typed fields below for the pull requests it holds
  back, and `except` (the same fields, for those it lets through). On the command line they are
  `--base --label --without-label --author --without-author` and `--except-*` of each. A freeze with
  no `ends` is a WARN in `doctor`, like a pause. A command freeze that has ended is removed from
  `holds.json` by the queue and kept in the event log; `queue holds` shows it as `ended`, never as
  waiting.
- `[[queue.schedule]]` limits when a kind of pull request may land. There is no condition language
  (decision seven): every rule is fixed typed settings, and all the ones given must hold. Who it
  governs: `repos`, `base` (globs `*` and `?`, case matters), `labels` / `without_labels`,
  `authors` / `without_authors` (case does not matter; a list means any of them, `without_*` none of
  them). When it is open: `days` (`"Mon-Fri"`, a list, a range may wrap: `"Fri-Mon"`), `hours`
  (`"09:00-17:00"`, may cross midnight and then belongs to the day it starts on), `timezone`, and for
  one-off spans `starts` / `ends`. Every end is exclusive, in both forms: `hours = "09:00-17:00"`
  holds through 16:59:59 and not at 17:00:00, and a freeze's or span's `ends` is the first moment
  after it. Outside the window the pull request is tested and waits. `config validate` refuses a
  window that can never open, an entry with no window at all, an impossible date, an end not after
  its start, and a key that does not exist (it names the keys that do). The next opening of a rule is
  found by arithmetic once per pass, not by scanning minutes.
- `ci-pool queue holds [--json]` (MCP `queue_holds`) shows what is in force. Pauses and command
  freezes are in `holds.json` in the queue's state directory, written only by commands, through a
  uniquely named temporary file that is synced and renamed, under an operating-system lock on
  `holds.json.lock` (`File::lock`; the file is never deleted and holds nothing, the system lets go of
  the lock when the process that holds it ends, however it ends, so there is no age after which a
  lock counts as left behind and no takeover to race on; a command that finds it held waits a few
  seconds) so that two commands cannot lose each other's change. Every save also keeps the last good
  book as `holds.json.prev`. An empty or unreadable `holds.json` is an error, not "no holds": the
  queue uses `.prev`, keeps the damaged file as `holds.json.unread` for a day, and says so in its log,
  `doctor`, the overview and on each queued pull request. When neither can be read the queue holds
  (nothing lands) and says so on every pull request; `ci-pool queue holds --reset` clears it. A
  reset of a file that can be read asks for `--reason`; who ran it and why go to the event log
  (`holds.events.jsonl`, kind `holds_reset`) and to the history of the new file. A pass that cannot
  read what pauses and freezes the queue starts nothing and lands nothing, tells each pull request so,
  and counts the passes (`rules_unread` in the state; the overview says it from the third pass on).
  A pause, a freeze and a closing window are immediate: right before a batch is built, before the test
  branch is pushed and before the base branch is moved (a tested batch and one landed without a test
  alike), the queue reads the local rules once more (`Hub::rules_now`: the holds file and the config,
  no request) and judges them with the time of that moment. A pause made, a freeze made by command or
  a window that closed since the step began stops that move, not the next one; only a pause stops
  a test from starting (testing goes on under a freeze). Rules that cannot be read at that moment hold
  the move. A freezing issue on the repository is a request and is read once per step, not again.
  `queue pause`, `resume` and `holds --reset` need only the queue's state directory. With a config
  that cannot be used they do not guess it: they use the directory the file names (read line by line
  when the file does not parse) only when the queue's `last-good.json` in it, which the queue loop
  writes when it starts or takes a config, names this same config file (absolute path) and the same
  accounts; they say so on stderr. Otherwise they refuse and say why, and `--state-dir DIR` (the
  pool's `state_dir`; the queue's files are in `queue` under it) names the directory by hand and reads
  no config at all.
  Time zones are the IANA database that `jiff` carries in the binary (any name, any case; `ci-pool
  queue zones` lists them) or a fixed offset; a rule that changes in the world comes with `cargo
  update -p jiff-tzdb` and a new build. A wall-clock time the clock skips (02:30 on the day 02:00
  jumps to 03:00) is read with the offset from before the jump (03:30), one it shows twice is the
  first.
- A reloaded config reaches the queue at its next pass, every `[queue]` key and the owners, not
  freezes alone (`merge_queue::Live`, handed over by `Pool::hand_queue_config`); one the queue's own
  check refuses is not taken and the queue goes on with the old one. `status.json` (`queue_config`),
  `queue holds` and `doctor` report what the queue runs with, and `doctor` warns when the running
  config differs from the file.
- What a pass costs, with N pull requests queued: the rules are evaluated in O(N) pure time (each
  rule's next opening once, a pull request's result keyed on the fields its rules have), a held
  batch looks at no more than 20 of the pull requests behind it per step (the rest wait for a pass
  when their head changed), and what a pause, a freeze or a restored file changes on every queued
  pull request is written for `[queue] status_writes_per_pass` (5) of them per pass (one budget for
  the whole pass, including absent labels, landing warnings and protection reports, with one slot per distinct pull request), the rest on the passes after, so thousands of queued pull
  requests do not meet GitHub's limit on writes. The pause is said at once where it costs one write:
  a check run `ci-pool merge queue` on the base branch's head (with an App token, as the others),
  edited when the words change and said again when the queue runs. For requests first wanted together, the queue tells the front of
  the queue first. With no other writes or refusals, a fixed queue learns of a pause in about N / 5 passes
  (200 for 1000 queued, 2000 for 10000 at the default and 20 s a pass: an hour for the last of 1000),
  and a pull request that left while the queue was stopped is forgotten without a word. What
  `batch::pick` asks GitHub about its checks in one pass is bounded the same way: the first 10 of the
  list and 20 more from where the last pass stopped (wrapping round), twice over when a freeze holds
  some back, so at most 60 questions a pass (40 measured with 1000 and with 5000 queued, 10 of them
  frozen and none green; 1990 and 9990 before), and a green pull request far back is found when the
  rotation reaches it, 20 pull requests a pass. The scopes ride on the same bound: they are asked of
  the pull requests a pass looks at (at most 30 for each window, and what the pass knew already costs
  nothing) and `scopes::next_pick` chooses the batch from those candidates in queue order, so the
  bounded pass says which are looked at and the scopes say which of those share a batch. One the
  scopes leave out (it waits for its upload, a barrier is ahead of it) loses no place, costs no
  question about its checks and is recorded nowhere: it is not in `passed_over`, which is for pull
  requests found unfit, and a held batch does not give way to one that cannot start a batch
  (`batch::unit_of`, the one question for `pick` and `freeze::can_go_first`: it asks for the members
  of a stack below a pull request too, and one that stands on a member a freeze or a window holds
  back does not count as able to go first).
- `core::step` is two layers (`merge-queue/src/core/mod.rs`). `step_inside` decides, and it begins with
  what stops the queue: a pause, or rules that cannot be read, ends it there, so nothing is built,
  tested or landed. What stands between that and the work is settling, which a pause does not hold
  either: what earlier steps owe a stack (`stack::finish`: a base to point, a stack to take out, a
  pull request that waited too long) is paid, and the time pull requests entered, the stacks seen
  and what waits for what are kept, so that a pause ends with the queue in the order it left it.
  Under a freeze or a closed window priority and stacks work as usual among the pull requests
  nothing stops: a pull request they hold back does not stop another's test (`order::interrupt`),
  and a stack goes in with its members below it only when none of them is held back for the
  rest. The wrapper around it is the settling of what already happened and a pause does
  not hold it: the hub is handed what it still owed a batch that ended before a restart (`Hub::owe`),
  hears of the batch that ended in this step, one a pause called off included (`Hub::ended`), and what
  is still owed is kept in the state (`State::owed`, with `trail` for the batch metadata and
  `rules_unread`, `look_after`, `held_look_after`, `yielded`, `passed_over` for the rest: every field
  has a serde default, so a state file written before either set loads). Starting a batch looks twice
  at what stops the queue, in this order: the pause, `fresh_split`, `base_sha` and `build`, the pause
  again, then `publish` and `start_test` with nothing between them, so nothing is published for a test
  that does not start. When the push fails after the publish the batch is reported as ended at once,
  which takes the note back (a removal GitHub does not answer is owed and kept in the state; the next
  step settles it before it publishes again).
- Lists that GitHub pages (the check runs, statuses and workflow runs of a commit, the comments of a pull request)
  are followed to their end, 100 entries a page. Past `PAGE_LIMIT` pages (10 000 entries,
  `merge-queue/src/gh/runs.rs`) the read is an error that names the commit or the pull request and says
  what to do about it. The same ceiling applies to matching refs before branch cleanup. A labelled
  listing or owner search has at most `GRAPHQL_PAGES` requests (1000 across all search windows).
  `gh/paging.rs` stops a read on a repeated page or an empty page that promises more.

## Scopes and batch metadata

`[queue.scopes]` (settings in `merge-queue/settings/src/lib.rs`, rules and decisions in the pure `merge-queue/src/scopes.rs`, GitHub side in `merge-queue/src/gh/scoped.rs`, how to use it in `docs/scopes.md`). Nothing declared: nothing changes. A pull request carries the scopes its changed files match (`files`, `barrier_files`, uploads by `manual`); `core/batch.rs` fills a batch through `scopes::next_pick`, from the pull requests the bounded pass looks at; with `notes_ref` set each batch's test commit gets a git note (pull requests, scopes, `checking_base_sha`, earlier failed batches) that a job reads with `git notes` or `ci-pool queue-info`. `queue --once` prints each waiting pull request's scopes. A method added to `Hub` with a default must also be passed on in `Scoped`.

## The config file

- `ci-pool config validate [FILE...]`: every problem with its key, line and fix (a misspelled key
  names the nearest known one); exit 0 only when valid. `doctor` and the supervisor use the same
  validator (`src/confcheck.rs`). `.pre-commit-hooks.yaml` runs it before a commit.
- `ci-pool config schema`: the JSON Schema, derived from `Config`; `deploy/ci-pool.schema.json`
  is that output (a test fails until it is regenerated). A key added to `Config` also goes into
  `deploy/defaults.toml`, or a test fails.
- `ci-pool config simulate owner/name#N`: what the pool would do for that pull request, and
  whether the base branch's required status checks are ones a push reports. Read-only.
- CI makes a CycloneDX SBOM of `Cargo.lock` (job `sbom`).

## Test results

The slot reads JUnit files in the checkout and emits one `CIPOOL_TESTS` line. The supervisor
keeps an opaque batch until `Ledger::settle_run` establishes ownership. It drops a fork's batch
without decoding it. For a job flagged outside at handoff the slot supplies anonymous totals for
the check. Forks contribute no history, names or time to the rerun budget. Each test on a
tracked branch (default branch plus `[tests] branches`) is judged healthy, flaky, broken or dormant (`src/testhealth.rs`). A test is
kept per repository, branch, workflow file, job and name (`src/flaky/workflow.rs`; a record made
before the workflow was known is moved, history kept, to the first workflow that reports its test (at most 2000 per pass), and answers for no workflow until then). A test the job only skipped
is still in the suite: it is not dormant, and not healed either (`Batch.skipped`). Which tests a
repository's tracked branches ever ran (so that a red one is not "new") is a table of its own for
each repository, 16 bytes a test and job and branch, in a file `seen-<repository>.bin` of the state
directory (`src/flaky/seen.rs`, `[tests] seen_per_repo`, 50000 by default). The supervisor writes
changed tables every minute and before each ledger save. A table write failure stops that save.
Job and block metadata have a separate byte limit. A test is new only against a job (workflow and
job name) that is complete: a tracked run of it was noted since the table last became
trustworthy. Everything else is unknown, with no call-out and no rerun for newness: a repository
with no table (including one renamed), a job no tracked run was noted for, a table that lost what
it knew (a file that did not read, which is set aside as `seen-<repository>.bin.bad` and named by
`doctor` until a week of tracked runs has been noted again and the recovered table written, entries
that expired; a full table that has room again) and a test above the cap's cut (it keeps the tests with
the lower hashes). `ci-pool tests` and `doctor` report a full history. `Ledger::fit` trims
`tests.json` to 6 MiB, dropping older records from the largest category. `doctor` reports the loss.

- The supervisor loads `tests.json` once and keeps it (`src/flaky/kept.rs`): job ends, settled
  runs and rerun budgets change that copy. Normal saves are two seconds apart. A rerun request
  forces an immediate save of its identity and budget reservation. The supervisor writes the file
  compact, atomically, with the write before it kept as `tests.json.prev` (itself written through
  a temp file and a rename), and once more on every way out of the program: `stop` and `drain`, the
  end of the loop, and a panic (`log::at_panic`; a kill of the process cannot be caught, the last
  2 s of changes are what it may lose). A file that was read and does not parse at start is set
  aside as `tests.json.bad.<time>` (the newest three are kept) and the history is read from `.prev`
  instead. A file that cannot be read at all (another program holds it open) is tried a few times
  and then the pool starts anyway, keeping the history in memory only and writing nothing over the
  file (nothing newer is replaced by older); it reads the file again every 5 minutes and, once it
  reads, merges what it gathered into it (`Ledger::absorb`) and goes on writing. While it runs
  without the file `doctor` has a FAIL line with the cause and the fix, the overview a line, and
  `status.json` `tests_history_unread`. A thread that panicked while it held the ledger leaves
  it possibly half changed: it is never written from (the panic hook skips a poisoned lock) and
  the next use puts it back to what the file has. Every other state file the start reads
  (`peaks.json`, `times.json`, `day.json`, `quarantine.json`, `served.json`, `carry.txt`,
  `found.json`) gives its default when it cannot be read or does not parse, said in the log and by
  `doctor` (`src/supervisor/statefiles.rs`): none stops the start. Results
  waiting for GitHub to name their run's branch are bounded by bytes (`[tests] pending_bytes`):
  past it pull requests' results go first, then the oldest others; `doctor` says what was dropped
  and when the file was recovered (`src/flaky/pending.rs`, `src/flaky/keep.rs`).
- `ci-pool tests` lists flaky and broken tests (`--state`, `--repo`, `--branch`, `--job`,
  `--workflow`, `--impact low|medium|high` (under 1%, 1% to below 10%, at least 10%), `--quarantined`,
  `--active` (not quarantined or skipped), `--json`); `ci-pool tests show <test>` is one test's history with counts;
  `ci-pool tests settings` prints what is in force. MCP tool `tests` is the same, read-only.
- `ci-pool tests quarantine add|rm|list|log|prune` (`src/quarantine.rs`, `quarantine.json` in the
  state directory, plus `[tests] quarantine`). `Store::transaction` serializes changes by the CLI
  and supervisor. The file holds up to 2000 entries and 500 releases within 4 MiB. The oldest go
  first and `doctor` reports the loss. A manual release applies to one run and attempt.
  The merge queue waits for active jobs, pending reruns and the 30 seconds after a rerun is
  accepted. A green quarantine check alone leaves a settled run out of the held set. A run with
  only quarantined failures gets an `excuse` event and stays finished unless `rerun_quarantined`
  is on. A check cannot change a job's exit code or unblock dependencies on that job.
- A test new in a pull request that passed and failed on one commit is called out in the comment;
  `[tests] prevent_off = ["owner/name"]` turns that off for a repository (`doctor` says when an
  entry is not `owner/name`); `[tests] off` implies it.
- Reruns for tests (`src/flaky/rerun.rs`, `[tests]`): a failed job is run again as a whole,
  `rerun_attempts` times (default 1, 1 to 20, the budget stops it sooner), when every red test is
  known flaky or, on the default branch and the merge queue's test branch, not broken (also a
  healthy test failing for the first time), or, on a pull request, new (no tracked branch ran it
  before) or in a file the change touches (JUnit `file`, else the class read as a path, at least two
  parts; `MAX_CHANGED` files asked of GitHub). A run whose only red tests are quarantined is NOT run
  again unless `rerun_quarantined`. Red then green on one commit is the existing `mixed` evidence.
  Where it applies: `rerun_default_branch`, `rerun_queue_branch`, `rerun_pull_requests`; never for
  `no_rerun_jobs` / `no_rerun_tests` (`owner/name::x` or `*::x`) or repositories in `off`. The
  budget is `rerun_budget_mins` and/or `rerun_budget_percent` of the repository's typical day of
  job time (`src/flaky/jobtime.rs`). `plan_round` reserves seconds in arrival order for both
  successful and failed jobs. Zero for both limits disables retries (`config validate` rejects
  that combination with retries enabled). What
  tracked branches know of each test lives in its own bounded table (`src/flaky/seen.rs`), apart from
  the per-commit records pull requests also fill. The slot tells a new attempt's log what it was run
  again for (`door::wait_note`; Linux jobs only).
- `[tests] rerun_new` requests 0 to 5 extra attempts of each successful job that reports a new
  test or a test in a changed file on a green pull request run (default 0). The pool needs a
  complete tracked history for the job and skips forks. The same rerun switches, exclusions and
  daily budget apply. The pool matches the GitHub job name and runner on the current attempt,
  then requests a rerun of that job by id. `tests.json` keeps the series with the head commit,
  workflow and job. A later attempt can continue that series only in the same run. The comment
  names a job that failed on a rerun of the same commit and reports an exhausted budget.
- A failed run qualifies for test retries or a successful `ci-pool tests` check only after the
  pool matches every failed job of this attempt by runner and job name, accounts for every failure
  in complete reports, and identifies a test failure as the sole cause. `supervisor/green.rs`
  currently recognizes a direct `pytest` or `python -m pytest` invocation with a matching failure
  count and exit code 1. Missing logs, other commands, crashes and incomplete reports leave the
  check red. A retry may cover a new test. A green verdict requires every failure to be quarantined
  or known flaky. The merge queue does not use that verdict.
- State changes (flaky, broken, dormant, healthy, automatic quarantine on or off), runs an excuse let
  through and changes of `[tests]` go to `test-events.log` (`src/flaky/events.rs`, 2 MiB and 90 days).
  `ci-pool tests log` and `tests trend [--days N]` read it (MCP `tests` with `view`); `[tests]
  notify_url` gets each change as a JSON POST through a bounded queue (`test-notify-queue.log`, 1000
  changes at most; three requests of 2 s a pass, 60 s back-off after a failure; `doctor` says when it
  fails); the health issue lists the newest.
- `[tests] result_paths` names report files or folders the guess does not find; a job that left
  JUnit-looking XML nowhere read gets one line on the slot's stderr and a `doctor` warning. A job
  with more than 500 red, 4000 green or 2000 skipped tests is cut to those bounds and `doctor` says so.
- Impact is the red share of executions of this test on the tracked branch, workflow and job.
  The known-test table halves both counters, rounding up, above 200 observations. Evicting commit
  records leaves those counters intact. Fewer than 20 observations give `unknown`.
- A repository narrows what the pool does for its results in `.ci-pool/tests.toml`
  (`src/flaky/repofile.rs`: `no_rerun_jobs`, `no_rerun_tests`, `job` for the history's job name,
  `result_paths` for this repository; 16 KiB, 32 entries). The job's name in the history is, first
  found: the `ci-pool.job` property of a JUnit report, the first line of `.ci-pool/test-job`, `job`
  of that file; `{matrix}` in it is filled from the bracket part of the job's display name
  (`test (linux, 3.12)` gives `linux, 3.12`), so each leg of a matrix keeps its own history and a
  renamed job keeps it. Only tracked runs can pin a history name. For a pull request the
  supervisor reads the file at the base commit, sends its result paths to the slot and applies
  its exclusions to GitHub's job name. Repository exclusions accept exact names and `*` patterns.
  The run response supplies the commit, branch, event and workflow. The pool uses the GitHub job
  name for quarantine scopes and budgets, and looks up tracked aliases only for history.
- The supervisor's calls for test results (`ask_changed`, `write_tests_check`, `record_changes`,
  `record_excuse`, `send_rerun_note`, the budget in `plan_round`) are tested through the real round
  against a local listener standing for GitHub (`src/supervisor/wiring.rs`, `Gh::with_base`): add a
  test there with every new call. The pool updates its check by ID. After cache loss it looks up
  the run's `external_id` on the commit. A 403 or 404 during an update permits one replacement.
  Without an App token the pool posts a commit status. The check summary and
  the pull request comment say the attempt and the day's budget, and name the tests that were red on an
  attempt the pool ran again and passed after it, with the attempt (`flaky/retried.rs`, in memory,
  bounded). The pool caches changed files per pull request head. Each round allows 100 reads.
  Failed reads move behind waiting runs. The wait counts at most once a minute for 15 rounds,
  with a 30-minute wall-clock limit.
  The pool identifies runs from scale-set messages or the job assigned to the polled runner.
  It tracks the check separately from delivery of the PR comment. Failed runs without results
  get `failure`. Only a successful run without results can get `neutral`.
  What fails quietly is counted per repository and kind in the ledger (`Ledger::fault`: the times of
  the last 20, so `doctor` says how many fell in the last day; a kind not seen for a week is
  forgotten) and `doctor` says it: a check run or commit status refused, an event log that cannot be
  written, notes for new attempts past their table (`notes-cap`), and the rest of `Ledger::fault`'s callers.
- `ci-pool doctor` checks the silent failures: result files refused, `tests.json` unreadable, over
  its cap or not writable, quarantine entries that do not read.

## Something is slow or broken

- `ci-pool doctor`: the whole chain, each failure with its fix. What needs a person now (`attention.json`, below) is printed first,
  each entry as a FAIL with what to do.
- `ci-pool report`: where CI time goes per repository and step, with fixes. `--post` refreshes
  the one health issue in `health_repo`; the supervisor does this itself whenever the pool goes
  quiet after jobs ran, so there is no schedule to maintain.
- A failure no rule knows can get one sentence from a model (`[explain]` in the config: an
  OpenAI-compatible `url`, a `model`, and the `repos` it is on for; off until a repository is
  listed). The rules still decide what the pool does. `ci-pool explain <log file>` prints
  exactly what would be sent for a log; `--send` sends it. `ci-pool explain eval/explain --send`
  asks the model about every case there and scores the answers against the case file (`--model
  NAME` tries another model; `--times N` asks N times, since a model does not answer the same
  way twice). `next = false` in `[explain]` asks a model for the sentence and who only.
- `ci-pool` (no arguments): what needs a person comes first (`needs a person: ... | <fix>`), then whether it runs, what it runs
  and which command to type. `ci-pool status` is the same as raw JSON.
- `ci-pool enter owner/name`: a shell where that repository's last job ran (same user,
  environment, caches and memory limit; the slot is held meanwhile). `--cmd '...'` runs one
  command instead; `--fork` enters the slot of a fork's pull request.

## Read it as an agent (MCP)

`ci-pool mcp` is a Model Context Protocol server on standard input and output (one JSON-RPC
message per line), so an agent reads structured data instead of the text made for people.
Register it as a stdio server with command `ci-pool mcp` (the full path of `ci-pool.exe`, no
arguments). It is read-only: tools `status`, `discover`, `doctor`, `report` (`runs` optional),
`queue_plan`, `queue_stats`, `queue_holds`, `clean_list` and `setup_plan` return what `ci-pool status|discover|doctor|report|queue --once|queue --stats|queue holds --json|clean|setup --plan`
compute, as JSON, and none can post, write, merge or delete. A tool that fails answers with
`isError: true`. It is hand-written (`src/mcp.rs`, no async runtime); the protocol part is a pure
function with its own tests.

## What it keeps in order by itself

- A fault in one part of the supervisor stays in that part (`src/supervisor/contain.rs`). The concerns are reruns, reclaim,
  listen, caps, token, cancel (replaced runs), launch, limits (jobs over their memory limit), ends (a job's exit and its need
  for memory), leftovers (units of an earlier supervisor), guest, reload, housekeeping, status and attention; each piece of work
  runs under `Pool::guard` and one that panics does not stop the others (`schedule` goes on to launch when the token or the
  cancelling failed). A panic is logged (`contain:` with the payload and `file:line`), counted, and that part is left alone for
  1, 2, 4 ... 30 minutes while the loop and the running jobs go on. An event is never skipped (it is not asked for again) but a
  panic in it is counted the same. A panic that is caught does not run the panic hook's log line and ledger flush (`contained_now`).
  What a part failing means is settled once per pass of the loop (`Pool::settle_pass`) by one rule for every part (`settles`): a
  streak counts the passes in a row in which the part failed, and it is cleared only by a pass in which the part ran at least one
  guarded piece, left none out for its cooldown and had no panic in any piece; a pass that only handled the events that arrived,
  or one in which a piece of the part panicked and another did not, clears nothing. What arrives as an event (the end of a job,
  a scale set's news) is never a piece of a pass: its panic is counted for what it is about, never for the part, so the part of
  the job-end events (`ends`) has no streak of its own and a person is told of it from the items (below).
  One bad item does not stop a whole part (`src/supervisor/aside.rs`, the same shape as `act_each`): a panic while one queued job
  is planned or launched, one event is handled or one job is held to its limits sets that item aside (counted, named once in the
  log as `contain: the <part> part set <item> aside`, tried again after its own growing wait, `items_aside` in `status.json`)
  and the rest go on; the part-wide wait is only for a panic tied to no item. A queued job is named by what it is (repository,
  workflow file and job name, the key the pool sizes it by: `job_item`), not by its place in a scale set (`idx * 1000 + i` is a
  position another job takes): the bad jobs of one plan are found by halving it, however many there are (a matrix of nine bad jobs
  sets aside the nine); only a panic that no job panics alone, or that took more than `MAX_PLAN_PROBES` plans to find, is the
  part's. An item that goes out of the table of 64 keeps its streak and the end of its wait in a table of 512. One item failing
  three times in a row, three items of one part at once, or three panics of items of one part in the last day
  (`faults_day` in `status.json`, whatever the items and however far apart) is an attention entry (`part:<part>`). The same fault is said in the log at the first time, the third and then every
  hundredth, with its count. `status.json` (`parts`), the overview and `doctor` say "the <part> part failed N times, last:
  <message>"; a part that failed three times in a row is an attention entry. A panic while one rerun is acted on keeps that
  run for a few rounds and loses none of the others. When the status part itself is down, a short status (`"short": true`) is
  written, so the pool is not read as gone. A thread that watches a job (`watch.rs`) runs under the same containment: when it
  panics it ends the child, sends the job's end marked "the watcher failed" (the slot is freed, the job counted as ended with
  no known cause, nobody's strike) and the fault is counted under `ends`.
- What needs a person is a file, `attention.json` in the state directory (`src/attention.rs`, derived each pass in
  `src/supervisor/attend.rs` from the status: key, since, message, fix). It is written atomically, kept while the cause lasts
  and emptied when it clears. Entries: a token GitHub refuses, a config file or a look of the accounts that keeps failing to
  load (with the validator's message and line), a part that keeps failing, GitHub holding requests back for 30 minutes, the
  distro link down for 5, another install serving the distro (said as that, with no `ci-pool setup` as the fix: the program
  that serves it is found by its pid and the time it started, so a pid that was given to another program is no rival), the
  distro closed to jobs for more than 2 hours 10 minutes (the time compacting is given, and what follows it). `ci-pool`, `ci-pool doctor` and the MCP
  `status` tool print it first, also when the config file does not load: the supervisor writes `ci-pool-run.json` (beside the
  program, so it needs no config: the config file it runs, its state directory, its process id and start; atomically, at start,
  only by the one that holds the lock) and a reader whose config fails finds the state directory there, prints attention and
  says "the config file does not load: the pool runs with the last one that did" with the validator's message. The record is
  used only when it names the same config file; for another one the reader says what it could not match and how to name it
  (`--config FILE`). `[host] on_attention` (a command line run through `cmd /C`, 30 seconds at most, none by default) is run
  for each entry that appears or clears, with `CI_POOL_ATTENTION` (`appeared`/`cleared`), `_KEY`, `_MESSAGE`, `_FIX`, `_SINCE`
  in its environment (what `cmd` or a shell reads as syntax, `& | < > ^ % ! " ' \` $ ( )`, NUL and line ends, is replaced, and
  the script has to quote the values). It starts with an empty environment and gets only the `CI_POOL_ATTENTION_*` ones,
  `PATH`, `SystemRoot`, `TEMP`, `TMP`, `USERPROFILE`, `COMSPEC`, `PATHEXT` and the names a person lists in `[host]
  attention_env`: an allow-list, not a list of credential names to leave out (`attention::hook_inherits`). On the limit the command
  and everything it started are ended. At most 6 calls are made in a minute: what comes beyond is one call with
  `CI_POOL_ATTENTION=more` ("and N more changes"), the calls wait in a queue of 16 for one worker (a full queue counts into the
  "more"), a panic in making a call ready or running it loses that call and not the worker, and a worker that is gone is
  started again (`src/supervisor/hook.rs`); what the pacer held back is told in the next pass that may call, whether or not a
  change happened in it. Nothing is told before `attention.json` holds the change: when the file cannot be
  written the same changes come out of the next pass. The health issue goes through GitHub, so it is silent when GitHub is the
  trouble; this file is not.
- A supervisor that cannot start says so where it is read: `ci-pool-fatal.log` (beside the program) is bounded (32 KiB; one
  message in a row is one line with a count and the time it was last seen, rewritten atomically) and its last entry is the
  first thing `ci-pool` and `ci-pool doctor` print ("the supervisor does not start: ... since ..., N tries"). A panic while the supervisor starts up
  (`Pool::start_or_say`) is written there too, before it ends with exit code 5. Another
  supervisor already holding the lock is not a failure: the new one says so and exits 0 without touching the log files (the
  scheduled task starts one every 5 minutes); `ci-pool once` without `--spawn` takes no lock, so it opens no log file and
  sweeps no temp files (it says what it has to say on stderr only). `ci-pool.log` is cut by size while the supervisor runs: at 8 MiB it moves to
  `ci-pool.log.1` (two older ones kept, `.2` and `.3`; the size is checked on every write); `doctor` checks it is within its cap.
- The GitHub token is read once at start, and again when GitHub answers 401 (`src/token.rs`): from `GH_TOKEN` or
  `gh auth token` (10 seconds at most, the process tree ended after that, and never while a lock the main loop needs is held),
  at most once a minute, then used by every call and handed to the scale set clients. While the answer stays
  401 the status says so (`token_rejected`), `doctor` fails with `gh auth login` and `attention.json` has an entry. A token
  set in the service's own `GH_TOKEN` is read again from the same variable, so changing it needs the service restarted. The token
  is never logged. The merge queue thread keeps the token it was started with (it is a crate of its own).
- A config file that does not load (or a look of the accounts that fails) keeps the previous config in force and is read
  again every minute even if its time did not change, so a file another program held for a moment is not left unread. Three
  failures in a row are an attention entry with the validator's message, key and line.
- A run whose lookup keeps failing (GitHub cannot be asked about it) is not watched for ever: after 20 rounds in a row over 6
  hours (or a day with any), the pool logs it, says once on the run's pull request if a note was owed ("stopped watching this
  run"), and drops it. Rounds that wait for a rate limit do not count.
- The scheduled task starts the supervisor with the machine and again every 5 minutes while it is not running
  (`MultipleInstancesPolicy IgnoreNew`: never a second one), besides restarting it on failure. `setup` writes the task again in
  place; `doctor` fails when the repeating trigger is missing or a policy would end a running supervisor.
- A supervisor that ends ends its running jobs: each slot reads the end of its input from the supervisor as "stop" (and a
  Windows job object holds `KILL_ON_JOB_CLOSE`), so a restarted supervisor cannot adopt them. That is why a panic is contained
  instead of left to restart it. At start the job units of the distro are listed on a
  worker, with their age and the memory they hold (`wsl::job_units`, `src/supervisor/earlier.rs`; the main loop goes on and
  writes `status.json` meanwhile, which lists what runs in `running`, and spawns wait for the first look): only a name of the form
  `cp-<digits>.service` is ever a unit of the pool (not `cp-enter-5.service`, nothing with a pattern or a flag in it); a listing
  without its `---` line is "could not read", never "no runner", and a first look that fails is tried again after 30 s, 1, 2, 4
  and 8 minutes (six tries in all), then every 30 minutes for ever, and until one comes whole `status.json` (`leftover_look`),
  `doctor` and the overview say that what an earlier supervisor left is not counted (only jobs in the distro wait for the first
  look; jobs on Windows do not, but while the guest is not synced, which is the case after any stop of the distro until it is
  synced again, every job waits, Windows jobs too: `sched.rs`, `hold`); a unit a runner lives in is never stopped by its age, it is left alone, counted
  (`status.json` `earlier_units`, `doctor`: "N job units from an earlier supervisor are still ending") and its memory counts
  against the budget (and a place of `max_jobs`) until it is gone; a unit with no runner process, of the pool's own name, at least
  2 minutes old (a slot whose runner has not appeared yet is left alone and looked at again) is stopped, on a worker; a look that
  comes late leaves out units started since this supervisor did. One supervisor serves a distro: it takes a file in the distro
  (`/run/ci-pool/<distro>.owner`, holding its state folder, process id and start) before it reads or writes anything in it, a
  second one finds the file, says who holds it and serves no job of the distro (it takes it over when that program is gone), and
  the first gives it up at its end (`wsl::claim_distro`). Compacting the distro's image (`diskpart`, up to half an hour) runs on
  a worker too, and nothing starts the distro meanwhile. A runner GitHub still calls
  busy is not removed (it refuses). `carry.txt` keeps unfinished runs. Before requesting a rerun,
  the supervisor saves the run, source attempt, target and reserved seconds in `tests.json`.
  It admits at most 4096 claims in a day. A restart honors the saved request even when the carry
  file predates it. A crash between saving and sending can forgo a retry. The three-minute wait
  for a new attempt never authorizes another POST. Windows slots end by their job object.
- Every list read from GitHub (repositories of an owner, runs, jobs, runners, comments, issues) is
  read to its end with the `Link` header or the GraphQL cursor (`src/paging.rs`), however many
  there are. Where a hard bound is needed (2000 pages; GitHub's 1000-run cap on a filtered run
  list) or a page ends the list wrongly (a next link that points back, or to a host that is not
  GitHub's API) reaching it is said once in the log and kept in `status.json` (`api_cuts`, itself
  bounded); `doctor` and the overview list it. Nothing stops silently, and nothing acts on a list
  that was cut as if it were whole: a look at an owner's repositories that is cut or fails changes
  nothing (what was served stays served, nothing is removed), and a reader that must not write on
  a partial list (the pool's comment, the health issue) fails instead.
- Looking for repositories that name the pool runs on a thread of its own and hands over a finished
  answer (`src/supervisor/reload.rs`): the loop never waits for it, one look at a time, applied
  only when whole. The list of an account is 100 repositories a request with their `pushedAt`; the
  workflow files are read, 25 repositories a request, only for repositories pushed to since they
  were last read (`discover::Memo`, at most 50000 repositories). For 3000 repositories that is 150
  requests the first time (30 + 120) and 30 when nothing was pushed to. A look that fails is tried
  again after 60 s, one that succeeded after 10 minutes. Nothing is taken away on anything but a
  whole look of the accounts as they are named now. A config edit is read at once, with what the
  last whole look found: when the owners were edited, the repositories found for owners still named
  stay served, those of owners taken out go at once, `looked` is false (so no scale set is swept)
  until the look of the new accounts ends, and that look is due now. The set a whole look found is
  kept in the state directory (`found.json`, atomic) so that a restart serves it at once instead
  of after its first look, and a set older than a day is still served and said by `doctor` and the
  overview (`discovery_found_age_secs` in `status.json`).
- The client's cache of answers is bounded by bytes (least recently used out); what is kept of a
  finished run (head, workflow) is a small value (`src/lru.rs`). The health report uses the
  same client and remembers the runs it analysed, so a refresh asks for the lists only. The jobs of
  a queued run are asked for when the run is new, its record changed (`updated_at`), what was read
  is not to be trusted (read less than 2 s after `updated_at`, which has a resolution of a second),
  or, for a run that is not completed, after `[host] jobs_refresh_secs` (60; some runs up to half
  as long again, by run number, so the reads spread over the polls) for a job that queued without
  the record changing: 500 queued runs that do not change cost the run lists, 500 job requests
  when first seen and then at most 500 a minute, never all in one poll. A completed run is not
  asked about again.
- GitHub's limits: `x-ratelimit-resource`, `-remaining`, `-reset` and `Retry-After` are read from
  every answer (`src/ratelimit.rs`, a pure decision), per allowance (core, graphql, search, other)
  and per kind of caller: what the pool needs to run jobs (the first kind) waits only when its own
  allowance is used up or a secondary limit holds it; background work (health report, discovery,
  cancelling replaced runs, rerun rounds, comments) stops when 20% of its allowance is left, so it
  never takes what the first kind needs (when starting jobs and what they need use more than 80% of
  an allowance every hour, background work gets nothing in it: the overview and `doctor` say
  "background work has waited N minutes for quota", `api_background_waited_secs` in `status.json`,
  from 10 minutes on; the way out is a GitHub App token or fewer polls). Starting a job with scale sets uses no REST allowance and
  never waits for it; in poll mode only the calls that need it wait. A secondary limit without a
  time: 60 s, doubling for background work, at most an hour. Waits are measured on the process
  clock (a wrong wall clock cannot make one longer than an hour). The log says each wait once,
  jobs and the overview say why (`api_wait` in `status.json`), and requests resume alone. A step
  held back by a wait (a note, a run again, a question about a log) stays owed and is done after.
- Every state file of the pool under the state directory is written with `util::write_atomic`: a
  temp file beside it, flushed, renamed over (on Windows a rename over a file another program holds
  open is retried for about a second, and for a whole pass of the supervisor once: after the first
  write that used all its pauses the others get one try until the next pass, so seven held files
  cost one second and not seven; `status.json` counts the pauses and the writes given up on
  (`state_files_held`) and `doctor` says "something holds the state files open"; on Linux the
  directory is flushed after the rename). A kill can leave the temp file
  (`<file>.<pid>-<n>.tmp`): at start the pool removes those older than a minute, and `ci-pool
  clean` lists them; the copy kept as `.prev` is written, not copied, so it is never as old as the
  file it copies. "Of the pool" means the program in `src/`: a test (`state_writes_are_atomic`)
  scans every file under `src/` for a plain `fs::write`, `File::create`, `fs::rename` or `fs::copy`
  outside tests; the files that write by hand are named with their reason in `PLAIN_WRITES`
  (`src/util.rs`), and that list only shrinks. The merge queue (`merge-queue/`) has its own state
  and its own writes, which the test does not scan; they are not rewritten here. A slot's markers
  (`repo`, `domain`, `uid`) are atomic too: a `domain` that is empty or cannot be read means
  "unknown" and the work directory is wiped, not taken for the private domain.

- A repository that stops naming the pool: its listener ends and its scale set is deleted. The
  merge queue deletes its build and test branches when a queue empties.
- The runner package: replaced with GitHub's latest (checksum verified) when GitHub starts
  refusing the installed one and no job is running. `ci-pool runner-update` does it now.
- A job is sized from its own history (repository, workflow file, job name: GitHub names the
  job before a runner starts), so a scan and a large build under one label do not share a
  size; a job never seen is sized like its label. `sizes` in status.json lists what is known.
- A job starts with what jobs of its label typically used, not the largest of them, and every
  waiting job says what it waits for (`ci-pool`, `why` in status.json, log lines `wait`).
- A job close to its memory limit gets more while the budget has room (log lines `raise` and
  `need`); it is killed and run again only when there is none. `ci-pool bench --raise` and
  `ci-pool win-check` run a stand-in job through that.
- Limits come from the machine: the job memory budget from host memory and `.wslconfig`;
  `doctor` compares the distro's disk image with free space on its drive.
- A drive the pool writes to that runs short holds the jobs that build on it, and only those:
  a waiting job says `the machine is short: disk ...`, and `doctor` says how to free space.
- A drive Windows jobs build on that falls under `[host] free_floor_mb`: what idle slots keep from
  their last job is removed, the slot used longest ago first, until there is room (log lines
  `reclaim`). The next job of such a slot builds from nothing. The distro has its own cleanup.
- The drive the distro's image lives on that falls under `[host] free_floor_mb`: the distro's jobs
  are held, and once the pool may stop the distro (below) it removes what idle slots keep (the slot
  used longest ago first, only as much as it takes), trims the distro, stops it and compacts its
  image with diskpart, which needs the supervisor to run elevated (log lines `reclaim distro`).
  The distro is not stopped while a command of someone else runs in it (started from Windows
  or in a login of their own: the guest counts them on the worker, before the stop). At most once in 15 minutes; when the
  drive is still short afterwards, `ci-pool doctor` and the overview say so: free space on that drive or move the image.
- Whether the pool may stop the distro (`wsl --terminate` ends every process in it) is one pure question, `wsl::may_stop_distro`,
  asked by both paths that stop it: compacting its image and restarting a distro that does not answer. It says no, in words (the
  log says a refusal once, then when it changes), while: another install, alive, serves the distro; a job of this supervisor runs
  in it; what an earlier supervisor left in it is not known (the first look at the job units is not back or gave up: unknown is
  no) or some unit of it still runs; other work on the distro runs (its image is being compacted); the pool stopped it less than 15
  minutes ago (10 for a restart). Every stop needs a current claim and zero other commands. `status.json` reports the reason
  for a refusal in `distro_compact_wait`. A failed listing of running distros leaves earlier jobs unknown until a full look succeeds.
  After six hours each remaining unit gets an attention entry with its name and stop command.
  The pool writes `distro-stopped.json` immediately before it issues `wsl --terminate`. Closing the distro, failing to start a worker
  or finding other sessions leaves the previous stop time intact. The pool reads it at start, so a supervisor that crashes and starts again
  in a loop stops the distro once and not once per start. Only a sync that failed because the distro did not answer
  (`wsl::Fail::NoAnswer`: no answer in time, the program could not start, or `Wsl/...` from WSL itself) counts towards a restart; a
  protocol that differs, or an owner file nobody can read, never does. A distro that does not answer from the start, so that
  the look at what an earlier supervisor left cannot be made, is therefore not restarted by the pool: `status.json`
  (`distro_stop_wait`) and the entry `guest:link` say why, and `wsl --terminate <distro>` by a person, when no job runs in it, does it.
  The permit is typed: `DistroHold::close` takes a `MayStop`, which only `may_stop_distro` makes, and gives a `Closed`;
  `Closed::stop` gives the `Stop` that `terminate_distro` (the only function that runs `wsl --terminate`) takes.
  The compaction worker supplies the count after reclaim. Every restart gets it before closing.
  `tests/layering/spawn.rs` fails any other `--terminate`. `ci-pool setup` writes the `restart-pending` marker first, whatever
  comes next. When a supervisor holds the lock of the state folder, setup does not stop the distro: it waits (`--wait-secs`) for the
  supervisor to do it under the rules above and, when the marker is still there, ends the step `guest-setup` with
  `the restart is pending: <distro_pending_restart_wait of status.json>` (the steps after it are skipped; run setup again). When none
  holds it (a first install, `--no-task`, a supervisor setup itself stopped) setup stops the distro itself, in `Machine::terminate`
  (`setup::stop_distro`). It holds the state and image locks, claims the guest, lists the job units, checks `guest-info` and
  asks `guest-sessions`. A failed probe, a live worker, a rival, or any jobs or other sessions leave the marker in place.
  First installs also need `guest-binary` before `guest-setup` can restart the distro.
  A step that writes into or stops the distro lists `binary` in its `needs`. A program
  that could not be placed ends them all. The restart that waits in the marker is the supervisor's (`Pool::restart_if_pending`).
- The distro is closed to its jobs before anything stops it (`wsl::DistroHold`: a job in the distro waits and says "the
  distro's disk image is being compacted" or "is being restarted"; the drive's own reading is not what holds it, since that
  clears as soon as anything frees space). If the worker cannot start, the pool lifts the hold and removes its record at once.
  Otherwise it lifts the hold when work has ended and the guest is synced again. After any stop the claim of
  the distro (its owner file in `/run`) is made again. `distro-closed.json` (why, since, the supervisor and the `diskpart` that
  works on the image, written down before it runs: it is not ended with the supervisor) is read at start: a program of it that
  still runs (found by its pid and start time) keeps the distro closed until it is gone and the guest is synced again.
  The pool records exact creation times before releasing a suspended worker. Failed registration ends the child before it runs.
  At startup and on each poll the pool may end a worker only when the supervisor is gone, creation ticks match, no CPU time
  was used and its sole thread is suspended. Seconds-only records can hold the image but cannot authorize a kill.
  The supervisor holds `ci-pool-image.lock` beside the image through compaction. `ci-pool-owner.json` there locates the
  previous state directory for a surviving worker check before a new install claims the distro. Startup reads topology only
  after claiming. Changing `state_dir` or `[wsl] distro` requires a supervisor restart. A class change that would move a
  running job between Windows and the distro waits for the job to end.
  Compacting is given 2 hours in all, counted from the moment the distro is closed to
  jobs (the guest's removals, the stop and every try of `diskpart` are inside it: `COMPACT_DEADLINE_SECS`); the attention entry
  `distro:closed` is on the same clock and comes 10 minutes after it (`CLOSED_ATTENTION_SECS`: the last try, the stop and the sync
  that opens the distro), so a run within its limits never raises it.
- What a slot keeps of an earlier job (installed packages and build state parked beside the
  checkout) always belongs to the job's user. A run that failed on what a slot kept (log lines
  such as `ERR_PNPM_CMD_SHIM_CHMOD`, or installed packages of other versions than asked) gets
  what idle slots keep of that repository removed and its failed jobs run again, once (log
  line `kept state`; the pull request comment says so); `doctor` warns about kept files of
  another owner.
- `ci-pool clean` lists everything the install keeps (this machine, the distro, GitHub) and what
  is left over; it deletes only with `--apply`. `--win` keeps it to what Windows jobs keep
  (`--win --apply --all` frees their drive: every slot and cache no job holds).

## Working on the code

- Windows half: `cargo test`. Linux half: tests run inside the distro (see `deploy/build.ps1` for
  how sources get there). Code under `#[cfg(unix)]` is not compiled on Windows: build both.
- `src/supervisor/` is one module per concern, and `Pool` (`mod.rs`) only owns one sub-struct for each; new work in a concern
  runs inside `Pool::guard(Concern::X, ...)` (`contain.rs`), and a state that was taken out of the pool for a pass (as `reruns.rs`
  does with its list) is put back by code that survives a panic (`act_each`):
  `reruns.rs` (the run-again state machine: `plan_round` decides, `Pool::rerun_due` makes the GitHub
  calls), `reclaim.rs` (disks), `listen.rs` (scale sets), `launch.rs` (admission, launch, strikes), `earlier.rs` (units of an
  earlier supervisor), `fatal.rs` (the start-failure log), `guest.rs`, `reload.rs`, `housekeeping.rs`, `status.rs`, and one file per command (`doctor.rs` is a
  table of checks: add an entry to `checks()`). Put new state in the sub-struct it belongs to, and a
  decision that needs no network in a pure function with a test. Every child process the supervisor's main thread waits for has
  a limit (`util::run_limited` starts it held, puts it into a job object and then lets it go, ends the whole process tree on the
  limit and keeps 1 MiB of what it prints, the rest is counted); one without a limit is a bug, and what takes minutes (a look at
  the distro, compacting its image) runs on a worker (`worker.rs`: a thread with a channel, polled each pass, reported in
  `status.json` `running`) and not on the loop.
- A program of the machine (`wsl.exe`, `schtasks`, `diskpart`, `gh`, `git`, `systemctl`) is started only through its one function in
  `src/prog.rs`. In a test build that function panics ("a test reached wsl.exe: give the test a fake") unless the test installed
  a canned answer (`prog::fake::always` or `queue`; a thread the test starts takes the fakes over with `prog::inherit`), and a
  panic caught by the supervisor's own containment is raised again, so a test that reached the machine cannot pass. What protects
  the machine is that panic and the `SAMPLE` config, which names no real distro or drive. `tests/layering/spawn.rs` is a tripwire
  for ordinary code and reads text: it fails on any other `Command::new` of those names, of a program given as a value, of `cmd`,
  `powershell` or `pwsh` given a line that names one of them, or on `process::Command` taken in as another name, outside
  `prog.rs`, in production or test code. A program named by an escape in a literal, or by a line a shell is built, gets past it.
  The same test fails `"--terminate"` outside `src/wsl.rs` and `after_the_supervisor_left` outside `src/wsl.rs` and `src/setup.rs`:
  a text check of the two places a stop of the distro could be got around by, besides the types that make it (see the distro above).
- The standalone queue has its own `merge-queue/src/prog.rs`. The queue's token test counts both the constructors there and
  the calls to `crate::prog` in each module. Unit tests of token lookup and note reading use `prog::fake::always` and
  `prog::fake::queue`. The Git note round trip runs against the public reader in `merge-queue/tests/standalone.rs`.
  The documented workflow still runs Git, Bash and jq in a temporary checkout.
- Commands are registered per part: `src/cmd.rs` has one `mod` line, one `Cmd` variant and one `run` arm for each part; the part's own `src/cmd/<part>.rs` has its argument structs, its `Cmd` enum (each variant's doc comment is its `--help` line, `display_order` its place in the list) and a `run` that calls library code with plain values. A part's MCP tools are its `tools()` there (`Tool` carries its handler; `mcp::tools::list` joins them; `deploy/mcp-tools-list.json` is the recorded `tools/list`). `tools/help-check.sh BIN DIR` writes every command's `--help` so two builds can be compared with `diff -r`; do that when changing a command line. Modules are declared in `src/main.rs`.
- Two fake GitHubs in `merge-queue/src/gh/`, for two levels: `fake.rs` is in memory and stands in for the
  `labelled::Net` of the shared reader (the labelled reader's tests, `labelled/*_tests.rs`); `stub.rs` is a
  socket on the loopback address with a model of the git objects, so what the conflict pass sends is a real
  HTTP request that can be read and counted (`conflict_io.rs` tests); `reader_http.rs` tests the reader's
  own HTTP handling (ETag, redirects, rate limits) on a tiny server of its own.
- Do not enter the `archlinux` WSL distro on the original host: its old runner services start
  with it and pick up jobs.
- `.ael/` states which part may depend on which and what each guarantees, bound to tests (`docs/design.md` explains the split). After a change run `ael check --strict --depth` in the distro (`npm i -g @0xff-ai/ael`; there is no Windows build); `ael contract <file>` says what to obey before editing a file.
- `cargo test --test layering` keeps the parts apart (`docs/design.md`, "Keeping the parts apart"), and one of its checks keeps GitHub's words (`github`, REST paths, check runs, scale sets, `runs-on`, ETags, `gh::`) inside the forge part (`gh`, `scaleset`, `discover`, `onboard`, the queue's `gh` and `protect`) and the two composition roots, so a second forge stays one more implementation: new code outside them goes behind the forge trait, and `tools/forge-words-baseline.txt` only goes down.
- Report what was measured and what was not run. A step that can fail silently needs a doctor check.
