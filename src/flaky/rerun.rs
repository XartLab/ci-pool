//! Whether a failed run is run again for its tests, and what its tests say about the commit.
//!
//! The pool cannot rerun one test (only the framework can), so the unit is the job: a failed run
//! whose red tests are all quarantined, known flaky, or new (no tracked branch ever ran them, or
//! the pull request changes their file) is run again, within the settings in `[tests]`. Red then
//! green on one commit is the evidence of flakiness the history already takes (`testhealth`).
//! `tests_verdict` says, for a run, whether every red test is covered, for the check run the pool
//! writes and for the merge queue to ask later.

use super::Ledger;
use crate::config::Tests;
use crate::quarantine::{judge_in, Excuse, JobResult, Store};
use serde_json::{json, Value};

/// Where a run belongs, for the settings that say where reruns apply.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Class {
    /// A tracked branch: the default branch, or one `[tests] branches` lists.
    #[default]
    Default,
    /// The merge queue's own branches (`merge-queue/...`).
    Queue,
    /// A pull request, or any other branch.
    Pr,
}

/// Which kind of run GitHub's run JSON describes.
pub fn class_of(run: &Value, default_branch: &str, extra: &[String]) -> Class {
    let branch = run["head_branch"].as_str().unwrap_or("");
    if super::Kind::of_event(run["event"].as_str().unwrap_or("")) == super::Kind::PullRequest {
        Class::Pr
    } else if branch.starts_with("merge-queue/") {
        Class::Queue
    } else if !branch.is_empty() && (branch == default_branch || extra.iter().any(|b| b == branch)) {
        Class::Default
    } else {
        Class::Pr
    }
}

/// What a verdict on one run needs to know of it.
#[derive(Clone, Debug, Default)]
pub struct RunCtx {
    pub workflow: String,
    pub branch: String,
    pub class: Class,
    /// The attempt that failed (0 reads as 1).
    pub attempt: u64,
    pub sha: String,
    /// Paths a pull request changes, at most `MAX_CHANGED`.
    pub changed: Vec<String>,
}

/// Only tracked runs can supply a pin. Other runs look up the last tracked name for health history.
pub fn history_key(ledger: &Ledger, repo: &str, ctx: &RunCtx, j: &JobResult) -> String {
    if ctx.class == Class::Default {
        j.key.clone()
    } else {
        ledger.history_job(repo, &ctx.workflow, j.name())
    }
}

pub use crate::config::MAX_RERUN_ATTEMPTS;
pub const MAX_CHANGED: usize = 300;

/// Reruns for tests the settings allow: never more than the run's own attempt limit leaves.
pub fn attempts(cfg: &Tests) -> u64 {
    cfg.rerun_attempts.min(MAX_RERUN_ATTEMPTS)
}

fn allowed(cfg: &Tests, c: Class) -> bool {
    match c {
        Class::Default => cfg.rerun_default_branch,
        Class::Queue => cfg.rerun_queue_branch,
        Class::Pr => cfg.rerun_pull_requests,
    }
}

pub(super) fn listed(list: &[String], repo: &str, what: &str) -> bool {
    list.iter().filter_map(|l| crate::config::test_scoped(l)).any(|(r, w)| (r == "*" || r.eq_ignore_ascii_case(repo)) && w == what)
}

fn norm(p: &str) -> String {
    p.replace('\\', "/").trim_start_matches("./").to_string()
}

/// Whether the test (`id`: `classname::name`, with the `file` of its report when it has one)
/// belongs to a file in `changed`. With a `file`: the paths agree, one ending in the other. Without:
/// the class name read as a path (`a.b.C` or `a::b::C` is `a/b/C`, at least two parts) ends a
/// changed path without its extension. Not covered: a test changed only through
/// a helper, fixture or data file, a class that does not follow its file's name, and frameworks
/// that give no class.
pub fn changed_test(file: &str, id: &str, changed: &[String]) -> bool {
    if !file.is_empty() {
        let f = norm(file);
        return changed.iter().map(|c| norm(c)).any(|c| c == f || c.ends_with(&format!("/{f}")) || f.ends_with(&format!("/{c}")));
    }
    let Some((class, _)) = id.rsplit_once("::") else { return false };
    let path = class.replace("::", "/").replace('.', "/");
    // A class of one segment (`tests`, `mod`) names nothing: the whole path has to agree.
    path.contains('/')
        && changed.iter().map(|c| norm(c)).any(|c| {
            let no_ext = c.rsplit_once('.').map(|x| x.0).unwrap_or(&c).to_string();
            no_ext == path || no_ext.ends_with(&format!("/{path}"))
        })
}

