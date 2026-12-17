//! The queue's event log: what each queue did and saw, one line per event, with a time. The
//! queue statistics use these events. Command counts come from the separate command log.
//!
//! One file per queue in the state directory (`<repository>@<base>.events.jsonl`, append only),
//! written only by a queue that writes (`--write` or the supervisor), never by a dry run.
//! Events come from where the queue already decides: `derive` reads what `core::step` answered
//! (`Did`), the state before and after it, and the list of pull requests that carry the label.
//! `core/` is not touched.
//!
//! Bounded: when a file passes `MAX_BYTES` it is rewritten without events older than `KEEP_SECS`
//! and, if it is still over half of `MAX_BYTES`, without its oldest lines, so it never holds more
//! than about 4 MiB (some 15 000 events, a few hundred pull requests' worth). A pull request whose
//! first events fell off the front is read as having no known start (see `stats`).
//!
//! What it cannot say, because `Did` does not carry it: a pull request ejected for a merge
//! conflict while a batch is being built (it shows as `left` with reason `withdrawn`), and why a
//! batch that was split failed (CI red, timeout or cancelled: it shows as `failed`). A conflict settled or
//! left by rule is its own event (`Kind::Conflict`), written from the attempts the queue's builder reports,
//! not from `Did`.
use crate::conflict::activity::{Seen, Settled};
use crate::conflict::Lands;
use crate::core::{Build, Did, State};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

pub const FILE_END: &str = ".events.jsonl";
pub const MAX_BYTES: u64 = 4 * 1024 * 1024;
pub const KEEP_SECS: u64 = 90 * 86400;

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    Passed,
    /// CI failed (or timed out, or was cancelled for good); a split does not say which.
    Failed,
    TimedOut,
    Cancelled,
    /// No workflow picked the test branch up.
    NoCi,
    /// Stopped and built again: the base moved, or the batch went green and the base had moved.
    Superseded,
    /// Stopped because a member left or got a new commit.
    CalledOff,
    /// Stopped because the queue was paused; it is tested again after the resume.
    Paused,
    /// Stopped to give the test branch to pull requests that can land now (a freeze or a closed
    /// merge window holds its members back); it is tested again behind them.
    Yielded,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
pub enum Reason {
    CiFailed,
    CiTimeout,
    CiCancelled,
    NoWorkflow,
    /// CI had already failed on exactly this content; nothing was run.
    KnownRed,
    Conflict,
    /// Left during a test: label removed, new commit, review taken back.
    CalledOff,
    /// A part of a split still failed when the rounds of splitting allowed were used up.
    BisectionCap,
    /// Never tested: the last round of a split had no check left for it.
    Eliminated,
    /// Stopped being on the label list while not under test: label removed, closed, made a
    /// draft, or ejected for a conflict (not told apart).
    Withdrawn,
    Other,
}

