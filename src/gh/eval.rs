//! What `ci-pool eval` reads of GitHub: the runs created in a window, to the end of the list, and
//! when the first job of a run started. Judging them is `crate::cieval`.

use serde_json::Value;

use super::Gh;
use crate::cieval::Run;
use crate::util::{fmt_iso, parse_iso};

/// GitHub lists at most this many runs of one filtered list.
const LIST_CAP: u64 = 1000;

impl Gh {
    /// A client for the config at `path`, with the token of the `gh` it names.
    pub fn of_config(path: &str) -> Result<Gh, String> {
        let program = crate::config::gh_of(path);
        Ok(Gh::for_program(super::token(&program)?, &program))
    }

    /// Every run of `repo` created from `since` up to `until` (seconds since 1970, both included).
    /// A window that holds more than GitHub lists is halved until each half fits; a list shorter
    /// than GitHub's count is an error, never a shorter list.
    pub fn runs_created(&self, repo: &str, since: u64, until: u64) -> Result<Vec<Run>, String> {
        let span = format!("{}..{}", fmt_iso(since), fmt_iso(until));
        let first = format!("/repos/{repo}/actions/runs?per_page=100&created={span}");
        let mut total = 0u64;
        let (runs, cut) = self.list(&first, |body| {
            let v: Value = serde_json::from_slice(body).map_err(|e| e.to_string())?;
            total = v["total_count"].as_u64().unwrap_or(0);
            Ok(v["workflow_runs"].as_array().cloned().unwrap_or_default())
        })?;
        if total > LIST_CAP || cut.is_some() {
            if until <= since + 60 {
                return Err(format!("{span}: {total} runs in one minute, more than GitHub lists ({LIST_CAP})"));
            }
            let mid = since + (until - since) / 2;
            let mut a = self.runs_created(repo, since, mid)?;
            a.extend(self.runs_created(repo, mid + 1, until)?);
            return Ok(a);
        }
        if (runs.len() as u64) < total {
            return Err(format!("{span}: GitHub counts {total} runs and listed {}", runs.len()));
        }
        Ok(runs.iter().map(run_of).collect())
    }

    /// When the first job of run `id` started on a runner, if one did.
    pub fn first_job_start(&self, repo: &str, id: u64) -> Result<Option<u64>, String> {
        let path = format!("/repos/{repo}/actions/runs/{id}/jobs?per_page=100");
        let v: Value = serde_json::from_slice(self.get(&path)?.body()).map_err(|e| format!("{path}: {e}"))?;
        Ok(v["jobs"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|j| j["runner_name"].as_str().is_some_and(|n| !n.is_empty()))
            .filter_map(|j| j["started_at"].as_str().and_then(parse_iso))
            .min())
    }
}

fn run_of(r: &Value) -> Run {
    let s = |k: &str| r[k].as_str().unwrap_or_default().to_string();
    let ended = r["status"].as_str() == Some("completed");
    Run {
        id: r["id"].as_u64().unwrap_or(0),
        workflow: r["workflow_id"].as_u64().unwrap_or(0),
        event: s("event"),
        head_repo: r["head_repository"]["full_name"].as_str().unwrap_or_default().to_string(),
        branch: s("head_branch"),
        number: r["run_number"].as_u64().unwrap_or(0),
        ended,
        state: if ended { s("conclusion") } else { s("status") },
        created: parse_iso(r["created_at"].as_str().unwrap_or_default()).unwrap_or(0),
        updated: parse_iso(r["updated_at"].as_str().unwrap_or_default()).unwrap_or(0),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_run_record_reads_as_ended_with_its_conclusion_or_waiting_with_its_status() {
        let done = serde_json::json!({"id": 7, "workflow_id": 3, "event": "push", "head_branch": "main", "run_number": 9, "status": "completed", "conclusion": "success",
            "head_repository": {"full_name": "o/r"}, "created_at": "2026-12-17T03:00:00Z", "updated_at": "2026-12-17T03:10:00Z"});
        let r = run_of(&done);
        assert!(r.ended && r.state == "success" && r.updated - r.created == 600 && r.head_repo == "o/r");
        let waiting = serde_json::json!({"id": 8, "status": "queued", "conclusion": null});
        let w = run_of(&waiting);
        assert!(!w.ended && w.state == "queued");
    }
}
