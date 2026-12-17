//! Stopping the queue by hand or by the clock. A pause stops everything: nothing is tested and
//! nothing lands, the batch under test is called off and keeps its place. A freeze or a closed
//! merge window stops only the landing: the pull requests it holds back are tested as usual and
//! wait, green, until it lifts, and a pull request it does not hold back goes first.
//!
//! The one question "may this pull request land now" is `rules::stops`; this file is what the
//! queue does with the answer, in the places a pull request could land or take the test branch.
use super::rules::{stops, Rules, Stop, Stops};
use super::*;

/// What the questions about stopping need: the rules, the facts of the pull requests they scope to, and the
/// freezing issue. Every `Hub` has them; so has anything else that can say them (the comment commands ask
/// the same questions about a push they were told to make).
pub trait Stopping {
    fn frozen(&mut self) -> Result<Option<String>, String>;
    fn rules(&mut self) -> Result<Rules, String>;
    fn rules_now(&mut self) -> Result<Option<(Rules, u64)>, String>;
    fn facts(&mut self, prs: &[Pr]) -> Result<BTreeMap<u64, Facts>, String>;
}

impl<T: Hub + ?Sized> Stopping for T {
    fn frozen(&mut self) -> Result<Option<String>, String> {
        Hub::frozen(self)
    }
    fn rules(&mut self) -> Result<Rules, String> {
        Hub::rules(self)
    }
    fn rules_now(&mut self) -> Result<Option<(Rules, u64)>, String> {
        Hub::rules_now(self)
    }
    fn facts(&mut self, prs: &[Pr]) -> Result<BTreeMap<u64, Facts>, String> {
        Hub::facts(self, prs)
    }
}

/// How a pull request is told the queue is paused (and how a told pull request is found again).
pub(super) const PAUSED: &str = "the merge queue is paused";

/// Why each of these pull requests may not land now: the rules, and a freezing issue on the
/// repository when something waits for it (an empty list asks GitHub nothing).
pub(super) fn stops_for<H: Stopping + ?Sized>(hub: &mut H, rules: &Rules, prs: &[Pr], now: u64) -> Result<Stops, String> {
    if prs.is_empty() {
        return Ok(Stops::new());
    }
    let issue = hub.frozen()?;
    Ok(stops(rules, issue.as_deref(), &hub.facts(prs)?, &numbers(prs), now))
}

fn numbers(prs: &[Pr]) -> Vec<u64> {
    prs.iter().map(|p| p.number).collect()
}

/// The words of the pause that holds while what pauses and freezes the queue cannot be read.
pub(super) fn unread(e: &str) -> String {
    format!("what pauses and freezes the queue could not be read ({e}): nothing lands until it can")
}

/// The last look before the test branch is pushed: a pause made since the step began stops the
/// test (a freeze or a closed window does not: testing goes on). An unreadable answer is a pause.
pub(super) fn paused_now(hub: &mut dyn Hub) -> Option<String> {
    match hub.rules_now() {
        Ok(Some((rules, _))) => rules.pause.map(|p| p.reason),
        Ok(None) => None,
        Err(e) => Some(unread(&e)),
    }
}

/// Why a push into a pull request's own branch waits, for the part of the queue that writes to pull
/// requests without moving the base branch (the conflict pass). A push starts CI on a pull request
/// that a freeze or a closed window holds back, so it waits as the landing does: a pause holds
/// every pull request, a freeze or a window the ones it names (`stops_for`, the question the queue
/// asks of its batches), and rules or facts that cannot be read hold all of them. Nothing is asked
/// of GitHub for an empty list or under a pause.
pub fn pushes_held<H: Stopping + ?Sized>(hub: &mut H, prs: &[Pr], now: u64) -> BTreeMap<u64, String> {
    let all = |why: String| prs.iter().map(|p| (p.number, why.clone())).collect();
    let rules = match hub.rules() {
        Ok(r) => r,
        Err(e) => return all(not_read(&e)),
    };
    if let Some(p) = rules.pause {
        return all(format!("{PAUSED}: {}", p.reason));
    }
    match stops_for(hub, &rules, prs, now) {
        Ok(held) => held.into_iter().map(|(n, s)| (n, s.why().to_string())).collect(),
        Err(e) => all(not_read(&e)),
    }
}

