//! `ci-pool tests`: the test results jobs leave, and the quarantine list.
use crate::mcp::{Ctx, Tool};
use crate::testscmd::{Filter, Quar, What};
use clap::{Args, Subcommand};
use serde_json::{json, Value};

#[derive(Subcommand, Debug)]
pub enum Cmd {
    /// Test results: which tests are flaky or broken, one test's history, and the quarantine list
    #[command(display_order = 7)]
    Tests(Tests),
}

pub fn run(cmd: Cmd, needs: crate::config::Needs) -> i32 {
    match cmd {
        Cmd::Tests(a) => {
            let what = match a.sub {
                Some(TestsCmd::Quarantine { cmd }) => What::Quarantine(match cmd {
                    Quarantine::Add { tests, repo, job, branch, reason, by, days, skip } => Quar::Add { tests, repo, job, branch, reason, by, days, skip },
                    Quarantine::Rm { tests, id, repo, job, branch, by } => Quar::Rm { tests, id, repo, job, branch, by },
                    Quarantine::List { json, all } => Quar::List { json, all },
                    Quarantine::Log { lines } => Quar::Log { lines },
                    Quarantine::Prune { apply } => Quar::Prune { apply },
                }),
                Some(TestsCmd::Settings) => What::Settings,
                Some(TestsCmd::Log { lines, json }) => What::Log { lines, json },
                Some(TestsCmd::Trend { days, json }) => What::Trend { days, json },
                Some(TestsCmd::Show { test, repo, json, prompt }) => What::Show { test, repo, json, prompt },
                None => What::List { filter: Filter { repo: a.repo, branch: a.branch, job: a.job, states: states(a.state.as_deref()), quarantined: a.quarantined, test: a.test, workflow: a.workflow, impact: a.impact, active: a.active }, json: a.json },
            };
            crate::testscmd::cmd(&crate::cli::Conf { config: a.config.clone() }.path(needs), &what)
        }
    }
}

/// `flaky, broken` as words (the same reading for the command and the tool).
fn states(s: Option<&str>) -> Vec<String> {
    s.iter().flat_map(|s| s.split(',')).map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect()
}

/// `tests`: what the pool knows of the test results jobs leave (JUnit files in the checkout).
#[derive(Args, Debug, PartialEq)]
pub struct Tests {
    /// The config file (default: ci-pool.toml beside the program; a listing falls back to the registered service's, a quarantine edit does not)
    #[arg(long, value_name = "FILE", global = true)]
    pub config: Option<String>,
    #[command(subcommand)]
    pub sub: Option<TestsCmd>,
    /// Only this repository (owner/name)
    #[arg(long)]
    pub repo: Option<String>,
    /// Only this branch
    #[arg(long)]
    pub branch: Option<String>,
    /// Only this job
    #[arg(long)]
    pub job: Option<String>,
    /// Which health: flaky, broken, dormant, healthy, all (comma separated; default flaky,broken)
    #[arg(long)]
    pub state: Option<String>,
    /// Only tests that are quarantined
    #[arg(long)]
    pub quarantined: bool,
    /// Only tests whose name contains this
    #[arg(long)]
    pub test: Option<String>,
    /// Only this workflow file (ci.yml)
    #[arg(long)]
    pub workflow: Option<String>,
    /// Only this impact on CI: low, medium or high
    #[arg(long, value_parser = ["low", "medium", "high"])]
    pub impact: Option<String>,
    /// Only tests nobody has dealt with yet: not quarantined or skipped
    #[arg(long)]
    pub active: bool,
    /// The same as JSON
    #[arg(long)]
    pub json: bool,
}

