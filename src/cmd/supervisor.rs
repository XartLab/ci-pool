//! The supervisor and the commands that read or drive it.
use crate::cli::Conf;
use crate::mcp::tools::{json_of, none};
use crate::mcp::{Ctx, Tool};
use serde_json::{json, Value};
use clap::{Args, Subcommand};


#[derive(Subcommand, Debug)]
pub enum Cmd {
    /// The supervisor: what the scheduled task runs
    #[command(display_order = 1)]
    Run(Run),
    /// One pass of the supervisor
    #[command(display_order = 2)]
    Once(Run),
    /// Serve another repository: writes the pull request that moves its jobs to the pool
    #[command(display_order = 3)]
    Add(Add),
    /// The merge queue on its own; changes nothing on GitHub without --write
    #[command(display_order = 5)]
    Queue(Queue),
    /// The whole chain, each failure with its fix
    #[command(display_order = 14)]
    Doctor(Conf),
    /// What the supervisor last wrote to status.json, as text
    #[command(display_order = 18)]
    Status(Conf),
    /// OK or FAIL for a monitor: is the supervisor alive and its queue moving
    #[command(display_order = 19)]
    Health(Health),
    /// Stop leftover job units in the distro and remove the runners the pool registered
    #[command(display_order = 20)]
    Cleanup(Conf),
    /// Run one stand-in job through the pool
    #[command(display_order = 21)]
    Selftest(Selftest),
}

pub fn run(cmd: Cmd, needs: crate::config::Needs) -> i32 {
    match cmd {
        Cmd::Run(a) => crate::supervisor::run(&a, false, needs),
        Cmd::Once(a) => crate::supervisor::run(&a, true, needs),
        Cmd::Add(a) => crate::supervisor::add(&a, needs),
        Cmd::Queue(mut a) => match (a.sub.take_if(|s| matches!(s, QueueSub::View(_))), a.dogstatsd) {
            (Some(QueueSub::View(v)), _) => super::queueview::run(v, &a.conf, needs),
            (_, true) => super::queueview::dogstatsd(&a.conf, a.days, a.to.as_deref().unwrap_or(""), needs),
            (_, false) => crate::supervisor::queue(&a, needs),
        },
        Cmd::Doctor(a) => crate::supervisor::doctor(&a, needs),
        Cmd::Status(a) => crate::supervisor::status(&a, needs),
        Cmd::Health(a) => crate::supervisor::health(&a, needs),
        Cmd::Cleanup(a) => crate::supervisor::cleanup(&a, needs),
        Cmd::Selftest(a) => crate::supervisor::selftest(&a, needs),
    }
}

#[derive(Args, Debug, PartialEq)]
pub struct Run {
    #[command(flatten)]
    pub conf: Conf,
    #[arg(long)]
    pub spawn: bool,
}

#[derive(Args, Debug, PartialEq)]
pub struct Add {
    /// `owner/name` or an organization
    #[arg(allow_hyphen_values = true)]
    pub scope: String,
    #[command(flatten)]
    pub conf: Conf,
    /// Print the edit and change nothing
    #[arg(long)]
    pub dry_run: bool,
    /// Add the repository without opening the pull request
    #[arg(long)]
    pub no_pr: bool,
    /// Treat the repository as public
    #[arg(long)]
    pub public: bool,
}

#[derive(Args, Debug, PartialEq)]
#[command(args_conflicts_with_subcommands = true)]
pub struct Queue {
    /// Stop the queue by hand and see what stops it (pause, resume, freeze, holds, zones), or look
    /// at what it holds (status, show)
    #[command(subcommand)]
    pub sub: Option<QueueSub>,
    #[command(flatten)]
    pub conf: Conf,
    /// Land pull requests (without it: say what would be done)
    #[arg(long)]
    pub write: bool,
    /// One pass, then exit
    #[arg(long)]
    pub once: bool,
    /// Show the queue's numbers (merged rate, queue time, CI runs, exits, ...) from its event log, and exit
    #[arg(long)]
    pub stats: bool,
    /// With --stats: how many days back
    #[arg(long, default_value_t = 7, value_parser = clap::value_parser!(u64).range(1..=90))]
    pub days: u64,
    /// With --stats: the same numbers as JSON
    #[arg(long)]
    pub json: bool,
    /// With --stats: each queue's numbers as DogStatsD gauges (for a Datadog agent), one line each
    #[arg(long, requires = "stats")]
    pub dogstatsd: bool,
    /// With --dogstatsd: send the gauges over UDP to this HOST:PORT instead of printing them
    #[arg(long, value_name = "ADDR", requires = "dogstatsd")]
    pub to: Option<String>,
    /// What batch size and how many checks at once fit your own figures, and exit: CI minutes per run, the share of runs that pass (0-1), pull requests merged per hour, CI to spend in percent (100: one run per pull request)
    #[arg(long, num_args = 4, value_names = ["CI_MINUTES", "PASS_RATE", "MERGES_PER_HOUR", "USAGE_PCT"])]
    pub advise: Option<Vec<f64>>,
}