/// The last look before such a push, as `held_now` is before the base moves: the rules are read
/// again (`Hub::rules_now`, a local read) and judged at that moment, so a pause or a freeze made
/// since the pass began stops this push and not the next one. A freezing issue is a request and is
/// not asked again here. Why it waits, or nothing.
pub fn push_held_now<H: Stopping + ?Sized>(hub: &mut H, pr: &Pr) -> Option<String> {
    let (rules, now) = match hub.rules_now() {
        Ok(Some(read)) => read,
        Ok(None) => return None,
        Err(e) => return Some(not_read(&e)),
    };
    if let Some(p) = rules.pause {
        return Some(format!("{PAUSED}: {}", p.reason));
    }
    match hub.facts(std::slice::from_ref(pr)) {
        Ok(facts) => stops(&rules, None, &facts, &[pr.number], now).remove(&pr.number).map(|s| s.why().to_string()),
        Err(e) => Some(not_read(&e)),
    }
}

fn not_read(e: &str) -> String {
    format!("what pauses and freezes the queue could not be read ({e}): nothing is pushed until it can")
}

/// The last look before the base branch is moved, whether by a tested batch or by one that needs no
/// test: the rules are read again (`Hub::rules_now`, a local read) and judged at that moment, so a
/// pause, a freeze made since the step began, or a window that has closed since stops this move and
/// not the next one. What it answers is what the batch waits for, and nothing is kept of it: it is no
/// refusal of GitHub's, and the next step reads the rules as they are and decides what to do with
/// the batch. A freezing issue on the repository is a request, so it is not asked again here.
pub(super) fn held_now(hub: &mut dyn Hub, members: &[Pr], facts: &BTreeMap<u64, Facts>) -> Option<Did> {
    let (rules, now) = match hub.rules_now() {
        Ok(Some(read)) => read,
        Ok(None) => return None,
        Err(e) => return Some(Did::Paused(unread(&e))),
    };
    if let Some(p) = rules.pause {
        return Some(Did::Paused(p.reason));
    }
    let prs = numbers(members);
    let held = stops(&rules, None, facts, &prs, now);
    (!held.is_empty()).then(|| waiting(&prs, &held))
}

/// Whether words shown on a pull request are those of a pause, a freeze or a closed window (they are
/// told by `rules::stops`, `paused` and `unread`), not of a requirement or a protection.
pub(super) fn is_stop_words(why: &str) -> bool {
    why.starts_with("frozen") || why.starts_with("waiting_schedule:") || why.starts_with(PAUSED) || why.starts_with("what pauses and freezes the queue could not be read")
}

/// The queue is paused: every test in progress is called off, with what is built on it, and put back at
/// the front in the order it was, so that resuming tests it again in the same order; every pull request
/// waiting is told why (a bounded number of them in each step, see `gate::announce`). A batch whose runs
/// have all ended is kept: its answer is already there to be read after the resume. `queued` is the pass's
/// list.
pub(super) fn paused(state: &mut State, hub: &mut dyn Hub, why: &str, queued: &[Pr]) -> Result<Did, String> {
    let mut gone: Vec<Build> = Vec::new();
    for b in state.builds().cloned().collect::<Vec<_>>() {
        // A dry run cancels nothing: it says that the queue is paused, which is not an error. A test that is
        // over has nothing to stop; its answer waits for the resume.
        if gone.iter().any(|g| g.tip == b.tip) || !hub.writes() || !hub.going(&b.tip)? {
            continue;
        }
        let above = state.above(&b.tip);
        hub.call_off(&b.tip)?;
        for a in &above {
            let _ = hub.call_off(&a.tip);
        }
        gone.push(b);
        let fresh: Vec<Build> = above.into_iter().filter(|a| !gone.iter().any(|g| g.tip == a.tip)).collect();
        gone.extend(fresh);
    }
    for b in &gone {
        state.take(&b.tip);
    }
    for b in gone.iter().rev() {
        let part = Part { prs: b.prs.clone(), ..state.again(b) };
        state.pending.push_front(part);
    }
    let text = format!("{PAUSED}: {why}");
    let all: Vec<(u64, String)> = queued.iter().map(|p| (p.number, text.clone())).collect();
    gate::announce(state, hub, queued, &all, &HashMap::new());
    Ok(Did::Paused(why.to_string()))
}