/// The red tests of `j` that are new: no tracked branch ran them before this commit, or (pull
/// request, `rerun_changed_tests`) the change touches their file.
pub fn unknown_tests(cfg: &Tests, ledger: &Ledger, repo: &str, ctx: &RunCtx, j: &JobResult) -> Vec<String> {
    // On the default branch and the queue's test branch any red test is worth one more try (the
    // verdict still leaves out broken ones and the never lists); on a pull request only a test
    // with no history is.
    let mut out = match (cfg.rerun_new_tests, ctx.class) {
        (false, _) => Vec::new(),
        (true, Class::Pr) => ledger.new_among(repo, &ctx.workflow, &history_key(ledger, repo, ctx, j), &ctx.sha, &j.red),
        (true, _) => j.red.clone(),
    };
    if cfg.rerun_changed_tests && ctx.class == Class::Pr {
        for (i, t) in j.red.iter().enumerate() {
            if !out.contains(t) && changed_test(j.files.get(i).map(String::as_str).unwrap_or(""), t, &ctx.changed) {
                out.push(t.clone());
            }
        }
    }
    out
}

/// Decides, for a run that failed, whether every failed job failed only on tests the pool may
/// run again for. `jobs`: one per failed job (`None`: it left no results, or failed for another
/// reason).
pub fn excuse_in(cfg: &Tests, store: &mut Store, ledger: &Ledger, repo: &str, ctx: &RunCtx, jobs: &[Option<JobResult>], now: u64) -> Excuse {
    let attempt = ctx.attempt.max(1);
    if jobs.is_empty() || !allowed(cfg, ctx.class) || cfg.off.iter().any(|r| r.eq_ignore_ascii_case(repo)) {
        return Excuse::No;
    }
    let (mut words, mut secs, mut only_quarantined) = (Vec::new(), 0, true);
    for j in jobs {
        let Some(j) = j else { return Excuse::No };
        let name = j.name();
        if opted_out(cfg, repo, ctx, j).is_some() {
            return Excuse::No;
        }
        let unknown = if attempt <= attempts(cfg) { unknown_tests(cfg, ledger, repo, ctx, j) } else { Vec::new() };
        let key = history_key(ledger, repo, ctx, j);
        let v = judge_in(cfg, store, ledger, repo, name, &key, &ctx.workflow, &ctx.branch, &j.red, j.complete, j.outside, now, &unknown);
        if !v.excused {
            return if j.red.is_empty() && j.complete && !j.outside { Excuse::Broke(j.name().to_string()) } else { Excuse::No };
        }
        only_quarantined &= v.flaky.is_empty() && v.new.is_empty() && v.broken.is_empty();
        words.push(format!("{name}: {}", v.words()));
        secs += j.secs;
    }
    if only_quarantined && !cfg.rerun_quarantined {
        return Excuse::No;
    }
    let words = words.join(" | ");
    budget(cfg, ledger, repo, now, secs, words)
}

/// Why a job is never run again, when it is: the repository's own file or the settings name it, or
/// one of its red tests. The words say which list and how to take it out.
fn opted_out(cfg: &Tests, repo: &str, ctx: &RunCtx, j: &JobResult) -> Option<String> {
    let name = j.name();
    if (ctx.class == Class::Default && super::repofile::names(&j.optout_jobs, &j.key)) || super::repofile::names(&j.optout_jobs, name) {
        return Some(format!("{name}: the repository's own file (.ci-pool/tests.toml) names it in no_rerun_jobs: take it out of that file"));
    }
    if let Some(t) = j.red.iter().find(|t| super::repofile::names(&j.optout_tests, t)) {
        return Some(format!("{name}: the repository's own file (.ci-pool/tests.toml) names the red test {t} in no_rerun_tests: take it out of that file"));
    }
    if listed(&cfg.no_rerun_jobs, repo, name) {
        return Some(format!("{name}: listed in [tests] no_rerun_jobs: remove it there"));
    }
    j.red.iter().find(|t| listed(&cfg.no_rerun_tests, repo, t)).map(|t| format!("{name}: the red test {t} is listed in [tests] no_rerun_tests: remove it there"))
}

/// Most reasons a failed run's check tells.
pub const MAX_NOT_RERUN: usize = 8;

