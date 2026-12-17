//! What the batch settings ask of GitHub: the checks that failed on a commit (Fail First), a test
//! branch for each batch tested at the same time, and landing a batch on a base that moved. (What a
//! pull request touches is read by `scoped`: the one place scopes come from.)
use super::wire::{self, Path};
use super::{Reader, Writer};
use serde_json::{json, Value};

/// The workflow run a check run belongs to, from the address of its details (`.../actions/runs/<id>/job/<job>`).
fn run_of(check: &Value) -> Option<u64> {
    check["details_url"].as_str()?.split("/actions/runs/").nth(1)?.split('/').next()?.parse().ok()
}

/// The names of the checks that failed on a commit, once each: finished check runs that failed or
/// timed out. A run that was cancelled said nothing about the content, and neither does one whose workflow run
/// someone is about to run again (`held`): it is not a failure yet, as it is not for `runs::verdict_with`.
pub fn failed_names(runs: &[Value], held: &dyn Fn(u64) -> bool) -> Vec<String> {
    let mut v: Vec<String> = runs
        .iter()
        .filter(|r| r["status"].as_str() == Some("completed") && matches!(r["conclusion"].as_str(), Some("failure" | "timed_out" | "startup_failure")))
        .filter(|r| !run_of(r).is_some_and(held))
        .filter_map(|r| r["name"].as_str().map(str::to_string))
        .collect();
    v.sort();
    v.dedup();
    v
}

/// The test branch of a slot: slot 0 is the queue's own, the others are beside it (`name@1`), so
/// no branch is a directory of another, and the `merge-queue/test/**` trigger of a workflow
/// still matches each.
pub fn slot_branch(test_branch: &str, slot: usize) -> String {
    if slot == 0 {
        test_branch.to_string()
    } else {
        format!("{test_branch}@{slot}")
    }
}

impl Reader {
    /// The names of the checks that failed on a commit.
    pub fn failures(&mut self, sha: &str) -> Result<Vec<String>, String> {
        let path = Path::repo(&self.names.repo).then("/commits").seg(sha).then("/check-runs");
        let (repo, held) = (self.names.repo.clone(), self.held.clone());
        Ok(failed_names(&super::facts::list_all(self, &path, "check_runs", super::runs::PAGE_LIMIT)?, &|id| held.as_ref().map(|h| h(&repo, id)).unwrap_or(false)))
    }

    /// Whether `ancestor` is in the history of `descendant` (or is it): GitHub's compare says `ahead`
    /// or `identical` of the descendant. A commit GitHub does not answer for (404, 422) is not "not an
    /// ancestor": it cannot be read, and the caller decides by how old the commit is (what is forgotten
    /// on the word of a compare that was not an answer cannot be got back).
    pub fn is_ancestor_of(&mut self, ancestor: &str, descendant: &str) -> Result<bool, String> {
        let a = self.answer(&Path::repo(&self.names.repo).then("/compare").seg(&format!("{ancestor}...{descendant}")).query("per_page", "1"));
        match a.status {
            200 => match a.body["status"].as_str() {
                Some("ahead" | "identical") => Ok(true),
                Some("behind" | "diverged") => Ok(false),
                other => Err(format!("compare {} with {}: status {other:?}", &ancestor[..ancestor.len().min(8)], &descendant[..descendant.len().min(8)])),
            },
            s => Err(format!("compare {} with {}: {s} {}", &ancestor[..ancestor.len().min(8)], &descendant[..descendant.len().min(8)], a.body["message"])),
        }
    }
}

/// The title of the merge commit a landing makes: it names the commit merged into the base, which is how the queue knows
/// the commit as its own when it reads it again (`Reader::land_ref_of`).
fn land_title(tip: &str, base: &str) -> String {
    format!("Merge queue batch {} into {}", &tip[..tip.len().min(8)], base)
}

impl Reader {
    /// The merge commit a landing has made and not released (the ref `land_branch`), with the pull requests the
    /// last line of its message names. A ref that holds only the base the merge was to be made on names none, and
    /// the line is believed only on a merge commit of the queue: two parents and the title `land_title` makes of
    /// the second one (its own commit, whatever the templates called the commits of the batch: a custom
    /// `commit_title`, a squash, a merge-batch commit); a line in a squash-merged pull request's description is not one.
    pub fn land_ref_of(&mut self) -> Result<Option<crate::core::LandRef>, String> {
        let (repo, branch) = (self.names.repo.clone(), self.names.land_branch.clone());
        let a = self.answer(&wire::ref_url(&repo, wire::Ref::Read, &branch)?);
        let commit = match a.status {
            200 => a.body["object"]["sha"].as_str().map(str::to_string).ok_or_else(|| format!("ref {branch} has no commit"))?,
            404 => return Ok(None),
            s => return Err(format!("read {branch}: {s} {}", a.body["message"])),
        };
        let c = self.answer(&Path::repo(&repo).then("/git/commits").seg(&commit));
        if c.status != 200 {
            return Err(format!("read commit {}: {} {}", &commit[..commit.len().min(8)], c.status, c.body["message"]));
        }
        let parents: Vec<String> = c.body["parents"].as_array().map(|p| p.iter().filter_map(|x| x["sha"].as_str().map(str::to_string)).collect()).unwrap_or_default();
        let message = c.body["message"].as_str().unwrap_or("");
        let queue_made = matches!(parents.as_slice(), [_, tip] if message.lines().next() == Some(land_title(tip, &self.names.base).as_str()));
        let members = if queue_made { crate::core::members_from_message(message) } else { Vec::new() };
        Ok(Some(crate::core::LandRef { members, commit }))
    }
}