/// The queue is not paused (any more): take back the words of a pause, on the pull requests that
/// are still queued and within the budget of the pass. One that has left the queue is forgotten
/// without a word: nothing is written on it.
pub(super) fn resumed(state: &mut State, hub: &mut dyn Hub, queued: &[Pr]) {
    let waiting: Vec<u64> = state.shown.iter().filter(|(_, (_, why))| why.starts_with(PAUSED)).map(|(n, _)| *n).collect();
    if waiting.is_empty() {
        return;
    }
    let queued: HashSet<u64> = queued.iter().map(|p| p.number).collect();
    for n in waiting {
        if !queued.contains(&n) || state.telling.pending(hub, n, "in the merge queue") {
            state.shown.remove(&n);
        }
    }
}

/// A batch whose test went green and is about to land: when a freeze or a closed window holds
/// all of its members back, they are told why and it waits (a pull request ahead of it that is
/// not held back would have gone first, see `give_way`); when it holds back only some, the others
/// go first. When nothing holds it back, the words said earlier are taken back and it lands.
pub(super) fn hold_batch(state: &mut State, hub: &mut dyn Hub, rules: &Rules, chain: &[Build], now: u64) -> Result<Option<Did>, String> {
    let members: Vec<Pr> = chain.iter().flat_map(members_of).collect();
    let held = stops_for(hub, rules, &members, now)?;
    if held.is_empty() {
        // Only the words of a pause, a freeze or a window are taken back here: what the merge gate said
        // of a member (a requirement or a protection unmet) is the gate's to take back.
        for p in &members {
            if state.shown.get(&p.number).is_some_and(|(_, why)| is_stop_words(why)) && state.telling.pending(hub, p.number, "in the merge queue") {
                state.shown.remove(&p.number);
            }
        }
        return Ok(None);
    }
    if held.len() < members.len() {
        return put_aside(state, hub, chain, &held).map(Some);
    }
    for p in &members {
        if let Some(s) = held.get(&p.number) {
            gate::tell(state, hub, p, s.why());
        }
    }
    let prs: Vec<u64> = members.iter().map(|p| p.number).collect();
    Ok(Some(waiting(&prs, &held)))
}

/// A landing by merge that an earlier step prepared, looked at again with what stops the queue now (before the
/// last look of `held_now`, which reads no freezing issue): a freeze or a closed window that holds any member
/// back holds the merge, which cannot land in parts. They are told why, and it waits where it is.
pub(super) fn hold_prepared(state: &mut State, hub: &mut dyn Hub, rules: &Rules, members: &[Pr], now: u64) -> Result<Option<Did>, String> {
    let held = stops_for(hub, rules, members, now)?;
    if held.is_empty() {
        return Ok(None);
    }
    for p in members {
        if let Some(s) = held.get(&p.number) {
            gate::tell(state, hub, p, s.why());
        }
    }
    Ok(Some(waiting(&numbers(members), &held)))
}

