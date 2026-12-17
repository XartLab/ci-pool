//! What a queue holds now (`ci-pool queue status`) and what one pull request went through
//! (`ci-pool queue show <pr>`), from the files the queue keeps on this machine: its state, the
//! memory of what it shows on pull requests, its event log and `status.json`. No GitHub call,
//! nothing written. MCP `queue_status` and `queue_show` return the same as JSON.
//!
//! `board`, `story` and the two renderings are pure; `read_dir` only gathers the files.
//!
//! Where a pull request stands is `surface::stage`, the function that writes its comment, so the
//! two always agree. Who waits comes from the event log (entered and not yet merged or gone): a
//! queue that does not write one (a dry run) shows its batch and the halves of a split one only.
//! The author is not shown: the queue keeps a pull request's number and head, not who wrote it.
//!
//! The estimate (`eta_secs`) is the comment's: the average time a batch takes from its start to
//! landing, times the batches ahead and its own, less what the batch under test has run. The average
//! is the queue's own (`surface::Memory::took`: each landed batch moves it a quarter of the way),
//! or, for a queue that does not show its state on pull requests, the same average replayed from
//! the event log. Before one batch has landed there is no average and no estimate.
//!
//! A pause is read from the file the queue reads it from (`holds.json`, by `holds::queue_files`,
//! which fills `Files::paused`): who waits and why is then the comment's own words
//! (`surface::Hold::Paused`), and the board says the reason and for how long. A freeze is told by
//! the event log (`frozen`).
use crate::core::rules::PauseRec;
use crate::core::State;
use crate::conflict::activity::Settled;
use crate::conflict::Lands;
use crate::events::{Event, Kind, Outcome, Track};
use crate::stats::dur;
use crate::surface::{span, stage, Hold, Memory, Snapshot, Stage};
use serde::Serialize;
use serde_json::Value;
use std::collections::BTreeMap;

/// The batch under test.
#[derive(Serialize, Debug, Clone, PartialEq)]
pub struct Batch {
    pub prs: Vec<u64>,
    pub tip: String,
    pub attempt: u32,
    pub running_secs: u64,
    pub eta_secs: Option<u64>,
    /// A smaller batch of one that failed: the queue looks for the pull request that broke it.
    pub bisecting: bool,
    /// The members that touch each scope, one entry per scope; only a batch that spans more than one has them.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub scopes: Vec<(String, Vec<u64>)>,
    /// Tested and green, but GitHub refuses to move the base branch.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub refused: Option<String>,
}

/// One pull request in the queue that is not under test.
#[derive(Serialize, Debug, Clone, PartialEq)]
pub struct Waiting {
    /// In merge order, counted from the batch under test; none while held or frozen.
    pub position: Option<usize>,
    pub pr: u64,
    /// The code its comment carries: `queued`, `waiting-for-slot`, `held`, `frozen`.
    pub state: &'static str,
    pub waits_for: String,
    /// Since it was last seen with the label; none when the log does not reach back that far.
    pub queued_secs: Option<u64>,
    pub eta_secs: Option<u64>,
    /// Who opened it; none when the queue has not noted it yet.
    pub author: Option<String>,
    /// The priority it has (`priority::word` names it); none when the queue has not noted it yet.
    pub priority: Option<u32>,
}

/// One queue (a repository and its base branch) as it stands.
#[derive(Serialize, Debug, Clone, PartialEq)]
pub struct Board {
    pub queue: String,
    /// When the queue last wrote `status.json`, and what it said it did then.
    pub as_of: Option<u64>,
    pub last: String,
    pub frozen: bool,
    /// The pause that holds this queue (`ci-pool queue pause`), when one does.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub paused: Option<Paused>,
    pub batch: Option<Batch>,
    /// The other batches under test at the same time (several run side by side in the modes that allow it).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub also: Vec<Batch>,
    /// A failed batch being split, one line per part with its status, one level for each round
    /// (`core::split::tree`); empty when no split is under way.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub split: Vec<String>,
    pub waiting: Vec<Waiting>,
    /// The pull requests of a batch that is still being filled (`batch_max_wait_secs`): they take no
    /// place in the merge order until it is built.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub forming: Vec<Waiting>,
    /// Seconds a batch takes on average from its start to landing; none before the first landed.
    pub avg_batch_secs: Option<u64>,
    /// Where that average comes from: `queue` (kept by the queue), `event log`, or `none`.
    pub average_from: &'static str,
    /// False when the queue writes no event log here: who waits is then not known.
    pub logged: bool,
}

/// A pause in force, as `holds.json` keeps it.
#[derive(Serialize, Debug, Clone, PartialEq)]
pub struct Paused {
    pub reason: String,
    /// When it was made, and for how long it has held at `now`.
    pub since: u64,
    pub for_secs: u64,
}

impl Board {
    /// Nothing to show: no batch, nobody waiting, and no pause (a paused queue says so even empty).
    pub fn is_empty(&self) -> bool {
        self.batch.is_none() && self.waiting.is_empty() && self.forming.is_empty() && self.paused.is_none()
    }
}

/// What was read about one queue.
#[derive(Debug, Clone, Default)]
pub struct Files {
    pub queue: String,
    pub state: State,
    pub mem: Memory,
    pub events: Vec<Event>,
    pub logged: bool,
    /// `status.json`: when the queue wrote it and the line it wrote for this queue.
    pub status: Option<(u64, String)>,
    /// The pause of `holds.json` that covers this queue (`holds::queue_files`; `read_dir` leaves it out).
    pub paused: Option<PauseRec>,
}

