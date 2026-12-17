//! One pass of one queue: what `tick` does with the pass's one read of the ready pull requests,
//! what the surface shows, and what the queue says of its own health (`status.json`, the members of
//! a batch whose steps keep failing).
use super::*;

/// What the end of a pass says of the queue's health. A pass that tried a step (the list was read
/// or failed to read, and the step ran) records it in the state (`State::note_tried`); one the rate
/// limit held, or that panicked or returned early, records nothing. Once the run is long enough
/// (`core::failing`: `TELL_AFTER_STEPS` tried failures and `TELL_AFTER_SECS` across passes that
/// followed each other), each member of the batch under test is told once within the shared pass
/// budget, with the words that fit the error (`core::failing::members_words`); the rest are told in
/// later passes, and a member is counted told only when the write worked. A queue whose label does not
/// exist has nobody to tell: that is a person's decision to make (`doctor` says it as a warning).
pub(crate) fn note_failing(q: &mut Queue, tried: Option<Option<(String, core::failing::Cause)>>, t: u64) {
    if let Some(error) = tried {
        q.state.note_tried(error, t);
    }
    let Some(f) = q.state.failing.as_ref().filter(|f| f.due() && f.cause.kind != core::failing::Kind::LabelMissing) else { return };
    // The error at the moment of the first telling stays the words of every later member's.
    let said = f.said.clone().unwrap_or_else(|| (f.error.clone(), f.cause.clone()));
    // Where the whole words are written decides what the status points to.
    let details = details_of(q.surf.as_ref().map(|sf| (sf.write, &sf.set, sf.mem.no_check_runs)));
    let why = core::failing::status_words(said.1.kind, details);
    // Those not told and not waiting out a refusal, so that members whose writes are refused (and
    // wait, or were given up) do not keep the others from their turn.
    q.state.at = core::Clock(t);
    let members = q.state.cur.iter().flat_map(|b| b.prs.iter().enumerate().map(|(i, n)| core::Pr { number: *n, head_sha: b.heads.get(i).cloned().unwrap_or_default() })).filter(|p| !f.told.contains(&p.number) && core::may_try(&q.state, p, why)).collect();
    let members = core::in_turn(&q.state, members, |p| (p, why));
    let told: Vec<u64> = members.iter().filter(|p| core::tell(&mut q.state, q.hub.as_mut(), p, why)).map(|p| p.number).collect();
    if told.is_empty() {
        return;
    }
    if let Some(f) = q.state.failing.as_mut() {
        f.said = Some(said);
        f.told.extend(told);
    }
}

/// Where the whole words of a failing queue are written on a pull request, from what the queue shows
/// (None: it shows nothing; otherwise whether it writes, its settings, and whether check runs were
/// refused): the comment when `status_comments` is `all`, else the check run, else nowhere.
pub(crate) fn details_of(shows: Option<(bool, &Settings, bool)>) -> core::failing::Details {
    use crate::core::failing::Details;
    match shows {
        Some((true, set, _)) if set.status_comments == surface::Comments::All => Details::Comment,
        Some((true, set, no_check_runs)) if set.check_run && !no_check_runs => Details::CheckRun,
        _ => Details::Nowhere,
    }
}

/// Held pull requests as the queue itself knows them: what it told, and what it wants to tell and has
/// not got through (shown as held, with the reason and that it is not yet written to the pull request).
pub(crate) fn held_view(state: &State) -> BTreeMap<u64, (String, String)> {
    let mut held = state.shown.clone();
    for (n, (head, why)) in &state.telling.wanted {
        if state.shown.get(n) != Some(&(head.clone(), why.clone())) {
            held.insert(*n, (head.clone(), format!("{why} (the reason is not yet written to the pull request: the queue is trying)")));
        }
    }
    held
}

/// What a queue's panics say: how many passes in a row, and the last one's message and place.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Panics {
    pub passes: u32,
    pub said: String,
}

thread_local! {
    static LAST_PANIC: std::cell::RefCell<String> = const { std::cell::RefCell::new(String::new()) };
}

