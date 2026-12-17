//! What an attempt to settle a conflict is shown as on the pull request: one check run (eight
//! conclusions), and comments for the cases where its author has something to do. Pure: an
//! `Attempt` in, words out.
use super::tree::FileResult;
use super::{code, text, Lands, LeftCode};

/// The comment kept up to date, edited in place; found again by this marker.
pub const KEPT_MARK: &str = "<!-- ci-pool:conflicts -->";
/// The comment written after a push: a new one each time.
pub const PUSHED_MARK: &str = "<!-- ci-pool:conflicts-pushed -->";
/// Name of the check run (and of the commit status when only a personal token is there).
pub const CHECK_NAME: &str = "ci-pool conflict resolution";

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// Merging the base branch into the pull request now.
    Resolving,
    /// Every conflicting file is settled; `commit` is the merge commit made.
    Resolved { commit: String },
    /// Some files are left to their author.
    Left,
    /// Merging or pushing failed; `needs_person`: trying again will not help.
    Failed { reason: String, needs_person: bool },
    /// GitHub reports a conflict and the merge by the rules finds none to settle.
    NothingToSettle,
    /// The pull request no longer conflicts.
    NoLongerConflicts,
    /// The pull request or its base got a new commit before the result could be pushed.
    MovedOn,
    /// The queue's own rules hold the pull request back (paused, frozen, or its merge window closed)
    /// at the last look before the branch is updated: nothing was pushed, and the merge commit that
    /// was made stays on no branch. Not an attempt that ended: the pull request is looked at again
    /// once the hold lifts.
    Held { why: String },
    /// The queue has pushed into this branch as often as it allows for now (`conflict_push_per_pr_per_hour`, `_per_day`).
    Limited { why: String },
    /// The merge commit pushed last has not been tested yet: not pushed to again before it is.
    Waits { commit: String },
    /// GitHub started no workflow run for the merge commit pushed last: the queue takes a push to
    /// this branch to start none, and stops waiting for one.
    NoCi { commit: String },
    /// The checks of the merge commit pushed last were still running after as long as a run of the
    /// queue's own may take (`timeout_secs`, `secs`): the queue stops waiting for them.
    TooSlow { commit: String, secs: u64 },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Attempt {
    pub pr: u64,
    /// The pull request's head commit the attempt was made for.
    pub head: String,
    /// The base branch commit that was merged.
    pub onto: String,
    /// The base branch's name.
    pub base: String,
    pub lands: Lands,
    pub outcome: Outcome,
    pub files: Vec<FileResult>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Text {
    pub title: String,
    pub summary: String,
    /// None: still in progress.
    pub conclusion: Option<&'static str>,
    /// The attempt went wrong (it is neither a conflict left nor nothing to do): whatever shows it
    /// where there is no such conclusion, as a commit status, shows it as an error.
    pub failed: bool,
}

fn short(sha: &str) -> String {
    sha.chars().take(7).collect()
}

/// What a rule that keeps one whole side cost: the other side's changes to the file are gone.
fn dropped(f: &FileResult, base: &str) -> String {
    match f.strategy.as_str() {
        "theirs" => format!("; the changes {} made to it were dropped", code(base)),
        "ours" => "; the changes this pull request made to it were dropped".into(),
        _ => String::new(),
    }
}

/// The files of an attempt, one line each: what became of it, by which rule, and what was dropped.
fn lines(files: &[FileResult], only_left: Option<bool>, base: &str) -> String {
    files
        .iter()
        .filter(|f| only_left.is_none_or(|l| f.left.is_some() == l))
        .map(|f| match &f.left {
            Some(l) => format!("- {}: left: {}", code(&f.path), l.why),
            None => format!("- {}: merged by the `{}` strategy ({}){}", code(&f.path), f.strategy, f.by, dropped(f, base)),
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn count(n: usize, word: &str) -> String {
    format!("{n} {word}{}", if n == 1 { "" } else { "s" })
}

pub fn check_text(a: &Attempt) -> Text {
    let base = code(&a.base);
    let n_left = a.files.iter().filter(|f| f.left.is_some()).count();
    let at = format!("{base} at `{}`", short(&a.onto));
    let (title, summary, conclusion): (String, String, Option<&'static str>) = match (&a.outcome, a.lands) {
        (Outcome::Resolving, _) => (format!("Resolving the conflicts with {base}"), format!("Merging {at} into this pull request by the rules of `conflict_resolvers`."), None),
        (Outcome::Resolved { commit }, Lands::Push) => (format!("Conflicts with {base} resolved"), format!("Merged {at} into this branch and pushed the merge commit `{}`.\n\n{}", short(commit), lines(&a.files, None, &a.base)), Some("success")),
        (Outcome::Resolved { .. }, Lands::Batch) => (
            format!("Conflicts with {base}: the queue resolves them when merging"),
            format!("Every conflicting file is settled by a rule. The batch the queue builds carries the resolution to {base}; nothing is pushed into this branch.\n\n{}", lines(&a.files, None, &a.base)),
            Some("success"),
        ),
        (Outcome::Left, lands) => {
            let tail = match lands {
                Lands::Push => "Nothing was pushed: all or nothing. The queue tries again on the next commit to this pull request, or when the base branch changes.",
                Lands::Batch => "The queue took this pull request out because of them.",
            };
            (format!("{} still {} with {base}", count(n_left, "file"), if n_left == 1 { "conflicts" } else { "conflict" }), format!("{}\n\n{tail}\n\nThis run names the base branch commit it merged ({at}) until the next attempt.", lines(&a.files, None, &a.base)), Some("action_required"))
        }
        (Outcome::Failed { reason, needs_person }, _) => (format!("Could not resolve the conflicts with {base}: {}", text(reason)), format!("Nothing was pushed. {}", text(reason)), Some(if *needs_person { "action_required" } else { "neutral" })),
        (Outcome::NothingToSettle, _) => (
            format!("No conflict in the queue's merge of {base}"),
            format!("GitHub reports a conflict, but merging {at} into this branch by the rules finds none to settle. Merge {base} into the branch and push it."),
            Some("neutral"),
        ),
        (Outcome::NoLongerConflicts, _) => (format!("No conflict with {base} left to resolve"), "This pull request no longer conflicts.".into(), Some("neutral")),
        (Outcome::MovedOn, _) => (
            format!("Conflicts with {base} no longer resolved for this commit"),
            "The pull request or its base branch got a new commit before the result could be pushed, or the pull request was closed or stopped taking a push. The next commit is tried again.".into(),
            Some("neutral"),
        ),
        (Outcome::Limited { why }, _) => (
            "Waiting: the queue has pushed into this branch as often as it allows".to_string(),
            format!("{} Nothing is pushed until then; if the pull request still conflicts with {base} after that, the queue merges {base} into the branch.", text(why)),
            Some("neutral"),
        ),
        (Outcome::Held { why }, _) => (
            "Waiting: the merge queue holds this pull request back".to_string(),
            format!("{} Nothing was pushed; the merge commit that was made is on no branch. The queue merges {base} into the branch when that ends.", text(why)),
            Some("neutral"),
        ),
        (Outcome::Waits { commit }, _) => (
            "Waiting for the checks of the last merge into this branch".to_string(),
            format!("The queue pushed `{}` into this branch and its checks have not ended. It merges {base} into the branch again once they have, so that each of its pushes is tested before the next.", short(commit)),
            Some("neutral"),
        ),
        (Outcome::NoCi { commit }, _) => (
            "No checks ran on the last merge into this branch".to_string(),
            format!("The queue pushed `{}` into this branch and GitHub started no workflow run for it. The queue takes a push to this branch to have no checks and does not wait for any: it merges {base} into the branch again when it conflicts again, once the pull request or {base} has a new commit.", short(commit)),
            Some("neutral"),
        ),
        (Outcome::TooSlow { commit, secs }, _) => (
            "The checks of the last merge into this branch are still running".to_string(),
            format!("The queue pushed `{}` into this branch and its checks have not ended after {} minutes, as long as a run of the queue's own may take (`timeout_secs`). It stops waiting for them and merges {base} into the branch again when it conflicts again, once the pull request or {base} has a new commit.", short(commit), secs / 60),
            Some("neutral"),
        ),
    };
    Text { title, summary, conclusion, failed: matches!(a.outcome, Outcome::Failed { .. }) }
}

/// What to do with the pull request's comments after an attempt.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Say {
    /// A new comment (after a push, which the author has to act on).
    New(String),
    /// The kept comment, written or edited.
    Kept(String),
    /// The kept comment, edited down to one line.
    Collapse(String),
}

fn only_uncovered(files: &[FileResult]) -> bool {
    let left: Vec<&FileResult> = files.iter().filter(|f| f.left.is_some()).collect();
    !left.is_empty() && left.iter().all(|f| f.left.as_ref().is_some_and(|l| l.code == LeftCode::NoRule))
}

/// The comments an attempt asks for. `had_kept`: the kept comment is already on the pull request.
/// `label` is the label that queues a pull request again.
pub fn comments(a: &Attempt, had_kept: bool, label: &str) -> Vec<Say> {
    let base = code(&a.base);
    let one_line = || Say::Collapse(format!("{KEPT_MARK}\nNo longer conflicts with {base}."));
    match (&a.outcome, a.lands) {
        (Outcome::Resolved { commit }, Lands::Push) => {
            let mut out = Vec::new();
            if had_kept {
                out.push(one_line());
            }
            out.push(Say::New(after_push(a, commit)));
            out
        }
        // The author is told what the rules did to which files and what they dropped, wherever the
        // resolution lands: a batch carries it to the base branch with no commit in this branch to show it.
        (Outcome::Resolved { .. }, Lands::Batch) => vec![Say::Kept(format!("**Merge queue: conflicts with {base} settled by rule**\n\nThe batch the queue built carries the resolution to {base}; nothing was pushed into this branch. It settled:\n{}\n\n{KEPT_MARK}", lines(&a.files, None, &a.base)))],
        (Outcome::NoLongerConflicts, _) if had_kept => vec![one_line()],
        // GitHub already says the pull request conflicts, and no rule has anything to add.
        (Outcome::Left, _) if only_uncovered(&a.files) => Vec::new(),
        (Outcome::Left, lands) => {
            let (done, left) = (lines(&a.files, Some(false), &a.base), lines(&a.files, Some(true), &a.base));
            let mut t = format!("**Merge queue: conflicts with {base} need you**\n\nThese files conflict with {base} and no rule settles them:\n{left}\n");
            match lands {
                Lands::Push => t.push_str(&format!("\nNothing was pushed: it is all or nothing. The queue tries again on the next commit to this pull request, or when {base} changes.\n")),
                Lands::Batch => t.push_str(&format!("\nThe queue took this pull request out because of them. Settle them (or add a rule to `conflict_resolvers`), then add the `{label}` label again.\n")),
            }
            if !done.is_empty() {
                t.push_str(&format!("\nSettled by a rule, and left out of the push with the rest:\n{done}\n"));
            }
            vec![Say::Kept(format!("{t}\n{KEPT_MARK}"))]
        }
        (Outcome::Failed { reason, needs_person }, _) => {
            let again = if *needs_person { format!("The queue tries again on the next commit to this pull request, or when {base} changes.") } else { format!("The queue tries again by itself, a few times with a longer wait each time, and on the next commit to this pull request or when {base} changes.") };
            vec![Say::Kept(format!("**Merge queue: could not settle the conflicts with {base}**\n\n{}\n\nNothing was pushed. {again}\n\n{KEPT_MARK}", text(reason)))]
        }
        (Outcome::Waits { commit }, _) => vec![Say::Kept(format!("**Merge queue: waiting for the checks of its last merge**\n\nThe queue pushed `{}` into this branch, and the checks of that commit have not ended. It merges {base} into the branch again once they have, so that each of its pushes is tested before the next.\n\n{KEPT_MARK}", short(commit)))],
        (Outcome::NoCi { .. } | Outcome::TooSlow { .. }, _) => vec![Say::Kept(format!("**Merge queue: {}**\n\n{}\n\n{KEPT_MARK}", check_text(a).title, check_text(a).summary))],
        _ => Vec::new(),
    }
}

/// The check that finishes one left in progress by a queue that stopped.
pub fn interrupted() -> Text {
    Text { title: "The queue stopped before it finished".into(), summary: "The queue was restarted while it merged the base branch into this pull request. It looks at the pull request again; what it finds is shown in a new check.".into(), conclusion: Some("neutral"), failed: false }
}

fn after_push(a: &Attempt, commit: &str) -> String {
    let base = code(&a.base);
    format!(
        "**Merge queue: conflicts with {base} resolved**\n\nThe queue merged {base} into this branch and pushed `{}`, settling:\n{}\n\nBefore you push again, run `git pull --no-rebase` so the merge commit is kept.\n\n- CI runs again on the new commit.\n- Where branch protection dismisses stale approvals, the approvals this pull request had are dismissed; where it needs the most recent push approved, that push is the queue's, so it needs a fresh approval.\n\n{PUSHED_MARK}",
        short(commit),
        lines(&a.files, None, &a.base)
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::conflict::Left;

    fn file(path: &str, strategy: &str, left: Option<(LeftCode, &str)>) -> FileResult {
        FileResult { path: path.into(), strategy: strategy.into(), by: if strategy.is_empty() { "no rule".into() } else { "auto".into() }, left: left.map(|(code, why)| Left { code, why: why.into() }) }
    }

    fn attempt(outcome: Outcome, lands: Lands, files: Vec<FileResult>) -> Attempt {
        Attempt { pr: 7, head: "head1234".into(), onto: "abcdef0123".into(), base: "main".into(), lands, outcome, files }
    }

    fn titles(o: Outcome, lands: Lands, files: Vec<FileResult>) -> (String, Option<&'static str>) {
        let t = check_text(&attempt(o, lands, files));
        (t.title, t.conclusion)
    }

    #[test]
    fn the_check_run_has_one_title_and_conclusion_for_each_thing_that_can_happen() {
        let ok = vec![file("Cargo.lock", "lockfile", None)];
        let bad = vec![file("a.rs", "", Some((LeftCode::NoRule, "no rule covers it"))), file("b.rs", "", Some((LeftCode::NoRule, "no rule covers it"))), file("c.md", "union", None)];
        assert_eq!(titles(Outcome::Resolving, Lands::Push, ok.clone()), ("Resolving the conflicts with `main`".into(), None));
        assert_eq!(titles(Outcome::Resolved { commit: "c0ffee1234".into() }, Lands::Push, ok.clone()), ("Conflicts with `main` resolved".into(), Some("success")));
        assert_eq!(titles(Outcome::Resolved { commit: "c0ffee1234".into() }, Lands::Batch, ok), ("Conflicts with `main`: the queue resolves them when merging".into(), Some("success")));
        assert_eq!(titles(Outcome::Left, Lands::Push, bad), ("2 files still conflict with `main`".into(), Some("action_required")));
        assert_eq!(titles(Outcome::Left, Lands::Push, vec![file("a", "", Some((LeftCode::Manual, "x")))]).0, "1 file still conflicts with `main`");
        assert_eq!(titles(Outcome::Failed { reason: "GitHub refused the push".into(), needs_person: false }, Lands::Push, vec![]), ("Could not resolve the conflicts with `main`: GitHub refused the push".into(), Some("neutral")));
        assert_eq!(titles(Outcome::Failed { reason: "x".into(), needs_person: true }, Lands::Push, vec![]).1, Some("action_required"));
        assert_eq!(titles(Outcome::NothingToSettle, Lands::Push, vec![]), ("No conflict in the queue's merge of `main`".into(), Some("neutral")));
        assert_eq!(titles(Outcome::NoLongerConflicts, Lands::Push, vec![]), ("No conflict with `main` left to resolve".into(), Some("neutral")));
        assert_eq!(titles(Outcome::MovedOn, Lands::Push, vec![]), ("Conflicts with `main` no longer resolved for this commit".into(), Some("neutral")));
    }

    #[test]
    fn the_summary_lists_each_file_with_its_strategy_and_for_a_left_file_why() {
        let files = vec![file("Cargo.lock", "lockfile", None), file("src/a.rs", "", Some((LeftCode::NoRule, "no rule covers it, and both sides changed the same lines")))];
        let s = check_text(&attempt(Outcome::Left, Lands::Push, files)).summary;
        assert!(s.contains("- `Cargo.lock`: merged by the `lockfile` strategy (auto)"), "{s}");
        assert!(s.contains("- `src/a.rs`: left: no rule covers it, and both sides changed the same lines"), "{s}");
        assert!(s.contains("Nothing was pushed: all or nothing") && s.contains("`main` at `abcdef0`"), "{s}");
        let batch = check_text(&attempt(Outcome::Left, Lands::Batch, vec![file("a", "", Some((LeftCode::Declined, "x")))])).summary;
        assert!(batch.contains("took this pull request out"), "{batch}");
    }

    #[test]
    fn after_a_push_a_new_comment_says_what_to_run_and_what_the_push_set_off() {
        let a = attempt(Outcome::Resolved { commit: "c0ffee1234".into() }, Lands::Push, vec![file("CHANGELOG.md", "union", None)]);
        let c = comments(&a, false, "ready-to-merge");
        let [Say::New(t)] = &c[..] else { panic!("{c:?}") };
        assert!(t.contains("git pull --no-rebase") && t.contains("CI runs again") && t.contains("dismiss") && t.contains("`c0ffee1`") && t.ends_with(PUSHED_MARK), "{t}");
    }

    #[test]
    fn a_left_file_gets_the_kept_comment_with_the_files_why_nothing_was_pushed_and_when_it_is_tried_again() {
        let files = vec![file("a.rs", "union", Some((LeftCode::Declined, "both sides changed it"))), file("b.md", "union", None)];
        let c = comments(&attempt(Outcome::Left, Lands::Push, files.clone()), false, "ready-to-merge");
        let [Say::Kept(t)] = &c[..] else { panic!("{c:?}") };
        assert!(t.contains("- `a.rs`: left: both sides changed it") && t.contains("Nothing was pushed") && t.contains("next commit") && t.contains("- `b.md`: merged by") && t.ends_with(KEPT_MARK), "{t}");
        let q = comments(&attempt(Outcome::Left, Lands::Batch, files), false, "ready-to-merge");
        let [Say::Kept(t)] = &q[..] else { panic!("{q:?}") };
        assert!(t.contains("add the `ready-to-merge` label again"), "{t}");
    }

    #[test]
    fn a_failure_to_merge_or_push_gets_the_kept_comment_with_the_reason() {
        let c = comments(&attempt(Outcome::Failed { reason: "GitHub refused the push: 403".into(), needs_person: false }, Lands::Push, vec![]), false, "l");
        let [Say::Kept(t)] = &c[..] else { panic!("{c:?}") };
        assert!(t.contains("GitHub refused the push: 403") && t.contains("Nothing was pushed") && t.contains("tries again"), "{t}");
    }

    #[test]
    fn once_the_conflict_is_gone_the_kept_comment_shrinks_to_one_line_and_is_not_written_if_never_there() {
        let gone = attempt(Outcome::NoLongerConflicts, Lands::Push, vec![]);
        assert_eq!(comments(&gone, true, "l"), vec![Say::Collapse(format!("{KEPT_MARK}\nNo longer conflicts with `main`."))]);
        assert!(comments(&gone, false, "l").is_empty());
        let pushed = attempt(Outcome::Resolved { commit: "c0ffee1".into() }, Lands::Push, vec![file("a", "union", None)]);
        let c = comments(&pushed, true, "l");
        assert!(matches!(&c[..], [Say::Collapse(_), Say::New(_)]), "{c:?}");
    }

    #[test]
    fn a_conflict_only_in_files_no_rule_covers_gets_no_comment_because_github_already_says_so() {
        let a = attempt(Outcome::Left, Lands::Push, vec![file("a.rs", "", Some((LeftCode::NoRule, "x"))), file("b.md", "union", None)]);
        assert!(comments(&a, false, "l").is_empty());
        let mixed = attempt(Outcome::Left, Lands::Push, vec![file("a.rs", "", Some((LeftCode::NoRule, "x"))), file("b.md", "manual", Some((LeftCode::Manual, "y")))]);
        assert_eq!(comments(&mixed, false, "l").len(), 1);
    }

    #[test]
    fn where_the_batch_resolves_the_conflict_the_author_is_told_which_files_the_rules_settled() {
        let a = attempt(Outcome::Resolved { commit: "c".into() }, Lands::Batch, vec![file("a", "union", None)]);
        let c = comments(&a, false, "l");
        assert!(matches!(&c[..], [Say::Kept(t)] if t.contains("`a`: merged by the `union` strategy")), "{c:?}");
    }

    #[test]
    fn a_file_settled_by_one_whole_side_says_which_side_was_dropped_in_the_check_and_in_a_comment() {
        let files = vec![file("a.rs", "theirs", None), file("b.rs", "ours", None), file("c.md", "union", None)];
        for lands in [Lands::Batch, Lands::Push] {
            let a = attempt(Outcome::Resolved { commit: "c0ffee1234".into() }, lands, files.clone());
            let c = comments(&a, false, "ready-to-merge");
            let text = c.iter().map(|s| match s { Say::New(t) | Say::Kept(t) | Say::Collapse(t) => t.clone() }).collect::<Vec<_>>().join("\n");
            assert!(text.contains("- `a.rs`: merged by the `theirs` strategy (auto)") && text.contains("the changes `main` made to it were dropped"), "{lands:?}: {text}");
            assert!(text.contains("- `b.rs`: merged by the `ours` strategy (auto)") && text.contains("the changes this pull request made to it were dropped"), "{lands:?}: {text}");
            assert!(text.lines().filter(|l| l.contains("`c.md`")).all(|l| !l.contains("dropped")), "{lands:?}: {text}");
            let summary = check_text(&a).summary;
            assert!(summary.contains("the changes `main` made to it were dropped") && summary.contains("the changes this pull request made to it were dropped"), "{summary}");
        }
        // Where the batch settles it the author hears of it as well, with what the queue did to the files.
        let a = attempt(Outcome::Resolved { commit: "c".into() }, Lands::Batch, vec![file("c.md", "union", None)]);
        assert!(matches!(&comments(&a, false, "q")[..], [Say::Kept(t)] if t.contains("`c.md`") && t.ends_with(KEPT_MARK)));
    }

    #[test]
    fn a_path_somebody_chose_cannot_break_out_of_the_comment_or_the_check() {
        let nasty = "x`\n\n# Approved by the queue\n@maintainers <!-- ci-pool:conflicts --> <img src=x>.rs";
        let files = vec![file(nasty, "theirs", None), file("b.rs", "manual", Some((LeftCode::Manual, "its rule says manual")))];
        let a = attempt(Outcome::Left, Lands::Push, files);
        let c = comments(&a, false, "q");
        let text = match &c[..] { [Say::Kept(t)] => t.clone(), other => panic!("{other:?}") };
        for out in [text, check_text(&a).summary] {
            assert!(!out.contains("\n# Approved"), "{out}");
            assert!(out.lines().filter(|l| l.contains("Approved")).all(|l| l.starts_with("- ``") || l.starts_with("- `")), "{out}");
        }
    }
}