/// The average `Memory::took` would hold, replayed from the event log: each batch that passed,
/// from its start to its end.
pub fn average_from_log(events: &[Event]) -> Option<u64> {
    let mut started: BTreeMap<&str, u64> = BTreeMap::new();
    let mut m = Memory::default();
    for e in events {
        match &e.kind {
            Kind::Started { batch, .. } => {
                started.insert(batch.as_str(), e.t);
            }
            Kind::Ended { batch, outcome: Outcome::Passed, .. } => {
                if let Some(s) = started.get(batch.as_str()) {
                    m.took(e.t.saturating_sub(*s));
                }
            }
            _ => {}
        }
    }
    m.avg_run
}

/// Position, what it waits for (for one that is held: why), estimate; None under test.
fn waits_for(s: &Stage) -> Option<(Option<usize>, String, Option<u64>)> {
    Some(match s {
        Stage::Queued { position, eta, .. } | Stage::BehindFailed { position, eta, .. } => (Some(*position), "its turn".into(), *eta),
        Stage::Slot { position, eta, bisecting: true, .. } => (Some(*position), "the test branch, to be tested in a smaller batch after a failure".into(), *eta),
        Stage::Slot { position, eta, .. } => (Some(*position), "the test branch, which another batch is using".into(), *eta),
        Stage::Held(why) => (None, why.clone(), None),
        Stage::Frozen(_) => (None, "merging to be unfrozen".into(), None),
        Stage::Window(why) => (None, format!("its merge window: {why}"), None),
        Stage::Paused(why) => (None, format!("the queue to be resumed: {why}"), None),
        _ => return None,
    })
}

/// One queue as it stands at `now`. Pure.
pub fn board(f: &Files, batch_max: usize, now: u64) -> Board {
    let track = Track::replay(&f.events);
    let mut entered: BTreeMap<u64, u64> = BTreeMap::new();
    for e in &f.events {
        if let Kind::Entered { pr } = e.kind {
            entered.insert(pr, e.t);
        }
    }
    let ready: Vec<u64> = track.live.iter().copied().collect();
    let (avg, from) = match (f.mem.avg_run, average_from_log(&f.events)) {
        (Some(a), _) => (Some(a), "queue"),
        (None, Some(a)) => (Some(a), "event log"),
        (None, None) => (None, "none"),
    };
    // A pause is what `holds.json` says now; a freeze, what the event log says last.
    let hold = match &f.paused {
        Some(p) => Some(Hold::Paused(p.reason.as_str())),
        None => track.frozen.then_some(Hold::Frozen("")),
    };
    let failing = crate::core::failing::shown_words(&f.state);
    let snap = Snapshot { failing: failing.as_deref(), ready: &ready, builds: f.state.builds().collect(), pending: &f.state.pending, held: &f.state.shown, hold, yielded: &f.state.yielded, ahead_failed: &f.state.ahead_failed, refusal: f.state.refusal.as_ref(), bisecting: &f.mem.bisecting, avg_run: avg, batch_max, now };
    // The batch on the base comes first; the ones tested side by side (`mode = "parallel"` or `"isolated"`) after it.
    let mut under_test = f.state.builds().map(|b| {
        let running = now.saturating_sub(b.started);
        Batch {
            prs: b.prs.clone(),
            tip: b.tip.clone(),
            attempt: b.tries + 1,
            running_secs: running,
            eta_secs: avg.map(|a| a.saturating_sub(running)),
            bisecting: b.prs.iter().any(|n| f.mem.bisecting.contains(n)),
            scopes: if b.by_scope.len() > 1 { b.by_scope.iter().map(|(s, p)| (s.clone(), p.clone())).collect() } else { Vec::new() },
            refused: f.state.refusal.as_ref().map(|r| format!("{} (refused {} times, asking again in {}s)", r.why, r.tries, r.until.saturating_sub(now))),
        }
    });
    let batch = under_test.next();
    let also: Vec<Batch> = under_test.collect();
    let mut subjects: Vec<u64> = f.state.pending.iter().flat_map(|p| p.prs.iter()).copied().collect();
    let rest: Vec<u64> = ready.iter().copied().filter(|n| !subjects.contains(n)).collect();
    subjects.extend(rest);
    let mut waiting: Vec<Waiting> = subjects
        .into_iter()
        .filter_map(|n| {
            let s = stage(&snap, n)?;
            let (position, words, eta) = waits_for(&s)?;
            Some(Waiting { position, pr: n, state: s.code(), waits_for: words, queued_secs: entered.get(&n).map(|t| now.saturating_sub(*t)), eta_secs: eta, author: f.state.who.get(&n).map(|w| w.0.clone()).filter(|a| !a.is_empty()), priority: f.state.who.get(&n).map(|w| w.1) })
        })
        .collect();
    waiting.sort_by_key(|w| (w.position.is_none(), w.position, w.pr));
    // A batch that waits for more pull requests holds the ones that are ready now: they are listed on their own.
    let forming: Vec<Waiting> = match f.state.forming {
        Some(since) => {
            let (own, rest): (Vec<Waiting>, Vec<Waiting>) = waiting.into_iter().partition(|w| w.state == "queued");
            waiting = rest;
            own.into_iter().map(|w| Waiting { position: None, state: "forming", waits_for: format!("more pull requests to fill the batch (forming for {})", dur(now.saturating_sub(since) as f64)), eta_secs: None, ..w }).collect()
        }
        None => Vec::new(),
    };
    let (as_of, last) = f.status.clone().map(|(t, l)| (Some(t), l)).unwrap_or((None, String::new()));
    let paused = f.paused.as_ref().map(|p| Paused { reason: p.reason.clone(), since: p.since, for_secs: now.saturating_sub(p.since) });
    Board { queue: f.queue.clone(), as_of, last, frozen: track.frozen && paused.is_none(), paused, batch, also, split: crate::core::split::tree(&f.state), waiting, forming, avg_batch_secs: avg, average_from: from, logged: f.logged }
}

