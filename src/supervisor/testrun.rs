use super::*;
use super::rerun_plan::Flaky;
use crate::config::Tests;

/// Only a missing file means an empty policy. An unreadable policy cannot authorize a rerun.
pub(super) fn base_file<'a>(gh: &Gh, state: &'a mut TestState, repo: &str, run: &serde_json::Value) -> Result<&'a crate::flaky::repofile::RepoFile, String> {
    use crate::flaky::repofile;
    // GitHub empties a run's `pull_requests` once the pull request is closed or merged, and a job can
    // wait for a runner for hours: the run's own list is tried first, then the head commit's.
    let listed = run["pull_requests"][0]["base"]["sha"].as_str().filter(|s| crate::flaky::is_sha(s));
    let found;
    let sha = match listed {
        Some(s) => s,
        None => {
            let head = run["head_sha"].as_str().filter(|s| crate::flaky::is_sha(s)).ok_or("missing pull request base SHA")?;
            found = gh.pull_base_of_commit(repo, head, run["head_branch"].as_str().unwrap_or(""))?.ok_or("missing pull request base SHA")?;
            found.as_str()
        }
    };
    if !state.base.get(repo).is_some_and(|(s, _)| s == sha) {
        let path = format!("/repos/{repo}/contents/{}?ref={sha}", repofile::FILE);
        let file = match gh.get(&path) {
            Ok(g) => {
                let doc: serde_json::Value = serde_json::from_slice(g.body()).map_err(|e| e.to_string())?;
                let text = doc["content"].as_str().filter(|_| doc["encoding"] == "base64").ok_or("expected a base64 contents response")?;
                let bytes = crate::discover::base64(text);
                let (file, problem) = repofile::parse(&bytes, String::new());
                if let Some(e) = problem {
                    return Err(e);
                }
                file
            }
            Err(e) if e.starts_with(&format!("GET {path}: 404 ")) => repofile::RepoFile::default(),
            Err(e) => return Err(e),
        };
        state.base.insert(repo.into(), (sha.into(), file));
    }
    Ok(&state.base[repo].1)
}

/// GitHub now says which branch the run was on and whose code it ran: the results that waited
/// for that go into the history (a fork's are dropped). The run stays pending until that was
/// done, which needs the repository's default branch: without it the results keep waiting for the
/// next round, and are not judged against a branch that is not known.
pub(super) fn settle_pending(gh: &Gh, tests: &Tests, ledger: &TestLedger, state: &mut TestState, repo: &str, run_id: u64, run: &serde_json::Value) {
    let fetch = || {
        let g = gh.get(&format!("/repos/{repo}"))?;
        let v: serde_json::Value = serde_json::from_slice(g.body()).map_err(|e| e.to_string())?;
        Ok(v["default_branch"].as_str().unwrap_or("").to_string())
    };
    crate::flaky::settle_with(fetch, tests, ledger, state, repo, run_id, run);
}

/// The context a verdict on `run` needs: where it belongs, its commit, the attempt that failed,
/// and what a pull request changes (when it was asked).
pub(super) fn ctx_of(tests: &Tests, state: &TestState, repo: &str, _run_id: u64, run: &serde_json::Value, attempt: u64) -> crate::flaky::RunCtx {
    let default = state.default_branch.get(repo).map(String::as_str).unwrap_or("");
    crate::flaky::RunCtx {
        workflow: crate::flaky::workflow_of(run),
        branch: run["head_branch"].as_str().unwrap_or("").to_string(),
        class: crate::flaky::class_of(run, default, &tests.branches),
        attempt,
        sha: run["head_sha"].as_str().unwrap_or("").to_string(),
        changed: state.changed.get(&(repo.to_string(), run["head_sha"].as_str().unwrap_or("").to_string())).map(|c| c.1.clone()).unwrap_or_default(),
    }
}

/// The paths pull request `pr` changes: three pages of a hundred at most (`MAX_CHANGED` files).
pub(super) fn changed_files(gh: &Gh, repo: &str, pr: u64) -> Result<Vec<String>, String> {
    let mut out = Vec::new();
    for page in 1..=3 {
        let g = gh.get(&format!("/repos/{repo}/pulls/{pr}/files?per_page=100&page={page}"))?;
        let v: serde_json::Value = serde_json::from_slice(g.body()).map_err(|e| e.to_string())?;
        let files = v.as_array().map(Vec::as_slice).unwrap_or(&[]);
        out.extend(files.iter().filter_map(|f| f["filename"].as_str().map(str::to_string)));
        if files.len() < 100 {
            break;
        }
    }
    out.truncate(crate::flaky::MAX_CHANGED);
    Ok(out)
}

