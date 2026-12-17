//! Reading comment commands from GitHub and answering them. The decisions are
//! `crate::commands` (who may, what it does), `crate::switches` (which event calls which action)
//! and `crate::actions` (what a step calls).
//!
//! One request per repository per pass lists the comments updated since the last look (an
//! unchanged list answers 304, which costs no rate limit). What was handled is kept per
//! repository in `<state>/commands/`, so a comment runs once: a command that puts the queue label
//! on or takes it off is written down as started (`CmdOwed::started`, keyed by the comment's id) before
//! the request, and nothing is sent when that cannot be saved; one found started after a stop is run again
//! only when the pull request's events show that its request did not go through. Every list is read to its end. Text from
//! comments is never put into an answer except as a fixed word or after being made plain.
use crate::keep::keeper;
use super::wire::Path;
use super::actions_io::{is_account, plain, Io};
use super::fail::Fail;
use super::outbox_io;
use super::waiting_io::waiting_and_pushes;
use super::serve_io::{execute, serve_cmds};
use super::switch_io::switch_pass;
use crate::actions::PrFacts;
use crate::commands::{self, Order, Memory, Parsed, Perm, Restrict, View, Who};
use crate::issued::{judge, Basis};
use crate::owed::CmdOwed;
use crate::switches;
use queue_settings::Settings;
use serde_json::Value;
use std::collections::HashMap;

/// The commands of every repository the queue serves, between passes.
#[derive(Default)]
pub struct Commands {
    ios: HashMap<String, Io>,
    login: Option<String>,
    /// The id of that account (0: not known).
    me_id: u64,
    said: String,
    /// Reads that belong to no repository (the account, the owners' repository lists).
    probe: Option<Io>,
    /// `orgs` or `users`: which of the two lists an owner is found under.
    kinds: HashMap<String, &'static str>,
    /// The list of labelled pull requests every queue of the process reads from (none: each
    /// repository has a list of its own, and advances its pass itself).
    shared: Option<super::labelled::Shared>,
}


pub(super) struct Seen {
    pub(super) id: u64,
    pr: u64,
    login: String,
    user_id: u64,
    /// The author's type is `Bot`.
    bot: bool,
    pub(super) body: String,
    created: String,
    pub(super) updated: String,
}

enum Outcome {
    Done(Vec<String>),
    /// GitHub could not be read: the comment stays unhandled for the next pass.
    PutOff(Vec<String>),
}

pub(super) fn ts() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

fn mem_path(dir: &str, repo: &str) -> String {
    format!("{dir}/commands/{}.json", repo.replace(['/', '\\', ':'], "_").to_lowercase())
}

/// The memory of a repository. A file that cannot be read is moved aside (`.unread`, which
/// `unread` and through it `doctor` keep reporting) and the repository starts from a first look,
/// which runs no old comment.
pub fn load(dir: &str, repo: &str, write: bool) -> Result<Memory, String> {
    let path = mem_path(dir, repo);
    let why = match std::fs::read_to_string(&path) {
        Ok(t) => match serde_json::from_str(&t) {
            Ok(m) => return Ok(m),
            Err(e) => format!("line {}: {e}", e.line()),
        },
        // No file: a first look, except where the log of commands remembers one for this repository
        // (the file was deleted): then the comments newer than its last line are served, never the history.
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            let m = lost(dir, repo);
            return Ok(if m.since.is_empty() { Memory::default() } else { m });
        }
        Err(e) => e.to_string(),
    };
    let aside = format!("{path}.unread");
    // A dry run moves nothing aside: it must change no file.
    let moved = if write { keeper(true).open_aside(&path, &aside).map(|()| format!("moved to {aside}")).unwrap_or_else(|e| format!("and could not be moved aside: {e}")) } else { format!("left where it is (a dry run changes nothing); `ci-pool queue --write` moves it aside to {aside}") };
    Err(format!("{repo}: what the comment commands handled could not be read ({why}), {moved}; the repository starts from a first look, which runs no old comment"))
}

/// What the switches gave up on, per repository (`doctor` says them).
pub fn gave_up(dir: &str) -> Vec<String> {
    let Ok(rd) = std::fs::read_dir(format!("{dir}/commands")) else { return Vec::new() };
    let mut v: Vec<String> = Vec::new();
    for e in rd.filter_map(|e| e.ok()).filter(|e| e.path().extension().is_some_and(|x| x == "json")) {
        if let Some(m) = std::fs::read_to_string(e.path()).ok().and_then(|t| serde_json::from_str::<Memory>(&t).ok()) {
            v.extend(m.gave_up);
        }
    }
    v
}

/// The files of unreadable memories in a state directory.
pub fn unread(dir: &str) -> Vec<String> {
    let Ok(rd) = std::fs::read_dir(format!("{dir}/commands")) else { return Vec::new() };
    let mut v: Vec<String> = rd.filter_map(|e| e.ok()).map(|e| e.path().to_string_lossy().to_string()).filter(|p| p.ends_with(".json.unread")).collect();
    v.sort();
    v
}

