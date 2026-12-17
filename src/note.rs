//! The one comment the pool keeps on a pull request, edited in place.
//!
//! It says what a person needs and nothing else: all passed, or what failed and where, or
//! that a person has to look. What the pool handled by itself is listed below. The same
//! comment carries the facts as JSON for an agent; the list of handled events lives there,
//! so the pool keeps no record of its own.

use serde_json::{json, Value};

pub const MARK: &str = "<!-- ci-pool -->";
const DATA: &str = "<!-- ci-pool:data ";
/// Handled events kept in the comment; older ones fall off.
const HANDLED_MAX: usize = 8;

#[derive(Clone, Debug, PartialEq)]
pub struct Failed {
    pub job: String,
    pub step: String,
    pub cause: String,
    pub line: String,
}

#[derive(Clone, Debug, PartialEq)]
pub enum State {
    Passed,
    /// The change failed: its author acts.
    Red,
    /// The pool ran it again.
    Again,
    /// Running again did not help.
    Person { why: String, attempts: u64 },
    /// Every red test is quarantined or known flaky: not the change's fault, and the pool runs
    /// the failed jobs again. `tests` says which and why, in words.
    Flaky { tests: String, again: bool },
    /// The pool stopped watching the run: it could not be asked about it for too long.
    Unwatched { why: String },
}

/// The handled events an earlier version of the comment recorded.
pub fn handled_of(body: &str) -> Vec<String> {
    let Some(at) = body.find(DATA) else { return Vec::new() };
    let rest = &body[at + DATA.len()..];
    let text = rest.split(" -->").next().unwrap_or("");
    serde_json::from_str::<Value>(text).ok().and_then(|v| v["handled"].as_array().map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect())).unwrap_or_default()
}

pub fn render(state: &State, run_url: &str, failed: &[Failed], handled: &[String]) -> String {
    render_with(state, run_url, failed, handled, &[])
}

/// `unstable`: tests new in this pull request that passed and failed on one commit. They are
/// called out whatever the state: a run that passed on the second try needs the warning most.
pub fn render_with(state: &State, run_url: &str, failed: &[Failed], handled: &[String], unstable: &[String]) -> String {
    use crate::flaky::events::{field, inert};
    let text = |s: &str| inert(field(s));
    let handled: Vec<&String> = handled.iter().rev().take(HANDLED_MAX).rev().collect();
    let mut s = format!("{MARK}\n");
    match state {
        State::Passed => s.push_str("**ci-pool** · all checks passed\n"),
        State::Again if failed.is_empty() => s.push_str("**ci-pool** · a job failed because of the machine, not the change · running it again, nobody needs to act\n"),
        State::Again => s.push_str("**ci-pool** · a job failed because of the machine · the failed jobs are running again; what failed in this attempt is below\n"),
        State::Red => s.push_str(&format!("**ci-pool** · {} failed · for the author of the change\n", count(failed.len()))),
        State::Person { why, attempts } => s.push_str(&format!("**ci-pool** · needs a person\n\nRan {attempts} times and still failed; running again will not help.\nReason: {why}.\n")),
        State::Flaky { tests, again: true } => s.push_str(&format!("**ci-pool** · failed on flaky tests, not on the change · the failed jobs are running again, nobody needs to act\n\nEvery red test is quarantined, known flaky or new ({}).\n", inert(tests))),
        State::Flaky { tests, again: false } => s.push_str(&format!("**ci-pool** · failed on flaky tests, not on the change · it was run again and failed on them again\n\nEvery red test is quarantined, known flaky or new ({}). The failure is theirs; a maintainer may merge over it.\n", inert(tests))),
        State::Unwatched { why } => s.push_str(&format!("**ci-pool** · stopped watching this run\n\n{why}. Look at [the run]({run_url}) itself.\n")),
    }
    if !unstable.is_empty() {
        let names: Vec<String> = unstable.iter().take(5).map(|t| format!("`{}`", text(t))).collect();
        s.push_str(&format!("\n⚠ New in this pull request and unstable: {}{} passed and failed on the same commit. Fix them before they land; once on the default branch they will fail other people's runs.\n", names.join(", "), if unstable.len() > 5 { format!(" and {} more", unstable.len() - 5) } else { String::new() }));
    }
    for f in failed {
        s.push_str(&format!("\n✗ **{}** · step `{}`\n", text(&f.job), text(&f.step)));
        if !f.line.is_empty() {
            s.push_str(&format!("```\n{}\n```\n", text(&f.line)));
        }
        if !f.cause.is_empty() {
            s.push_str(&format!("{}\n", text(&f.cause)));
        }
    }
    if !failed.is_empty() {
        s.push_str(&format!("\n[The run]({run_url})\n"));
    }
    if !handled.is_empty() {
        s.push_str("\nHandled by the pool:\n");
        for h in &handled {
            // Old event text may contain an arrow. There is no opening tag in the rendered line.
            s.push_str(&format!("- {}\n", inert(h).replace("--＞", "-->")));
        }
    }
    let state_word = match state {
        State::Passed => "passed",
        State::Again => "again",
        State::Red => "red",
        State::Person { .. } => "person",
        State::Flaky { .. } => "flaky",
        State::Unwatched { .. } => "unwatched",
    };
    let unstable: Vec<_> = unstable.iter().map(|t| field(t)).collect();
    let data = json!({"state": state_word, "run": run_url, "unstable_new_tests": unstable, "failed": failed.iter().map(|f| json!({"job": field(&f.job), "step": field(&f.step), "cause": field(&f.cause), "line": field(&f.line)})).collect::<Vec<_>>(), "handled": handled});
    // "--" would end the HTML comment early.
    let encoded = data.to_string().replace("--", "\\u002d\\u002d").replace('@', "\\u0040").replace('`', "\\u0060").replace('<', "\\u003c").replace('>', "\\u003e");
    s.push_str(&format!("\n{DATA}{encoded} -->\n"));
    s
}

