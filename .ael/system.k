import ael
import ael.impl
import ael.ref

# Ownership and intended dependency directions. Deeper contracts are in the files beside this one.

ael.Component("base") {
    title = "Base"
    statement = "Small helpers with no knowledge of the pool: time, logging, hashing."
}

ael.Component("config") {
    title = "Config"
    statement = "Reads the few-line user file over the built-in defaults and answers which settings are in force."
}

ael.Component("decide") {
    title = "Decisions"
    statement = "Pure arithmetic of the pool: which job may start, on which cores, with how much memory, learned from past peaks."
    uses = [ael.Use(ref.component("config")) { purpose = "Limits and classes." }]
    forbids = [
        ael.Forbid(ref.component("github")) { reason = "A decision is computed from numbers alone, so it can be tested and replayed without GitHub." }
        ael.Forbid(ref.component("host")) { reason = "A decision never starts or stops anything itself; the host acts on what it returns." }
        ael.Forbid(ref.component("guest")) { reason = "A decision never touches a job's files or cgroup." }
    ]
    preserves = [ref.invariant("admission_within_budget"), ref.invariant("public_and_private_never_share"), ref.invariant("every_ending_has_one_next_state"), ref.invariant("outside_code_is_kept_apart")]
}

ael.Component("github") {
    title = "GitHub"
    statement = "Everything said to GitHub: REST and GraphQL calls, the scale set protocol, which repositories name the pool, and the pull request that joins one."
    uses = [
        ael.Use(ref.component("base")) { purpose = "Logging and parsing." }
        ael.Use(ref.component("config")) { purpose = "Owners, labels, names." }
        ael.Use(ref.component("decide")) { purpose = "Job classes a queued job maps to." }
    ]
    forbids = [ael.Forbid(ref.component("guest")) { reason = "The GitHub token stays on the Windows side; nothing that runs beside jobs may hold it." }]
}

ael.Component("diagnose") {
    title = "Diagnosis"
    statement = "Says why a job went red and who has to act, and keeps the one comment on a pull request that tells a person or an agent so."
    uses = [ael.Use(ref.component("base")) { purpose = "Helpers." }, ael.Use(ref.component("github")) { purpose = "Reads failed jobs and their logs; writes nothing." }]
    preserves = [ref.invariant("red_has_a_reason")]
}

ael.Component("host") {
    runtime = "windows_service"
    title = "Host"
    statement = "The Windows half: installs, supervises slots through WSL, runs jobs that need Windows itself inside job objects, keeps the install in order, measures, and reports."
    uses = [
        ael.Use(ref.component("base")) { purpose = "Helpers." }
        ael.Use(ref.component("config")) { purpose = "Settings in force." }
        ael.Use(ref.component("decide")) { purpose = "Asks what may start; acts on the answer." }
        ael.Use(ref.component("github")) { purpose = "Listens for jobs, discovers repositories, posts the health issue." }
        ael.Use(ref.component("diagnose")) { purpose = "The why command, and whether a failed run broke on what a slot kept (then the host has the guest remove it and runs the run again)." }
        ael.Use(ref.component("merge_queue_io")) { purpose = "Runs the queue inside the supervisor." }
        ael.Use(ref.component("merge_queue_stats")) { purpose = "`queue --stats` prints the figures." }
        ael.Use(ref.component("merge_queue_views")) { purpose = "`queue status`, `queue show` and `queue --stats --dogstatsd` print what the queue keeps; doctor checks the notification addresses." }
        ael.Use(ref.component("guest")) { purpose = "The command line (`cmd.rs`, `cmd/<part>.rs`) dispatches to guest commands when built for Linux." }
    ]
}