pub(super) fn save(write: bool, dir: &str, repo: &str, m: &Memory) -> Result<(), String> {
    // Through `Keep`: a dry run is given `Look`, which has nothing in it that can write.
    keeper(write).commands(&mem_path(dir, repo), &serde_json::to_string_pretty(m).map_err(|e| e.to_string())?)
}

/// Append to the command log; past 4 MiB the old part is kept as `.old` and a new one starts.
pub(super) fn log(write: bool, dir: &str, line: &str) {
    keeper(write).commands_log(&format!("{dir}/commands/commands.log"), line);
}

impl Commands {
    /// Read the pull requests' facts from the list the process's queues share.
    pub fn sharing(mut self, shared: &super::labelled::Shared) -> Commands {
        self.shared = Some(shared.clone());
        self
    }

    /// Move the clock of every repository forward (tests).
    pub fn skew(&mut self, secs: u64) {
        for io in self.ios.values_mut() {
            io.skew += secs;
        }
    }

    /// A stand-in for GitHub for one repository, and the account of the token (for tests).
    pub fn with_fake(login: &str, repo: &str, write: bool, label: &str, fake: super::actions_io::Fake) -> Commands {
        let mut c = Commands { login: Some(login.to_string()), ..Default::default() };
        let mut io = Io::new(repo, "t", write, login, label);
        io.stand_in(fake);
        c.ios.insert(repo.to_lowercase(), io);
        c
    }

    /// The names a command comment may start with, and the account the token really belongs to
    /// (what the queue's own comments and reviews are told apart by; `bot_name` is only a name).
    fn names(&mut self, set: &Settings, token: &str) -> Result<(Vec<String>, String), String> {
        if self.login.is_none() {
            let probe = self.probe.get_or_insert_with(|| Io::new("none/none", token, false, "", ""));
            // Who the token is comes from `who` (`GET /user` once; an App's installation has no such account).
            let me = probe.r.who();
            self.me_id = me.as_ref().map_or(0, |a| a.id);
            self.login = me.map(|a| a.login);
        }
        let login = self.login.clone().unwrap_or_default();
        let mut names: Vec<String> = Vec::new();
        if !set.bot_name.is_empty() {
            names.push(set.bot_name.clone());
        }
        if !login.is_empty() && !names.iter().any(|n| n.eq_ignore_ascii_case(&login)) {
            names.push(login.clone());
        }
        if names.is_empty() {
            return Err("the account of the token is not known: set `queue.bot_name`".into());
        }
        Ok((names, login))
    }

    /// Repositories to look at: the listed ones and every repository of the owners.
    fn repos(&mut self, owners: &[String], listed: &[String], token: &str) -> Vec<String> {
        let mut out: Vec<String> = listed.to_vec();
        let probe = self.probe.get_or_insert_with(|| Io::new("none/none", token, false, "", ""));
        for o in owners {
            let known = self.kinds.get(o).copied();
            for kind in known.map(|k| vec![k]).unwrap_or_else(|| vec!["orgs", "users"]) {
                let Ok(v) = probe.pages("repositories", &(if kind == "orgs" { Path::org(o) } else { Path::lit("/users").seg(o) }).then("/repos").query("sort", "pushed")) else { continue };
                self.kinds.insert(o.clone(), kind);
                out.extend(v.iter().filter(|r| r["archived"] != true && r["disabled"] != true).filter_map(|r| r["full_name"].as_str().map(str::to_string)));
                break;
            }
        }
        out.sort_by_key(|r| r.to_lowercase());
        out.dedup_by_key(|r| r.to_lowercase());
        out
    }

    /// One pass over every repository. Returns the lines to say: what happened (or, in a dry
    /// run, what would). `now` and `dry_since` are times as RFC 3339.
    #[allow(clippy::too_many_arguments)]
    pub fn pass(&mut self, set: &Settings, owners: &[String], listed: &[String], token: &str, dir: &str, write: bool, now: &str, dry_since: &str) -> Vec<String> {
        if !set.commands && !switches::active(set) {
            return Vec::new();
        }
        let (names, login) = match self.names(set, token) {
            Ok(n) => n,
            Err(e) if set.commands => {
                return if e != self.said {
                    self.said = e.clone();
                    vec![e]
                } else {
                    Vec::new()
                }
            }
            Err(_) => (Vec::new(), String::new()),
        };
        let mut lines = Vec::new();
        for repo in self.repos(owners, listed, token) {
            let shared = self.shared.clone();
            let io = self.ios.entry(repo.to_lowercase()).or_insert_with(|| match &shared {
                Some(s) => Io::new(&repo, token, write, &login, &set.label).sharing(s),
                None => Io::new(&repo, token, write, &login, &set.label),
            });
            if io.own_pass {
                io.r.shared().begin_pass();
            }
            io.write = write;
            io.ctx.queue_label = set.label.clone();
            io.ctx.bot = login.clone();
            io.own_id = self.me_id;
            io.read_login = !login.is_empty();
            io.per_min = set.writes_per_minute;
            io.per_hour = set.writes_per_hour;
            io.fork_copy = set.copy_fork_pull_requests;
            io.serving(set, dir);
            // One repository that panics is said and the others go on.
            let ran = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| repo_pass(io, set, &names, dir, now, dry_since)));
            lines.extend(ran.unwrap_or_else(|_| vec![format!("{repo}: this pass panicked; the other repositories go on")]));
        }
        lines
    }
}

