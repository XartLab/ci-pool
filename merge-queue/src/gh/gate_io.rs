//! What stands between a comment command (or a switch's action) and its effect: the holds the queue itself
//! keeps (a pause, a freeze, a closed merge window: `core::freeze`) and the requirements and merge protections
//! it judges (`rules::`, through `Reader::holds`). A command asks the same questions the queue asks of its own
//! pushes and of its entry, of the same readers, so it can not do what the queue would not:
//!
//! * `update`, `rebase` and `squash` write into a pull request's branch and start CI there: they wait
//!   exactly as the conflict pass does (`core::pushes_held`, then `core::push_held_now`, the last look
//!   before the push) and say why;
//! * `queue` and `requeue` put the label on, and say which requirements and protections the pull request does
//!   not meet yet (it enters when it does; it is never landed here);
//! * `dequeue` and `refresh` land nothing and push nothing; `backport` and `copy` write new branches and open
//!   new pull requests, never a pull request's own branch and never the base branch, so no hold is asked.
//!
//! The facts a freeze or a window is judged on come from `gh/facts.rs` (`facts_in`), the rules from the
//! queue's own source (`holds::Source`), the same files and the same config; nothing is read twice.
use super::actions_io::{plain, Io};
use super::wire::Path;
use super::fail::Fail;
use super::facts::facts_in;
use super::Reader;
use crate::actions::PrFacts;
use crate::core::{push_held_now, pushes_held, Facts, Labelled, Pr, Rules, Stopping};
use queue_settings::Settings;
use std::collections::BTreeMap;

/// The questions of stopping, asked of the reader with the facts of the pull request in question.
struct Asked<'a> {
    r: &'a mut Reader,
    listed: Vec<Labelled>,
    /// A request that failed (not a rule that says no): the command is tried again, never answered as held.
    unread: Option<String>,
}

impl Stopping for Asked<'_> {
    fn frozen(&mut self) -> Result<Option<String>, String> {
        let got = self.r.frozen();
        if let Err(e) = &got {
            self.unread.get_or_insert_with(|| e.clone());
        }
        got
    }
    fn rules(&mut self) -> Result<Rules, String> {
        self.r.rules()
    }
    fn rules_now(&mut self) -> Result<Option<(Rules, u64)>, String> {
        self.r.rules_now()
    }
    fn facts(&mut self, prs: &[Pr]) -> Result<BTreeMap<u64, Facts>, String> {
        Ok(facts_in(&self.listed, prs))
    }
}

impl Io {
    /// The queue this repository's commands act for: its settings and state directory. Without them there
    /// is nothing to ask, and no hold is known.
    pub fn serving(&mut self, set: &Settings, state_dir: &str) {
        self.queue = Some((set.clone(), state_dir.to_string()));
    }

    /// The reader, set up as the queue of `base` is: its rules (requirements, protections), the pause and the
    /// freezes read from the same files, and the branches the queue builds on.
    fn as_queue_of(&mut self, base: &str) -> Option<()> {
        let (set, dir) = self.queue.clone()?;
        let r = &mut self.r;
        r.names.base = base.to_string();
        r.names.label = set.label.clone();
        r.names.build_branch = set.build_branch(base);
        r.names.test_branch = set.test_branch(base);
        r.rules = crate::rules::compile(&set).ok().map(std::sync::Arc::new);
        r.queue_on = set.enabled;
        r.rulebook.source = Some(crate::holds::Source::new(&set, &dir, &self.ctx.repo, base));
        Some(())
    }

    /// Why a push into this pull request's branch must wait now: a pause, a freeze that holds it back, a
    /// closed merge window, or what pauses and freezes the queue could not be read. None: nothing holds it.
    /// Asked for the base the pull request goes into, and for its head branch as a base: a head that is
    /// itself a base the queue serves is held by what holds that base.
    pub fn push_held(&mut self, pr: &PrFacts) -> Result<Option<String>, Fail> {
        for base in [pr.base_ref.as_str(), pr.head_ref.as_str()] {
            if pr.fork && base == pr.head_ref {
                continue;
            }
            if let Some(why) = self.held_as_base(pr, base)? {
                return Ok(Some(why));
            }
        }
        Ok(None)
    }