/// Why a failed run is not run again for its tests, one sentence per cause with how to change it:
/// the repository or the kind of run is switched off, a failed job is named in a never list, or a
/// failed job left no test results to judge. Empty when nothing of this keeps it (the tests
/// themselves, or the budget, decide that: the verdict says which).
pub fn not_run_again(cfg: &Tests, repo: &str, ctx: &RunCtx, jobs: &[Option<JobResult>]) -> Vec<String> {
    let mut out = Vec::new();
    if cfg.off.iter().any(|r| r.eq_ignore_ascii_case(repo)) {
        out.push(format!("{repo} is in [tests] off: take it out of that list"));
    }
    if !allowed(cfg, ctx.class) {
        let key = match ctx.class {
            Class::Default => "rerun_default_branch",
            Class::Queue => "rerun_queue_branch",
            Class::Pr => "rerun_pull_requests",
        };
        out.push(format!("[tests] {key} is false: set it to true to run this kind of run again"));
    }
    for j in jobs {
        match j {
            None => out.push("a failed job left no test results (no JUnit file in its checkout), so no test is known to be red: make its test step write one".into()),
            Some(j) => out.extend(opted_out(cfg, repo, ctx, j)),
        }
    }
    let more = out.len().saturating_sub(MAX_NOT_RERUN);
    out.truncate(MAX_NOT_RERUN);
    if more > 0 {
        out.push(format!("and {more} more"));
    }
    out
}

impl Ledger {
    pub fn remaining(&self, cfg: &Tests, repo: &str, at: u64) -> u64 {
        let minutes = cfg.rerun_budget_mins.saturating_mul(60);
        let cap = match (minutes, cfg.rerun_budget_percent) {
            (secs, 0) => secs,
            (0, percent) => self.percent_cap_secs(repo, percent, at),
            (secs, percent) => secs.min(self.percent_cap_secs(repo, percent, at)),
        };
        cap.saturating_sub(self.spent_today(repo, at))
    }
}

pub(super) fn budget(cfg: &Tests, ledger: &Ledger, repo: &str, now: u64, secs: u64, words: String) -> Excuse {
    // 0 minutes and 0 percent is no budget at all: no reruns for tests (`config validate` says so).
    if cfg.rerun_budget_mins == 0 && cfg.rerun_budget_percent == 0 {
        return Excuse::Budget("rerun_budget_mins and rerun_budget_percent are both 0: no reruns for tests".into());
    }
    if secs > ledger.remaining(cfg, repo, now) {
        return Excuse::Budget(format!("{repo} cannot cover {secs}s for {words} within today's rerun limits ({} minutes, {}% of a typical day, zero limits disabled)", cfg.rerun_budget_mins, cfg.rerun_budget_percent));
    }
    Excuse::Yes { words, secs }
}

/// `excuse_in` on the ledger the supervisor holds and the store the state directory holds. A
/// store that does not read excuses nothing.
pub fn excuse_run(cfg: &Tests, state_dir: &str, ledger: &Ledger, repo: &str, run: u64, ctx: &RunCtx, jobs: &[Option<JobResult>], now: u64) -> Result<Excuse, String> {
    Store::for_attempt(state_dir, run, ctx.attempt, |store| excuse_in(cfg, store, ledger, repo, ctx, jobs, now))
}

/// What a run's results say of the commit.
#[derive(Clone, Debug, PartialEq)]
pub enum RunVerdict {
    /// Every red test is quarantined or known flaky (nothing red is also green).
    Covered { words: String },
    /// The run left no test results (a repository that has left some before).
    NoResults { failed: bool },
    /// A fork's run: its jobs ran code from outside the repository, so what they left is not
    /// recorded and says nothing about the verdict. The check keeps the run's own conclusion and
    /// carries the pool's count of what the files held, with no test name.
    Fork { failed: bool, counts: super::Counts },
    /// Red tests nothing covers (`tests`, bounded), and failed jobs that left no results (`blind`).
    Red { tests: Vec<String>, blind: usize },
}

