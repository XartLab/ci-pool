//! merge-queue (library): lands pull requests that carry a label, a batch at a time, after CI has passed on
//! the merged result. It never runs a test itself and holds no clone.
#![deny(unsafe_code)]
pub mod conflict;
pub mod actions;
pub mod commands;
pub mod core;
pub mod depends;
pub mod events;
mod files;
pub mod gh;
pub mod owed;
pub mod holds;
pub mod info;
pub mod issued;
pub mod keep;
pub mod live;
pub mod message;
pub mod method;
pub mod metrics;
pub mod notify;
pub mod priority;
mod pass;
mod prog;
mod shown;
pub mod webhook;
pub mod protect;
mod queue_loop;
pub mod rules;
pub mod schedule;
pub mod sweep;
pub mod scopes;
pub mod stacks;
pub mod stats;
pub mod surface;
pub mod switches;
pub mod views;
pub mod who;

pub use live::Live;
pub use queue_loop::{run, run_held};
pub use queue_settings::{BatchSizing, Mode, Settings, Split, StatusComments};
use crate::core::{Did, Hub, Limits, State};
use crate::keep::{keeper, Keep, LastGood, Look};
use pass::*;
use std::collections::{BTreeMap, HashSet};
use serde::{Deserialize, Serialize};
use files::{load_open, load_state, state_path};
#[cfg(test)]
use files::save_state;
#[cfg(test)]
use files::STATE_VERSION;
pub use core::NoMerge;
pub use files::{cannot_land, merge_refused, open_queues, protection_failures, red_bases, settings_signature, unread_list, unread_states};
use gh::clock::Mono;
use shown::{surface_pass, Surf};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// How many runners the pool has free right now: what `parallel_checks_follow_pool` follows.
pub type Room = Arc<dyn Fn() -> usize + Send + Sync>;

/// `held(repository, run id)`: whoever runs the jobs has taken this run's bad ending on and
/// will run it again. The queue then waits for that instead of reading the ending as a verdict.
pub type Held = Arc<dyn Fn(&str, u64) -> bool + Send + Sync>;

#[derive(Deserialize, Clone, Debug, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Config {
    #[serde(default)]
    pub state_dir: String,
    /// Accounts and organizations whose labelled pull requests are queued, in any repository:
    /// nothing is registered per repository.
    #[serde(default)]
    pub owners: Vec<String>,
    /// The queue's own settings (`settings.rs`); the `[queue]` section of the pool's config.
    #[serde(default)]
    pub queue: Settings,
    #[serde(default)]
    pub repo: Vec<Repo>,
    /// The config file this was read from, as an absolute path, set by whoever read it (it is no
    /// key of the file). The loop keeps it in the record of the last good config.
    #[serde(skip)]
    pub file: String,
}

#[derive(Deserialize, Serialize, Clone, Debug, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Repo {
    pub name: String,
    /// Defaults to the repository's default branch.
    pub base: Option<String>,
}

pub fn parse(text: &str) -> Result<Config, String> {
    check(toml::from_str(text).map_err(|e| e.to_string())?)
}

pub fn check(c: Config) -> Result<Config, String> {
    if (c.repo.is_empty() && c.owners.is_empty()) || c.repo.iter().any(|r| r.name.matches('/').count() != 1) {
        return Err("config needs owners = [..] or [[repo]] entries with name = \"owner/name\"".into());
    }
    if c.queue.batch_max == 0 || c.queue.poll_secs == 0 || c.queue.label.is_empty() || c.queue.label.contains('/') {
        return Err("batch_max and poll_secs must be > 0 and label a plain name".into());
    }
    if let Some(e) = c.queue.branch_prefix_problem() {
        return Err(e);
    }
    if let Some(e) = c.queue.landing_problem() {
        return Err(e);
    }
    if (1..60).contains(&c.queue.timeout_secs) {
        return Err(format!("queue.timeout_secs = {} is shorter than a minute: write 0 for no limit, or 60 and more", c.queue.timeout_secs));
    }
    c.queue.check()?;
    core::rules::check_settings(&c.queue)?;
    if let Err(problems) = rules::compile(&c.queue) {
        return Err(problems.iter().map(|p| format!("[queue] {p}")).collect::<Vec<_>>().join("; "));
    }
    schedule_problem(&c.queue)?;
    c.queue.check_actions()?;
    Ok(c)
}

/// What is wrong with the settings that schedule batches, in words that say what to write instead:
/// everything `Settings::schedule_problem` says, and the syntax of the patterns (the scopes' and the
/// capacities' names, in the one glob engine there is: `scopes::Glob`).
pub fn schedule_problem(q: &Settings) -> Result<(), String> {
    q.schedule_problem()?;
    scopes::check(&q.scopes)?;
    for k in q.capacities.keys() {
        scopes::Glob::new(k).map_err(|e| format!("queue.capacities: {e}"))?;
    }
    Ok(())
}

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// The files of comment-command memories that could not be read (moved aside as `.unread`).
pub fn unread_commands(state_dir: &str) -> Vec<String> {
    gh::commands_io::unread(state_dir)
}

/// What the switches gave up on after several tries, per repository.
pub fn switches_gave_up(state_dir: &str) -> Vec<String> {
    gh::commands_io::gave_up(state_dir)
}

/// Last resort around the comment commands: a panic that gets past the guards inside (one per
/// repository, one per comment) ends only this part of the pass, which says so. The lines it
/// would have said are lost.
pub fn guard(what: &str, f: impl FnOnce() -> Vec<String>) -> Vec<String> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)).unwrap_or_else(|_| vec![format!("{what}: this pass panicked, trying again next pass")])
}

fn stamp(t: u64) -> String {
    use std::fmt::Write;
    let mut out = String::new();
    match UNIX_EPOCH.checked_add(Duration::from_secs(t)).map(|at| write!(out, "{}", humantime::format_rfc3339_seconds(at))) {
        Some(Ok(())) => out,
        _ => t.to_string(),
    }
}

fn say(msg: &str) {
    println!("{} {msg}", stamp(now()));
}


fn key(r: &Repo) -> String {
    format!("{}@{}", r.name.to_lowercase(), r.base.as_deref().unwrap_or(""))
}

/// The queue of another entry that lands on the same base branch of the same repository, once the base is
/// known (`owner/name@` for the default branch and `owner/name@main` can be the same one): two would share the
/// state file, the test branches and the landings, so the second is not opened, and the line says which.
fn twin(queues: &BTreeMap<String, Queue>, key: &str, q: &Queue) -> Option<String> {
    let other = queues.iter().find(|(k, o)| k.as_str() != key && o.name.to_lowercase() == q.name.to_lowercase())?.0;
    Some(format!("{}: not opened: the queue {other} lands on the same base branch, and two queues on one base would share its state, test branches and landings: keep one of the two entries", q.name))
}

struct Queue {
    name: String,
    /// The repository and the base branch it lands on, as `open.json` keeps them.
    repo: Repo,
    hub: Box<dyn Hub>,
    state: State,
    path: String,
    last: String,
    /// Why its branches could not be removed the last time, so the reason is said once.
    tidy_err: String,
    /// Where the event log of this queue is written and what the next events need to know.
    /// None for a dry run, which writes nothing.
    log: Option<(String, events::Track)>,
    log_err: String,
    /// What it shows on pull requests; None when switched off.
    surf: Option<Surf>,
    /// What this queue lands, when the repository chose it (`merge_method_from_repository`): whether
    /// batches hold merge commits and the most pull requests a batch takes. None: the config's.
    lands: Option<(bool, usize)>,
    /// `timeout_auto`: the time limit read from this queue's own CI times; None when it is off.
    auto: Option<stats::timeout::Auto>,
    /// Settles conflicts by rule and shows it; None when no rule is in force for the repository.
    conflicts: Option<gh::conflict_io::Runner>,
    /// The passes in a row that panicked, and the last one's words.
    panics: Panics,
    /// When the saved state was last written (see `pass::save_due`).
    saved_at: u64,
}

/// The names a queue works under: the branches it makes on the repository, each kind under a prefix of its own,
/// so that no branch of one base can be the name of another base's (a base called `main-land` has branches
/// under the prefixes, not beside those of `main`).
fn branch_names(q: &Settings, repo: &str, base: &str) -> gh::Names {
    gh::Names { repo: repo.to_string(), base: base.to_string(), label: q.label.clone(), build_branch: q.build_branch(base), test_branch: q.test_branch(base), land_branch: q.land_branch(base) }
}

fn open(cfg: &Config, r: &Repo, token: &str, write: bool, held: &Option<Held>, shared: &gh::labelled::Shared) -> Result<Queue, String> {
    let names = |base: &str| branch_names(&cfg.queue, &r.name, base);
    let base = match &r.base {
        Some(b) => b.clone(),
        None => shared.default_branch(&r.name, &cfg.queue.label, &mut gh::Reader::new(names(""), token).sharing(shared), Mono::now())?,
    };
    let mut reader = gh::Reader::new(names(&base), token).sharing(shared);
    reader.held = held.clone();
    reader.legacy_comment = !cfg.queue.show_state;
    let rules = rules::compile(&cfg.queue).ok().map(Arc::new);
    reader.rules = rules.clone();
    reader.queue_on = cfg.queue.enabled || write;
    gh::budget::set_per_minute(cfg.queue.requests_per_minute);
    reader.window = (cfg.queue.batch_max * 3).max(20);
    // What is known of each pull request itself is kept on disk: a restart does not look again.
    let memo_path = gh::facts::memo_file(&cfg.state_dir, &r.name, &base);
    let (memo, said) = gh::facts::FactsMemo::load(&memo_path);
    reader.memos.parts = memo;
    reader.note = said.map(|s| format!("facts file {s}"));
    reader.memo_path = Some(memo_path);
    reader.way.how = method::How::of(&cfg.queue);
    let mut lands = None;
    if cfg.queue.merge_method_from_repository || cfg.queue.commit_title_from_repository || cfg.queue.commit_body_from_repository {
        let policy = gh::repo_policy::read(&mut reader, &r.name)?;
        reader.way.how = method::How::from_repository(&cfg.queue, &policy).map_err(|e| format!("{}: not opened: {e}", r.name))?;
        let how = &reader.way.how;
        lands = cfg.queue.merge_method_from_repository.then(|| (how.method.merge_commits(), if how.rebases() { 1 } else { cfg.queue.batch_max }));
    }
    reader.stack = gh::stack_io::StackIo::from_settings(&cfg.queue);
    reader.state_path = write.then(|| state_path(&cfg.state_dir, &r.name, &base));
    reader.conflicts = gh::conflict_io::Shared::new(cfg.queue.rules_for(&r.name), &cfg.queue).placed(&r.name);
    let stem = state_path(&cfg.state_dir, &r.name, &base).rsplit('/').next().unwrap_or("queue").trim_end_matches(".json").to_string();
    let source = holds::Source::new(&cfg.queue, &cfg.state_dir, &r.name, &base);
    // A queue that writes also heals holds.json and removes the freezes that have ended from it.
    reader.rulebook.source = Some(if write { source.writing(events::path(&cfg.state_dir, &stem)) } else { source });
    let ejections = reader.ejections.clone();
    let surf = cfg.queue.show_state.then(|| {
        let mem_path = format!("{}/surface/{stem}.json", cfg.state_dir);
        let mem: surface::Memory = std::fs::read_to_string(&mem_path).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or_default();
        let mut io = gh::surface_io::Io::new(gh::Writer(gh::Reader::new(names(&base), token).sharing(shared)));
        io.w.0.me = mem.me.as_ref().map(who::Author::from_pair);
        Surf { set: cfg.queue.clone(), mem, mem_path, io, write, label: cfg.queue.label.clone(), ejections, taken: Vec::new(), err: String::new(), said: String::new(), report: Vec::new() }
    });
    let path = state_path(&cfg.state_dir, &r.name, &base);
    // Who the repository is now (a write queue only: a dry run moves and writes nothing).
    let id = if write { gh::Reader::new(names(&base), token).identity().ok() } else { None };
    let qname = format!("{}@{base}", r.name);
    if write {
        if let Some(line) = take_back_lost(&qname, &path, id.as_deref()) {
            say(&line);
        }
    }
    let mut state = load_state(&path, write, &mut |m| say(&format!("{qname}: {m}")))?;
    if let Some(line) = set_aside_if_another(&qname, &path, &state, id.as_deref()) {
        say(&line);
        state = State::default();
    }
    if state.repo_id.is_none() {
        state.repo_id = id;
    }
    let conflicts = gh::conflict_io::Runner::open(&cfg.queue, &reader.conflicts, names(&base), token, write, format!("{}/conflicts/{stem}.json", cfg.state_dir), shared);
    let hub: Box<dyn Hub> = if write { Box::new(gh::Writer(reader)) } else { Box::new(gh::ReadOnly(reader)) };
    let mut hub = gh::scoped::Scoped::wrap(hub, gh::Reader::new(names(&base), token).sharing(shared), write, &cfg.queue.scopes)?;
    // A reload tries the merges again: what a refusal said of them was said of the repository then.
    state.no_merge = None;
    let auto = cfg.queue.timeout_auto.then(|| stats::timeout::Auto::new(events::path(&cfg.state_dir, &stem)));
    let log = write.then(|| {
        let file = events::path(&cfg.state_dir, &stem);
        let mut track = events::Track::replay(&events::read_file(&file).0);
        // A landing the state holds and the log lacks (stopped between the two writes) is written once.
        let missing = events::reconcile(&mut track, &format!("{}@{base}", r.name), now(), &state);
        if let Err(e) = events::append(&file, &missing, now()) {
            say(&format!("{}@{base}: the event log for `ci-pool queue --stats` could not be written: {e}", r.name));
        }
        (file, track)
    });
    seed(shared, &r.name, &cfg.queue.label, &state, surf.as_ref());
    hub.in_flight(&core::stack::in_flight(&state, &cfg.queue.label));
    Ok(Queue { name: format!("{}@{base}", r.name), repo: Repo { name: r.name.clone(), base: Some(base.clone()) }, hub, state, path, last: String::new(), tidy_err: String::new(), log, log_err: String::new(), surf, conflicts, lands, auto, panics: panics_from_status(&cfg.state_dir, &format!("{}@{base}", r.name)), saved_at: 0 })
}

