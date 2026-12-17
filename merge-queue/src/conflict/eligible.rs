//! Whether a merge commit that settles a conflict may be pushed into a pull request, and when the
//! settling is tried again. Pure: facts about the pull request in, a decision out. The decision has
//! no input about reviews or checks, so the push does not wait for either.
use queue_settings::UpdateMethod;
use serde::{Deserialize, Serialize};

/// What GitHub says about a pull request's merge.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mergeable {
    Conflicting,
    Mergeable,
    /// GitHub has not worked it out yet; asked again on the next pass.
    Unknown,
}

/// How the base branch lets pull requests be merged (the repository's own settings).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Methods {
    pub merge: bool,
    pub squash: bool,
    pub rebase: bool,
}

#[derive(Clone, Debug)]
pub struct Facts {
    pub draft: bool,
    /// It carries `conflict_skip_label`.
    pub opted_out: bool,
    pub author: String,
    /// From another repository: the queue never writes to a fork, whatever its owner allows.
    pub fork: bool,
    /// Its head branch is the base branch or the repository's default branch (the names compared
    /// the way people write them: `Main`, `refs/heads/main`), where a push would land the pull
    /// request's content on the branch everything else is built from.
    pub head_is_base_or_default: bool,
    /// Its head branch is one the queue itself builds on (the build or test branch of any queue of
    /// the repository, or a probe): a push would be a write to the queue's own work.
    pub own_branch: bool,
    pub methods: Methods,
    pub mergeable: Mergeable,
}

/// Why nothing is pushed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NoPush {
    /// `conflict_push` is off.
    Off,
    Draft,
    OptedOut,
    /// Dependabot and Renovate stop updating a pull request once someone else pushes to it.
    Bot(String),
    /// The conflict of a fork's pull request is settled in the batch's own branch only.
    Fork,
    BaseOrDefaultBranch,
    /// Its head branch is one of the queue's own build or test branches.
    QueueBranch,
    /// The repository merges by rebase (the setting, or the only method the base allows): a merge
    /// commit would not survive.
    Rebase,
    NotConflicting,
}

impl NoPush {
    pub fn why(&self) -> String {
        match self {
            NoPush::Off => "`conflict_push` is off".into(),
            NoPush::Draft => "it is a draft".into(),
            NoPush::OptedOut => "it carries the label that opts it out".into(),
            NoPush::Bot(a) => format!("it was opened by {}, which stops updating a pull request once someone else pushes to it", super::code(a)),
            NoPush::Fork => "it comes from a fork: the queue never writes to a fork's branch, so its conflict is settled only in the batch the queue builds".into(),
            NoPush::BaseOrDefaultBranch => "its head branch is the base branch or the default branch".into(),
            NoPush::QueueBranch => "its head branch is one of the queue's own build or test branches".into(),
            NoPush::Rebase => "the repository merges by rebase: a merge commit would not survive it, so the author rebases".into(),
            NoPush::NotConflicting => "GitHub does not report a conflict".into(),
        }
    }
}

fn is_bot(author: &str) -> bool {
    let a = author.to_lowercase();
    a.contains("dependabot") || a.contains("renovate")
}

/// Whether to settle this pull request's conflict now and push the result. The first reason it
/// cannot is given. What is not here needs a question to GitHub (whether the head branch is
/// guarded by protection or a ruleset) or a memory of what was pushed before; `Run` asks those.
pub fn can_push(f: &Facts, push: bool, update: UpdateMethod) -> Result<(), NoPush> {
    if !push {
        return Err(NoPush::Off);
    }
    if f.draft {
        return Err(NoPush::Draft);
    }
    if f.opted_out {
        return Err(NoPush::OptedOut);
    }
    if is_bot(&f.author) {
        return Err(NoPush::Bot(f.author.clone()));
    }
    if f.fork {
        return Err(NoPush::Fork);
    }
    if f.head_is_base_or_default {
        return Err(NoPush::BaseOrDefaultBranch);
    }
    if f.own_branch {
        return Err(NoPush::QueueBranch);
    }
    if update == UpdateMethod::Rebase || (f.methods.rebase && !f.methods.merge && !f.methods.squash) {
        return Err(NoPush::Rebase);
    }
    if f.mergeable != Mergeable::Conflicting {
        return Err(NoPush::NotConflicting);
    }
    Ok(())
}