ael.Component("guest") {
    runtime = "linux_in_wsl_distro"
    title = "Guest"
    statement = "The Linux half inside the distro: runs one job per slot under its limits, shares caches, gives unchanged files their state back, and reclaims disk."
    uses = [
        ael.Use(ref.component("base")) { purpose = "Helpers." }
        ael.Use(ref.component("config")) { purpose = "Settings pushed by the host." }
        ael.Use(ref.component("decide")) { purpose = "Job classes and their limits." }
    ]
    forbids = [
        ael.Forbid(ref.component("github")) { reason = "Jobs run untrusted code here; the guest gets a one-job credential on stdin and never a token." }
        ael.Forbid(ref.component("host")) { reason = "The guest is told what to do; it never drives the supervisor." }
    ]
    preserves = [ref.invariant("unchanged_is_not_redone"), ref.invariant("public_and_private_never_share"), ref.invariant("reclaim_stays_inside"), ref.invariant("outside_code_is_kept_apart")]
}

ael.Component("merge_queue") {
    title = "Merge queue"
    statement = "Lands labelled pull requests by testing the merged result in batches."
}

ael.Component("merge_queue_core") {
    parent = ref.component("merge_queue")
    title = "Queue logic"
    statement = "The queue's decisions as a state machine over an abstract hub: batch (by the scopes a pull request touches), bisect, land, tidy."
    forbids = [ael.Forbid(ref.component("merge_queue_io")) { reason = "The logic runs against a fake hub in tests; it must not know GitHub exists." }]
    preserves = [ref.invariant("only_tested_content_lands")]
}

ael.Component("merge_queue_io") {
    parent = ref.component("merge_queue")
    title = "Queue on GitHub"
    statement = "The hub implemented on GitHub, the queue's config, its entry points, and the one place the loop writes its files (`keep.rs`: `Disk` writes, `Look` is what a dry run is given and has nothing that can)."
    uses = [
        ael.Use(ref.component("merge_queue_core")) { purpose = "Drives the logic." }
        ael.Use(ref.component("merge_queue_stats")) { purpose = "Writes the events of each tick and serves the numbers." }
        ael.Use(ref.component("merge_queue_views")) { purpose = "Hands the events of each tick to the notifications." }
        ael.Use(ref.component("merge_queue_protect")) { purpose = "Reads the base branch's protection and rulesets, and asks it what keeps a pull request out and whether the queue can land." }
        ael.Use(ref.component("merge_queue_commands")) { purpose = "Reads comment commands, decides who may run them, and sends the calls of an action through GitHub." }
        ael.Use(ref.component("merge_queue_rules")) { purpose = "Asks the configured requirements and merge protections what keeps a pull request out of the queue or from landing." }
        ael.Use(ref.component("merge_queue_surface")) { purpose = "Makes GitHub match what the surface says a pull request should show (check run, labels, comment), through its sink." }
        ael.Use(ref.component("merge_queue_conflict")) { purpose = "Implements the objects and the pull request writes the conflict passes ask for, and settles a conflict while a batch is built." }
    ]
}

ael.Component("merge_queue_stats") {
    parent = ref.component("merge_queue")
    title = "Queue statistics"
    statement = "The event log a queue writes (bounded, append only) and the figures computed from it: events and a time window in, numbers out."
    uses = [
        ael.Use(ref.component("merge_queue_core")) { purpose = "Reads what a step did and the state around it, to write the events." }
        ael.Use(ref.component("merge_queue_conflict")) { purpose = "Keeps what the conflict passes did as events and counts it." }
    ]
    forbids = [ael.Forbid(ref.component("merge_queue_io")) { reason = "The figures are computed from hand-written event lists in tests; they must not know GitHub exists." }]
}

ael.Component("merge_queue_protect") {
    parent = ref.component("merge_queue")
    title = "Branch rules"
    statement = "What a base branch demands (approvals, checks, conversations, linear history, who may bypass), built from recorded GitHub answers of both shapes, classic protection and rulesets: answers in, what holds a pull request and what stops the queue out."
    forbids = [ael.Forbid(ref.component("merge_queue_io")) { reason = "The judgement runs on hand-recorded answers in tests; it must not know how GitHub is called." }]
}

