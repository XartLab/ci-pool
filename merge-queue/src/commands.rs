//! Comment commands: `@<bot> queue`, `dequeue`, `requeue`, `refresh`, `update`, `rebase`,
//! `squash [format]`, `backport <branch>...`, `copy <branch>...`. Three pure parts: reading a
//! comment into a command (`parse`), deciding who may run it (`allowed`) and what it does to the
//! queue's state (`decide`), and the memory that makes a comment run once (`Memory`). Reading
//! comments from GitHub and answering them is `gh/actions_io.rs`.
pub use crate::owed::{backoff, settle, settle_cmd, CmdOwed, Out, Owed, Settled, OWED_TRIES};
pub use queue_settings::Perm;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Order {
    Queue,
    Dequeue,
    Requeue,
    Refresh,
    Update,
    Rebase,
    /// `all-commits` (default), `first-commit` or `title+body`; empty: the default.
    Squash(String),
    Backport(Vec<String>),
    Copy(Vec<String>),
}

impl Order {
    pub fn name(&self) -> &'static str {
        match self {
            Order::Queue => "queue",
            Order::Dequeue => "dequeue",
            Order::Requeue => "requeue",
            Order::Refresh => "refresh",
            Order::Update => "update",
            Order::Rebase => "rebase",
            Order::Squash(_) => "squash",
            Order::Backport(_) => "backport",
            Order::Copy(_) => "copy",
        }
    }

    /// The command as it was written, for the log and for a command that waits.
    pub fn text(&self) -> String {
        match self {
            Order::Squash(f) if !f.is_empty() => format!("squash {f}"),
            Order::Backport(b) | Order::Copy(b) => format!("{} {}", self.name(), b.join(" ")),
            _ => self.name().to_string(),
        }
    }
}

pub const NAMES: [&str; 9] = ["queue", "dequeue", "requeue", "refresh", "update", "rebase", "squash", "backport", "copy"];

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Parsed {
    /// The comment does not start with the bot's name.
    NotACommand,
    Order(Order),
    /// Addressed to the bot, but not a command it knows (what was written is not kept).
    Unknown,
    /// A known command written wrongly.
    Bad(String, String),
}

/// A comment's first line is `@<name> <command> [arguments]`: the name in any case, one space,
/// the command in any case, arguments on the same line. `names` are the names it answers to. A
/// line indented four spaces or a tab is a code block, not a command. Nothing the author wrote
/// is carried into the result except the arguments of a command that takes them.
pub fn parse(body: &str, names: &[String]) -> Parsed {
    let line = body.lines().find(|l| !l.trim().is_empty()).unwrap_or("").trim_end();
    let indent = line.len() - line.trim_start().len();
    if indent >= 4 || line.starts_with('\t') || line.trim_start().starts_with('\t') {
        return Parsed::NotACommand;
    }
    let Some(rest) = line.trim_start().strip_prefix('@') else { return Parsed::NotACommand };
    let (who, rest) = rest.split_once(' ').unwrap_or((rest, ""));
    if !names.iter().any(|n| !n.is_empty() && n.eq_ignore_ascii_case(who)) {
        return Parsed::NotACommand;
    }
    let mut words = rest.split_whitespace();
    let name = words.next().unwrap_or("").to_lowercase();
    let args: Vec<String> = words.map(str::to_string).collect();
    let none = |c: Order, n: &str| if args.is_empty() { Parsed::Order(c) } else { Parsed::Bad(n.to_string(), format!("`{n}` takes no argument")) };
    match name.as_str() {
        "queue" => none(Order::Queue, "queue"),
        "dequeue" => none(Order::Dequeue, "dequeue"),
        "requeue" => none(Order::Requeue, "requeue"),
        "refresh" => none(Order::Refresh, "refresh"),
        "update" => none(Order::Update, "update"),
        "rebase" => none(Order::Rebase, "rebase"),
        "squash" => match args.as_slice() {
            [] => Parsed::Order(Order::Squash(String::new())),
            [f] if ["all-commits", "first-commit", "title+body"].contains(&f.as_str()) => Parsed::Order(Order::Squash(f.clone())),
            _ => Parsed::Bad("squash".into(), "`squash` takes one of all-commits, first-commit, title+body".into()),
        },
        "backport" | "copy" if args.is_empty() => Parsed::Bad(NAMES.iter().find(|n| **n == name).copied().unwrap_or("backport").to_string(), format!("`{name}` needs at least one branch")),
        "backport" | "copy" if args.len() > crate::actions::MAX_TARGET_ARGS => Parsed::Bad(name.clone(), format!("`{name}` takes at most {} branches or patterns", crate::actions::MAX_TARGET_ARGS)),
        "backport" => Parsed::Order(Order::Backport(args)),
        "copy" => Parsed::Order(Order::Copy(args)),
        _ => Parsed::Unknown,
    }
}

/// The reply to a command that is not one: what there is. What was written is not echoed.
pub fn unknown_reply() -> String {
    format!("Unknown command. The commands are: {}.", NAMES.iter().map(|n| format!("`{n}`")).collect::<Vec<_>>().join(", "))
}

/// Who is asking.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Who {
    pub login: String,
    pub perm: Perm,
    /// The author of a pull request that comes from a fork, commenting on it.
    pub fork_author: bool,
}

/// The restrictions from the settings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Restrict {
    pub min: String,
    pub per: BTreeMap<String, String>,
    pub fork_author: Vec<String>,
}

impl Restrict {
    pub fn of(s: &queue_settings::Settings) -> Restrict {
        Restrict { min: s.commands_permission.clone(), per: s.command_permissions.clone(), fork_author: s.fork_author_commands.clone() }
    }
}

