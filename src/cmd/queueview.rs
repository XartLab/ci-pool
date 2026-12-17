//! `ci-pool queue status` and `ci-pool queue show <pr>`: the merge queue as it stands and one
//! pull request's history, from the files the queue keeps on this machine
//! (`merge_queue::views`), and `queue --stats --dogstatsd [--to ADDR]`: its numbers as metrics
//! (`merge_queue::metrics`). They read files only: no GitHub call, nothing written, nothing sent
//! except the metrics to the address given. Subcommands of the supervisor part's `queue`.
use crate::cli::Conf;
use crate::config::Needs;
use crate::mcp::tools::json_of;
use crate::mcp::{Ctx, Tool};
use clap::{Args, Subcommand};
use merge_queue::views::{self, Board, Story};
use serde_json::{json, Value};

#[derive(Subcommand, Debug, PartialEq)]
pub enum View {
    /// What each queue holds now: the batch under test, who waits and for what, the estimate
    #[command(display_order = 1)]
    Status(Status),
    /// One pull request: where it stands and what the queue did with it, from its event log
    #[command(display_order = 2)]
    Show(Show),
}

#[derive(Args, Debug, PartialEq)]
pub struct Status {
    #[command(flatten)]
    pub conf: Conf,
    /// Only this repository (owner/name)
    #[arg(long, allow_hyphen_values = true)]
    pub repo: Option<String>,
    /// Only queues landing on this base branch
    #[arg(long, allow_hyphen_values = true)]
    pub branch: Option<String>,
    /// The same as JSON
    #[arg(long)]
    pub json: bool,
}

#[derive(Args, Debug, PartialEq)]
pub struct Show {
    /// The pull request's number
    pub pr: u64,
    #[command(flatten)]
    pub conf: Conf,
    /// Only this repository (owner/name)
    #[arg(long, allow_hyphen_values = true)]
    pub repo: Option<String>,
    /// The same as JSON
    #[arg(long)]
    pub json: bool,
}

/// The config named after the subcommand, else the one named before it.
fn path(own: &Conf, outer: &Conf, needs: Needs) -> String {
    if own.config.is_some() { own.path(needs) } else { outer.path(needs) }
}

pub fn run(v: View, outer: &Conf, needs: Needs) -> i32 {
    let out = match &v {
        View::Status(a) => status(&path(&a.conf, outer, needs), a.repo.as_deref(), a.branch.as_deref()).map(|(b, bad)| (if a.json { pretty(&status_json(&b)) } else { views::render_status(&b, now()) }, bad)),
        View::Show(a) => show(&path(&a.conf, outer, needs), a.pr, a.repo.as_deref()).map(|(s, bad)| (if a.json { pretty(&show_json(a.pr, &s)) } else { views::render_show(a.pr, &s) }, bad)),
    };
    match out {
        Ok((text, bad)) => {
            print!("{text}");
            if bad > 0 {
                eprintln!("queue: {bad} file(s) or log line(s) of the queue could not be read and were left out");
            }
            0
        }
        Err(e) => {
            eprintln!("queue: {e}");
            2
        }
    }
}

fn now() -> u64 {
    crate::util::now()
}

fn pretty(v: &Value) -> String {
    serde_json::to_string_pretty(v).unwrap_or_default() + "\n"
}

fn queue_dir(path: &str) -> Result<(String, usize), String> {
    let cfg = crate::settings::load_cfg(path)?;
    Ok((format!("{}/queue", cfg.state_dir), cfg.queue.batch_max))
}

/// Every queue of the install that matches, as it stands now, and how much could not be read.
pub fn status(path: &str, repo: Option<&str>, branch: Option<&str>) -> Result<(Vec<Board>, usize), String> {
    let (dir, batch_max) = queue_dir(path)?;
    let (all, bad) = merge_queue::holds::queue_files(&dir);
    let at = now();
    Ok((all.iter().filter(|f| views::matches(&f.queue, repo, branch)).map(|f| views::board(f, batch_max, at)).collect(), bad))
}

/// One pull request in every queue that knows it (or the one of `repo`).
pub fn show(path: &str, pr: u64, repo: Option<&str>) -> Result<(Vec<Story>, usize), String> {
    let (dir, batch_max) = queue_dir(path)?;
    let (all, bad) = merge_queue::holds::queue_files(&dir);
    let mine: Vec<_> = all.into_iter().filter(|f| views::matches(&f.queue, repo, None)).collect();
    Ok((views::stories(&mine, pr, batch_max, now()), bad))
}

