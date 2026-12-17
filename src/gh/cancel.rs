//! Cancelling the runs nobody waits for: GitHub's side of `crate::supersede`.

use std::collections::HashSet;

use super::{background, clip, Gh, RunsPage};

impl Gh {
    /// Cancels the runs nobody waits for any more (`crate::supersede` decides which) and says
    /// which it cancelled, by kind.
    /// What it looks at: the newest runs of pull requests whatever their state (asking by state
    /// alone missed a run: measured on a real repository, the list of runs "in progress" came
    /// back without one that had been running for 20 seconds), and, to the end of their lists, the
    /// pull request runs waiting and running, however far back they are. With `pushes`, also the
    /// newest push runs of the default branch and the waiting push runs. A waiting run whose branch
    /// has no open pull request is cancelled only when GitHub says every pull request of its
    /// commit from that branch is closed, at most `CLOSED_LOOKS` such questions a call.
    pub fn cancel_replaced(&self, repo: &str, pushes: bool) -> Result<crate::supersede::Cancelled, String> {
        const CLOSED_LOOKS: usize = 30;
        let _bg = background();
        let path = format!("/repos/{repo}/actions/runs?event=pull_request&per_page=100");
        // Asked anew every time: an answer remembered from a moment ago is exactly what must
        // not be used here.
        let newest: RunsPage = serde_json::from_slice(self.fresh(&path)?.body()).map_err(|e| format!("{path}: {e}"))?;
        let mut all = newest.workflow_runs;
        for status in ["queued", "in_progress"] {
            all.extend(self.list_runs(repo, status, Some("pull_request"))?);
        }
        let default_branch = if pushes { self.default_branch(repo)? } else { String::new() };
        if !default_branch.is_empty() {
            let path = format!("/repos/{repo}/actions/runs?event=push&branch={}&per_page=100", query_value(&default_branch));
            let newest: RunsPage = serde_json::from_slice(self.fresh(&path)?.body()).map_err(|e| format!("{path}: {e}"))?;
            all.extend(newest.workflow_runs);
            all.extend(self.list_runs(repo, "queued", Some("push"))?);
        }
        let mut seen = HashSet::new();
        let runs: Vec<crate::supersede::Run> = all
            .into_iter()
            .filter(|r| seen.insert(r.id))
            .map(|r| crate::supersede::Run {
                id: r.id,
                event: r.event,
                status: r.status,
                workflow_id: r.workflow_id,
                head_repo: r.head_repository.map(|h| h.full_name).unwrap_or_default(),
                head_branch: r.head_branch.unwrap_or_default(),
                head_sha: r.head_sha,
                run_number: r.run_number,
            })
            .collect();
        let pr_runs: Vec<crate::supersede::Run> = runs.iter().filter(|r| r.event != "push" && r.status != "completed").cloned().collect();
        let replaced = crate::supersede::replaced(&pr_runs);
        let push_ids = crate::supersede::replaced_pushes(&runs, &default_branch);
        let mut closed = Vec::new();
        let candidates = crate::supersede::closed_candidates(&pr_runs, &HashSet::new(), &replaced);
        if !candidates.is_empty() {
            let open = self.open_pull_heads(repo)?;
            let after = self.closed_after.lock().unwrap_or_else(|e| e.into_inner()).get(repo).copied().unwrap_or(0);
            let turn = crate::supersede::in_turn(crate::supersede::closed_candidates(&pr_runs, &open, &replaced), after, CLOSED_LOOKS);
            for run in turn {
                let pulls = self.pulls_of_commit(repo, &run.head_sha)?;
                self.closed_after.lock().unwrap_or_else(|e| e.into_inner()).insert(repo.to_string(), run.id);
                if crate::supersede::all_closed(&pulls, repo, &run.head_branch) {
                    closed.push(run.id);
                }
            }
        }
        let mut out = crate::supersede::Cancelled { seen: pr_runs.len() + runs.iter().filter(|r| r.event == "push" && r.status != "completed").count(), ..Default::default() };
        for (ids, into) in [(replaced, 0), (push_ids, 1), (closed, 2)] {
            for id in ids {
                match self.send("POST", &format!("/repos/{repo}/actions/runs/{id}/cancel"), &serde_json::json!({}))? {
                    (202, _) => [&mut out.replaced, &mut out.pushes, &mut out.closed][into].push(id),
                    // 409: it ended in the meantime.
                    (409, _) => {}
                    (code, body) => return Err(format!("cancel run {id}: {code} {}", clip(&String::from_utf8_lossy(&body)))),
                }
            }
        }
        Ok(out)
    }

    /// The default branch of `repo` (remembered with its ETag: a 304 costs no rate limit).
    fn default_branch(&self, repo: &str) -> Result<String, String> {
        let path = format!("/repos/{repo}");
        let v: serde_json::Value = serde_json::from_slice(self.get(&path)?.body()).map_err(|e| format!("{path}: {e}"))?;
        Ok(v["default_branch"].as_str().unwrap_or_default().to_string())
    }

    /// `(head repository in lower case, head branch)` of every open pull request of `repo`, to
    /// the end of the list. A list that was cut is an error: a missing pull request would make
    /// its runs look closed.
    fn open_pull_heads(&self, repo: &str) -> Result<HashSet<(String, String)>, String> {
        let first = format!("/repos/{repo}/pulls?state=open&per_page=100");
        let (heads, cut) = self.list(&first, |body| {
            let v: serde_json::Value = serde_json::from_slice(body).map_err(|e| e.to_string())?;
            Ok(v.as_array()
                .into_iter()
                .flatten()
                .map(|p| (p["head"]["repo"]["full_name"].as_str().unwrap_or_default().to_lowercase(), p["head"]["ref"].as_str().unwrap_or_default().to_string()))
                .collect::<Vec<_>>())
        })?;
        if let Some(c) = cut {
            self.cut(&format!("open pull requests of {repo}"), Some(&c));
            return Err(format!("{first}: the list of open pull requests was cut"));
        }
        Ok(heads.into_iter().collect())
    }

    /// The pull requests GitHub lists for commit `sha` of `repo`, open or closed, to the end of
    /// the list (asked with the ETag of the last answer: an unchanged list costs no rate limit and
    /// a changed one is read anew). A list that was cut is an error: the pull request of the run's
    /// branch may be on the part not read.
    fn pulls_of_commit(&self, repo: &str, sha: &str) -> Result<Vec<crate::supersede::Pull>, String> {
        let first = format!("/repos/{repo}/commits/{sha}/pulls?per_page=100");
        let (pulls, cut) = self.list(&first, |body| {
            let v: serde_json::Value = serde_json::from_slice(body).map_err(|e| e.to_string())?;
            Ok(v.as_array()
                .into_iter()
                .flatten()
                .map(|p| crate::supersede::Pull {
                    state: p["state"].as_str().unwrap_or_default().to_string(),
                    head_branch: p["head"]["ref"].as_str().unwrap_or_default().to_string(),
                    base_repo: p["base"]["repo"]["full_name"].as_str().unwrap_or_default().to_string(),
                })
                .collect::<Vec<_>>())
        })?;
        if let Some(c) = cut {
            self.cut(&format!("pull requests of commit {sha} of {repo}"), Some(&c));
            return Err(format!("{first}: the list of pull requests was cut"));
        }
        Ok(pulls)
    }
}

/// `v` written so that it stays one value of a query string (RFC 3986 unreserved bytes as they are).
fn query_value(v: &str) -> String {
    v.bytes().map(|b| if b.is_ascii_alphanumeric() || b"-._~".contains(&b) { (b as char).to_string() } else { format!("%{b:02X}") }).collect()
}