/// The commands under `queue`: the ones that stop it by hand and the views of what it holds.
#[derive(Subcommand, Debug, PartialEq)]
pub enum QueueSub {
    #[command(flatten)]
    Hold(crate::cmd::holds::Hold),
    #[command(flatten)]
    View(super::queueview::View),
}

#[derive(Args, Debug, PartialEq)]
pub struct Health {
    #[command(flatten)]
    pub conf: Conf,
    #[arg(long, default_value_t = 120)]
    pub max_age: u64,
    #[arg(long, default_value_t = 7200)]
    pub max_queue_secs: u64,
}

#[derive(Args, Debug, PartialEq)]
pub struct Selftest {
    #[command(flatten)]
    pub conf: Conf,
    #[arg(long, default_value_t = 2)]
    pub threads: u32,
    #[arg(long)]
    pub no_cpus: bool,
    #[arg(long, default_value_t = 512)]
    pub mem_mb: u64,
    #[arg(long, allow_hyphen_values = true)]
    pub repo: Option<String>,
    #[arg(long, default_value_t = 120)]
    pub max_secs: u64,
    #[arg(long)]
    pub real_paths: bool,
    #[arg(long, allow_hyphen_values = true, default_value = "job")]
    pub payload: String,
    #[arg(long, default_value_t = 0.0)]
    pub close_after: f64,
    #[arg(long, default_value_t = 0.0)]
    pub kill_after: f64,
}

/// This part's MCP tools: reads of what its commands read.
pub fn tools() -> Vec<Tool> {
    vec![
        Tool { order: 0, call: status, name: "status", description: "What the supervisor last wrote to status.json: its running jobs, slots, memory, what waits and why (`why`), the job sizes learned so far (`sizes`), memory held against the budget (`memory`), free space per drive against its floor (`disks`), the merge queues (`merge_queue`), the last 24 hours (`day`), the parts that failed and were contained (`parts`), a token GitHub refuses (`token_rejected`), a config that does not reload (`reload`) and, first of all, what needs a person now (`attention`: key, since, message, fix; read from attention.json, `attention_written` says when). Same data as `ci-pool status`. Reads files only.", input_schema: none() },
        Tool { order: 2, call: doctor, name: "doctor", description: "Walks the whole chain (config, guest binary, GitHub token and scale sets, memory, disk, runner versions, merge queue, supervisor) and returns every check with level PASS, WARN or FAIL and, for the others, the fix. Same as `ci-pool doctor`.", input_schema: none() },
        Tool { order: 4, call: queue_plan, name: "queue_plan", description: "What the merge queue would do right now, one entry per queue with work, in the words of `ci-pool queue --once`. Changes nothing on GitHub and writes no state.", input_schema: none() },
        Tool {
                order: 5,
                call: queue_stats,
                name: "queue_stats",
                description: "The merge queue's numbers over the last days from local logs, including command attempts by kind and trigger, merged rate, queue time and its breakdown, CI runs and runtime, exits by reason, CI failure rate, bisections, reruns, queue size, batch size and per-day trend. Same as `ci-pool queue --stats --json`.",
                input_schema: json!({"type": "object", "properties": {"days": {"type": "integer", "minimum": 1, "maximum": 90, "default": 7, "description": "How many days back."}}, "additionalProperties": false}),
            },
        Tool { order: 8, call: queue_holds, name: "queue_holds", description: "What stops the merge queue: pauses, freezes (written in the config and made by `ci-pool queue freeze`) with whether each is in force now, the merge schedules, and the latest changes with their reasons. Same as `ci-pool queue holds --json`; reads files on this machine only.", input_schema: none() },
    ]
}

fn status(c: &Ctx, _: &Value) -> Result<Value, String> {
    crate::supervisor::status_value(&c.config)
}

fn doctor(c: &Ctx, _: &Value) -> Result<Value, String> {
    let mut checks = Vec::new();
    let failed = crate::supervisor::doctor_checks(&c.config, &mut |c| checks.push(c.clone()));
    Ok(json!({"ok": failed == 0, "checks": checks}))
}