/// The passes in a row that panicked, as the process before this one left them in `status.json`: a
/// restart does not forget a queue that panics every pass (the process may be restarted by whatever
/// supervises it each time). A file that is missing or does not say reads as none.
fn panics_from_status(dir: &str, name: &str) -> pass::Panics {
    let Some(v) = std::fs::read_to_string(format!("{dir}/status.json")).ok().and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok()) else { return pass::Panics::default() };
    let Some(q) = v["queues"].as_array().and_then(|a| a.iter().find(|q| q["name"].as_str().is_some_and(|n| n.eq_ignore_ascii_case(name)))) else { return pass::Panics::default() };
    pass::Panics { passes: q["panics"].as_u64().unwrap_or(0).min(u64::from(u32::MAX)) as u32, said: q["panic"].as_str().unwrap_or("").to_string() }
}

/// The queues in the order they take their turn: the same list starting one place later each pass.
fn rotated<T>(mut v: Vec<T>, turn: usize) -> Vec<T> {
    if !v.is_empty() {
        let at = turn % v.len();
        v.rotate_left(at);
    }
    v
}

/// What is left of the pool's free runners after a queue went from `before` to `after` batches in
/// test (a batch that ended frees a runner the pool will report next pass, not this one).
fn runners_left(free: Option<usize>, before: usize, after: usize) -> Option<usize> {
    free.map(|f| f.saturating_sub(after.saturating_sub(before)))
}

/// What a queue that opens from saved files holds, told to the shared reader: the batch under test,
/// the halves waiting, the held pull requests and the ones the surface shows as queued. The reader
/// has no listing yet, and its first read, if it says there are none or far fewer, is held against
/// this (`gh::labelled::Shared::seed`), not believed for being the first. Only what carries the label
/// itself is told: a member of a stack that is queued for the pull requests above it has none, is never in
/// the listing, and would make every first read look like a drop.
fn seed(shared: &gh::labelled::Shared, repo: &str, label: &str, state: &State, surf: Option<&Surf>) {
    let mut held: Vec<u64> = state.in_hand();
    held.extend(state.shown.keys().copied());
    held.extend(surf.iter().flat_map(|s| s.mem.prs.iter().filter(|(_, a)| !a.outcome).map(|(n, _)| *n)));
    // What the state recorded of the label the pull requests carry themselves says so only for this label.
    if state.own_label == label && !state.own.is_empty() {
        held.retain(|n| state.own.contains(n));
    }
    shared.seed(repo, label, &held);
}

/// Whether a queue still has something to do before it may be closed: a batch under test or waiting,
/// a landing by merge half done, a base to point or a stack to take out, a landing it has not finished (`core::owe`),
/// or pull requests that left it and have not been told so yet (only a queue that writes tells).
fn busy(q: &Queue) -> bool {
    q.state.in_flight() > 0 || !q.state.pending.is_empty() || q.state.prepared.is_some() || !q.state.expulsions.is_empty() || !q.state.retarget.is_empty() || !q.state.cascade.is_empty() || !q.state.closing.is_empty() || q.surf.as_ref().is_some_and(|s| s.write && s.mem.prs.values().any(|a| !a.outcome))
}

/// The words for what one step of a queue did.
fn describe(step: Result<Did, String>) -> String {
    match step {
        Ok(Did::Idle) => "idle".to_string(),
        Ok(Did::Waiting(p)) => format!("waiting for CI on {p:?}"),
        Ok(Did::Started(p)) => format!("testing {p:?}"),
        Ok(Did::Merged(p)) => format!("merged {p:?}"),
        Ok(Did::MergedKnown(p)) => format!("merged {p:?} without a test: CI already passed on exactly this content"),
        Ok(Did::MergedCombined(p)) => format!("merged {p:?} into a base that had moved: the two were not tested together"),
        Ok(Did::BaseInDoubt(p, why)) => format!("{why} (waiting: {p:?})"),
        Ok(Did::Recovering(why)) => format!("looking for a landing a stopped queue left open: {why}"),
        Ok(Did::Preparing(p)) => format!("made the merge of {p:?} into a base that had moved: it moves the base next"),
        Ok(Did::Unprepared(p, why)) => format!("gave up moving the base to the merge of {p:?}: {why}; judging them again on the base as it is"),
        Ok(Did::MergedAsTested(p, n)) => format!("merged {p:?} without a second test: the result is identical to #{n}, which is green"),
        Ok(Did::Split(a, z, _)) => format!("batch failed, testing {a:?} then {z:?}"),
        Ok(Did::Ejected(n, why)) => format!("took #{n} out: {why}"),
        Ok(Did::EjectedAll(p, why)) => format!("took {p:?} out: {why}"),
        Ok(Did::Filling(p, want, left)) => format!("{} of {want} ready, waiting up to {left}s more for the rest: {p:?}", p.len()),
        Ok(Did::StoppedEarly(p, names)) => format!("stopped the test of {p:?}: {} failed again, so the culprit is in it", names.join(", ")),
        Ok(Did::Rebuild(p)) => format!("base moved, rebuilding {p:?}"),
        Ok(Did::Held(h)) => format!("held: {}", h.iter().map(|(n, why)| format!("#{n} {why}")).collect::<Vec<_>>().join("; ")),
        Ok(Did::Frozen(why)) => format!("tested, landing held back: {why}"),
        Ok(Did::Paused(why)) => format!("paused: {why}"),
        Ok(Did::Scheduled(p, why)) => format!("{p:?} tested, landing held back: {why}"),
        Ok(Did::Yielded(kept, aside, why)) => format!("gave up the test branch to {kept:?}: {aside:?} wait, {why}"),
        Ok(Did::Retried(p, n, of)) => format!("CI was cancelled on {p:?}, running it again (attempt {n}{})", if of > 0 { format!(" of {of}") } else { String::new() }),
        Ok(Did::Refused(p, why, n, wait)) => format!("GitHub refuses to merge {p:?}: {why}; asking again {} (refused {n} times)", if wait == 0 { "at the next pass".to_string() } else { format!("in {wait}s") }),
        Ok(Did::RetriedRed(p, n, of)) => format!("CI failed on {p:?}, running the failed jobs again (attempt {n} of {of})"),
        Ok(Did::CalledOff(kept, gone)) => format!("stopped the test: {gone:?} left the queue, got a new commit or needs a review; going on with {kept:?}"),
        Ok(Did::Dropped(p, why)) => format!("batch failed, took {p:?} out: {why}"),
        Ok(Did::Preempted(batch, by, spent)) => format!("stopped the test of {batch:?} for {by:?}, whose priority is higher and whose rule allows it: the {spent}s of CI the batch had used are lost, and it is tested again after them"),
        Err(e) => e,
    }
}

#[cfg(test)]
fn tick(q: &mut Queue, lim: &Limits, keep: &dyn Keep) {
    tick_at(q, lim, keep, now())
}

/// One pass over a queue: as many steps as it takes to start every batch that may start now (one
/// step when batches are tested one at a time, as it always was, and one more when a landing by merge is
/// half done).
fn tick_at(q: &mut Queue, lim: &Limits, keep: &dyn Keep, t: u64) {
    let mut left = if lim.plan.parallel > 1 { lim.plan.parallel + 2 } else { 1 };
    let mut extra = true;
    while left > 0 {
        left -= 1;
        if !step_once(q, lim, keep, t) {
            break;
        }
        // A landing by merge whose commit is made moves the base in the next step: not one pass later.
        if left == 0 && extra && q.state.prepared.is_some() {
            (left, extra) = (1, false);
        }
    }
}

/// One step, its words, its events and what it shows. Whether it moved the queue on.
fn step_once(q: &mut Queue, lim: &Limits, keep: &dyn Keep, t: u64) -> bool {
    let before = q.state.clone();
    let own = own_limits(q, lim, t, true);
    let lim = &own;
    // The pass's one read of the ready pull requests (a filter of the repository's labelled read,
    // which every queue of the repository shares): the step, what the surface shows and the event
    // log all work on this one answer. A read that failed is no list: nothing is done on it.
    let read = core::read_ready(&q.state, q.hub.as_mut());
    // A repository that could not be reached for hours: nothing is done on it and nothing written to
    // it (the loop closes this queue).
    if q.hub.repo_lost() {
        return false;
    }
    // What left a batch for an unread fact: cleaned against the labelled ones before, written to the state after.
    if let Ok(r) = &read {
        q.hub.sync_unread(&mut q.state, Some(r), t);
    }
    let did = match &read {
        Ok(ready) => core::step(&mut q.state, q.hub.as_mut(), lim, t, ready),
        Err(e) => {
            q.state.telling = core::Round::default();
            q.state.telling.left = lim.told.max(1);
            Err(e.clone())
        }
    };
    q.hub.sync_unread(&mut q.state, None, t);
    q.hub.in_flight(&core::stack::in_flight(&q.state, &q.hub.queue_label()));
    // Saved before anything else is done with the step (what each pull request shows, the event log,
    // GitHub's answers to those): what the step did to the repository is on disk as soon as it can be,
    // so a stop in the rest of this function does not lose a landing the repository already has. A step
    // that only counted (seconds of a run, the last look) is written once in `pass::SAVE_EVERY_SECS`.
    let moved = q.state != before;
    let mut saved: Option<State> = None;
    if save_due(&before, &q.state, q.saved_at, t) {
        match keep.state(&q.path, &q.state) {
            Ok(()) => {
                q.saved_at = t;
                saved = Some(q.state.clone());
            }
            Err(e) => say(&format!("{}: {e}", q.name)),
        }
    }
    let (mut shown, _) = match &read {
        Ok(ready) => surface_pass(q, &before, &did, t, lim, ready, keep),
        Err(_) => (Vec::new(), Vec::new()),
    };
    if let Ok(r) = &read {
        shown.extend(guard_pass(q, Some(r)));
    }
    let found = q.conflicts.as_mut().map(|c| c.tick(q.hub.as_mut(), &q.name, t)).unwrap_or_default();
    if let Some((file, track)) = q.log.as_mut() {
        let ready: Option<Vec<u64>> = read.as_ref().ok().map(|v| v.iter().map(|p| p.number).collect());
        let ejected = q.surf.as_ref().map(|s| s.taken.clone()).unwrap_or_default();
        let mut evs = events::derive(track, &q.name, t, lim.batch_max, lim.plan.parallel, &before, &did, &q.state, ready.as_deref(), &ejected);
        evs.extend(found.into_iter().map(|d| events::Event { t, queue: q.name.clone(), kind: events::Kind::Conflict { pr: d.pr, lands: d.lands, settled: d.settled, files: d.files } }));
        notify::post(&evs);
        metrics::post(&evs);
        match keep.events(file, &evs, t) {
            Ok(()) => q.log_err.clear(),
            Err(e) if e != q.log_err => {
                say(&format!("{}: the event log for `ci-pool queue --stats` could not be written: {e}", q.name));
                q.log_err = e;
            }
            Err(_) => {}
        }
    }
    let ok = did.is_ok();
    // Only a pass that tried a step says anything of the queue's health: one the rate limit holds
    // (`stopped`) does not, nor does a panic or an early return (they never get here).
    let tried = q.hub.stopped().is_none().then(|| did.as_ref().err().map(|e| (e.clone(), q.hub.cause().unwrap_or_default())));
    note_failing(q, tried, t);
    let line = describe(did);
    if let Some(sf) = q.surf.as_mut() {
        let text = shown.join("\n");
        if !sf.write && !shown.is_empty() && text != sf.said {
            for l in &shown {
                say(&format!("{}: would show {l}", q.name));
            }
        }
        sf.said = text;
    }
    if let Some(n) = q.hub.note() {
        say(&format!("{}: {n}", q.name));
    }
    // What the pass wrote at its end that a restart needs (what the failing run says, who was told) is saved
    // here, when it differs from what the first save of this step wrote.
    if save_due(saved.as_ref().unwrap_or(&before), &q.state, q.saved_at, t) {
        match keep.state(&q.path, &q.state) {
            Ok(()) => q.saved_at = t,
            Err(e) => say(&format!("{}: {e}", q.name)),
        }
    }
    if line != q.last {
        say(&format!("{}: {line}", q.name));
        q.last = line;
    }
    ok && moved
}

/// The last `days` days up to `to` (seconds since the epoch), including both retained command logs.
pub fn stats(state_dir: &str, days: u64, to: u64) -> Result<(stats::Stats, usize), String> {
    let (evs, bad) = events::read_dir(state_dir);
    let mut s = stats::compute(&evs, to.saturating_sub(days * 86400), to);
    for name in ["commands.log.old", "commands.log"] {
        let path = format!("{state_dir}/commands/{name}");
        match std::fs::read_to_string(&path) {
            Ok(text) => s.commands.add_log(&text, s.from, to),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(format!("read {path}: {e}")),
        }
    }
    Ok((s, bad))
}

