//! The hub of a dry run: it reads what the writing one reads and says what it would have done.
use super::*;

impl Hub for ReadOnly {
    fn writes(&self) -> bool {
        false
    }
    fn stopped(&self) -> Option<String> {
        self.0.waiting_words()
    }
    fn sync_unread(&mut self, state: &mut crate::core::State, ready: Option<&[Pr]>, now: u64) {
        self.0.sync_unread(state, ready, now)
    }
    fn stepping(&mut self, now: u64) {
        self.0.step_now = Some(now);
    }
    fn clocks_forward(&mut self, by: u64) {
        for u in self.0.unread_pending.values_mut() {
            u.since = u.since.saturating_add(by);
        }
    }
    fn protections_on(&self) -> bool {
        self.0.rules.as_ref().is_some_and(|r| r.reports())
    }
    fn merge_holds(&mut self, prs: &[Pr], tested: Option<&str>) -> Result<Vec<Hold>, String> {
        self.0.merge_holds(prs, tested)
    }
    fn skip_test_hold(&mut self, p: &Pr) -> Result<Option<String>, String> {
        self.0.skip_test_hold_of(p)
    }
    fn protections(&mut self, state: &mut State, ready: &[Pr]) -> Vec<String> {
        self.0.protections_lines(state, ready)
    }
    fn cause(&mut self) -> Option<crate::core::failing::Cause> {
        self.0.shared.cause(&self.0.names.repo, &self.0.names.label)
    }
    fn in_flight(&mut self, numbers: &[u64]) {
        self.0.shared.in_flight(&self.0.names.repo, &self.0.names.label, &self.0.names.base, numbers);
    }
    fn repo_lost(&mut self) -> bool {
        self.0.shared.lost(&self.0.names.repo, &self.0.names.label)
    }
    fn ready(&mut self) -> Result<Vec<Pr>, String> {
        self.0.ready()
    }
    fn labelled_all(&mut self) -> Result<Arc<Vec<Labelled>>, String> {
        self.0.labelled_all()
    }
    fn labelled_base(&mut self) -> Result<Vec<Labelled>, String> {
        self.0.labelled_base()
    }
    fn base_branch(&self) -> String {
        self.0.names.base.clone()
    }
    fn queue_label(&self) -> String {
        self.0.names.label.clone()
    }
    fn label_gone(&mut self) -> bool {
        self.0.shared.gone(&self.0.names.repo, &self.0.names.label)
    }
    fn fresh(&mut self, numbers: &[u64]) -> Result<Vec<Labelled>, String> {
        self.0.fresh(numbers)
    }
    fn checks(&mut self, sha: &str) -> Result<Verdict, String> {
        self.0.checks(sha)
    }
    fn runs(&mut self, sha: &str) -> Result<Verdict, String> {
        self.0.runs(sha)
    }
    fn going(&mut self, sha: &str) -> Result<bool, String> {
        self.0.going(sha)
    }
    fn base_sha(&mut self) -> Result<String, String> {
        let b = self.0.names.base.clone();
        self.0.branch_sha(&b)
    }
    fn tree(&mut self, sha: &str) -> Result<String, String> {
        self.0.tree(sha)
    }
    fn build(&mut self, base_sha: &str, prs: &[Pr]) -> Result<(String, Vec<u64>), String> {
        let n: Vec<u64> = prs.iter().map(|p| p.number).collect();
        Err(format!("dry run: would build {n:?} on {} at {}", self.0.names.base, &base_sha[..base_sha.len().min(8)]))
    }
    fn start_test(&mut self, _sha: &str, slot: usize) -> Result<(), String> {
        Err(format!("dry run: would push the test branch (slot {slot})"))
    }
    fn failures(&mut self, sha: &str) -> Result<Vec<String>, String> {
        self.0.failures(sha)
    }
    fn merge_commit(&mut self, base_sha: &str, tip: &str, _members: &[u64]) -> Result<Option<String>, String> {
        Err(format!("dry run: would merge {} into {} at {}", &tip[..tip.len().min(8)], self.0.names.base, &base_sha[..base_sha.len().min(8)]))
    }
    fn is_ancestor(&mut self, ancestor: &str, descendant: &str) -> Result<bool, String> {
        self.0.is_ancestor_of(ancestor, descendant)
    }
    fn land_ref(&mut self) -> Result<Option<crate::core::LandRef>, String> {
        self.0.land_ref_of()
    }
    fn fast_forward(&mut self, sha: &str, _: crate::core::MoveToken) -> Result<bool, String> {
        Err(format!("dry run: would fast-forward {} to {}", self.0.names.base, &sha[..sha.len().min(8)]))
    }
    fn eject(&mut self, pr: u64, why: &str) -> Result<(), String> {
        Err(format!("dry run: would take #{pr} out of the queue ({why})"))
    }
    fn holds(&mut self, prs: &[Pr]) -> Result<Vec<(u64, String)>, String> {
        self.0.holds(prs)
    }
    fn depends(&mut self, prs: &[Pr]) -> Result<BTreeMap<u64, Vec<(Dep, Found)>>, String> {
        self.0.depends(prs)
    }
    fn layout(&mut self, prs: &[Pr]) -> Result<Layout, String> {
        self.0.layout(prs)
    }
    fn retarget(&mut self, pr: u64, mv: &Move) -> Result<Retarget, String> {
        Err(format!("dry run: would point #{pr} at {}", mv.to))
    }
    fn needs(&self) -> Vec<crate::core::stack::Need> {
        self.0.stack.walk_needs()
    }
    fn carries_label(&mut self, pr: u64) -> Result<bool, String> {
        self.0.carries_label(pr)
    }
    freeze::stops_of_reader!();
    fn note(&mut self) -> Option<String> {
        self.0.note.take()
    }
    fn retry(&mut self, sha: &str) -> Result<bool, String> {
        Err(format!("dry run: would run the runs of {} that did not pass again", &sha[..sha.len().min(8)]))
    }
    fn call_off(&mut self, sha: &str) -> Result<(), String> {
        Err(format!("dry run: would cancel the runs of {}: the batch is not wanted any more (a pull request in it left, got a new commit or needs a review; the queue is paused; a freeze or a closed merge window holds it back)", &sha[..sha.len().min(8)]))
    }
}