    fn held_as_base(&mut self, pr: &PrFacts, base: &str) -> Result<Option<String>, Fail> {
        if self.as_queue_of(base).is_none() {
            return Ok(None);
        }
        let mut l = self.labelled_of(pr.number)?;
        l.base = base.to_string();
        let p = Pr { number: pr.number, head_sha: pr.head_sha.clone() };
        let now = self.now();
        let mut asked = Asked { r: &mut self.r, listed: vec![l], unread: None };
        let held = pushes_held(&mut asked, std::slice::from_ref(&p), now).remove(&p.number).or_else(|| push_held_now(&mut asked, &p));
        match asked.unread {
            Some(e) => Err(Fail::other(format!("could not read whether the queue holds the pull request: {e}"))),
            None => Ok(held),
        }
    }

    /// The last question before a request that moves a pull request's branch (`update`, `rebase`,
    /// `squash`): whether this branch may be written at all (it is not the base or the default branch of
    /// the repository under any spelling, and no protection covers it, as for deleting a head), and whether
    /// the queue holds it now (`push_held`, which reads the pause, the freezes and the windows again at this
    /// moment). A hold that began while the push was prepared stops it here. Called right before each such
    /// write; the integration line's move of the base asks the same way.
    pub fn before_branch_write(&mut self, pr: &PrFacts) -> Result<(), Fail> {
        if !self.write {
            return Ok(());
        }
        if !pr.fork {
            self.head_is_writable(pr)?;
        }
        match self.push_held(pr)? {
            Some(why) => Err(Fail::declined(format!("not done: {why}"))),
            None => Ok(()),
        }
    }

    fn head_is_writable(&mut self, pr: &PrFacts) -> Result<(), Fail> {
        let repo = self.ctx.repo.clone();
        let default = self.get(&Path::repo(&repo))?["default_branch"].as_str().unwrap_or("").to_string();
        for (what, name) in [("the base branch", pr.base_ref.as_str()), ("the default branch", default.as_str())] {
            if !name.is_empty() && same_branch(name, &pr.head_ref) {
                return Err(Fail::declined(format!("not done: the pull request's own branch `{}` is {what} of this repository; the queue never writes into it", plain(&pr.head_ref))));
            }
        }
        match self.get(&Path::repo(&repo).then("/branches").branch(&pr.head_ref)?) {
            Ok(v) if v["protected"] == true => Err(Fail::declined(format!("not done: the pull request's branch `{}` is protected", plain(&pr.head_ref)))),
            Ok(_) => Ok(()),
            Err(e) if e.not_found() => Ok(()),
            Err(e) => Err(e),
        }
    }

    /// What keeps this pull request out of the queue now, in words: the requirements, the merge protections
    /// and what the base branch's own rules demand. Empty: it enters. A read that failed says so, as one reason.
    pub fn entry_unmet(&mut self, pr: &PrFacts) -> Vec<String> {
        if self.as_queue_of(&pr.base_ref).is_none() {
            return Vec::new();
        }
        match self.r.holds(&[Pr { number: pr.number, head_sha: pr.head_sha.clone() }]) {
            Ok(held) => held.into_iter().map(|(_, why)| why).collect(),
            Err(e) => vec![format!("what it has to meet could not be read: {e}")],
        }
    }
}

/// Whether two names are the same branch under any spelling: with or without `refs/heads/`, in any case,
/// with stray spaces.
fn same_branch(a: &str, b: &str) -> bool {
    let norm = |s: &str| s.trim().trim_start_matches("refs/heads/").to_lowercase();
    norm(a) == norm(b)
}

#[cfg(test)]
mod tests {
    use super::same_branch;

    #[test]
    fn a_branch_is_the_same_under_any_spelling() {
        assert!(same_branch("main", "main") && same_branch("Main", "main") && same_branch("refs/heads/main", "main") && same_branch(" main", "main"));
        assert!(!same_branch("main", "main2") && !same_branch("release", "main"));
    }
}