/// The comments updated after `since` (GitHub's `since` is exclusive), oldest update first. The page is
/// never a place in a list that moves: each next request starts again from the update time of the last
/// comment read (one second back, for the ones that share it) and a comment seen twice is the later reading
/// of it. Only inside one second that holds more than a page is the next page of that request asked for.
fn list_comments(io: &mut Io, since: &str) -> Result<Vec<Seen>, Fail> {
    let mut by_id: std::collections::BTreeMap<u64, Value> = std::collections::BTreeMap::new();
    let (mut from, mut page_no) = (since.to_string(), 1u64);
    super::paging::walk(
        10_000,
        |_| {
            let path = Path::repo(&io.ctx.repo).then("/issues/comments").query("sort", "updated").query("direction", "asc").query("since", &from).query_num("per_page", 100).query_num("page", page_no);
            let Value::Array(page) = io.get(&path)? else { return Err(Fail::other("comments: expected a list".to_string())) };
            let step = super::paging::Step::<Vec<Seen>>::window(&page, None, Some(&from));
            let full = page.len() >= 100;
            let last = page.last().and_then(|c| c["updated_at"].as_str()).unwrap_or("").to_string();
            for c in page {
                if let Some(id) = c["id"].as_u64() {
                    by_id.insert(id, c);
                }
            }
            if !full {
                let mut seen: Vec<Seen> = by_id.values().filter_map(seen_of).collect();
                seen.sort_by(|a, b| (&a.updated, a.id).cmp(&(&b.updated, b.id)));
                return Ok(super::paging::Step::Done(seen));
            }
            let back = commands::minus_secs(&last, 1);
            if back > from {
                (from, page_no) = (back, 1);
            } else {
                page_no += 1;
            }
            Ok(step)
        },
        |cut| Fail::other(cut.why("comments", || "comments: more than 10000 pages".to_string())),
    )
}

fn seen_of(c: &Value) -> Option<Seen> {
    let pr = c["issue_url"].as_str()?.rsplit('/').next()?.parse().ok()?;
    Some(Seen {
        id: c["id"].as_u64()?,
        pr,
        login: c["user"]["login"].as_str()?.to_string(),
        user_id: c["user"]["id"].as_u64().unwrap_or(0),
        bot: c["user"]["type"] == "Bot",
        body: c["body"].as_str().unwrap_or("").to_string(),
        created: c["created_at"].as_str().unwrap_or("").to_string(),
        updated: c["updated_at"].as_str().unwrap_or("").to_string(),
    })
}

/// What one look at the repository's pull requests found: the ones changed since the last look
/// (a listing sorted by update time, read only down to the time last seen), or all open ones on
/// the first look and when the switches are turned on.
struct Feed {
    items: Vec<Value>,
    newest: String,
}

fn feed(io: &mut Io, set: &Settings, mem: &Memory) -> Result<Feed, Fail> {
    let repo = io.ctx.repo.clone();
    // Read back a little from the newest time seen: GitHub shows some changes late.
    let from = if mem.feed_upto.is_empty() { String::new() } else { commands::minus_secs(&mem.feed_upto, commands::OVERLAP) };
    let mut items: Vec<Value> = Vec::new();
    if !from.is_empty() {
        items = io.pages_while("changed pull requests", &Path::repo(&repo).then("/pulls").query("state", "all").query("sort", "updated").query("direction", "desc"), |page| commands::changed_since(page, &from))?;
    }
    if from.is_empty() || (switches::active(set) && !mem.switches_ready) {
        let have: std::collections::HashSet<u64> = items.iter().filter_map(num).collect();
        for p in io.pages("open pull requests", &Path::repo(&repo).then("/pulls").query("state", "open").query("sort", "updated").query("direction", "desc"))? {
            if !num(&p).is_some_and(|n| have.contains(&n)) {
                items.push(p);
            }
        }
    }
    // What was dealt with at the same time stamp is not dealt with twice.
    items.retain(|p| num(p).is_none_or(|n| mem.seen.get(&n).map(String::as_str) != p["updated_at"].as_str()));
    let newest = items.iter().filter_map(|p| p["updated_at"].as_str()).max().unwrap_or("").to_string();
    Ok(Feed { items, newest })
}