impl Writer {
    /// Remove the test branches of the slots after the first.
    pub(super) fn tidy_slots(&mut self) -> Result<(), String> {
        let (repo, test) = (self.0.names.repo.clone(), self.0.names.test_branch.clone());
        let found = self.0.get(&Path::repo(&repo).then("/git/matching-refs/heads").branch(&format!("{test}@"))?)?;
        for r in found.as_array().cloned().unwrap_or_default() {
            let Some(name) = r["ref"].as_str().and_then(|x| x.strip_prefix("refs/heads/")) else { continue };
            let (s, v) = self.send("DELETE", &wire::ref_url(&repo, wire::Ref::Write, name)?, None)?;
            if !matches!(s, 204 | 404 | 422) {
                return Err(format!("delete {name}: {s} {}", v["message"]));
            }
        }
        Ok(())
    }

    /// The branch a merge is made on, off to the side: it holds the base as the queue read it while the
    /// merge is made, and then the merge commit itself, for as long as the base has not moved to it
    /// (`release_merge`), so that the commit is never one nothing refers to.
    pub(super) fn land_branch(&self) -> String {
        self.0.names.land_branch.clone()
    }

    /// The commit that merges `tip` into `base_sha`, made on a branch of its own set to `base_sha`, so
    /// that it is the commit of exactly that base whatever the base branch is meanwhile; no branch the
    /// queue lands on moves. `Some(base_sha)`: `tip` is in it already. None: the merge conflicts. Two
    /// requests: create the branch, merge. The branch stays, with the commit on it, when a commit was
    /// made (`release_merge` removes it); in every other case it is deleted again.
    pub(super) fn merge_off_to_the_side(&mut self, base_sha: &str, tip: &str, members: &[u64]) -> Result<Option<String>, String> {
        let (repo, branch) = (self.0.names.repo.clone(), self.land_branch());
        self.point_new(&branch, base_sha)?;
        let body = json!({"base": branch, "head": tip, "commit_message": format!("{}\n\n{}", land_title(tip, &self.0.names.base), crate::core::members_line(members))});
        let sent = self.send("POST", &Path::repo(&repo).then("/merges"), Some(body));
        let made = matches!(sent, Ok((201, _)));
        if !made {
            let _ = self.release_merge_branch();
        }
        let (s, v) = sent?;
        match s {
            201 => {
                // The commit is the merge of the tip into the base the branch was set to and nothing else: a branch that
                // someone else moved meanwhile gives a merge on top of what was never tested, and GitHub says so here.
                let parents: Vec<&str> = v["parents"].as_array().map(|p| p.iter().filter_map(|x| x["sha"].as_str()).collect()).unwrap_or_default();
                if parents != [base_sha, tip] {
                    let _ = self.release_merge_branch();
                    return Err(format!("the merge of {} into {base_sha} has the parents {} (the branch it was made on moved, or GitHub said nothing of them)", &tip[..tip.len().min(8)], if parents.is_empty() { "none".to_string() } else { parents.iter().map(|p| &p[..p.len().min(8)]).collect::<Vec<_>>().join(", ") }));
                }
                v["sha"].as_str().map(|m| Some(m.to_string())).ok_or_else(|| "the merge answered with no commit".to_string())
            }
            204 => Ok(Some(base_sha.to_string())),
            409 => Ok(None),
            _ => Err(format!("merge {} into {base_sha}: {s} {}", &tip[..tip.len().min(8)], v["message"])),
        }
    }

    /// Delete the helper branch of a merge; one that is not there is as good.
    pub(super) fn release_merge_branch(&mut self) -> Result<(), String> {
        let (repo, branch) = (self.0.names.repo.clone(), self.land_branch());
        let (s, v) = self.send("DELETE", &wire::ref_url(&repo, wire::Ref::Write, &branch)?, None)?;
        if matches!(s, 204 | 404 | 422) {
            Ok(())
        } else {
            Err(format!("delete {branch}: {s} {}", v["message"]))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_finished_failed_checks_are_named_and_each_once() {
        let runs = vec![
            json!({"name": "test", "status": "completed", "conclusion": "failure"}),
            json!({"name": "test", "status": "completed", "conclusion": "timed_out"}),
            json!({"name": "lint", "status": "completed", "conclusion": "success"}),
            json!({"name": "e2e", "status": "in_progress", "conclusion": null}),
            json!({"name": "mac", "status": "completed", "conclusion": "cancelled"}),
        ];
        assert_eq!(failed_names(&runs, &|_| false), ["test"]);
    }

    /// Finding 15 of the seventh review: a check that failed in a workflow run the pool is about to run again is not a
    /// failure yet (the verdict says so: running), and Fail First must not stop a part for it.
    #[test]
    fn a_check_of_a_run_that_is_to_be_run_again_is_not_named_as_failed() {
        let runs = vec![
            json!({"name": "unit", "status": "completed", "conclusion": "failure", "details_url": "https://github.com/o/r/actions/runs/77/job/1"}),
            json!({"name": "lint", "status": "completed", "conclusion": "failure", "details_url": "https://github.com/o/r/actions/runs/78/job/2"}),
            json!({"name": "e2e", "status": "completed", "conclusion": "failure"}),
        ];
        assert_eq!(failed_names(&runs, &|id| id == 77), ["e2e", "lint"]);
        assert_eq!(failed_names(&runs, &|_| false), ["e2e", "lint", "unit"]);
    }

    #[test]
    fn the_first_slot_keeps_the_queues_test_branch_and_the_others_stand_beside_it() {
        assert_eq!(slot_branch("merge-queue/test/main", 0), "merge-queue/test/main");
        assert_eq!(slot_branch("merge-queue/test/main", 2), "merge-queue/test/main@2");
    }
}
