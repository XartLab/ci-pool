//! What the runs and check runs of a commit say, folded into one verdict (`fold`), and the lists
//! they come in. No network here: these take what GitHub answered.
use super::paging::{self, Step};
use crate::core::Verdict;
use serde_json::Value;

/// How often GitHub is asked to run one run: the first time and two more. The same number the
/// pool uses for a run the machine failed; the count is GitHub's own `run_attempt`.
const MAX_ATTEMPTS: u64 = 3;

/// What one check run or workflow run says about a commit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Item {
    /// Not finished, or finished badly while someone is about to run it again.
    Running,
    Passed,
    /// Skipped or neutral: it ran nothing, so it says nothing about the content.
    Silent,
    /// Stopped before it finished: no verdict on the content either.
    Cancelled,
    Failed,
}

/// Fold per-item states into one verdict. A failure decides at once. A cancelled run is looked
/// at only when nothing else is still going. Green needs something that really passed: a commit
/// on which every run was skipped has not been tested.
pub fn fold(items: &[Item]) -> Verdict {
    let any = |x: Item| items.contains(&x);
    if any(Item::Failed) {
        Verdict::Red
    } else if any(Item::Running) {
        Verdict::Pending
    } else if any(Item::Cancelled) {
        Verdict::Interrupted
    } else if any(Item::Passed) {
        Verdict::Green
    } else {
        Verdict::Nothing
    }
}

fn item(status: &str, conclusion: &str, held: bool) -> Item {
    match (status == "completed", conclusion) {
        (false, _) => Item::Running,
        (true, "success") => Item::Passed,
        (true, "skipped" | "neutral") => Item::Silent,
        // The pool is about to run this one again: its ending is not the answer yet.
        (true, _) if held => Item::Running,
        (true, "cancelled") => Item::Cancelled,
        (true, _) => Item::Failed,
    }
}

/// `held(id)`: someone else has taken this run's bad ending on and will run it again.
pub fn verdict_with(list: &[Value], held: &dyn Fn(u64) -> bool) -> Verdict {
    let items: Vec<Item> = list.iter().map(|r| item(r["status"].as_str().unwrap_or(""), r["conclusion"].as_str().unwrap_or(""), r["id"].as_u64().map(held).unwrap_or(false))).collect();
    fold(&items)
}

pub fn verdict_of(list: &[Value]) -> Verdict {
    verdict_with(list, &|_| false)
}

/// How many pages of 100 a list is followed to: 100, that is 10 000 entries. No commit has that
/// many check runs or workflow runs and no pull request that many comments, so a list that goes
/// on past it is not one the queue reads: it is an error that names what it is about and says what
/// to do (a verdict from part of a list could miss the one failure). Not a setting: a list this
/// long is something to fix where it grows, not to read in full.
pub const PAGE_LIMIT: u32 = 100;
/// What to do about a commit with more check runs or workflow runs than `PAGE_LIMIT` pages hold.
pub const RUN_LIST_FIX: &str = "take the label off the pull request, cut down what runs on the commit (a job matrix that large should be split into workflows) and queue it again";
/// Standard ceiling and remedy for REST lists of 100 entries per page.
pub(super) fn walk<T>(what: &str, fix: &str, page: impl FnMut(u32) -> Result<Step<T>, String>) -> Result<T, String> {
    paging::walk(PAGE_LIMIT, page, |cut| cut.why(what, || format!("{what}: more than {} entries, more than the queue reads | {fix}", PAGE_LIMIT * 100)))
}
/// Every page of a list, 100 entries a page, to its end.
pub fn all_pages(what: &str, fix: &str, mut page: impl FnMut(u32) -> Result<Vec<Value>, String>) -> Result<Vec<Value>, String> {
    let mut all: Vec<Value> = Vec::new();
    walk(what, fix, |n| {
        let list = page(n)?;
        let step = if list.len() < 100 { Step::Done(()) } else { Step::more(&list) };
        all.extend(list);
        Ok(step)
    })?;
    Ok(all)
}