ael.Component("merge_queue_commands") {
    parent = ref.component("merge_queue")
    title = "Comment commands and workflow actions"
    statement = "Comment commands (`@bot queue`, `rebase`, `backport`...), the fixed switches (one action on one event, off by default) and the workflow actions (label, assign, request reviews, comment, close, merge, update, rebase, squash, backport, copy, ...): a comment in, a command, who may run it and what it does to the queue's state out; an action and the facts of a pull request in, the GitHub calls it takes out. No GitHub call of its own."
    forbids = [ael.Forbid(ref.component("merge_queue_io")) { reason = "Parsing, permission and planning run on hand-written comments and facts in tests; they must not know how GitHub is called." }]
}

ael.Component("merge_queue_rules") {
    parent = ref.component("merge_queue")
    title = "Queue requirements and merge protections"
    statement = "What a pull request has to meet to enter the queue and to land, and the merge protections, as fixed typed settings: labels, approvals, checks by name, base branches, authors and teams, paths, a minimum age, and named protection switches. Settings and a plain struct of pull request facts in, each unmet requirement in words out."
    forbids = [ael.Forbid(ref.component("merge_queue_io")) { reason = "Judged on hand-built facts in tests; it must not know how GitHub is called." }]
}

ael.Component("merge_queue_surface") {
    parent = ref.component("merge_queue")
    title = "Queue output on pull requests"
    statement = "What the queue shows on a pull request: a check run, labels that follow its state, and one comment kept up to date with a machine-readable report. From the queue's state to what the pull request should show, and the changes to make through a sink: no GitHub call of its own."
    uses = [ael.Use(ref.component("merge_queue_core")) { purpose = "Reads what a step did and why a pull request left the queue." }]
    forbids = [ael.Forbid(ref.component("merge_queue_io")) { reason = "The text is built from recorded states in tests; it must not know how GitHub is called." }]
}

ael.Component("merge_queue_views") {
    parent = ref.component("merge_queue")
    title = "Queue views, metrics and notifications"
    statement = "What the queue tells people and other programs from what it keeps: the queue as it stands and one pull request's history read from its files (no GitHub call), its numbers as DogStatsD gauges kept from its events as they are written, and its events sent to a URL, a Slack webhook or a command; the gauges and the events each go out from a thread of their own that never holds the queue, and a command is held to a limit with everything it starts."
    uses = [
        ael.Use(ref.component("merge_queue_core")) { purpose = "Reads the saved state of a queue." }
        ael.Use(ref.component("merge_queue_stats")) { purpose = "Reads the event log and the figures computed from it." }
        ael.Use(ref.component("merge_queue_surface")) { purpose = "Says where a pull request stands with the same function its comment is written by." }
    ]
    forbids = [ael.Forbid(ref.component("merge_queue_io")) { reason = "The views are built from recorded files in tests and are read while the queue runs; they must not know how GitHub is called." }]
}