fn count(n: usize) -> String {
    if n == 1 { "1 job".into() } else { format!("{n} jobs") }
}

fn step_of(job: &Value) -> Option<String> {
    job["steps"].as_array().and_then(|s| s.iter().find(|s| s["conclusion"].as_str() == Some("failure"))).and_then(|s| s["name"].as_str()).map(str::to_string)
}

/// What to say about one failed job, from GitHub's record of it, its log, and the annotations
/// of its check run. A job with no failed step never got to the change's own code: the runner
/// could not start it, and the first annotation says why.
pub fn failed_of(job: &Value, log: Option<&str>, annotations: &[String]) -> Failed {
    let name = job["name"].as_str().unwrap_or("?").to_string();
    if job["runner_name"].as_str().unwrap_or("").is_empty() {
        return Failed { job: name, step: "never started".into(), cause: "no runner took the job".into(), line: String::new() };
    }
    match step_of(job) {
        Some(step) => {
            let v = log.map(crate::diagnose::classify);
            let (cause, line) = v.map(|v| (v.cause, v.line)).unwrap_or_default();
            Failed { job: name, step, cause, line }
        }
        None => Failed {
            job: name,
            step: "before the first step".into(),
            cause: "the runner could not start the job: a fault of the pool or the machine, not of the change".into(),
            line: annotations.iter().flat_map(|a| a.lines()).map(str::trim).find(|l| !l.is_empty()).unwrap_or("").chars().take(240).collect(),
        },
    }
}

fn marked(c: &Value) -> bool {
    c["body"].as_str().is_some_and(|b| b.contains(MARK))
}

