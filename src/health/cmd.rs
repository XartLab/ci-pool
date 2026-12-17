//! The health issue's own commands: read the finished runs of the served repositories (memoised by run) and post or update the issue.

use super::*;
use crate::config::Config;
use crate::gh::{self, Gh};
use crate::util::{fmt_iso, now, parse_iso};

fn json(gh: &Gh, path: &str) -> Result<Value, String> {
    serde_json::from_slice(gh.get(path)?.body()).map_err(|e| format!("GET {path}: {e}"))
}

/// A finished run as the list of runs names it: `stamp` changes when the run is run again.
pub struct RunRef {
    pub id: u64,
    pub stamp: String,
}

/// The jobs read of finished runs, by repository and run, with the stamp they were read at.
/// A finished run's jobs do not change unless it is run again, and that changes its stamp, so
/// a run seen before costs no request: a refresh that finds the same 30 runs in a repository
/// asks once (the list) instead of 31 times. Bounded: the runs read first are forgotten first.
pub struct Memo(gh::Fifo<(String, u64), (String, Vec<JobT>)>);

/// How many runs `Memo` holds jobs of.
pub const MEMO_RUNS: usize = 6000;

impl Memo {
    pub fn new(cap: usize) -> Memo {
        Memo(gh::Fifo::new(cap))
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.0.len()
    }
}

/// Jobs of the last finished runs of `repos`: `list` gives a repository's runs, `jobs` one
/// run's jobs, asked only for a run the memo does not hold at its stamp.
pub fn collect_with(repos: &[String], memo: &mut Memo, mut list: impl FnMut(&str) -> Result<Vec<RunRef>, String>, mut jobs: impl FnMut(&str, u64) -> Result<Vec<JobT>, String>) -> (Vec<JobT>, Vec<String>) {
    let (mut out, mut errs) = (Vec::new(), Vec::new());
    for repo in repos {
        let runs = match list(repo) {
            Ok(v) => v,
            Err(e) => {
                errs.push(e);
                continue;
            }
        };
        for r in runs {
            let key = (repo.clone(), r.id);
            if let Some((_, seen)) = memo.0.get(&key).filter(|(stamp, _)| *stamp == r.stamp) {
                out.extend(seen.iter().cloned());
                continue;
            }
            match jobs(repo, r.id) {
                Ok(js) => {
                    out.extend(js.iter().cloned());
                    memo.0.put(key, (r.stamp, js));
                }
                Err(e) => errs.push(e),
            }
        }
    }
    (out, errs)
}

/// Jobs of the last `runs` completed workflow runs of every configured repository.
pub fn collect(cfg: &Config, gh: &Gh, runs: usize, memo: &mut Memo) -> (Vec<JobT>, Vec<String>) {
    collect_with(
        &cfg.repos,
        memo,
        |repo| {
            let list = json(gh, &format!("/repos/{repo}/actions/runs?status=completed&per_page={}", runs.min(100)))?;
            Ok(list["workflow_runs"].as_array().map(Vec::as_slice).unwrap_or(&[]).iter().filter_map(|r| Some(RunRef { id: r["id"].as_u64()?, stamp: format!("{}#{}", r["updated_at"].as_str().unwrap_or(""), r["run_attempt"].as_u64().unwrap_or(1)) })).collect())
        },
        |repo, id| {
            // A matrix of more than 100 jobs is on more than one page: all of them are read.
            let (jobs, cut) = gh.list(&format!("/repos/{repo}/actions/runs/{id}/jobs?per_page=100"), |b| Ok(serde_json::from_slice::<Value>(b).map_err(|e| e.to_string())?["jobs"].as_array().cloned().unwrap_or_default()))?;
            gh.cut(&format!("jobs of runs of {repo}"), cut.as_ref());
            Ok(parse_jobs(repo, &serde_json::json!({ "jobs": jobs })))
        },
    )
}

#[derive(serde::Serialize, serde::Deserialize, Default)]
struct Posted {
    issue: u64,
    keys: Vec<String>,
    /// What needed a person at the last report, by key: said once when it appears and
    /// once when it is gone.
    #[serde(default)]
    needs: BTreeMap<String, String>,
}

