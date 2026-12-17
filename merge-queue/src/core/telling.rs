//! Telling a pull request where it stands is a write to GitHub that can be refused (a token that
//! cannot write commit statuses, a repository that cannot be written to). A refused write is not
//! tried again at every step: each (pull request, head commit, words) has a growing wait; after
//! `TELL_GIVE_UP` tries it is counted once and waits an hour between tries, but is never dropped, and
//! the hold ends (a write works) makes the entries refused for the repository due again. Three kinds of
//! refusal (`about`): about this pull request (409, 422 and the like: its own wait only, never re-armed
//! by another pull request's success); about the repository or GitHub at once (no answer, 5xx, 401,
//! 429: it holds every telling on the repository for a wait of its own, so that fifty held pull
//! requests cost one request each wait, not fifty); and doubtful (403, 404 on one write: the pull
//! request's own first, the repository's when three different pull requests in a row got it).
//! Every refusal is kept with its wait, whatever its kind (`record`, the one place that stores it): in
//! `State::refused`, or above `REFUSED_MAX` in `State::overflow` (a wait of at least `OVERFLOW_WAIT`,
//! at most `OVERFLOW_PER_STEP` tried in a step); a telling that was refused is never taken for one
//! never tried. While a hold is on or just lifted (`State::draining`, one rule for every way a hold
//! ends) at most `TELL_STEP_MAX` tellings are tried in a step. `in_turn` alternates the oldest and
//! newest untried requests before retries, which take at most half the step. Both the process request
//! budget and the pass's allowance of distinct pull requests apply even without a hold.
use super::*;
use std::collections::BTreeSet;

/// Tries of one telling after which it is counted (`tell_gave_up`) and waits `GIVEN_UP_WAIT` between
/// tries. It is never dropped.
pub const TELL_GIVE_UP: u32 = 6;

/// The wait between tries of a telling that was counted as given up.
pub const GIVEN_UP_WAIT: u64 = 3600;

/// Tellings tried in one step while anything is refused (the rest wait for the next step): a repository
/// that works again is told in steps of this many, inside the request budget, not all at once.
pub const TELL_STEP_MAX: u32 = 20;

/// How the write went.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Wrote {
    Done,
    /// Not tried: the request budget or a rate limit holds it. Not a refusal, not counted.
    Held,
    /// GitHub (or the network) refused; `status` is 0 when no answer came.
    Refused { status: u16, why: String },
}

/// The wait after the n-th refusal: 30 s, doubling, at most half an hour.
pub fn backoff(tries: u32) -> u64 {
    (30u64 << tries.saturating_sub(1).min(6)).min(1800)
}

/// What a telling that was refused remembers.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Refused {
    pub tries: u32,
    /// Not before this time.
    pub next: u64,
    pub gave_up: bool,
    /// Refused for a reason of its own pull request: never re-armed by another one's success.
    #[serde(default)]
    pub own: bool,
    /// Told by the gate for a held pull request: dropped when that pull request is no longer held.
    #[serde(default)]
    pub gate: bool,
    /// A 403 or 404 that was first the pull request's own and counted for the repository when three
    /// different pull requests in a row got it; own again when a write works.
    #[serde(default)]
    pub promoted: bool,
}

/// What a refusal says it is about.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum About {
    /// The repository or GitHub, at once: no answer, 5xx, 401, 429 (a 403 that comes with a limit is
    /// made a 429 where it is read).
    Repository,
    /// The pull request's own first (403, 404 on its write); the repository's when three different
    /// pull requests in a row got it and no write worked between.
    Doubtful,
    /// The pull request: 409, 422 and the other refusals of one write.
    PullRequest,
}

pub fn about(status: u16) -> About {
    match status {
        0 | 401 | 429 | 500..=599 => About::Repository,
        403 | 404 => About::Doubtful,
        _ => About::PullRequest,
    }
}

/// Different pull requests in a row that got the same doubtful status, with no write working between.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Streak {
    pub status: u16,
    pub prs: BTreeSet<u64>,
}

/// Pull requests in a row with the same doubtful status that make it the repository's.
pub const STREAK_TRIPS: usize = 3;