fn prs(list: &[u64]) -> String {
    list.iter().map(|n| format!("#{n}")).collect::<Vec<_>>().join(", ")
}

/// The text of `ci-pool queue status`. Only queues with something in them are shown.
pub fn render_status(boards: &[Board], now: u64) -> String {
    let shown: Vec<&Board> = boards.iter().filter(|b| !b.is_empty()).collect();
    if shown.is_empty() {
        return "Queue is empty.\n".into();
    }
    let mut o = String::new();
    for b in shown {
        let tested = b.batch.iter().chain(&b.also).map(|x| x.prs.len()).sum::<usize>();
        o.push_str(&format!("{}: {tested} under test, {} waiting", b.queue, b.waiting.len()));
        if let Some(t) = b.as_of {
            o.push_str(&format!(" (as of {} ago: {})", dur(now.saturating_sub(t) as f64), if b.last.is_empty() { "-" } else { &b.last }));
        }
        o.push('\n');
        if let Some(p) = &b.paused {
            o.push_str(&format!("  paused for {}: {} (nothing is tested or lands until `ci-pool queue resume`)\n", dur(p.for_secs as f64), p.reason));
        } else if b.frozen {
            o.push_str("  merging is frozen: batches are still tested, and a green one waits to land until it is unfrozen\n");
        }
        for x in b.batch.iter().chain(&b.also) {
            let kind = if x.bisecting { "testing a smaller batch of a failed one" } else { "testing" };
            o.push_str(&format!("  {kind} {} for {}, attempt {}, commit {}", prs(&x.prs), dur(x.running_secs as f64), x.attempt, x.tip.chars().take(10).collect::<String>()));
            if let Some(e) = x.eta_secs {
                o.push_str(&format!(", {} left", span(e)));
            }
            o.push('\n');
            for (scope, members) in &x.scopes {
                o.push_str(&format!("    scope {scope}: {}\n", prs(members)));
            }
            if let Some(r) = &x.refused {
                o.push_str(&format!("  green, but GitHub refuses to merge: {r}\n"));
            }
        }
        if !b.split.is_empty() {
            o.push_str("  split of a failed batch:\n");
            for line in &b.split {
                o.push_str(&format!("    {line}\n"));
            }
        }
        if !b.forming.is_empty() {
            o.push_str("  forming (not in the merge order yet):\n");
            for w in &b.forming {
                let queued = w.queued_secs.map(|s| format!("queued {}", dur(s as f64))).unwrap_or_else(|| "queued ?".into());
                o.push_str(&format!("     -  #{:<6} {queued:<16} waits for {}\n", w.pr, w.waits_for));
            }
        }
        if !b.waiting.is_empty() {
            o.push_str("  waiting:\n");
        }
        for w in &b.waiting {
            let pos = w.position.map(|p| p.to_string()).unwrap_or_else(|| "-".into());
            let queued = w.queued_secs.map(|s| format!("queued {}", dur(s as f64))).unwrap_or_else(|| "queued ?".into());
            let eta = w.eta_secs.map(|e| format!(", merges in {}", span(e))).unwrap_or_default();
            let what = if w.state == "held" { format!("held: {}", w.waits_for) } else { format!("waits for {}", w.waits_for) };
            let by = match (&w.author, w.priority) {
                (Some(a), Some(p)) => format!(" [{a}, {}]", crate::priority::word(p)),
                (Some(a), None) => format!(" [{a}]"),
                (None, Some(p)) => format!(" [{}]", crate::priority::word(p)),
                (None, None) => String::new(),
            };
            o.push_str(&format!("  {pos:>4}  #{:<6} {queued:<16} {what}{eta}{by}\n", w.pr));
        }
        if !b.logged {
            o.push_str("  (no event log here: the queue writes one only with --write or in the supervisor, so pull requests not yet in a batch are not listed)\n");
        }
        o.push_str(&match b.avg_batch_secs {
            Some(a) => format!("  estimate: a batch takes {} on average ({}); times the batches ahead, less what the one under test has run\n", span(a), if b.average_from == "queue" { "kept by the queue" } else { "from the event log" }),
            None => "  estimate: none yet, no batch has landed since the queue started keeping the time\n".into(),
        });
    }
    o
}

/// One step of a pull request's history.
#[derive(Serialize, Debug, Clone, PartialEq)]
pub struct Step {
    pub t: u64,
    /// The event's name in the log: `entered`, `started`, `ended`, `retried`, `split`, `landed`, `left`, `frozen`, `thawed`, `conflict`, `freeze_ended`, `holds_reset`.
    pub event: &'static str,
    pub text: String,
}

/// One pull request in one queue: where it stands now and what happened to it.
#[derive(Serialize, Debug, Clone, PartialEq)]
pub struct Story {
    pub queue: String,
    /// Under test (`testing`), waiting (its entry in `status`), or not in the queue now.
    pub now: Value,
    pub history: Vec<Step>,
}

/// What became of a batch, in a few words.
pub fn outcome_words(o: Outcome) -> &'static str {
    match o {
        Outcome::Passed => "passed",
        Outcome::Failed => "failed",
        Outcome::TimedOut => "did not finish in time",
        Outcome::Cancelled => "was cancelled",
        Outcome::NoCi => "no workflow ran",
        Outcome::Superseded => "stopped, the base branch moved: built again",
        Outcome::CalledOff => "stopped, a member left or got a new commit",
        Outcome::Paused => "stopped, the queue was paused: tested again after the resume",
        Outcome::Yielded => "stopped to let pull requests that may land now go first: tested again behind them",
    }
}