/// What needs a person right now, from the status the supervisor last wrote.
pub fn needs_now(cfg: &Config) -> Vec<Need> {
    std::fs::read(format!("{}/status.json", cfg.state_dir)).ok().and_then(|b| serde_json::from_slice::<Value>(&b).ok()).map(|v| needs(&v)).unwrap_or_default()
}

/// Whether an issue of the repository is the health issue: its body carries the marker (or,
/// for one written before there was a marker, its title is the title), and it is no pull request.
fn is_health_issue(i: &Value) -> bool {
    i["pull_request"].is_null() && (i["body"].as_str().is_some_and(|b| b.contains(MARKER)) || i["title"].as_str() == Some(TITLE))
}

/// The health issue among all the issues of a repository, newest-updated first, to the end of
/// the list: a pool whose state file was lost finds its issue again instead of making a
/// second one, however many issues were touched since. A list that could not be read to the
/// end proves nothing, so it is an error and no issue is created.
pub fn find_in(mut fetch: impl FnMut(Option<&str>) -> Result<gh::Page<Value>, String>) -> Result<Option<u64>, String> {
    let mut found = None;
    let w = gh::walk(gh::PAGE_BOUND, |cursor| {
        let page = fetch(cursor)?;
        found = page.items.iter().find(|i| is_health_issue(i)).and_then(|i| i["number"].as_u64());
        Ok(gh::Page { items: Vec::<Value>::new(), next: page.next.filter(|_| found.is_none()) })
    })?;
    match (found, w.cut) {
        (Some(n), _) => Ok(Some(n)),
        (None, None) => Ok(None),
        (None, Some(cut)) => Err(format!("the issues were not read to the end ({}): a second health issue is not created on that", cut.words("issues"))),
    }
}

fn find_issue(gh: &Gh, repo: &str) -> Result<Option<u64>, String> {
    let first = format!("/repos/{repo}/issues?state=all&per_page=100&sort=updated");
    find_in(|cursor| {
        let (got, next) = gh.get_page(cursor.unwrap_or(&first))?;
        let items = serde_json::from_slice::<Value>(got.body()).map_err(|e| format!("{first}: {e}"))?.as_array().cloned().unwrap_or_default();
        Ok(gh::Page { items, next: next.path()? })
    })
}

