use serde::{Deserialize, Serialize};

/// `seen_per_repo`: its default and what it may be set to (entries of 16 bytes).
pub const SEEN_PER_REPO_DEFAULT: usize = 50_000;
pub const SEEN_PER_REPO_MIN: usize = 1_000;
pub const SEEN_PER_REPO_MAX: usize = 1_000_000;

/// What the pool does with the test results jobs leave (JUnit files in the checkout).
#[derive(Deserialize, Serialize, schemars::JsonSchema, Clone, Debug, PartialEq)]
#[serde(deny_unknown_fields, default)]
pub struct Tests {
    /// Branches, besides each repository's default branch, whose runs count toward a test's
    /// health. Runs on any other branch are kept but never judged (they are the pull requests).
    pub branches: Vec<String>,
    /// Tests whose failure does not make a run red: `owner/name::test name`, or `*::test name`
    /// for every repository. Entries added with `ci-pool tests quarantine add` live in the state directory.
    pub quarantine: Vec<String>,
    /// Tests that should not run: the same form as `quarantine`. The pool cannot stop a test from running (the framework
    /// can), so a red one is excused like a quarantined one, and the run's check names it so the workflow's test step can
    /// leave it out. A skipped test is never removed by the pool, whatever its health.
    pub skip: Vec<String>,
    /// A failed job whose red tests are all quarantined or known flaky is run again once.
    pub rerun_flaky: bool,
    /// Job minutes per repository and day the pool may spend on such reruns. 0: no limit.
    pub rerun_budget_mins: u64,
    /// Tests judged flaky count as quarantined without anyone adding them.
    pub auto_quarantine: bool,
    /// Tests judged broken (they fail every time) count as quarantined too.
    pub quarantine_broken: bool,
    /// A quarantine entry whose test is healthy again is removed by the supervisor.
    pub unquarantine_when_healthy: bool,
    /// A run in which this many tests turn red at once says the run is broken, not the tests:
    /// none of them is counted against health.
    pub mass_red: usize,
    /// Bytes of job results that may wait for GitHub to say which branch their run was on (they
    /// are kept in `tests.json`, which is also written whole). More than that: the results of
    /// pull requests are dropped first, then the oldest of the others, and `doctor` says how many.
    pub pending_bytes: usize,
    /// Repositories (`owner/name`) whose pull requests get no call-out for a new test that passed
    /// and failed on one commit. Every other repository the pool serves does.
    pub prevent_off: Vec<String>,
    /// Reruns of one failed run for tests (the whole job: the pool cannot rerun one test). At
    /// most `outcome::MAX_ATTEMPTS - 1` count; more is cut to that.
    pub rerun_attempts: u64,
    /// Extra attempts of a successful pull request job reporting new or changed tests, per head (0 to 5).
    #[schemars(range(max = 5))]
    pub rerun_new: u64,
    /// The day's reruns of a repository may also cost at most this percent of the repository's
    /// typical job time per day (the mean of its recorded days; at least 60 s). 0: only
    /// `rerun_budget_mins` limits. Reruns are paid for in the order the failures arrive.
    pub rerun_budget_percent: u64,
    /// Runs of the default branch (and `[tests] branches`) may be rerun for tests.
    pub rerun_default_branch: bool,
    /// Runs of the merge queue's test branch (`merge-queue/...`) may be rerun for tests.
    pub rerun_queue_branch: bool,
    /// Runs of pull requests may be rerun for tests.
    pub rerun_pull_requests: bool,
    /// A failed run whose red tests are new (no tracked branch ever ran them) is run again to
    /// see whether they pass on the same commit: that is how a new flaky test is caught.
    pub rerun_new_tests: bool,
    /// Pull request only: a red test whose file the pull request changes counts as new too (the
    /// file comes from the report's `file` attribute, or is guessed from the class name).
    pub rerun_changed_tests: bool,
    /// A run that failed only on quarantined tests is run again. Off by default: a quarantined
    /// test is not expected to pass, so nothing is gained (Mergify never retries them either).
    pub rerun_quarantined: bool,
    /// `owner/name::job name` (or `*::job name`): failed runs of such a job are never rerun.
    pub no_rerun_jobs: Vec<String>,
    /// `owner/name::test name` (or `*::test name`): a run with such a red test is never rerun.
    pub no_rerun_tests: Vec<String>,
    /// Folders and files (globs with `*` and `**`, from the checkout) read as test results beside
    /// the places the pool looks in by itself. At most 16.
    pub result_paths: Vec<String>,
    /// An `http(s)` address that gets one JSON POST per change of a test's state. Empty: none.
    pub notify_url: String,
    /// Repositories (`owner/name`) where the pool runs no job again for tests, writes no check
    /// run `ci-pool tests`, sends no change to `notify_url` and puts no call-out in a pull request's
    /// comment (it implies `prevent_off`): same form as `prevent_off`.
    pub off: Vec<String>,
    /// Entries (a test as one job of one branch ran it, 16 bytes each) the table of known tests
    /// holds for each repository, kept in a file of its own. Past it the tests whose hash is
    /// highest are not held: asked about, they are unknown, never new (no rerun and no call-out
    /// for newness); `ci-pool doctor` and `ci-pool tests` say "history full". 1000 to 1000000.
    pub seen_per_repo: usize,
}