/// What the settling of a conflict by rule came to, in a few words.
pub fn settled_words(lands: Lands, settled: Settled) -> String {
    let how = match lands {
        Lands::Batch => "in its batch",
        Lands::Push => "by a merge commit pushed into its branch",
    };
    match settled {
        Settled::Resolved => format!("its conflict was settled by rule {how}"),
        Settled::Left => format!("its conflict was settled in part {how}: some files are left to its author"),
        Settled::Failed => format!("settling its conflict {how} failed"),
        Settled::NothingToSettle => "GitHub saw a conflict and the merge by rule found none".into(),
        Settled::MovedOn => "its conflict was worked out, but it or its base moved on before it could be used".into(),
    }
}

/// The name an event has in the log (its `e`).
pub fn kind_name(k: &Kind) -> &'static str {
    match k {
        Kind::Entered { .. } => "entered",
        Kind::Started { .. } => "started",
        Kind::Ended { .. } => "ended",
        Kind::Retried { .. } => "retried",
        Kind::Flaky { .. } => "flaky",
        Kind::Split { .. } => "split",
        Kind::StoppedEarly { .. } => "stopped_early",
        Kind::Combined { .. } => "combined",
        Kind::Landed { .. } => "landed",
        Kind::Left { .. } => "left",
        Kind::Frozen => "frozen",
        Kind::Thawed => "thawed",
        Kind::Conflict { .. } => "conflict",
        Kind::FreezeEnded { .. } => "freeze_ended",
        Kind::HoldsReset { .. } => "holds_reset",
        Kind::WindowClosed => "window_closed",
        Kind::WindowOpened => "window_opened",
    }
}

/// The steps of pull request `pr` in one queue's events, oldest first. Freezes count while it
/// was in the queue. Pure.
pub fn story(events: &[Event], pr: u64) -> Vec<Step> {
    let mut out = Vec::new();
    let mut inside = false;
    let mut started: BTreeMap<&str, u64> = BTreeMap::new();
    for e in events {
        let text = match &e.kind {
            Kind::Entered { pr: n } if *n == pr => {
                inside = true;
                Some("entered the queue (seen with the label)".to_string())
            }
            Kind::Started { batch, prs: p, retest, .. } => {
                started.insert(batch.as_str(), e.t);
                p.contains(&pr).then(|| format!("{} {} started, commit {}", if *retest { "smaller batch" } else { "batch" }, prs(p), batch.chars().take(10).collect::<String>()))
            }
            Kind::Ended { batch, prs: p, outcome } if p.contains(&pr) => {
                let took = started.get(batch.as_str()).map(|s| format!(" after {}", dur(e.t.saturating_sub(*s) as f64))).unwrap_or_default();
                Some(format!("its batch ended{took}: {}", outcome_words(*outcome)))
            }
            Kind::Retried { prs: p, failed, attempt, .. } if p.contains(&pr) => Some(format!("{} run again (attempt {attempt})", if *failed { "failed jobs" } else { "cancelled CI" })),
            Kind::Split { prs: p, first, second, .. } if p.contains(&pr) => Some(format!("batch split: {} first, then {}", prs(first), prs(second))),
            Kind::Landed { prs: p, tested } if p.contains(&pr) => {
                inside = false;
                Some(format!("merged{} with {}", if *tested { "" } else { " without a test of its own (CI had passed on this content)" }, prs(p)))
            }
            Kind::Left { pr: n, reason, why } if *n == pr => {
                inside = false;
                let code = serde_json::to_value(reason).ok().and_then(|v| v.as_str().map(str::to_string)).unwrap_or_default();
                Some(if why.is_empty() { format!("left the queue ({code})") } else { format!("left the queue ({code}): {why}") })
            }
            Kind::Frozen if inside => Some("merging was frozen".into()),
            Kind::Thawed if inside => Some("merging was unfrozen".into()),
            Kind::Conflict { pr: n, lands, settled, .. } if *n == pr => Some(settled_words(*lands, *settled)),
            _ => None,
        };
        if let Some(text) = text {
            out.push(Step { t: e.t, event: kind_name(&e.kind), text });
        }
    }
    out
}

/// Pull request `pr` in each queue whose log or state knows it. Pure.
pub fn stories(all: &[Files], pr: u64, batch_max: usize, now: u64) -> Vec<Story> {
    let mut out = Vec::new();
    for f in all {
        let history = story(&f.events, pr);
        let b = board(f, batch_max, now);
        let now_v = match (&b.batch, b.waiting.iter().find(|w| w.pr == pr)) {
            (Some(x), _) if x.prs.contains(&pr) => serde_json::json!({"state": "testing", "batch": x}),
            (_, Some(w)) => serde_json::to_value(w).unwrap_or(Value::Null),
            _ => Value::Null,
        };
        if !history.is_empty() || !now_v.is_null() {
            out.push(Story { queue: f.queue.clone(), now: now_v, history });
        }
    }
    out
}

fn clock(t: u64) -> String {
    std::time::UNIX_EPOCH.checked_add(std::time::Duration::from_secs(t)).map(|at| humantime::format_rfc3339_seconds(at).to_string()).unwrap_or_else(|| t.to_string())
}