/// Make every panic leave its message and place for the pass that caught it (the hook before it still
/// runs). Once for the process.
fn record_panics() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let before = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            let msg = info.payload().downcast_ref::<&str>().map(|s| s.to_string()).or_else(|| info.payload().downcast_ref::<String>().cloned()).unwrap_or_else(|| "a panic".to_string());
            let at = info.location().map(|l| format!("{}:{}", l.file(), l.line())).unwrap_or_default();
            LAST_PANIC.with(|l| *l.borrow_mut() = format!("{msg} at {at}"));
            before(info)
        }));
    });
}

/// What status.json says of one queue.
pub(crate) fn queue_report(q: &Queue) -> serde_json::Value {
    serde_json::json!({"name": q.name, "last": q.last, "error": q.state.failing.as_ref().map(|f| f.error.as_str()), "error_since": q.state.failing.as_ref().map(|f| f.since), "error_secs": q.state.failing.as_ref().map(|f| f.secs), "error_steps": q.state.failing.as_ref().map(|f| f.steps), "error_kind": q.state.failing.as_ref().map(|f| f.cause.kind.code()), "error_repo": q.state.failing.as_ref().map(|f| f.cause.repo.as_str()), "error_label": q.state.failing.as_ref().map(|f| f.cause.label.as_str()), "cannot_write": core::cannot_write(&q.state), "cannot_write_suspected": q.state.write_block.as_ref().is_some_and(|b| b.suspect), "refused_for_repository": q.state.tell_refused.values().chain(q.state.overflow.values()).filter(|r| !r.own).count(), "tells_given_up": q.state.tell_gave_up, "panics": q.panics.passes, "panic": (q.panics.passes > 0).then(|| q.panics.said.as_str()), "unread": core::unread_needs(&q.state.unread_pending, now()).iter().map(|(n, s)| serde_json::json!({"pr": n, "since": s})).collect::<Vec<_>>(), "needs": core::stack::queue_needs(q.hub.as_ref(), &q.state, now()), "prs": q.surf.as_ref().map(|s| s.report.clone()).unwrap_or_default()})
}

/// The first thing every pass does, before anything can end it early: the shared reader starts its
/// pass, every queue takes its `looked` flag (see `begin_pass`), and the rate limit's hold, if any, is
/// read.
pub(crate) fn start_pass(shared: &gh::labelled::Shared, queues: &mut BTreeMap<String, Queue>) -> Option<gh::limit::Wait> {
    shared.begin_pass();
    begin_pass(queues);
    shared.waiting(Mono::now())
}

/// The start of every pass, for every queue, before anything can end it early (a hold of the whole
/// pass, a failed read, a panic): none of them has looked yet, so the look before the next one is
/// good only if a step of this pass says so at its end.
pub(crate) fn begin_pass(queues: &mut BTreeMap<String, Queue>) {
    for q in queues.values_mut() {
        q.state.begin_pass();
    }
}

/// One queue's pass. One queue failing must not stop the others.
pub(crate) fn run_tick(q: &mut Queue, lim: &Limits, keep: &dyn Keep) {
    run_tick_at(q, lim, keep, now());
}

pub(crate) fn run_tick_at(q: &mut Queue, lim: &Limits, keep: &dyn Keep, t: u64) {
    record_panics();
    if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| tick_at(q, lim, keep, t))).is_err() {
        q.panics.passes = q.panics.passes.saturating_add(1);
        q.panics.said = LAST_PANIC.with(|l| l.borrow().clone());
        say(&format!("{}: this pass panicked ({}), trying again next pass", q.name, q.panics.said));
    } else {
        // A pass that did not panic ends the run of them, whatever it did.
        q.panics = Panics::default();
    }
}

/// How long a state file's counters may go unwritten while nothing a restart needs has changed.
const SAVE_EVERY_SECS: u64 = 60;

/// Whether the saved state is to be written after a pass: at once when something a restart needs
/// changed (the batch and the rest of the state, the start of a failing run, whether it is due, who
/// was told), otherwise (only counters: the steps and seconds of a run, the last error, the time of the
/// last look) at most once in `SAVE_EVERY_SECS`.
pub(crate) fn save_due(before: &State, after: &State, saved_at: u64, t: u64) -> bool {
    if before == after {
        return false;
    }
    // Waits of refused tellings are counters a restart can lose (it tries once more): they do not force a write.
    let needs = |s: &State| State { seen_at: None, failing: None, tell_refused: Default::default(), overflow: Default::default(), streak: Default::default(), first_wanted: Default::default(), write_block: None, tell_gave_up: 0, ..s.clone() };
    needs(before) != needs(after) || core::failing::restart_needs(&before.failing) != core::failing::restart_needs(&after.failing) || t.saturating_sub(saved_at) >= SAVE_EVERY_SECS
}