/// The pool's comment among a pull request's comments, however many there are: the pages are
/// read in turn until one holds it. Not finding it on a list that was read to its end means
/// there is none; a list that could not be read to its end says nothing, and the caller must
/// not write a second comment on that.
pub fn find_marked(mut fetch: impl FnMut(Option<&str>) -> Result<crate::paging::Page<Value>, String>) -> Result<Option<Value>, String> {
    let mut found = None;
    let w = crate::paging::walk(crate::paging::PAGE_BOUND, |cursor| {
        let page = fetch(cursor)?;
        found = page.items.iter().find(|c| marked(c)).cloned();
        Ok(crate::paging::Page { items: Vec::<Value>::new(), next: page.next.filter(|_| found.is_none()) })
    })?;
    match (found, w.cut) {
        (Some(c), _) => Ok(Some(c)),
        (None, None) => Ok(None),
        (None, Some(cut)) => Err(format!("comments: {}; a second comment of the pool is not written on a list that was not read through", cut.words("not read to the end"))),
    }
}

/// Posting a note is tried again, for a step that did not happen, this many rounds.
pub const SAY_TRIES: u32 = 10;

/// What a note that did not get written leaves: `Some(tries so far)` while it stays owed, `None`
/// when it was written or is given up. An error is not an answer: a note that could not be
/// written is tried again, not taken for one with nothing to say. A wait for a rate limit is not
/// the note's fault and is not counted.
pub fn still_owed(tries: u32, said: &Result<String, String>) -> Option<u32> {
    match said {
        Ok(_) => None,
        Err(e) if crate::ratelimit::is_wait(e) => Some(tries),
        Err(_) if tries + 1 >= SAY_TRIES => None,
        Err(_) => Some(tries + 1),
    }
}

/// Whether a failed job of the run broke on what a slot kept of an earlier job, from the run's
/// jobs and `log_of` (the log of a job). A log that could not be read leaves the question open
/// unless another log already answers yes: it is an error, never a "no".
pub fn kept_state_answer(jobs: &Value, mut log_of: impl FnMut(u64) -> Result<String, String>) -> Result<bool, String> {
    let mut unread = None;
    for j in jobs["jobs"].as_array().map(Vec::as_slice).unwrap_or(&[]).iter().filter(|j| j["conclusion"].as_str() == Some("failure") && step_of(j).is_some()).take(6) {
        let Some(id) = j["id"].as_u64() else { continue };
        match log_of(id) {
            Ok(l) if crate::diagnose::from_kept_state(&crate::diagnose::classify(&l)) => return Ok(true),
            Ok(_) => {}
            Err(e) => unread = Some(e),
        }
    }
    match unread {
        Some(e) => Err(format!("a log could not be read: {e}")),
        None => Ok(false),
    }
}

#[cfg(windows)]
pub mod net {
    use super::*;
    use crate::gh::Gh;

    fn get(gh: &Gh, path: &str) -> Result<Value, String> {
        serde_json::from_slice(gh.get(path)?.body()).map_err(|e| format!("{path}: {e}"))
    }

    /// The pool's comment on pull request `pr`, if it has one.
    fn pool_comment(gh: &Gh, repo: &str, pr: u64) -> Result<Option<Value>, String> {
        let first = format!("/repos/{repo}/issues/{pr}/comments?per_page=100");
        find_marked(|cursor| {
            let (got, next) = gh.get_page(cursor.unwrap_or(&first))?;
            let items = serde_json::from_slice::<Value>(got.body()).map_err(|e| format!("{first}: {e}"))?.as_array().cloned().unwrap_or_default();
            Ok(crate::paging::Page { items, next: next.path()? })
        })
    }