pub(super) fn num(p: &Value) -> Option<u64> {
    p["number"].as_u64()
}

pub(super) fn is_open(p: &Value) -> bool {
    p["state"] == "open"
}

pub(super) fn merged(p: &Value) -> bool {
    p["merged"] == true || !p["merged_at"].is_null()
}

pub(super) fn has_label(p: &Value, name: &str) -> bool {
    !name.is_empty() && p["labels"].as_array().is_some_and(|l| l.iter().any(|x| x["name"].as_str().is_some_and(|s| s.eq_ignore_ascii_case(name))))
}

fn repo_pass(io: &mut Io, set: &Settings, names: &[String], dir: &str, now: &str, dry_since: &str) -> Vec<String> {
    let repo = io.ctx.repo.clone();
    let (mut mem, mut lines) = match load(dir, &repo, io.write) {
        Ok(m) => (m, Vec::new()),
        Err(e) => (lost(dir, &repo), vec![e]),
    };
    let before = mem.clone();
    // Who the queue is: the account read from GitHub (kept in the memory), else the one kept, else the
    // configured name. With none of them nothing is answered (`Io::send` holds comments and reactions).
    if io.read_login {
        mem.login = io.ctx.bot.clone();
    } else if io.ctx.bot.is_empty() {
        io.ctx.bot = if mem.login.is_empty() { set.bot_name.clone() } else { mem.login.clone() };
    }
    if io.budget.times().is_empty() {
        io.budget = crate::owed::Budget::from_times(&mem.writes);
        io.ack_budget = crate::owed::Budget::from_times(&mem.ack_writes);
        io.ack_waiting = false;
    }
    io.paused_until = io.paused_until.max(mem.paused_until);
    io.made = mem.made.clone();
    io.fork_memo.clear();
    io.judged_now.clear();
    io.pass_at = io.now();
    crate::owed::prune_given(&mut mem.given, io.now());
    let ignore = mem.begin(now, dry_since, io.write);
    // The cost of a pass follows what changed: one conditional request for the comments and one
    // for the changed pull requests when nothing did.
    let feed = match feed(io, set, &mem) {
        Ok(f) => Some(f),
        Err(e) => {
            lines.push(format!("{repo}: pull requests could not be read: {e}"));
            None
        }
    };
    let mut fails: Vec<u64> = Vec::new();
    let items: &[Value] = feed.as_ref().map(|f| f.items.as_slice()).unwrap_or(&[]);
    if set.commands {
        lines.extend(waiting_and_pushes(io, set, dir, &mut mem, items, &mut fails));
    }
    let mut hold: Option<String> = None;
    let mut newest = String::new();
    if set.commands {
        match list_comments(io, &mem.since) {
            Ok(seen) => {
                newest = seen.iter().map(|c| c.updated.clone()).max().unwrap_or_default();
                let (l, mut left) = comments_pass(io, set, names, dir, &mut mem, &seen, ignore);
                lines.extend(l);
                lines.extend(super::waiting_io::controls(io, set, dir, &mut mem, &seen, items, &mut fails, &mut left));
                // The cursor is the last comment handled, in order: every comment below the lowest one left over is
                // dealt with (answered or kept owed). What is left over is read again from its own update time.
                hold = left.iter().map(|(_, u)| u.clone()).min();
                let below = left.iter().map(|(id, _)| *id).min().unwrap_or(u64::MAX);
                if let Some(max) = seen.iter().map(|c| c.id).filter(|id| *id < below).max() {
                    mem.advance(max);
                }
            }
            Err(e) => lines.push(format!("{repo}: comments could not be read: {e}")),
        }
        lines.extend(serve_cmds(io, set, dir, &mut mem));
    }
    lines.extend(switch_pass(io, set, dir, &mut mem, feed.as_ref().map(|f| f.items.as_slice()), &mut fails));
    if !io.write && mem.waiting_count() > 0 {
        lines.push(format!("{repo}: {} commands wait for a merge, on {} pull requests (at most {} on one, {} in all); {} commands are owed", mem.waiting_count(), mem.waiting.len(), crate::owed::WAITING_PER_PR, crate::owed::WAITING_MAX, mem.cmds.len()));
    }
    lines.extend(outbox_io::drain(io, dir, &mut mem));
    outbox_io::flush_reports(io, dir, &mut mem);
    outbox_io::backups(io, &mut mem);
    let closed: Vec<u64> = items.iter().filter(|p| !is_open(p)).filter_map(num).collect();
    mem.forget_closed(&closed);
    if let Some(f) = &feed {
        lines.extend(move_cursor(&mut mem, f, &fails));
    }
    // `since` is exclusive and has the resolution of a second: it goes one second behind the oldest comment that is
    // not dealt with, or behind the newest one seen (a comment of that second may be listed later).
    let upto = commands::minus_secs(hold.as_deref().unwrap_or(&newest), 1);
    if !(hold.is_none() && newest.is_empty()) && upto > mem.since {
        mem.since = upto;
    }
    mem.made = io.made.clone();
    mem.writes = io.budget.times();
    mem.ack_writes = io.ack_budget.times();
    mem.paused_until = io.paused_until;
    if io.write && mem != before {
        if let Err(e) = save(io.write, dir, &repo, &mem) {
            lines.push(format!("{repo}: what the commands handled could not be saved: {e}"));
        }
    }
    lines
}