#[derive(Subcommand, Debug, PartialEq)]
pub enum TestsCmd {
    /// One test's history: failure rate over the kept records, first and last seen, its jobs, its health
    Show {
        /// The test's name (exact, or a part of it)
        test: String,
        #[arg(long)]
        repo: Option<String>,
        #[arg(long)]
        json: bool,
        /// Print a prompt for an agent that is to fix this test: its recent failures, health history and where it runs, with the rule that the fix may not delete or skip it
        #[arg(long)]
        prompt: bool,
    },
    /// Tests whose failure does not make a run red: add, remove, list
    Quarantine {
        #[command(subcommand)]
        cmd: Quarantine,
    },
    /// The test settings in force
    Settings,
    /// Every automatic change of a test's state, newest last: flaky, broken, dormant, healthy, automatic quarantine on or off, runs an excuse let through, changes of the [tests] settings
    Log {
        #[arg(long, default_value_t = 50)]
        lines: usize,
        #[arg(long)]
        json: bool,
    },
    /// States per day from that log, and how many pull requests an excuse unblocked
    Trend {
        /// The last this many days (0: all that is kept)
        #[arg(long, default_value_t = 14)]
        days: u64,
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand, Debug, PartialEq)]
pub enum Quarantine {
    /// Quarantine tests (or --skip them: the pool cannot stop a test from running, so it is listed apart)
    Add {
        #[arg(required = true)]
        tests: Vec<String>,
        /// owner/name, or * for every repository
        #[arg(long)]
        repo: String,
        #[arg(long)]
        job: Option<String>,
        #[arg(long)]
        branch: Option<String>,
        /// Why: the next person has to know
        #[arg(long)]
        reason: String,
        /// Who adds it (default: the Windows user)
        #[arg(long)]
        by: Option<String>,
        /// Expires after this many days (default: never)
        #[arg(long, value_parser = clap::value_parser!(u64).range(1..=3650))]
        days: Option<u64>,
        #[arg(long)]
        skip: bool,
    },
    /// Take tests out of quarantine
    Rm {
        tests: Vec<String>,
        /// The entry's number, as `list` shows it
        #[arg(long)]
        id: Option<u32>,
        #[arg(long)]
        repo: Option<String>,
        #[arg(long)]
        job: Option<String>,
        #[arg(long)]
        branch: Option<String>,
        #[arg(long)]
        by: Option<String>,
    },
    /// The entries (the config's too)
    List {
        #[arg(long)]
        json: bool,
        /// Also the expired
        #[arg(long)]
        all: bool,
    },
    /// Who changed what, newest last
    Log {
        #[arg(long, default_value_t = 50)]
        lines: usize,
    },
    /// Entries that expired or whose test no longer runs; removes them only with --apply
    Prune {
        #[arg(long)]
        apply: bool,
    },
}

/// This part's MCP tools: reads of what its commands read.
pub fn tools() -> Vec<Tool> {
    vec![Tool {
        order: 6,
        call: tests,
        name: "tests",
        description: "Test results the pool keeps from JUnit files in job checkouts: which tests are flaky, broken or dormant (default flaky and broken) with their failure counts and confidence, and the quarantine entry that covers each. With `test`, one test's history instead: failure rate over the kept records with its 95% interval, first and last seen, its jobs, its health per branch. Same as `ci-pool tests --json` and `ci-pool tests show`; reads files on this machine only.",
        input_schema: json!({"type": "object", "properties": {
            "test": {"type": "string", "description": "A test's name (exact or a part): its history."},
            "repo": {"type": "string", "description": "owner/name"},
            "branch": {"type": "string"},
            "job": {"type": "string"},
            "workflow": {"type": "string", "description": "The workflow file, e.g. ci.yml."},
            "impact": {"type": "string", "enum": ["low", "medium", "high", "unknown"], "description": "How much the test's failures cost CI."},
            "active": {"type": "boolean", "description": "Only tests that are neither quarantined nor skipped."},
            "view": {"type": "string", "enum": ["log", "trend", "prompt", "settings"], "description": "prompt: for `test`, text for an agent to fix it (failures, health, where it runs, the fix may not delete or skip it); settings: effective test settings and rerun budget used, as in `ci-pool tests settings`; log: the last `lines` changes of tests' states; trend: states per day over `days` days (0: all kept) and the pull requests an excuse unblocked."},
            "lines": {"type": "integer", "minimum": 1, "maximum": 1000},
            "days": {"type": "integer", "minimum": 0, "maximum": 3650},
            "state": {"type": "string", "description": "flaky, broken, dormant, healthy or all; comma separated. Default flaky,broken."},
            "quarantined": {"type": "boolean", "description": "Only tests that are quarantined."}
        }, "additionalProperties": false}),
    }]
}