/// Keep the one issue current; comment only when a finding appears that was not there before.
fn publish(cfg: &Config, gh: &Gh, repo: &str, body: &str, findings: &[Finding], needs: &[Need]) -> Result<String, String> {
    let state = format!("{}/health.json", cfg.state_dir);
    let mut posted: Posted = std::fs::read(&state).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
    if posted.issue == 0 {
        posted.issue = find_issue(gh, repo)?.unwrap_or(0);
    }
    let ok = |what: &str, (status, raw): (u16, Vec<u8>)| -> Result<Value, String> {
        if !(200..300).contains(&status) {
            return Err(format!("{what}: {status} {}", String::from_utf8_lossy(&raw).chars().take(200).collect::<String>()));
        }
        serde_json::from_slice(&raw).map_err(|e| format!("{what}: {e}"))
    };
    let created = posted.issue == 0;
    if created {
        let v = ok("create issue", gh.send("POST", &format!("/repos/{repo}/issues"), &serde_json::json!({"title": TITLE, "body": body}))?)?;
        posted.issue = v["number"].as_u64().ok_or("create issue: no number")?;
    }
    if !created || needs.is_empty() {
        ok("update issue", gh.send("PATCH", &format!("/repos/{repo}/issues/{}", posted.issue), &serde_json::json!({"body": body, "state": issue_state(needs)}))?)?;
    }
    let new = fresh(&posted.keys, findings);
    if !created && !new.is_empty() {
        let mut c = String::from("新出现的问题：\n\n");
        for f in &new {
            c.push_str(&format!("- **{}** `{}`：{}，每次 {} 秒，每周约 {} 分钟。{}\n", f.repo, f.group, f.what, f.secs, f.weekly_min, f.fix));
        }
        ok("comment", gh.send("POST", &format!("/repos/{repo}/issues/{}/comments", posted.issue), &serde_json::json!({"body": c}))?)?;
    }
    let (opened, closed) = need_changes(&posted.needs, needs);
    if !opened.is_empty() || !closed.is_empty() {
        let mut c = String::new();
        if !opened.is_empty() {
            c.push_str("需要人处理：\n\n");
            for n in &opened {
                c.push_str(&format!("- **{}** 怎么办：{}\n", n.what, n.fix));
            }
        }
        if !closed.is_empty() {
            c.push_str("\n已经好了，不用再管：\n\n");
            for what in &closed {
                c.push_str(&format!("- ~~{what}~~\n"));
            }
        }
        ok("comment", gh.send("POST", &format!("/repos/{repo}/issues/{}/comments", posted.issue), &serde_json::json!({"body": c.trim_start()}))?)?;
    }
    posted.needs = needs.iter().map(|n| (n.key.clone(), n.what.clone())).collect();
    let note = format!("{} {repo}#{} ({} findings, {} new; {} need a person, {} new, {} gone)", if created { "created" } else { "updated" }, posted.issue, findings.len(), new.len(), needs.len(), opened.len(), closed.len());
    posted.keys = findings.iter().map(|f| f.key.clone()).collect();
    let _ = std::fs::create_dir_all(&cfg.state_dir);
    crate::util::write_atomic(&state, &serde_json::to_vec(&posted).unwrap_or_default()).map_err(|e| format!("write {state}: {e}"))?;
    Ok(note)
}

/// Collect, analyse and publish in one go: what the supervisor runs on its timer.
pub fn refresh(cfg: &Config, gh: &Gh, runs: usize, memo: &mut Memo) -> Result<String, String> {
    let repo = cfg.health_repo.clone().ok_or("health_repo is not set")?;
    let (jobs, errs) = collect(cfg, gh, runs, memo);
    let needs = needs_now(cfg);
    // With nothing to look at there is still one thing to say: that what needed a person
    // last time no longer does.
    let had: Posted = std::fs::read(format!("{}/health.json", cfg.state_dir)).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
    if jobs.is_empty() && needs.is_empty() && had.needs.is_empty() {
        return Err(format!("no finished jobs to look at ({} read errors)", errs.len()));
    }
    let findings = analyse(&jobs);
    publish(cfg, gh, &repo, &render(&jobs, &findings, &needs, &fmt_iso(now())), &findings, &needs)
}

/// Everything `report` knows: the jobs looked at, what could not be read, the findings, what
/// needs a person, and the text of the report.
pub struct Gathered {
    pub jobs: Vec<JobT>,
    pub errors: Vec<String>,
    pub findings: Vec<Finding>,
    pub needs: Vec<Need>,
    pub body: String,
}

/// Read GitHub's job records and analyse them. Posts nothing.
pub fn gather(cfg: &Config, gh: &Gh, runs: usize) -> Gathered {
    let (jobs, errors) = collect(cfg, gh, runs, &mut Memo::new(MEMO_RUNS));
    let findings = analyse(&jobs);
    let needs = needs_now(cfg);
    let mut body = render(&jobs, &findings, &needs, &fmt_iso(now()));
    let ledger = crate::flaky::Ledger::load(&cfg.state_dir);
    body.push_str(&crate::flaky::section(&ledger));
    body.push_str(&crate::flaky::health_section(&ledger, crate::util::now()));
    body.push_str(&crate::flaky::events::section(&cfg.state_dir));
    Gathered { jobs, errors, findings, needs, body }
}