/// The pull request a run belongs to: the one GitHub lists on the run, else (a fork's run lists
/// none) the one the head commit's pull request lookup gives.
fn pull_request_of(gh: &Gh, repo: &str, run: &serde_json::Value) -> Result<u64, String> {
    if let Some(n) = run["pull_requests"][0]["number"].as_u64() {
        return Ok(n);
    }
    let sha = run["head_sha"].as_str().unwrap_or("");
    let g = gh.get(&format!("/repos/{repo}/commits/{sha}/pulls"))?;
    let v: serde_json::Value = serde_json::from_slice(g.body()).map_err(|e| e.to_string())?;
    v[0]["number"].as_u64().ok_or_else(|| "no pull request has this commit as its head".to_string())
}

/// Asks GitHub which files a pull request changes, once for each head commit, and only when it can
/// matter for a failed run or a green job with source paths. At most `FILE_READS_PER_ROUND` reads a round, three requests each. A
/// read that failed is logged and counted (`doctor` says so) and asked again next round; a wait
/// for a rate limit is just asked again. The cache of heads drops the one used longest ago.
pub(super) fn ask_changed(gh: &Gh, tests: &Tests, ledger: &TestLedger, state: &mut TestState, repo: &str, run_id: u64, run: &serde_json::Value) -> Changed {
    let key = (repo.to_string(), run["head_sha"].as_str().unwrap_or("").to_string());
    let default = state.default_branch.get(repo).map(String::as_str).unwrap_or("");
    if !tests.rerun_changed_tests || key.1.is_empty() || crate::flaky::class_of(run, default, &tests.branches) != crate::flaky::Class::Pr {
        return Changed::NotNeeded;
    }
    if let Some(e) = state.changed.get_mut(&key) {
        e.0 = now();
        return Changed::Known;
    }
    if state.file_reads >= crate::flaky::FILE_READS_PER_ROUND {
        return Changed::NotYet;
    }
    state.file_reads += 1;
    match pull_request_of(gh, repo, run).and_then(|pr| changed_files(gh, repo, pr)) {
        Ok(files) => {
            if state.changed.len() >= crate::flaky::CHANGED_MAX {
                if let Some(oldest) = state.changed.iter().min_by_key(|(_, v)| v.0).map(|(k, _)| k.clone()) {
                    state.changed.remove(&oldest);
                }
            }
            state.changed.insert(key, (now(), files));
            Changed::Known
        }
        Err(e) if crate::ratelimit::is_wait(&e) => Changed::NotYet,
        Err(e) => {
            log!("tests repo={repo} run={run_id}: changed files: {e}: the run waits and the read is asked again next round");
            ledger.edit(|l| l.fault(repo, "changed-files", &e, now()));
            Changed::NotYet
        }
    }
}

/// What `ask_changed` found: the files are known (or not needed), or the run waits for them.
#[derive(Debug, PartialEq)]
pub(super) enum Changed {
    NotNeeded,
    Known,
    NotYet,
}

/// A run waiting for its changed files is not decided for at most this many rounds or seconds; then
/// it is decided without them (`Rerun::blind`), counted as a fault and said in the comment. Fifteen
/// rounds are more than the ten a thousand failing runs need at `FILE_READS_PER_ROUND` reads each.
pub(super) const WAIT_ROUNDS: u32 = 15;
pub(super) const WAIT_SECS: u64 = 1800;

/// What the comment says of a run decided after that wait.
pub(super) const BLIND_WORDS: &str = "This run was decided without the list of changed files (GitHub did not give it in time): a failing test in a file the pull request changes was not run again for.";