/// The repository cannot be written to: no telling is tried on it before `until`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WriteBlock {
    pub until: u64,
    /// Refusals in a row, which grow the wait.
    pub tries: u32,
    pub status: u16,
    pub why: String,
    /// Set by three pull requests in a row with a doubtful status: pull requests never tried are
    /// still tried (each costs one write, once), the ones refused before wait.
    #[serde(default)]
    pub suspect: bool,
}

/// Waiting tellings kept one by one; above this a refused telling for its own reason is kept in
/// `State::overflow` with a shared wait and a few tried in each step.
pub const REFUSED_MAX: usize = 1000;

/// Overflow tellings tried in one step (a rotating sample).
pub const OVERFLOW_PER_STEP: u32 = 10;

/// The least wait of an overflow telling between tries.
pub const OVERFLOW_WAIT: u64 = 1800;

/// What the step in progress knows of tellings (not saved, never a difference between two states).
#[derive(Clone, Debug, Default)]
pub struct Round {
    pub at: u64,
    /// Tellings tried in this step.
    pub attempts: u32,
    /// Of them, tellings that were refused before.
    pub retries: u32,
    /// Of them, overflow tellings.
    pub overflow: u32,
    /// What every telling asked for in this step wants the pull request to say (by number), whether
    /// or not it got through: the queue's own facts of where a pull request stands.
    pub wanted: BTreeMap<u64, (String, String)>,
    /// What is left of the pass's one budget of pull requests to write on (`Limits::told`, `[queue]
    /// status_writes_per_pass`): every telling of the pass spends it, whoever makes it, in the one order
    /// `in_turn` gives. Set by the step, read after it by the tellings of the surface and of a failing batch.
    pub left: usize,
    charged: BTreeSet<u64>,
}

impl Round {
    /// Charge once per pull request, however many parts of its update are sent.
    pub(crate) fn charge(&mut self, n: u64) -> bool {
        if self.left == 0 {
            return self.charged.contains(&n);
        }
        if self.charged.insert(n) {
            self.left -= 1;
        }
        true
    }

    pub(super) fn write(&mut self, n: u64, send: impl FnOnce() -> Wrote) -> Wrote {
        let before = self.left;
        if !self.charge(n) {
            return Wrote::Held;
        }
        let result = send();
        if result == Wrote::Held && self.left != before {
            self.charged.remove(&n);
            self.left = before;
        }
        result
    }

    pub(super) fn pending(&mut self, hub: &mut dyn Hub, n: u64, why: &str) -> bool {
        self.write(n, || hub.show_ok(n, "pending", why)) == Wrote::Done
    }
}
impl PartialEq for Round {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}
impl Eq for Round {}

fn number_of(key: &str) -> Option<u64> {
    key.split('@').next().and_then(|n| n.parse::<u64>().ok())
}

/// At the start of a step: forget what the last step wanted, and the waits of pull requests that
/// left the queue (`live` has every number still in it); a wait that ended with nothing waiting goes.
pub fn begin(state: &mut State, now: u64, live: &BTreeSet<u64>) {
    let last = state.telling.attempts;
    let was_a_step = state.telling.at != 0;
    state.telling = Round { at: now, ..Round::default() };
    state.tell_refused.retain(|k, _| number_of(k).is_none_or(|n| live.contains(&n)));
    state.overflow.retain(|k, _| number_of(k).is_none_or(|n| live.contains(&n)));
    state.first_wanted.retain(|n, _| live.contains(n));
    state.streak.prs.retain(|n| live.contains(n));
    // A hold that lifted is drained when a step needed fewer tellings than it may try.
    // (A step of the process before a restart is not known: `at` is 0.)
    if state.draining && state.write_block.is_none() && last < TELL_STEP_MAX && was_a_step {
        state.draining = false;
    }
    // A hold whose wait is over with nothing left that was refused for the repository (or every pull
    // request gone) says nothing: neither `doctor` nor the next telling is held by it.
    let nothing_waits = live.is_empty() || !state.tell_refused.values().chain(state.overflow.values()).any(|r| !r.own);
    if nothing_waits && state.write_block.as_ref().is_some_and(|b| now >= b.until) {
        end_hold(state, now, true);
    }
}