/// The text of `ci-pool queue show <pr>`.
pub fn render_show(pr: u64, stories: &[Story]) -> String {
    if stories.is_empty() {
        return format!("#{pr} is in no queue here, and no event log on this machine names it (a log keeps 90 days).\n");
    }
    let mut o = String::new();
    for s in stories {
        o.push_str(&format!("#{pr} in {}\n", s.queue));
        let now = &s.now;
        let line = if now.is_null() {
            "not in the queue now".to_string()
        } else if now["state"] == "testing" {
            let b = &now["batch"];
            let eta = b["eta_secs"].as_u64().map(|e| format!(", {} left", span(e))).unwrap_or_default();
            format!("under test with {} for {}{eta}", prs(&b["prs"].as_array().map(|a| a.iter().filter_map(Value::as_u64).collect::<Vec<_>>()).unwrap_or_default()), dur(b["running_secs"].as_f64().unwrap_or(0.0)))
        } else {
            let pos = now["position"].as_u64().map(|p| format!("position {p}, ")).unwrap_or_default();
            let eta = now["eta_secs"].as_u64().map(|e| format!(", merges in {}", span(e))).unwrap_or_default();
            let what = now["waits_for"].as_str().unwrap_or("-");
            if now["state"] == "held" { format!("held: {what}") } else { format!("{pos}waits for {what}{eta}") }
        };
        o.push_str(&format!("  now: {line}\n"));
        for st in &s.history {
            o.push_str(&format!("  {}  {}\n", clock(st.t), st.text));
        }
    }
    o
}

/// The stem a queue's files are named by: `<repository>@<base>` with `/`, `\` and `:` made `_`
/// (the queue's own `state_path`; a test holds the two together).
pub fn stem(queue: &str) -> String {
    queue.replace(['/', '\\', ':'], "_")
}

/// Whether a queue named `owner/name@base` is the one asked for.
pub fn matches(queue: &str, repo: Option<&str>, branch: Option<&str>) -> bool {
    let (r, b) = queue.split_once('@').unwrap_or((queue, ""));
    repo.is_none_or(|x| x.eq_ignore_ascii_case(r)) && branch.is_none_or(|x| x == b)
}

fn read_json<T: serde::de::DeserializeOwned + Default>(p: &std::path::Path, bad: &mut usize) -> T {
    match std::fs::read_to_string(p) {
        Ok(t) => serde_json::from_str(&t).unwrap_or_else(|_| {
            *bad += 1;
            T::default()
        }),
        Err(_) => T::default(),
    }
}

/// Every queue the state directory of the merge queue knows, with what it keeps, and how many
/// files or log lines could not be read. Reads files only.
pub fn read_dir(dir: &str) -> (Vec<Files>, usize) {
    let base = std::path::Path::new(dir);
    let mut bad = 0;
    let status: Value = read_json(&base.join("status.json"), &mut bad);
    let mut names: BTreeMap<String, String> = BTreeMap::new();
    let open: Vec<Value> = read_json(&base.join("open.json"), &mut bad);
    for r in open {
        let n = format!("{}@{}", r["name"].as_str().unwrap_or(""), r["base"].as_str().unwrap_or(""));
        names.insert(stem(&n), n);
    }
    for q in status["queues"].as_array().into_iter().flatten() {
        if let Some(n) = q["name"].as_str() {
            names.insert(stem(n), n.to_string());
        }
    }
    let mut stems: Vec<String> = Vec::new();
    for e in std::fs::read_dir(base).into_iter().flatten().flatten() {
        let f = e.file_name().to_string_lossy().to_string();
        let s = match f.strip_suffix(crate::events::FILE_END).or_else(|| f.strip_suffix(".json")) {
            // The files every queue shares: the open list, the overview, the pauses and freezes and their log.
            Some(s) if !matches!(s, "open" | "status" | "holds" | "last-good") => s.to_string(),
            _ => continue,
        };
        if !stems.contains(&s) {
            stems.push(s);
        }
    }
    stems.sort();
    let mut out = Vec::new();
    for s in stems {
        let log = crate::events::path(dir, &s);
        let logged = std::path::Path::new(&log).exists();
        let (events, b) = crate::events::read_file(&log);
        bad += b;
        let queue = events.first().map(|e| e.queue.clone()).or_else(|| names.get(&s).cloned()).unwrap_or_else(|| s.clone());
        let status = status["queues"].as_array().into_iter().flatten().find(|q| q["name"].as_str() == Some(queue.as_str())).map(|q| (status["ts"].as_u64().unwrap_or(0), q["last"].as_str().unwrap_or("").to_string()));
        let state: State = read_json(&base.join(format!("{s}.json")), &mut bad);
        let mem: Memory = read_json(&base.join("surface").join(format!("{s}.json")), &mut bad);
        out.push(Files { queue, state, mem, events, logged, status, paused: None });
    }
    (out, bad)
}


#[cfg(test)]
mod tests {
    use super::*;
    use crate::events::Reason;
    use serde_json::json;

    fn ev(t: u64, kind: Kind) -> Event {
        Event { t, queue: "o/r@main".into(), kind }
    }

    fn state(v: Value) -> State {
        serde_json::from_value(v).unwrap()
    }

    /// #1 and #2 under test for five minutes, #7 and #8 in line, #9 held, a batch takes ten minutes.
    fn busy() -> Files {
        let events = vec![
            ev(100, Kind::Entered { pr: 1 }),
            ev(200, Kind::Entered { pr: 2 }),
            ev(300, Kind::Entered { pr: 7 }),
            ev(400, Kind::Entered { pr: 9 }),
            ev(500, Kind::Entered { pr: 8 }),
            ev(1000, Kind::Started { batch: "abcdef1234567".into(), prs: vec![1, 2], cap: 2, parallel: 1, retest: false }),
        ];
        let st = state(json!({"cur": {"base_sha": "b", "tip": "abcdef1234567", "prs": [1, 2], "started": 1000}, "pending": [], "shown": {"9": ["h9", "it needs an approving review"]}}));
        Files { queue: "o/r@main".into(), state: st, mem: Memory { avg_run: Some(600), ..Default::default() }, events, logged: true, status: Some((1290, "waiting for CI on [1, 2]".into())), paused: None }
    }

