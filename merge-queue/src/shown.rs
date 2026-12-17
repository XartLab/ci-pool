//! What the queue shows on each pull request after a pass: the stage of each (`surface::stage`), written
//! through `gh::surface_io` and remembered between passes (`Surf`), or, in a dry run, said.

use crate::core::{self, Did, Limits, Pr, State};
use crate::keep::Keep;
use crate::pass::held_view;
use crate::{gh, say, surface, who, Queue, Settings};
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

/// What `surface` needs between passes.
pub(crate) struct Surf {
    pub(crate) set: Settings,
    pub(crate) mem: surface::Memory,
    pub(crate) mem_path: String,
    pub(crate) io: gh::surface_io::Io,
    /// False for a dry run: it only says what it would show.
    pub(crate) write: bool,
    /// The label that queues a pull request, named in the words that say how to queue it again.
    pub(crate) label: String,
    pub(crate) ejections: Arc<std::sync::Mutex<Vec<(u64, String)>>>,
    /// What the queue took out of the list in the last pass and why: the event log reads it.
    pub(crate) taken: Vec<(u64, String)>,
    /// The last error and the last dry-run text said, so each is said once.
    pub(crate) err: String,
    pub(crate) said: String,
    /// The report of each pull request, for status.json.
    pub(crate) report: Vec<serde_json::Value>,
}

/// The check runs of a pass that are not a pull request's own: one on the base branch that says a
/// pause, a freeze or a window to everyone who looks there (one write, whatever is queued; the pull
/// requests are each told in the passes that follow, a few at a time), and one on the commit the
/// batch on the base is tested on. Returns what could not be written.
fn check_runs(sf: &mut Surf, hub: &mut dyn core::Hub, state: &State, queue_hold: Option<Option<surface::Hold>>) -> Option<String> {
    if !sf.write || sf.mem.no_check_runs || !sf.set.check_run {
        return None;
    }
    let mut err = None;
    if let Some(h) = queue_hold {
        if let Err(e) = surface::say_queue(&mut sf.io, &mut sf.mem, h.as_ref(), &mut || hub.base_sha()) {
            err = Some(e);
        }
    }
    if let Some(b) = &state.cur {
        if sf.mem.batch_check.as_ref().map(|c| c.0.as_str()) != Some(b.tip.as_str()) {
            match sf.io.batch_check(&b.tip, &b.prs) {
                Ok(id) => sf.mem.batch_check = Some((b.tip.clone(), id.unwrap_or(0))),
                Err(e) => err = Some(e),
            }
        }
    }
    if err.as_deref().is_some_and(|e| e.starts_with(gh::surface_io::REFUSED)) {
        sf.mem.no_check_runs = true;
    }
    err
}

/// The pull requests the surface shows as queued, in the order they are taken (`core::order::taken`: positions
/// in the queue follow it), and what the queue landed by squash. One a landing still owes something has landed:
/// it is no longer queued. What the queue landed is read from its own state, never from GitHub's history.
fn in_queue(q: &mut Queue, lim: &Limits, ready: &[Pr]) -> (Vec<Pr>, Vec<(u64, String, String)>) {
    let ready = core::owe::not_owed(&q.state, ready.to_vec());
    let layout = q.hub.layout(&ready).unwrap_or_default();
    (core::order::taken(&q.state, &q.state.entered, lim, &layout, ready), core::owe::landed(&q.state))
}

/// What the pull requests that landed in this pass show (merged, and as which commit when it was a squash; whether
/// anything landed at all), and the time their batch took, into the average.
fn landed_now(sf: &mut Surf, before: &State, did: &Result<Did, String>, t: u64, squashed: &[(u64, String, String)]) -> BTreeMap<u64, surface::Stage> {
    use surface::Stage;
    let mut outcomes: BTreeMap<u64, Stage> = BTreeMap::new();
    let landed: Vec<u64> = match did {
        Ok(Did::Merged(p)) | Ok(Did::MergedKnown(p)) | Ok(Did::MergedAsTested(p, _)) | Ok(Did::MergedCombined(p)) => p.clone(),
        _ => return outcomes,
    };
    if landed.is_empty() {
        return outcomes;
    }
    // What landed is the batch that passed and those it was tested on top of: the first of them
    // stands on the base, the last holds the files that landed.
    let chain: Vec<&core::Build> = before.builds().filter(|b| b.prs.iter().all(|n| landed.contains(n))).collect();
    // Nothing landed when the merged result holds the files the base already had.
    let nothing = chain.first().zip(chain.last()).map(|(root, top)| sf.io.tree(&root.base_sha).map(|x| surface::nothing_landed(&x, &top.tree)).unwrap_or(false)).unwrap_or(false);
    if let Some(b) = chain.last() {
        sf.mem.took(t.saturating_sub(b.started));
    }
    for n in &landed {
        outcomes.insert(*n, Stage::Merged { nothing_landed: nothing, batch: landed.clone(), combined: matches!(did, Ok(Did::MergedCombined(..))), squashed: surface::squash_of(squashed, *n, None) });
    }
    outcomes
}

