//! What left a batch because something could not be read from GitHub: kept with the state, so a
//! restart does not forget it, and cleaned when the pull request goes, loses its label or gets a
//! new commit.
use super::*;

/// A pull request that left a batch for an unread fact does not enter another before that fact has
/// been read once. After this long unread it is a need: said to the person and on the pull request.
pub const UNREAD_NEED_SECS: u64 = 3600;

/// A pull request that left a batch for what could not be read this many times (each time it was
/// tested again afterwards) leaves the queue the last time, with the reason.
pub const UNREAD_LEAVES_MAX: u32 = 3;

/// Count that this member left a batch for an unread fact (at its present head): true when it has
/// now done so `UNREAD_LEAVES_MAX` times.
pub(super) fn leave_once(state: &mut State, p: &Pr) -> bool {
    let e = state.unread_left.entry(p.number).or_insert_with(|| (p.head_sha.clone(), 0));
    if e.0 != p.head_sha {
        *e = (p.head_sha.clone(), 0);
    }
    e.1 += 1;
    e.1 >= UNREAD_LEAVES_MAX
}

/// One pull request waiting for a read to work: at which head, the tested commit whose checks could
/// not be read (if it was that), since when.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnreadPending {
    pub head: String,
    pub tip: Option<String>,
    pub since: u64,
}

/// Clean the entries against the labelled pull requests as they are now: one that is closed, has
/// lost its label or has a new head starts over (is dropped). One unread for an hour whose
/// tested commit's checks cannot be read loses that commit's proof, so its members are tested again
/// instead of waiting for a proof that cannot be judged.
pub fn prune_unread(map: &mut BTreeMap<u64, UnreadPending>, proofs: &mut VecDeque<(String, String)>, ready: &[Pr], now: u64) {
    map.retain(|n, u| ready.iter().any(|p| p.number == *n && (p.head_sha == u.head || p.head_sha.is_empty())));
    for u in map.values().filter(|u| now.saturating_sub(u.since) >= UNREAD_NEED_SECS) {
        if let Some(t) = &u.tip {
            proofs.retain(|(_, c)| c != t);
        }
    }
}

/// The ones unread for an hour or more: (pull request, since).
pub fn needs(map: &BTreeMap<u64, UnreadPending>, now: u64) -> Vec<(u64, u64)> {
    map.iter().filter(|(_, u)| now.saturating_sub(u.since) >= UNREAD_NEED_SECS).map(|(n, u)| (*n, u.since)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pr(n: u64, h: &str) -> Pr {
        Pr { number: n, head_sha: h.into() }
    }
    fn u(h: &str, tip: Option<&str>, since: u64) -> UnreadPending {
        UnreadPending { head: h.into(), tip: tip.map(str::to_string), since }
    }

    #[test]
    fn an_entry_goes_when_the_pull_request_closes_loses_the_label_or_gets_a_new_head() {
        let mut m: BTreeMap<u64, UnreadPending> = [(1, u("a", None, 0)), (2, u("b", None, 0)), (3, u("c", None, 0))].into();
        let mut proofs = VecDeque::new();
        // #1 closed or unlabelled (not in the list), #2 has a new head, #3 is as it was.
        prune_unread(&mut m, &mut proofs, &[pr(2, "b2"), pr(3, "c")], 10);
        assert_eq!(m.keys().copied().collect::<Vec<_>>(), vec![3]);
    }

    #[test]
    fn an_hour_unread_is_a_need_and_drops_the_proof_whose_checks_cannot_be_read() {
        let mut m: BTreeMap<u64, UnreadPending> = [(1, u("a", Some("tip"), 0)), (2, u("b", None, 0))].into();
        let mut proofs: VecDeque<(String, String)> = [("tree".to_string(), "tip".to_string()), ("t2".to_string(), "other".to_string())].into();
        let ready = [pr(1, "a"), pr(2, "b")];
        prune_unread(&mut m, &mut proofs, &ready, UNREAD_NEED_SECS - 1);
        assert_eq!(proofs.len(), 2, "not yet an hour");
        assert!(needs(&m, UNREAD_NEED_SECS - 1).is_empty());
        prune_unread(&mut m, &mut proofs, &ready, UNREAD_NEED_SECS);
        assert_eq!(proofs.iter().map(|(t, _)| t.as_str()).collect::<Vec<_>>(), vec!["t2"], "the proof of the unreadable tested commit is gone");
        assert_eq!(needs(&m, UNREAD_NEED_SECS), vec![(1, 0), (2, 0)]);
    }
}