/// What a green batch that waits answers: a freeze first, else the window.
fn waiting(prs: &[u64], held: &Stops) -> Did {
    match held.values().find(|s| matches!(s, Stop::Frozen(_))).or_else(|| held.values().next()) {
        Some(Stop::Frozen(w)) => Did::Frozen(w.clone()),
        Some(Stop::Window(w)) => Did::Scheduled(prs.to_vec(), w.clone()),
        None => Did::Waiting(prs.to_vec()),
    }
}

/// The batch gives up the test branch: its runs are stopped, the members that may land go to the
/// front to be tested again at once, the others to the back. They stay in the queue.
fn put_aside(state: &mut State, hub: &mut dyn Hub, chain: &[Build], held: &Stops) -> Result<Did, String> {
    // The lowest batch of the chain with a member held back gives up the test branch, and so does everything
    // built on it (it was tested as part of it); the batches under it still stand, and land when they are green.
    let Some(low) = chain.iter().find(|b| b.prs.iter().any(|n| held.contains_key(n))) else { return Ok(Did::Idle) };
    let mut gone: Vec<Build> = vec![low.clone()];
    gone.extend(state.above(&low.tip));
    for b in &gone {
        if hub.going(&b.tip)? {
            hub.call_off(&b.tip)?;
        }
    }
    for b in &gone {
        state.take(&b.tip);
    }
    let (mut kept, mut aside): (Vec<u64>, Vec<u64>) = (Vec::new(), Vec::new());
    let mut parts: Vec<Part> = Vec::new();
    for b in &gone {
        let (k, a): (Vec<u64>, Vec<u64>) = b.prs.iter().partition(|n| !held.contains_key(n));
        if !k.is_empty() {
            parts.push(Part { prs: k.clone(), ..state.again(b) });
        }
        kept.extend(k);
        aside.extend(a);
    }
    for part in parts.into_iter().rev() {
        state.pending.push_front(part);
    }
    if !aside.is_empty() {
        state.pending.push_back(Part::of(aside.clone()));
    }
    state.yielded.extend(aside.iter().copied());
    let why = aside.iter().find_map(|n| held.get(n)).map(|s| s.why().to_string()).unwrap_or_default();
    Ok(Did::Yielded(kept, aside, why))
}

/// Admit local reasons before any verdict can end the step. The listing already has the
/// facts for everyone. Only `can_go_first` needs to ask about eligibility behind the batch.
pub(super) fn waiting_behind(state: &mut State, hub: &mut dyn Hub, rules: &Rules, queued: &[Pr], now: u64) -> Result<Stops, String> {
    let mine = stops(rules, None, &hub.facts(queued)?, &numbers(queued), now);
    let flight = state.flight_prs();
    for p in queued.iter().filter(|p| !flight.contains(&p.number)) {
        if let Some(why) = mine.get(&p.number).map(Stop::why).or(rules.notice.as_deref()) {
            telling::want(state, p, why);
        }
    }
    Ok(mine)
}

/// How many pull requests behind a held-back batch are looked at in one step, and for how long
/// one that was found unfit is left alone (a new commit makes it fit to be looked at again).
pub(super) const LOOK: usize = 20;
const PASS_OVER_SECS: u64 = 300;