/// The one place a hold ends (the only assignment that clears `write_block`): one drain rule for every
/// way it ends, whether a write worked or the hold's wait ran out with nothing left refused for the
/// repository. What was refused for the repository is told in steps of `TELL_STEP_MAX` (`draining`).
/// `proof`: the repository is known to work (not a hold that was only suspected and ended by a pull
/// request never tried before); then what was refused for it is due, else the pull requests it was
/// counted for go back to being their own, with their own waits.
fn end_hold(state: &mut State, now: u64, proof: bool) {
    if state.write_block.take().is_none() {
        return;
    }
    state.draining = true;
    for r in state.tell_refused.values_mut().chain(state.overflow.values_mut()) {
        if proof && !r.own {
            r.next = r.next.min(now);
        } else if r.promoted {
            r.own = true;
        }
        r.promoted = r.promoted && !r.own;
    }
}

/// `items` in the order tellings are tried (`turn`): the ones refused least first; of those never tried,
/// alternately the ones wanted longest ago and the ones wanted most recently, so that a stream of
/// arrivals cannot starve the old ones; among pull requests wanted in the same step, the order they
/// come in (the queue's: the front first).
pub fn in_turn<T>(state: &State, items: Vec<T>, of: impl Fn(&T) -> (&Pr, &str)) -> Vec<T> {
    use std::collections::VecDeque;
    let mut fresh = BTreeMap::<u64, VecDeque<T>>::new();
    let mut retries = Vec::new();
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        let (p, why) = of(&item);
        let key = turn(state, p, why);
        if key.0 == 0 {
            let age = state.first_wanted.get(&p.number).copied().unwrap_or(state.at.0);
            fresh.entry(age).or_default().push_back(item);
        } else {
            retries.push((key, item));
        }
    }
    // Each age keeps queue order. Removing the front of a long queue must not move its tail.
    let mut oldest = true;
    while let Some(mut group) = if oldest { fresh.first_entry() } else { fresh.last_entry() } {
        out.push(group.get_mut().pop_front().expect("each age has a telling"));
        if group.get().is_empty() {
            group.remove();
        }
        oldest = !oldest;
    }
    retries.sort_by_key(|(k, _)| *k);
    out.extend(retries.into_iter().map(|(_, t)| t));
    out
}

/// The waits of pull requests the gate no longer holds (`held`: numbers) while they are still in the
/// queue (`ready`) go at once: there is nothing left to tell them.
pub fn drop_unheld(state: &mut State, ready: &[u64], held: &[u64]) {
    let keep = |k: &String, r: &Refused| !r.gate || number_of(k).is_none_or(|n| !ready.contains(&n) || held.contains(&n));
    state.tell_refused.retain(|k, r| keep(k, r));
    state.overflow.retain(|k, r| keep(k, r));
}

fn key(p: &Pr, why: &str) -> String {
    format!("{}@{}#{why}", p.number, p.head_sha)
}

/// Whether a telling may be tried now: it was not refused before, or its wait has ended, and the
/// repository is not held as one that cannot be written to (a suspected hold lets pull requests
/// never tried go on).
pub fn may_try(state: &State, p: &Pr, why: &str) -> bool {
    let now = state.at.0;
    if state.shown.get(&p.number) == Some(&(p.head_sha.clone(), why.to_string())) {
        return false;
    }
    let k = key(p, why);
    let entry = state.tell_refused.get(&k).or_else(|| state.overflow.get(&k));
    if state.write_block.as_ref().is_some_and(|b| now < b.until && !(b.suspect && entry.is_none())) {
        return false;
    }
    // What was refused for the repository is probed once the hold's wait is over, whatever its own wait says.
    entry.is_none_or(|r| now >= r.next || (!r.own && state.write_block.as_ref().is_some_and(|b| now >= b.until)))
}