/// `ci-pool report [--config FILE] [--runs N] [--post]`: print the report; with --post also
/// keep the health issue in `health_repo` current.
pub fn report(config: &str, runs: usize, post: bool) -> i32 {
    let gh = match Gh::of_config(config) {
        Ok(g) => g,
        Err(e) => {
            eprintln!("{e}");
            return 3;
        }
    };
    let cfg = match crate::settings::load_full(config, &gh) {
        Ok((c, _)) => c,
        Err(e) => {
            eprintln!("{e}");
            return 2;
        }
    };
    let g = gather(&cfg, &gh, runs);
    for e in &g.errors {
        eprintln!("report: {e}");
    }
    let (jobs, findings, needs, body) = (&g.jobs, &g.findings, &g.needs, &g.body);
    println!("{body}");
    if post {
        let Some(repo) = cfg.health_repo.clone() else {
            eprintln!("report: set health_repo = \"owner/name\" in the config to post");
            return 2;
        };
        match publish(&cfg, &gh, &repo, body, findings, needs) {
            Ok(n) => eprintln!("report: {n}"),
            Err(e) => {
                eprintln!("report: {e}");
                return 1;
            }
        }
    }
    i32::from(jobs.is_empty())
}

/// `ci-pool eval OWNER/NAME`: one score for whether the CI of a repository works, from its runs of
/// the last `hours` and the pool's log (`crate::cieval` says what is counted). Reads only.
pub fn eval(config: &str, repo: &str, hours: f64, grace_min: u64, log: Option<&str>, json: bool) -> i32 {
    let gh = match Gh::of_config(config) {
        Ok(g) => g,
        Err(e) => {
            eprintln!("{e}");
            return 3;
        }
    };
    let (at, grace) = (now(), grace_min * 60);
    let since = at.saturating_sub((hours * 3600.0) as u64);
    let runs = match gh.runs_created(repo, since, at) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("eval: {e}: not evaluated");
            return 1;
        }
    };
    let (need, _) = crate::cieval::needed(&runs);
    let mut starts = std::collections::HashMap::new();
    for r in crate::cieval::judged(&need, at, grace) {
        match gh.first_job_start(repo, r.id) {
            Ok(Some(t)) => {
                starts.insert(r.id, t);
            }
            Ok(None) => {}
            Err(e) => {
                eprintln!("eval: {e}: not evaluated");
                return 1;
            }
        }
    }
    let path = match log {
        Some(p) => Some(p.to_string()),
        None => crate::config::load(config).and_then(|c| crate::settings::settle(c, config)).ok().map(|c| c.marker_path("ci-pool.log")).filter(|p| std::path::Path::new(p).exists()),
    };
    let times = match path.as_deref().map(|p| log_times(p, since)) {
        Some(Err(e)) => {
            eprintln!("eval: {e}");
            return 1;
        }
        Some(Ok(t)) => Some(t),
        None => None,
    };
    let e = crate::cieval::evaluate(repo, &runs, &starts, times.as_ref(), since, at, grace);
    if json {
        println!("{}", serde_json::to_string_pretty(&e).unwrap_or_default());
    } else {
        print!("{}", crate::cieval::text(&e, fmt_iso));
    }
    0
}

/// How many rotated files the log keeps beside it (`ci-pool.log.1` to `.3`, `crate::log`).
const LOG_KEPT: u32 = 3;

/// The times of the lines of the log at `path` and of its rotated files.
fn log_times(path: &str, since: u64) -> Result<crate::cieval::LogTimes, String> {
    let mut t = crate::cieval::LogTimes::default();
    let mut read_any = false;
    for i in (0..=LOG_KEPT).rev() {
        let p = if i == 0 { path.to_string() } else { format!("{path}.{i}") };
        let text = match std::fs::read(&p) {
            Ok(b) => String::from_utf8_lossy(&b).into_owned(),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(format!("{p}: {e}")),
        };
        read_any = true;
        t.rotated_away |= i == LOG_KEPT;
        for line in text.lines() {
            if let Some(at) = line.get(..20).and_then(parse_iso) {
                t.first = Some(t.first.map_or(at, |f| f.min(at)));
                if at >= since {
                    t.times.push(at);
                }
            }
        }
    }
    if !read_any {
        return Err(format!("{path}: no such log"));
    }
    Ok(t)
}