/// Whether a run of the commit has not ended: it is still running, or whoever runs the jobs
/// is about to run it again.
pub fn going_with(runs: &[Value], held: &dyn Fn(u64) -> bool) -> bool {
    runs.iter().any(|r| r["status"].as_str() != Some("completed") || r["id"].as_u64().map(held).unwrap_or(false))
}

/// The runs of a commit that did not pass (cancelled, failed, timed out) and may be run again.
/// None = one of them has been run as often as a run may be.
pub fn retry_plan(runs: &[Value]) -> Option<Vec<u64>> {
    let failed: Vec<&Value> = runs
        .iter()
        .filter(|r| r["status"].as_str() == Some("completed") && matches!(r["conclusion"].as_str(), Some("cancelled" | "failure" | "timed_out")))
        .collect();
    if failed.iter().any(|r| r["run_attempt"].as_u64().unwrap_or(1) >= MAX_ATTEMPTS) {
        return None;
    }
    Some(failed.iter().filter_map(|r| r["id"].as_u64()).collect())
}

/// Whether a run is the queue's test: a push to the test branch (or the branch of one of its slots, `<branch>@<n>`).
pub fn is_test_run(run: &Value, test_branch: &str) -> bool {
    let at = run["head_branch"].as_str().unwrap_or("");
    run["event"].as_str() == Some("push") && (at == test_branch || at.strip_prefix(test_branch).is_some_and(|rest| rest.starts_with('@')))
}

/// How a commit that a test branch already points at is tested again. Moving a branch to the commit it is at
/// is no push (GitHub's push event is for a pushed commit; nothing is pushed), so no run starts: a run that is
/// there is run again (`POST .../runs/{id}/rerun`: the same run, a new attempt, for up to 30 days after it began
/// and 50 attempts), and when none can be, the branch is deleted and created again (a created branch is a push).
#[derive(Debug, PartialEq, Eq)]
pub enum Again {
    /// A run of it has not ended: that is the test.
    Going,
    /// Run these runs again.
    Rerun(Vec<u64>),
    /// Nothing can be run again: the branch is created anew.
    Recreate,
}

/// GitHub runs a workflow run again at most this many times.
const RERUN_ATTEMPTS_MAX: u64 = 50;

/// A run may be run again for this long after it began, with a day to spare.
const RERUN_WITHIN_SECS: u64 = 29 * 86_400;