/// The pull requests taken out in this pass (by a batch's verdict, or by the queue's own ejections) show it.
fn add_ejections(sf: &mut Surf, before: &State, did: &Result<Did, String>, outcomes: &mut BTreeMap<u64, surface::Stage>) {
    use surface::{Reason, Stage};
    let mut taken = std::mem::take(&mut *sf.ejections.lock().expect("queue ejections lock poisoned"));
    let gone: Vec<(u64, &String)> = match did {
        Ok(Did::Ejected(n, why)) => vec![(*n, why)],
        Ok(Did::EjectedAll(p, why)) => p.iter().map(|n| (*n, why)).collect(),
        _ => Vec::new(),
    };
    for (n, why) in gone {
        if !taken.iter().any(|e| e.0 == n) {
            taken.push((n, why.clone()));
        }
    }
    sf.taken = taken.clone();
    for (n, why) in taken {
        let reason = Reason::classify(&why);
        let evidence = match before.builds().find(|b| b.prs.contains(&n)) {
            Some(b) if reason.is_ci() => sf.io.evidence(&b.tip, reason),
            _ => Vec::new(),
        };
        outcomes.insert(n, Stage::Dequeued { reason, why, evidence });
    }
}

/// Make every pull request show where it stands (or, in a dry run, say what it would show).
/// `did` is what the pass just did, `before` the state it started from: what leaves the queue in
/// this pass (merged, taken out) is known from those, what is still in it from the state after.
pub(crate) fn surface_pass(q: &mut Queue, before: &State, did: &Result<Did, String>, t: u64, lim: &Limits, ready: &[Pr], keep: &dyn Keep) -> (Vec<String>, Vec<serde_json::Value>) {
    use surface::Stage;
    let label_gone = q.hub.label_gone();
    if q.surf.is_none() {
        return (Vec::new(), Vec::new());
    }
    let (ready, squashed) = in_queue(q, lim, ready);
    let Some(sf) = q.surf.as_mut() else { return (Vec::new(), Vec::new()) };
    let was = sf.mem.clone();
    let mut outcomes = landed_now(sf, before, did, t, &squashed);
    add_ejections(sf, before, did, &mut outcomes);
    if let Ok(Did::Split(a, z, _)) = did {
        sf.mem.bisecting.extend(a.iter().chain(z.iter()));
    }
    // What left the queue in this pass (merged, taken out) is no longer in it, as the second read
    // of the old loop used to show: the positions of the others count without it.
    let nums: Vec<u64> = ready.iter().map(|p| p.number).filter(|n| !outcomes.contains_key(n)).collect();
    let mut subjects: Vec<u64> = nums.clone();
    subjects.extend(sf.mem.prs.keys().copied());
    subjects.extend(outcomes.keys().copied());
    for b in q.state.builds() {
        subjects.extend(b.prs.iter().copied());
    }
    subjects.sort_unstable();
    subjects.dedup();
    let hold = match did {
        Ok(Did::Frozen(w)) => Some(surface::Hold::Frozen(w.as_str())),
        Ok(Did::Scheduled(_, w)) => Some(surface::Hold::Window(w.as_str())),
        Ok(Did::Paused(w)) => Some(surface::Hold::Paused(w.as_str())),
        _ => None,
    };
    // What the queue as a whole says, for the pass that is not an error (an error says nothing of it).
    let queue_hold = did.is_ok().then_some(hold);
    let mut stages: Vec<(u64, Stage)> = Vec::new();
    // A preview simulates the label-gone limit without charging the live pass.
    let mut preview = q.state.telling.left;
    {
        let failing = core::failing::shown_words(&q.state);
        let held = held_view(&q.state);
        let snap = surface::Snapshot { failing: failing.as_deref(), ready: &nums, builds: q.state.builds().collect(), pending: &q.state.pending, held: &held, hold, yielded: &q.state.yielded, ahead_failed: &q.state.ahead_failed, refusal: q.state.refusal.as_ref(), bisecting: &sf.mem.bisecting, avg_run: sf.mem.avg_run, batch_max: lim.batch_max, now: t };
        let standing = surface::Standing::new(&snap);
        for n in subjects {
            let why = if label_gone { format!("the label `{}` no longer exists in this repository", sf.label) } else { "it is no longer labelled for the queue, or was closed or made a draft".to_string() };
            // One that was shown as queued and is no longer is told so. With the label gone that is
            // every one of them, and they spend the pass's one budget of writes. The rest are told in
            // the next passes, and the queue stays open for them (`busy`).
            let stage = match outcomes.get(&n).cloned().or_else(|| standing.stage(n)) {
                Some(s) => Some(s),
                None if label_gone && !sf.write && preview == 0 => None,
                // One the queue landed itself (a squash it closes) is told where it landed.
                None => sf.mem.prs.get(&n).filter(|a| !a.outcome).map(|a| {
                    if label_gone && !sf.write {
                        preview -= 1;
                    }
                    match &a.owed {
                        Some(stage) => stage.as_ref().clone(),
                        None => surface::left(&squashed, n, &a.head, &why),
                    }
                }),
            };
            if let Some(s) = stage {
                stages.push((n, s));
            }
        }
    }
    let heads: HashMap<u64, &str> = ready.iter().map(|p| (p.number, p.head_sha.as_str())).collect();
    let head_of = |n: u64, mem: &surface::Memory| -> String {
        heads
            .get(&n)
            .map(|h| h.to_string())
            .or_else(|| mem.prs.get(&n).map(|a| a.head.clone()))
            .or_else(|| before.builds().find(|b| b.prs.contains(&n)).and_then(|b| b.prs.iter().position(|x| *x == n).and_then(|i| b.heads.get(i).cloned())))
            .unwrap_or_default()
    };
    let (mut lines, mut report, mut errs) = (Vec::new(), Vec::new(), Vec::new());
    for (n, stage) in &stages {
        if stage.is_outcome() {
            sf.mem.bisecting.remove(n);
        }
        let head = head_of(*n, &sf.mem);
        let hist = surface::progress::advance(sf.mem.so_far.get(n).map(Vec::as_slice).unwrap_or_default(), stage.code(), t);
        let v = surface::progress::with_progress(surface::view(&sf.set, &sf.label, *n, stage), stage.code(), &hist, sf.set.requeue_checkbox.then_some(sf.label.as_str()));
        report.push(v.report.clone());
        if !sf.write {
            lines.push(format!("#{n}: {} - {} (labels: {})", v.check.title, v.check.summary.replace('\n', " "), v.labels.iter().cloned().collect::<Vec<_>>().join(", ")));
            continue;
        }
        let prior = sf.mem.prs.get(n);
        let checks = !sf.mem.no_check_runs || prior.is_some_and(|a| a.check.is_some());
        let waiting = prior.is_some_and(|a| t < a.retry_at);
        if waiting || (surface::needs_write(&sf.set, &head, &v, stage, prior, checks, t) && !q.state.telling.charge(*n)) {
            if stage.is_outcome() {
                let a = sf.mem.prs.entry(*n).or_default();
                a.head = head;
                a.outcome = false;
                a.owed = Some(Box::new(stage.clone()));
            }
            continue;
        }
        let (mut a, e) = surface::apply(&mut sf.io, &sf.set, *n, &head, &v, stage, prior, checks, t);
        a.owed = (stage.is_outcome() && !a.outcome).then(|| Box::new(stage.clone()));
        if e.iter().any(|m| m.starts_with(gh::surface_io::REFUSED)) {
            sf.mem.no_check_runs = true;
        }
        errs.extend(e);
        if matches!(stage, Stage::Merged { .. }) && a.outcome {
            sf.mem.prs.remove(n);
            sf.mem.bisecting.remove(n);
            sf.mem.so_far.remove(n);
        } else {
            sf.mem.prs.insert(*n, a);
            sf.mem.so_far.insert(*n, hist);
        }
    }
    if sf.write && sf.set.requeue_checkbox {
        errs.extend(sf.io.requeue_ticked(&mut sf.mem, &sf.label, &nums, t, &mut q.state.telling).1);
    }
    errs.extend(check_runs(sf, q.hub.as_mut(), &q.state, queue_hold));
    sf.report = report.clone();
    if let Some(n) = sf.io.note() {
        errs.push(n);
    }
    if let Some(e) = errs.into_iter().next() {
        if e != sf.err {
            say(&format!("{}: what the queue shows on pull requests could not all be written: {e}", q.name));
            sf.err = e;
        }
    } else if sf.write {
        sf.err.clear();
    }
    sf.mem.me = sf.io.w.0.me.as_ref().map(who::Author::pair).or(sf.mem.me.take());
    if sf.write && sf.mem != was {
        if let Err(e) = keep.memory(&sf.mem_path, &sf.mem) {
            say(&format!("{}: the memory of what is shown on pull requests could not be written: {e}", q.name));
        }
    }
    (lines, report)
}