ael.Component("merge_queue_conflict") {
    parent = ref.component("merge_queue")
    title = "Conflict settling by rule"
    statement = "Which strategy merges each file two sides changed, the merge itself (lines, lockfiles, manifests, Python, Markdown, workflows) over an abstract store of git objects, who may be pushed into, and what a pull request is told. Rules and objects in, a merged tree and words out: no GitHub call of its own."
    forbids = [
        ael.Forbid(ref.component("merge_queue_io")) { reason = "The merges run on an in-memory store in tests; they must not know how GitHub is called." }
        ael.Forbid(ref.component("merge_queue_core")) { reason = "Settling a conflict is not a step of the queue's state machine: the batch builder asks for it, the logic does not know it exists." }
    ]
}
impl.Bind(ref.component("base")) { owns = [impl.glob("src/util.rs"), impl.glob("src/prog.rs"), impl.glob("src/testrules.rs"), impl.glob("src/testrules/*.rs"), impl.glob("src/log.rs"), impl.glob("src/sha.rs"), impl.glob("src/caches.rs"), impl.glob("src/lru.rs"), impl.glob("src/paging.rs"), impl.glob("src/ratelimit.rs"), impl.glob("src/junit.rs"), impl.glob("src/jobnote.rs"), impl.glob("src/flaky.rs"), impl.glob("src/flaky/*.rs"), impl.glob("src/flaky/seen/*.rs"), impl.glob("src/quarantine.rs"), impl.glob("src/testhealth.rs")] }
impl.Bind(ref.component("config")) { owns = [impl.glob("src/config/*.rs"), impl.glob("src/confcheck.rs"), impl.glob("src/confcheck/*.rs")] }
impl.Bind(ref.component("decide")) { owns = [impl.glob("src/sched.rs"), impl.glob("src/topo.rs"), impl.glob("src/peaks.rs"), impl.glob("src/outcome.rs"), impl.glob("src/supersede.rs"), impl.glob("src/cieval.rs"), impl.glob("src/admit.rs"), impl.glob("src/attention.rs")] }
impl.Bind(ref.component("github")) { owns = [impl.glob("src/gh.rs"), impl.glob("src/gh/*.rs"), impl.glob("src/scaleset.rs"), impl.glob("src/discover.rs"), impl.glob("src/onboard.rs"), impl.glob("src/token.rs")] }
impl.Bind(ref.component("diagnose")) { owns = [impl.glob("src/diagnose.rs"), impl.glob("src/note.rs"), impl.glob("src/explain.rs")] }
impl.Bind(ref.component("host")) {
    owns = [
        impl.glob("src/main.rs"), impl.glob("src/cmd/update.rs"), impl.glob("src/update.rs"), impl.glob("src/exitcode.rs"), impl.glob("src/update/*.rs"), impl.glob("src/cli.rs"), impl.glob("src/cmd.rs"), impl.glob("src/cmd/setup.rs"), impl.glob("src/cmd/queueinfo.rs"), impl.glob("src/cmd/supervisor.rs"), impl.glob("src/cmd/holds.rs"), impl.glob("src/cmd/discover.rs"), impl.glob("src/cmd/upkeep.rs"), impl.glob("src/cmd/bench.rs"), impl.glob("src/cmd/diagnose.rs"), impl.glob("src/cmd/explain.rs"), impl.glob("src/cmd/note.rs"), impl.glob("src/cmd/confcheck.rs"), impl.glob("src/cmd/health.rs"), impl.glob("src/cmd/mcp.rs"), impl.glob("src/cmd/winslot.rs"), impl.glob("src/cmd/scaleset.rs"), impl.glob("src/cmd/testscmd.rs"), impl.glob("src/testscmd.rs"), impl.glob("src/supervisor/**/*.rs"), impl.glob("src/wsl.rs"), impl.glob("src/wsl/*.rs"), impl.glob("src/winsys.rs"), impl.glob("src/winslot.rs"), impl.glob("src/setup.rs"), impl.glob("src/setup/**/*.rs"), impl.glob("src/cmd/queueview.rs")
        impl.glob("src/upkeep.rs"), impl.glob("src/health.rs"), impl.glob("src/health/*.rs"), impl.glob("src/bench.rs"), impl.glob("src/mcp.rs"), impl.glob("build.rs")
        impl.glob("src/settings.rs"), impl.glob("src/simulate.rs"), impl.glob("src/vitals.rs")
        impl.glob("src/winslot/*.rs")
    ]
}
impl.Bind(ref.component("guest")) { owns = [impl.glob("src/guest.rs"), impl.glob("src/slot.rs"), impl.glob("src/slot/*.rs"), impl.glob("src/cmd/slot.rs"), impl.glob("src/cmd/gc.rs"), impl.glob("src/cmd/guest.rs"), impl.glob("src/cmd/topo.rs"), impl.glob("src/cmd/stamp.rs"), impl.glob("src/door.rs"), impl.glob("src/domain.rs"), impl.glob("src/gc.rs"), impl.glob("src/session_scan.rs"), impl.glob("src/stamp.rs")] }
# One glob over the core and its tests: `ael` indexes public symbols, which the tests have none of, so a glob that matches only them
# (`core/tests/*.rs`, as on main) fails `bind/broken-anchor` ("matches no indexed file"); this one also matches the core's own files.
impl.Bind(ref.component("merge_queue_core")) { owns = [impl.glob("merge-queue/src/core/**/*.rs"), impl.glob("merge-queue/src/depends.rs"), impl.glob("merge-queue/src/priority.rs"), impl.glob("merge-queue/src/schedule.rs"), impl.glob("merge-queue/src/scopes.rs"), impl.glob("merge-queue/src/scopes/*.rs"), impl.glob("merge-queue/src/stacks.rs"), impl.glob("merge-queue/settings/src/*.rs"), impl.glob("merge-queue/settings/src/notify.rs"), impl.glob("merge-queue/settings/src/landing.rs"), impl.glob("merge-queue/src/method.rs"), impl.glob("merge-queue/src/message.rs"), impl.glob("merge-queue/src/sweep.rs")] }
impl.Bind(ref.component("merge_queue_stats")) { owns = [impl.glob("merge-queue/src/events.rs"), impl.glob("merge-queue/src/stats.rs"), impl.glob("merge-queue/src/stats/*.rs")] }
impl.Bind(ref.component("merge_queue_views")) { owns = [impl.glob("merge-queue/src/views.rs"), impl.glob("merge-queue/src/metrics.rs"), impl.glob("merge-queue/src/metrics/*.rs"), impl.glob("merge-queue/src/notify.rs"), impl.glob("merge-queue/src/notify/*.rs")] }
impl.Bind(ref.component("merge_queue_rules")) { owns = [impl.glob("merge-queue/src/rules.rs"), impl.glob("merge-queue/src/rules/*.rs")] }
impl.Bind(ref.component("merge_queue_protect")) { owns = [impl.glob("merge-queue/src/protect.rs"), impl.glob("merge-queue/src/protect/*.rs")] }
impl.Bind(ref.component("merge_queue_surface")) { owns = [impl.glob("merge-queue/src/surface.rs"), impl.glob("merge-queue/src/surface/*.rs")] }
impl.Bind(ref.component("merge_queue_conflict")) { owns = [impl.glob("merge-queue/src/conflict/*.rs"), impl.glob("merge-queue/src/conflict/strategy/*.rs")] }
impl.Bind(ref.component("merge_queue_io")) { owns = [impl.glob("merge-queue/src/gh.rs"), impl.glob("merge-queue/src/gh/*.rs"), impl.glob("merge-queue/src/gh/labelled/*.rs"), impl.glob("merge-queue/src/gh/scoped/*.rs"), impl.glob("merge-queue/src/gh/conflict_io/*.rs"), impl.glob("merge-queue/src/holds.rs"), impl.glob("merge-queue/src/info.rs"), impl.glob("merge-queue/src/pass.rs"), impl.glob("merge-queue/src/shown.rs"), impl.glob("merge-queue/src/webhook.rs"), impl.glob("merge-queue/src/prog.rs"), impl.glob("merge-queue/src/pass/*.rs"), impl.glob("merge-queue/http/src/*.rs"), impl.glob("merge-queue/src/keep.rs"), impl.glob("merge-queue/src/lib.rs"), impl.glob("merge-queue/src/live.rs"), impl.glob("merge-queue/src/main.rs"), impl.glob("merge-queue/src/queue_loop.rs"), impl.glob("merge-queue/src/who.rs"), impl.glob("merge-queue/src/gh/surface_io/*.rs"), impl.glob("merge-queue/src/files.rs")] }
impl.Bind(ref.component("merge_queue_commands")) { owns = [impl.glob("merge-queue/src/actions.rs"), impl.glob("merge-queue/src/commands.rs"), impl.glob("merge-queue/src/issued.rs"), impl.glob("merge-queue/src/owed.rs"), impl.glob("merge-queue/src/switches.rs")] }