/// What `--json` prints and `queue_status` returns: the queues with something in them.
pub fn status_json(boards: &[Board]) -> Value {
    let shown: Vec<&Board> = boards.iter().filter(|b| !b.is_empty()).collect();
    json!({"empty": shown.is_empty(), "queues": shown})
}

pub fn show_json(pr: u64, stories: &[Story]) -> Value {
    json!({"pr": pr, "queues": stories})
}

/// Where a window of `days` up to `at` starts: from one day to as many as the event log keeps.
fn window(days: u64, at: u64) -> Result<u64, String> {
    let most = merge_queue::events::KEEP_SECS / 86400;
    match days.checked_mul(86400) {
        Some(secs) if (1..=most).contains(&days) => Ok(at.saturating_sub(secs)),
        _ => Err(format!("--days is a number of days from 1 to {most} (what the event log keeps), not {days}")),
    }
}

/// `queue --stats --dogstatsd [--to HOST:PORT]`: the numbers of each queue as DogStatsD gauges,
/// printed, or sent to the address.
pub fn dogstatsd(conf: &Conf, days: u64, to: &str, needs: Needs) -> i32 {
    let at = now();
    let from = match window(days, at) {
        Ok(f) => f,
        Err(e) => {
            eprintln!("queue: {e}");
            return 2;
        }
    };
    let dir = match queue_dir(&conf.path(needs)) {
        Ok((d, _)) => d,
        Err(e) => {
            eprintln!("queue: {e}");
            return 2;
        }
    };
    let (evs, bad) = merge_queue::events::read_dir(&dir);
    let lines = merge_queue::metrics::dogstatsd(&merge_queue::metrics::per_queue(&evs, from, at), days);
    if bad > 0 {
        eprintln!("queue: {bad} line(s) of the event log could not be read and were left out");
    }
    if to.is_empty() {
        print!("{lines}");
        return 0;
    }
    // Looked up once: every datagram goes to the same address.
    match merge_queue::metrics::resolve(to).and_then(|a| merge_queue::metrics::send(a, &lines)) {
        Ok(n) => {
            println!("sent {n} gauges to {to}");
            0
        }
        Err(e) => {
            eprintln!("queue: {e}");
            1
        }
    }
}

/// This part's MCP tools: reads of what its commands read.
pub fn tools() -> Vec<Tool> {
    vec![
        Tool {
            order: 8,
            call: queue_status,
            name: "queue_status",
            description: "The merge queues as they stand, from the files the queue keeps on this machine: per queue the batch under test (members, how long it has run, attempt, estimate), every pull request waiting with its position, what it waits for, how long it has been queued and its estimated time to merge, and the average a batch takes that the estimate comes from. Only queues with something in them; `empty` when none has. Same as `ci-pool queue status --json`; reads files only.",
            input_schema: json!({"type": "object", "properties": {
                "repo": {"type": "string", "description": "owner/name: only this repository."},
                "branch": {"type": "string", "description": "Only queues landing on this base branch."}
            }, "additionalProperties": false}),
        },
        Tool {
            order: 9,
            call: queue_show,
            name: "queue_show",
            description: "One pull request in the merge queue: where it stands now (null when it is not in the queue) and its history from the queue's event log (entered, batches started and ended, reruns, splits, merged or left with the reason), per queue that knows it. Same as `ci-pool queue show <pr> --json`; reads files only.",
            input_schema: json!({"type": "object", "properties": {
                "pr": {"type": "integer", "minimum": 1, "description": "The pull request's number."},
                "repo": {"type": "string", "description": "owner/name, when the number is known in several repositories."}
            }, "required": ["pr"], "additionalProperties": false}),
        },
    ]
}

fn text(args: &Value, k: &str) -> Result<Option<String>, String> {
    match args.get(k) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.clone())),
        Some(_) => Err(format!("{k} is a string")),
    }
}

fn queue_status(c: &Ctx, args: &Value) -> Result<Value, String> {
    let (boards, _) = status(&c.config, text(args, "repo")?.as_deref(), text(args, "branch")?.as_deref())?;
    Ok(status_json(&boards))
}