/// Write the memory down with the budget's state (the times of the last hour's writes and a pause
/// GitHub asked for), so a restart goes on from there.
pub(super) fn checkpoint(io: &Io, dir: &str, mem: &mut Memory) -> Result<(), String> {
    mem.made = io.made.clone();
    mem.writes = io.budget.times();
    mem.ack_writes = io.ack_budget.times();
    mem.paused_until = io.paused_until;
    save(io.write, dir, &io.ctx.repo, mem)
}

/// The memory of a repository that could not be read: a first look, except that where the log of
/// commands remembers the last one, comments are read again from there (what was handled before
/// is not run again; commands that were waiting for a merge are lost, and `doctor` says so).
fn lost(dir: &str, repo: &str) -> Memory {
    let mut m = Memory { relist: true, ..Memory::default() };
    let log = std::fs::read_to_string(format!("{dir}/commands/commands.log")).unwrap_or_default();
    if let Some((t, comment)) = commands::recover_point(&log, repo) {
        m.since = commands::rfc(t as i64);
        m.watermark = comment;
    }
    m
}

/// Move the cursor past what was dealt with. A pull request that could not be is read again, and
/// is set aside (and said) after `STUCK_PASSES` passes so the window does not grow for ever.
fn move_cursor(mem: &mut Memory, f: &Feed, fails: &[u64]) -> Vec<String> {
    let mut lines = Vec::new();
    let mut hold: Option<String> = None;
    for p in &f.items {
        let (Some(n), Some(at)) = (num(p), p["updated_at"].as_str()) else { continue };
        if fails.contains(&n) {
            let t = mem.stuck.entry(n).or_insert(0);
            *t += 1;
            if *t < commands::STUCK_PASSES {
                hold = Some(hold.map_or(at.to_string(), |h| h.min(at.to_string())));
                continue;
            }
            mem.stuck.remove(&n);
            lines.push(format!("#{n}: could not be dealt with in {} passes; set aside until it changes", commands::STUCK_PASSES));
        } else {
            mem.stuck.remove(&n);
        }
        mem.seen.insert(n, at.to_string());
    }
    let mut upto = if f.newest > mem.feed_upto { f.newest.clone() } else { mem.feed_upto.clone() };
    if let Some(h) = hold {
        upto = upto.min(h);
    }
    mem.feed_upto = upto;
    let floor = commands::minus_secs(&mem.feed_upto, commands::OVERLAP);
    mem.seen.retain(|_, at| *at >= floor);
    lines
}

/// How long what a commenter may do is kept: for a command that writes to a branch or queues, 30
/// seconds at most; for the rest ten minutes (at most 500 users).
pub(super) const PERM_FRESH: u64 = 30;
const PERM_KEPT: u64 = 600;

/// What the commenter may do, from an answer no older than `max_age` seconds. `Err` when GitHub
/// could not say; a user it does not know has none.
pub(super) fn permission(io: &mut Io, login: &str, max_age: u64) -> Result<Perm, Fail> {
    let key = login.to_lowercase();
    let now = io.now();
    if let Some((p, at)) = io.perms.get(&key) {
        if now.saturating_sub(*at) < max_age {
            return Ok(*p);
        }
    }
    let repo = io.ctx.repo.clone();
    let perm = match io.get(&Path::repo(&repo).then("/collaborators").seg(&login).then("/permission")) {
        Ok(v) => v["role_name"].as_str().or(v["permission"].as_str()).and_then(Perm::parse).unwrap_or(Perm::None),
        Err(e) if e.not_found() => Perm::None,
        Err(e) => return Err(e),
    };
    io.perms.insert(key, (perm, now));
    super::actions_io::trim(&mut io.perms, |v| v.1);
    Ok(perm)
}

/// The permission as of this pass at the latest: what a command that waited is judged on when it is run.
pub(super) fn permission_now(io: &mut Io, login: &str) -> Result<Perm, Fail> {
    let age = io.now().saturating_sub(io.pass_at) + 1;
    permission(io, login, age)
}

