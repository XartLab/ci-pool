//! What happens to the model's world between steps (`event`): pushes, closes, restarts, failures.

use super::*;

/// When a test that was held back is asked for again: the next test of a base known red or unsure, or the end of
/// the wait of a pull request whose test said nothing (or was red on a base that moved again and again). The
/// settled model lets time go on to it, as many times as there are tests to be given.
pub(super) fn asked_again_at(state: &State) -> Option<u64> {
    let base = state.doubt.red.as_ref().map(|r| r.next).or(state.doubt.unsure.as_ref().map(|u| u.next));
    let stuck = state.stuck.iter().map(|s| s.until).filter(|u| *u != u64::MAX).min();
    base.into_iter().chain(stuck).min()
}

/// What happens to the world at step `t`: one kind of event (`k`) to pull request `who`.
pub(super) fn event(m: &mut M, r: &mut Rng, state: &mut State, saved: &mut State, trace: &mut Vec<String>, t: u64, k: u64, who: u64) {
    match k {
        0 | 1 => {
            // new commit
            let landed = m.landed_s(who);
            let p = m.prs.get_mut(&who).unwrap();
            if !p.closed && !landed {
                p.ver += 1;
                let v = p.ver;
                p.own_at = t + r.below(3);
                p.utd = None;
                let bad = r.pct(30);
                m.hist.insert(item(who, v), (bad, r.below(3) as u8));
                if r.pct(50) {
                    m.pairs.retain(|(a, b), _| *a != who && *b != who);
                }
                trace.push(format!("t{t}: EV push to PR{who} v{v} bad={bad}"));
            }
        }
        2 => {
            let p = m.prs.get_mut(&who).unwrap();
            p.labeled = false;
            trace.push(format!("t{t}: EV unlabel PR{who}"));
        }
        3 => {
            let landed = m.landed_s(who);
            let p = m.prs.get_mut(&who).unwrap();
            if !p.closed && !landed {
                p.labeled = true;
                trace.push(format!("t{t}: EV relabel PR{who}"));
            }
        }
        4 => {
            let p = m.prs.get_mut(&who).unwrap();
            p.closed = true;
            trace.push(format!("t{t}: EV close PR{who}"));
        }
        5 if env("MQ_NOOUT") => {}
        5 => {
            let content = { let mut c = m.base_content(); c.push(900_000_000 + t); c };
            m.nc += 1;
            let sha = format!("o{}", m.nc);
            let parent = m.base.clone();
            m.commits.insert(sha.clone(), (content, Some(parent)));
            m.base = sha;
            trace.push(format!("t{t}: EV outside push moved base"));
        }
        6 => {
            if !env("MQ_NOFAIL") {
                m.fail_in = Some((r.below(4) as u32, r.pct(50)));
                trace.push(format!("t{t}: EV arm write failure {:?}", m.fail_in));
            }
        }
        7 => {
            if !env("MQ_NOCRASH") {
                let s = serde_json::to_string(saved).unwrap();
                // A state wiped while a merge is on the base and not yet recorded: the merge commit's message and its
                // ref are what is left, and the queue that starts from nothing finds the landing there (`recover`).
                if let (true, Some(p)) = (env("MQ_WIPE"), state.prepared.as_ref()) {
                    if m.ancestor(&p.merge, &m.base.clone()) {
                        COV.with(|c| *c.borrow_mut().entry("WIPED_WHILE_MERGE_UNRECORDED".into()).or_insert(0u64) += 1);
                    }
                }
                *state = if env("MQ_WIPE") { State::lost() } else { serde_json::from_str(&s).unwrap() };
                // What a crash after this brings back is the state that was just loaded: a wipe takes the saved one too.
                *saved = state.clone();
                trace.push(format!("t{t}: EV restart (reload saved state)"));
            }
        }
        _ => {}
    }
}