/// Whether every failed job of a failed run failed only on tests the pool may run again for
/// (quarantined, known flaky, or new), read from the results the jobs left.
#[allow(clippy::too_many_arguments)]
pub(super) fn excused(tests: &Tests, state_dir: &str, ledger: &TestLedger, state: &TestState, repo: &str, run_id: u64, run: &serde_json::Value, attempt: u64, jobs: &[Option<crate::quarantine::JobResult>]) -> Flaky {
    let ctx = ctx_of(tests, state, repo, run_id, run, attempt);
    match ledger.read(|l| crate::flaky::excuse_run(tests, state_dir, l, repo, run_id, &ctx, jobs, now())) {
        Ok(crate::quarantine::Excuse::Yes { words, secs }) => Flaky::Yes { words, secs },
        Ok(crate::quarantine::Excuse::Budget(m)) => {
            log!("outcome repo={repo} run={run_id}: {m}: reported as failed");
            Flaky::No
        }
        Ok(crate::quarantine::Excuse::Broke(job)) => {
            log!("outcome repo={repo} run={run_id}: {job} failed and no test in its results is red: the job broke, not a test; not excused");
            Flaky::No
        }
        Ok(crate::quarantine::Excuse::No) => Flaky::No,
        Err(e) => {
            log!("quarantine repo={repo} run={run_id}: {e}");
            Flaky::No
        }
    }
}

/// Removes the entries whose test every tracked branch reads healthy, and says so in the log.
fn unquarantine_healthy(state_dir: &str, ledger: &TestLedger) {
    let at = now();
    let result = ledger.read(|l| crate::quarantine::Store::transaction(state_dir, |store| {
        let mut messages = Vec::new();
        for id in crate::quarantine::healthy_ids(store, l, at) {
            if let Some(e) = store.remove_id(id, at) {
                let message = format!("unquarantined {} in {}: healthy on every tracked branch", e.test, e.scope());
                store.audit(at, "ci-pool", &message);
                messages.push(message);
            }
        }
        Ok(messages)
    }));
    match result {
        Ok(messages) => for m in messages { log!("quarantine: {m}"); },
        Err(e) => ledger.edit(|l| l.fault("*", "quarantine", &e, at)),
    }
}

static CHECK_SAID: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