/// The order tellings are tried in: the ones refused least first (0: never tried), and among equals the
/// pull request that came into the queue last, so that members whose writes keep being refused, and a
/// backlog that was there before a hold began, do not take every turn from the ones that just arrived.
pub fn turn(state: &State, p: &Pr, why: &str) -> (u32, std::cmp::Reverse<u64>) {
    let k = key(p, why);
    let tries = state.tell_refused.get(&k).or_else(|| state.overflow.get(&k)).map_or(0, |r| r.tries);
    (tries, std::cmp::Reverse(state.first_wanted.get(&p.number).copied().unwrap_or(u64::MAX)))
}

/// What a person is told when the queue cannot write to the repository (for `doctor`): the status
/// GitHub answered with and its words; None when writes work or have not been refused.
pub fn cannot_write(state: &State) -> Option<String> {
    state.write_block.as_ref().map(|b| format!("{} {}", b.status, b.why))
}

/// Tell a pull request why, on its current head commit, unless it was already told exactly that for
/// this commit. Whether it has been told (now or before): a write that did not work is not a telling,
/// and is tried again only after its wait (`may_try`).
pub fn tell(state: &mut State, hub: &mut dyn Hub, p: &Pr, why: &str) -> bool {
    tell_as(state, hub, p, why, false)
}

/// Record what a step wants a pull request to say without writing it (the pass's budget of writes is
/// spent, or the telling waits out a refusal): what is shown of it as held depends on this.
pub fn want(state: &mut State, p: &Pr, why: &str) {
    state.telling.wanted.insert(p.number, (p.head_sha.clone(), why.to_string()));
    state.first_wanted.entry(p.number).or_insert(state.at.0);
}

/// A verdict can add a landing hold or end the step early. Only now are all the reasons
/// known, including the ones behind the batch, so they can take turns together.
pub(super) fn announce_batch(state: &mut State, hub: &mut dyn Hub, queued: &[Pr]) {
    let wanted = std::mem::take(&mut state.telling.wanted);
    let due = queued.iter().filter_map(|p| {
        let seen = wanted.get(&p.number)?;
        (state.shown.get(&p.number) != Some(seen)).then_some((p, seen))
    }).collect();
    for (p, seen) in in_turn(state, due, |(p, seen)| (*p, &seen.1)) {
        if send(state, hub, p, &seen.1, true) {
            state.shown.insert(p.number, seen.clone());
        }
    }
    state.telling.wanted = wanted;
}

/// `tell` for a pull request the gate holds: its wait goes when it is no longer held (`drop_unheld`).
pub fn tell_held(state: &mut State, hub: &mut dyn Hub, p: &Pr, why: &str) -> bool {
    tell_as(state, hub, p, why, true)
}

/// What an earlier reason or head commit of this pull request left behind goes when it is told
/// another: there is nothing left to tell for the old one.
fn forget_other_keys(state: &mut State, number: u64, keep: &str) {
    let prefix = format!("{number}@");
    let old: Vec<String> = state.tell_refused.range(prefix.clone()..).take_while(|(k, _)| k.starts_with(&prefix)).map(|(k, _)| k.clone()).filter(|k| k != keep).collect();
    for k in old {
        state.tell_refused.remove(&k);
    }
    let old: Vec<String> = state.overflow.range(prefix.clone()..).take_while(|(k, _)| k.starts_with(&prefix)).map(|(k, _)| k.clone()).filter(|k| k != keep).collect();
    for k in old {
        state.overflow.remove(&k);
    }
}

/// Where a refusal was kept.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Store {
    Refused,
    Overflow,
}

/// The one place a refusal is stored, whatever its kind: with its wait, in `refused` or, when that holds
/// `REFUSED_MAX` already, in `overflow` (never dropped, so a refused telling is never read as one never
/// tried). `own`: the pull request's own refusal; `promoted`: counted for the repository after a streak.
fn record(state: &mut State, k: String, own: bool, promoted: bool, gate: bool, now: u64) -> Store {
    let store = if state.tell_refused.contains_key(&k) || (!state.overflow.contains_key(&k) && state.tell_refused.len() < REFUSED_MAX) { Store::Refused } else { Store::Overflow };
    let map = if store == Store::Refused { &mut state.tell_refused } else { &mut state.overflow };
    let r = map.entry(k).or_default();
    r.tries += 1;
    r.own = own;
    r.promoted = promoted;
    r.gate = gate;
    let wait = if r.tries >= TELL_GIVE_UP { GIVEN_UP_WAIT } else { backoff(r.tries) };
    r.next = now + if store == Store::Overflow { wait.max(OVERFLOW_WAIT) } else { wait };
    if r.tries >= TELL_GIVE_UP && !r.gave_up {
        r.gave_up = true;
        state.tell_gave_up += 1;
    }
    store
}

