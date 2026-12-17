//! Which runs nobody waits for any more. Pure: the caller lists the runs and cancels what this
//! returns (GitHub's own `POST /actions/runs/{id}/cancel`). Three kinds:
//! - `replaced`: runs of a pull request's older commits, once a newer commit has a run;
//! - `replaced_pushes`: waiting push runs of the default branch, once a newer push of the same
//!   workflow has a run (switched off with `[host] cancel_replaced_pushes = false`);
//! - `closed_candidates` then `all_closed`: waiting runs of a pull request that was merged or
//!   closed (its branch has no open pull request, and GitHub says every pull request of the
//!   commit is closed).

use std::collections::{HashMap, HashSet};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Run {
    pub id: u64,
    /// GitHub's event name, e.g. "pull_request", "push", "merge_group".
    pub event: String,
    /// "queued", "in_progress", "completed", ...
    pub status: String,
    pub workflow_id: u64,
    /// Repository the head branch lives in ("owner/name"); a fork's differs from the base.
    pub head_repo: String,
    pub head_branch: String,
    pub head_sha: String,
    /// Monotonic per repository: a larger number was created later.
    pub run_number: u64,
}

fn is_pull_request(event: &str) -> bool {
    matches!(event, "pull_request" | "pull_request_target")
}

/// Ids of the runs to cancel, in ascending order.
pub fn replaced(runs: &[Run]) -> Vec<u64> {
    // Only pull request events are ever grouped, so a push or merge_group run can never
    // make a pull request run look replaced.
    let mut groups: HashMap<(u64, String, &str, &str), Vec<&Run>> = HashMap::new();
    for run in runs.iter().filter(|r| is_pull_request(&r.event)) {
        // Repo names are case-insensitive on GitHub; branch names are compared exactly.
        let key = (
            run.workflow_id,
            run.head_repo.to_lowercase(),
            run.head_branch.as_str(),
            run.event.as_str(),
        );
        groups.entry(key).or_default().push(run);
    }

    let mut out = Vec::new();
    for group in groups.values() {
        let Some(newest) = group.iter().max_by_key(|r| r.run_number) else {
            continue;
        };
        // Same sha as the newest run is a re-run of the same commit, so it stays.
        out.extend(
            group
                .iter()
                .filter(|r| r.status != "completed" && r.head_sha != newest.head_sha)
                .map(|r| r.id),
        );
    }
    out.sort_unstable();
    out.dedup();
    out
}

/// What one look cancelled, by kind, and how many unfinished runs it looked at.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Cancelled {
    pub seen: usize,
    pub replaced: Vec<u64>,
    pub pushes: Vec<u64>,
    pub closed: Vec<u64>,
}

impl Cancelled {
    /// One log line.
    pub fn line(&self, repo: &str) -> String {
        let n = self.replaced.len() + self.pushes.len() + self.closed.len();
        if n == 0 {
            return format!("{repo}: looked for runs nobody waits for: {} waiting or running, none", self.seen);
        }
        let mut parts = Vec::new();
        for (ids, why) in [(&self.replaced, "pull request commits a newer commit replaced"), (&self.pushes, "default-branch pushes a newer push replaced"), (&self.closed, "merged or closed pull requests")] {
            if !ids.is_empty() {
                parts.push(format!("{} of {why} {ids:?}", ids.len()));
            }
        }
        format!("{repo}: cancelled {n} runs nobody waits for: {}", parts.join("; "))
    }
}

/// GitHub's word for a run that has not started. Only such runs are taken by the rules for
/// pushes and closed pull requests: a run that already started is left to finish.
fn waiting(status: &str) -> bool {
    matches!(status, "queued" | "waiting" | "requested" | "pending")
}

/// Ids of the waiting push runs of `default_branch` that a newer push run of the same workflow
/// replaced, in ascending order. `runs` holds the newest push runs of the branch whatever their
/// state (the newest one may have ended) and the waiting ones. A run of the same commit as the
/// newest (a re-run) stays.
pub fn replaced_pushes(runs: &[Run], default_branch: &str) -> Vec<u64> {
    let mut groups: HashMap<u64, Vec<&Run>> = HashMap::new();
    for run in runs.iter().filter(|r| r.event == "push" && !default_branch.is_empty() && r.head_branch == default_branch) {
        groups.entry(run.workflow_id).or_default().push(run);
    }
    let mut out: Vec<u64> = Vec::new();
    for group in groups.values() {
        let Some(newest) = group.iter().max_by_key(|r| r.run_number) else { continue };
        out.extend(
            group
                .iter()
                .filter(|r| waiting(&r.status) && r.run_number < newest.run_number && r.head_sha != newest.head_sha)
                .map(|r| r.id),
        );
    }
    out.sort_unstable();
    out.dedup();
    out
}