/// The comment as GitHub has it now: when it was made and when it was last changed. `NotFound`:
/// it was deleted.
pub(super) fn comment_stamps(io: &mut Io, id: u64) -> Result<(String, String), Fail> {
    let repo = io.ctx.repo.clone();
    let v = io.get(&Path::repo(&repo).then("/issues/comments").num(id))?;
    Ok((v["created_at"].as_str().unwrap_or("").to_string(), v["updated_at"].as_str().unwrap_or("").to_string()))
}

/// The commands that write to a branch or put a pull request in the queue: their permission is read fresh.
fn writes_branch(name: &str) -> bool {
    matches!(name, "squash" | "rebase" | "update" | "backport" | "copy" | "queue" | "requeue")
}

pub(super) fn view(f: &PrFacts, label: &str) -> View {
    View { open: f.open, draft: f.draft, merged: f.merged, queued: f.labels.iter().any(|l| l.eq_ignore_ascii_case(label)) }
}

/// Run `f` for one pull request. A panic is caught: the pull request is recorded as skipped at
/// `head` (and skipped silently on later passes while the head stays), said once, and the pass
/// goes on with the others. `None`: skipped or panicked.
pub(super) fn guarded<T>(mem: &mut Memory, lines: &mut Vec<String>, repo: &str, n: u64, head: &str, f: impl FnOnce(&mut Memory) -> T) -> Option<T> {
    if mem.skipped.get(&n).is_some_and(|h| h == head) {
        return None;
    }
    mem.skipped.remove(&n);
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| f(&mut *mem))) {
        Ok(v) => Some(v),
        Err(_) => {
            mem.skipped.insert(n, head.to_string());
            while mem.skipped.len() > 200 {
                let lowest = *mem.skipped.keys().next().unwrap_or(&0);
                mem.skipped.remove(&lowest);
            }
            lines.push(format!("{repo}#{n}: stopped on an error the queue does not understand; skipped until the pull request changes"));
            None
        }
    }
}

/// Handle the new comments of the list. Returns what to say and the comments left over (id, update time):
/// the ones the pass did not reach (its reads ran out), the ones of a pull request that was put off, and
/// everything when the record of the commands could not be written.
fn comments_pass(io: &mut Io, set: &Settings, names: &[String], dir: &str, mem: &mut Memory, seen: &[Seen], ignore: bool) -> (Vec<String>, Vec<(u64, String)>) {
    let ids: Vec<(u64, u64)> = seen.iter().map(|c| (c.id, c.pr)).collect();
    let (mut lines, mut blocked, mut left): (Vec<String>, std::collections::BTreeSet<u64>, Vec<(u64, String)>) = (Vec::new(), Default::default(), Vec::new());
    let reads_at_start = io.reads;
    // The invariant of the batch: a command and the mark that its comment is handled reach the disk
    // together, in one save, before the first action of any command is tried (`serve_cmds` comes
    // after this function). A stop before that save leaves the comments unhandled: they are read
    // again and nothing was done for them. A save that fails puts all of the batch back.
    let (cmds_before, done_before, ahead_before) = (mem.cmds.clone(), mem.done.clone(), mem.ahead.clone());
    let fresh = mem.fresh(&ids, ignore);
    // One lookup by number for the whole list: a scan of the list for each comment is quadratic.
    let by_id: std::collections::HashMap<u64, &Seen> = seen.iter().map(|c| (c.id, c)).collect();
    let updated_of = |id: u64| by_id.get(&id).map(|c| c.updated.clone()).unwrap_or_default();
    for (at, (id, pr)) in fresh.iter().copied().enumerate() {
        let Some(c) = by_id.get(&id).copied() else { continue };
        // What handling a comment reads (a permission, a pull request) is limited in a pass: the rest
        // waits, in order, for the next one (the cursor stays below the first that was not reached, and
        // the next look starts at the oldest update among all of them).
        if io.reads - reads_at_start >= crate::owed::HANDLE_READS_PER_PASS {
            left.extend(fresh[at..].iter().map(|(i, _)| (*i, updated_of(*i))));
            lines.push(format!("{}: {} comments wait for the next pass (the reads of one pass are limited to {})", io.ctx.repo, ids.len(), crate::owed::HANDLE_READS_PER_PASS));
            break;
        }
        if blocked.contains(&pr) {
            left.push((id, c.updated.clone()));
            continue;
        }
        // An answer once made is never dropped: a comment that is to be answered waits, unhandled, while the answers
        // owed fill the memory (a `dequeue` has a reserve of its own, and is answered first).
        let stop = io.write && commands::parse(&c.body, names) == Parsed::Order(Order::Dequeue);
        if io.write && !stop && !mem.answer_room(false) && commands::parse(&c.body, names) != Parsed::NotACommand {
            mem.hold(id, pr);
            left.push((id, c.updated.clone()));
            continue;
        }
        if stop && !mem.answer_room(true) {
            mem.hold(id, pr);
            left.push((id, c.updated.clone()));
            continue;
        }
        if names.iter().any(|n| is_account(&c.login, n)) || is_account(&c.login, &io.ctx.bot) || (io.own_id != 0 && c.user_id == io.own_id) {
            mem.handled(id, pr);
            continue;
        }
        // A comment that panics is recorded as handled and answered; it does not stop the others.
        let ran = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| handle(io, set, names, dir, mem, c)));
        match ran.unwrap_or_else(|_| {
            mem.cmds.remove(&c.id);
            mem.handled(c.id, c.pr);
            if io.write {
                mem.say(c.pr, &format!("c{}", c.id), "The command could not be run: the queue stopped on an error it does not understand. Nothing more was done for this comment.");
                let _ = checkpoint(io, dir, mem);
            }
            Outcome::Done(vec![format!("{}#{}: comment {} stopped on a panic; recorded as handled", io.ctx.repo, c.pr, c.id)])
        }) {
            Outcome::Done(l) => {
                lines.extend(l);
                if stop {
                    mem.mark_stop(id);
                }
            }
            Outcome::PutOff(l) => {
                lines.extend(l);
                blocked.insert(pr);
                left.push((id, c.updated.clone()));
            }
        }
    }
    mem.held_low.clear();
    if io.write && (mem.cmds != cmds_before || mem.done != done_before || mem.ahead != ahead_before) {
        if let Err(e) = checkpoint(io, dir, mem) {
            (mem.cmds, mem.done, mem.ahead) = (cmds_before, done_before, ahead_before);
            lines.push(format!("{}: not run, the record of the commands could not be written: {e}", io.ctx.repo));
            left = fresh.iter().map(|(i, _)| (*i, updated_of(*i))).collect();
        }
    }
    (lines, left)
}