    /// `explain`: the model module's settings when it is on for this repository.
    /// `look`: the tool a sentence names may be run and what it found added. Its lines name
    /// places on this machine, so that is for a comment only people of the repository read.
    /// Which jobs failed, and why. The list of jobs not being readable is an error (a note with no
    /// failed job in it would say something that is not so), and so is a wait for a limit in the
    /// middle of it; a log that is not there (expired, or 404) is only a log missing.
    fn failed_jobs(gh: &Gh, repo: &str, run_id: u64, explain: Option<&crate::config::Explain>, look: bool) -> Result<Vec<Failed>, String> {
        let asked = std::cell::Cell::new(0usize);
        let jobs = get(gh, &format!("/repos/{repo}/actions/runs/{run_id}/jobs?filter=latest&per_page=100"))?;
        let list = jobs["jobs"].as_array().map(Vec::as_slice).unwrap_or(&[]);
        let waited = std::cell::RefCell::new(None::<String>);
        let waits = |e: String| {
            if crate::ratelimit::is_wait(&e) {
                *waited.borrow_mut() = Some(e);
            }
        };
        let failed: Vec<Failed> = list.iter()
            .filter(|j| j["conclusion"].as_str() == Some("failure"))
            .take(6)
            .map(|j| {
                let id = j["id"].as_u64();
                let log = id.and_then(|id| gh.get(&format!("/repos/{repo}/actions/jobs/{id}/logs")).map_err(waits).ok()).map(|g| String::from_utf8_lossy(g.body()).into_owned());
                // A job that died before its first step has no log; what GitHub knows about it
                // is in the annotations of its check run.
                let notes: Vec<String> = if step_of(j).is_none() {
                    id.and_then(|id| get(gh, &format!("/repos/{repo}/check-runs/{id}/annotations")).map_err(waits).ok()).and_then(|v| v.as_array().map(|a| a.iter().filter_map(|x| x["message"].as_str().map(str::to_string)).collect())).unwrap_or_default()
                } else {
                    Vec::new()
                };
                let mut f = failed_of(j, log.as_deref(), &notes);
                // A failure the rules could not name gets a model's sentence, when one comes.
                if let (Some(cfg), Some(log)) = (explain, log.as_deref()) {
                    if step_of(j).is_some() && crate::explain::wants(&crate::diagnose::classify(log)) && asked.get() < crate::explain::ASKS_PER_COMMENT {
                        asked.set(asked.get() + 1);
                        match crate::explain::net::ask(cfg, log) {
                            Ok(said) => f.cause = format!("{}\n{}", f.cause, crate::explain::line(&cfg.model, &if look { crate::explain::net::look(said) } else { said })),
                            Err(e) => crate::log!("explain repo={repo} run={run_id} job={}: no sentence: {e}", f.job),
                        }
                    }
                }
                f
            })
            .collect();
        match waited.into_inner() {
            Some(e) => Err(e),
            None => Ok(failed),
        }
    }

    /// Whether a failed job of the run broke on what a slot kept of an earlier job: its log
    /// ends in one of the failures the rules name that way. Reads only.
    pub fn broke_on_kept_state(gh: &Gh, repo: &str, run_id: u64) -> Result<bool, String> {
        let jobs = get(gh, &format!("/repos/{repo}/actions/runs/{run_id}/jobs?filter=latest&per_page=100"))?;
        kept_state_answer(&jobs, |id| gh.get(&format!("/repos/{repo}/actions/jobs/{id}/logs")).map(|g| String::from_utf8_lossy(g.body()).into_owned()))
    }

    /// `ci-pool note <owner/name> <run id>`: prints the comment the pool would keep on the
    /// pull request for that run. Writes nothing.
    pub fn cmd(config: &str, repo: String, run_id: u64) -> i32 {
        let (Some(repo), run_id) = (Some(&repo).filter(|x| x.matches('/').count() == 1), run_id) else {
            eprintln!("usage: ci-pool note <owner/name> <run id>");
            return 2;
        };
        let program = crate::config::gh_of(config);
        let out = crate::gh::token(&program).map(|t| Gh::for_program(t, &program)).and_then(|gh| {
            let run = get(&gh, &format!("/repos/{repo}/actions/runs/{run_id}"))?;
            let state = if run["conclusion"].as_str() == Some("success") { State::Passed } else { State::Red };
            let cfg = crate::settings::load_cfg(config).ok();
            let explain = cfg.as_ref().map(|c| &c.explain).filter(|e| crate::explain::on(e, repo));
            let failed = if state == State::Red { failed_jobs(&gh, repo, run_id, explain, run["repository"]["private"].as_bool() == Some(true))? } else { Vec::new() };
            Ok(render(&state, run["html_url"].as_str().unwrap_or(""), &failed, &[]))
        });
        match out {
            Ok(s) => {
                println!("{s}");
                0
            }
            Err(e) => {
                eprintln!("note: {e}");
                1
            }
        }
    }