    #[test]
    fn a_queue_with_a_batch_and_waiting_pull_requests_reads_like_this() {
        let b = board(&busy(), 2, 1300);
        let x = b.batch.as_ref().unwrap();
        assert_eq!((x.running_secs, x.eta_secs, x.attempt), (300, Some(300), 1));
        // Two batches until #7 and #8 are in: the one under test and theirs.
        assert_eq!(b.waiting.iter().map(|w| (w.position, w.pr, w.state, w.eta_secs)).collect::<Vec<_>>(), vec![(Some(3), 7, "queued", Some(900)), (Some(4), 8, "queued", Some(900)), (None, 9, "held", None)]);
        let want = "\
o/r@main: 2 under test, 3 waiting (as of 10s ago: waiting for CI on [1, 2])
  testing #1, #2 for 5m00s, attempt 1, commit abcdef1234, about 5 min left
  waiting:
     3  #7      queued 16m40s    waits for its turn, merges in about 15 min
     4  #8      queued 13m20s    waits for its turn, merges in about 15 min
     -  #9      queued 15m00s    held: it needs an approving review
  estimate: a batch takes about 10 min on average (kept by the queue); times the batches ahead, less what the one under test has run
";
        assert_eq!(render_status(&[b.clone()], 1300), want);
        let v = serde_json::to_value(&b).unwrap();
        assert_eq!((v["waiting"][0]["eta_secs"].clone(), v["batch"]["prs"].clone(), v["average_from"].clone()), (json!(900), json!([1, 2]), json!("queue")));
    }

    #[test]
    fn the_waiting_list_names_who_opened_each_pull_request_and_its_priority() {
        let mut f = busy();
        f.state = state(json!({"cur": {"base_sha": "b", "tip": "abcdef1234567", "prs": [1, 2], "started": 1000}, "pending": [], "who": {"7": ["octo", 3000], "8": ["", 2000]}}));
        let b = board(&f, 2, 1300);
        let by = |n: u64| b.waiting.iter().find(|w| w.pr == n).map(|w| (w.author.clone(), w.priority)).unwrap();
        assert_eq!((by(7), by(8), by(9)), ((Some("octo".to_string()), Some(3000)), (None, Some(2000)), (None, None)));
        let text = render_status(&[b], 1300);
        assert!(text.contains("merges in about 15 min [octo, high (3000)]\n") && text.contains("[medium (2000)]\n"), "{text}");
    }

    #[test]
    fn a_batch_that_spans_scopes_gets_a_line_for_each_and_one_scope_gets_none() {
        let mut f = busy();
        let cur = |by: serde_json::Value| state(json!({"cur": {"base_sha": "b", "tip": "abcdef1234567", "prs": [1, 2], "started": 1000, "by_scope": by}, "pending": []}));
        f.state = cur(json!({"api": [1, 2], "web": [2]}));
        let text = render_status(&[board(&f, 2, 1300)], 1300);
        assert!(text.contains("    scope api: #1, #2\n    scope web: #2\n"), "{text}");
        f.state = cur(json!({"api": [1, 2]}));
        let b = board(&f, 2, 1300);
        assert!(b.batch.as_ref().unwrap().scopes.is_empty() && !render_status(&[b], 1300).contains("scope api"));
    }

    #[test]
    fn pull_requests_in_a_batch_that_is_still_filling_are_listed_apart_from_the_merge_order() {
        let mut f = busy();
        f.state = state(json!({"pending": [], "forming": 1100}));
        f.events.pop();
        let b = board(&f, 4, 1160);
        assert_eq!(b.forming.iter().map(|w| (w.pr, w.state, w.position)).collect::<Vec<_>>(), vec![(1, "forming", None), (2, "forming", None), (7, "forming", None), (8, "forming", None), (9, "forming", None)]);
        assert!(b.waiting.is_empty());
        let text = render_status(&[b], 1160);
        assert!(text.contains("  forming (not in the merge order yet):\n") && text.contains("#7") && text.contains("forming for 1m00s") && !text.contains("  waiting:\n"), "{text}");
        // With no batch being filled the same pull requests are in the merge order.
        f.state = state(json!({"pending": []}));
        assert!(board(&f, 4, 1160).forming.is_empty());
    }

    #[test]
    fn an_empty_queue_says_so() {
        assert_eq!(render_status(&[], 0), "Queue is empty.\n");
        let idle = Files { queue: "o/r@main".into(), logged: true, events: vec![ev(1, Kind::Entered { pr: 3 }), ev(2, Kind::Landed { prs: vec![3], tested: true })], ..Default::default() };
        let b = board(&idle, 4, 10);
        assert!(b.is_empty());
        assert_eq!(render_status(&[b], 10), "Queue is empty.\n");
    }

    #[test]
    fn without_a_landed_batch_there_is_no_estimate_and_the_text_says_so() {
        let mut f = busy();
        f.mem.avg_run = None;
        let b = board(&f, 2, 1300);
        assert_eq!((b.avg_batch_secs, b.average_from, b.waiting[0].eta_secs), (None, "none", None));
        let text = render_status(&[b], 1300);
        assert!(text.contains("     3  #7      queued 16m40s    waits for its turn\n"), "{text}");
        assert!(text.ends_with("  estimate: none yet, no batch has landed since the queue started keeping the time\n"), "{text}");
    }