impl Restrict {
    /// Whether a ticked check box may run `cmd`. GitHub does not say who ticked it, only that
    /// they could edit the comment, which takes write access: so a box runs a command that needs
    /// no more than that, and never one set stricter.
    pub fn box_ok(&self, cmd: &str) -> bool {
        let level = self.per.get(cmd).unwrap_or(&self.min);
        level.eq_ignore_ascii_case("anyone") || Perm::parse(level).is_some_and(|p| p <= Perm::Write)
    }
}

/// Whether `who` may run `cmd`: the lowest permission set for that command (or the general
/// one), `anyone` for no limit. The author of a fork's pull request, commenting on it, may run
/// only the commands of `fork_author_commands`, whatever access their account has. The reason is the reply.
pub fn allowed(cmd: &str, who: &Who, r: &Restrict) -> Result<(), String> {
    if who.fork_author {
        if r.fork_author.iter().any(|c| c == cmd) {
            return Ok(());
        }
        let list = if r.fork_author.is_empty() { "no command".to_string() } else { r.fork_author.iter().map(|c| format!("`{c}`")).collect::<Vec<_>>().join(", ") };
        return Err(format!("@{} wrote this pull request from a fork and may run only {list} on it, whatever access the account has; `{cmd}` is not among them", who.login));
    }
    let level = r.per.get(cmd).unwrap_or(&r.min);
    if level.eq_ignore_ascii_case("anyone") {
        return Ok(());
    }
    let Some(min) = Perm::parse(level) else { return Err(format!("the setting for `{cmd}` is `{level}`, which is not a permission; nobody may run it until it is fixed")) };
    if who.perm >= min {
        return Ok(());
    }
    Err(format!("@{} may not run `{cmd}`: it needs `{}` permission on the repository, and the account has `{}`", who.login, min.word(), who.perm.word()))
}

