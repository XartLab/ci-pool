//! What a split may conclude about the pull request it set aside, and what that rests on.
//!
//! A batch fails and is cut into parts; the last pull request is set aside and never tested alone,
//! because the last part's test is the batch without it. When every part has passed, the batch
//! failed with that pull request in it and passed without it: it is the culprit. That is so only for
//! the commits the batch failed with. A pull request that got a new commit since is new content,
//! whether it is the one set aside or a member of a part that waited for its turn.
//!
//! So the split keeps one `Inference`: the commit every pull request had in the failed batch, and
//! which of them the parts have landed with since. `stands` is the one place that says whether the
//! conclusion still holds: it does when the parts that landed are exactly the parts of the cut, each
//! with the commit it had, and the pull request set aside still has its commit. A part that failed,
//! lost a member, or was built again cannot make it hold, because it then never lands as it was cut.
//!
//! It also rests on the base: the batch failed on one, and the parts passed on that base with nothing
//! but each other landed on it. The queue's record of what it moved the base by (`State::moves`) is
//! what says so, and a base it has no record of (a landing under a step that was lost, an outside
//! push) is one the parts were not tested on the batch's footing: the split then names nobody.
use super::*;

/// What a cut of a failed batch rests its conclusion on.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Inference {
    /// The failed batch it was cut from (its tip): the parts name it as `from`.
    pub from: String,
    /// CI said the content is bad, as against a timeout, a silence or a cancelled run. Only then may
    /// anyone be blamed. Cleared when a part is built again (`State::again`): it is then not the
    /// test the conclusion rests on.
    pub blame: bool,
    /// The pull requests of the parts, each with the commit it had in the failed batch.
    pub parts: BTreeMap<u64, String>,
    /// The pull requests set aside, each with the commit it had in the failed batch.
    pub aside: BTreeMap<u64, String>,
    /// The parts that have landed, each pull request with the commit it landed with.
    pub passed: BTreeMap<u64, String>,
    /// The pull requests this split named the culprit, in the step that landed its last part.
    pub named: Vec<u64>,
    /// Batches that are not parts of this split landed since it was cut, where batches do not wait for each
    /// other: the base the parts were tested on is then not the base the batch failed on, and what the
    /// parts said is not about the same thing.
    #[serde(default)]
    pub others: u32,
    /// The base the failed batch stood on (the one under everything it was built on); empty when the
    /// split was cut by a version that did not record it, which then says nothing of the base.
    #[serde(default)]
    pub base: String,
    /// The pull requests of the batches the failed batch was built on top of: landing them is not
    /// something the parts were tested without.
    #[serde(default)]
    pub below: BTreeSet<u64>,
}

impl Inference {
    /// The inference of cutting the failed batch `b` into `parts` with `aside` set aside.
    pub fn cut(b: &Build, parts: &[Vec<u64>], aside: &[u64], blame: bool) -> Inference {
        let head = |n: &u64| (*n, b.prs.iter().position(|m| m == n).and_then(|i| b.heads.get(i)).cloned().unwrap_or_default());
        Inference { from: b.tip.clone(), blame, parts: parts.iter().flatten().map(head).collect(), aside: aside.iter().map(head).collect(), passed: BTreeMap::new(), named: Vec::new(), others: 0, base: b.base_sha.clone(), below: BTreeSet::new() }
    }

    /// The failed batch stood on `base`, on top of the batches of `below`.
    pub fn resting_on(mut self, base: String, below: BTreeSet<u64>) -> Inference {
        self.base = base;
        self.below = below;
        self
    }

    /// Whether the way from the failed batch's base to `now` is a record of the parts landing and nothing
    /// else: every step of it is a move the queue made, of pull requests of this split.
    fn explains(&self, moves: &VecDeque<super::stale::BaseMove>, now: &str) -> bool {
        if self.base.is_empty() {
            return true;
        }
        let mut at = now;
        for _ in 0..=moves.len() {
            if at == self.base {
                return true;
            }
            let Some(m) = moves.iter().rev().find(|m| m.after == at) else { return false };
            if m.prs.is_empty() || !m.prs.iter().all(|n| self.parts.contains_key(n) || self.below.contains(n)) {
                return false;
            }
            at = &m.before;
        }
        false
    }

    /// Every part has landed, whatever it landed with.
    pub fn finished(&self) -> bool {
        !self.parts.is_empty() && self.parts.keys().all(|n| self.passed.contains_key(n))
    }