/// A state kept aside younger than this and with no identity of its own is taken back.
const LOST_NO_ID_MAX_AGE_SECS: u64 = 86_400;

/// Whether a saved state aside (`text`, `age` seconds since it was last written) is of the repository
/// `id` names now. A state with an id is taken back only when it is the same; one without (written by
/// an older version) only when it is younger than a day; when the repository's id cannot be read
/// now, nothing is taken back.
pub(crate) fn lost_state_is_ours(text: &str, id: Option<&str>, age: u64) -> Result<(), String> {
    let theirs = serde_json::from_str::<serde_json::Value>(text).ok().and_then(|v| v["repo_id"].as_str().map(str::to_string));
    match (theirs.as_deref(), id) {
        (_, None) => Err("the repository's identity cannot be read now".into()),
        (Some(a), Some(b)) if a == b => Ok(()),
        (Some(a), Some(b)) => Err(format!("it belongs to another repository ({a}, this one is {b})")),
        (None, Some(_)) if age < LOST_NO_ID_MAX_AGE_SECS => Ok(()),
        (None, Some(_)) => Err("it has no identity and is older than a day".into()),
    }
}

/// The saved state of a queue whose repository was lost (`<state>.lost`, see `close_lost`) comes back
/// when the repository does: only when no newer state has been written since, and only when it is of
/// this repository (`lost_state_is_ours`: a repository that takes the name of a lost one does not find
/// its batch, told set and numbers). Otherwise it stays where it is (`ci-pool clean` lists it once a
/// newer state exists). One line says what happened.
pub(crate) fn take_back_lost(name: &str, path: &str, id: Option<&str>) -> Option<String> {
    let lost = format!("{path}.lost");
    if !std::path::Path::new(&lost).exists() || std::path::Path::new(path).exists() {
        return None;
    }
    let age = std::fs::metadata(&lost).and_then(|m| m.modified()).ok().and_then(|m| m.elapsed().ok()).map_or(0, |d| d.as_secs());
    let text = std::fs::read_to_string(&lost).unwrap_or_default();
    if let Err(why) = lost_state_is_ours(&text, id, age) {
        return Some(format!("{name}: the repository can be reached again, but its saved state {lost} is left where it is: {why}"));
    }
    Some(match std::fs::rename(&lost, path) {
        Ok(()) => format!("{name}: the repository can be reached again: its saved state {lost} is taken back"),
        Err(e) => format!("{name}: the repository can be reached again, but its saved state {lost} could not be taken back ({e})"),
    })
}

/// A live saved state that names another repository than the one of this name now is set aside
/// (`<state>.other`) and not used: the repository was deleted and the name taken again.
pub(crate) fn set_aside_if_another(name: &str, path: &str, state: &State, id: Option<&str>) -> Option<String> {
    let (Some(mine), Some(now)) = (state.repo_id.as_deref(), id) else { return None };
    if mine == now {
        return None;
    }
    let aside = format!("{path}.other");
    Some(match std::fs::rename(path, &aside) {
        Ok(()) => format!("{name}: the saved state is of another repository ({mine}; this one is {now}): it is set aside as {aside} and the queue starts clean"),
        Err(e) => format!("{name}: the saved state is of another repository ({mine}; this one is {now}) and could not be set aside ({e})"),
    })
}

/// The merge protections and auto-queue of this pass: the lines a dry run says (what each pull
/// request's protections report), and in a real run the check, comment and label written. What
/// was written is kept in the state, so an unchanged pass writes nothing.
pub(crate) fn guard_pass(q: &mut Queue, ready: Option<&[core::Pr]>) -> Vec<String> {
    match ready {
        Some(r) => q.hub.protections(&mut q.state, r),
        None => Vec::new(),
    }
}


#[cfg(test)]
mod tests;