/// What one pass found out about where there is work.
struct Wanted {
    /// The queues that have work: the listed repositories, and every (repository, base) that has a
    /// non-draft pull request with the label.
    repos: Vec<Repo>,
    /// The repositories (lower case) whose listing was read without error in this pass. A queue is
    /// closed only on the word of a listing that is in this set, never on a failed or missing one.
    settled: HashSet<String>,
    /// What stopped some of it, and what a bound cut: for the log (once each) and the status.
    problems: Vec<String>,
}

/// The reader that looks for work for all queues: it is not any queue's own.
fn scout(cfg: &Config, token: &str, shared: &gh::labelled::Shared) -> gh::Reader {
    let names = gh::Names { repo: String::new(), base: String::new(), label: cfg.queue.label.clone(), build_branch: String::new(), test_branch: String::new(), land_branch: String::new() };
    gh::Reader::new(names, token).sharing(shared)
}

/// Which (repository, base) pairs have work. The repositories that may have some are the ones
/// the owners' search finds (at most once a minute, see `labelled::DISCOVER_EVERY`) and the ones
/// with a queue open; each is read once, through the pass's shared listing, and its queues are the
/// bases of the non-draft pull requests in it. A repository whose read failed keeps the queues its
/// last good read had and is not `settled`.
///
/// What a pass asks per repository is two conditional requests, so the repositories asked at every
/// pass are those that can have work: the ones with a queue open and the ones that had a labelled
/// pull request within `labelled::HOT_FOR`. One the search names that had none is read once, in
/// the pass the search ran (its cadence, `labelled::DISCOVER_EVERY`), and joins the others if it
/// turns out to have some. A repository the search does not name costs nothing.
fn wanted(cfg: &Config, shared: &gh::labelled::Shared, net: &mut dyn gh::labelled::Net, roots: &mut gh::label_io::Roots, open: &[String], now: Mono) -> Wanted {
    roots.begin();
    let mut out = Wanted { repos: cfg.repo.clone(), settled: HashSet::new(), problems: Vec::new() };
    let label = cfg.queue.label.clone();
    // Every repository that may have work, and whether it is asked at every pass (a queue is open).
    let mut names: BTreeMap<String, (String, bool, bool)> = BTreeMap::new();
    for owner in &cfg.owners {
        let found = shared.discover(owner, &label, net, now);
        out.problems.extend(found.problem);
        for r in found.repos {
            let e = names.entry(r.to_lowercase()).or_insert((r, false, false));
            e.2 |= found.ran;
        }
    }
    for r in open {
        names.entry(r.to_lowercase()).or_insert_with(|| (r.clone(), true, false)).1 = true;
    }
    for (lower, (name, queue_open, searched_now)) in names {
        // A rate limit hit on the way holds the rest: the loop says so and waits.
        if shared.waiting(now).is_some() {
            break;
        }
        if !(queue_open || searched_now || shared.hot(&name, &label, now)) {
            continue;
        }
        let (list, read) = match shared.read(&name, &label, net, now) {
            Ok(list) => (Some(list), true),
            Err(e) => {
                out.problems.push(e);
                (shared.known(&name, &label), false)
            }
        };
        let (bases, complete) = roots.bases(shared, net, &name, list.as_ref().map_or(&[], |l| l.as_slice()), &mut out.problems);
        // Only a listing read without error whose every queue was told is the word of what is there.
        if read && complete {
            out.settled.insert(lower);
        }
        let new: Vec<Repo> = bases.into_iter().filter(|b| !out.repos.iter().any(|r| r.name.eq_ignore_ascii_case(&name) && r.base.as_deref() == Some(b.as_str()))).map(|b| Repo { name: name.clone(), base: Some(b) }).collect();
        out.repos.extend(new);
    }
    out
}

/// The queues that may be closed (their branches removed): those with nothing in flight, whose
/// repository was read without error in this pass and which that read gave no work. A repository
/// whose read failed or was cut is not in `settled`, so nothing of it is closed on a guess.
/// Each queue is (key, repository, whether a batch is in flight or waits).
fn closable<'a>(queues: impl Iterator<Item = (&'a str, &'a str, bool)>, live: &[String], settled: &HashSet<String>) -> Vec<String> {
    queues.filter(|(k, repo, busy)| !busy && settled.contains(&repo.to_lowercase()) && !live.iter().any(|l| l == k)).map(|(k, _, _)| k.to_string()).collect()
}

/// The (repository, base branch) pairs that have a labelled pull request now: the queues that
/// are in use. A pass that could not read all of them is an error, not a shorter list.
pub fn in_use(cfg: &Config, token: &str) -> Result<Vec<(String, String)>, String> {
    let shared = gh::labelled::Shared::default();
    let w = wanted(cfg, &shared, &mut scout(cfg, token, &shared), &mut gh::label_io::Roots::new(token), &[], Mono::now());
    if !w.problems.is_empty() {
        return Err(w.problems.join("; "));
    }
    Ok(w.repos.into_iter().filter_map(|r| Some((r.name, r.base?))).collect())
}

pub use gh::land_io::landing;

/// The limits of one queue at `t`: with `timeout_auto` its time limit comes from its own CI times
/// (`stats::timeout`). `say`: log the limit when it is new or changed.
fn own_limits(q: &mut Queue, lim: &Limits, t: u64, say_it: bool) -> Limits {
    let mut own = lim.clone();
    if let Some((merge_commits, batch_max)) = q.lands {
        (own.plan.merge_commits, own.batch_max) = (merge_commits, batch_max);
    }
    let Some(a) = q.auto.as_mut() else { return own };
    let (secs, changed) = a.limit(t);
    if let Some(m) = changed.filter(|_| say_it) {
        say(&format!("{}: {m}", q.name));
    }
    Limits { timeout_secs: secs, ..own }
}

/// The limits the config sets. A merge method that rebases lands one pull request a batch, whatever
/// `batch_max` says (validation says so too, but the code does not lean on it).
fn limits(cfg: &Config) -> Limits {
    let q = &cfg.queue;
    let plan = core::Plan {
        batch_min: q.batch_min,
        sizing: q.batch_sizing,
        wait_secs: q.batch_max_wait_secs,
        split: q.split,
        rounds_cap: q.batch_max_failure_resolution_attempts,
        parallel: q.max_parallel_checks,
        follow_pool: q.parallel_checks_follow_pool,
        pool_free: None,
        mode: q.mode,
        skip_intermediate: q.skip_intermediate_results,
        group: q.group_batches,
        caps: q.capacities.clone(),
        default_cap: q.default_capacity,
        fail_first: q.fail_first,
        fail_skip: q.fail_first_skip.clone(),
        merge_commits: q.merge_method.merge_commits(),
    };
    let batch_max = if q.merge_method.rebases(q.update_method_rebase) { 1 } else { q.batch_max };
    Limits { batch_max, timeout_secs: q.timeout_secs, no_ci_secs: q.no_ci_secs, skip_identical: q.skip_identical, reuse_red: q.reuse_red, retries: q.retries, backoff: core::Backoff { grace: q.refusal_grace, first_secs: q.refusal_wait_secs, cap_secs: q.refusal_cap_secs }, reset_on_external_merge: q.reset_on_external_merge == queue_settings::ResetOnExternalMerge::Always, told: q.status_writes_per_pass.max(1), rules: priority::rules(&q.priority_rules).unwrap_or_default(), max_interruptions: q.max_interruptions, plan }
}

/// The patterns of `[queue.scopes]` that match no file of the repository's default branch (one
/// tree read for each commit): a scope that never applies is silent, so `doctor` names it.
pub fn silent_patterns(scopes: &queue_settings::Scopes, repo: &str, token: &str) -> Result<Vec<String>, String> {
    let names = gh::Names { repo: repo.to_string(), base: String::new(), label: String::new(), build_branch: String::new(), test_branch: String::new(), land_branch: String::new() };
    let paths = gh::scoped::tree_paths(&mut gh::Reader::new(names, token))?;
    Ok(scopes::unmatched(scopes, &paths))
}

/// What a dry run says about one queue.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct Planned {
    pub queue: String,
    pub would: String,
    /// What each pull request would show: its check run title, summary and labels.
    pub show: Vec<String>,
    /// The same as data: the report of each pull request, as the comment would carry it.
    pub report: Vec<serde_json::Value>,
}