/// An address with only its scheme and host: a path or query can carry a token, and so can the
/// text of an address that is not one (no scheme), which is then not shown at all.
pub fn masked(url: &str) -> String {
    match url.split_once("://") {
        Some((scheme, rest)) => format!("{}://{}/...", scheme.chars().take(12).collect::<String>(), rest.split(['/', '?', '#']).next().unwrap_or("").rsplit('@').next().unwrap_or("")),
        None => "(not an address)".to_string(),
    }
}

impl Tests {
    /// Whether the pull request comment of `repo` carries no call-out for a new unstable test:
    /// named in `prevent_off`, or in `off` (the pool does nothing for test results there).
    pub fn prevention_off(&self, repo: &str) -> bool {
        self.prevent_off.iter().chain(&self.off).any(|r| r.eq_ignore_ascii_case(repo))
    }
}

impl Default for Tests {
    fn default() -> Self {
        Tests { branches: Vec::new(), quarantine: Vec::new(), skip: Vec::new(), rerun_flaky: true, rerun_budget_mins: 240, auto_quarantine: true, quarantine_broken: false, unquarantine_when_healthy: false, mass_red: 20, pending_bytes: 1 << 20, prevent_off: Vec::new(), rerun_attempts: 1, rerun_new: 0, rerun_budget_percent: 0, rerun_default_branch: true, rerun_queue_branch: true, rerun_pull_requests: true, rerun_new_tests: true, rerun_changed_tests: true, rerun_quarantined: false, no_rerun_jobs: Vec::new(), no_rerun_tests: Vec::new(), result_paths: Vec::new(), notify_url: String::new(), off: Vec::new(), seen_per_repo: SEEN_PER_REPO_DEFAULT }
    }
}

/// Most result globs; each at most `MAX_GLOB` characters.
pub const MAX_GLOBS: usize = 16;
/// Most reruns of one run for tests that `rerun_attempts` may ask for.
pub const MAX_RERUN_ATTEMPTS: u64 = 20;
const MAX_RERUN_NEW: u64 = 5;
const MAX_BUDGET_PERCENT: u64 = 100;
const MAX_EXCLUSIONS: usize = 500;
/// Most minutes a day of reruns for tests may be given.
pub const MAX_BUDGET_MINS: u64 = 100_000;
const MAX_GLOB: usize = 200;

/// `owner/name::thing` or `*::thing`.
pub fn scoped(line: &str) -> Option<(&str, &str)> {
    let (repo, what) = line.split_once("::")?;
    let ok = !what.trim().is_empty() && (repo == "*" || (repo.matches('/').count() == 1 && !repo.contains(' ') && !repo.starts_with('/') && !repo.ends_with('/')));
    ok.then_some((repo, what.trim()))
}