/// The one question the check run and, later, the merge queue ask of a finished run: is every
/// red test of it quarantined or known flaky? `jobs` are the failed jobs. A new test counts as
/// red here: the rerun is over and it did not pass.
pub fn tests_verdict(cfg: &Tests, store: &mut Store, ledger: &Ledger, repo: &str, ctx: &RunCtx, jobs: &[Option<JobResult>], now: u64) -> RunVerdict {
    let (mut other, mut blind, mut words) = (Vec::new(), usize::from(jobs.is_empty()), Vec::new());
    for j in jobs {
        let Some(j) = j else {
            blind += 1;
            continue;
        };
        let (key, shown) = (history_key(ledger, repo, ctx, j), j.name());
        let v = judge_in(cfg, store, ledger, repo, shown, &key, &ctx.workflow, &ctx.branch, &j.red, j.complete, j.outside, now, &[]);
        if !v.excused {
            other.extend(if v.other.is_empty() { vec![format!("{shown}: results not read in full")] } else { v.other.clone() });
        } else {
            words.push(format!("{shown}: {}", v.words()));
        }
    }
    if other.is_empty() && blind == 0 {
        RunVerdict::Covered { words: words.join(" | ") }
    } else {
        other.sort();
        other.dedup();
        RunVerdict::Red { tests: other, blind }
    }
}

const MAX_LISTED: usize = 30;