/// What one pass of `run` would do for each queue that has work, as the words a dry run logs.
/// Reads GitHub and the saved state; writes nothing, not even the state and status files, and
/// prints nothing.
pub fn plan(cfg: &Config, token: &str) -> Result<Vec<Planned>, String> {
    let lim = limits(cfg);
    let shared = gh::labelled::Shared::default();
    let w = wanted(cfg, &shared, &mut scout(cfg, token, &shared), &mut gh::label_io::Roots::new(token), &[], Mono::now());
    if w.repos.is_empty() && !w.problems.is_empty() {
        return Err(w.problems.join("; "));
    }
    let mut out = Vec::new();
    let mut opened: Vec<String> = Vec::new();
    for r in w.repos {
        match open(cfg, &r, token, false, &None, &shared) {
            Ok(q) if opened.contains(&q.name.to_lowercase()) => out.push(Planned { queue: q.name.clone(), would: format!("not opened: another entry lands on the same base branch ({})", q.name), show: Vec::new(), report: Vec::new() }),
            Ok(mut q) => {
                opened.push(q.name.to_lowercase());
                let before = q.state.clone();
                let t = now();
                let lim = own_limits(&mut q, &lim, t, false);
                let read = core::read_ready(&q.state, q.hub.as_mut());
                if let Ok(r) = &read {
                    q.hub.sync_unread(&mut q.state, Some(r), t);
                }
                let did = match &read {
                    Ok(ready) => core::step(&mut q.state, q.hub.as_mut(), &lim, t, ready),
                    Err(e) => Err(e.clone()),
                };
                q.hub.sync_unread(&mut q.state, None, t);
                let (mut show, report) = match &read {
                    Ok(ready) => surface_pass(&mut q, &before, &did, t, &lim, ready, &Look),
                    Err(_) => (Vec::new(), Vec::new()),
                };
                if let Ok(r) = &read {
                    show.extend(guard_pass(&mut q, Some(r)));
                }
                show.extend(q.hub.described());
                out.push(Planned { queue: q.name, would: describe(did), show, report });
            }
            Err(e) => out.push(Planned { queue: r.name, would: e, show: Vec::new(), report: Vec::new() }),
        }
    }
    for p in w.problems {
        out.push(Planned { queue: "(labelled pull requests)".into(), would: p, show: Vec::new(), report: Vec::new() });
    }
    // Comment commands seen, and what each would do (nothing is answered or saved).
    let listed_repos: Vec<String> = cfg.repo.iter().map(|r| r.name.clone()).collect();
    let said = guard("comment commands", || gh::commands_io::Commands::default().sharing(&shared).pass(&cfg.queue, &cfg.owners, &listed_repos, token, &cfg.state_dir, false, &stamp(now()), &stamp(now().saturating_sub(86400))));
    if !said.is_empty() {
        out.push(Planned { queue: "comment commands".into(), would: format!("{} to say", said.len()), show: said, report: Vec::new() });
    }
    // Comment commands seen, and what each would do (nothing is answered or saved).
    let listed_repos: Vec<String> = cfg.repo.iter().map(|r| r.name.clone()).collect();
    let said = guard("comment commands", || gh::commands_io::Commands::default().sharing(&shared).pass(&cfg.queue, &cfg.owners, &listed_repos, token, &cfg.state_dir, false, &stamp(now()), &stamp(now().saturating_sub(86400))));
    if !said.is_empty() {
        out.push(Planned { queue: "comment commands".into(), would: format!("{} to say", said.len()), show: said, report: Vec::new() });
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_panic_in_the_comment_commands_ends_only_that_part_of_the_pass() {
        let said = super::guard("comment commands", || {
            let name = "main-é";
            let _ = &name[..name.len() - 1];
            Vec::new()
        });
        assert_eq!(said, vec!["comment commands: this pass panicked, trying again next pass".to_string()]);
        assert_eq!(super::guard("x", || vec!["a".into()]), vec!["a".to_string()]);
    }

    use super::*;
    use crate::keep::Disk;

    #[test]
    fn config_defaults_and_validation() {
        assert!(parse("state_dir = \"s\"\nowners = [\"me\"]\n").unwrap().repo.is_empty());
        let c = parse("state_dir = \"s\"\n[[repo]]\nname = \"o/r\"\n").unwrap();
        assert_eq!((c.queue.label.as_str(), c.queue.batch_max, c.queue.poll_secs, c.repo[0].base.clone()), ("ready-to-merge", 4, 20, None));
        assert_eq!(c.queue.retries, 0);
        // A test is stopped for higher priorities twice at most, unless the setting says otherwise.
        assert_eq!(c.queue.max_interruptions, 2);
        assert_eq!(parse("state_dir = \"s\"\n[[repo]]\nname = \"o/r\"\n[queue]\nmax_interruptions = 0\n").unwrap().queue.max_interruptions, 0);
        assert_eq!(limits(&c).max_interruptions, 2);
        let d = Settings::default();
        assert!(c.queue == d && !d.enabled && d.show_state && d.check_run);
        assert_eq!((d.queued_label.as_str(), d.checking_label.as_str(), d.dequeued_label.as_str(), d.status_comments), ("queued", "", "dequeued", StatusComments::All));
        let c = parse("state_dir = \"s\"\n[[repo]]\nname = \"o/r\"\n[queue]\nstatus_comments = \"outcomes\"\nchecking_label = \"testing\"\n").unwrap();
        assert_eq!((c.queue.status_comments, c.queue.checking_label.as_str(), c.queue.queued_label.as_str()), (StatusComments::Outcomes, "testing", "queued"));
        assert!(parse("state_dir = \"s\"\n[[repo]]\nname = \"o/r\"\n[queue]\nstatus_comments = \"sometimes\"\n").is_err());
        assert!(parse("state_dir = \"s\"\n").is_err());
        assert!(parse("state_dir = \"s\"\n[[repo]]\nname = \"nope\"\n").is_err());
        assert!(parse("state_dir = \"s\"\nbatch_max = 0\n[[repo]]\nname = \"o/r\"\n").is_err());
        assert!(parse("state_dir = \"s\"\nbogus = 1\n[[repo]]\nname = \"o/r\"\n").is_err());
    }

    #[test]
    fn the_scheduling_settings_are_checked_with_the_fix_in_the_words() {
        let ok = |q: &str| parse(&format!("state_dir = \"s\"\nowners = [\"me\"]\n[queue]\n{q}\n"));
        assert!(ok("").is_ok());
        assert!(ok("batch_max = 8\nbatch_min = 2\nbatch_sizing = \"results\"\nmax_parallel_checks = 5\nsplit = \"multiway\"\nbatch_max_failure_resolution_attempts = 3").is_ok());
        assert!(ok("batch_max = 129").unwrap_err().contains("at most 128"));
        assert!(ok("batch_min = 9").unwrap_err().contains("batch_min"));
        assert!(ok("max_parallel_checks = 0").unwrap_err().contains("max_parallel_checks"));
        let web = "[queue.scopes.files.web]\ninclude = [\"web/**\"]";
        for mode in ["parallel", "isolated"] {
            // Without scopes, and with barrier files alone, which name no part of the repository.
            let e = ok(&format!("mode = \"{mode}\"\nmax_parallel_checks = 3")).unwrap_err();
            assert!(e.contains("queue.scopes.files") && e.contains("land without having been tested together"), "{e}");
            let e = ok(&format!("mode = \"{mode}\"\nmax_parallel_checks = 3\n[queue.scopes.barrier_files]\ninclude = [\"Cargo.lock\"]")).unwrap_err();
            assert!(e.contains("a files source"), "barrier files without scopes are refused too: {e}");
            assert!(ok(&format!("mode = \"{mode}\"\nmax_parallel_checks = 3\n{web}")).is_ok());
        }
        assert!(ok(&format!("mode = \"isolated\"\n{web}")).unwrap_err().contains("max_parallel_checks above 1"));
        assert!(ok(&format!("mode = \"isolated\"\nmax_parallel_checks = 3\nskip_intermediate_results = true\n{web}")).unwrap_err().contains("skip_intermediate_results"));
        assert!(ok("[queue.capacities]\nweb = 0").unwrap_err().contains("capacities"));
        assert!(ok("[queue.scopes.barrier_files]\ninclude = [\"{a,b\"]\n[queue.scopes.files.web]\ninclude = [\"web/**\"]").unwrap_err().contains("never closed"));
        assert!(ok("[queue.scopes.files.web]\ninclude = [\"/web/**\"]").unwrap_err().contains("can never match"));
        assert!(ok("[queue.scopes.manual]\nx = 1").is_err(), "keys of the other scopes settings are not here");
        assert!(ok("split = \"halves\"").is_err());
    }

    #[test]
    fn the_plan_follows_the_settings_and_keeps_the_old_behaviour_without_them() {
        let c = parse("state_dir = \"s\"\nowners = [\"me\"]\n").unwrap();
        let p = limits(&c).plan;
        let t = core::Plan::TODAY;
        assert_eq!((p.batch_min, p.sizing, p.wait_secs, p.split, p.rounds_cap, p.parallel, p.follow_pool, p.mode, p.skip_intermediate, p.group, p.default_cap, p.fail_first), (t.batch_min, t.sizing, t.wait_secs, t.split, t.rounds_cap, t.parallel, t.follow_pool, t.mode, t.skip_intermediate, t.group, t.default_cap, t.fail_first));
        assert!(p.caps.is_empty() && p.fail_skip.is_empty() && !p.independent());
        let c = parse("state_dir = \"s\"\nowners = [\"me\"]\n[queue]\nbatch_max = 6\nbatch_sizing = \"backlog\"\nbatch_max_wait_secs = 90\nmode = \"isolated\"\nmax_parallel_checks = 3\nparallel_checks_follow_pool = true\nfail_first = true\nbatch_max_failure_resolution_attempts = 0\n[queue.scopes.files.web]\ninclude = [\"web/**\"]\n").unwrap();
        let p = limits(&c).plan;
        assert_eq!((p.sizing, p.wait_secs, p.mode, p.parallel, p.follow_pool, p.fail_first, p.rounds_cap), (BatchSizing::Backlog, 90, Mode::Isolated, 3, true, true, Some(0)));
    }

    #[test]
    fn a_merge_method_that_rebases_batches_one_pull_request_whatever_batch_max_says() {
        let mut c = parse("state_dir = \"s\"\n[[repo]]\nname = \"o/r\"\n").unwrap();
        assert_eq!(limits(&c).batch_max, 4);
        for (m, update) in [(queue_settings::MergeMethod::Rebase, false), (queue_settings::MergeMethod::FastForward, false), (queue_settings::MergeMethod::Merge, true)] {
            (c.queue.merge_method, c.queue.update_method_rebase) = (m, update);
            assert_eq!(limits(&c).batch_max, 1, "{m:?} update_method_rebase={update}");
        }
    }

    #[test]
    fn a_config_with_squash_merge_method_and_update_method_rebase_is_rejected_by_the_landing_check() {
        let mut c = parse("state_dir = \"s\"\n[[repo]]\nname = \"o/r\"\n").unwrap();
        c.queue.update_method_rebase = true;
        c.queue.merge_method = queue_settings::MergeMethod::Squash;
        assert!(check(c).is_err());
    }

    /// What a batch lands as, per merge method: a merge commit that joins a moved base only where the method lands
    /// merge commits (`merge`, `merge-batch`); squash, rebase and fast-forward land what CI tested (a base that moved
    /// means the batch is built again), and the two that rebase take one pull request at a time.
    #[test]
    fn a_queue_whose_method_the_repository_chose_lands_by_that_method_not_the_configs() {
        let mut q = dry_queue(&[], State::default());
        let lim = limits(&parse("state_dir = \"s\"\n[[repo]]\nname = \"o/r\"\n").unwrap());
        assert!(lim.plan.merge_commits);
        q.lands = Some((false, 1));
        let own = own_limits(&mut q, &lim, 0, false);
        assert_eq!((own.plan.merge_commits, own.batch_max), (false, 1));
    }

    #[test]
    fn what_a_batch_may_land_as_follows_the_merge_method() {
        use queue_settings::MergeMethod as M;
        let mut c = parse("state_dir = \"s\"\n[[repo]]\nname = \"o/r\"\n").unwrap();
        for (m, joins, one_at_a_time) in [(M::Merge, true, false), (M::MergeBatch, true, false), (M::Squash, false, false), (M::Rebase, false, true), (M::FastForward, false, true)] {
            c.queue.merge_method = m;
            let lim = limits(&c);
            assert_eq!((lim.plan.merge_commits, lim.batch_max == 1), (joins, one_at_a_time), "{m:?}");
        }
    }

    /// Finding 27 of the seventh review: the test branch of the second slot of base `main` is `.../main@1`, which was also
    /// the test branch of a base called `main@1`: two queues wrote one branch.
    #[test]
    fn a_base_that_is_spelt_like_the_slot_of_another_has_branches_of_its_own() {
        let s = Settings::default();
        let bases = ["main", "main@1", "main@2", "main%401", "main%", "main%25", "rel/1", "rel@1/x"];
        let mut names = std::collections::BTreeMap::new();
        for b in bases {
            for slot in 0..4 {
                let test = gh::schedule::slot_branch(&s.test_branch(b), slot);
                if let Some(other) = names.insert(test.clone(), format!("{b} slot {slot}")) {
                    panic!("{test} is the test branch of {other} and of {b} slot {slot}");
                }
            }
            for (kind, name) in [("build", s.build_branch(b)), ("land", s.land_branch(b))] {
                if let Some(other) = names.insert(name.clone(), format!("{b} {kind}")) {
                    panic!("{name} is {other} and {b} {kind}");
                }
            }
        }
        assert_eq!((s.test_branch("main"), s.test_branch("rel/1")), ("merge-queue/test/main".to_string(), "merge-queue/test/rel/1".to_string()), "a name without @ or % is what it was");
    }

    #[test]
    fn the_branch_prefix_names_both_branches_and_what_is_no_branch_name_is_refused() {
        let s = Settings::default();
        assert_eq!((s.build_branch("main"), s.test_branch("rel/1"), s.test_branches()), ("merge-queue/build/main".to_string(), "merge-queue/test/rel/1".to_string(), "merge-queue/test/**".to_string()));
        let c = parse("state_dir = \"s\"\n[[repo]]\nname = \"o/r\"\n[queue]\nbranch_prefix = \"mq-\"\n").unwrap();
        assert_eq!((c.queue.build_branch("main"), c.queue.test_branch("main")), ("mq-build/main".to_string(), "mq-test/main".to_string()));
        for bad in ["", "refs/heads/mq/", "/mq/", "a..b/", "m q/", "mq~/"] {
            let e = parse(&format!("state_dir = \"s\"\n[[repo]]\nname = \"o/r\"\n[queue]\nbranch_prefix = \"{bad}\"\n")).unwrap_err();
            assert!(e.contains("branch_prefix") && e.contains("must not"), "{bad}: {e}");
        }
    }

    #[test]
    fn a_time_limit_is_none_or_at_least_a_minute() {
        let with = |s: u64| parse(&format!("state_dir = \"s\"\n[[repo]]\nname = \"o/r\"\n[queue]\ntimeout_secs = {s}\n"));
        assert!(with(0).is_ok() && with(60).is_ok());
        assert!(with(59).unwrap_err().contains("shorter than a minute"));
    }

    /// A hub that lists these pull requests; whether its label was treated as gone, whether its
    /// repository is lost, and what the queue told it was in flight.
    struct Seen(Vec<crate::core::Pr>, bool, bool, std::sync::Arc<std::sync::Mutex<Vec<Vec<u64>>>>);
    impl Seen {
        fn new(ready: Vec<crate::core::Pr>, gone: bool) -> Seen {
            Seen(ready, gone, false, Default::default())
        }
    }
    impl Hub for Seen {
        fn label_gone(&mut self) -> bool {
            self.1
        }
        fn repo_lost(&mut self) -> bool {
            self.2
        }
        fn in_flight(&mut self, numbers: &[u64]) {
            self.3.lock().unwrap().push(numbers.to_vec());
        }
        fn ready(&mut self) -> Result<Vec<crate::core::Pr>, String> {
            Ok(self.0.clone())
        }
        fn base_branch(&self) -> String {
            "main".into()
        }
        fn queue_label(&self) -> String {
            "ready-to-merge".into()
        }
        fn fresh(&mut self, _: &[u64]) -> Result<Vec<crate::core::Labelled>, String> {
            Err("read only".into())
        }
        fn checks(&mut self, _: &str) -> Result<crate::core::Verdict, String> {
            Ok(crate::core::Verdict::Green)
        }
        fn runs(&mut self, _: &str) -> Result<crate::core::Verdict, String> {
            Ok(crate::core::Verdict::Pending)
        }
        fn going(&mut self, _: &str) -> Result<bool, String> {
            Ok(true)
        }
        fn base_sha(&mut self) -> Result<String, String> {
            Ok("b".into())
        }
        fn tree(&mut self, _: &str) -> Result<String, String> {
            Ok("t".into())
        }
        fn build(&mut self, _: &str, _: &[crate::core::Pr]) -> Result<(String, Vec<u64>), String> {
            Err("read only".into())
        }
        fn start_test(&mut self, _: &str, _: usize) -> Result<(), String> {
            Err("read only".into())
        }
        fn fast_forward(&mut self, _: &str, _: crate::core::MoveToken) -> Result<bool, String> {
            Err("read only".into())
        }
        fn eject(&mut self, _: u64, _: &str) -> Result<(), String> {
            Err("read only".into())
        }
        fn retry(&mut self, _: &str) -> Result<bool, String> {
            Ok(false)
        }
        fn call_off(&mut self, _: &str) -> Result<(), String> {
            Ok(())
        }
        /// A hub that lists #9 could not follow the chain below it.
        fn needs(&self) -> Vec<core::stack::Need> {
            if self.0.iter().any(|p| p.number == 9) {
                vec![core::stack::Need { pr: Some(9), what: "the chain below #9 could not be followed".into(), fix: "ask again".into() }]
            } else {
                Vec::new()
            }
        }
    }

    /// What `tick` does with the pass's one read: ask the hub once, hand the list to the surface.
    fn shown_by(q: &mut Queue, before: &State, did: &Result<Did, String>, t: u64, lim: &Limits) -> (Vec<String>, Vec<serde_json::Value>) {
        q.state.telling.left = lim.told.max(1);
        let ready = q.hub.ready().unwrap();
        surface_pass(q, before, did, t, lim, &ready, &Look)
    }

    fn dry_queue(ready: &[u64], state: State) -> Queue {
        let names = gh::Names { repo: "o/r".into(), base: "main".into(), label: "ready-to-merge".into(), build_branch: "b".into(), test_branch: "t".into(), land_branch: "l".into() };
        let set = Settings { checking_label: "checking".into(), ..Settings::default() };
        let surf = Surf { set, mem: surface::Memory { avg_run: Some(600), ..Default::default() }, mem_path: String::new(), io: gh::surface_io::Io::new(gh::Writer(gh::Reader::new(names, "t"))), write: false, label: "ready-to-merge".into(), ejections: Default::default(), taken: Vec::new(), err: String::new(), said: String::new(), report: Vec::new() };
        let hub = Seen::new(ready.iter().map(|n| crate::core::Pr { number: *n, head_sha: format!("h{n}") }).collect(), false);
        // A path of its own under a temporary folder: a step that wrote the state of this queue (none does, it is given `Look`)
        // would write there, not into whatever folder the tests run in.
        let path = std::env::temp_dir().join(format!("mq-dry-queue-{}", std::process::id())).join("o_r@main.json").to_string_lossy().replace('\\', "/");
        Queue { name: "o/r@main".into(), repo: Repo { name: "o/r".into(), base: Some("main".into()) }, hub: Box::new(hub), state, path, last: String::new(), tidy_err: String::new(), log: None, log_err: String::new(), surf: Some(surf), conflicts: None, lands: None, auto: None, panics: Default::default(), saved_at: 0 }
    }

    #[test]
    fn a_dry_run_says_what_each_pull_request_would_show_and_gives_it_as_data_too() {
        let lim = Limits { batch_max: 2, timeout_secs: 0, no_ci_secs: 0, skip_identical: false, reuse_red: false, retries: 0, backoff: core::Backoff::TODAY, reset_on_external_merge: true, told: 20, rules: Vec::new(), max_interruptions: 2, plan: core::Plan::TODAY };
        let build = core::Build { base_sha: "b".into(), tip: "tip".into(), prs: vec![1, 2], heads: vec![], started: 100, ..core::Build::default() };
        let state = State { cur: Some(build), ..State::default() };
        let mut q = dry_queue(&[1, 2, 3], state.clone());
        let (lines, report) = shown_by(&mut q, &state, &Ok(Did::Waiting(vec![1, 2])), 160, &lim);
        assert_eq!(lines.len(), 3);
        assert!(lines[0].starts_with("#1: Running merge queue checks") && lines[0].contains("labels: checking, queued"), "{}", lines[0]);
        assert!(lines[2].starts_with("#3: In merge queue") && lines[2].contains("Position 3 of 3") && lines[2].contains("about 18 min") || lines[2].contains("about 19 min"), "{}", lines[2]);
        assert_eq!(report.iter().map(|r| r["state"].as_str().unwrap()).collect::<Vec<_>>(), vec!["testing", "testing", "queued"]);
        assert_eq!(report[2]["position"], 3);
        // A dry run writes nothing: no memory of what was shown.
        assert!(q.surf.as_ref().unwrap().mem.prs.is_empty());
        // What was taken out in this pass is shown with its code.
        let mut q = dry_queue(&[2], State::default());
        let (lines, report) = shown_by(&mut q, &state, &Ok(Did::Ejected(1, "merge conflict with the base branch".into())), 160, &lim);
        assert!(lines[0].starts_with("#1: Dequeued") && lines[0].contains("labels: dequeued"), "{}", lines[0]);
        assert_eq!(report[0]["reason"], "merge-conflict");
        // Switched off: nothing.
        let mut q = dry_queue(&[2], State::default());
        q.surf = None;
        assert_eq!(shown_by(&mut q, &state, &Ok(Did::Idle), 160, &lim).0.len(), 0);
    }

    #[test]
    fn a_pull_request_that_left_with_a_label_that_no_longer_exists_is_told_so_and_not_that_it_was_unlabelled() {
        let lim = Limits { batch_max: 2, timeout_secs: 0, no_ci_secs: 0, skip_identical: false, reuse_red: false, retries: 0, backoff: core::Backoff::TODAY, reset_on_external_merge: true, told: 20, rules: Vec::new(), max_interruptions: 2, plan: core::Plan::TODAY };
        for (gone, says) in [(false, "no longer labelled for the queue"), (true, "the label `ready-to-merge` no longer exists in this repository")] {
            let mut q = dry_queue(&[], State::default());
            q.hub = Box::new(Seen::new(Vec::new(), gone));
            // The surface showed #4 as queued; this pass the list is empty and nothing took it out itself.
            q.surf.as_mut().unwrap().mem.prs.insert(4, surface::Applied::default());
            let (lines, report) = shown_by(&mut q, &State::default(), &Ok(Did::Idle), 160, &lim);
            assert_eq!(lines.len(), 1, "{lines:?}");
            assert!(lines[0].starts_with("#4: Dequeued") && lines[0].contains(says), "{}", lines[0]);
            assert_eq!(report[0]["reason"], "pr-dequeued");
        }
    }

    #[test]
    fn with_the_label_gone_at_most_twenty_pull_requests_are_told_in_a_pass_and_the_queue_stays_open_for_the_rest() {
        let lim = Limits { batch_max: 2, timeout_secs: 0, no_ci_secs: 0, skip_identical: false, reuse_red: false, retries: 0, backoff: core::Backoff::TODAY, reset_on_external_merge: true, told: 20, rules: Vec::new(), max_interruptions: 2, plan: core::Plan::TODAY };
        let shown = |gone: bool, queued: u64| {
            let mut q = dry_queue(&[], State::default());
            q.hub = Box::new(Seen::new(Vec::new(), gone));
            q.surf.as_mut().unwrap().mem.prs.extend((1..=queued).map(|n| (n, surface::Applied::default())));
            shown_by(&mut q, &State::default(), &Ok(Did::Idle), 160, &lim).0.len()
        };
        assert_eq!(lim.told, 20, "the bound is the pass's one budget of writes, `[queue] status_writes_per_pass`");
        assert_eq!(shown(true, 30), 20, "30 were shown as queued, 20 are told in this pass");
        assert_eq!(shown(true, 20), 20);
        assert_eq!(shown(true, 7), 7);
        // Only the label being gone is bounded: pull requests that left one by one are told as they leave.
        assert_eq!(shown(false, 30), 30);
        // The rest follow: what the write of the first twenty records (`outcome`) is not told again.
        let mut q = dry_queue(&[], State::default());
        q.hub = Box::new(Seen::new(Vec::new(), true));
        q.surf.as_mut().unwrap().mem.prs.extend((1..=30).map(|n| (n, surface::Applied { outcome: n <= 20, ..Default::default() })));
        assert_eq!(shown_by(&mut q, &State::default(), &Ok(Did::Idle), 160, &lim).0.len(), 10);
        // And the queue is not closed while some are still to be told (a queue that writes: a dry run tells nobody).
        let mut q = dry_queue(&[], State::default());
        q.surf.as_mut().unwrap().mem.prs.extend((1..=3).map(|n| (n, surface::Applied { outcome: n <= 2, ..Default::default() })));
        assert!(!busy(&q), "a dry run does not tell, so it has nothing to wait for");
        q.surf.as_mut().unwrap().write = true;
        assert!(busy(&q));
        q.surf.as_mut().unwrap().mem.prs.get_mut(&3).unwrap().outcome = true;
        assert!(!busy(&q));
        let build = core::Build { base_sha: "b".into(), tip: "t".into(), prs: vec![1], heads: vec![], started: 1, tree: String::new(), tries: 0, ..core::Build::default() };
        q.state.cur = Some(build);
        assert!(busy(&q), "a batch in flight");
    }

    #[test]
    fn the_telling_of_a_label_that_is_gone_spends_the_one_budget_of_writes_whose_default_is_five() {
        let lim = limits(&parse("state_dir = \"s\"\nowners = [\"o\"]\n").unwrap());
        assert_eq!(lim.told, Settings::default().status_writes_per_pass);
        let mut q = dry_queue(&[], State::default());
        q.hub = Box::new(Seen::new(Vec::new(), true));
        q.surf.as_mut().unwrap().mem.prs.extend((1..=30).map(|n| (n, surface::Applied::default())));
        assert_eq!(shown_by(&mut q, &State::default(), &Ok(Did::Idle), 160, &lim).0.len(), lim.told.max(1), "as many as a pause tells in a pass");
    }

    #[test]
    fn a_pass_tells_the_reader_what_is_in_flight_after_its_step_and_does_nothing_for_a_lost_repository() {
        let lim = Limits { batch_max: 2, timeout_secs: 0, no_ci_secs: 0, skip_identical: false, reuse_red: false, retries: 0, backoff: core::Backoff::TODAY, reset_on_external_merge: true, told: 20, rules: Vec::new(), max_interruptions: 2, plan: core::Plan::TODAY };
        // The batch records its heads, and both of its members are still listed: it stays under test.
        let build = core::Build { base_sha: "b".into(), tip: "tip".into(), prs: vec![2, 1], heads: vec!["h2".into(), "h1".into()], started: 100, tree: String::new(), tries: 0, ..core::Build::default() };
        let state = State { cur: Some(build), pending: vec![core::Part::of(vec![3])].into(), ..State::default() };
        let mut q = dry_queue(&[1, 2, 3], state);
        let told = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let listed = vec![crate::core::Pr { number: 1, head_sha: "h1".into() }, crate::core::Pr { number: 2, head_sha: "h2".into() }];
        q.hub = Box::new(Seen(listed, false, false, told.clone()));
        tick(&mut q, &lim, &Look);
        let seen = told.lock().unwrap().clone();
        assert_eq!(seen.last(), Some(&vec![1, 2, 3]), "the batch and the half waiting, sorted: {seen:?}");
        // The same batch from a version that kept no heads is checked as far as it can be (who is
        // still queued): its member 2 left, so the test is called off, and what is in flight after the
        // step is what stays: the member kept, put first, and the half waiting.
        let build = core::Build { base_sha: "b".into(), tip: "tip".into(), prs: vec![2, 1], heads: vec![], started: 100, tree: String::new(), tries: 0, ..Default::default() };
        let mut old = dry_queue(&[1, 2, 3], State { cur: Some(build), pending: vec![core::Part::of(vec![3])].into(), ..State::default() });
        let told_old = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        old.hub = Box::new(Seen(vec![crate::core::Pr { number: 1, head_sha: "h1".into() }], false, false, told_old.clone()));
        tick(&mut old, &lim, &Look);
        assert_eq!(told_old.lock().unwrap().last(), Some(&vec![1, 3]), "{:?}", old.last);
        // A repository that could not be reached for hours: no step, nothing told, nothing said.
        let told = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        q.hub = Box::new(Seen(Vec::new(), false, true, told.clone()));
        let (state_before, last) = (q.state.clone(), q.last.clone());
        tick(&mut q, &lim, &Look);
        let seen = told.lock().unwrap().clone();
        assert!(seen.is_empty() && q.state == state_before && q.last == last, "told {seen:?}");
    }

    #[test]
    fn a_queue_that_opens_tells_the_reader_what_it_has_in_flight_so_that_a_read_without_one_of_them_is_held() {
        use gh::fake::Gh;
        let dir = std::env::temp_dir().join(format!("merge-queue-flight-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let state_dir = dir.to_str().unwrap().replace('\\', "/");
        let cfg = parse(&format!("state_dir = \"{state_dir}\"\nowners = [\"o\"]\n")).unwrap();
        let repo = Repo { name: "o/r".into(), base: Some("main".into()) };
        let build = core::Build { base_sha: "b".into(), tip: "t".into(), prs: vec![1], heads: vec![], started: 1, tree: String::new(), tries: 0, ..core::Build::default() };
        Disk.state(&state_path(&state_dir, "o/r", "main"), &State { cur: Some(build), ..State::default() }).unwrap();
        let shared = gh::labelled::Shared::default();
        let _q = open(&cfg, &repo, "token", false, &None, &shared).unwrap();
        let mut gh = Gh::default();
        for _ in 0..3 {
            gh.add("o/r", "main", true);
        }
        shared.begin_pass();
        assert_eq!(shared.read("o/r", &cfg.queue.label, &mut gh, Mono(1000)).unwrap().len(), 3);
        // The batch's one member loses its label: 3 to 2 is no drop, the member is what is missing.
        gh.unlabel("o/r", 1);
        shared.begin_pass();
        assert_eq!(shared.read("o/r", &cfg.queue.label, &mut gh, Mono(1005)).unwrap().len(), 3, "held");
        assert!(shared.take_notes().iter().any(|n| n.contains("lacks #1")));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn every_pull_request_a_queue_opens_with_is_told_to_the_reader_so_that_a_first_read_of_none_is_held() {
        use gh::fake::Gh;
        // Whether the first read of a repository with nothing labelled is held (an error), for a queue
        // that opens holding only this: a batch, a half still waiting, a held pull request, one the
        // surface shows as queued, one the surface already told the outcome of.
        let held = |state: State, shown: &[(u64, bool)]| {
            let mut q = dry_queue(&[], State::default());
            let sf = q.surf.as_mut().unwrap();
            for (n, outcome) in shown {
                sf.mem.prs.insert(*n, surface::Applied { outcome: *outcome, ..Default::default() });
            }
            let shared = gh::labelled::Shared::default();
            seed(&shared, "o/r", "ready-to-merge", &state, q.surf.as_ref());
            let mut gh = Gh::default();
            gh.open("o/r", 3);
            shared.begin_pass();
            shared.read("o/r", "ready-to-merge", &mut gh, Mono(1000)).is_err()
        };
        let build = core::Build { base_sha: "b".into(), tip: "t".into(), prs: vec![1], heads: vec![], started: 1, tree: String::new(), tries: 0, ..core::Build::default() };
        assert!(held(State { cur: Some(build), ..State::default() }, &[]), "the batch");
        assert!(held(State { pending: vec![core::Part::of(vec![2, 3])].into(), ..State::default() }, &[]), "the halves");
        assert!(held(State { shown: [(4, ("h".to_string(), "why".to_string()))].into(), ..State::default() }, &[]), "the held");
        assert!(held(State::default(), &[(5, false)]), "the surface's queued");
        assert!(!held(State::default(), &[(6, true)]), "one whose outcome was told has left");
        assert!(!held(State::default(), &[]), "a queue with nothing to doubt");
    }

    #[test]
    fn a_member_queued_only_for_the_pull_requests_above_it_is_not_held_against_the_first_read() {
        use gh::fake::Gh;
        let dir = std::env::temp_dir().join(format!("merge-queue-seed-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let state_dir = dir.to_str().unwrap().replace('\\', "/");
        let cfg = parse(&format!("state_dir = \"{state_dir}\"\nowners = [\"o\"]\n")).unwrap();
        let repo = Repo { name: "o/r".into(), base: Some("main".into()) };
        // A stack of ten under test, 1 to 9 queued for #10, which is the only one that carries the label.
        let build = core::Build { base_sha: "b".into(), tip: "t".into(), prs: (1..=10).collect(), heads: vec![], started: 1, tree: String::new(), tries: 0, ..Default::default() };
        let state = State { cur: Some(build), own: [10].into(), own_label: cfg.queue.label.clone(), ..State::default() };
        Disk.state(&state_path(&state_dir, "o/r", "main"), &state).unwrap();
        let (shared, mut gh) = (gh::labelled::Shared::default(), Gh::default());
        let q = open(&cfg, &repo, "token", false, &None, &shared).unwrap();
        assert_eq!(q.state.own.len(), 1);
        gh.open("o/r", 9);
        assert_eq!(gh.add("o/r", "main", true), 10);
        shared.begin_pass();
        let listed = shared.read("o/r", &cfg.queue.label, &mut gh, Mono(1000)).unwrap();
        assert_eq!(listed.iter().map(|p| p.number).collect::<Vec<_>>(), vec![10], "one labelled pull request is what is there, and a first read that says so is believed");
        // The same state written under another label (a reload) holds all ten against the first read.
        let other = State { own_label: "another".into(), ..state };
        Disk.state(&state_path(&state_dir, "o/r", "main"), &other).unwrap();
        let (shared, mut gh) = (gh::labelled::Shared::default(), Gh::default());
        open(&cfg, &repo, "token", false, &None, &shared).unwrap();
        gh.open("o/r", 9);
        gh.add("o/r", "main", true);
        shared.begin_pass();
        let e = shared.read("o/r", &cfg.queue.label, &mut gh, Mono(1000)).unwrap_err();
        assert!(e.contains("not believed") && e.contains("10"), "{e}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn opening_a_queue_tells_the_shared_reader_what_its_saved_state_holds() {
        use gh::fake::Gh;
        let dir = std::env::temp_dir().join(format!("merge-queue-opening-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let state_dir = dir.to_str().unwrap().replace('\\', "/");
        let cfg = parse(&format!("state_dir = \"{state_dir}\"\nowners = [\"o\"]\n")).unwrap();
        let repo = Repo { name: "o/r".into(), base: Some("main".into()) };
        let build = core::Build { base_sha: "b".into(), tip: "t".into(), prs: vec![1, 2], heads: vec![], started: 1, tree: String::new(), tries: 0, ..core::Build::default() };
        Disk.state(&state_path(&state_dir, "o/r", "main"), &State { cur: Some(build), ..State::default() }).unwrap();
        let shared = gh::labelled::Shared::default();
        let q = open(&cfg, &repo, "token", false, &None, &shared).unwrap();
        assert!(q.state.cur.is_some());
        // The first read, which finds nothing labelled, is held against the two the state lists.
        let mut gh = Gh::default();
        gh.open("o/r", 3);
        shared.begin_pass();
        let e = shared.read("o/r", &cfg.queue.label, &mut gh, Mono(1000)).unwrap_err();
        assert!(e.contains("not believed") && e.contains("2 were listed"), "{e}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_rule_without_a_label_may_not_stop_a_test() {
        let at = |rule: &str| parse(&format!("state_dir = \"s\"\n[[repo]]\nname = \"o/r\"\n[[queue.priority_rules]]\n{rule}\n"));
        for rule in ["title = \"*urgent*\"", "files = \"docs/*\"", "author = \"bot\""] {
            let e = at(&format!("{rule}\nallow_checks_interruption = true")).unwrap_err();
            assert!(e.contains("priority_rules[0]") && e.contains("allow_checks_interruption") && e.contains("`label`"), "{e}");
        }
        // The same rules that only order the queue are read, and so is an interrupting rule on a label.
        assert!(at("title = \"*urgent*\"\npriority = \"high\"").is_ok());
        assert!(at("label = \"urgent\"\nallow_checks_interruption = true").is_ok());
        assert!(at("label = \"urgent\"\ntitle = \"*x*\"\nallow_checks_interruption = true").is_ok());
    }

    #[test]
    fn what_a_hub_keeps_failing_to_read_is_a_need_of_its_queue_next_to_what_the_state_keeps_failing_at() {
        let mut st = State::default();
        st.cascade.push(core::Owed { gone: 1, why: "conflict".into(), tries: 2, last: "502".into(), until: 0 });
        let seen = Seen::new(vec![core::Pr { number: 9, head_sha: "h9".into() }], false);
        let needs = core::stack::queue_needs(&seen, &st, 0);
        assert_eq!(needs.iter().map(|n| n.pr).collect::<Vec<_>>(), vec![Some(1), Some(9)], "{needs:?}");
        // Pull requests that wait for the rest of their stack are one too once they have waited an hour: status and doctor read this.
        st.waiting.insert(5, core::Waiting { since: 0, on: 4, why: "#4 is not queued".into(), draft: false });
        let later = core::stack::queue_needs(&seen, &st, core::stack::WAIT_NEED);
        assert_eq!(later.iter().map(|n| n.pr).collect::<Vec<_>>(), vec![Some(1), Some(4), Some(9)], "{later:?}");
    }

    /// A queue with something still to do is not one to close: a base to point, a stack to take out.
    #[test]
    fn a_queue_with_a_base_to_point_or_a_stack_to_take_out_is_busy() {
        let mut st = State::default();
        assert!(!busy(&dry_queue(&[], st.clone())));
        st.retarget.insert(3, crate::stacks::Move { from: "b2".into(), to: "main".into() });
        assert!(busy(&dry_queue(&[], st.clone())));
        st.retarget.clear();
        st.cascade.push(core::Owed { gone: 1, why: "conflict".into(), tries: 0, last: String::new(), until: 0 });
        assert!(busy(&dry_queue(&[], st)));
        let waiting = State { pending: std::collections::VecDeque::from([core::Part::of(vec![3])]), ..State::default() };
        assert!(busy(&dry_queue(&[], waiting)));
    }

    /// What the reader is told is in flight is what carries the label itself: the members of a stack that are queued
    /// for the pull requests above them are in no listing, and would be missing from every first read.
    #[test]
    fn what_is_told_to_the_reader_as_in_flight_leaves_out_the_members_that_are_queued_for_the_ones_above_them() {
        let build = core::Build { base_sha: "b".into(), tip: "t".into(), prs: vec![1, 2, 3], heads: vec![], started: 1, tree: String::new(), tries: 0, ..Default::default() };
        let state = State { cur: Some(build), pending: std::collections::VecDeque::from([core::Part::of(vec![4, 5])]), own: [3, 5].into(), own_label: "ready-to-merge".into(), ..State::default() };
        assert_eq!(core::stack::in_flight(&state, "ready-to-merge"), vec![3, 5]);
        // What `own` says was read under another label (a reload): nothing is known of who carries this one, all are told.
        assert_eq!(core::stack::in_flight(&state, "other"), vec![1, 2, 3, 4, 5]);
        assert_eq!(core::stack::in_flight(&State::default(), "ready-to-merge"), Vec::<u64>::new());
        // Nothing known of who carries it (a hub that gives no layout): all are told, as before.
        let unknown = State { own: Default::default(), ..state.clone() };
        assert_eq!(core::stack::in_flight(&unknown, "ready-to-merge"), vec![1, 2, 3, 4, 5]);
    }

    /// GitHub for the discovery of a stack: the listing and the probes are `Gh`'s, the repository's default branch
    /// and the lookup of the pull request a head branch belongs to (a link of a chain) are answered here, or fail.
    struct Walks<'a> {
        gh: &'a mut gh::fake::Gh,
        fail: bool,
        asked: usize,
    }
    impl gh::labelled::Net for Walks<'_> {
        fn get(&mut self, path: &gh::wire::Path, etag: Option<&str>) -> gh::labelled::Reply {
            let said = path.as_str();
            let say = |body: serde_json::Value| gh::labelled::Reply { status: 200, etag: None, bytes: body.to_string().len(), body };
            if said == "/repos/me/a" {
                return say(serde_json::json!({"default_branch": "main"}));
            }
            if let Some(head) = said.strip_prefix("/repos/me/a/pulls?state=all&head=me%3A").and_then(|r| r.split('&').next()) {
                self.asked += 1;
                if self.fail {
                    return gh::labelled::Reply::none("connection reset");
                }
                let found: Vec<serde_json::Value> = self
                    .gh
                    .pulls
                    .iter()
                    .filter(|p| p.branch.as_deref() == Some(head))
                    .map(|p| serde_json::json!({"number": p.number, "state": "open", "draft": false, "body": p.body, "base": {"ref": p.base}, "head": {"ref": head, "sha": p.head, "repo": {"full_name": p.repo}}}))
                    .collect();
                return say(serde_json::json!(found));
            }
            self.gh.get(path, etag)
        }
        fn graphql(&mut self, query: &str, vars: &serde_json::Value) -> gh::labelled::Reply {
            self.gh.graphql(query, vars)
        }
    }

    /// #1 is on `main` and keeps the branch `lo1`; #2, which carries the label, stands on `lo1` and names #1.
    fn a_stack_of_two() -> gh::fake::Gh {
        let mut gh = gh::fake::Gh::default();
        gh.add("me/a", "main", false);
        gh.add("me/a", "lo1", true);
        gh.pulls[0].branch = Some("lo1".into());
        gh.pulls[1].branch = Some("hi1".into());
        gh.pulls[1].body = Some("Depends-On: #1".into());
        gh
    }

    #[test]
    fn the_queue_of_a_stack_is_found_on_the_branch_its_bottom_stands_on_and_a_chain_that_could_not_be_followed_keeps_the_repository_open() {
        let cfg = parse("state_dir = \"s\"\nowners = [\"me\"]\n").unwrap();
        let (shared, mut gh, mut roots) = (gh::labelled::Shared::default(), a_stack_of_two(), gh::label_io::Roots::new("t"));
        let names = vec!["me/a".to_string()];
        let mut pass = |gh: &mut gh::fake::Gh, fail: bool, at: u64| {
            shared.begin_pass();
            let mut net = Walks { gh, fail, asked: 0 };
            let w = wanted(&cfg, &shared, &mut net, &mut roots, &names, Mono(at));
            (w, net.asked)
        };
        // The top is on `lo1`, which is a pull request's branch, not a queue: the queue is on `main`.
        let (w, asked) = pass(&mut gh, false, 1000);
        assert_eq!((pairs(&w), w.settled.contains("me/a"), asked), (vec!["me/a@main".to_string()], true, 1), "{:?}", w.problems);
        // Asked again a pass later, nothing about it changed: the answer is kept, not asked for.
        let (w, asked) = pass(&mut gh, false, 1010);
        assert_eq!((pairs(&w), asked), (vec!["me/a@main".to_string()], 0));
        // A change of the pull request is asked again, and this time GitHub does not answer: no queue is named
        // for it, the repository is not settled (nothing of it is closed), and the reason is said once.
        gh.pulls[1].updated += 5;
        let (w, _) = pass(&mut gh, true, 1020);
        assert!(pairs(&w).is_empty() && !w.settled.contains("me/a"), "{:?} {:?}", pairs(&w), w.settled);
        assert!(w.problems.len() == 1 && w.problems[0].contains("me/a #2") && w.problems[0].contains("next pass"), "{:?}", w.problems);
        let (w, asked) = pass(&mut gh, false, 1030);
        assert!(w.problems.is_empty() && !w.settled.contains("me/a") && asked == 0, "said once, and not asked again at once: {:?} {asked}", w.problems);
        // The pull request changes, GitHub answers: the queue is back, the repository settled.
        gh.pulls[1].updated += 5;
        let (w, _) = pass(&mut gh, false, 1040);
        assert_eq!((pairs(&w), w.settled.contains("me/a")), (vec!["me/a@main".to_string()], true));
    }

    fn pairs(w: &Wanted) -> Vec<String> {
        let mut v: Vec<String> = w.repos.iter().map(|r| format!("{}@{}", r.name, r.base.as_deref().unwrap_or(""))).collect();
        v.sort();
        v
    }

    fn open_queues(keys: &[(&str, &str, bool)]) -> Vec<(String, String, bool)> {
        keys.iter().map(|(k, r, b)| (k.to_string(), r.to_string(), *b)).collect()
    }

    fn closable_of(queues: &[(String, String, bool)], w: &Wanted) -> Vec<String> {
        let live: Vec<String> = w.repos.iter().map(key).collect();
        closable(queues.iter().map(|(k, r, b)| (k.as_str(), r.as_str(), *b)), &live, &w.settled)
    }

    #[test]
    fn search_results_become_repository_and_base_pairs() {
        use gh::fake::Gh;
        let cfg = parse("state_dir = \"s\"\nowners = [\"o\"]\n").unwrap();
        let discover = |gh: &mut Gh| {
            let shared = gh::labelled::Shared::default();
            shared.begin_pass();
            wanted(&cfg, &shared, gh, &mut gh::label_io::Roots::new("t"), &[], Mono(1000))
        };
        let mut gh = Gh::default();
        assert!(pairs(&discover(&mut gh)).is_empty());
        for (repo, base) in [("o/a", "dev"), ("o/a", "dev"), ("o/a", "main"), ("o/b", "main")] {
            gh.add(repo, base, true);
        }
        let w = discover(&mut gh);
        assert!(w.problems.is_empty(), "{:?}", w.problems);
        assert_eq!(pairs(&w), ["o/a@dev", "o/a@main", "o/b@main"]);
    }

    #[test]
    fn a_read_that_failed_or_was_cut_cannot_close_a_queue_and_one_that_succeeded_can() {
        use gh::fake::Gh;
        let cfg = parse("state_dir = \"s\"\nowners = [\"me\"]\n").unwrap();
        let (shared, mut gh) = (gh::labelled::Shared::default(), Gh::default());
        for (repo, base) in [("me/a", "main"), ("me/a", "dev"), ("me/b", "main")] {
            gh.add(repo, base, true);
        }
        let queues = open_queues(&[("me/a@dev", "me/a", false), ("me/a@main", "me/a", false), ("me/b@main", "me/b", false), ("me/z@main", "me/z", false)]);
        let names: Vec<String> = queues.iter().map(|q| q.1.clone()).collect();
        let step = |gh: &mut Gh, now: u64| {
            shared.begin_pass();
            wanted(&cfg, &shared, gh, &mut crate::gh::label_io::Roots::new("t"), &names, Mono(now))
        };
        // Everything read: the three queues with work are live; the one with nothing (me/z) is the one to close.
        let w = step(&mut gh, 1000);
        assert_eq!(pairs(&w), vec!["me/a@dev", "me/a@main", "me/b@main"]);
        assert!(w.problems.is_empty() && w.settled.len() == 3, "{:?}", w.settled);
        assert_eq!(closable_of(&queues, &w), vec!["me/z@main"]);
        // GitHub does not answer for me/a: its queues keep what the last good read said and nothing
        // of it is closed, though the listing says nothing; me/z's read is as good as ever.
        gh.fail.insert("probe me/a".into(), 502);
        let w = step(&mut gh, 1010);
        assert_eq!(pairs(&w), vec!["me/a@dev", "me/a@main", "me/b@main"]);
        assert!(w.problems.len() == 1 && w.problems[0].contains("me/a") && !w.settled.contains("me/a"), "{:?} {:?}", w.problems, w.settled);
        assert_eq!(closable_of(&queues, &w), vec!["me/z@main"]);
        // A read that came back with data and an error together is a failed read too.
        gh.fail.clear();
        gh.partial.insert("me/a".into());
        gh.push("me/a", 1);
        let w = step(&mut gh, 1020);
        assert!(!w.settled.contains("me/a") && w.problems.len() == 1);
        assert_eq!(pairs(&w), vec!["me/a@dev", "me/a@main", "me/b@main"]);
        // A listing that never ends: the same.
        gh.partial.clear();
        gh.endless.insert("me/a".into());
        gh.push("me/a", 1);
        let w = step(&mut gh, 1030);
        assert!(!w.settled.contains("me/a") && w.problems[0].contains("twice"), "{:?}", w.problems);
        assert!(closable_of(&queues, &w).iter().all(|k| !k.starts_with("me/a")));
        // Read in full and empty: a drop to nothing is not believed at once (the previous listing
        // stands, so nothing is closed on it), and it is by a confirming read 30 s later that the
        // label is asked for, and found, and the queues may be closed (me/a's labels are all taken off).
        gh.endless.clear();
        for n in [1, 2] {
            gh.change("me/a", n, |p| p.labels.clear());
        }
        let w = step(&mut gh, 1100);
        assert!(w.problems.is_empty() && w.settled.contains("me/a"), "{:?}", w.problems);
        assert_eq!(pairs(&w), vec!["me/a@dev", "me/a@main", "me/b@main"], "the previous listing stands");
        assert_eq!(closable_of(&queues, &w), vec!["me/z@main"]);
        let w = step(&mut gh, 1100 + gh::labelled::CONFIRM_AFTER);
        assert!(w.problems.is_empty() && w.settled.contains("me/a"), "{:?}", w.problems);
        assert_eq!(pairs(&w), vec!["me/b@main"]);
        assert_eq!(closable_of(&queues, &w), vec!["me/a@dev", "me/a@main", "me/z@main"]);
    }

    #[test]
    fn after_a_restart_a_repository_that_cannot_be_read_has_no_work_listed_and_still_closes_nothing() {
        use gh::fake::Gh;
        // The queues of `open.json` are open again; GitHub does not answer for me/a, and there is no
        // last good read to say what it had. Without a listing, nothing says the queues are live:
        // only the rule that a queue is closed on a read that succeeded keeps them.
        let cfg = parse("state_dir = \"s\"\nowners = [\"me\"]\n").unwrap();
        let (shared, mut gh) = (gh::labelled::Shared::default(), Gh::default());
        gh.add("me/a", "main", true);
        gh.add("me/b", "main", true);
        gh.fail.insert("probe me/a".into(), 502);
        let queues = open_queues(&[("me/a@main", "me/a", false), ("me/b@main", "me/b", false), ("me/c@main", "me/c", false)]);
        let names: Vec<String> = queues.iter().map(|q| q.1.clone()).collect();
        shared.begin_pass();
        let w = wanted(&cfg, &shared, &mut gh, &mut crate::gh::label_io::Roots::new("t"), &names, Mono(5));
        assert_eq!(pairs(&w), vec!["me/b@main"], "nothing is known of me/a");
        assert_eq!(closable_of(&queues, &w), vec!["me/c@main"], "me/a stays, me/c was read and has nothing");
    }

    #[test]
    fn a_queue_with_a_batch_in_flight_or_waiting_is_not_closed_and_a_listed_repository_never_is() {
        let settled: HashSet<String> = ["o/r".to_string()].into();
        let queues = [("o/r@main", "O/R", true), ("o/r@dev", "O/R", false), ("o/r@", "O/R", false)];
        let live = vec!["o/r@".to_string()];
        assert_eq!(closable(queues.iter().copied(), &live, &settled), vec!["o/r@dev"]);
        // Not settled: nothing.
        assert!(closable(queues.iter().copied(), &live, &HashSet::new()).is_empty());
    }

    #[test]
    fn the_search_problem_and_a_listed_repository_are_reported_without_hiding_the_rest() {
        use gh::fake::Gh;
        let cfg = parse("state_dir = \"s\"\nowners = [\"me\"]\n[[repo]]\nname = \"x/listed\"\n").unwrap();
        let (shared, mut gh) = (gh::labelled::Shared::default(), Gh::default());
        gh.add("me/a", "main", true);
        gh.fail.insert("search".into(), 500);
        shared.begin_pass();
        let w = wanted(&cfg, &shared, &mut gh, &mut crate::gh::label_io::Roots::new("t"), &["me/a".to_string()], Mono(0));
        // The search did not answer: what is open is still read, the listed repository stays, the cause is named.
        assert_eq!(pairs(&w), vec!["me/a@main", "x/listed@"]);
        assert!(w.problems.len() == 1 && w.problems[0].contains("500"), "{:?}", w.problems);
        assert!(w.settled.contains("me/a"));
    }

    #[test]
    fn timestamps_and_state_paths() {
        assert_eq!(stamp(0), "1970-01-01T00:00:00Z");
        assert_eq!(stamp(1_797_235_200), "2026-12-14T08:00:00Z");
        assert_eq!(stamp(u64::MAX), u64::MAX.to_string());
        assert_eq!(state_path("d", "o/r", "main"), "d/o_r@main.json");
    }

    #[test]
    fn the_open_queues_are_found_again_after_a_restart() {
        let dir = std::env::temp_dir().join(format!("merge-queue-open-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let d = dir.to_str().unwrap();
        assert!(load_open(d, &Disk).unwrap().is_empty());
        let open = vec![Repo { name: "O/r".into(), base: Some("main".into()) }, Repo { name: "o/s".into(), base: Some("rel/1".into()) }];
        Disk.open_list(d, &open).unwrap();
        assert_eq!(load_open(d, &Disk).unwrap(), open);
        assert_eq!(key(&open[0]), "o/r@main");
        assert!(unread_list(d).is_none());
        // A list that cannot be understood is said and kept, not taken for an empty one.
        std::fs::write(format!("{d}/open.json"), "not json").unwrap();
        assert!(load_open(d, &Disk).unwrap_err().contains("moved to"));
        assert_eq!(std::fs::read_to_string(unread_list(d).unwrap()).unwrap(), "not json");
        assert!(load_open(d, &Disk).unwrap().is_empty());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Finding 30 of the seventh review: a dry run changes nothing, and a state written by the version before the
    /// queue kept its landings by merge (its `doubt` was a list of numbers) is read, not set aside.
    #[test]
    fn a_dry_run_moves_no_state_file_and_a_state_of_the_version_before_is_read_whole() {
        let dir = std::env::temp_dir().join(format!("merge-queue-state-dry-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let d = dir.to_str().unwrap().replace('\\', "/");
        let path = format!("{d}/o_r@main.json");
        std::fs::write(&path, "not json").unwrap();
        let mut said = Vec::new();
        assert_eq!(load_state(&path, false, &mut |m| said.push(m)).unwrap(), State::lost());
        assert!(said[0].contains("left where it is") && std::path::Path::new(&path).exists() && unread_states(&d).is_empty(), "{said:?}");
        // A valid state of the version before: `doubt` was the list of stack members not yet confirmed to have lost the label.
        std::fs::write(&path, r#"{"version": 1, "pending": [{"prs": [4], "round": 1, "from": "t", "suspects": [], "stacked": false, "drop_after": []}], "doubt": [7, 9]}"#).unwrap();
        said.clear();
        let st = load_state(&path, false, &mut |m| said.push(m)).unwrap();
        assert!(said.is_empty(), "a valid state is not unreadable: {said:?}");
        assert_eq!(st.pending.iter().map(|p| p.prs.clone()).collect::<Vec<_>>(), vec![vec![4]], "what the queue knew is kept");
        assert_eq!(st.doubt, core::Doubt::default());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_state_file_that_cannot_be_read_is_set_aside_and_a_newer_one_is_refused_not_emptied() {
        let dir = std::env::temp_dir().join(format!("merge-queue-state-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let d = dir.to_str().unwrap().replace('\\', "/");
        let path = format!("{d}/o_r@main.json");
        let mut said = Vec::new();
        let load = |said: &mut Vec<String>| load_state(&path, true, &mut |m| said.push(m));
        // No file: nothing in flight; a landing a stopped queue left open is looked for once (`recover`), and no
        // first failure is doubted: a queue that starts has not lost anything it knew of.
        assert_eq!(load(&mut said).unwrap(), State { recover: true, ..State::default() });
        // A state written and read back, with the version it was written at.
        let mut st = State::default();
        let failed = core::Build { tip: "t".into(), prs: vec![1, 2, 6], heads: vec!["h1".into(), "h2".into(), "h6".into()], ..core::Build::default() };
        st.splits.push(core::Inference::cut(&failed, &[vec![1, 2]], &[6], true));
        st.moves.push_back(core::BaseMove { before: "b0".into(), after: "b1".into(), scopes: vec!["web".into()], prs: vec![1] });
        st.pending.push_back(core::Part { prs: vec![1, 2], round: 2, from: "t".into(), suspects: vec!["unit".into()], stacked: true, drop_after: vec![9] });
        save_state(&path, &st).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert_eq!(serde_json::from_str::<serde_json::Value>(&text).unwrap()["version"], STATE_VERSION);
        assert_eq!(load(&mut said).unwrap(), st);
        assert!(said.is_empty() && unread_states(&d).is_empty());
        // A file of a newer program is not understood: the queue is not opened, the file stays.
        std::fs::write(&path, r#"{"version": 99, "pending": [], "something_new": 1}"#).unwrap();
        let e = load(&mut said).unwrap_err();
        assert!(e.contains("newer merge queue") && e.contains("update this program"), "{e}");
        assert!(std::fs::read_to_string(&path).unwrap().contains("something_new"), "it was not touched");
        // A file that cannot be read is moved aside, said, and the queue starts empty.
        std::fs::write(&path, "not json").unwrap();
        assert_eq!(load(&mut said).unwrap(), State::lost(), "what it merged untested is not known: the first failure on its base is doubted");
        assert!(said.len() == 1 && said[0].contains("moved to") && said[0].contains("starts empty"), "{said:?}");
        assert!(!std::path::Path::new(&path).exists());
        assert_eq!(unread_states(&d), vec![format!("{path}.unread")]);
        assert_eq!(std::fs::read_to_string(format!("{path}.unread")).unwrap(), "not json");
        // A queue holding its base red is found by what the state says, whatever else is in the directory.
        std::fs::write(&path, "not json").unwrap();
        let mut red = State::default();
        assert!(red_bases(&d).is_empty());
        red.doubt.red = Some(core::doubt::Red { commit: "c".into(), prs: vec![3, 5], since: 9, retests: 0, next: 900, tried: Vec::new() });
        save_state(&path, &red).unwrap();
        std::fs::write(format!("{d}/status.json"), r#"{"queues": []}"#).unwrap();
        let found = red_bases(&d);
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(found[0].1.contains("base branch is red since the merge of #3, #5"), "{found:?}");
        // So is one whose test of the base said nothing.
        let mut unsure = State::default();
        unsure.doubt.unsure = Some(core::doubt::Unsure { commit: "c".into(), tries: 2, next: 900, tried: Vec::new() });
        save_state(&path, &unsure).unwrap();
        let found = red_bases(&d);
        assert!(found.len() == 1 && found[0].1.contains("said nothing 2 times"), "{found:?}");
        save_state(&path, &State::default()).unwrap();
        assert!(red_bases(&d).is_empty());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_runners_the_pool_has_free_are_handed_out_in_turn_not_counted_by_every_queue() {
        // Four free runners; the first queue starts three batches, so the second is told one is left.
        let free = Some(4);
        let left = runners_left(free, 0, 3);
        assert_eq!(left, Some(1));
        assert_eq!(runners_left(left, 2, 4), Some(0), "a queue that starts more than is left leaves none");
        assert_eq!(runners_left(Some(0), 0, 1), Some(0), "never below none");
        assert_eq!(runners_left(Some(3), 4, 1), Some(3), "batches that ended free no runner within this pass");
        assert_eq!(runners_left(None, 0, 3), None, "a pool that says nothing limits nothing");
        // With what is left, the second queue may hold what it has plus that many, and at least one.
        let plan = |free| core::Plan { follow_pool: true, pool_free: free, parallel: 8, ..core::Plan::TODAY };
        assert_eq!(core::speculate::checks(&plan(left), 1), 2);
        assert_eq!(core::speculate::checks(&plan(Some(0)), 1), 1, "never below one, or nothing would be tested");
        // The queue that goes first changes from pass to pass.
        assert_eq!(rotated(vec!["a", "b", "c"], 0), vec!["a", "b", "c"]);
        assert_eq!(rotated(vec!["a", "b", "c"], 1), vec!["b", "c", "a"]);
        assert_eq!(rotated(vec!["a", "b", "c"], 4), vec!["b", "c", "a"]);
        assert!(rotated(Vec::<u8>::new(), 7).is_empty());
    }

    #[test]
    fn the_branches_of_one_base_are_never_the_branches_of_another() {
        let all = |n: &gh::Names| vec![n.build_branch.clone(), n.test_branch.clone(), n.land_branch.clone(), format!("{}-probe", n.build_branch), format!("{}@1", n.test_branch)];
        let q = Settings::default();
        let (a, b) = (branch_names(&q, "o/r", "main"), branch_names(&q, "o/r", "main-land"));
        for x in all(&a) {
            assert!(!all(&b).contains(&x), "{x} belongs to both");
        }
        assert_eq!(a.land_branch, "merge-queue/land/main");
        assert!(![&a.build_branch, &a.test_branch].contains(&&a.land_branch));
    }

    #[test]
    fn a_second_entry_for_the_base_branch_a_queue_serves_is_refused_and_says_which() {
        let q = dry_queue(&[1], State::default());
        let mut open: BTreeMap<String, Queue> = BTreeMap::new();
        open.insert("o/r@".into(), q);
        // The same repository and base under another entry (the default branch and `main`), in other letters too.
        let twin_of = dry_queue(&[1], State::default());
        let why = twin(&open, "o/r@main", &twin_of).expect("refused");
        assert!(why.contains("o/r@main") && why.contains("o/r@ lands on the same base branch") && why.contains("keep one of the two entries"), "{why}");
        // The queue itself is not its own twin, and another base is another queue.
        assert!(twin(&open, "o/r@", &twin_of).is_none());
        let mut other_base = dry_queue(&[1], State::default());
        other_base.name = "o/r@release".into();
        assert!(twin(&open, "o/r@release", &other_base).is_none());
    }

    #[test]
    fn a_landing_the_state_holds_and_the_log_lacks_is_written_once_when_the_queue_starts() {
        let mut st = State::default();
        st.doubt.seq = 1;
        st.doubt.landings.push(core::doubt::Landed { seq: 1, commit: "m1".into(), prs: vec![4, 5], with: vec![] });
        let mut track = events::Track::default();
        let evs = events::reconcile(&mut track, "o/r@main", 10, &st);
        let kinds: Vec<_> = evs.iter().map(|e| e.kind.clone()).collect();
        assert_eq!(kinds, vec![events::Kind::Landed { prs: vec![4, 5], tested: true }, events::Kind::Combined { prs: vec![4, 5], commit: "m1".into() }]);
        // Written, and read back from the log: not written again.
        let mut replayed = events::Track::replay(&evs);
        assert!(events::reconcile(&mut replayed, "o/r@main", 11, &st).is_empty());
        assert!(events::reconcile(&mut track, "o/r@main", 11, &st).is_empty());
        // A landing the step logged (the event carries its commit) is not written again either.
        let mut logged = events::Track::default();
        let did = Ok(core::Did::MergedCombined(vec![4, 5]));
        let before = State::default();
        let made = events::derive(&mut logged, "o/r@main", 10, 4, 1, &before, &did, &st, Some(&[]), &[]);
        assert!(made.iter().any(|e| matches!(&e.kind, events::Kind::Combined { commit, .. } if commit == "m1")));
        assert!(events::reconcile(&mut logged, "o/r@main", 12, &st).is_empty());
    }

    /// A hub that starts whatever it is asked to, and stops the process in `label_gone`: the first
    /// thing the pass over what each pull request shows asks, after the step itself.
    struct StopsAfterTheStep(u32);
    impl Hub for StopsAfterTheStep {
        fn base_branch(&self) -> String {
            "main".into()
        }
        fn queue_label(&self) -> String {
            "ready-to-merge".into()
        }
        fn fresh(&mut self, numbers: &[u64]) -> Result<Vec<crate::core::Labelled>, String> {
            Ok(numbers.iter().map(|n| crate::core::Labelled { number: *n, head: format!("h{n}"), base: "main".into(), labels: vec!["ready-to-merge".into()], ..Default::default() }).collect())
        }
        fn label_gone(&mut self) -> bool {
            panic!("stopped in the pass over what each pull request shows");
        }
        fn ready(&mut self) -> Result<Vec<crate::core::Pr>, String> {
            self.0 += 1;
            Ok(vec![crate::core::Pr { number: 1, head_sha: "h1".into() }])
        }
        fn checks(&mut self, _: &str) -> Result<crate::core::Verdict, String> {
            Ok(crate::core::Verdict::Green)
        }
        fn runs(&mut self, _: &str) -> Result<crate::core::Verdict, String> {
            Ok(crate::core::Verdict::Pending)
        }
        fn going(&mut self, _: &str) -> Result<bool, String> {
            Ok(true)
        }
        fn base_sha(&mut self) -> Result<String, String> {
            Ok("b".into())
        }
        fn tree(&mut self, _: &str) -> Result<String, String> {
            Ok("t".into())
        }
        fn build(&mut self, _: &str, prs: &[crate::core::Pr]) -> Result<(String, Vec<u64>), String> {
            Ok(("tip".into(), prs.iter().map(|p| p.number).collect()))
        }
        fn start_test(&mut self, _: &str, _: usize) -> Result<(), String> {
            Ok(())
        }
        fn fast_forward(&mut self, _: &str, _: crate::core::MoveToken) -> Result<bool, String> {
            Ok(true)
        }
        fn eject(&mut self, _: u64, _: &str) -> Result<(), String> {
            Ok(())
        }
        fn retry(&mut self, _: &str) -> Result<bool, String> {
            Ok(false)
        }
        fn call_off(&mut self, _: &str) -> Result<(), String> {
            Ok(())
        }
    }

    /// A repository where the base moved under a green batch that shares no scope with what moved it.
    struct MovedUnderIt {
        base: String,
        asked: u32,
    }
    impl Hub for MovedUnderIt {
        fn base_branch(&self) -> String {
            "main".into()
        }
        fn queue_label(&self) -> String {
            "ready-to-merge".into()
        }
        fn fresh(&mut self, numbers: &[u64]) -> Result<Vec<crate::core::Labelled>, String> {
            Ok(numbers.iter().map(|n| crate::core::Labelled { number: *n, head: format!("h{n}"), base: "main".into(), labels: vec!["ready-to-merge".into()], ..Default::default() }).collect())
        }
        fn ready(&mut self) -> Result<Vec<crate::core::Pr>, String> {
            Ok(vec![crate::core::Pr { number: 2, head_sha: "h2".into() }])
        }
        fn checks(&mut self, _: &str) -> Result<crate::core::Verdict, String> {
            Ok(crate::core::Verdict::Green)
        }
        fn runs(&mut self, _: &str) -> Result<crate::core::Verdict, String> {
            Ok(crate::core::Verdict::Green)
        }
        fn going(&mut self, _: &str) -> Result<bool, String> {
            Ok(false)
        }
        fn base_sha(&mut self) -> Result<String, String> {
            self.asked += 1;
            Ok(self.base.clone())
        }
        fn tree(&mut self, _: &str) -> Result<String, String> {
            Ok("t".into())
        }
        fn build(&mut self, _: &str, prs: &[crate::core::Pr]) -> Result<(String, Vec<u64>), String> {
            Ok(("tip".into(), prs.iter().map(|p| p.number).collect()))
        }
        fn start_test(&mut self, _: &str, _: usize) -> Result<(), String> {
            Ok(())
        }
        fn shape(&mut self, prs: &[crate::core::Pr]) -> Result<std::collections::BTreeMap<u64, core::Shape>, String> {
            Ok(prs.iter().map(|p| (p.number, core::Shape { scopes: ["api".to_string()].into(), ..core::Shape::default() })).collect())
        }
        fn merge_commit(&mut self, base: &str, _: &str, _: &[u64]) -> Result<Option<String>, String> {
            assert_eq!(base, "b1", "the merge is made on the base that was read");
            Ok(Some("merge".into()))
        }
        fn fast_forward(&mut self, sha: &str, _: crate::core::MoveToken) -> Result<bool, String> {
            assert_eq!(sha, "merge");
            self.base = sha.into();
            Ok(true)
        }
        fn eject(&mut self, _: u64, _: &str) -> Result<(), String> {
            Ok(())
        }
        fn retry(&mut self, _: &str) -> Result<bool, String> {
            Ok(false)
        }
        fn call_off(&mut self, _: &str) -> Result<(), String> {
            Ok(())
        }
    }

    #[test]
    fn a_landing_by_merge_moves_the_base_in_the_pass_that_made_the_commit() {
        let dir = std::env::temp_dir().join(format!("merge-queue-merge-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let build = core::Build { base_sha: "b0".into(), tip: "tip".into(), prs: vec![2], heads: vec!["h2".into()], scopes: vec!["api".into()], started: 1, ..core::Build::default() };
        let mut state = State { cur: Some(build), ..State::default() };
        state.moves.push_back(core::BaseMove { before: "b0".into(), after: "b1".into(), scopes: vec!["web".into()], prs: vec![1] });
        let mut q = dry_queue(&[], state);
        q.hub = Box::new(MovedUnderIt { base: "b1".into(), asked: 0 });
        // What the pass shows is not what this is about, and reading the trees of a landing for it would
        // ask GitHub (`Surf::io`), which no test may.
        q.surf = None;
        q.path = format!("{}/o_r@main.json", dir.to_str().unwrap().replace('\\', "/"));
        // One batch at a time: a pass is one step, and the commit that was made would wait for the next pass.
        let lim = Limits { batch_max: 1, timeout_secs: 0, no_ci_secs: 0, skip_identical: false, reuse_red: false, retries: 0, backoff: core::Backoff::TODAY, reset_on_external_merge: true, told: 25, rules: Vec::new(), max_interruptions: 2, plan: core::Plan { mode: Mode::Parallel, parallel: 1, ..core::Plan::TODAY } };
        tick(&mut q, &lim, &Look);
        assert!(q.state.prepared.is_none(), "the base was moved in the same pass");
        assert!(q.state.cur.is_none() && q.state.moves.back().is_some_and(|m| m.after == "merge" && m.prs == vec![2]), "{:?}", q.state);
        assert!(q.last.contains("not tested together") || q.last.contains("merged"), "{}", q.last);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn what_a_step_did_is_on_disk_before_anything_else_is_done_with_it() {
        let dir = std::env::temp_dir().join(format!("merge-queue-step-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = format!("{}/o_r@main.json", dir.to_str().unwrap().replace('\\', "/"));
        let mut q = dry_queue(&[], State::default());
        q.hub = Box::new(StopsAfterTheStep(0));
        q.path = path.clone();
        let lim = Limits { batch_max: 2, timeout_secs: 0, no_ci_secs: 0, skip_identical: false, reuse_red: false, retries: 0, backoff: core::Backoff::TODAY, reset_on_external_merge: true, told: 25, rules: Vec::new(), max_interruptions: 2, plan: core::Plan::TODAY };
        let stopped = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| step_once(&mut q, &lim, keeper(true), now())));
        assert!(stopped.is_err(), "the pass over what each pull request shows was reached and stopped");
        let saved = load_state(&path, true, &mut |_| {}).unwrap();
        assert_eq!(saved.cur.map(|b| b.prs), Some(vec![1]), "the batch the step started is on disk");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