impl Tests {
    /// What `config validate` and the loader refuse: values that cannot mean what they say.
    pub fn check(&self) -> Result<(), String> {
        if self.rerun_attempts == 0 || self.rerun_attempts > MAX_RERUN_ATTEMPTS {
            return Err(format!("tests.rerun_attempts is {}: from 1 to {MAX_RERUN_ATTEMPTS} (rerun_flaky = false turns reruns off)", self.rerun_attempts));
        }
        if self.rerun_new > MAX_RERUN_NEW {
            return Err(format!("tests.rerun_new is {}: from 0 to {MAX_RERUN_NEW}", self.rerun_new));
        }
        if self.rerun_budget_mins > MAX_BUDGET_MINS {
            return Err(format!("tests.rerun_budget_mins is {}: at most {MAX_BUDGET_MINS}", self.rerun_budget_mins));
        }
        if self.rerun_flaky && self.rerun_budget_mins == 0 && self.rerun_budget_percent == 0 {
            return Err("tests.rerun_budget_mins and tests.rerun_budget_percent are both 0: that is no budget, so the pool would run no job again for tests; give one of them a value, or set rerun_flaky = false".to_string());
        }
        if self.rerun_budget_percent > MAX_BUDGET_PERCENT {
            return Err(format!("tests.rerun_budget_percent is {}: a percent, 0 to {MAX_BUDGET_PERCENT}", self.rerun_budget_percent));
        }
        for (key, list) in [("no_rerun_jobs", &self.no_rerun_jobs), ("no_rerun_tests", &self.no_rerun_tests)] {
            if let Some(l) = list.iter().find(|l| scoped(l).is_none()) {
                return Err(format!("tests.{key} has {l:?}: write it as `owner/name::name` (or `*::name`)"));
            }
            if list.len() > MAX_EXCLUSIONS {
                return Err(format!("tests.{key} has {} entries: at most {MAX_EXCLUSIONS}", list.len()));
            }
        }
        if self.result_paths.len() > MAX_GLOBS {
            return Err(format!("tests.result_paths has {} entries: at most {MAX_GLOBS}", self.result_paths.len()));
        }
        if let Some(g) = self.result_paths.iter().find(|g| g.is_empty() || g.len() > MAX_GLOB || g.starts_with('/') || g.contains("..") || g.contains('\\') || g.contains(':')) {
            return Err(format!("tests.result_paths has {g:?}: a path inside the checkout, written with `/`, no `..`, at most {MAX_GLOB} characters"));
        }
        if self.seen_per_repo < SEEN_PER_REPO_MIN || self.seen_per_repo > SEEN_PER_REPO_MAX {
            return Err(format!("tests.seen_per_repo is {}: from 1000 to 1000000 entries for each repository", self.seen_per_repo));
        }
        if !self.notify_url.is_empty() && !(self.notify_url.starts_with("http://") || self.notify_url.starts_with("https://")) {
            return Err(format!("tests.notify_url is {}: an http:// or https:// address, or empty", masked(&self.notify_url)));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_repository_in_off_or_prevent_off_has_no_call_out_whatever_the_case_of_its_name() {
        let t = Tests { off: vec!["Own/Off".into()], prevent_off: vec!["own/prevent".into()], ..Tests::default() };
        assert!(t.prevention_off("own/off") && t.prevention_off("OWN/PREVENT") && !t.prevention_off("own/other"));
    }

    #[test]
    fn what_the_settings_refuse() {
        assert!(Tests::default().check().is_ok());
        let bad = |t: Tests| t.check().unwrap_err();
        assert!(Tests { rerun_attempts: MAX_RERUN_ATTEMPTS, rerun_budget_mins: MAX_BUDGET_MINS, ..Tests::default() }.check().is_ok());
        assert!(bad(Tests { rerun_attempts: 21, ..Tests::default() }).contains("from 1 to 20"));
        assert!(bad(Tests { rerun_attempts: 0, ..Tests::default() }).contains("from 1 to 20"));
        assert!(Tests { rerun_new: 5, ..Tests::default() }.check().is_ok());
        assert!(bad(Tests { rerun_new: 6, ..Tests::default() }).contains("tests.rerun_new"));
        assert!(bad(Tests { rerun_budget_mins: 0, ..Tests::default() }).contains("no budget"));
        assert!(bad(Tests { rerun_budget_mins: 1_000_000, ..Tests::default() }).contains("at most 100000"));
        assert!(Tests { rerun_budget_mins: 0, rerun_flaky: false, ..Tests::default() }.check().is_ok());
        assert!(Tests { rerun_budget_mins: 0, rerun_budget_percent: 5, ..Tests::default() }.check().is_ok());
        assert!(Tests { rerun_budget_percent: MAX_BUDGET_PERCENT, no_rerun_jobs: vec!["*::build".into(); MAX_EXCLUSIONS], ..Tests::default() }.check().is_ok());
        assert!(bad(Tests { no_rerun_jobs: vec!["*::build".into(); MAX_EXCLUSIONS + 1], ..Tests::default() }).contains("at most 500"));
        assert!(bad(Tests { rerun_budget_percent: 101, ..Tests::default() }).contains("percent"));
        assert!(bad(Tests { no_rerun_jobs: vec!["build".into()], ..Tests::default() }).contains("owner/name::name"));
        assert!(Tests { no_rerun_tests: vec!["*::t::a".into(), "o/r::b".into()], ..Tests::default() }.check().is_ok());
        assert!(bad(Tests { result_paths: vec!["../x".into()], ..Tests::default() }).contains("inside the checkout"));
        assert!(bad(Tests { result_paths: (0..17).map(|i| format!("r{i}")).collect(), ..Tests::default() }).contains("at most 16"));
        assert!(bad(Tests { notify_url: "ftp://x".into(), ..Tests::default() }).contains("http"));
        assert!(bad(Tests { seen_per_repo: 999, ..Tests::default() }).contains("from 1000 to 1000000"));
        assert!(bad(Tests { seen_per_repo: 1_000_001, ..Tests::default() }).contains("from 1000 to 1000000"));
    }
}
