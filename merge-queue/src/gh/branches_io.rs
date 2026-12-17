//! The helper branches the queue makes on the repository: pointing one at a commit, and testing again a commit
//! the branch is at. Moved out of `gh.rs`, which keeps the readers and the writers themselves.
use super::wire::{self, Path};
use super::{runs, Writer};
use serde_json::json;

impl Writer {
    /// A helper branch at a commit, created now (a leftover of one is forced to it).
    pub(super) fn point_new(&mut self, branch: &str, sha: &str) -> Result<(), String> {
        let repo = self.0.names.repo.clone();
        let (s, v) = self.send("POST", &Path::repo(&repo).then("/git/refs"), Some(json!({"ref": format!("refs/heads/{branch}"), "sha": sha})))?;
        if s == 201 {
            return Ok(());
        }
        // Left by a stop in the middle of an earlier merge: forced to where it is needed now.
        let (s2, v2) = self.send("PATCH", &wire::ref_url(&repo, wire::Ref::Write, branch)?, Some(json!({"sha": sha, "force": true})))?;
        if s2 == 200 {
            return Ok(());
        }
        Err(format!("point {branch}: create {s} {}, update {s2} {}", v["message"], v2["message"]))
    }

    /// Test a commit again that the branch is at: the runs it has are run again, and when none can be, the
    /// branch is made anew (`runs::Again` says why).
    pub(super) fn test_again(&mut self, branch: &str, sha: &str) -> Result<(), String> {
        let repo = self.0.names.repo.clone();
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
        match runs::again_plan(&self.0.test_runs(sha)?, now) {
            runs::Again::Going => return Ok(()),
            runs::Again::Rerun(ids) => {
                let mut ran = false;
                for id in ids {
                    let (s, v) = self.send("POST", &Path::repo(&repo).then("/actions/runs").num(id).then("/rerun"), Some(json!({})))?;
                    match s {
                        201 => ran = true,
                        // Not to be run again (a workflow that is off, a run that began running, one that was deleted).
                        403 | 404 | 409 | 422 => {}
                        _ => return Err(format!("run {id} again: {s} {}", v["message"])),
                    }
                }
                if ran {
                    return Ok(());
                }
            }
            runs::Again::Recreate => {}
        }
        let (s, v) = self.send("DELETE", &wire::ref_url(&repo, wire::Ref::Write, branch)?, None)?;
        if !matches!(s, 204 | 404 | 422) {
            return Err(format!("delete {branch}: {s} {}", v["message"]));
        }
        self.point_new(branch, sha)
    }

    /// Force a helper branch to a commit, creating it the first time.
    pub(super) fn point(&mut self, branch: &str, sha: &str) -> Result<(), String> {
        let repo = self.0.names.repo.clone();
        let (s, v) = self.send("PATCH", &wire::ref_url(&repo, wire::Ref::Write, branch)?, Some(json!({"sha": sha, "force": true})))?;
        if s == 200 {
            return Ok(());
        }
        let (s2, v2) = self.send("POST", &Path::repo(&repo).then("/git/refs"), Some(json!({"ref": format!("refs/heads/{branch}"), "sha": sha})))?;
        if s2 == 201 {
            return Ok(());
        }
        Err(format!("point {branch}: update {s} {}, create {s2} {}", v["message"], v2["message"]))
    }
}