fn one() -> usize {
    1
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(tag = "e", rename_all = "snake_case")]
pub enum Kind {
    /// A pull request was first seen on the label list.
    Entered { pr: u64 },
    /// A batch was built and its test started on the test branch. `cap`: the largest batch the
    /// queue may build; `retest`: a half of a split batch.
    Started { batch: String, prs: Vec<u64>, cap: usize, #[serde(default = "one")] parallel: usize, retest: bool },
    Ended { batch: String, prs: Vec<u64>, outcome: Outcome },
    /// The failed jobs of a batch were run again (`failed`), or CI was cancelled and run again.
    Retried { batch: String, prs: Vec<u64>, failed: bool, attempt: u32 },
    /// The batch failed, its failed jobs were run again, and it passed: the failure was not real.
    /// This is the queue's own finding about the health of the tests (a flaky failure), and the
    /// one kind of it the notifications carry (docs/notifications.md names the other two families).
    Flaky { batch: String, prs: Vec<u64> },
    /// `sub_batches`: the parts the failed batch was cut into, the pull request set aside counted as one.
    Split {
        prs: Vec<u64>,
        first: Vec<u64>,
        second: Vec<u64>,
        #[serde(default)]
        sub_batches: usize,
    },
    /// Fail First: a check that failed in the batch failed again in this part, and the part's
    /// other runs were stopped `after_secs` after it started.
    StoppedEarly {
        batch: String,
        prs: Vec<u64>,
        checks: Vec<String>,
        after_secs: u64,
    },
    /// Pull requests went into the base branch. `tested`: a test ran for them.
    Landed { prs: Vec<u64>, tested: bool },
    /// These pull requests landed by merging into a base that had moved since their batch was built,
    /// in a mode where batches do not wait for each other: the base as it then was and the batch were
    /// never tested together. Written beside the `landed` event of the same pull requests.
    Combined {
        prs: Vec<u64>,
        /// The merge commit: a start that finds a landing in the state with no such event writes it (`reconcile`).
        #[serde(default, skip_serializing_if = "String::is_empty")]
        commit: String,
    },
    Left {
        pr: u64,
        reason: Reason,
        #[serde(default, skip_serializing_if = "String::is_empty")]
        why: String,
    },
    /// The queue tried to settle a pull request's conflict by the rules of `conflict_resolvers`:
    /// `files` are the files both sides changed that the merge by line did not complete.
    Conflict {
        pr: u64,
        lands: Lands,
        settled: Settled,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        files: Vec<Seen>,
    },
    /// Merging was frozen or the queue paused; nothing lands until `Thawed`.
    Frozen,
    Thawed,
    /// A freeze made by command reached its end and was removed from `holds.json` (the queue
    /// that saw it first writes this; the file is shared by all of them).
    FreezeEnded { id: String, reason: String, ended: u64 },
    /// `ci-pool queue holds --reset` dropped every pause and freeze made by command: who ran it,
    /// the reason given (none when the file could not be read), and what it dropped. Written to
    /// the file of no queue in particular (`holds_log`); it belongs to all of them.
    HoldsReset { who: String, why: String, dropped: String },
    /// A batch passed its test and waits for its merge window to open; nothing lands until `WindowOpened`.
    WindowClosed,
    WindowOpened,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Event {
    pub t: u64,
    pub queue: String,
    #[serde(flatten)]
    pub kind: Kind,
}

/// What `core/` writes into `Did::Ejected` and the like, as a reason and an outcome. The words
/// are matched by their start; a test reads the files of `core/` and fails when one of them is gone, so a
/// changed sentence cannot silently turn into `Other`.
pub const WORDS: [(&str, Reason, Outcome); 6] = [
    ("CI failed on the merged result", Reason::CiFailed, Outcome::Failed),
    ("CI did not finish in time", Reason::CiTimeout, Outcome::TimedOut),
    ("CI was cancelled", Reason::CiCancelled, Outcome::Cancelled),
    ("no workflow ran", Reason::NoWorkflow, Outcome::NoCi),
    ("CI already failed on exactly this content", Reason::KnownRed, Outcome::Failed),
    ("dropped by bisection elimination", Reason::Eliminated, Outcome::Failed),
];

pub fn classify(why: &str) -> (Reason, Outcome) {
    if let Some((_, r, o)) = WORDS.iter().find(|(w, _, _)| why.starts_with(w)) {
        // The words of a split that was given up end the sentence of the failure that led to it.
        return (if why.contains(CAPPED) { Reason::BisectionCap } else { *r }, *o);
    }
    if why.starts_with("merge conflict") {
        return (Reason::Conflict, Outcome::Failed);
    }
    (Reason::Other, Outcome::Failed)
}

/// What `core/split.rs` adds to the reason of a part that still fails when no round of splitting is left.
const CAPPED: &str = "would use more attempts than the";

/// What a queue remembers between two ticks to write the next events.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct Track {
    /// Pull requests inside the queue now.
    pub live: BTreeSet<u64>,
    pub frozen: bool,
    /// A tested batch is waiting for its merge window.
    pub windowed: bool,
    /// Landed or ejected pull requests GitHub may still list for a moment: not entered again
    /// until they have been absent from the list once.
    settling: BTreeSet<u64>,
    /// The merge commits of the last landings by merge that the log holds an event for.
    combined: Vec<String>,
    /// Batches whose failed jobs were run again after a failure: when one of them passes, its
    /// failure was flaky and a `flaky` event is written.
    retried: BTreeSet<String>,
}

/// How many merge commits of landings by merge a `Track` remembers.
const COMBINED_KEEP: usize = 64;

impl Track {
    fn combined_logged(&mut self, commit: &str) {
        if !commit.is_empty() && !self.combined.iter().any(|c| c == commit) {
            self.combined.push(commit.to_string());
            let extra = self.combined.len().saturating_sub(COMBINED_KEEP);
            self.combined.drain(..extra);
        }
    }
}

/// The events a landing by merge needs that the log lacks when a queue starts: the state was saved with the
/// landing and the process stopped before the events were appended. The last landing the state holds, once.
pub fn reconcile(track: &mut Track, queue: &str, t: u64, state: &State) -> Vec<Event> {
    let Some(l) = state.doubt.landings.iter().find(|l| l.seq == state.doubt.seq && !l.commit.is_empty()) else { return Vec::new() };
    if track.combined.contains(&l.commit) {
        return Vec::new();
    }
    track.combined_logged(&l.commit);
    for p in &l.prs {
        track.live.remove(p);
        track.settling.insert(*p);
    }
    vec![
        Event { t, queue: queue.to_string(), kind: Kind::Landed { prs: l.prs.clone(), tested: true } },
        Event { t, queue: queue.to_string(), kind: Kind::Combined { prs: l.prs.clone(), commit: l.commit.clone() } },
    ]
}

impl Track {
    pub fn replay(events: &[Event]) -> Track {
        let mut t = Track::default();
        for e in events {
            match &e.kind {
                Kind::Entered { pr } => {
                    t.live.insert(*pr);
                }
                Kind::Landed { prs, .. } => prs.iter().for_each(|p| {
                    t.live.remove(p);
                }),
                Kind::Left { pr, .. } => {
                    t.live.remove(pr);
                }
                Kind::Frozen => t.frozen = true,
                Kind::Thawed => t.frozen = false,
                Kind::WindowClosed => t.windowed = true,
                Kind::WindowOpened => t.windowed = false,
                Kind::Combined { commit, .. } => t.combined_logged(commit),
                Kind::Retried { batch, failed, .. } => {
                    if *failed {
                        t.retried.insert(batch.clone());
                    }
                }
                Kind::Ended { batch, .. } | Kind::Flaky { batch, .. } => {
                    t.retried.remove(batch);
                }
                _ => {}
            }
        }
        t
    }
}

/// What the label list read before the step says: a pull request that appeared on it entered, one
/// that went from it (and is not under test) was withdrawn.
fn ready_changes(track: &mut Track, ready: &[u64], in_test: &[u64]) -> Vec<Kind> {
    let mut out = Vec::new();
    track.settling.retain(|n| ready.contains(n));
    for n in ready {
        if !track.settling.contains(n) && track.live.insert(*n) {
            out.push(Kind::Entered { pr: *n });
        }
    }
    let gone: Vec<u64> = track.live.iter().filter(|n| !ready.contains(n) && !in_test.contains(n)).copied().collect();
    for n in gone {
        track.live.remove(&n);
        out.push(Kind::Left { pr: n, reason: Reason::Withdrawn, why: String::new() });
    }
    out
}

/// A batch that failed and passed on the retry of its failed jobs: the failure was not real. Written
/// once, when the batch ends passed.
fn flaky_findings(track: &mut Track, out: &[Event]) -> Vec<Kind> {
    out.iter().filter_map(|e| match &e.kind {
        Kind::Ended { batch, prs, outcome: Outcome::Passed } if track.retried.remove(batch) => Some(Kind::Flaky { batch: batch.clone(), prs: prs.clone() }),
        _ => None,
    }).collect()
}

/// The events of one tick. `before`/`after` are the queue's state around `core::step`, `did` its
/// answer, `ready` the numbers of the pull requests on the label list read just before the step
/// (None: could not be read). Pure.
pub fn derive(track: &mut Track, queue: &str, t: u64, cap: usize, parallel: usize, before: &State, did: &Result<Did, String>, after: &State, ready: Option<&[u64]>, ejected: &[(u64, String)]) -> Vec<Event> {
    let mut out: Vec<Event> = Vec::new();
    let mut push = |kind: Kind, out: &mut Vec<Event>| out.push(Event { t, queue: queue.to_string(), kind });
    let in_test: Vec<u64> = before.flight_prs();
    if let Some(ready) = ready {
        for kind in ready_changes(track, ready, &in_test) {
            push(kind, &mut out);
        }
    }
    let Ok(d) = did else { return out };
    let land = |prs: &[u64], track: &mut Track| {
        for p in prs {
            track.live.remove(p);
            track.settling.insert(*p);
        }
    };
    // Every batch that was under test and is not any more ended in this step, each in its own way.
    let ended = |how: &dyn Fn(&Build) -> Outcome, push: &mut dyn FnMut(Kind, &mut Vec<Event>), out: &mut Vec<Event>| {
        for b in before.builds().filter(|b| !after.builds().any(|a| a.tip == b.tip)) {
            push(Kind::Ended { batch: b.tip.clone(), prs: b.prs.clone(), outcome: how(b) }, out);
        }
    };
    // The pull requests a split named the culprit in this step: the state after it says so, the one before did not.
    let named: Vec<u64> = after.splits.iter().flat_map(|i| i.named.iter().copied()).filter(|n| !before.splits.iter().any(|i| i.named.contains(n))).collect();
    let left_untested = |gone: &[&Build], track: &mut Track, push: &mut dyn FnMut(Kind, &mut Vec<Event>), out: &mut Vec<Event>| {
        let left = gone.iter().flat_map(|b| b.drop_after.iter().map(|n| (*n, Reason::Eliminated))).chain(named.iter().map(|n| (*n, Reason::CiFailed)));
        for (n, reason) in left {
            push(Kind::Left { pr: n, reason, why: String::new() }, out);
            track.live.remove(&n);
            track.settling.insert(n);
        }
    };
    let gone_builds = || -> Vec<&Build> { before.builds().filter(|b| !after.builds().any(|a| a.tip == b.tip)).collect() };
    match d {
        Did::Started(prs) => {
            if let Some(b) = after.builds().find(|b| b.prs == *prs && !before.builds().any(|x| x.tip == b.tip)) {
                let waiting: Vec<u64> = before.pending.iter().flat_map(|p| p.prs.iter()).copied().collect();
                let retest = b.round > 0 || (!prs.is_empty() && prs.iter().all(|p| waiting.contains(p)));
                push(Kind::Started { batch: b.tip.clone(), prs: prs.clone(), cap, parallel, retest }, &mut out);
            }
        }
        Did::Merged(prs) => {
            ended(&|b| if b.prs.iter().all(|p| prs.contains(p)) { Outcome::Passed } else { Outcome::Superseded }, &mut push, &mut out);
            push(Kind::Landed { prs: prs.clone(), tested: true }, &mut out);
            land(prs, track);
            left_untested(&gone_builds().into_iter().filter(|b| b.prs.iter().all(|p| prs.contains(p))).collect::<Vec<_>>(), track, &mut push, &mut out);
        }
        Did::MergedKnown(prs) | Did::MergedAsTested(prs, _) => {
            push(Kind::Landed { prs: prs.clone(), tested: false }, &mut out);
            land(prs, track);
            left_untested(&[], track, &mut push, &mut out);
        }
        Did::MergedCombined(prs) => {
            ended(&|b| if b.prs.iter().all(|p| prs.contains(p)) { Outcome::Passed } else { Outcome::Superseded }, &mut push, &mut out);
            push(Kind::Landed { prs: prs.clone(), tested: true }, &mut out);
            // The merge commit the step made the base hold: the landing it recorded.
            let commit = after.doubt.landings.iter().rev().find(|l| l.seq == after.doubt.seq && after.doubt.seq > before.doubt.seq).map(|l| l.commit.clone()).unwrap_or_default();
            track.combined_logged(&commit);
            push(Kind::Combined { prs: prs.clone(), commit }, &mut out);
            land(prs, track);
            left_untested(&gone_builds().into_iter().filter(|b| b.prs.iter().all(|p| prs.contains(p))).collect::<Vec<_>>(), track, &mut push, &mut out);
        }
        Did::Split(a, z, why) => {
            // The batch that was cut failed the way its failure says: red, out of time or cancelled.
            let (_, outcome) = classify(why);
            ended(&|b| if b.prs.contains(&a[0]) { outcome } else { Outcome::Superseded }, &mut push, &mut out);
            let parts = after.pending.iter().filter(|p| p.prs.iter().all(|n| a.contains(n) || z.contains(n))).count();
            push(Kind::Split { prs: a.iter().chain(z).copied().collect(), first: a.clone(), second: z.clone(), sub_batches: parts + (!after.aside().is_empty()) as usize }, &mut out);
        }
        Did::Ejected(..) | Did::EjectedAll(..) => {
            let (prs, why) = match d {
                Did::Ejected(n, why) => (vec![*n], why),
                Did::EjectedAll(p, why) => (p.clone(), why),
                _ => unreachable!(),
            };
            let (reason, outcome) = classify(why);
            ended(&|b| if b.prs.iter().all(|p| prs.contains(p)) { outcome } else { Outcome::Superseded }, &mut push, &mut out);
            for n in &prs {
                push(Kind::Left { pr: *n, reason, why: why.clone() }, &mut out);
                track.live.remove(n);
                track.settling.insert(*n);
            }
            left_untested(&gone_builds().into_iter().filter(|b| b.prs.iter().all(|p| prs.contains(p))).collect::<Vec<_>>(), track, &mut push, &mut out);
        }
        Did::Dropped(prs, why) => {
            ended(&|b| if b.prs.iter().all(|p| prs.contains(p)) { Outcome::Failed } else { Outcome::Superseded }, &mut push, &mut out);
            for n in prs {
                push(Kind::Left { pr: *n, reason: Reason::Other, why: why.clone() }, &mut out);
                track.live.remove(n);
                track.settling.insert(*n);
            }
        }
        // Held back, not blamed: what was under test is run again once the base is known. A test stopped
        // for pull requests of a higher priority is run again after them.
        Did::Rebuild(_) | Did::BaseInDoubt(..) | Did::Preempted(..) => ended(&|_| Outcome::Superseded, &mut push, &mut out),
        Did::CalledOff(_, gone) => {
            ended(&|b| if b.prs.iter().any(|p| gone.contains(p)) { Outcome::CalledOff } else { Outcome::Superseded }, &mut push, &mut out);
            for n in gone {
                push(Kind::Left { pr: *n, reason: Reason::CalledOff, why: String::new() }, &mut out);
                track.live.remove(n);
            }
        }
        Did::Retried(prs, n, _) | Did::RetriedRed(prs, n, _) => {
            if let Some(b) = before.build_of(prs) {
                push(Kind::Retried { batch: b.tip.clone(), prs: prs.clone(), failed: matches!(d, Did::RetriedRed(..)), attempt: *n }, &mut out);
                if matches!(d, Did::RetriedRed(..)) {
                    track.retried.insert(b.tip.clone());
                }
            }
        }
        Did::StoppedEarly(prs, checks) => {
            if let Some(b) = before.build_of(prs) {
                push(Kind::StoppedEarly { batch: b.tip.clone(), prs: prs.clone(), checks: checks.clone(), after_secs: t.saturating_sub(b.started) }, &mut out);
            }
        }
        // A pause is time the queue did nothing, like a freeze; the test it called off is over.
        Did::Frozen(_) | Did::Paused(_) => {
            if matches!(d, Did::Paused(_)) {
                ended(&|_| Outcome::Paused, &mut push, &mut out);
            }
            if !track.frozen {
                track.frozen = true;
                push(Kind::Frozen, &mut out);
            }
        }
        Did::Yielded(..) => ended(&|_| Outcome::Yielded, &mut push, &mut out),
        // A refused landing changes nothing in the queue: the batch waits and is asked again, and so does one
        // that waits for its merge window. Waiting for more pull requests to fill a batch changes nothing either.
        Did::Idle | Did::Waiting(_) | Did::Preparing(_) | Did::Unprepared(..) | Did::Filling(..) | Did::Held(_) | Did::Refused(..) | Did::Recovering(_) | Did::Scheduled(..) => {}
    }
    out.extend(window_wait(track, d).map(|kind| Event { t, queue: queue.to_string(), kind }));
    for kind in flaky_findings(track, &out) {
        push(kind, &mut out);
    }
    if !matches!(d, Did::Frozen(_) | Did::Paused(_)) && track.frozen {
        track.frozen = false;
        push(Kind::Thawed, &mut out);
    }
    // Taken off the label list by the queue itself during this step (a merge conflict found while
    // building a batch, for one): they say why now, not as a label somebody removed on the next look.
    for (n, why) in ejected {
        if track.live.remove(n) {
            push(Kind::Left { pr: *n, reason: classify(why).0, why: why.clone() }, &mut out);
            track.settling.insert(*n);
        }
    }
    out
}

/// A tested batch that waits for its merge window is time of its own: written once when the wait begins
/// and once when a step is anything but waiting (a batch that gave its place up for others, `Yielded`, is
/// still held by the window).
fn window_wait(track: &mut Track, d: &Did) -> Option<Kind> {
    match (matches!(d, Did::Scheduled(..)), matches!(d, Did::Yielded(..)), track.windowed) {
        (true, _, false) => {
            track.windowed = true;
            Some(Kind::WindowClosed)
        }
        (false, false, true) => {
            track.windowed = false;
            Some(Kind::WindowOpened)
        }
        _ => None,
    }
}

pub fn path(dir: &str, stem: &str) -> String {
    format!("{dir}/{stem}{FILE_END}")
}

/// The file of what is done to the pauses and freezes of every queue at once (no queue's own).
pub fn holds_log(dir: &str) -> String {
    path(dir, "holds")
}

/// Every event of one file, oldest first; lines that cannot be read are counted, not fatal.
pub fn read_file(p: &str) -> (Vec<Event>, usize) {
    let text = std::fs::read_to_string(p).unwrap_or_default();
    let mut bad = 0;
    let evs = text.lines().filter(|l| !l.trim().is_empty()).filter_map(|l| serde_json::from_str(l).map_err(|_| bad += 1).ok()).collect();
    (evs, bad)
}

/// The events of every queue in a state directory, in time order (stable per file).
pub fn read_dir(dir: &str) -> (Vec<Event>, usize) {
    let mut files: Vec<String> = std::fs::read_dir(dir).into_iter().flatten().flatten().map(|e| e.path()).filter(|p| p.to_string_lossy().ends_with(FILE_END)).map(|p| p.to_string_lossy().to_string()).collect();
    files.sort();
    let (mut all, mut bad) = (Vec::new(), 0);
    for f in files {
        let (e, b) = read_file(&f);
        all.extend(e);
        bad += b;
    }
    all.sort_by_key(|e| e.t);
    (all, bad)
}

/// Add events to a queue's file; keep the file inside its bound.
pub fn append(p: &str, evs: &[Event], now: u64) -> Result<(), String> {
    use std::io::Write;
    if evs.is_empty() {
        return Ok(());
    }
    let mut text = String::new();
    for e in evs {
        text.push_str(&serde_json::to_string(e).map_err(|e| e.to_string())?);
        text.push('\n');
    }
    let mut f = std::fs::OpenOptions::new().create(true).append(true).open(p).map_err(|e| format!("open {p}: {e}"))?;
    f.write_all(text.as_bytes()).map_err(|e| format!("write {p}: {e}"))?;
    drop(f);
    if std::fs::metadata(p).map(|m| m.len()).unwrap_or(0) > MAX_BYTES {
        compact(p, now)?;
    }
    Ok(())
}

fn compact(p: &str, now: u64) -> Result<(), String> {
    let text = std::fs::read_to_string(p).map_err(|e| format!("read {p}: {e}"))?;
    let floor = now.saturating_sub(KEEP_SECS);
    let mut lines: Vec<&str> = text.lines().filter(|l| serde_json::from_str::<Event>(l).map(|e| e.t >= floor).unwrap_or(false)).collect();
    let mut bytes: u64 = lines.iter().map(|l| l.len() as u64 + 1).sum();
    let mut cut = 0;
    while bytes > MAX_BYTES / 2 && cut < lines.len() {
        bytes -= lines[cut].len() as u64 + 1;
        cut += 1;
    }
    lines.drain(..cut);
    let tmp = format!("{p}.tmp");
    let mut out = lines.join("\n");
    if !out.is_empty() {
        out.push('\n');
    }
    std::fs::write(&tmp, out).map_err(|e| format!("write {tmp}: {e}"))?;
    std::fs::rename(&tmp, p).map_err(|e| format!("rename {tmp}: {e}"))
}

/// Count of events by kind, for tests and doctor-style summaries.
pub fn tally(evs: &[Event]) -> BTreeMap<String, usize> {
    let mut m = BTreeMap::new();
    for e in evs {
        let k = serde_json::to_value(e).ok().and_then(|v| v.get("e").and_then(|x| x.as_str().map(str::to_string))).unwrap_or_default();
        *m.entry(k).or_insert(0) += 1;
    }
    m
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::Build;

    fn build(tip: &str, prs: &[u64]) -> Build {
        Build { base_sha: "b".into(), tip: tip.into(), prs: prs.to_vec(), heads: Vec::new(), started: 0, ..Build::default() }
    }
    fn st(cur: Option<Build>, pending: &[&[u64]]) -> State {
        State { cur, pending: pending.iter().map(|p| crate::core::Part::of(p.to_vec())).collect(), ..State::default() }
    }
    fn kinds(e: &[Event]) -> Vec<Kind> {
        e.iter().map(|e| e.kind.clone()).collect()
    }
    fn tick(tr: &mut Track, t: u64, before: &State, did: Result<Did, String>, after: &State, ready: &[u64]) -> Vec<Event> {
        derive(tr, "o/r@main", t, 4, 1, before, &did, after, Some(ready), &[])
    }

    #[test]
    fn a_pull_request_the_queue_took_out_while_building_a_batch_leaves_for_its_reason_not_as_withdrawn() {
        let mut tr = Track::default();
        let none = State::default();
        let after = st(Some(build("t1", &[2])), &[]);
        let why = "merge conflict with the base branch".to_string();
        let e = derive(&mut tr, "o/r@main", 10, 4, 1, &none, &Ok(Did::Started(vec![2])), &after, Some(&[1, 2]), &[(1, why.clone())]);
        assert!(kinds(&e).contains(&Kind::Left { pr: 1, reason: Reason::Conflict, why }), "{e:?}");
        // The next look finds it gone from the list: nothing more is said about it.
        let e = derive(&mut tr, "o/r@main", 30, 4, 1, &after, &Ok(Did::Waiting(vec![2])), &after, Some(&[2]), &[]);
        assert!(e.is_empty(), "{e:?}");
    }

    #[test]
    fn a_batch_that_failed_and_passed_on_the_retry_of_its_jobs_is_written_flaky() {
        let mut tr = Track::default();
        tr.live.extend([4]);
        let run = st(Some(build("t1", &[4])), &[]);
        assert_eq!(kinds(&tick(&mut tr, 1, &run, Ok(Did::RetriedRed(vec![4], 1, 2)), &run, &[])), vec![Kind::Retried { batch: "t1".into(), prs: vec![4], failed: true, attempt: 1 }]);
        let none = State::default();
        let e = tick(&mut tr, 3, &run, Ok(Did::Merged(vec![4])), &none, &[]);
        assert_eq!(kinds(&e), vec![Kind::Ended { batch: "t1".into(), prs: vec![4], outcome: Outcome::Passed }, Kind::Landed { prs: vec![4], tested: true }, Kind::Flaky { batch: "t1".into(), prs: vec![4] }]);
        // The flaky finding is written once: a later pass does not repeat it.
        assert!(tick(&mut tr, 5, &none, Ok(Did::Idle), &none, &[]).is_empty());
    }

    #[test]
    fn the_words_core_writes_are_still_the_words_matched_here() {
        let core = [include_str!("core/verdict.rs"), include_str!("core/land.rs"), include_str!("core/batch.rs"), include_str!("core/split.rs")].concat();
        for (w, _, _) in WORDS {
            assert!(core.contains(w), "core/ no longer says {w:?}: change `events::WORDS` to the new sentence, or Did::Ejected reasons become `other` in the statistics");
        }
        assert!(core.contains("merge conflict with the base branch"));
        assert_eq!(classify("CI failed on the merged result").0, Reason::CiFailed);
        assert_eq!(classify("CI did not finish in time on the merged result").1, Outcome::TimedOut);
        assert_eq!(classify("something else").0, Reason::Other);
    }

    #[test]
    fn a_pull_request_is_entered_once_started_ended_and_landed() {
        let mut tr = Track::default();
        let none = State::default();
        let e = tick(&mut tr, 10, &none, Ok(Did::Started(vec![7])), &st(Some(build("t1", &[7])), &[]), &[7]);
        assert_eq!(kinds(&e), vec![Kind::Entered { pr: 7 }, Kind::Started { batch: "t1".into(), prs: vec![7], cap: 4, parallel: 1, retest: false }]);
        // Still waiting: nothing new, 7 is not entered again.
        let run = st(Some(build("t1", &[7])), &[]);
        assert!(tick(&mut tr, 30, &run, Ok(Did::Waiting(vec![7])), &run, &[7]).is_empty());
        let e = tick(&mut tr, 50, &run, Ok(Did::Merged(vec![7])), &none, &[7]);
        assert_eq!(kinds(&e), vec![Kind::Ended { batch: "t1".into(), prs: vec![7], outcome: Outcome::Passed }, Kind::Landed { prs: vec![7], tested: true }]);
        // GitHub still lists the landed pull request for a tick: it does not enter again.
        assert!(tick(&mut tr, 70, &none, Ok(Did::Idle), &none, &[7]).is_empty());
        assert!(tick(&mut tr, 90, &none, Ok(Did::Idle), &none, &[]).is_empty());
        assert!(tr.live.is_empty());
    }

    #[test]
    fn a_failed_batch_is_split_and_the_halves_are_retests() {
        let mut tr = Track::default();
        tr.live.extend([1, 2]);
        let run = st(Some(build("t1", &[1, 2])), &[]);
        let after = st(None, &[&[1], &[2]]);
        let e = tick(&mut tr, 100, &run, Ok(Did::Split(vec![1], vec![2], "CI failed on the merged result".into())), &after, &[1, 2]);
        assert_eq!(kinds(&e), vec![Kind::Ended { batch: "t1".into(), prs: vec![1, 2], outcome: Outcome::Failed }, Kind::Split { prs: vec![1, 2], first: vec![1], second: vec![2], sub_batches: 2 }]);
        let e = tick(&mut tr, 120, &after, Ok(Did::Started(vec![1])), &st(Some(build("t2", &[1])), &[&[2]]), &[1, 2]);
        assert_eq!(kinds(&e), vec![Kind::Started { batch: "t2".into(), prs: vec![1], cap: 4, parallel: 1, retest: true }]);
        let run = st(Some(build("t2", &[1])), &[&[2]]);
        let e = tick(&mut tr, 150, &run, Ok(Did::Ejected(1, "CI failed on the merged result".into())), &st(None, &[&[2]]), &[1, 2]);
        assert_eq!(kinds(&e), vec![Kind::Ended { batch: "t2".into(), prs: vec![1], outcome: Outcome::Failed }, Kind::Left { pr: 1, reason: Reason::CiFailed, why: "CI failed on the merged result".into() }]);
        assert!(!tr.live.contains(&1) && tr.live.contains(&2));
    }

    #[test]
    fn a_batch_that_is_split_ends_the_way_its_failure_says() {
        for (why, outcome) in [("CI failed on the merged result", Outcome::Failed), ("CI did not finish in time", Outcome::TimedOut), ("CI was cancelled", Outcome::Cancelled)] {
            let mut tr = Track::default();
            tr.live.extend([1, 2]);
            let run = st(Some(build("t1", &[1, 2])), &[]);
            let after = st(None, &[&[1], &[2]]);
            let e = tick(&mut tr, 100, &run, Ok(Did::Split(vec![1], vec![2], why.into())), &after, &[1, 2]);
            assert!(matches!(&kinds(&e)[0], Kind::Ended { outcome: o, .. } if *o == outcome), "{why}: {e:?}");
        }
    }

    #[test]
    fn a_pull_request_that_loses_its_label_leaves_unless_it_is_under_test() {
        let mut tr = Track::default();
        tr.live.extend([1, 2, 3]);
        let run = st(Some(build("t1", &[1, 2])), &[&[3]]);
        // 2 (in the test) and 3 (waiting) vanish from the list; only 3 is a plain withdrawal here.
        let e = tick(&mut tr, 5, &run, Ok(Did::Waiting(vec![1, 2])), &run, &[1]);
        assert_eq!(kinds(&e), vec![Kind::Left { pr: 3, reason: Reason::Withdrawn, why: String::new() }]);
        let e = tick(&mut tr, 25, &run, Ok(Did::CalledOff(vec![1], vec![2])), &st(None, &[&[1]]), &[1]);
        assert_eq!(kinds(&e), vec![Kind::Ended { batch: "t1".into(), prs: vec![1, 2], outcome: Outcome::CalledOff }, Kind::Left { pr: 2, reason: Reason::CalledOff, why: String::new() }]);
        // 2 still carries the label (a new commit): it enters again, as a new stay.
        let e = tick(&mut tr, 45, &st(None, &[&[1]]), Ok(Did::Idle), &st(None, &[&[1]]), &[1, 2]);
        assert_eq!(kinds(&e), vec![Kind::Entered { pr: 2 }]);
    }

    #[test]
    fn freezing_is_written_when_it_starts_and_when_it_ends() {
        let mut tr = Track::default();
        let none = State::default();
        assert_eq!(kinds(&tick(&mut tr, 1, &none, Ok(Did::Frozen("release".into())), &none, &[])), vec![Kind::Frozen]);
        assert!(tick(&mut tr, 21, &none, Ok(Did::Frozen("release".into())), &none, &[]).is_empty());
        assert!(tick(&mut tr, 31, &none, Err("rate limit".into()), &none, &[]).is_empty());
        assert_eq!(kinds(&tick(&mut tr, 41, &none, Ok(Did::Idle), &none, &[])), vec![Kind::Thawed]);
    }

    #[test]
    fn a_pause_ends_the_test_it_called_off_and_counts_as_time_frozen_until_the_resume() {
        let mut tr = Track::default();
        let run = st(Some(build("t1", &[1, 2])), &[]);
        let after = st(None, &[&[1, 2]]);
        let e = tick(&mut tr, 10, &run, Ok(Did::Paused("incident".into())), &after, &[1, 2]);
        assert_eq!(kinds(&e)[2..], [Kind::Ended { batch: "t1".into(), prs: vec![1, 2], outcome: Outcome::Paused }, Kind::Frozen]);
        assert!(tick(&mut tr, 30, &after, Ok(Did::Paused("incident".into())), &after, &[1, 2]).is_empty(), "said once");
        assert_eq!(kinds(&tick(&mut tr, 50, &after, Ok(Did::Idle), &after, &[1, 2])), vec![Kind::Thawed]);
        // A paused queue whose batch had already ended has nothing to end.
        let (mut tr, green) = (Track::default(), st(Some(build("t2", &[3])), &[]));
        assert_eq!(kinds(&tick(&mut tr, 70, &green, Ok(Did::Paused("incident".into())), &green, &[3])), vec![Kind::Entered { pr: 3 }, Kind::Frozen]);
    }

    #[test]
    fn a_batch_that_gives_up_the_branch_to_others_ends_as_yielded_and_a_waiting_window_writes_nothing() {
        let mut tr = Track::default();
        tr.live.extend([1, 2]);
        let run = st(Some(build("t1", &[1])), &[]);
        let after = st(None, &[&[1]]);
        let e = tick(&mut tr, 10, &run, Ok(Did::Yielded(vec![], vec![1], "waiting_schedule".into())), &after, &[1, 2]);
        assert_eq!(kinds(&e), vec![Kind::Ended { batch: "t1".into(), prs: vec![1], outcome: Outcome::Yielded }]);
        assert_eq!(kinds(&tick(&mut tr, 30, &run, Ok(Did::Scheduled(vec![1], "waiting_schedule".into())), &run, &[1, 2])), vec![Kind::WindowClosed]);
        assert!(tick(&mut tr, 50, &run, Ok(Did::Scheduled(vec![1], "waiting_schedule".into())), &run, &[1, 2]).is_empty(), "said once");
        assert_eq!(kinds(&tick(&mut tr, 70, &run, Ok(Did::Idle), &run, &[1, 2])), vec![Kind::WindowOpened]);
        assert_eq!(serde_json::to_value(Outcome::Yielded).unwrap(), "yielded");
    }

    #[test]
    fn retries_and_untested_landings_are_written() {
        let mut tr = Track::default();
        let run = st(Some(build("t1", &[4])), &[]);
        assert_eq!(kinds(&tick(&mut tr, 1, &run, Ok(Did::RetriedRed(vec![4], 1, 2)), &run, &[])), vec![Kind::Retried { batch: "t1".into(), prs: vec![4], failed: true, attempt: 1 }]);
        assert_eq!(kinds(&tick(&mut tr, 2, &run, Ok(Did::Retried(vec![4], 1, 0)), &run, &[])), vec![Kind::Retried { batch: "t1".into(), prs: vec![4], failed: false, attempt: 1 }]);
        let none = State::default();
        let e = tick(&mut tr, 3, &none, Ok(Did::MergedKnown(vec![5])), &none, &[5]);
        assert_eq!(kinds(&e), vec![Kind::Entered { pr: 5 }, Kind::Landed { prs: vec![5], tested: false }]);
    }

    #[test]
    fn a_landing_merged_into_a_moved_base_is_written_as_untested_in_combination() {
        let mut tr = Track::default();
        let run = st(Some(build("t1", &[7])), &[]);
        let none = State::default();
        let e = tick(&mut tr, 50, &run, Ok(Did::MergedCombined(vec![7])), &none, &[7]);
        assert_eq!(kinds(&e), vec![Kind::Entered { pr: 7 }, Kind::Ended { batch: "t1".into(), prs: vec![7], outcome: Outcome::Passed }, Kind::Landed { prs: vec![7], tested: true }, Kind::Combined { prs: vec![7], commit: String::new() }]);
        // An older program reading the log meets a kind it does not know: it is one line it skips.
        let line = serde_json::to_string(&Event { t: 1, queue: "o/r@main".into(), kind: Kind::Combined { prs: vec![7, 8], commit: String::new() } }).unwrap();
        assert!(line.contains("\"e\":\"combined\""), "{line}");
    }

    #[test]
    fn a_compaction_that_fails_is_reported_by_append() {
        let dir = std::env::temp_dir().join(format!("merge-queue-events-compact-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = path(dir.to_str().unwrap(), "test");
        std::fs::create_dir_all(format!("{p}.tmp")).unwrap();
        let big = Kind::Left { pr: 1, reason: Reason::Other, why: "x".repeat(2000) };
        let many: Vec<Event> = (0..5000).map(|i| Event { t: i as u64, queue: "o/r@main".into(), kind: big.clone() }).collect();
        append(&p, &many[..100], 0).unwrap();
        let result = append(&p, &many[100..], 1_000_000);
        assert!(result.is_err(), "append should propagate compact failure");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_log_survives_a_restart_and_is_kept_inside_its_bound() {
        let dir = std::env::temp_dir().join(format!("merge-queue-events-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = path(dir.to_str().unwrap(), "o_r@main");
        let ev = |t: u64, kind: Kind| Event { t, queue: "o/r@main".into(), kind };
        append(&p, &[ev(1, Kind::Entered { pr: 1 }), ev(2, Kind::Entered { pr: 2 }), ev(3, Kind::Frozen)], 3).unwrap();
        append(&p, &[ev(4, Kind::Landed { prs: vec![1], tested: true })], 4).unwrap();
        std::fs::write(&p, format!("{}garbage\n", std::fs::read_to_string(&p).unwrap())).unwrap();
        let (evs, bad) = read_file(&p);
        assert_eq!((evs.len(), bad), (4, 1));
        let t = Track::replay(&evs);
        assert_eq!((t.live.iter().copied().collect::<Vec<_>>(), t.frozen), (vec![2], true));
        // Over the bound: old events go first, then the oldest lines until half the bound is left.
        let big = Kind::Left { pr: 9, reason: Reason::Other, why: "x".repeat(2000) };
        let now = 200 * 86400;
        let many: Vec<Event> = (0..3000).map(|i| ev(now - 10 + i % 10, big.clone())).collect();
        append(&p, &many, now).unwrap();
        assert!(std::fs::metadata(&p).unwrap().len() <= MAX_BYTES, "kept inside its bound");
        let (kept, _) = read_file(&p);
        assert!(kept.iter().all(|e| e.t >= now - KEEP_SECS), "nothing older than 90 days survives");
        assert!(!kept.is_empty() && std::fs::metadata(&p).unwrap().len() <= MAX_BYTES / 2 + 4096);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