    #[test]
    fn the_average_is_replayed_from_the_log_when_the_queue_keeps_none() {
        let mut f = busy();
        f.mem.avg_run = None;
        let pass = |t: u64, batch: &str| ev(t, Kind::Ended { batch: batch.into(), prs: vec![5], outcome: Outcome::Passed });
        let start = |t: u64, batch: &str| ev(t, Kind::Started { batch: batch.into(), prs: vec![5], cap: 2, parallel: 1, retest: false });
        let failed = ev(60, Kind::Ended { batch: "c".into(), prs: vec![5], outcome: Outcome::Failed });
        let mut log = vec![start(0, "a"), pass(400, "a"), start(10, "c"), failed, start(1000, "b"), pass(1800, "b")];
        log.extend(f.events);
        f.events = log;
        // 400, then 800 moves it a quarter of the way: 500. The failed batch does not count.
        assert_eq!(average_from_log(&f.events), Some(500));
        let b = board(&f, 2, 1300);
        assert_eq!((b.avg_batch_secs, b.average_from), (Some(500), "event log"));
        assert!(render_status(&[b], 1300).contains("on average (from the event log)"));
    }

    #[test]
    fn a_queue_without_an_event_log_lists_its_batch_and_the_halves_of_a_split_one() {
        let st = state(json!({"cur": {"base_sha": "b", "tip": "t1", "prs": [3], "started": 50}, "pending": [[4]]}));
        let f = Files { queue: "o/r@main".into(), state: st, mem: Memory { bisecting: [3, 4].into(), ..Default::default() }, ..Default::default() };
        let b = board(&f, 4, 110);
        assert!(b.batch.as_ref().unwrap().bisecting);
        assert_eq!(b.waiting.iter().map(|w| (w.position, w.pr, w.state)).collect::<Vec<_>>(), vec![(Some(2), 4, "waiting-for-slot")]);
        let want = "\
o/r@main: 1 under test, 1 waiting
  testing a smaller batch of a failed one #3 for 1m00s, attempt 1, commit t1
  waiting:
     2  #4      queued ?         waits for the test branch, to be tested in a smaller batch after a failure
  (no event log here: the queue writes one only with --write or in the supervisor, so pull requests not yet in a batch are not listed)
  estimate: none yet, no batch has landed since the queue started keeping the time
";
        assert_eq!(render_status(&[b], 110), want);
    }

    #[test]
    fn a_split_shows_as_a_tree_in_the_status_and_in_its_json() {
        let st = state(json!({
            "cur": {"base_sha": "b", "tip": "t1", "prs": [1, 2], "started": 50, "round": 1},
            "pending": [{"prs": [3], "round": 1}],
        }));
        let f = Files { queue: "o/r@main".into(), state: st, ..Default::default() };
        let b = board(&f, 4, 110);
        assert_eq!(b.split, vec!["round 1: [1, 2] bisecting".to_string(), "round 1: [3] waiting_for_previous_batches".to_string()]);
        let text = render_status(&[b.clone()], 110);
        assert!(text.contains("  split of a failed batch:\n    round 1: [1, 2] bisecting\n    round 1: [3] waiting_for_previous_batches\n"), "{text}");
        assert_eq!(serde_json::to_value(&b).unwrap()["split"][0], "round 1: [1, 2] bisecting");
        let plain = board(&Files { queue: "o/r@main".into(), state: state(json!({"cur": {"base_sha": "b", "tip": "t", "prs": [3], "started": 50}, "pending": []})), ..Default::default() }, 4, 110);
        assert!(plain.split.is_empty() && serde_json::to_value(&plain).unwrap().get("split").is_none(), "a batch that is not a split shows no split");
    }

    #[test]
    fn a_frozen_queue_and_a_refused_landing_are_said() {
        let st = state(json!({"cur": {"base_sha": "b", "tip": "t1", "prs": [3], "started": 0}, "pending": [], "refusal": {"why": "a rule forbids it", "tries": 2, "until": 160}}));
        let events = vec![ev(0, Kind::Entered { pr: 3 }), ev(0, Kind::Entered { pr: 5 }), ev(10, Kind::Frozen)];
        let b = board(&Files { queue: "o/r@main".into(), state: st, events, logged: true, ..Default::default() }, 4, 100);
        assert!(b.frozen);
        assert_eq!(b.batch.as_ref().unwrap().refused.as_deref(), Some("a rule forbids it (refused 2 times, asking again in 60s)"));
        // A freeze holds back the landing only: #5 is queued behind the batch under test as ever.
        assert_eq!((b.waiting[0].pr, b.waiting[0].state, b.waiting[0].position), (5, "queued", Some(2)));
        let text = render_status(&[b], 100);
        assert!(text.contains("  merging is frozen: batches are still tested, and a green one waits to land until it is unfrozen\n"), "{text}");
        assert!(text.contains("  green, but GitHub refuses to merge: a rule forbids it (refused 2 times, asking again in 60s)\n"), "{text}");
        assert!(text.contains("#5      queued 1m40s     waits for its turn"), "{text}");
    }

    fn history() -> Vec<Event> {
        vec![
            ev(0, Kind::Entered { pr: 2 }),
            ev(0, Kind::Entered { pr: 3 }),
            ev(60, Kind::Started { batch: "aaaaaaaaaaaa".into(), prs: vec![2, 3], cap: 4, parallel: 1, retest: false }),
            ev(120, Kind::Retried { batch: "aaaaaaaaaaaa".into(), prs: vec![2, 3], failed: true, attempt: 2 }),
            ev(660, Kind::Ended { batch: "aaaaaaaaaaaa".into(), prs: vec![2, 3], outcome: Outcome::Failed }),
            ev(660, Kind::Split { prs: vec![2, 3], first: vec![2], second: vec![3], sub_batches: 0 }),
            ev(700, Kind::Started { batch: "bbbbbbbbbbbb".into(), prs: vec![2], cap: 4, parallel: 1, retest: true }),
            ev(900, Kind::Frozen),
            ev(960, Kind::Thawed),
            ev(1300, Kind::Ended { batch: "bbbbbbbbbbbb".into(), prs: vec![2], outcome: Outcome::Passed }),
            ev(1300, Kind::Landed { prs: vec![2], tested: true }),
            ev(1400, Kind::Left { pr: 3, reason: Reason::CiFailed, why: "CI failed on the merged result".into() }),
            ev(1500, Kind::Frozen),
        ]
    }