    /// Whether the pull requests set aside are the culprit: the parts passed exactly as they were cut
    /// from the failed batch, and what was set aside is still what the batch failed with.
    pub fn stands(&self, ready: &[Pr]) -> bool {
        self.blame && self.others == 0 && self.passed == self.parts && self.aside.iter().all(|(n, h)| ready.iter().any(|p| p.number == *n && p.head_sha == *h))
    }
}

/// Of the pull requests a verdict was about, each with the commit it was of, those that still have it, read from GitHub
/// now: the queue's listing is from the start of the pass, and a push since is new content that the verdict says
/// nothing of, and that nothing is done to. An empty commit stands for any (what an older state wrote).
pub(super) fn still_at(hub: &mut dyn Hub, about: &[(u64, String)]) -> Result<Vec<u64>, String> {
    if about.is_empty() {
        return Ok(Vec::new());
    }
    let now = hub.fresh(&about.iter().map(|(n, _)| *n).collect::<Vec<_>>())?;
    Ok(about.iter().filter(|(n, h)| h.is_empty() || now.iter().any(|l| l.number == *n && l.head == *h)).map(|(n, _)| *n).collect())
}

impl State {
    /// The base `b` stands on, under everything it was built on top of, and the pull requests of what it was built on top of.
    pub(super) fn footing_of(&self, b: &Build) -> (String, BTreeSet<u64>) {
        let (mut at, mut below) = (b, BTreeSet::new());
        for _ in 0..=self.in_flight() {
            let Some(under) = self.builds().find(|o| o.tip == at.base_sha) else { break };
            below.extend(under.prs.iter().copied());
            at = under;
        }
        (at.base_sha.clone(), below)
    }

    /// The pull requests the splits hold back: set aside, tested again in a new batch once it is over.
    pub fn aside(&self) -> Vec<u64> {
        self.splits.iter().flat_map(|i| i.aside.keys().copied()).collect()
    }

    /// Whether a split holds this pull request back.
    pub fn is_aside(&self, pr: u64) -> bool {
        self.splits.iter().any(|i| i.aside.contains_key(&pr))
    }

    /// A pull request set aside that left the queue or got a new commit is set aside no more: it
    /// is new content, so nothing is said of it when the split ends.
    pub(super) fn release_aside(&mut self, ready: &[Pr]) {
        for i in self.splits.iter_mut() {
            i.aside.retain(|n, h| ready.iter().any(|p| p.number == *n && p.head_sha == *h));
        }
        // What a last round left untested is remembered only while a part or a batch still holds it back.
        let held: BTreeSet<u64> = self.pending.iter().flat_map(|p| p.drop_after.iter().copied()).chain(self.builds().flat_map(|b| b.drop_after.iter().copied())).collect();
        self.dropped.retain(|n, _| held.contains(n));
    }

    /// The pull requests set aside by the split of `from` are not to be blamed: its parts were not
    /// tested the way it was cut.
    pub(super) fn void_inference(&mut self, from: &str) {
        for i in self.splits.iter_mut().filter(|i| !from.is_empty() && i.from == from) {
            i.blame = false;
        }
    }

    /// Everything the splits inferred is void: the batches were built again on another base.
    pub(super) fn void_all_inferences(&mut self) {
        for i in self.splits.iter_mut() {
            i.blame = false;
        }
    }

    /// The batches in `chain` have landed: each pull request of a part is a part that passed, with
    /// the commit it was tested with. `independent`: batches do not wait for each other, so each landing of a
    /// batch that is not of a split moves the base under that split.
    pub(super) fn note_landed(&mut self, chain: &[Build], independent: bool) {
        // A part that landed was tested on the base the chain stands on: when the record does not explain how that base
        // came from the one the batch failed on, the parts passed on something else.
        let root = chain.first().map(|b| b.base_sha.as_str()).unwrap_or_default();
        for i in self.splits.iter_mut() {
            if chain.iter().any(|b| !b.from.is_empty() && b.from == i.from) && !i.explains(&self.moves, root) {
                i.others += 1;
            }
        }
        if independent {
            for b in chain {
                for i in self.splits.iter_mut().filter(|i| b.from.is_empty() || i.from != b.from) {
                    i.others += 1;
                }
            }
        }
        for b in chain.iter().filter(|b| !b.from.is_empty()) {
            for i in self.splits.iter_mut().filter(|i| i.from == b.from) {
                for (n, h) in b.prs.iter().zip(&b.heads) {
                    if i.parts.contains_key(n) {
                        i.passed.insert(*n, h.clone());
                    }
                }
            }
        }
    }