/// The body of the check run `ci-pool tests` for `sha`: bounded text.
pub fn check_body(v: &RunVerdict, sha: &str, extra: &str) -> Value {
    use super::events::{field, inert};
    let (conclusion, title, mut summary) = match v {
        RunVerdict::NoResults { failed: true } => ("failure", "the run failed and left no test results".to_string(), "The run failed and left no test results the pool could read: the check never says less than the run.".to_string()),
        RunVerdict::NoResults { failed: false } => ("neutral", "no test results".to_string(), "This run succeeded and left no test results the pool could read.".to_string()),
        RunVerdict::Fork { failed, counts } => {
            let said = format!("Code from a fork wrote the result files of this run, so the pool records nothing of them and shows no test name. It counted {}.", counts.words());
            if *failed {
                ("failure", format!("the run failed; a fork's results: {}", counts.words()), format!("The run failed. {said} The conclusion is the run's own."))
            } else {
                ("neutral", format!("a fork's results: {}", counts.words()), format!("This run succeeded. {said} The conclusion is the run's own."))
            }
        }
        RunVerdict::Covered { words } if words.is_empty() => ("success", "no red test".to_string(), "Every test passed.".to_string()),
        RunVerdict::Covered { words } => ("success", "every red test is quarantined or known flaky".to_string(), inert(words)),
        RunVerdict::Red { tests, blind } => {
            let mut s = String::new();
            for t in tests.iter().take(MAX_LISTED) {
                s.push_str(&format!("- `{}`\n", inert(field(t))));
            }
            if tests.len() > MAX_LISTED {
                s.push_str(&format!("- and {} more\n", tests.len() - MAX_LISTED));
            }
            if *blind > 0 {
                s.push_str(&format!("- {blind} failed job(s) left no test results\n"));
            }
            ("failure", format!("{} red test(s) nothing covers", tests.len()), s)
        }
    };
    if !extra.is_empty() {
        summary.push_str("\n\n");
        summary.push_str(&inert(extra));
    }
    summary.truncate(summary.floor_char_boundary(3000));
    json!({"name": "ci-pool tests", "head_sha": sha, "status": "completed", "conclusion": conclusion, "output": {"title": title, "summary": summary}})
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::flaky::jobtime;

    #[test]
    fn check_output_quotes_names_and_messages_and_cuts_only_between_characters() {
        let attack = "<!-- ci-pool:data {} -->`@org/team [x](url)";
        let v = RunVerdict::Red { tests: vec![attack.into(), format!("{}TAIL", "界".repeat(200))], blind: 0 };
        let body = check_body(&v, "sha", attack);
        let s = body["output"]["summary"].as_str().unwrap();
        assert!(s.contains(&"界".repeat(200)) && !s.contains("TAIL"));
        assert_eq!(s.matches('`').count(), 4);
        assert!(!["<!--", "-->", "@org/team", "[x](url)"].iter().any(|p| s.contains(p)));
        let body = check_body(&RunVerdict::Covered { words: format!("{attack}{}", "界".repeat(1500)) }, "sha", "");
        let s = body["output"]["summary"].as_str().unwrap();
        assert!(!s.contains('@') && s.len() <= 3000);
    }

    fn failed_job(name: &str, red: &[&str]) -> Option<JobResult> {
        Some(JobResult { key: name.into(), red: red.iter().map(|t| t.to_string()).collect(), complete: true, ..JobResult::default() })
    }

    #[test]
    fn a_failed_run_that_is_never_run_again_says_which_list_holds_it_and_how_to_take_it_out() {
        let ctx = RunCtx { class: Class::Pr, ..RunCtx::default() };
        let cfg = Tests { no_rerun_jobs: vec!["o/r::build".into()], no_rerun_tests: vec!["*::slow::t".into()], ..Tests::default() };
        let said = not_run_again(&cfg, "o/r", &ctx, &[failed_job("build", &["a::t"]), failed_job("unit", &["slow::t"]), failed_job("lint", &["b::t"]), None]);
        assert_eq!(said.len(), 3, "{said:?}");
        assert!(said[0].starts_with("build:") && said[0].contains("[tests] no_rerun_jobs") && said[0].contains("remove it there"), "{said:?}");
        assert!(said[1].starts_with("unit:") && said[1].contains("slow::t") && said[1].contains("no_rerun_tests"), "{said:?}");
        assert!(said[2].contains("no test results") && said[2].contains("JUnit"), "{said:?}");
        let mut file = failed_job("lint", &["b::t"]).unwrap();
        file.optout_tests = vec!["b::t".into()];
        let said = not_run_again(&Tests::default(), "o/r", &ctx, &[Some(file)]);
        assert!(said[0].contains(".ci-pool/tests.toml") && said[0].contains("no_rerun_tests"), "{said:?}");
        assert!(not_run_again(&Tests::default(), "o/r", &ctx, &[failed_job("lint", &["b::t"])]).is_empty(), "nothing keeps it: the tests decide");
    }

    #[test]
    fn a_repository_or_a_kind_of_run_that_is_switched_off_is_named_with_its_key_and_the_list_is_bounded() {
        let ctx = RunCtx { class: Class::Queue, ..RunCtx::default() };
        let cfg = Tests { off: vec!["O/R".into()], rerun_queue_branch: false, ..Tests::default() };
        let said = not_run_again(&cfg, "o/r", &ctx, &[failed_job("a", &["t"])]);
        assert!(said[0].contains("[tests] off") && said[1].contains("rerun_queue_branch"), "{said:?}");
        let jobs: Vec<_> = (0..20).map(|_| None).collect();
        let many = not_run_again(&Tests::default(), "o/r", &ctx, &jobs);
        assert_eq!((many.len(), many.last().map(String::as_str)), (MAX_NOT_RERUN + 1, Some("and 12 more")));
    }

    #[test]
    fn a_test_belongs_to_a_changed_file_by_its_file_attribute_or_by_its_class() {
        let ch = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert!(changed_test("tests/test_a.py", "x::t", &ch(&["tests/test_a.py", "README.md"])));
        assert!(changed_test("test_a.py", "x::t", &ch(&["tests/test_a.py"])), "a path that ends the changed one");
        assert!(!changed_test("tests/test_b.py", "x::t", &ch(&["tests/test_a.py"])));
        assert!(changed_test("", "com.acme.CartTest::adds", &ch(&["src/test/java/com/acme/CartTest.java"])), "class as a path");
        assert!(changed_test("", "cart::tests::adds", &ch(&["src/cart/tests.rs"])));
        assert!(!changed_test("", "cart::tests::adds", &ch(&["src/other.rs"])));
        assert!(!changed_test("", "com.acme.CartTest::adds", &ch(&["docs/readme.md"])));
        assert!(!changed_test("", "bare", &ch(&["src/bare.rs"])), "no class, no file: not guessed");
        assert!(!changed_test("", "tests::adds", &ch(&["src/other/tests.rs"])), "a class of one part names nothing");
        assert!(!changed_test("", "mod::adds", &ch(&["src/a/mod.rs"])));
    }

    #[test]
    fn the_check_body_is_green_when_covered_red_with_the_list_otherwise_and_bounded() {
        let g = check_body(&RunVerdict::Covered { words: String::new() }, "abc", "");
        assert_eq!((g["conclusion"].as_str(), g["head_sha"].as_str(), g["name"].as_str()), (Some("success"), Some("abc"), Some("ci-pool tests")));
        let many: Vec<String> = (0..100).map(|i| format!("t{i}")).collect();
        let r = check_body(&RunVerdict::Red { tests: many, blind: 1 }, "abc", "");
        let text = r["output"]["summary"].as_str().unwrap();
        assert_eq!(r["conclusion"], "failure");
        assert!(text.contains("`t0`") && text.contains("and 70 more") && text.contains("left no test results") && text.len() <= 3000);
    }

    use crate::quarantine::Entry;
    use crate::testhealth::Health;

    fn job(key: &str, red: &[&str], files: &[&str]) -> Option<JobResult> {
        Some(JobResult { key: key.into(), red: red.iter().map(|s| s.to_string()).collect(), complete: true, outside: false, secs: 40, files: files.iter().map(|s| s.to_string()).collect(), ..Default::default() })
    }

    fn ctx(class: Class, attempt: u64) -> RunCtx {
        RunCtx { workflow: "ci.yml".into(), branch: "main".into(), class, attempt, sha: "c".repeat(40), changed: Vec::new() }
    }

    fn excuse(cfg: &Tests, store: &mut Store, l: &Ledger, c: &RunCtx, jobs: &[Option<JobResult>]) -> Excuse {
        excuse_in(cfg, store, l, "o/r", c, jobs, 10_000)
    }

    fn knows(l: &mut Ledger, name: &str) {
        let info = crate::flaky::RunInfo { branch: "main".into(), head_sha: "1".repeat(40), tracked: true, workflow: "ci.yml".into(), ..Default::default() };
        let b = crate::flaky::Batch { sha: "1".repeat(40), passed: vec![crate::flaky::short_hash(name)], ..Default::default() };
        l.add_pending("o/r", "test", 1, b, 5);
        l.settle_run("o/r", 1, &info, 20);
    }

    #[test]
    fn a_failed_job_whose_red_tests_have_no_history_is_rerun_once_and_the_second_failure_is_reported() {
        let (cfg, mut st, l) = (Tests::default(), Store::default(), Ledger::default());
        let j = [job("test", &["new::t"], &[])];
        assert!(matches!(excuse(&cfg, &mut st, &l, &ctx(Class::Default, 1), &j), Excuse::Yes { ref words, .. } if words.contains("new, to see if they pass again: new::t")));
        assert_eq!(excuse(&cfg, &mut st, &l, &ctx(Class::Default, 2), &j), Excuse::No, "it failed again: not the new test's first sight any more");
        let two = Tests { rerun_attempts: 2, ..Tests::default() };
        assert!(matches!(excuse(&two, &mut st, &l, &ctx(Class::Default, 2), &j), Excuse::Yes { .. }), "two reruns allowed");
        assert_eq!(excuse(&two, &mut st, &l, &ctx(Class::Default, 3), &j), Excuse::No, "a run is made three times at most");
        let off = Tests { rerun_new_tests: false, ..Tests::default() };
        assert_eq!(excuse(&off, &mut st, &l, &ctx(Class::Default, 1), &j), Excuse::No);
        let mut seen = Ledger::default();
        knows(&mut seen, "new::t");
        assert!(matches!(excuse(&cfg, &mut st, &seen, &ctx(Class::Default, 1), &j), Excuse::Yes { .. }), "on the default branch a healthy test failing for the first time is tried again too");
        assert_eq!(excuse(&cfg, &mut st, &seen, &ctx(Class::Pr, 1), &j), Excuse::No, "on a pull request only a test with no history is");
    }

    #[test]
    fn a_pull_request_reruns_a_test_in_a_file_it_changes_and_not_one_in_a_file_it_leaves() {
        let (cfg, mut st) = (Tests::default(), Store::default());
        let mut l = Ledger::default();
        knows(&mut l, "a::t");
        let mut c = ctx(Class::Pr, 1);
        c.changed = vec!["tests/test_a.py".into()];
        assert!(matches!(excuse(&cfg, &mut st, &l, &c, &[job("test", &["a::t"], &["tests/test_a.py"])]), Excuse::Yes { .. }), "its file changed");
        assert_eq!(excuse(&cfg, &mut st, &l, &c, &[job("test", &["a::t"], &["tests/test_b.py"])]), Excuse::No, "its file did not");
        let off = Tests { rerun_changed_tests: false, ..Tests::default() };
        assert_eq!(excuse(&off, &mut st, &l, &c, &[job("test", &["a::t"], &["tests/test_a.py"])]), Excuse::No);
        let mut default_branch = ctx(Class::Default, 1);
        default_branch.changed = c.changed.clone();
        let no_new = Tests { rerun_new_tests: false, rerun_changed_tests: true, ..Tests::default() };
        assert_eq!(excuse(&no_new, &mut st, &l, &default_branch, &[job("test", &["a::t"], &["tests/test_a.py"])]), Excuse::No, "only pull requests have a change");
    }

    #[test]
    fn where_a_run_ran_decides_and_the_never_lists_hold() {
        let (mut st, l) = (Store::default(), Ledger::default());
        let j = [job("test", &["new::t"], &[])];
        let no_pr = Tests { rerun_pull_requests: false, ..Tests::default() };
        assert_eq!(excuse(&no_pr, &mut st, &l, &ctx(Class::Pr, 1), &j), Excuse::No);
        assert!(matches!(excuse(&no_pr, &mut st, &l, &ctx(Class::Queue, 1), &j), Excuse::Yes { .. }));
        let no_queue = Tests { rerun_queue_branch: false, ..Tests::default() };
        assert_eq!(excuse(&no_queue, &mut st, &l, &ctx(Class::Queue, 1), &j), Excuse::No);
        let by_job = Tests { no_rerun_jobs: vec!["o/r::test".into()], ..Tests::default() };
        assert_eq!(excuse(&by_job, &mut st, &l, &ctx(Class::Default, 1), &j), Excuse::No);
        let by_test = Tests { no_rerun_tests: vec!["*::new::t".into()], ..Tests::default() };
        assert_eq!(excuse(&by_test, &mut st, &l, &ctx(Class::Default, 1), &j), Excuse::No);
        let other_repo = Tests { no_rerun_tests: vec!["x/y::new::t".into()], ..Tests::default() };
        assert!(matches!(excuse(&other_repo, &mut st, &l, &ctx(Class::Default, 1), &j), Excuse::Yes { .. }), "a line of another repository does not apply");
    }

    #[test]
    fn a_repository_in_off_is_never_rerun_for_tests() {
        let (mut st, l) = (Store::default(), Ledger::default());
        let off = Tests { off: vec!["O/R".into()], ..Tests::default() };
        assert_eq!(excuse(&off, &mut st, &l, &ctx(Class::Default, 1), &[job("test", &["new::t"], &[])]), Excuse::No);
        let other = Tests { off: vec!["x/y".into()], ..Tests::default() };
        assert!(matches!(excuse(&other, &mut st, &l, &ctx(Class::Default, 1), &[job("test", &["new::t"], &[])]), Excuse::Yes { .. }));
    }

    #[test]
    fn a_run_whose_only_red_tests_are_quarantined_is_rerun_only_when_asked() {
        let mut st = Store::default();
        st.add(Entry { repo: "o/r".into(), test: "q::t".into(), reason: "net".into(), by: "me".into(), ..Entry::default() }).unwrap();
        let mut l = Ledger::default();
        knows(&mut l, "q::t");
        let j = [job("test", &["q::t"], &[])];
        assert_eq!(excuse(&Tests::default(), &mut st, &l, &ctx(Class::Default, 1), &j), Excuse::No, "the default matches the reference: a quarantined test is not run again");
        let on = Tests { rerun_quarantined: true, ..Tests::default() };
        assert!(matches!(excuse(&on, &mut st, &l, &ctx(Class::Default, 1), &j), Excuse::Yes { .. }));
    }

    #[test]
    fn the_budget_is_also_a_percent_of_the_typical_job_time_and_is_spent_in_the_order_failures_arrive() {
        let (mut st, mut l) = (Store::default(), Ledger::default());
        let (day, now) = (86_400u64, 10 * 86_400u64);
        for d in 1..=5 {
            l.job_time("o/r", 10_000, now - d * day);
        }
        let cfg = Tests { rerun_budget_mins: 0, rerun_budget_percent: 1, ..Tests::default() };
        let cap = l.percent_cap_secs("o/r", 1, now);
        assert!(cap >= jobtime::BUDGET_FLOOR_SECS, "{cap}");
        let j = [job("test", &["new::t"], &[])];
        assert!(matches!(excuse_in(&cfg, &mut st, &l, "o/r", &ctx(Class::Default, 1), &j, now), Excuse::Yes { .. }), "the first failure fits");
        l.spend("o/r", cap, now - 1);
        assert!(matches!(excuse_in(&cfg, &mut st, &l, "o/r", &ctx(Class::Default, 1), &j, now), Excuse::Budget(m) if m.contains("1%")), "the next one finds it spent");
    }

    #[test]
    fn a_round_of_fifty_failed_runs_against_a_budget_for_three_reruns_only_three() {
        let (mut st, mut l) = (Store::default(), Ledger::default());
        let (day, now) = (86_400u64, 10 * 86_400u64);
        l.job_time("o/r", 1, now - day);
        let cfg = Tests { rerun_budget_mins: 3, ..Tests::default() };
        let mut yes = 0;
        for _ in 0..50 {
            let mut j = job("test", &["new::t"], &[]);
            j.as_mut().unwrap().secs = 60;
            if let Excuse::Yes { secs, .. } = excuse_in(&cfg, &mut st, &l, "o/r", &ctx(Class::Default, 1), &[j], now) {
                l.spend("o/r", secs, now);
                yes += 1;
            }
        }
        assert_eq!(yes, 3, "three minutes of budget, one minute each");
        let none = Tests { rerun_budget_mins: 0, ..Tests::default() };
        assert!(matches!(excuse(&none, &mut st, &l, &ctx(Class::Default, 1), &[job("test", &["new::t"], &[])]), Excuse::Budget(_)));
        let huge = Tests { rerun_budget_mins: u64::MAX, ..Tests::default() };
        assert!(matches!(excuse(&huge, &mut st, &l, &ctx(Class::Default, 1), &[job("test", &["new::t"], &[])]), Excuse::Yes { .. }), "saturating, no overflow");
    }

    #[test]
    fn the_verdict_of_a_run_is_covered_only_when_every_red_test_is_quarantined_or_flaky() {
        let mut st = Store::default();
        st.add(Entry { repo: "o/r".into(), test: "q::t".into(), reason: "net".into(), by: "me".into(), ..Entry::default() }).unwrap();
        let mut l = Ledger::default();
        knows(&mut l, "q::t");
        let c = ctx(Class::Default, 2);
        let cfg = Tests::default();
        assert!(matches!(tests_verdict(&cfg, &mut st, &l, "o/r", &c, &[job("test", &["q::t"], &[])], 10_000), RunVerdict::Covered { .. }));
        match tests_verdict(&cfg, &mut st, &l, "o/r", &c, &[job("test", &["q::t", "real::t"], &[]), None], 10_000) {
            RunVerdict::Red { tests, blind } => assert_eq!((tests, blind), (vec!["real::t".to_string()], 1)),
            v => panic!("{v:?}"),
        }
        let _ = Health::default();
    }

    #[test]
    fn a_job_or_a_test_the_repository_opted_out_in_its_own_file_is_not_run_again_for() {
        let (cfg, ledger) = (crate::config::Tests::default(), Ledger::default());
        let mut store = Store::default();
        let ctx = RunCtx { workflow: "ci.yml".into(), class: Class::Default, attempt: 1, ..RunCtx::default() };
        let job = |jobs: &[&str], tests: &[&str]| Some(JobResult { key: "e2e".into(), red: vec!["db::slow".into()], complete: true, secs: 10, optout_jobs: jobs.iter().map(|s| s.to_string()).collect(), optout_tests: tests.iter().map(|s| s.to_string()).collect(), ..Default::default() });
        assert!(matches!(excuse_in(&cfg, &mut store, &ledger, "o/r", &ctx, &[job(&[], &[])], 100), Excuse::Yes { .. }), "without the file it is run again");
        assert_eq!(excuse_in(&cfg, &mut store, &ledger, "o/r", &ctx, &[job(&["e2e"], &[])], 100), Excuse::No);
        assert_eq!(excuse_in(&cfg, &mut store, &ledger, "o/r", &ctx, &[job(&["e2*"], &[])], 100), Excuse::No, "a job is named the way a test is: with a *");
        assert_eq!(excuse_in(&cfg, &mut store, &ledger, "o/r", &ctx, &[job(&[], &["db::*"])], 100), Excuse::No);
    }

    #[test]
    fn where_a_run_belongs_decides_whether_it_may_be_rerun() {
        assert_eq!(class_of(&json!({"event": "pull_request", "head_branch": "main"}), "main", &[]), Class::Pr);
        assert_eq!(class_of(&json!({"event": "push", "head_branch": "merge-queue/test/main"}), "main", &[]), Class::Queue);
        assert_eq!(class_of(&json!({"event": "push", "head_branch": "main"}), "main", &[]), Class::Default);
        assert_eq!(class_of(&json!({"event": "push", "head_branch": "release"}), "main", &["release".to_string()]), Class::Default);
        assert_eq!(class_of(&json!({"event": "push", "head_branch": "topic"}), "main", &[]), Class::Pr);
        let cfg = Tests { rerun_pull_requests: false, ..Tests::default() };
        assert!(!allowed(&cfg, Class::Pr) && allowed(&cfg, Class::Default) && allowed(&cfg, Class::Queue));
    }
}