impl Pool {
    /// The check run `ci-pool tests` on the run's commit: green when every red test of the run is
    /// quarantined or known flaky (or none is red), red with the list otherwise. A GitHub App token
    /// is needed for a check run; with another token the pool says so once and writes a commit
    /// status of the same name instead. A repository that makes it required asks for the verdict
    /// of the tests, not the job's exit code.
    /// `covered` is set to what was said of the red tests when every one of them is quarantined or
    /// known flaky and the run is red: the run was let through (its check is green).
    pub(super) fn write_tests_check(&mut self, r: &super::reruns::Rerun, run: &serde_json::Value, passed: bool, covered: &mut Option<String>) -> Result<(), String> {
        let key = (r.repo.clone(), r.run_id);
        let sha = run["head_sha"].as_str().unwrap_or("");
        let off = self.cfg.tests.off.iter().any(|o| o.eq_ignore_ascii_case(&r.repo));
        let passed_or_known = passed || self.reruns.tests.red.contains_key(&key);
        let had = self.reruns.tests.had.contains(&key) && !off && passed_or_known;
        if sha.is_empty() {
            return Err("missing check head SHA".into());
        }
        let attempt = run["run_attempt"].as_u64().unwrap_or(1);
        let ctx = ctx_of(&self.cfg.tests, &self.reruns.tests, &r.repo, r.run_id, run, attempt);
        let jobs = self.reruns.tests.red.get(&key).map(Vec::as_slice).unwrap_or(&[]);
        let failed = run["conclusion"].as_str() != Some("success");
        let verdict = if let (false, Some(counts)) = (off, self.reruns.tests.forks.get(&key)) {
            crate::flaky::RunVerdict::Fork { failed, counts: *counts }
        } else if !had {
            crate::flaky::RunVerdict::NoResults { failed }
        } else if passed {
            crate::flaky::RunVerdict::Covered { words: String::new() }
        } else {
            self.ledger.read(|l| crate::quarantine::Store::for_attempt(&self.cfg.state_dir, r.run_id, attempt, |store| {
                crate::flaky::tests_verdict(&self.cfg.tests, store, l, &r.repo, &ctx, jobs, now())
            }))?
        };
        if let (false, crate::flaky::RunVerdict::Covered { words }) = (passed, &verdict) {
            *covered = Some(words.clone());
        }
        let budget = self.budget_words(&r.repo);
        let retried = self.passed_after_retry(&key, attempt).map(|w| format!(" Passed after a retry: {w}.")).unwrap_or_default();
        let held = if failed && r.flaky.is_none() { crate::flaky::not_run_again(&self.cfg.tests, &r.repo, &ctx, jobs) } else { Vec::new() };
        let held = if held.is_empty() { String::new() } else { format!(" Not run again for its tests: {}.", held.join("; ")) };
        let extra = format!("Attempt {attempt} of this run. {budget}{held}{}{retried}", r.flaky.as_ref().map(|(w, _)| format!(" The run was run again for: {w}.")).unwrap_or_default());
        let mut body = crate::flaky::check_body(&verdict, sha, &extra);
        let external = format!("ci-pool:{}:{}", r.repo, r.run_id);
        body["external_id"] = external.clone().into();
        let mut stored = self.reruns.tests.checks.get(&key).map(|(id, _)| *id);
        if stored.is_none() && self.reruns.tests.reconcile {
            let path = format!("/repos/{}/commits/{sha}/check-runs?check_name=ci-pool%20tests&filter=all&per_page=100", r.repo);
            #[derive(serde::Deserialize)]
            struct Page { check_runs: Vec<serde_json::Value> }
            let (checks, cut) = self.gh.list(&path, |bytes| serde_json::from_slice::<Page>(bytes).map(|p| p.check_runs).map_err(|e| format!("{path}: {e}")))?;
            if cut.is_some() { return Err(format!("{path}: incomplete checks")); }
            if let Some(check) = checks.iter().find(|c| c["external_id"] == external) {
                stored = Some(check["id"].as_u64().ok_or("missing check id")?);
            }
        }
        let new_path = format!("/repos/{}/check-runs", r.repo);
        let (mut method, mut answer) = match stored {
            Some(id) => ("PATCH", self.gh.send("PATCH", &format!("{new_path}/{id}"), &body)),
            None => ("POST", self.gh.send("POST", &new_path, &body)),
        };
        // A check run that can no longer be updated (deleted, or another app's) is written new, once.
        if let (Some(_), Ok((403 | 404, _))) = (stored, &answer) {
            self.reruns.tests.checks.remove(&key);
            (method, answer) = ("POST", self.gh.send("POST", &new_path, &body));
        }
        match answer {
            Ok((200 | 201, got)) => {
                let id = serde_json::from_slice::<serde_json::Value>(&got).map_err(|e| e.to_string()).and_then(|v| v["id"].as_u64().ok_or_else(|| "missing check id".to_string()));
                match id {
                    Ok(id) => self.reruns.tests.remember_check(key, id, now()),
                    Err(e) => {
                        self.reruns.tests.reconcile = true;
                        self.ledger.edit(|l| l.fault(&r.repo, "check-run", &e, now()));
                    }
                }
                self.reruns.tests.save(&self.cfg.state_dir)?;
                Ok(())
            }
            Ok((401 | 403 | 404, _)) if method == "POST" => {
                if !CHECK_SAID.swap(true, std::sync::atomic::Ordering::Relaxed) {
                    log!("tests repo={}: a check run needs a GitHub App token; with this token the verdict is a commit status named `ci-pool tests` (said once)", r.repo);
                }
                let state = match body["conclusion"].as_str() {
                    Some("success") => "success",
                    Some("neutral") => "success",
                    _ => "failure",
                };
                let desc: String = body["output"]["title"].as_str().unwrap_or("").chars().take(140).collect();
                match self.gh.send("POST", &format!("/repos/{}/statuses/{sha}", r.repo), &serde_json::json!({"state": state, "context": "ci-pool tests", "description": desc})) {
                    Ok((200 | 201, _)) => Ok(()),
                    Ok((s, _)) => Err(format!("status answered {s}")),
                    Err(e) if crate::ratelimit::is_wait(&e) => Err(e),
                    Err(e) => Err(format!("status: {e}")),
                }
            }
            Ok((s, _)) => Err(format!("check run answered {s}")),
            Err(e) => {
                if method == "POST" && !crate::ratelimit::is_wait(&e) { self.reruns.tests.reconcile = true; }
                Err(e)
            }
        }
    }

    /// The tests that were red on an attempt the pool ran again and are not red on `attempt` of the
    /// run, each with the attempt it passed on (`flaky::retried`); none when there is no such test.
    pub(super) fn passed_after_retry(&self, key: &(String, u64), attempt: u64) -> Option<String> {
        if attempt <= 1 {
            return None;
        }
        let now_red = self.reruns.tests.failures(key).collect();
        let (passed, more) = self.reruns.tests.retried.passed(key, attempt, &now_red);
        (!passed.is_empty()).then(|| crate::flaky::retried::words(&passed, more))
    }

