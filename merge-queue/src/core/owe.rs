//! What a landing leaves the queue to do after the base moved (`Hub::owes`): a squashed pull
//! request is closed by the queue, with the issues it closes, as GitHub does not call it merged.
//!
//! The queue's own state is the record of what it landed, never the base's history: each entry is
//! written down before the base moves (`Hub::checkpoint`) and resolved after; every pass finishes what is
//! due first. An entry that cannot be finished is tried again with a growing wait, keeps its pull
//! request out of every batch, and is named by `doctor` once late (`late`). Once done, what landed
//! is kept (`State::landed`), so a closed pull request reopened at that head does not land again.
use super::*;
use std::collections::BTreeSet;

/// How many entries may be owed at once. With this many, nothing more lands until some are done:
/// a landing the queue could not close would otherwise be landed again.
pub const OWED_MAX: usize = 256;
/// How many landings `State::landed` keeps, the newest.
pub const LANDED_MAX: usize = 4096;
/// An entry owed this long is named by `doctor`.
pub const LATE_SECS: u64 = 3600;
/// The waits after failed tries: the next two passes, then a minute doubling to half an hour.
const RETRY: Backoff = Backoff { grace: 2, first_secs: 60, cap_secs: 1800 };

/// A pull request a landing leaves the queue to close itself (`Hub::owes`, `Hub::finish`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Closing {
    pub number: u64,
    /// The head it was built from.
    pub head: String,
    /// The commit it lands as.
    pub commit: String,
    /// Written before the base was moved, and not known since whether it moved: the next pass
    /// asks whether the base holds `commit`, and drops the entry when it does not.
    pub landing: bool,
    /// Failed tries, the reason of the last one, and the time before which none is made.
    pub tries: u32,
    #[serde(default)]
    pub why: String,
    pub next: u64,
    /// When it was written: `doctor` names one owed for long (`owe::late`).
    pub since: u64,
}

/// The ready pull requests that owe nothing.
pub fn not_owed(state: &State, ready: Vec<Pr>) -> Vec<Pr> {
    if state.closing.is_empty() {
        return ready;
    }
    let owed: BTreeSet<u64> = state.closing.iter().map(|o| o.number).collect();
    ready.into_iter().filter(|p| !owed.contains(&p.number)).collect()
}

/// The ready pull requests not labelled again at a head the queue landed already (`State::landed`).
/// One that is (a person reopened it after the queue closed it) is taken out, which removes its
/// label, so it is told once: landing it again would add an empty commit.
pub(super) fn not_landed(state: &mut State, hub: &mut dyn Hub, ready: Vec<Pr>) -> Result<Vec<Pr>, String> {
    let mut out = Vec::with_capacity(ready.len());
    for p in ready {
        match state.landed.iter().find(|l| l.0 == p.number && l.1 == p.head_sha) {
            Some(l) => {
                if state.telling.charge(p.number) {
                    hub.eject(p.number, &format!("this commit already landed as {}; push a new commit to queue it again", l.2.chars().take(12).collect::<String>()))?;
                }
            }
            None => out.push(p),
        }
    }
    Ok(out)
}

/// Keep that `o` landed, the newest `LANDED_MAX`. An entry with no head (one written before heads
/// were kept) names nothing a pull request could be labelled again at.
fn remember(state: &mut State, o: &Closing) {
    if o.head.is_empty() || state.landed.iter().any(|l| l.0 == o.number && l.1 == o.head) {
        return;
    }
    state.landed.push_back((o.number, o.head.clone(), o.commit.clone()));
    while state.landed.len() > LANDED_MAX {
        state.landed.pop_front();
    }
}

/// What the queue knows it landed and closed itself, the newest first: the entries still owed that
/// landed, then `State::landed`. (pull request, head, commit), for what a pull request that left
/// the queue shows: the queue's own record, never GitHub's history.
pub fn landed(state: &State) -> Vec<(u64, String, String)> {
    let owed = state.closing.iter().filter(|o| !o.landing).map(|o| (o.number, o.head.clone(), o.commit.clone()));
    owed.chain(state.landed.iter().rev().cloned()).collect()
}

pub(super) enum Preparation {
    Full(String),
    Ready,
    Checkpointed(Vec<Closing>),
}