fn tests(c: &Ctx, args: &Value) -> Result<Value, String> {
    let cfg = crate::settings::load_cfg(&c.config)?;
    let text = |k: &str| match args.get(k) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.clone())),
        Some(_) => Err(format!("{k} is a string")),
    };
    let at = crate::util::now();
    match text("view")?.as_deref() {
        Some("prompt") => {
            let test = text("test")?.ok_or("view prompt needs a test")?;
            let history = crate::testscmd::show(&cfg, text("repo")?.as_deref(), &test, at)?;
            return Ok(json!({"prompt": crate::testscmd::render_prompt(&history)}));
        }
        Some("settings") => return Ok(json!({"settings": crate::testscmd::state_words(&cfg, at)})),
        Some("log") => return crate::testscmd::log_view(&cfg, args.get("lines").and_then(Value::as_u64).unwrap_or(50) as usize),
        Some("trend") => return crate::testscmd::trend_view(&cfg, args.get("days").and_then(Value::as_u64).unwrap_or(14), at),
        Some(other) => return Err(format!("view is log, trend, prompt or settings, not {other}")),
        None => {}
    }
    if let Some(test) = text("test")? {
        return crate::testscmd::show(&cfg, text("repo")?.as_deref(), &test, at);
    }
    let f = Filter {
        repo: text("repo")?,
        branch: text("branch")?,
        job: text("job")?,
        states: states(text("state")?.as_deref()),
        quarantined: args.get("quarantined").and_then(Value::as_bool).unwrap_or(false),
        test: None,
        workflow: text("workflow")?,
        impact: text("impact")?,
        active: args.get("active").and_then(Value::as_bool).unwrap_or(false),
    };
    crate::testscmd::list(&cfg, &f, at)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::testing::part;

    fn cmd(line: &str) -> Cmd {
        part::<Cmd>(line).unwrap_or_else(|e| panic!("{line}: {e}"))
    }

    #[test]
    fn the_tests_command_lists_shows_and_manages_the_quarantine() {
        let Cmd::Tests(t) = cmd("tests --repo o/r --state flaky,broken --quarantined --json --config c");
        assert!(t.sub.is_none() && t.json && t.quarantined && t.repo.as_deref() == Some("o/r") && t.state.as_deref() == Some("flaky,broken") && t.config.as_deref() == Some("c"));
        let Cmd::Tests(t) = cmd("tests show a::t --repo o/r");
        assert_eq!(t.sub, Some(TestsCmd::Show { test: "a::t".into(), repo: Some("o/r".into()), json: false, prompt: false }));
        let Cmd::Tests(t) = cmd("tests quarantine add a::t b::u --repo o/r --reason slow --days 7 --config c");
        assert_eq!(t.config.as_deref(), Some("c"), "--config works after the subcommand too");
        assert_eq!(
            t.sub,
            Some(TestsCmd::Quarantine { cmd: Quarantine::Add { tests: vec!["a::t".into(), "b::u".into()], repo: "o/r".into(), job: None, branch: None, reason: "slow".into(), by: None, days: Some(7), skip: false } })
        );
        let Cmd::Tests(t) = cmd("tests quarantine rm --id 3");
        assert!(matches!(t.sub, Some(TestsCmd::Quarantine { cmd: Quarantine::Rm { id: Some(3), .. } })));
        assert!(matches!(cmd("tests quarantine list --json"), Cmd::Tests(Tests { sub: Some(TestsCmd::Quarantine { cmd: Quarantine::List { json: true, all: false } }), .. })));
        assert!(part::<Cmd>("tests quarantine add a::t --repo o/r").is_err(), "a reason is required");
        assert!(part::<Cmd>("tests quarantine add --repo o/r --reason x").is_err(), "a test is required");
    }

    #[test]
    fn states_are_words_split_on_commas() {
        assert_eq!(states(Some("flaky, broken,,")), vec!["flaky", "broken"]);
        assert!(states(None).is_empty());
    }

    fn mcp_setup() -> (std::path::PathBuf, Ctx) {
        let (d, cfg) = crate::testscmd::tests::setup();
        let file = d.join("ci-pool.toml");
        let config = crate::config::DEFAULTS
            .replace("state_dir = \"\"", &format!("state_dir = {:?}", cfg.state_dir.replace('\\', "/")))
            .replace("rerun_budget_mins = 240", "rerun_budget_mins = 42");
        std::fs::write(&file, config).unwrap();
        (d, Ctx { config: file.to_str().unwrap().to_string() })
    }

    fn call_tests(ctx: &Ctx, args: Value) -> Value {
        let request = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": "tests", "arguments": args}});
        let reply = crate::mcp::handle(&request.to_string(), &crate::mcp::tools::list(), ctx).unwrap();
        let mut response: Value = serde_json::from_str(&reply).unwrap();
        assert_eq!(response["result"]["isError"], false, "{reply}");
        response["result"]["structuredContent"].take()
    }

    #[test]
    fn the_mcp_prompt_view_requires_a_test_and_returns_its_fix_prompt() {
        let (d, ctx) = mcp_setup();
        let answer = call_tests(&ctx, json!({"view": "prompt", "test": "a::t", "repo": "o/r"}));
        let prompt = answer["prompt"].as_str().unwrap();
        assert!(prompt.contains("Fix the test `a::t` in o/r.") && prompt.contains("Jobs it runs in: linux") && prompt.contains("Do not delete the test"), "{prompt}");
        assert_eq!(tests(&ctx, &json!({"view": "prompt"})).unwrap_err(), "view prompt needs a test");
        std::fs::remove_dir_all(d).unwrap();
    }

    #[test]
    fn the_mcp_settings_view_shows_the_effective_budget_and_rerun_spend() {
        let (d, ctx) = mcp_setup();
        let dir = d.to_str().unwrap();
        let mut ledger = crate::flaky::Ledger::load_checked(dir).unwrap();
        ledger.spend("o/r", 600, crate::util::now());
        ledger.save(dir, false).unwrap();
        let answer = call_tests(&ctx, json!({"view": "settings"}));
        let settings = answer["settings"].as_str().unwrap();
        assert!(settings.contains("rerun_budget_mins = 42") && settings.contains("reruns of o/r: 10 min today of 42 min"), "{settings}");
        std::fs::remove_dir_all(d).unwrap();
    }

    #[test]
    fn the_mcp_tool_answers_what_the_command_prints_and_refuses_what_is_not_a_string() {
        let (d, ctx) = mcp_setup();
        let v = tests(&ctx, &json!({"state": "all"})).unwrap();
        assert_eq!(v["tests"][0]["test"], "a::t");
        let one = tests(&ctx, &json!({"test": "a::t", "repo": "o/r"})).unwrap();
        assert_eq!(one["matches"][0]["history"]["red"], 1);
        assert!(tests(&ctx, &json!({"repo": 5})).unwrap_err().contains("repo is a string"));
        assert!(crate::mcp::tools::list().iter().any(|t| t.name == "tests" && !t.description.is_empty()));
        std::fs::remove_dir_all(d).unwrap();
    }
}