fn put_off(io: &mut Io, mem: &mut Memory, c: &Seen, what: &str) -> Outcome {
    let tag = format!("{}#{}", io.ctx.repo, c.pr);
    if mem.put_off(c.id) {
        mem.handled(c.id, c.pr);
        if io.write {
            mem.react(c.pr, c.id, "-1");
            mem.say(c.pr, &format!("c{}", c.id), &format!("The command could not be run: {what} could not be read from GitHub several times. Comment again to retry."));
        }
        return Outcome::Done(vec![format!("{tag}: gave up on comment {}: {what} could not be read", c.id)]);
    }
    Outcome::PutOff(vec![format!("{tag}: {what} could not be read; comment {} is tried again next pass", c.id)])
}

/// One new comment. Someone who may not run what the comment says gets nothing (no reply, no
/// reaction, no further read than the permission lookup, and the one read of the pull request
/// that tells a fork's author). A command that passes is written down as owed (`serve_cmds` runs
/// it, now or on a later pass) and the comment is handled.
fn handle(io: &mut Io, set: &Settings, names: &[String], dir: &str, mem: &mut Memory, c: &Seen) -> Outcome {
    let repo = io.ctx.repo.clone();
    let parsed = commands::parse(&c.body, names);
    if parsed == Parsed::NotACommand {
        mem.handled(c.id, c.pr);
        return Outcome::Done(Vec::new());
    }
    // What is asked decides what is checked: the command itself, or (for something that is not
    // one) the lowest permission there is.
    // Only the queue's own account is a bot that is heard, and its own comments were set aside before this.
    if c.bot {
        mem.handled(c.id, c.pr);
        return Outcome::Done(Vec::new());
    }
    let name = if let Parsed::Order(cmd) = &parsed { cmd.name() } else { "help" };
    let restrict = Restrict::of(set);
    let perm = match permission(io, &c.login, if writes_branch(name) { PERM_FRESH } else { PERM_KEPT }) {
        Ok(p) => p,
        Err(_) => return put_off(io, mem, c, "the permission of whoever commented"),
    };
    let mut who = Who { login: c.login.clone(), perm, fork_author: false };
    let mut head = String::new();
    // The pull request is read for an order that may be run (its fork author is held to the listed
    // commands whatever they may do, and its head is what the command is bound to); someone who may
    // not run it and is no fork author costs no more than the permission lookup.
    if matches!(parsed, Parsed::Order(_)) && (commands::allowed(name, &who, &restrict).is_ok() || restrict.fork_author.iter().any(|x| x == name)) {
        match io.basics(c.pr) {
            Ok((fork, author, h)) => {
                who.fork_author = fork && author.eq_ignore_ascii_case(&c.login);
                head = h;
            }
            Err(e) if e.not_found() => {
                mem.handled(c.id, c.pr);
                return Outcome::Done(Vec::new());
            }
            Err(_) => return put_off(io, mem, c, "the pull request"),
        }
    }
    let judged = judge(&Basis { name, bot: c.bot, created: &c.created, updated: &c.updated, head_then: &head, head_now: None, own_push: false }, &who, &restrict);
    let tag = format!("{repo}#{} {}", c.pr, plain(&c.login));
    // Someone who gets no answer costs nothing; everyone else has an allowance: past it a command
    // is refused (once a window with a thumbs-down), not run, not postponed, not kept.
    if judged.is_err() && commands::allowed("help", &Who { fork_author: false, ..who.clone() }, &restrict).is_err() {
        mem.handled(c.id, c.pr);
        return Outcome::Done(Vec::new());
    }
    // `dequeue` is the stop button: it is served first and answered, but it counts in the person's
    // allowance like every command (the exemption is in the order, not in the budget).
    if io.write {
        let max = if matches!(perm, Perm::Write | Perm::Maintain | Perm::Admin) { set.commands_per_ten_minutes } else { set.fork_author_commands_per_ten_minutes };
        if let crate::owed::Allow::Refuse { react } = crate::owed::allow(&mut mem.given, &c.login, io.now(), max) {
            mem.handled(c.id, c.pr);
            if react {
                mem.react(c.pr, c.id, "-1");
            }
            log(io.write, dir, &commands::log_line(ts(), &repo, c.pr, "refused: over the allowance", "comment", &c.login, c.id, "", false));
            return Outcome::Done(vec![format!("{tag}: over the allowance of {max} commands in ten minutes; refused")]);
        }
    }
    if let Err(r) = judged {
        return match r.reply() {
            Some(why) => done_with(io, mem, c, &tag, &plain(&why), name),
            None => {
                mem.handled(c.id, c.pr);
                Outcome::Done(Vec::new())
            }
        };
    }
    let cmd = match parsed {
        Parsed::Unknown => return done_with(io, mem, c, &tag, &commands::unknown_reply(), "unknown"),
        Parsed::Bad(n, why) => return done_with(io, mem, c, &tag, &why, &n),
        Parsed::Order(cmd) => cmd,
        Parsed::NotACommand => return Outcome::Done(Vec::new()),
    };
    if !io.write {
        let facts = match io.facts(c.pr) {
            Ok(f) => f,
            Err(e) if e.not_found() => {
                mem.handled(c.id, c.pr);
                return Outcome::Done(Vec::new());
            }
            Err(_) => return put_off(io, mem, c, "the pull request"),
        };
        let out = execute(io, set, mem, &cmd, &facts, c.id, c.pr, &c.login).text();
        mem.handled(c.id, c.pr);
        return Outcome::Done(answer(io, mem, c, &tag, &out, cmd.name()));
    }
    // The commands owed are limited: past `CMDS_MAX` (a `dequeue` has half as much again) the next is
    // refused with a thumbs-down and, once a window, one comment that says why. Nothing is kept.
    let cap = if matches!(cmd, Order::Dequeue) { crate::owed::CMDS_MAX + crate::owed::CMDS_MAX / 2 } else { crate::owed::CMDS_MAX };
    if mem.cmds.len() >= cap {
        mem.handled(c.id, c.pr);
        mem.react(c.pr, c.id, "-1");
        let now = io.now();
        if mem.cap_said + crate::owed::WINDOW <= now {
            mem.cap_said = now;
            mem.say(c.pr, &format!("c{}", c.id), &format!("The queue holds {} commands that wait to be run and keeps no more: this one is not kept. Comment again later.", mem.cmds.len()));
        }
        return Outcome::Done(vec![format!("{tag}: {} commands are owed, the limit; refused", mem.cmds.len())]);
    }
    // Written down before anything is done: a stop at any point leaves the command owed, and it
    // is run on the next pass.
    mem.cmds.insert(c.id, CmdOwed { pr: c.pr, by: c.login.clone(), by_id: c.user_id, created: c.created.clone(), updated: c.updated.clone(), head, text: cmd.text(), ..Default::default() });
    io.judged_now.insert(c.id);
    mem.handled(c.id, c.pr);
    Outcome::Done(vec![format!("{tag}: `{}` is owed", plain(&cmd.text()))])
}

fn done_with(io: &mut Io, mem: &mut Memory, c: &Seen, tag: &str, text: &str, cmd: &str) -> Outcome {
    mem.handled(c.id, c.pr);
    Outcome::Done(answer(io, mem, c, tag, text, cmd))
}

/// Say it: in a dry run to the log, otherwise a thumbs down and the reason, kept until written.
fn answer(io: &mut Io, mem: &mut Memory, c: &Seen, tag: &str, text: &str, cmd: &str) -> Vec<String> {
    if !io.write {
        return vec![format!("{tag}: `{}` would be answered: {text}", plain(cmd))];
    }
    // Refused, not understood or failed: a thumbs-down and the reason, which a person must read.
    mem.react(c.pr, c.id, "-1");
    mem.say(c.pr, &format!("c{}", c.id), &format!("**{}**: {text}", plain(cmd)));
    vec![format!("{tag}: `{}`: {text}", plain(cmd))]
}