    /// The splits whose every part has landed are over: those that stand name what they set aside the
    /// culprit, and the rest of what they set aside goes back to the queue.
    pub(super) fn conclude(&mut self, hub: &mut dyn Hub, why: &str, ready: &[Pr]) -> Result<(), String> {
        if !self.splits.iter().any(|i| i.finished() && !i.aside.is_empty()) {
            return Ok(());
        }
        let culprits: Vec<(usize, Vec<u64>)> = self.splits.iter().enumerate().filter(|(_, i)| i.finished() && !i.aside.is_empty()).map(|(k, i)| (k, if i.stands(ready) { i.aside.keys().copied().collect() } else { Vec::new() })).collect();
        for (k, named) in culprits {
            // Named by what they had in the failed batch: a push since is not what the parts passed without.
            let about: Vec<(u64, String)> = named.iter().map(|n| (*n, self.splits[k].aside.get(n).cloned().unwrap_or_default())).collect();
            let named = still_at(hub, &about)?;
            for n in &named {
                hub.eject(*n, why)?;
            }
            self.splits[k].aside.clear();
            self.splits[k].named = named;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn failed() -> Build {
        Build { tip: "f".into(), prs: vec![1, 2, 3], heads: vec!["h1".into(), "h2".into(), "h3".into()], ..Build::default() }
    }
    fn pr(n: u64, h: &str) -> Pr {
        Pr { number: n, head_sha: h.into() }
    }
    fn landed(from: &str, prs: &[u64], heads: &[&str]) -> Build {
        Build { from: from.into(), prs: prs.to_vec(), heads: heads.iter().map(|h| h.to_string()).collect(), ..Build::default() }
    }

    #[test]
    fn a_split_stands_only_when_the_parts_landed_with_the_commits_the_batch_failed_with() {
        let mut st = State { splits: vec![Inference::cut(&failed(), &[vec![1], vec![2]], &[3], true)], ..State::default() };
        let ready = [pr(3, "h3")];
        st.note_landed(&[landed("f", &[1], &["h1"])], false);
        assert!(!st.splits[0].finished(), "one part is still to pass");
        st.note_landed(&[landed("f", &[2], &["h2"])], false);
        assert!(st.splits[0].finished() && st.splits[0].stands(&ready));
        assert!(!st.splits[0].stands(&[pr(3, "new")]), "the one set aside got a new commit: new content");
        assert!(!st.splits[0].stands(&[]), "the one set aside left");
    }

    #[test]
    fn a_member_of_a_part_with_a_new_commit_makes_the_parts_something_else_than_what_the_batch_failed_with() {
        let mut st = State { splits: vec![Inference::cut(&failed(), &[vec![1], vec![2]], &[3], true)], ..State::default() };
        st.note_landed(&[landed("f", &[1], &["h1"]), landed("f", &[2], &["fixed"])], false);
        assert!(st.splits[0].finished(), "every part landed");
        assert!(!st.splits[0].stands(&[pr(3, "h3")]), "but PR2 landed with another commit than the batch failed with: the batch did not fail with what passed");
    }

    fn at(base: &str, mut b: Build) -> Build {
        b.base_sha = base.into();
        b
    }

    #[test]
    fn a_split_whose_parts_were_tested_on_a_base_the_queue_cannot_account_for_names_nobody() {
        let ready = [pr(3, "h3")];
        let cut = || State { splits: vec![Inference::cut(&Build { base_sha: "b0".into(), ..failed() }, &[vec![1], vec![2]], &[3], true)], ..State::default() };
        // The parts land one after the other, each on what the other left, and the record says so: it stands.
        let mut st = cut();
        st.note_landed(&[at("b0", landed("f", &[1], &["h1"]))], false);
        st.moved("b0", "b1", &[], &[1]);
        st.note_landed(&[at("b1", landed("f", &[2], &["h2"]))], false);
        assert!(st.splits[0].finished() && st.splits[0].stands(&ready));
        // Something landed under a step that was lost, and no record of it is left: the second part was tested on a base the
        // queue cannot account for, and what it passed on is not what the batch failed on.
        let mut st = cut();
        st.note_landed(&[at("b0", landed("f", &[1], &["h1"]))], false);
        st.moved("b0", "b1", &[], &[1]);
        st.note_landed(&[at("b9", landed("f", &[2], &["h2"]))], false);
        assert!(st.splits[0].finished() && !st.splits[0].stands(&ready), "a base with no record between it and the failed batch's");
        // The record has a landing of a pull request that is not of the split between: it moved the base under the parts.
        let mut st = cut();
        st.moved("b0", "b1", &[], &[9]);
        st.note_landed(&[at("b1", landed("f", &[1], &["h1"]))], false);
        st.moved("b1", "b2", &[], &[1]);
        st.note_landed(&[at("b2", landed("f", &[2], &["h2"]))], false);
        assert!(st.splits[0].finished() && !st.splits[0].stands(&ready), "another pull request landed between");
        // A split cut by a version that did not record the base says nothing of it: as before.
        let mut st = State { splits: vec![Inference::cut(&failed(), &[vec![1], vec![2]], &[3], true)], ..State::default() };
        st.note_landed(&[at("b9", landed("f", &[1], &["h1"]))], false);
        st.note_landed(&[at("b7", landed("f", &[2], &["h2"]))], false);
        assert!(st.splits[0].stands(&ready));
    }

    #[test]
    fn a_part_that_did_not_land_or_was_built_again_names_nobody() {
        let mut st = State { splits: vec![Inference::cut(&failed(), &[vec![1], vec![2]], &[3], true)], ..State::default() };
        st.note_landed(&[landed("f", &[1], &["h1"])], false);
        assert!(!st.splits[0].finished(), "PR2 never landed: it failed, left or was cut again, and landed (if at all) as part of another split");
        let mut st = State { splits: vec![Inference::cut(&failed(), &[vec![1], vec![2]], &[3], true)], ..State::default() };
        let part = st.again(&Build { from: "f".into(), prs: vec![2], ..Build::default() });
        assert_eq!(part.prs, vec![2]);
        st.note_landed(&[landed("f", &[1, 2], &["h1", "h2"])], false);
        assert!(st.splits[0].finished() && !st.splits[0].stands(&[pr(3, "h3")]), "a part built again is not the test the conclusion rests on");
    }

    #[test]
    fn a_batch_of_another_split_landing_where_batches_do_not_wait_for_each_other_keeps_the_split_from_naming_anybody() {
        let mut st = State { splits: vec![Inference::cut(&failed(), &[vec![1], vec![2]], &[3], true)], ..State::default() };
        let ready = [pr(3, "h3")];
        // Where batches wait for each other nothing else lands between the parts: it stands.
        st.note_landed(&[landed("", &[9], &["h9"])], false);
        st.note_landed(&[landed("f", &[1], &["h1"]), landed("f", &[2], &["h2"])], false);
        assert!(st.splits[0].finished() && st.splits[0].stands(&ready));
        // Where they do not, a landing that is not a part of it moved the base the parts were tested on.
        let mut st = State { splits: vec![Inference::cut(&failed(), &[vec![1], vec![2]], &[3], true)], ..State::default() };
        st.note_landed(&[landed("f", &[1], &["h1"])], true);
        st.note_landed(&[landed("", &[9], &["h9"])], true);
        st.note_landed(&[landed("f", &[2], &["h2"])], true);
        assert!(st.splits[0].finished() && !st.splits[0].stands(&ready), "the batch failed on a base that is not the one the parts passed on");
        // The parts' own landings do not count.
        let mut st = State { splits: vec![Inference::cut(&failed(), &[vec![1], vec![2]], &[3], true)], ..State::default() };
        st.note_landed(&[landed("f", &[1], &["h1"]), landed("f", &[2], &["h2"])], true);
        assert!(st.splits[0].stands(&ready));
    }

    #[test]
    fn a_failure_that_is_not_red_blames_nobody_and_a_pull_request_set_aside_is_released_when_it_changes() {
        let mut st = State { splits: vec![Inference::cut(&failed(), &[vec![1], vec![2]], &[3], false)], ..State::default() };
        assert_eq!((st.aside(), st.is_aside(3), st.is_aside(1)), (vec![3], true, false));
        st.note_landed(&[landed("f", &[1, 2], &["h1", "h2"])], false);
        assert!(!st.splits[0].stands(&[pr(3, "h3")]), "a timeout is not a verdict on the content");
        st.release_aside(&[pr(3, "h3-new")]);
        assert!(st.aside().is_empty());
    }
}