pub fn again_plan(runs: &[Value], now_epoch: u64) -> Again {
    if runs.iter().any(|r| r["status"].as_str() != Some("completed")) {
        return Again::Going;
    }
    let age = |r: &Value| r["created_at"].as_str().and_then(|t| humantime::parse_rfc3339(t).ok()).and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map(|d| now_epoch.saturating_sub(d.as_secs()));
    let ids: Vec<u64> = runs.iter().filter(|r| r["run_attempt"].as_u64().unwrap_or(1) < RERUN_ATTEMPTS_MAX && age(r).is_some_and(|a| a <= RERUN_WITHIN_SECS)).filter_map(|r| r["id"].as_u64()).collect();
    if ids.is_empty() {
        Again::Recreate
    } else {
        Again::Rerun(ids)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_commit_a_branch_already_points_at_is_tested_again_by_a_run_again_or_by_a_new_branch() {
        let now = 1_800_000_000u64;
        let at = |ago: u64| humantime::format_rfc3339_seconds(std::time::UNIX_EPOCH + std::time::Duration::from_secs(now - ago)).to_string();
        let run = |id: u64, status: &str, attempt: u64, ago: u64| json!({"id": id, "status": status, "run_attempt": attempt, "created_at": at(ago)});
        assert_eq!(again_plan(&[run(1, "completed", 1, 3600)], now), Again::Rerun(vec![1]));
        assert_eq!(again_plan(&[run(1, "completed", 2, 60), run(2, "completed", 1, 60)], now), Again::Rerun(vec![1, 2]));
        assert_eq!(again_plan(&[run(1, "completed", 1, 60), run(2, "in_progress", 1, 60)], now), Again::Going, "one that is going is the test");
        assert_eq!(again_plan(&[], now), Again::Recreate, "no run: nothing to run again");
        assert_eq!(again_plan(&[run(1, "completed", 1, 40 * 86_400)], now), Again::Recreate, "older than the 30 days a run may be run again");
        assert_eq!(again_plan(&[run(1, "completed", RERUN_ATTEMPTS_MAX, 60)], now), Again::Recreate, "run as often as a run may be");
    }
    use serde_json::json;

    #[test]
    fn verdicts_fold_the_way_a_reader_expects() {
        let r = |s: &str, c: &str| json!({"status": s, "conclusion": c});
        assert_eq!(verdict_of(&[]), Verdict::Nothing);
        assert_eq!(verdict_of(&[r("completed", "success"), r("completed", "skipped"), r("completed", "neutral")]), Verdict::Green);
        assert_eq!(verdict_of(&[r("completed", "success"), r("in_progress", "")]), Verdict::Pending);
        assert_eq!(verdict_of(&[r("queued", ""), r("completed", "failure")]), Verdict::Red);
        for bad in ["failure", "timed_out", "action_required", "startup_failure", "stale"] {
            assert_eq!(verdict_of(&[r("completed", bad)]), Verdict::Red, "{bad}");
        }
    }

    #[test]
    fn a_commit_on_which_everything_was_skipped_has_not_been_tested() {
        let r = |s: &str, c: &str| json!({"status": s, "conclusion": c});
        assert_eq!(verdict_of(&[r("completed", "skipped"), r("completed", "neutral")]), Verdict::Nothing);
    }

    #[test]
    fn a_cancelled_run_is_neither_red_nor_green() {
        let r = |s: &str, c: &str| json!({"status": s, "conclusion": c});
        assert_eq!(verdict_of(&[r("completed", "success"), r("completed", "cancelled")]), Verdict::Interrupted);
        // Something else is still going: wait for it. Something failed: that decides.
        assert_eq!(verdict_of(&[r("in_progress", ""), r("completed", "cancelled")]), Verdict::Pending);
        assert_eq!(verdict_of(&[r("completed", "failure"), r("completed", "cancelled")]), Verdict::Red);
    }

    #[test]
    fn a_failure_someone_is_about_to_run_again_is_waited_for() {
        let runs = [json!({"id": 7, "status": "completed", "conclusion": "failure"}), json!({"id": 8, "status": "completed", "conclusion": "success"})];
        assert_eq!(verdict_with(&runs, &|_| false), Verdict::Red);
        assert_eq!(verdict_with(&runs, &|id| id == 7), Verdict::Pending);
        // Holding a run that passed, or another run, changes nothing.
        assert_eq!(verdict_with(&runs, &|id| id == 8), Verdict::Red);
        let cancelled = [json!({"id": 7, "status": "completed", "conclusion": "cancelled"})];
        assert_eq!(verdict_with(&cancelled, &|id| id == 7), Verdict::Pending);
    }

    #[test]
    fn a_list_is_read_to_its_end_and_refused_when_longer_than_what_is_read() {
        let full = |n: u32| (0..100).map(|i| json!({"id": n * 100 + i})).collect::<Vec<_>>();
        let mut asked = Vec::new();
        let got = all_pages("x", "fix", |n| {
            asked.push(n);
            Ok(if n < 3 { full(n) } else { vec![json!({"n": "last"})] })
        }).unwrap();
        assert_eq!((got.len(), asked), (201, vec![1, 2, 3]));
        assert_eq!(got[200]["n"], "last");
        assert!(all_pages("x", "fix", |_| Ok(Vec::new())).unwrap().is_empty());
        let e = all_pages("check runs", RUN_LIST_FIX, |n| Ok(full(n))).unwrap_err();
        assert!(e.contains("more than 10000 entries"), "{e}");
        assert_eq!(all_pages("x", "fix", |_| Err("boom".into())).unwrap_err(), "boom");
        let cut = all_pages("check runs", RUN_LIST_FIX, |n| if n == PAGE_LIMIT { Err("cut".into()) } else { Ok(full(n)) });
        assert_eq!(cut.unwrap_err(), "cut");
    }

    #[test]
    fn a_list_is_read_to_its_end_and_refused_only_when_absurdly_long() {
        let full = |n: u32| (0..100).map(|i| json!({"id": n * 100 + i})).collect::<Vec<_>>();
        let mut asked = Vec::new();
        let got = all_pages("x", "fix", |n| {
            asked.push(n);
            Ok(if n < 3 { full(n) } else { vec![json!({"n": "last"})] })
        })
        .unwrap();
        assert_eq!((got.len(), asked), (201, vec![1, 2, 3]));
        assert_eq!(all_pages("x", "fix", |_| Ok(Vec::new())).unwrap().len(), 0);
        assert_eq!(all_pages("x", "fix", |_| Err("boom".into())).unwrap_err(), "boom");
        // Past the old limit of five pages a list is followed to its end: a commit with 1234 check runs is read in full.
        let got = all_pages("check runs of commit abc123", RUN_LIST_FIX, |n| Ok(if n <= 12 { full(n) } else if n == 13 { full(n).into_iter().take(34).collect() } else { Vec::new() })).unwrap();
        assert_eq!(got.len(), 1234);
        // A list that never ends is an error that names the commit and says what to do, not a constant to edit.
        let mut asked = 0;
        let e = all_pages("check runs of commit abc123", RUN_LIST_FIX, |_| {
            asked += 1;
            Ok(full(asked))
        })
        .unwrap_err();
        assert_eq!(asked, PAGE_LIMIT);
        assert!(e.contains("abc123") && e.contains("more than 10000 entries") && e.contains("take the label off the pull request"), "{e}");
        assert!(!e.contains("PAGES") && !e.contains(".rs"), "{e}");
    }

    #[test]
    fn a_walk_stops_at_what_it_wanted_and_does_not_read_the_pages_after() {
        let mut asked = Vec::new();
        let found = walk("comments of pull request #7", "delete some", |n| {
            asked.push(n);
            Ok(if n == 4 { Step::Done(Some(n)) } else { Step::more(&[json!(n)]) })
        })
        .unwrap();
        assert_eq!((found, asked), (Some(4), vec![1, 2, 3, 4]));
        let e = walk::<()>("comments of pull request #7", "delete some of them", |n| Ok(Step::more(&[json!(n)]))).unwrap_err();
        assert!(e.contains("#7") && e.contains("more than 10000 entries") && e.ends_with("delete some of them"), "{e}");
    }

    #[test]
    fn a_commit_is_going_while_a_run_has_not_ended_or_is_held() {
        let run = |id: u64, s: &str, c: &str| json!({"id": id, "status": s, "conclusion": c});
        let none = |_: u64| false;
        assert!(going_with(&[run(1, "completed", "failure"), run(2, "in_progress", "")], &none));
        assert!(going_with(&[run(1, "queued", "")], &none));
        assert!(!going_with(&[run(1, "completed", "failure"), run(2, "completed", "success")], &none));
        assert!(going_with(&[run(1, "completed", "failure")], &|id| id == 1));
        assert!(!going_with(&[], &none));
    }

    #[test]
    fn runs_that_did_not_pass_are_run_again_and_only_so_often() {
        let run = |id: u64, c: &str, attempt: u64| json!({"id": id, "status": "completed", "conclusion": c, "run_attempt": attempt});
        assert_eq!(retry_plan(&[run(1, "success", 1), run(2, "cancelled", 1), run(3, "cancelled", 2), run(4, "failure", 1)]), Some(vec![2, 3, 4]));
        assert_eq!(retry_plan(&[run(5, "timed_out", 1)]), Some(vec![5]));
        assert_eq!(retry_plan(&[run(2, "cancelled", 1), run(3, "cancelled", 3)]), None);
        assert_eq!(retry_plan(&[run(4, "failure", 3)]), None);
        assert_eq!(retry_plan(&[run(1, "success", 1)]), Some(vec![]));
    }
}