/// What the queue's side of the pull request looks like.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct View {
    pub open: bool,
    pub draft: bool,
    pub merged: bool,
    /// Carries the queue's label.
    pub queued: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Step {
    /// Put the queue label on.
    Enqueue,
    /// Take the queue label off.
    Dequeue,
    /// Look at the pull request again now.
    Refresh,
    /// A workflow action by its name (`update`, `rebase`, `squash`).
    Run(&'static str),
    /// `backport` or `copy` to these branches.
    Pick(&'static str, Vec<String>),
    /// Keep the command until the pull request is merged, then run it.
    Wait,
    Nothing,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Decision {
    pub step: Step,
    /// Said back when the step is not simply "done".
    pub reply: Option<String>,
}

fn d(step: Step, reply: Option<&str>) -> Decision {
    Decision { step, reply: reply.map(str::to_string) }
}

/// What a command does to the queue's state. `queue` and `dequeue` do what adding and removing
/// the label do; the rest run an action or wait for the merge.
pub fn decide(c: &Order, v: &View) -> Decision {
    match c {
        Order::Queue | Order::Requeue => {
            if !v.open {
                d(Step::Nothing, Some("The pull request is not open: nothing was queued."))
            } else if v.draft {
                d(Step::Nothing, Some("A draft pull request is not queued: mark it ready for review first."))
            } else if v.queued {
                d(Step::Nothing, Some("The pull request is already in the queue."))
            } else {
                d(Step::Enqueue, None)
            }
        }
        Order::Dequeue => {
            if v.queued { d(Step::Dequeue, None) } else { d(Step::Nothing, Some("The pull request is not in the queue.")) }
        }
        Order::Refresh => d(Step::Refresh, None),
        Order::Update => d(Step::Run("update"), None),
        Order::Rebase => d(Step::Run("rebase"), None),
        Order::Squash(_) => d(Step::Run("squash"), None),
        Order::Backport(b) => {
            if v.merged { d(Step::Pick("backport", b.clone()), None) } else { d(Step::Wait, Some("The backport waits for the pull request to be merged.")) }
        }
        Order::Copy(b) => d(Step::Pick("copy", b.clone()), None),
    }
}

/// The commands that put a pull request in the queue or take it out.
pub fn orders_the_queue(name: &str) -> bool {
    matches!(name, "queue" | "requeue" | "dequeue")
}

/// Whether the events of a pull request show that `account` put the queue label on (`add`) or took it
/// off at or after `since` (an RFC 3339 time, GitHub's own: the creation of the comment that asked).
/// What tells a command that was stopped in the middle whether its label request went through.
pub fn label_event_by(events: &[serde_json::Value], label: &str, account: &str, add: bool, since: &str) -> bool {
    let kind = if add { "labeled" } else { "unlabeled" };
    events.iter().any(|e| {
        e["event"] == kind
            && e["label"]["name"].as_str().is_some_and(|l| l.eq_ignore_ascii_case(label))
            && e["actor"]["login"].as_str().is_some_and(|a| !account.is_empty() && (a.eq_ignore_ascii_case(account) || a.strip_suffix("[bot]").is_some_and(|b| b.eq_ignore_ascii_case(account))))
            && e["created_at"].as_str().is_some_and(|t| t >= since)
    })
}

/// What a `dequeue` also cancels: commands kept for after the merge.
pub fn cancels_waiting(c: &Order) -> bool {
    matches!(c, Order::Dequeue)
}

/// What the commands remember per repository (a file in the state directory). Every field may be
/// missing from a file written by an older version.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Memory {
    /// The newest comment of the repository seen. Comments up to it are never run.
    pub watermark: u64,
    /// Comments updated before this (an RFC 3339 time) were seen; empty: the repository was never looked at.
    pub since: String,
    /// The comment with the check boxes on each pull request, and whether it shows `Requeue`.
    pub controls: BTreeMap<u64, (u64, bool)>,
    /// The `updated_at` of each controls comment as it was when its tick was taken (kept owed in `cmds`): the
    /// same ticked text, listed again, is not a second tick.
    pub ticked: BTreeMap<u64, String>,
    /// The last comment of each pull request that was handled.
    pub done: BTreeMap<u64, u64>,
    /// Comments (and their pull request) dealt with ahead of an older one of the same pull request that was held
    /// for want of room for its answer: not run again, and gone when `done` passes them.
    pub ahead: BTreeMap<u64, u64>,
    /// The oldest comment held in this pass, per pull request (not kept).
    #[serde(skip)]
    pub held_low: BTreeMap<u64, u64>,
    /// Commands kept until their pull request merges: pull request, then (comment, command text, author).
    pub waiting: BTreeMap<u64, Vec<(u64, String, String)>>,
    /// The head a pull request had when a command queued it: a push after that takes it out.
    pub queued_head: BTreeMap<u64, String>,
    /// What the fixed switches saw of each open pull request at the last look.
    pub snaps: BTreeMap<u64, crate::switches::Snap>,
    /// Observed transitions that cannot be inferred from current labels or merge state alone.
    pub replay: BTreeMap<u64, Vec<crate::switches::Event>>,
    /// The switches have looked once: before that they only note the state.
    pub switches_ready: bool,
    /// The newest comment of each pull request whose `queue`, `requeue` or `dequeue` was obeyed: an
    /// older one of these is never obeyed after it.
    pub obeyed: BTreeMap<u64, u64>,
    /// Commands given and not yet run to the end, by the comment that gave them.
    pub cmds: BTreeMap<u64, CmdOwed>,
    /// Replies and reactions still to be written, oldest first.
    pub outbox: Vec<Out>,
    /// Counter for the firings of the switches (never goes back: it starts above the clock).
    pub seq: u64,
    /// Times of the writes of the last hour (the budget survives a restart).
    pub writes: Vec<u64>,
    /// GitHub asked for a pause: no write before this time (seconds).
    pub paused_until: u64,
    /// The commands each person has had run in the last ten minutes (their allowance).
    pub given: BTreeMap<String, crate::owed::Given>,
    /// Times of the acknowledgements (reactions) among those writes: they have half the budget.
    pub ack_writes: Vec<u64>,
    /// Pull requests whose report comment has lines not yet written.
    pub report_due: Vec<u64>,
    /// Pull requests the queue stopped on a panic at, with the head they had: skipped until the head moves.
    pub skipped: BTreeMap<u64, String>,
    /// When the memory last said, in words, that it was full (`owed::CMDS_MAX`): once a window.
    pub cap_said: u64,
    /// The account of the token, once it was read from GitHub: kept so a later failing `/user` does not
    /// leave the queue unable to tell its own comments from others'.
    pub login: String,
    /// Commits a `copy` or `backport` made for a branch and has not yet turned into a branch and a
    /// pull request, by what they are made from: a try that a limit stopped half way goes on from
    /// them instead of making them again (at most `MADE_KEPT`, the oldest out).
    pub made: BTreeMap<String, String>,
    /// Refs the queue made to keep the old head of a squashed pull request, with the time made.
    pub backups: Vec<(String, u64)>,
    /// The refs under `refs/ci-pool/squashed/` are to be listed: the memory was lost, or a squash is about to be made.
    pub relist: bool,
    /// When the refs under `refs/ci-pool/squashed/` were last listed.
    pub backups_listed: u64,
    /// Pull requests whose report comment may have been posted by a try whose answer was lost, and when.
    pub report_sending: BTreeMap<u64, u64>,
    /// How many times a comment was put off because GitHub could not be read.
    pub retries: BTreeMap<u64, u32>,
    /// The newest `updated_at` of the pull requests seen: the next look reads the listing sorted by
    /// update time only down to this.
    pub feed_upto: String,
    /// Pull requests whose conflict state GitHub had not worked out, and how often they were asked.
    pub recheck: BTreeMap<u64, u32>,
    /// Events the switches saw and whose actions are still owed, per pull request. An event
    /// leaves only when each action is done or failed for good.
    pub owed: BTreeMap<u64, Owed>,
    /// The comment each pull request has that lists what the switches did, and its lines.
    pub reports: BTreeMap<u64, (u64, Vec<String>)>,
    /// Pull requests read in the overlap of the last look, with the `updated_at` they were dealt with at.
    pub seen: BTreeMap<u64, String>,
    /// Passes a pull request has failed to be dealt with.
    pub stuck: BTreeMap<u64, u32>,
    /// The commit of each base branch at the last look.
    pub bases: BTreeMap<String, String>,
    /// Queued pull requests whose conflict state is read again (the base moved), a few a pass.
    pub scan: Vec<u64>,
    /// What the switches gave up on, newest last (at most 50): `doctor` says them.
    pub gave_up: Vec<String>,
}

/// Passes before a pull request that cannot be dealt with is set aside.
pub const STUCK_PASSES: u32 = 5;
/// Seconds a listing is read back from the newest time seen, for what GitHub shows late.
pub const OVERLAP: u64 = 60;

/// Seconds since 1970 of `2026-01-02T03:04:05Z`.
pub fn epoch(ts: &str) -> Option<i64> {
    if ts.len() < 20 {
        return None;
    }
    let num = |a: usize, z: usize| ts.get(a..z).and_then(|x| x.parse::<i64>().ok());
    let (y, mo, d, h, mi, s) = (num(0, 4)?, num(5, 7)?, num(8, 10)?, num(11, 13)?, num(14, 16)?, num(17, 19)?);
    let (y2, m2) = if mo <= 2 { (y - 1, mo + 9) } else { (y, mo - 3) };
    let era = y2.div_euclid(400);
    let yoe = y2 - era * 400;
    let doy = (153 * m2 + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    Some((era * 146097 + doe - 719468) * 86400 + h * 3600 + mi * 60 + s)
}

/// `2026-01-02T03:04:05Z` for seconds since 1970.
pub fn rfc(t: i64) -> String {
    let (dd, rem) = (t.div_euclid(86400), t.rem_euclid(86400));
    let z = dd + 719468;
    let era = z.div_euclid(146097);
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!("{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z", rem / 3600, rem % 3600 / 60, rem % 60)
}

/// `ts` moved back by `secs`; empty when it is not a time.
pub fn minus_secs(ts: &str, secs: u64) -> String {
    epoch(ts).map(|t| rfc(t - secs as i64)).unwrap_or_default()
}

/// Where to start reading comments again when the memory of a repository was lost: the time and
/// the comment of the last command the log has for it (what was handled before is not run again).
pub fn recover_point(log: &str, repo: &str) -> Option<(u64, u64)> {
    log.lines().filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok()).filter(|v| v["repo"] == repo).filter_map(|v| Some((v["ts"].as_u64()?, v["comment_id"].as_u64().unwrap_or(0)))).max_by_key(|(t, _)| *t)
}

/// How often a comment is tried again when GitHub cannot be read, before it gets an answer that says so.
pub const RETRIES: u32 = 3;

impl Memory {
    /// The first thing of a pass over a repository. A repository never looked at starts from now
    /// (a dry run, which saves nothing, looks back to `dry_since` to have something to show).
    /// Returns whether the comments found are to be ignored: the first real look.
    pub fn begin(&mut self, now: &str, dry_since: &str, write: bool) -> bool {
        if !write {
            // A preview is a read of the last day that changes nothing: it does not take the live cursor, so
            // what a writing pass handled earlier is shown too (nothing of this memory is saved).
            self.since = dry_since.to_string();
            self.watermark = 0;
            self.done.clear();
            self.ahead.clear();
            return false;
        }
        if !self.since.is_empty() {
            return false;
        }
        self.since = now.to_string();
        true
    }

    /// Comments of `list` (id, pull request) that are new: above the watermark and above what the
    /// pull request already handled, oldest first. `ignore`: the first real look, nothing runs.
    pub fn fresh(&self, list: &[(u64, u64)], ignore: bool) -> Vec<(u64, u64)> {
        if ignore {
            return Vec::new();
        }
        let mut v: Vec<(u64, u64)> = list.iter().copied().filter(|(id, pr)| *id > self.watermark && *id > self.done.get(pr).copied().unwrap_or(0) && !self.ahead.contains_key(id)).collect();
        v.sort();
        v
    }

    /// The result of a command, as a comment, kept until it is written. `cause` is the comment
    /// that asked (`c<id>`): it makes the marker, which is the same after a lost memory file, and
    /// a command has at most one result comment. An answer once made is never dropped: what comes in
    /// is limited where comments are taken up (`answer_room`), not here.
    pub fn say(&mut self, pr: u64, cause: &str, text: &str) {
        let key = format!("{cause}.{}", crate::owed::digest(text));
        if self.outbox.iter().any(|o| o.key == key) {
            return;
        }
        self.outbox.push(Out { key, pr, text: text.to_string(), ..Default::default() });
    }

    /// A reaction to write on a comment.
    pub fn react(&mut self, pr: u64, id: u64, content: &str) {
        let key = format!("react.{id}.{content}");
        if self.outbox.iter().any(|o| o.key == key) {
            return;
        }
        self.outbox.push(Out { key, pr, react: id, text: content.to_string(), ..Default::default() });
    }

    /// Whether a comment that is to be answered may be taken up: the answers waiting are under
    /// `OUTBOX_MAX`, or, for a `dequeue` (the stop button), under that and `OUTBOX_STOP_RESERVE` more.
    pub fn answer_room(&self, stop: bool) -> bool {
        self.outbox.len() < crate::owed::OUTBOX_MAX + if stop { crate::owed::OUTBOX_STOP_RESERVE } else { 0 }
    }

    /// `mark_stop` when `cmd` is a `dequeue`.
    pub fn stop_answered(&mut self, cmd: &Order, id: u64) {
        if *cmd == Order::Dequeue {
            self.mark_stop(id);
        }
    }

    /// The answers to comment `id` (a stop's) are written before every other.
    pub fn mark_stop(&mut self, id: u64) {
        let (c, r) = (format!("c{id}."), format!("react.{id}."));
        for o in self.outbox.iter_mut().filter(|o| o.key.starts_with(&c) || o.key.starts_with(&r)) {
            o.stop = true;
        }
    }

    /// Whether `id`, a `queue` or `requeue` owed on `pr`, was overtaken by a newer command of the
    /// same pull request: one of these was obeyed after it, or a newer `dequeue` is owed (a stop that
    /// had to wait is still newer). Commands of one pull request count in the order of their comments.
    pub fn overtaken(&self, id: u64, pr: u64) -> bool {
        self.obeyed.get(&pr).is_some_and(|o| *o > id) || self.cmds.iter().any(|(i, c)| c.pr == pr && *i > id && c.text.split_whitespace().next() == Some("dequeue"))
    }

    /// `queue`, `requeue` or `dequeue` of comment `id` was obeyed on `pr`.
    pub fn obey(&mut self, id: u64, pr: u64) {
        let e = self.obeyed.entry(pr).or_insert(0);
        *e = (*e).max(id);
        while self.obeyed.len() > 1000 {
            let lowest = *self.obeyed.keys().next().unwrap_or(&0);
            self.obeyed.remove(&lowest);
        }
    }

    /// Comment `id` of `pr` is dealt with. While an older comment of the pull request is held (`held_low`: no room
    /// for its answer), the cursor of the pull request does not pass it: this one is kept apart (`ahead`).
    pub fn handled(&mut self, id: u64, pr: u64) {
        self.retries.remove(&id);
        if self.held_low.get(&pr).is_some_and(|low| *low < id) {
            self.ahead.insert(id, pr);
            return;
        }
        let e = self.done.entry(pr).or_insert(0);
        *e = (*e).max(id);
        let at = *e;
        self.ahead.retain(|i, p| !(*p == pr && *i <= at));
    }

    /// A comment of `pr` was held for want of room for its answer: nothing after it on the pull request moves the
    /// cursor of the pull request past it in this pass.
    pub fn hold(&mut self, id: u64, pr: u64) {
        let low = self.held_low.entry(pr).or_insert(id);
        *low = (*low).min(id);
    }

    /// Everything up to this comment is dealt with: set at the end of a pass that put nothing off
    /// (a comment put off has a lower number than ones handled after it).
    pub fn advance(&mut self, id: u64) {
        self.watermark = self.watermark.max(id);
    }

    /// A comment that could not be run because GitHub could not be read: true when it has been
    /// put off often enough and gets its answer now.
    pub fn put_off(&mut self, id: u64) -> bool {
        while self.retries.len() >= crate::owed::RETRIES_MAX && !self.retries.contains_key(&id) {
            let Some(first) = self.retries.keys().next().copied() else { break };
            self.retries.remove(&first);
        }
        let n = self.retries.entry(id).or_insert(0);
        *n += 1;
        *n >= RETRIES
    }

    /// Keep a command until its pull request merges. `Ok(false)` when the same command (same name, same
    /// targets) is kept already; `Err` (in words) when the pull request, or the repository, keeps as many as it may.
    pub fn wait(&mut self, pr: u64, id: u64, text: &str, by: &str) -> Result<bool, String> {
        let key = |t: &str| {
            let mut w: Vec<&str> = t.split_whitespace().collect();
            let name = if w.is_empty() { "" } else { w.remove(0) };
            w.sort_unstable();
            w.dedup();
            format!("{name} {}", w.join(" "))
        };
        if self.waiting.get(&pr).is_some_and(|l| l.iter().any(|(_, t, _)| key(t) == key(text))) {
            return Ok(false);
        }
        let (here, all) = (self.waiting.get(&pr).map_or(0, Vec::len), self.waiting_count());
        if here >= crate::owed::WAITING_PER_PR {
            return Err(format!("this pull request already has {here} commands waiting for its merge, the most it keeps"));
        }
        if all >= crate::owed::WAITING_MAX {
            return Err(format!("{all} commands wait for a merge in this repository, the most it keeps"));
        }
        self.waiting.entry(pr).or_default().push((id, text.to_string(), by.to_string()));
        Ok(true)
    }

    /// Commands kept for a merge, in all.
    pub fn waiting_count(&self) -> usize {
        self.waiting.values().map(Vec::len).sum()
    }

    /// Forget what is kept for pull requests known to be closed. A pull request with a command
    /// waiting is not forgotten here: the waiting command is served or dropped first. What was
    /// handled per pull request stays (a comment edited later must not run again), at most 1000.
    pub fn forget_closed(&mut self, closed: &[u64]) {
        let gone = |p: &u64, w: &BTreeMap<u64, Vec<(u64, String, String)>>| closed.contains(p) && !w.contains_key(p) && !self.owed.contains_key(p);
        let w = self.waiting.clone();
        while self.done.len() > 1000 {
            let lowest = *self.done.keys().next().unwrap_or(&0);
            self.done.remove(&lowest);
        }
        self.controls.retain(|p, _| !gone(p, &w));
        self.obeyed.retain(|p, _| !gone(p, &w));
        self.ahead.retain(|_, p| !gone(p, &w));
        let boxes: std::collections::BTreeSet<u64> = self.controls.values().map(|c| c.0).collect();
        self.ticked.retain(|id, _| boxes.contains(id) || self.cmds.contains_key(id));
        self.queued_head.retain(|p, _| !gone(p, &w));
        // A landed pull request's snapshot stays (at most `MERGED_SNAPS_MAX`, evicted by the switch pass):
        // a backport label put on it after it landed is still seen.
        self.snaps.retain(|p, s| !gone(p, &w) || s.merged);
        // Retain terminal transitions after the open snapshot goes away, including failed landings.
        let mut excess = self.replay.len().saturating_sub(self.snaps.len() + 1000);
        if excess > 0 {
            self.replay.retain(|p, _| {
                if excess == 0 || self.snaps.contains_key(p) || self.owed.contains_key(p) { return true; }
                excess -= 1;
                false
            });
        }
        self.recheck.retain(|p, _| !closed.contains(p));
        // A pull request that still owes something, or whose report is yet to be edited, stays.
        self.reports.retain(|p, _| self.owed.contains_key(p) || self.report_due.contains(p) || !closed.contains(p));
        self.scan.retain(|p| !closed.contains(p));
        while self.reports.len() > 200 {
            let lowest = *self.reports.keys().next().unwrap_or(&0);
            self.reports.remove(&lowest);
        }
    }

    /// The switches were turned off: when they are turned on again they start from a fresh look.
    pub fn reset_switches(&mut self) {
        self.snaps.clear();
        self.replay.clear();
        self.recheck.clear();
        self.switches_ready = false;
    }
}

/// One page of a listing sorted by `updated_at`, newest first: the entries changed at or after
/// `upto`, and whether the listing can stop here (an entry older than `upto` was met). An empty
/// `upto` keeps everything and never stops.
pub fn changed_since(page: Vec<serde_json::Value>, upto: &str) -> (Vec<serde_json::Value>, bool) {
    let old = |p: &serde_json::Value| !upto.is_empty() && p["updated_at"].as_str().is_some_and(|u| u < upto);
    let stop = page.iter().any(old);
    (page.into_iter().filter(|p| !old(p)).collect(), stop)
}

pub const CONTROLS_MARK: &str = "<!-- ci-pool:controls -->";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Control {
    Queue,
    Requeue,
}

/// The comment with the check boxes. The second one shows only once the pull request left the
/// queue without merging.
pub fn controls_body(left_unmerged: bool) -> String {
    let mut s = format!("{CONTROLS_MARK}\n- [ ] Queue this pull request once it meets the queue conditions\n");
    if left_unmerged {
        s.push_str("- [ ] Requeue this pull request\n");
    }
    s
}

/// Which box of a controls comment is ticked.
pub fn ticked(body: &str) -> Option<Control> {
    if !body.contains(CONTROLS_MARK) {
        return None;
    }
    body.lines().find_map(|l| {
        let l = l.trim().to_lowercase();
        let on = l.starts_with("- [x]");
        match (on, l.contains("requeue this pull request"), l.contains("queue this pull request once")) {
            (true, true, _) => Some(Control::Requeue),
            (true, false, true) => Some(Control::Queue),
            _ => None,
        }
    })
}

/// One line of the command log (`commands.log` in the state directory, one JSON object a line).
#[allow(clippy::too_many_arguments)]
pub fn log_line(ts: u64, repo: &str, pr: u64, cmd: &str, trigger: &str, by: &str, comment: u64, author: &str, ran: bool) -> String {
    let kind = match cmd {
        "queue" | "requeue" | "dequeue" => format!("command.{cmd}"),
        _ => "command".to_string(),
    };
    serde_json::json!({"ts": ts, "kind": kind, "repo": repo, "pr": pr, "command": cmd, "command_trigger": trigger, "requested_by": by, "author": author, "comment_id": comment, "ran": ran}).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names() -> Vec<String> {
        vec!["ci-pool".into()]
    }
    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| x.to_string()).collect()
    }

    #[test]
    fn a_backport_or_copy_names_at_most_the_most_branches_and_patterns() {
        let most = crate::actions::MAX_TARGET_ARGS;
        for name in ["backport", "copy"] {
            let with = |n: usize| format!("@ci-pool {name} {}", (0..n).map(|i| format!("b{i}")).collect::<Vec<_>>().join(" "));
            assert!(matches!(parse(&with(most), &names()), Parsed::Order(_)), "{most} are taken");
            assert!(matches!(parse(&with(most + 1), &names()), Parsed::Bad(..)), "{} are refused", most + 1);
        }
    }

    #[test]
    fn a_command_is_the_first_line_name_then_command_then_arguments() {
        assert_eq!(parse("@ci-pool queue", &names()), Parsed::Order(Order::Queue));
        assert_eq!(parse("  @CI-Pool  REBASE\nmore text", &names()), Parsed::Order(Order::Rebase));
        assert_eq!(parse("@ci-pool squash first-commit", &names()), Parsed::Order(Order::Squash("first-commit".into())));
        assert_eq!(parse("@ci-pool backport release/1 release/2", &names()), Parsed::Order(Order::Backport(s(&["release/1", "release/2"]))));
        assert_eq!(parse("@ci-pool copy main", &names()), Parsed::Order(Order::Copy(s(&["main"]))));
        assert_eq!(parse("hello\n@ci-pool queue", &names()), Parsed::NotACommand);
        assert_eq!(parse("@someone queue", &names()), Parsed::NotACommand);
        assert_eq!(parse("@ci-pool", &names()), Parsed::Unknown);
        assert_eq!(parse("@ci-pool merge", &names()), Parsed::Unknown);
        assert!(matches!(parse("@ci-pool queue now", &names()), Parsed::Bad(n, _) if n == "queue"));
        assert!(matches!(parse("@ci-pool backport", &names()), Parsed::Bad(..)));
        assert!(matches!(parse("@ci-pool squash weird", &names()), Parsed::Bad(..)));
        assert_eq!(parse("@a queue", &s(&["a", "b"])), Parsed::Order(Order::Queue));
        assert_eq!(parse("@ queue", &[String::new()]), Parsed::NotACommand);
        assert!(unknown_reply().contains("`backport`") && !unknown_reply().contains("merge"));
        assert_eq!(Order::Backport(s(&["x", "y"])).text(), "backport x y");
    }

    #[test]
    fn what_the_author_wrote_is_never_carried_into_an_answer_and_code_blocks_are_not_commands() {
        let bad = parse("@ci-pool queue <script>alert(1)</script>", &names());
        assert!(matches!(&bad, Parsed::Bad(n, why) if n == "queue" && !why.contains("script")), "{bad:?}");
        assert_eq!(parse("@ci-pool [x](http://evil) @other", &names()), Parsed::Unknown);
        assert_eq!(parse("    @ci-pool queue", &names()), Parsed::NotACommand, "four spaces: a code block");
        assert_eq!(parse("\t@ci-pool queue", &names()), Parsed::NotACommand);
        assert_eq!(parse("   @ci-pool queue", &names()), Parsed::Order(Order::Queue), "three spaces are still a paragraph");
        assert_eq!(parse("\n\n@ci-pool queue", &names()), Parsed::Order(Order::Queue));
        assert!(matches!(parse("@ci-pool squash `x`", &names()), Parsed::Bad(_, why) if !why.contains('x')));
    }

    fn who(perm: Perm, fork: bool) -> Who {
        Who { login: "u".into(), perm, fork_author: fork }
    }
    fn restrict() -> Restrict {
        Restrict::of(&queue_settings::Settings::default())
    }

    #[test]
    fn every_repository_role_is_a_command_threshold_with_per_command_overrides() {
        let roles = [Perm::None, Perm::Read, Perm::Triage, Perm::Write, Perm::Maintain, Perm::Admin];
        for (i, minimum) in ["none", "read", "triage", "write", "maintain", "admin"].iter().enumerate() {
            let settings: queue_settings::Settings = toml::from_str(&format!("commands_permission='admin'\ncommand_permissions={{queue='{minimum}'}}" )).unwrap();
            settings.check_actions().unwrap();
            let restriction = Restrict::of(&settings);
            for (j, role) in roles.iter().enumerate() {
                assert_eq!(allowed("queue", &who(*role, false), &restriction).is_ok(), j >= i);
                assert_eq!(allowed("dequeue", &who(*role, false), &restriction).is_ok(), *role == Perm::Admin);
            }
        }
    }

    #[test]
    fn who_may_run_what_follows_the_permission_with_a_door_for_a_forks_author() {
        let r = restrict();
        assert!(allowed("queue", &who(Perm::Write, false), &r).is_ok());
        assert!(allowed("queue", &who(Perm::Admin, false), &r).is_ok());
        let e = allowed("queue", &who(Perm::Read, false), &r).unwrap_err();
        assert!(e.contains("needs `write`") && e.contains("`read`"), "{e}");
        assert!(allowed("rebase", &who(Perm::Read, true), &r).is_ok(), "a fork's author may rebase their own");
        assert!(allowed("queue", &who(Perm::Read, true), &r).is_err());
        assert!(allowed("rebase", &who(Perm::None, false), &r).is_err());
        let mut r2 = r.clone();
        r2.per.insert("refresh".into(), "anyone".into());
        r2.per.insert("backport".into(), "maintain".into());
        assert!(allowed("refresh", &who(Perm::None, false), &r2).is_ok());
        assert!(allowed("backport", &who(Perm::Write, false), &r2).is_err());
        r2.per.insert("copy".into(), "nonsense".into());
        assert!(allowed("copy", &who(Perm::Admin, false), &r2).unwrap_err().contains("not a permission"));
        assert_eq!(Perm::parse("push"), Some(Perm::Write));
        assert!(Perm::Maintain > Perm::Write);
    }

    #[test]
    fn a_command_does_to_the_queue_what_the_label_does() {
        let v = View { open: true, ..Default::default() };
        assert_eq!(decide(&Order::Queue, &v).step, Step::Enqueue);
        assert_eq!(decide(&Order::Requeue, &v).step, Step::Enqueue);
        let q = View { queued: true, ..v.clone() };
        assert!(decide(&Order::Queue, &q).reply.unwrap().contains("already"));
        assert_eq!(decide(&Order::Dequeue, &q).step, Step::Dequeue);
        assert!(decide(&Order::Dequeue, &v).reply.unwrap().contains("not in the queue"));
        assert!(decide(&Order::Queue, &View::default()).reply.unwrap().contains("not open"));
        assert!(decide(&Order::Queue, &View { open: true, draft: true, ..Default::default() }).reply.unwrap().contains("draft"));
        assert_eq!(decide(&Order::Refresh, &v).step, Step::Refresh);
        assert_eq!(decide(&Order::Rebase, &v).step, Step::Run("rebase"));
        assert_eq!(decide(&Order::Squash(String::new()), &v).step, Step::Run("squash"));
        assert_eq!(decide(&Order::Backport(s(&["r"])), &v).step, Step::Wait);
        assert_eq!(decide(&Order::Backport(s(&["r"])), &View { merged: true, ..v.clone() }).step, Step::Pick("backport", s(&["r"])));
        assert_eq!(decide(&Order::Copy(s(&["r"])), &v).step, Step::Pick("copy", s(&["r"])));
        assert!(cancels_waiting(&Order::Dequeue) && !cancels_waiting(&Order::Queue));
    }

    #[test]
    fn a_comment_runs_once_and_the_first_real_look_at_a_repository_runs_none() {
        let list = [(5, 1), (6, 1), (7, 2)];
        let mut m = Memory::default();
        // The real path: the first look sets the time and ignores what it finds.
        let ignore = m.begin("2026-01-02T00:00:00Z", "2026-01-01T00:00:00Z", true);
        assert!(ignore && m.since == "2026-01-02T00:00:00Z");
        assert!(m.fresh(&list, ignore).is_empty());
        assert!(!m.begin("later", "x", true), "the second look is not the first");
        assert_eq!(m.fresh(&list, false), vec![(5, 1), (6, 1), (7, 2)]);
        // A dry run looks back a day and shows what it finds, and saves nothing.
        let mut d = Memory::default();
        let ignore = d.begin("now", "a day ago", false);
        assert!(!ignore && d.since == "a day ago");
        assert_eq!(d.fresh(&list, ignore).len(), 3);
        m.watermark = 5;
        assert_eq!(m.fresh(&list, false), vec![(6, 1), (7, 2)]);
        m.handled(6, 1);
        assert_eq!(m.fresh(&list, false), vec![(7, 2)]);
        m.handled(7, 2);
        assert!(m.fresh(&list, false).is_empty());
        // A comment put off keeps a lower number than ones handled after it: the mark moves only when none is.
        let mut p = Memory::default();
        p.since = "t".into();
        p.handled(9, 2);
        assert_eq!(p.fresh(&[(4, 1), (9, 2)], false), vec![(4, 1)], "the put-off comment on another pull request is still there");
        p.advance(9);
        assert!(p.fresh(&[(4, 1), (9, 2)], false).is_empty());
        let back: Memory = serde_json::from_str(&serde_json::to_string(&m).unwrap()).unwrap();
        assert_eq!(back, m);
        let old: Memory = serde_json::from_str(r#"{"watermark": 3}"#).unwrap();
        assert_eq!((old.watermark, old.cmds.len()), (3, 0), "a file from an older version still reads");
    }

    #[test]
    fn a_waiting_command_survives_a_pass_where_its_pull_request_left_the_list() {
        let mut m = Memory::default();
        assert_eq!(m.wait(2, 9, "backport x y", "u"), Ok(true));
        assert_eq!(m.wait(2, 10, "backport y x", "v"), Ok(false), "the same command with the same targets is kept once");
        assert_eq!(m.wait(2, 11, "backport z", "u"), Ok(true));
        m.done.insert(2, 9);
        m.done.insert(3, 4);
        m.queued_head.insert(2, "a".into());
        m.queued_head.insert(3, "a".into());
        m.forget_closed(&[2, 3]);
        assert!(m.waiting.contains_key(&2) && m.queued_head.contains_key(&2), "something is waiting: not forgotten");
        assert!(!m.queued_head.contains_key(&3));
        assert_eq!(m.done.len(), 2, "what was handled stays: an edited old comment must not run again");
        m.waiting.remove(&2);
        m.forget_closed(&[2]);
        assert!(m.queued_head.is_empty());
        m.forget_closed(&[]);
    }

    #[test]
    fn a_comment_is_put_off_until_the_third_time_and_a_push_by_the_queue_does_not_void_a_command() {
        let mut m = Memory::default();
        assert!(!m.put_off(5) && !m.put_off(5) && m.put_off(5));
        m.handled(5, 1);
        assert!(m.retries.is_empty());
        m.say(1, "c7", "a");
        m.react(1, 8, "+1");
        m.say(1, "c7", "a");
        assert_eq!((m.outbox.len(), m.outbox[0].key.starts_with("c7."), m.outbox[1].react), (2, true, 8), "the same words for a command are one comment (a different thing said for it is another: tests/pressure.rs)");
        m.snaps.insert(1, Default::default());
        m.switches_ready = true;
        m.reset_switches();
        assert!(m.snaps.is_empty() && !m.switches_ready);
    }

    #[test]
    fn a_listing_is_read_only_down_to_the_last_seen_time_and_the_memory_holds_only_open_pull_requests() {
        let page = |t: &[&str]| t.iter().enumerate().map(|(i, u)| serde_json::json!({"number": i, "updated_at": u})).collect::<Vec<_>>();
        let (kept, stop) = changed_since(page(&["2026-01-03", "2026-01-02", "2026-01-01"]), "2026-01-02");
        assert_eq!((kept.len(), stop), (2, true));
        let (kept, stop) = changed_since(page(&["2026-01-03", "2026-01-02"]), "2026-01-02");
        assert_eq!((kept.len(), stop), (2, false));
        assert_eq!(changed_since(page(&["a", "b"]), "").0.len(), 2);
        let mut m = Memory::default();
        for n in 0..50u64 {
            m.snaps.insert(n, crate::switches::Snap::default());
            m.queued_head.insert(n, "x".into());
            m.recheck.insert(n, 1);
        }
        m.forget_closed(&(0..40).collect::<Vec<u64>>());
        assert_eq!((m.snaps.len(), m.queued_head.len(), m.recheck.len()), (10, 10, 10));
    }

    #[test]
    fn owed_work_backs_off_gives_up_and_a_time_moves_back_across_a_month_and_a_year() {
        let mut o = Owed::default();
        assert_eq!(settle(&mut o, vec!["a".into()], 0, 0, 100), Settled::Done);
        let mut o = Owed::default();
        let mut last = 0;
        for i in 1..OWED_TRIES {
            assert_eq!(settle(&mut o, vec![], 1, 0, 1000), Settled::Retry, "try {i}");
            assert!(o.next - 1000 > last);
            last = o.next - 1000;
        }
        assert_eq!(settle(&mut o, vec![], 1, 0, 1000), Settled::GaveUp);
        assert!(backoff(30) <= 3600);
        assert_eq!(minus_secs("2026-03-01T00:00:30Z", 60), "2026-02-28T23:59:30Z");
        assert_eq!(minus_secs("2026-01-01T00:00:10Z", 60), "2025-12-31T23:59:10Z");
        assert_eq!(minus_secs("nonsense", 60), "");
        let log = [commands_log("o/r", 10, 5), commands_log("o/r", 30, 9), commands_log("o/x", 99, 1)].join("\n");
        assert_eq!(recover_point(&log, "o/r"), Some((30, 9)));
        assert_eq!(recover_point(&log, "none"), None);
    }

    fn commands_log(repo: &str, ts: u64, comment: u64) -> String {
        log_line(ts, repo, 1, "queue", "comment", "me", comment, "a", true)
    }

    #[test]
    fn a_ticked_box_runs_only_what_write_access_may_run() {
        let r = restrict();
        assert!(r.box_ok("queue") && r.box_ok("requeue"));
        let mut s = r.clone();
        s.per.insert("queue".into(), "maintain".into());
        assert!(!s.box_ok("queue") && s.box_ok("requeue"));
        s.per.insert("queue".into(), "anyone".into());
        assert!(s.box_ok("queue"));
        s.per.insert("queue".into(), "nonsense".into());
        assert!(!s.box_ok("queue"));
        s.min = "admin".into();
        assert!(!s.box_ok("requeue"));
    }

    #[test]
    fn the_check_boxes_are_read_from_a_comment_and_the_log_names_who_asked() {
        let fresh = controls_body(false);
        assert!(fresh.contains("Queue this pull request once it meets the queue conditions") && !fresh.contains("Requeue"));
        assert!(ticked(&fresh).is_none());
        assert_eq!(ticked(&fresh.replace("- [ ]", "- [x]")), Some(Control::Queue));
        let left = controls_body(true);
        assert_eq!(ticked(&left.replace("- [ ] Requeue", "- [x] Requeue")), Some(Control::Requeue));
        assert!(ticked("- [x] Queue this pull request once it meets").is_none(), "only our own comment");
        let l: serde_json::Value = serde_json::from_str(&log_line(10, "o/r", 3, "queue", "comment", "bob", 77, "ann", true)).unwrap();
        assert_eq!((l["kind"].as_str(), l["command_trigger"].as_str(), l["requested_by"].as_str(), l["comment_id"].as_u64()), (Some("command.queue"), Some("comment"), Some("bob"), Some(77)));
    }

    #[test]
    fn command_settings_are_off_by_default_and_read_from_the_queue_section() {
        let d = queue_settings::Settings::default();
        assert!(!d.commands && !d.queue_controls_comment && d.bot_name.is_empty() && !d.delete_head_after_landing && d.backport_label_prefix.is_empty());
        assert_eq!(d.fork_author_commands, s_(&["update", "rebase", "squash", "refresh"]));
        let off: queue_settings::Settings = toml::from_str("queue_controls_comment = true\nbackport_label_prefix = \"bp-\"").unwrap();
        assert!(off.queue_controls_comment);
        assert_eq!(off.backport_label_prefix, "bp-");
    }

    fn s_(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| x.to_string()).collect()
    }
}
