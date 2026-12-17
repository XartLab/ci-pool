//! `ci-pool report`.
use crate::cli::Conf;
use crate::gh::Gh;
use crate::mcp::tools::token;
use crate::mcp::{Ctx, Tool};
use serde_json::{json, Value};
use clap::{Args, Subcommand};


#[derive(Subcommand, Debug)]
pub enum Cmd {
    /// Where CI time goes per repository and step, with fixes
    #[command(display_order = 16)]
    Report(Report),
    /// One score for whether CI of a repository works: results, waits and outages of the last hours
    #[command(display_order = 28)]
    Eval(Eval),
}

pub fn run(cmd: Cmd, needs: crate::config::Needs) -> i32 {
    match cmd {
        Cmd::Report(a) => crate::health::cmd::report(&a.conf.path(needs), a.runs, a.post),
        Cmd::Eval(a) => crate::health::cmd::eval(&a.conf.path(needs), &a.repo, a.hours, a.grace_min, a.log.as_deref(), a.json),
    }
}

#[derive(Args, Debug, PartialEq)]
pub struct Report {
    #[command(flatten)]
    pub conf: Conf,
    #[arg(long, default_value_t = 30)]
    pub runs: usize,
    /// Also keep the health issue current
    #[arg(long)]
    pub post: bool,
}

#[derive(Args, Debug, PartialEq)]
pub struct Eval {
    /// The repository, owner/name
    pub repo: String,
    #[command(flatten)]
    pub conf: Conf,
    /// The window, in hours back from now
    #[arg(long, default_value_t = 24.0)]
    pub hours: f64,
    /// A run that has not ended is judged (as stuck) only after this many minutes
    #[arg(long, default_value_t = 120)]
    pub grace_min: u64,
    /// The pool's log, for the outage (default: ci-pool.log of the config's state directory, when there is one)
    #[arg(long)]
    pub log: Option<String>,
    /// Print the result as JSON
    #[arg(long)]
    pub json: bool,
}

/// This part's MCP tools: reads of what its commands read.
pub fn tools() -> Vec<Tool> {
    vec![
        Tool {
                order: 3,
                call: report,
                name: "report",
                description: "Where CI time goes, per repository, workflow and step, from GitHub's job records: findings with seconds per job, minutes wasted per week and the fix, plus what needs a person. Same as `ci-pool report`; never posts the health issue.",
                input_schema: json!({"type": "object", "properties": {"runs": {"type": "integer", "minimum": 1, "maximum": 100, "default": 30, "description": "How many of the latest completed workflow runs of each repository to read."}}, "additionalProperties": false}),
            },
    ]
}

fn report(c: &Ctx, args: &Value) -> Result<Value, String> {
    let runs = match args.get("runs") {
        None | Some(Value::Null) => 30,
        Some(v) => v.as_u64().filter(|n| (1..=100).contains(n)).ok_or("runs is an integer from 1 to 100")? as usize,
    };
    let gh = Gh::for_program(token(c)?, &crate::mcp::tools::program(c));
    let (cfg, _) = crate::settings::load_full(&c.config, &gh)?;
    let g = crate::health::cmd::gather(&cfg, &gh, runs);
    Ok(json!({"jobs_read": g.jobs.len(), "read_errors": g.errors, "findings": g.findings, "needs_a_person": g.needs, "text": g.body}))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::testing::part;

    fn cmd(line: &str) -> Cmd {
        part::<Cmd>(line).unwrap_or_else(|e| panic!("{line}: {e}"))
    }

    fn conf(path: &str) -> Conf {
        Conf { config: Some(path.to_string()) }
    }

    #[test]
    fn report_takes_its_flags() {
        let Cmd::Report(r) = cmd("report") else { panic!() };
        assert_eq!((r.runs, r.post), (30, false));
        let Cmd::Report(r) = cmd("report --runs 7 --post --config c") else { panic!() };
        assert_eq!(r, Report { conf: conf("c"), runs: 7, post: true });
    }

    #[test]
    fn eval_takes_a_repository_and_its_flags() {
        let Cmd::Eval(e) = cmd("eval o/r") else { panic!() };
        assert_eq!((e.repo.as_str(), e.hours, e.grace_min, e.log, e.json), ("o/r", 24.0, 120, None, false));
        let Cmd::Eval(e) = cmd("eval o/r --hours 72 --grace-min 30 --log l --json --config c") else { panic!() };
        assert_eq!(e, Eval { repo: "o/r".into(), conf: conf("c"), hours: 72.0, grace_min: 30, log: Some("l".into()), json: true });
    }
}