    #[test]
    fn one_pull_request_history_reads_like_this() {
        let f = Files { queue: "o/r@main".into(), events: history(), logged: true, ..Default::default() };
        let s = stories(&[f], 2, 2, 2000);
        assert_eq!(s.len(), 1);
        assert!(s[0].now.is_null());
        let want = "\
#2 in o/r@main
  now: not in the queue now
  1970-01-01T00:00:00Z  entered the queue (seen with the label)
  1970-01-01T00:01:00Z  batch #2, #3 started, commit aaaaaaaaaa
  1970-01-01T00:02:00Z  failed jobs run again (attempt 2)
  1970-01-01T00:11:00Z  its batch ended after 10m00s: failed
  1970-01-01T00:11:00Z  batch split: #2 first, then #3
  1970-01-01T00:11:40Z  smaller batch #2 started, commit bbbbbbbbbb
  1970-01-01T00:15:00Z  merging was frozen
  1970-01-01T00:16:00Z  merging was unfrozen
  1970-01-01T00:21:40Z  its batch ended after 10m00s: passed
  1970-01-01T00:21:40Z  merged with #2
";
        assert_eq!(render_show(2, &s), want);
        // A pull request that left says why, with the code a script reads; a freeze after it
        // left is not its own.
        let three = story(&history(), 3);
        assert_eq!(three.last().map(|x| (x.event, x.text.as_str())), Some(("left", "left the queue (ci_failed): CI failed on the merged result")));
        assert_eq!(serde_json::to_value(&three[0]).unwrap(), json!({"t": 0, "event": "entered", "text": "entered the queue (seen with the label)"}));
    }

    #[test]
    fn show_says_where_a_pull_request_stands_now_and_when_no_queue_knows_it() {
        let s = stories(&[busy()], 7, 2, 1300);
        assert_eq!(s[0].now["position"], json!(3));
        assert!(render_show(7, &s).starts_with("#7 in o/r@main\n  now: position 3, waits for its turn, merges in about 15 min\n  1970-01-01T00:05:00Z  entered the queue"), "{}", render_show(7, &s));
        let s = stories(&[busy()], 1, 2, 1300);
        assert!(render_show(1, &s).contains("  now: under test with #1, #2 for 5m00s, about 5 min left\n"), "{}", render_show(1, &s));
        let s = stories(&[busy()], 9, 2, 1300);
        assert!(render_show(9, &s).contains("  now: held: it needs an approving review\n"));
        assert!(stories(&[busy()], 42, 2, 1300).is_empty());
        assert_eq!(render_show(42, &[]), "#42 is in no queue here, and no event log on this machine names it (a log keeps 90 days).\n");
    }

    #[test]
    fn the_stem_is_the_one_the_queue_writes_and_filters_take_repository_and_branch() {
        assert_eq!(format!("d/{}.json", stem("o/r@rel/1")), crate::state_path("d", "o/r", "rel/1"));
        assert!(matches("O/R@main", Some("o/r"), None) && matches("o/r@main", None, Some("main")) && matches("o/r@main", None, None));
        assert!(!matches("o/r@main", Some("o/s"), None) && !matches("o/r@rel/1", None, Some("main")));
    }

    #[test]
    fn the_files_of_a_state_directory_are_found_by_queue() {
        let dir = std::env::temp_dir().join(format!("merge-queue-views-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("surface")).unwrap();
        let d = dir.to_str().unwrap();
        std::fs::write(dir.join("o_r@rel_1.json"), json!({"cur": {"base_sha": "b", "tip": "t", "prs": [4], "started": 5}, "pending": []}).to_string()).unwrap();
        std::fs::write(dir.join("surface/o_r@rel_1.json"), json!({"prs": {}, "avg_run": 300}).to_string()).unwrap();
        std::fs::write(dir.join("open.json"), json!([{"name": "o/r", "base": "rel/1"}]).to_string()).unwrap();
        std::fs::write(dir.join("status.json"), json!({"ts": 9, "queues": [{"name": "o/r@rel/1", "last": "testing [4]"}]}).to_string()).unwrap();
        crate::events::append(&crate::events::path(d, "o_s@main"), &[Event { t: 1, queue: "o/s@main".into(), kind: Kind::Entered { pr: 8 } }], 1).unwrap();
        std::fs::write(dir.join("o_s@main.events.jsonl.tmp"), "x").unwrap();
        let (all, bad) = read_dir(d);
        assert_eq!(bad, 0);
        assert_eq!(all.iter().map(|f| (f.queue.as_str(), f.logged)).collect::<Vec<_>>(), vec![("o/r@rel/1", false), ("o/s@main", true)]);
        assert_eq!((all[0].state.cur.as_ref().map(|b| b.prs.clone()), all[0].mem.avg_run, all[0].status.clone()), (Some(vec![4]), Some(300), Some((9, "testing [4]".to_string()))));
        assert_eq!(board(&all[1], 4, 10).waiting[0].pr, 8);
        std::fs::write(dir.join("o_r@rel_1.json"), "not json").unwrap();
        assert_eq!(read_dir(d).1, 1);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