fn queue_plan(c: &Ctx, _: &Value) -> Result<Value, String> {
    Ok(json!({"queues": crate::supervisor::queue_plan(&c.config)?}))
}

fn queue_holds(c: &Ctx, _: &Value) -> Result<Value, String> {
    json_of(&crate::supervisor::queue_holds(&c.config)?)
}

fn queue_stats(c: &Ctx, args: &Value) -> Result<Value, String> {
    let days = match args.get("days") {
        None | Some(Value::Null) => 7,
        Some(v) => v.as_u64().filter(|n| (1..=90).contains(n)).ok_or("days is an integer from 1 to 90")?,
    };
    json_of(&crate::supervisor::queue_stats(&c.config, days)?.0)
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
    fn config_only_commands() {
        for name in ["doctor", "status", "cleanup"] {
            let (bare, with) = (cmd(name), cmd(&format!("{name} --config D:/a.toml")));
            let get = |c: Cmd| match c {
                Cmd::Doctor(x) | Cmd::Status(x) | Cmd::Cleanup(x) => x,
                other => panic!("{other:?}"),
            };
            assert_eq!(get(bare), Conf::default(), "{name}");
            assert_eq!(get(with), conf("D:/a.toml"), "{name}");
        }
    }

    #[test]
    fn supervisor_commands() {
        // The scheduled task: `run --config {config}`.
        let Cmd::Run(r) = cmd("run --config C:/pool/ci-pool.toml") else { panic!() };
        assert_eq!(r, Run { conf: conf("C:/pool/ci-pool.toml"), spawn: false });
        let Cmd::Once(r) = cmd("once --spawn") else { panic!() };
        assert_eq!(r, Run { conf: Conf::default(), spawn: true });
        let Cmd::Health(h) = cmd("health") else { panic!() };
        assert_eq!((h.max_age, h.max_queue_secs), (120, 7200));
        let Cmd::Health(h) = cmd("health --max-age 5 --max-queue-secs 6 --config x") else { panic!() };
        assert_eq!((h.max_age, h.max_queue_secs, h.conf), (5, 6, conf("x")));
    }

    #[test]
    fn add_names_a_repository_or_an_organization() {
        let Cmd::Add(a) = cmd("add acme/web --dry-run --no-pr --public --config c") else { panic!() };
        assert_eq!(a, Add { scope: "acme/web".into(), conf: conf("c"), dry_run: true, no_pr: true, public: true });
        let Cmd::Add(a) = cmd("add --config c my-org") else { panic!() };
        assert_eq!((a.scope.as_str(), a.dry_run), ("my-org", false));
        assert!(part::<Cmd>("add").is_err());
    }

    #[test]
    fn the_queue_and_its_numbers() {
        let Cmd::Queue(q) = cmd("queue --once --write --config c") else { panic!() };
        assert_eq!(q, Queue { sub: None, conf: conf("c"), write: true, once: true, stats: false, days: 7, json: false, dogstatsd: false, to: None, advise: None });
        let Cmd::Queue(q) = cmd("queue") else { panic!() };
        assert_eq!((q.write, q.once, q.stats), (false, false, false));
        let Cmd::Queue(q) = cmd("queue --stats --days 30 --json") else { panic!() };
        assert_eq!((q.stats, q.days, q.json), (true, 30, true));
        assert!(part::<Cmd>("queue --stats --days 0").is_err());
        let Cmd::Queue(q) = cmd("queue --advise 10 0.8 4 100") else { panic!() };
        assert_eq!(q.advise, Some(vec![10.0, 0.8, 4.0, 100.0]));
        assert!(part::<Cmd>("queue --advise 10 0.8").is_err(), "all four figures are needed");
    }

    #[test]
    fn selftest_takes_its_flags() {
        let Cmd::Selftest(s) = cmd("selftest") else { panic!() };
        assert_eq!(s, Selftest { conf: Conf::default(), threads: 2, no_cpus: false, mem_mb: 512, repo: None, max_secs: 120, real_paths: false, payload: "job".into(), close_after: 0.0, kill_after: 0.0 });
        let Cmd::Selftest(s) = cmd("selftest --config c --threads 3 --no-cpus --mem-mb 64 --repo a/b --max-secs 9 --real-paths --payload x --close-after 1.5 --kill-after 2") else { panic!() };
        assert_eq!(s, Selftest { conf: conf("c"), threads: 3, no_cpus: true, mem_mb: 64, repo: Some("a/b".into()), max_secs: 9, real_paths: true, payload: "x".into(), close_after: 1.5, kill_after: 2.0 });
    }
}