/// The waiting `pull_request` runs whose head branch (in its own repository) no open pull
/// request has: their pull request was merged or closed, or the list of open ones lags. The
/// caller confirms each with `all_closed` before it cancels. `open` holds
/// `(head repository in lower case, head branch)` of every open pull request; `skip` the runs
/// already chosen for another reason.
pub fn closed_candidates<'a>(runs: &'a [Run], open: &HashSet<(String, String)>, skip: &[u64]) -> Vec<&'a Run> {
    let mut out: Vec<&Run> = runs
        .iter()
        // `pull_request_target` runs on the base's commit: their head says nothing of the pull request.
        .filter(|r| r.event == "pull_request" && waiting(&r.status) && !r.head_branch.is_empty())
        .filter(|r| !skip.contains(&r.id))
        .filter(|r| !open.contains(&(r.head_repo.to_lowercase(), r.head_branch.clone())))
        .collect();
    out.sort_by_key(|r| r.id);
    out.dedup_by_key(|r| r.id);
    out
}

/// At most `n` of `candidates` (in ascending id), starting after the id `after` and wrapping
/// round: a bounded look that goes on where the last one stopped, so candidates that never
/// confirm cannot keep the later ones from being looked at.
pub fn in_turn<'a>(mut candidates: Vec<&'a Run>, after: u64, n: usize) -> Vec<&'a Run> {
    candidates.sort_by_key(|r| r.id);
    let split = candidates.partition_point(|r| r.id <= after);
    candidates.rotate_left(split);
    candidates.truncate(n);
    candidates
}

/// A pull request GitHub lists for a commit: its state, head branch and base repository.
pub struct Pull {
    pub state: String,
    pub head_branch: String,
    pub base_repo: String,
}