fn queue_show(c: &Ctx, args: &Value) -> Result<Value, String> {
    let pr = args.get("pr").and_then(Value::as_u64).filter(|n| *n > 0).ok_or("pr is a pull request number")?;
    let (stories, _) = show(&c.config, pr, text(args, "repo")?.as_deref())?;
    json_of(&show_json(pr, &stories))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::testing::part;
    use crate::cmd::supervisor::{Cmd, QueueSub};

    fn queue(line: &str) -> crate::cmd::supervisor::Queue {
        match part::<Cmd>(line).unwrap_or_else(|e| panic!("{line}: {e}")) {
            Cmd::Queue(q) => q,
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn status_and_show_are_subcommands_of_queue_and_its_flags_still_work() {
        let q = queue("queue status --branch main --repo o/r --json --config c");
        assert_eq!(q.sub, Some(QueueSub::View(View::Status(Status { conf: Conf { config: Some("c".into()) }, repo: Some("o/r".into()), branch: Some("main".into()), json: true }))));
        let q = queue("queue show 12 --repo o/r");
        assert_eq!(q.sub, Some(QueueSub::View(View::Show(Show { pr: 12, conf: Conf::default(), repo: Some("o/r".into()), json: false }))));
        // The flags of `queue` itself are not taken with one of its commands, as for `pause`: the
        // config is given to the command.
        assert!(part::<Cmd>("queue --config outer show 12").is_err() && part::<Cmd>("queue --write pause --reason x").is_err());
        let q = queue("queue --once --write");
        assert_eq!((q.sub, q.once, q.write), (None, true, true));
        assert!(part::<Cmd>("queue show").is_err());
        assert!(part::<Cmd>("queue show x").is_err());
        let q = queue("queue --stats --dogstatsd");
        assert_eq!((q.dogstatsd, q.to), (true, None));
        let q = queue("queue --stats --dogstatsd --to 127.0.0.1:8125");
        assert_eq!(q.to.as_deref(), Some("127.0.0.1:8125"));
        assert!(!queue("queue --stats").dogstatsd);
        assert!(part::<Cmd>("queue --dogstatsd").is_err());
        assert!(part::<Cmd>("queue --stats --to 127.0.0.1:8125").is_err());
    }

    #[test]
    fn the_config_after_the_subcommand_wins() {
        let (own, outer) = (Conf { config: Some("a".into()) }, Conf { config: Some("b".into()) });
        assert_eq!(path(&own, &outer, Needs::Reads), "a");
        assert_eq!(path(&Conf::default(), &outer, Needs::Reads), "b");
    }

    /// `dogstatsd` is called with any number, not only what `--days` lets through: a window that
    /// is empty or longer than the log keeps is refused (exit 2), and none overflows.
    #[test]
    fn a_window_of_days_the_log_cannot_hold_is_refused() {
        let dir = std::env::temp_dir().join(format!("ci-pool-queueview-days-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("queue")).unwrap();
        let path = dir.join("config.toml");
        let state = dir.to_string_lossy().replace('\\', "/");
        std::fs::write(&path, crate::config::SAMPLE.replace("state_dir = \"state\"", &format!("state_dir = \"{state}\""))).unwrap();
        let conf = Conf { config: Some(path.to_string_lossy().into_owned()) };
        for days in [0, 91, 213_503_982_334_602, u64::MAX] {
            assert_eq!(std::panic::catch_unwind(|| dogstatsd(&conf, days, "", Needs::Reads)).ok(), Some(2), "--days {days}");
        }
        assert_eq!(dogstatsd(&conf, 7, "", Needs::Reads), 0);
        assert_eq!(window(7, 1_000_000), Ok(1_000_000 - 7 * 86400));
        assert_eq!(window(0, 1_000_000), Err("--days is a number of days from 1 to 90 (what the event log keeps), not 0".into()));
        assert!(part::<Cmd>("queue --stats --dogstatsd --days 0").is_err() && part::<Cmd>("queue --stats --dogstatsd --days -3").is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn an_empty_queue_is_said_as_json_too() {
        assert_eq!(status_json(&[]), json!({"empty": true, "queues": []}));
        assert_eq!(show_json(3, &[]), json!({"pr": 3, "queues": []}));
    }
}