/// Save the intent before moving the base. Keep the previous debts until we know
/// whether the local rules let the request leave.
pub(super) fn before(state: &mut State, hub: &mut dyn Hub, tip: &str, members: &[Pr], now: u64) -> Result<Preparation, String> {
    let owes = hub.owes(members, tip)?;
    if owes.is_empty() {
        return Ok(Preparation::Ready);
    }
    let mut owed: Vec<Closing> = state.closing.iter().filter(|o| !owes.iter().any(|(n, _)| *n == o.number)).cloned().collect();
    if owed.len() + owes.len() > OWED_MAX {
        return Ok(Preparation::Full(format!("the queue has {} landed pull requests it could not finish yet, and lands no more until they are (`ci-pool doctor` says why)", owed.len())));
    }
    for (n, commit) in owes {
        // `land` has the head of every member by now: the one a batch kept without heads gets the
        // head GitHub gives just before the landing (`gate::fresh_split`).
        let head = members.iter().find(|p| p.number == n).map(|p| p.head_sha.clone()).filter(|h| !h.is_empty());
        let head = head.ok_or_else(|| format!("the head #{n} was built from is not known, so its landing is not written down and the base is not moved"))?;
        owed.push(Closing { number: n, head, commit, landing: true, tries: 0, why: String::new(), next: 0, since: now });
    }
    let was = std::mem::replace(&mut state.closing, owed);
    if let Err(e) = hub.checkpoint(state) {
        state.closing = was;
        return Err(format!("the queue's state could not be written, so the base is not moved: {e}"));
    }
    Ok(Preparation::Checkpointed(was))
}

/// GitHub answered the move of the base: moved (the members' entries are owed now) or not (they
/// never landed and go).
pub(super) fn moved(state: &mut State, members: &[Pr], moved: bool) {
    let ours = |o: &Closing| o.landing && members.iter().any(|p| p.number == o.number);
    if moved {
        for o in state.closing.iter_mut() {
            if ours(o) {
                o.landing = false;
            }
        }
    } else {
        state.closing.retain(|o| !ours(o));
    }
}

/// Finish every entry that is due. A failure is kept with its reason and tried again later, never
/// an error of the pass: one pull request does not stop the queue. A dry run finishes nothing.
pub(super) fn settle(state: &mut State, hub: &mut dyn Hub, now: u64) {
    if !hub.writes() || !state.closing.iter().any(|o| o.next <= now) {
        return;
    }
    let mut base: Option<Result<String, String>> = None;
    let mut keep = Vec::with_capacity(state.closing.len());
    for mut o in std::mem::take(&mut state.closing) {
        if o.next > now || !state.telling.charge(o.number) {
            keep.push(o);
            continue;
        }
        let done = finish_one(hub, &mut base, &mut o);
        if !o.landing {
            remember(state, &o);
        }
        if let Err(e) = done {
            o.tries += 1;
            o.next = now + RETRY.wait(o.tries);
            o.why = e.chars().take(300).collect();
            keep.push(o);
        }
    }
    state.closing = keep;
}

/// One entry; Ok when nothing is left of it. One still `landing` is finished only when the base
/// holds its commit, and otherwise never landed. So is one with no head (written before heads
/// were kept): the base holding its commit alone settles it, as there is no head to compare.
fn finish_one(hub: &mut dyn Hub, base: &mut Option<Result<String, String>>, o: &mut Closing) -> Result<(), String> {
    if o.landing || o.head.is_empty() {
        let tip = base.get_or_insert_with(|| hub.base_sha()).clone()?;
        if !hub.contains(&tip, &o.commit)? {
            return Ok(());
        }
        o.landing = false;
    }
    hub.finish(&Pr { number: o.number, head_sha: o.head.clone() }, &o.commit)
}

/// What `doctor` says: each entry owed for `LATE_SECS` or longer, with the last failure.
pub fn late(state: &State, now: u64) -> Vec<String> {
    let late = state.closing.iter().filter(|o| now.saturating_sub(o.since) >= LATE_SECS);
    late.map(|o| {
        let what = if o.landing { "may have landed" } else { "landed" };
        let why = if o.why.is_empty() { "not tried yet".to_string() } else { format!("last: {}", o.why) };
        let short: String = o.commit.chars().take(12).collect();
        format!("#{} {what} as {short} {} min ago and is not finished after {} tries ({why})", o.number, now.saturating_sub(o.since) / 60, o.tries)
    })
    .collect()
}