/// Whether a ready pull request outside the batch could be tested and land now (`batch::unit_of`,
/// among those GitHub's own rules let in). The cheap, local question comes first: what the
/// freezes and windows stop is a function of the facts already read, so only the pull requests
/// nothing stops are asked about GitHub, at most `LOOK` in a step, and one found unfit is not
/// asked about again for `PASS_OVER_SECS` unless its head changed. A step costs at most `LOOK`
/// reviews of GitHub's rules and as many checks, however many pull requests are queued.
fn can_go_first(state: &mut State, hub: &mut dyn Hub, mine: &Stops, b: &Build, queued: &[Pr], now: u64) -> Result<bool, String> {
    let flight = state.flight_prs();
    let others: Vec<Pr> = queued.iter().filter(|p| !b.prs.contains(&p.number) && !flight.contains(&p.number)).cloned().collect();
    let here: HashSet<u64> = others.iter().map(|p| p.number).collect();
    state.passed_over.retain(|n, _| here.contains(n));
    if others.is_empty() {
        return Ok(false);
    }
    let unfit = |state: &State, p: &Pr| state.passed_over.get(&p.number).is_some_and(|(h, until)| *h == p.head_sha && now < *until);
    let chunk: Vec<Pr> = others.iter().filter(|p| !mine.contains_key(&p.number) && !unfit(state, p)).take(LOOK).cloned().collect();
    if chunk.is_empty() {
        return Ok(false);
    }
    // What keeps a pull request out (GitHub's rules, a dependency, another member of its stack) is
    // asked of the ones that nothing here stops; a member of a stack goes first with the ones below it.
    let layout = hub.layout(queued)?;
    let held = gate::holds_of(hub, &chunk, &layout)?;
    let held = stack::add_waits(held.clone(), stack::waits(&layout, &others, &held));
    let fit: Vec<Pr> = chunk.iter().filter(|p| !held.iter().any(|(n, _)| *n == p.number)).cloned().collect();
    // One the scopes keep out of a batch for now (it waits for the scopes CI uploads) cannot go
    // first, and it is not passed over either: nothing is recorded of it, so the next step looks at
    // it again and it goes the moment its scopes are known. It waits at most `manual_wait_secs`.
    let mut asked = super::batch::Asked::new();
    asked.learn(hub, &fit.iter().collect::<Vec<_>>())?;
    let (startable, scoped_out): (Vec<Pr>, Vec<Pr>) = fit.into_iter().partition(|p| asked.startable(p));
    for p in &startable {
        if super::batch::unit_of(hub, &mut asked, &others, &layout, mine, &[], p)?.is_some() {
            return Ok(true);
        }
    }
    for p in chunk.into_iter().filter(|p| !scoped_out.iter().any(|s| s.number == p.number)) {
        state.passed_over.insert(p.number, (p.head_sha, now + PASS_OVER_SECS));
    }
    Ok(false)
}

/// A batch under test, or green and waiting, whose members a freeze or a closed window holds
/// back gives up its place when that lets something merge sooner: when only some of its members
/// are held back (the others are tested again without them), or when all are and a pull
/// request behind it could land now (it is tested again behind that one, whatever its priority:
/// a window is not a priority). Otherwise it goes on: tested ahead, it lands at once when the
/// hold lifts. Only `rules` are asked here, not a freezing issue: that holds everyone alike.
pub(super) fn give_way(state: &mut State, hub: &mut dyn Hub, mine: &Stops, b: &Build, queued: &[Pr], now: u64) -> Result<Option<Did>, String> {
    let held: Stops = b.prs.iter().filter_map(|n| mine.get(n).map(|s| (*n, s.clone()))).collect();
    if held.is_empty() || (held.len() == b.prs.len() && !can_go_first(state, hub, mine, b, queued, now)?) {
        return Ok(None);
    }
    // A test that has ended says what it says first: a red or empty one is judged as it would be
    // anyway. A green one is kept in mind, so the same content lands without a test when it comes
    // round again on the same base.
    if !hub.going(&b.tip)? {
        match hub.runs(&b.tip)? {
            Verdict::Green => state.remember(&b.tree, true, &b.tip),
            Verdict::Pending => {}
            Verdict::Red | Verdict::Interrupted | Verdict::Nothing => return Ok(None),
        }
    }
    put_aside(state, hub, std::slice::from_ref(b), &held).map(Some)
}

/// Whether landing without a test is allowed for these: not while any of them is held back, or
/// the pull requests would land through a door the hold keeps shut.
pub(super) fn none_held(stops: &Stops, merged: &[u64]) -> bool {
    merged.iter().all(|n| !stops.contains_key(n))
}