    /// One sentence for a check and a comment: what the day's reruns for tests have cost against
    /// the budget.
    pub(super) fn budget_words(&self, repo: &str) -> String {
        let t = &self.cfg.tests;
        let spent = self.ledger.read(|l| l.spent_today(repo, now())) / 60;
        let cap = if t.rerun_budget_percent > 0 { format!("{} min ({}% of a typical day)", self.ledger.read(|l| l.percent_cap_secs(repo, t.rerun_budget_percent, now())) / 60, t.rerun_budget_percent) } else { format!("{} min", t.rerun_budget_mins) };
        format!("Reruns for tests today in this repository: {spent} min spent of {cap}.")
    }

    /// Writes what changed in tests' states since the last look to the event log, tells the
    /// notify address (a few per pass), and notes in the ledger that it did.
    pub(super) fn record_changes(&mut self) {
        let (cfg, at) = (&self.cfg, now());
        let changes = self.ledger.read(|l| l.transitions(&cfg.tests, at));
        if changes.is_empty() {
            return;
        }
        let (changes, events) = crate::flaky::events::fit(changes);
        match crate::flaky::events::record(&cfg.tests, &cfg.state_dir, &events, at) {
            Ok(()) => self.ledger.edit(|l| l.apply_shown(&changes)),
            Err(e) => {
                log!("tests: could not record the state change: {e}");
                self.ledger.edit(|l| l.fault("(pool)", "event-log", &e, now()));
            }
        }
    }

    /// A run of `repo` was let through by an excuse: one line in the event log. `again`: its failed
    /// jobs are run again; otherwise only its check turned green (only quarantined tests failed).
    pub(super) fn record_excuse(&self, repo: &str, run: &serde_json::Value, words: &str, again: bool) {
        let pr = run["pull_requests"][0]["number"].as_u64().unwrap_or(0);
        let e = crate::flaky::events::Event {
            at: now(),
            kind: "excuse".into(),
            repo: repo.into(),
            branch: run["head_branch"].as_str().unwrap_or("").into(),
            to: if pr > 0 { "pull_request".into() } else { "branch".into() },
            from: if words.contains("quarantined: ") { "quarantine".into() } else { String::new() },
            note: format!("run {} {}{}, only excused tests failed: {words}", run["id"].as_u64().unwrap_or(0), if pr > 0 { format!("of #{pr} ") } else { String::new() }, if again { "run again" } else { "not run again, its check ci-pool tests is green" }),
            pr,
            blocked: crate::flaky::events::quarantined_in(words),
            ..Default::default()
        };
        if let Err(err) = crate::flaky::events::record(&self.cfg.tests, &self.cfg.state_dir, &[e], now()) {
            log!("tests: could not record the excuse: {err}");
            self.ledger.edit(|l| l.fault("(pool)", "event-log", &err, now()));
        }
    }

    /// Forget settled jobs and drop quarantine entries that healed.
    pub(super) fn after_round_tests(&mut self) {
        let live: HashSet<(String, u64)> = self.reruns.list.iter().map(|r| (r.repo.clone(), r.run_id)).collect();
        // A run whose job ended on the slot's side only (GitHub has not said so yet) is not on the
        // list, and what its job left must wait for it.
        let waiting: HashSet<(String, u64)> = live.iter().cloned().chain(self.reruns.runs.values().map(|r| (r.1.clone(), r.2))).collect();
        self.reruns.tests.retain_jobs(&live);
        let at = now();
        self.reruns.tests.notes.retain(|_, (t, _, _)| at.saturating_sub(*t) < crate::flaky::NOTE_KEEP_SECS);
        self.reruns.tests.retried.forget_older_than(at, crate::flaky::retried::KEEP_SECS);
        self.reruns.tests.had.retain(|k| waiting.contains(k));
        self.reruns.tests.forks.retain(|k, _| waiting.contains(k));
        if let Err(e) = self.reruns.tests.save(&self.cfg.state_dir) {
            self.ledger.edit(|l| l.fault("(pool)", "check-run", &e, at));
        }
        self.record_changes();
        if let Err(err) = crate::flaky::events::pump(&self.cfg.tests, &self.cfg.state_dir, now()) {
            log!("tests: notification storage failed: {err}");
            self.ledger.edit(|l| l.fault("(pool)", "event-log", &err, now()));
        }
        if self.cfg.tests.unquarantine_when_healthy {
            unquarantine_healthy(&self.cfg.state_dir, &self.ledger);
        }
    }
}