fn tell_as(state: &mut State, hub: &mut dyn Hub, p: &Pr, why: &str, gate: bool) -> bool {
    let seen = (p.head_sha.clone(), why.to_string());
    if state.shown.get(&p.number) == Some(&seen) {
        return true;
    }
    state.telling.wanted.insert(p.number, seen.clone());
    state.first_wanted.entry(p.number).or_insert(state.at.0);
    if send(state, hub, p, why, gate) {
        state.shown.insert(p.number, seen);
        return true;
    }
    false
}

/// A warning and a hold share the same refusal history and write result.
pub(super) fn send(state: &mut State, hub: &mut dyn Hub, p: &Pr, why: &str, gate: bool) -> bool {
    let k = key(p, why);
    forget_other_keys(state, p.number, &k);
    if !may_try(state, p, why) {
        return false;
    }
    let now = state.at.0;
    if state.telling.at != now {
        state.telling = Round { at: now, wanted: std::mem::take(&mut state.telling.wanted), left: state.telling.left, ..Round::default() };
    }
    let known = state.tell_refused.contains_key(&k);
    let in_overflow = state.overflow.contains_key(&k);
    let promoted_before = known || in_overflow;
    // While a hold lifts, tellings are spread; retries never take more than half of a step, and
    // the overflow is a small rotating sample.
    if ((state.write_block.is_some() || state.draining) && state.telling.attempts >= TELL_STEP_MAX) || (known && state.telling.retries >= TELL_STEP_MAX / 2) || (in_overflow && state.telling.overflow >= OVERFLOW_PER_STEP) {
        return false;
    }
    match state.telling.write(p.number, || hub.show_ok(p.number, "pending", why)) {
        Wrote::Done => {
            state.telling.attempts += 1;
            state.telling.retries += u32::from(known);
            state.telling.overflow += u32::from(in_overflow);
            state.tell_refused.remove(&k);
            state.overflow.remove(&k);
            state.streak = Streak::default();
            end_hold(state, now, !state.write_block.as_ref().is_some_and(|b| b.suspect) || promoted_before);
            true
        }
        Wrote::Held => false,
        Wrote::Refused { status, why: said } => {
            state.telling.attempts += 1;
            state.telling.retries += u32::from(known);
            state.telling.overflow += u32::from(in_overflow);
            let kind = about(status);
            let mut tripped = false;
            if kind == About::Doubtful {
                if state.streak.status != status {
                    state.streak = Streak { status, prs: BTreeSet::new() };
                }
                if state.streak.prs.len() < STREAK_TRIPS {
                    state.streak.prs.insert(p.number);
                }
                tripped = state.streak.prs.len() >= STREAK_TRIPS;
            }
            let repo = kind == About::Repository || tripped;
            record(state, k, !repo, tripped && kind == About::Doubtful, gate, now);
            if tripped {
                // The pull requests of the streak are counted for the repository now.
                let prs = state.streak.prs.clone();
                for (key, r) in state.tell_refused.iter_mut().chain(state.overflow.iter_mut()) {
                    if number_of(key).is_some_and(|n| prs.contains(&n)) {
                        r.own = false;
                        r.promoted = true;
                    }
                }
            }
            if repo {
                let b = state.write_block.get_or_insert_with(|| WriteBlock { suspect: true, ..WriteBlock::default() });
                b.tries += 1;
                b.until = now + backoff(b.tries);
                b.status = status;
                b.why = said;
                b.suspect = b.suspect && kind != About::Repository;
            }
            false
        }
    }
}

#[cfg(test)]
mod tests;
