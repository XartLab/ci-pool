//! Whether the pool runs a job at all, decided when the job starts from what the runner says
//! about it. Shared by both halves: the Linux hook and the Windows hook ask the same question.
use crate::config::Config;
use crate::sched;
use serde_json::Value;

pub fn head_repo(event: &str, payload: Option<&Value>, base: &str) -> Option<String> {
    let pick = |path: &[&str]| -> Option<String> {
        let mut v = payload?;
        for k in path {
            v = v.get(*k)?;
        }
        v.as_str().map(str::to_string)
    };
    match event {
        "pull_request" | "pull_request_target" => pick(&["pull_request", "head", "repo", "full_name"]),
        "workflow_run" => pick(&["workflow_run", "head_repository", "full_name"]),
        _ => Some(base.to_string()),
    }
}

/// Whether the job's head is another repository, or cannot be told.
fn from_fork(repo: &str, event: &str, payload: Option<&Value>) -> bool {
    !head_repo(event, payload, repo).map(|h| h.eq_ignore_ascii_case(repo)).unwrap_or(false)
}

/// Whether the job runs code from outside the repository: a pull request from a fork. The
/// supervisor decides the same from the run (`sched::who`), before it starts a runner.
pub fn outside(repo: &str, event: &str, payload: Option<&Value>) -> bool {
    event == "pull_request" && from_fork(repo, event, payload)
}

pub fn decide(cfg: &Config, repo: &str, event: &str, payload: Option<&Value>) -> Result<(), String> {
    let declared_public = cfg.public_repos.iter().any(|p| p.eq_ignore_ascii_case(repo));
    if payload.and_then(|p| p["repository"]["private"].as_bool()) == Some(false) && !declared_public {
        return Err(format!("{repo} is public but not listed in public_repos, so it would share caches with private repositories"));
    }
    let head = head_repo(event, payload, repo);
    // These events run the repository's own workflow, with its secrets, on behalf of a fork.
    // No user to run it as is right: the workflow is trusted, what it checks out is not.
    if event != "pull_request" && from_fork(repo, event, payload) {
        return Err(format!("{event} for {} runs the repository's workflow with its secrets on behalf of a fork; this pool does not run it", head.as_deref().unwrap_or("an unknown head repository")));
    }
    if sched::run_allowed(cfg, repo, event, head.as_deref(), repo) {
        return Ok(());
    }
    let fork = !head.as_deref().map(|h| h.eq_ignore_ascii_case(repo)).unwrap_or(false);
    if fork && !cfg.allow_forks {
        return Err(format!("{event} from {} is not served by this pool", head.as_deref().unwrap_or("an unknown head repository")));
    }
    Err(format!("event {event} is not allowed on public repository {repo}"))
}
