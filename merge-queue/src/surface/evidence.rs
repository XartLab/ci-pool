//! The lines a dequeued pull request's comment lists under its reason: each job (or, where its
//! jobs could not be read, each run) of the tested commit that explains it, and the required
//! checks that never reported there. Pure: `gh::explain_io` reads what it needs.
use super::Reason;
use serde_json::Value;
use std::collections::BTreeMap;

/// What a run or a job says about `reason`, if it explains it.
fn explains(reason: Reason, x: &Value) -> Option<String> {
    match reason {
        Reason::ChecksTimeout => (x["status"].as_str() != Some("completed")).then(|| "still running when the time ran out".to_string()),
        Reason::ChecksInterrupted => (x["conclusion"].as_str() == Some("cancelled")).then(|| "cancelled without an answer".to_string()),
        Reason::CiFailed | Reason::BisectionCap => match x["conclusion"].as_str() {
            Some(c @ ("failure" | "timed_out" | "startup_failure")) => Some(c.to_string()),
            _ => None,
        },
        _ => None,
    }
}

fn link(name: &str, url: Option<&str>, what: &str) -> String {
    match url {
        Some(u) => format!("[{name}]({u}): {what}"),
        None => format!("{name}: {what}"),
    }
}

/// One line per job that explains the reason, named `workflow / job`, for each run that does;
/// a run whose jobs are not in `jobs` (by run id) or name none is listed as itself. `never`: the
/// base branch's required checks that did not report on the tested commit, said for a timeout and
/// for no CI.
pub fn lines(reason: Reason, runs: &[Value], jobs: &BTreeMap<u64, Vec<Value>>, never: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    if reason == Reason::NoCi {
        out.push("no workflow ran on the test branch: check that a workflow has a `push` trigger for it".to_string());
    }
    for r in runs {
        let Some(what) = explains(reason, r) else { continue };
        let run = r["name"].as_str().unwrap_or("workflow");
        let named: Vec<String> = r["id"]
            .as_u64()
            .and_then(|id| jobs.get(&id))
            .map(|js| js.iter().filter_map(|j| explains(reason, j).map(|w| link(&format!("{run} / {}", j["name"].as_str().unwrap_or("job")), j["html_url"].as_str(), &w))).collect())
            .unwrap_or_default();
        if named.is_empty() {
            out.push(link(run, r["html_url"].as_str(), &what));
        } else {
            out.extend(named);
        }
    }
    if matches!(reason, Reason::ChecksTimeout | Reason::NoCi) {
        for c in never {
            out.push(format!("required check `{c}` never reported on the tested commit: no job of that name runs on a push to the test branch"));
        }
    }
    if reason == Reason::ChecksTimeout && out.is_empty() {
        out.push("no run was still going: the checks did not report".to_string());
    }
    out
}

/// The runs whose jobs are worth reading for `reason`: those that explain it.
pub fn worth_reading(reason: Reason, runs: &[Value]) -> Vec<u64> {
    runs.iter().filter(|r| explains(reason, r).is_some()).filter_map(|r| r["id"].as_u64()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn runs() -> Vec<Value> {
        vec![
            json!({"id": 1, "name": "build", "status": "completed", "conclusion": "failure", "html_url": "https://x/1"}),
            json!({"id": 2, "name": "lint", "status": "completed", "conclusion": "success"}),
            json!({"id": 3, "name": "slow", "status": "in_progress", "conclusion": null, "html_url": "https://x/3"}),
        ]
    }

    #[test]
    fn a_failed_run_is_named_by_its_failed_jobs_and_falls_back_to_itself() {
        let jobs = BTreeMap::from([
            (1, vec![json!({"name": "test (linux)", "conclusion": "failure", "html_url": "https://x/1/j/7"}), json!({"name": "test (mac)", "conclusion": "success"}), json!({"name": "e2e", "conclusion": "timed_out"})]),
            (3, vec![json!({"name": "bench", "status": "queued"}), json!({"name": "unit", "status": "completed", "conclusion": "success"})]),
        ]);
        assert_eq!(lines(Reason::CiFailed, &runs(), &jobs, &[]), vec!["[build / test (linux)](https://x/1/j/7): failure".to_string(), "build / e2e: timed_out".to_string()]);
        assert_eq!(lines(Reason::ChecksTimeout, &runs(), &jobs, &[]), vec!["slow / bench: still running when the time ran out".to_string()]);
        // Jobs not read: the run itself, as before.
        assert_eq!(lines(Reason::CiFailed, &runs(), &BTreeMap::new(), &[]), vec!["[build](https://x/1): failure".to_string()]);
        assert_eq!(worth_reading(Reason::CiFailed, &runs()), vec![1]);
        assert_eq!(worth_reading(Reason::ChecksTimeout, &runs()), vec![3]);
    }

    #[test]
    fn a_timeout_tells_a_required_check_that_never_reported_from_a_slow_run() {
        let never = vec!["ci / test".to_string()];
        let l = lines(Reason::ChecksTimeout, &runs(), &BTreeMap::new(), &never);
        assert_eq!(l.len(), 2);
        assert!(l[0].contains("still running") && l[1].starts_with("required check `ci / test` never reported"), "{l:?}");
        // Nothing still running, one required check missing: the missing one is the answer.
        let l = lines(Reason::ChecksTimeout, &runs()[..2], &BTreeMap::new(), &never);
        assert_eq!(l.len(), 1);
        assert!(l[0].contains("never reported"));
        assert!(lines(Reason::NoCi, &[], &BTreeMap::new(), &never)[1].contains("never reported"));
        // A failure is about what failed, not what is missing.
        assert_eq!(lines(Reason::CiFailed, &runs(), &BTreeMap::new(), &never).len(), 1);
    }
}