/// True when the pull requests of a commit that come from `branch` into `repo` are all closed
/// (merged counts as closed), and there is at least one. No pull request found is not closed:
/// the run is left alone.
pub fn all_closed(pulls: &[Pull], repo: &str, branch: &str) -> bool {
    let mine: Vec<&Pull> = pulls.iter().filter(|p| p.head_branch == branch && p.base_repo.eq_ignore_ascii_case(repo)).collect();
    !mine.is_empty() && mine.iter().all(|p| p.state == "closed")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(id: u64, event: &str, status: &str, workflow_id: u64, branch: &str, sha: &str, run_number: u64) -> Run {
        Run {
            id,
            event: event.into(),
            status: status.into(),
            workflow_id,
            head_repo: "octo/app".into(),
            head_branch: branch.into(),
            head_sha: sha.into(),
            run_number,
        }
    }

    #[test]
    fn an_older_in_progress_run_of_the_same_pr_branch_is_cancelled_when_a_newer_commit_has_a_run() {
        let runs = [
            run(3, "pull_request", "queued", 7, "feat", "bbb", 2),
            run(1, "pull_request", "in_progress", 7, "feat", "aaa", 1),
            run(4, "pull_request", "queued", 7, "feat", "ccc", 3),
        ];
        assert_eq!(replaced(&runs), vec![1, 3]);
    }

    #[test]
    fn a_completed_older_run_is_not_returned() {
        let runs = [
            run(1, "pull_request", "completed", 7, "feat", "aaa", 1),
            run(2, "pull_request", "queued", 7, "feat", "bbb", 2),
        ];
        assert_eq!(replaced(&runs), Vec::<u64>::new());
    }

    #[test]
    fn runs_of_a_different_workflow_or_a_different_branch_are_untouched() {
        let runs = [
            run(1, "pull_request", "in_progress", 7, "feat", "aaa", 1),
            run(2, "pull_request", "queued", 8, "feat", "bbb", 2),
            run(3, "pull_request", "queued", 7, "other", "ccc", 3),
        ];
        assert_eq!(replaced(&runs), Vec::<u64>::new());
    }

    #[test]
    fn the_same_branch_name_in_a_fork_is_a_different_group() {
        let runs = [
            run(1, "pull_request", "in_progress", 7, "main", "aaa", 1),
            Run {
                head_repo: "fork/app".into(),
                ..run(2, "pull_request", "queued", 7, "main", "bbb", 2)
            },
        ];
        assert_eq!(replaced(&runs), Vec::<u64>::new());
    }

    #[test]
    fn push_and_merge_group_runs_are_never_cancelled_even_with_a_newer_run_on_the_same_branch() {
        let runs = [
            run(1, "push", "queued", 7, "main", "aaa", 1),
            run(2, "push", "queued", 7, "main", "bbb", 2),
            run(3, "merge_group", "in_progress", 7, "main", "ccc", 3),
        ];
        assert_eq!(replaced(&runs), Vec::<u64>::new());
    }

    #[test]
    fn an_older_run_with_the_same_sha_as_the_newest_is_kept() {
        let runs = [
            run(1, "pull_request", "in_progress", 7, "feat", "aaa", 1),
            run(2, "pull_request", "queued", 7, "feat", "aaa", 2),
        ];
        assert_eq!(replaced(&runs), Vec::<u64>::new());
    }

    #[test]
    fn head_repo_comparison_ignores_case() {
        let runs = [
            Run {
                head_repo: "Octo/App".into(),
                ..run(1, "pull_request", "in_progress", 7, "feat", "aaa", 1)
            },
            Run {
                head_repo: "octo/app".into(),
                ..run(2, "pull_request", "queued", 7, "feat", "bbb", 2)
            },
        ];
        assert_eq!(replaced(&runs), vec![1]);
    }

    #[test]
    fn empty_input_gives_empty_output() {
        assert_eq!(replaced(&[]), Vec::<u64>::new());
    }

    fn pr(id: u64, status: &str, repo: &str, branch: &str) -> Run {
        Run { head_repo: repo.into(), ..run(id, "pull_request", status, 7, branch, "aaa", id) }
    }

    #[test]
    fn waiting_push_runs_of_the_default_branch_that_a_newer_push_replaced_are_cancelled() {
        let runs = [
            run(1, "push", "queued", 7, "main", "a", 1),
            run(2, "push", "in_progress", 7, "main", "b", 2),
            run(3, "push", "queued", 7, "main", "c", 3),
            run(4, "push", "completed", 7, "main", "d", 4),
        ];
        assert_eq!(replaced_pushes(&runs, "main"), vec![1, 3], "the running one is left to finish");
    }

    #[test]
    fn the_newest_push_run_a_re_run_of_it_and_other_workflows_and_branches_stay() {
        let runs = [
            run(1, "push", "queued", 7, "main", "z", 5),
            run(2, "push", "queued", 7, "main", "z", 6),
            run(3, "push", "queued", 8, "main", "y", 1),
            run(4, "push", "queued", 7, "release", "x", 2),
            run(5, "pull_request", "queued", 7, "main", "w", 3),
        ];
        assert_eq!(replaced_pushes(&runs, "main"), Vec::<u64>::new());
        assert_eq!(replaced_pushes(&runs, ""), Vec::<u64>::new(), "no default branch known: nothing");
    }

    #[test]
    fn a_waiting_run_whose_branch_has_no_open_pull_request_is_a_candidate() {
        let runs = [
            pr(1, "queued", "octo/app", "merged"),
            pr(2, "queued", "octo/app", "open"),
            pr(3, "in_progress", "octo/app", "merged"),
            pr(4, "queued", "Fork/app", "open"),
            pr(5, "queued", "octo/app", "chosen"),
            Run { event: "pull_request_target".into(), ..pr(6, "queued", "octo/app", "merged") },
        ];
        let open: HashSet<(String, String)> = [("octo/app".to_string(), "open".to_string())].into();
        let ids: Vec<u64> = closed_candidates(&runs, &open, &[5]).iter().map(|r| r.id).collect();
        assert_eq!(ids, vec![1, 4], "a started run, a chosen one and a pull_request_target run are left; a fork's branch is its own");
    }

    #[test]
    fn a_bounded_look_goes_on_after_the_last_run_it_asked_about_and_wraps_round() {
        let runs: Vec<Run> = (1..=5).map(|i| pr(i, "queued", "octo/app", "b")).collect();
        let refs: Vec<&Run> = runs.iter().rev().collect();
        let ids = |v: Vec<&Run>| v.iter().map(|r| r.id).collect::<Vec<_>>();
        assert_eq!(ids(in_turn(refs.clone(), 0, 2)), vec![1, 2]);
        assert_eq!(ids(in_turn(refs.clone(), 2, 2)), vec![3, 4]);
        assert_eq!(ids(in_turn(refs.clone(), 4, 2)), vec![5, 1], "wraps round");
        assert_eq!(ids(in_turn(refs, 9, 9)), vec![1, 2, 3, 4, 5], "a cursor past them all starts again");
    }

    #[test]
    fn the_log_line_says_each_kind_and_its_ids() {
        let c = Cancelled { seen: 9, replaced: vec![1], pushes: vec![2, 3], closed: vec![] };
        assert_eq!(c.line("o/r"), "o/r: cancelled 3 runs nobody waits for: 1 of pull request commits a newer commit replaced [1]; 2 of default-branch pushes a newer push replaced [2, 3]");
        assert_eq!(Cancelled { seen: 4, ..Default::default() }.line("o/r"), "o/r: looked for runs nobody waits for: 4 waiting or running, none");
    }

    #[test]
    fn a_commit_counts_as_closed_only_when_every_pull_request_of_its_branch_into_the_repository_is() {
        let p = |state: &str, branch: &str, base: &str| Pull { state: state.into(), head_branch: branch.into(), base_repo: base.into() };
        assert!(all_closed(&[p("closed", "f", "Octo/App")], "octo/app", "f"));
        assert!(!all_closed(&[p("closed", "f", "octo/app"), p("open", "f", "octo/app")], "octo/app", "f"));
        assert!(!all_closed(&[], "octo/app", "f"), "no pull request found: left alone");
        assert!(!all_closed(&[p("closed", "g", "octo/app"), p("closed", "f", "other/app")], "octo/app", "f"));
    }
}