    /// Writes the comment on every pull request of the run. `event` is added to the handled
    /// list. A passed run only updates a comment that is already there.
    pub fn post(gh: &Gh, repo: &str, run: &Value, state: &State, event: Option<String>, explain: Option<&crate::config::Explain>, unstable: &[String]) -> Result<String, String> {
        let run_id = run["id"].as_u64().unwrap_or(0);
        let mut prs: Vec<u64> = run["pull_requests"].as_array().map(|a| a.iter().filter_map(|p| p["number"].as_u64()).collect()).unwrap_or_default();
        if prs.is_empty() {
            if let Some(sha) = run["head_sha"].as_str() {
                // The commit not being there (404) says there is no pull request; any other error says nothing.
                match get(gh, &format!("/repos/{repo}/commits/{sha}/pulls")) {
                    Ok(v) => prs = v.as_array().map(|a| a.iter().filter(|p| p["state"].as_str() == Some("open")).filter_map(|p| p["number"].as_u64()).collect()).unwrap_or_default(),
                    Err(e) if e.contains(": 404") => {}
                    Err(e) => return Err(e),
                }
            }
        }
        // Also when the run is run again: a job of it may have failed for the change, and
        // its author should see that now, not after the next attempt.
        let failed = if !matches!(state, State::Passed | State::Unwatched { .. }) { failed_jobs(gh, repo, run_id, explain, run["repository"]["private"].as_bool() == Some(true))? } else { Vec::new() };
        let mut out = Vec::new();
        for pr in prs {
            let old = pool_comment(gh, repo, pr)?;
            let old = old.as_ref();
            if old.is_none() && *state == State::Passed && unstable.is_empty() && event.is_none() {
                continue;
            }
            let mut handled = old.and_then(|c| c["body"].as_str()).map(handled_of).unwrap_or_default();
            handled.extend(event.clone());
            let body = json!({"body": render_with(state, run["html_url"].as_str().unwrap_or(""), &failed, &handled, unstable)});
            let (method, path) = match old.and_then(|c| c["id"].as_u64()) {
                Some(id) => ("PATCH", format!("/repos/{repo}/issues/comments/{id}")),
                None => ("POST", format!("/repos/{repo}/issues/{pr}/comments")),
            };
            let (code, _) = gh.send(method, &path, &body)?;
            if !(200..300).contains(&code) {
                return Err(format!("{method} {path}: {code}"));
            }
            out.push(format!("#{pr}:{code}"));
        }
        Ok(out.join(" "))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_job_that_died_before_its_first_step_is_not_blamed_on_the_change() {
        let died = json!({"name": "test", "runner_name": "cp-1", "conclusion": "failure", "steps": []});
        let f = failed_of(&died, None, &["System.UnauthorizedAccessException: Access to the path '/ci/c/tool' is denied.\n ---> more".to_string()]);
        assert_eq!((f.step.as_str(), f.line.as_str()), ("before the first step", "System.UnauthorizedAccessException: Access to the path '/ci/c/tool' is denied."));
        assert!(f.cause.contains("not of the change"));
        let waited = json!({"name": "test", "runner_name": "", "steps": []});
        assert_eq!(failed_of(&waited, None, &[]).step, "never started");
        let ran = json!({"name": "test", "runner_name": "cp-1", "steps": [{"name": "Checkout", "conclusion": "success"}, {"name": "cargo test", "conclusion": "failure"}]});
        assert_eq!(failed_of(&ran, None, &[]).step, "cargo test");
    }

    #[test]
    fn a_red_comment_names_the_job_the_step_and_the_line() {
        let f = vec![Failed { job: "test / unit".into(), step: "cargo test".into(), cause: "Rust tests failed".into(), line: "test result: FAILED. 9 passed; 1 failed".into() }];
        let s = render(&State::Red, "https://x/run/1", &f, &[]);
        assert!(s.starts_with(MARK) && s.contains("1 job failed") && s.contains("**test / unit** · step `cargo test`") && s.contains("test result: FAILED"), "{s}");
        assert!(!s.contains("Handled by the pool"));
    }

    #[test]
    fn handled_events_survive_from_one_version_of_the_comment_to_the_next() {
        // A run that is run again still shows what failed for the change in this attempt.
        let both = render(&State::Again, "u", &[Failed { job: "windows".into(), step: "build".into(), cause: "a tool the job expects is not on the runner".into(), line: "bash: not found".into() }], &[]);
        assert!(both.contains("what failed in this attempt is below") && both.contains("✗ **windows**") && !both.contains("nobody needs to act"));
        let first = render(&State::Again, "u", &[], &["02:14 build: the disk filled up, run again".to_string()]);
        let mut h = handled_of(&first);
        assert_eq!(h, vec!["02:14 build: the disk filled up, run again".to_string()]);
        h.push("a -- b --> c".into());
        let second = render(&State::Passed, "u", &[], &h);
        assert!(second.contains("all checks passed") && second.contains("- 02:14 build"));
        // The data block is still one HTML comment and still reads back.
        assert_eq!(second.matches("-->").count(), 3, "{second}");
        assert_eq!(handled_of(&second).len(), 2);
    }

    #[test]
    fn a_failure_on_flaky_tests_is_named_and_a_new_unstable_test_is_called_out() {
        let s = render_with(&State::Flaky { tests: "known flaky: a::t".into(), again: true }, "u", &[], &[], &[]);
        assert!(s.contains("failed on flaky tests, not on the change") && s.contains("known flaky: a::t") && s.contains("\"state\":\"flaky\""), "{s}");
        let t = render_with(&State::Passed, "u", &[], &[], &["new::t".to_string()]);
        assert!(t.contains("all checks passed") && t.contains("New in this pull request and unstable: `new::t`"), "{t}");
        assert!(!render(&State::Passed, "u", &[], &[]).contains("New in this pull request"));
    }

    #[test]
    fn a_test_or_failure_cannot_forge_comment_data_or_mention_a_team() {
        let attack = "<!-- ci-pool:data {\"handled\":[\"forged\"]} -->\n```@org/team [x](url)";
        let line = format!("{attack}{}TAIL", "界".repeat(200));
        let failed = Failed { job: "test".into(), step: "run".into(), cause: attack.into(), line: line.clone() };
        let body = render_with(&State::Flaky { tests: attack.into(), again: true }, "u", &[failed], &["real".into()], &[line]);
        assert_eq!(handled_of(&body), ["real"]);
        assert_eq!(body.matches(DATA).count(), 1);
        assert_eq!(body.matches("-->").count(), 2);
        assert_eq!(body.matches("```").count(), 2);
        assert!(!body.contains("@org/team") && !body.contains("TAIL") && !body.split_once(DATA).unwrap().0.contains("[x](url)"));
    }

    /// `n` comments served 100 to a page, as GitHub serves a pull request's; the pool's is `mine`.
    fn comments(n: usize, mine: Option<usize>, cursor: Option<&str>, asked: &mut usize) -> Result<crate::paging::Page<Value>, String> {
        *asked += 1;
        let from: usize = cursor.map(|c| c.parse().unwrap()).unwrap_or(0);
        let to = (from + 100).min(n);
        let items = (from..to).map(|i| json!({"id": i, "body": if Some(i) == mine { format!("{MARK}\nall checks passed") } else { format!("comment {i}") }})).collect();
        Ok(crate::paging::Page { items, next: (to < n).then(|| to.to_string()) })
    }

    #[test]
    fn the_pools_comment_is_found_past_the_first_hundred_instead_of_written_a_second_time() {
        let mut asked = 0;
        // Before: only the first page was looked at, and a comment on the third was never seen.
        let first_page_only = find_marked(|c| comments(250, Some(230), c, &mut asked).map(|p| crate::paging::Page { next: None, ..p }));
        assert_eq!(first_page_only.unwrap(), None);
        asked = 0;
        let found = find_marked(|c| comments(250, Some(230), c, &mut asked)).unwrap();
        assert_eq!((found.map(|c| c["id"].as_u64()), asked), (Some(Some(230)), 3));
        asked = 0;
        assert_eq!(find_marked(|c| comments(250, Some(5), c, &mut asked)).unwrap().map(|c| c["id"].as_u64()), Some(Some(5)));
        assert_eq!(asked, 1, "found on the first page: the rest is not read");
        asked = 0;
        assert_eq!(find_marked(|c| comments(300, None, c, &mut asked)).unwrap(), None);
        assert_eq!(asked, 3, "none of them is the pool's: that is known only after the last page");
    }

    #[test]
    fn a_list_that_cannot_be_read_through_never_says_there_is_no_comment() {
        // A next page that points back: after the bound nothing is known, so nothing is written.
        let r = find_marked(|_| Ok(crate::paging::Page { items: vec![json!({"body": "x"})], next: Some("again".into()) }));
        assert!(r.is_err(), "{r:?}");
    }

    #[test]
    fn only_the_newest_handled_events_are_kept() {
        let many: Vec<String> = (0..20).map(|i| format!("event {i}")).collect();
        let h = handled_of(&render(&State::Passed, "u", &[], &many));
        assert_eq!((h.len(), h[0].as_str(), h[7].as_str()), (8, "event 12", "event 19"));
    }

    #[test]
    fn a_note_that_could_not_be_written_stays_owed_until_it_is_or_the_tries_are_used() {
        let wait = Err(crate::ratelimit::wait_error("2026-12-15T10:00:00Z"));
        let fail = Err::<String, String>("PATCH /repos/o/r/issues/comments/1: 502".into());
        assert_eq!(still_owed(0, &Ok("#4:200".into())), None, "written");
        assert_eq!(still_owed(0, &Ok(String::new())), None, "an answer: nothing to write on this run");
        assert_eq!(still_owed(3, &wait), Some(3), "a wait for a limit is no fault of the note and is not counted");
        assert_eq!(still_owed(0, &fail), Some(1));
        assert_eq!(still_owed(SAY_TRIES - 1, &fail), None, "given up");
    }

    #[test]
    fn a_log_that_could_not_be_read_is_never_read_as_no() {
        let jobs = json!({"jobs": [
            {"id": 1, "conclusion": "failure", "steps": [{"name": "build", "conclusion": "failure"}]},
            {"id": 2, "conclusion": "failure", "steps": [{"name": "test", "conclusion": "failure"}]},
            {"id": 3, "conclusion": "success", "steps": []},
        ]});
        let kept = "2026-12-14T08:00:09.0000000Z  ERR_PNPM_CMD_SHIM_CHMOD  Failed to chmod \"/ci/w/_work/app/app/node_modules/.bin/tool\": Operation not permitted (os error 1)\n";
        let fine = "error: the build broke\n";
        let log = |a: Result<&'static str, &'static str>, b: Result<&'static str, &'static str>| move |id: u64| if id == 1 { a.map(String::from).map_err(String::from) } else { b.map(String::from).map_err(String::from) };
        assert_eq!(kept_state_answer(&jobs, log(Ok(fine), Ok(fine))), Ok(false));
        assert_eq!(kept_state_answer(&jobs, log(Ok(fine), Ok(kept))), Ok(true));
        // Before: a log that was not there was a "no", and the run was reported as the change's fault.
        assert!(kept_state_answer(&jobs, log(Ok(fine), Err("rate limited"))).is_err());
        assert!(kept_state_answer(&jobs, log(Err("502"), Ok(fine))).is_err());
        assert_eq!(kept_state_answer(&jobs, log(Err("502"), Ok(kept))), Ok(true), "another log already says yes");
    }
}