/// What was tried last for one pull request.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
pub struct Tried {
    pub head: String,
    /// The base branch commit it was merged with.
    pub onto: String,
}

/// All or nothing, and again on the next commit: a pull request that was tried and left stays
/// as it is until its own head or the base branch moves.
pub fn due(tried: Option<&Tried>, head: &str, onto: &str) -> bool {
    tried.is_none_or(|t| t.head != head || t.onto != onto)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pr() -> Facts {
        Facts { draft: false, opted_out: false, author: "alice".into(), fork: false, head_is_base_or_default: false, own_branch: false, methods: Methods { merge: true, squash: true, rebase: true }, mergeable: Mergeable::Conflicting }
    }

    fn no(f: impl FnOnce(&mut Facts)) -> NoPush {
        let mut p = pr();
        f(&mut p);
        can_push(&p, true, UpdateMethod::Merge).unwrap_err()
    }

    #[test]
    fn a_conflicting_pull_request_nobody_stands_in_front_of_is_pushed_into_at_once() {
        // Nothing about reviews or checks is asked: the facts have no field for either.
        assert_eq!(can_push(&pr(), true, UpdateMethod::Merge), Ok(()));
    }

    #[test]
    fn a_fork_is_never_pushed_into_whatever_its_owner_allows() {
        let mut fork = pr();
        fork.fork = true;
        assert_eq!(can_push(&fork, true, UpdateMethod::Merge), Err(NoPush::Fork));
        assert!(NoPush::Fork.why().contains("settled only in the batch"));
    }

    #[test]
    fn each_case_the_push_is_refused_for_names_itself() {
        assert_eq!(can_push(&pr(), false, UpdateMethod::Merge), Err(NoPush::Off));
        assert_eq!(no(|p| p.draft = true), NoPush::Draft);
        assert_eq!(no(|p| p.opted_out = true), NoPush::OptedOut);
        assert_eq!(no(|p| p.author = "dependabot[bot]".into()), NoPush::Bot("dependabot[bot]".into()));
        assert_eq!(no(|p| p.author = "app/renovate".into()), NoPush::Bot("app/renovate".into()));
        assert_eq!(no(|p| p.head_is_base_or_default = true), NoPush::BaseOrDefaultBranch);
        assert_eq!(no(|p| p.own_branch = true), NoPush::QueueBranch);
        assert!(NoPush::QueueBranch.why().contains("own build or test"));
        assert_eq!(no(|p| p.mergeable = Mergeable::Unknown), NoPush::NotConflicting);
        assert_eq!(no(|p| p.mergeable = Mergeable::Mergeable), NoPush::NotConflicting);
    }

    #[test]
    fn a_repository_that_rebases_gets_no_push_by_setting_or_because_the_base_allows_nothing_else() {
        assert_eq!(can_push(&pr(), true, UpdateMethod::Rebase), Err(NoPush::Rebase));
        assert_eq!(no(|p| p.methods = Methods { merge: false, squash: false, rebase: true }), NoPush::Rebase);
        let mut squash_too = pr();
        squash_too.methods = Methods { merge: false, squash: true, rebase: true };
        assert_eq!(can_push(&squash_too, true, UpdateMethod::Merge), Ok(()));
    }

    #[test]
    fn a_left_pull_request_is_tried_again_only_when_its_head_or_the_base_moved() {
        let t = Tried { head: "h1".into(), onto: "b1".into() };
        assert!(due(None, "h1", "b1"));
        assert!(!due(Some(&t), "h1", "b1"));
        assert!(due(Some(&t), "h2", "b1"));
        assert!(due(Some(&t), "h1", "b2"));
    }
}
