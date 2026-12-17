//! What the install keeps, and the runner package.
use crate::cli::Conf;
use crate::gh::Gh;
use crate::mcp::tools::{json_of, none, token};
use crate::mcp::{Ctx, Tool};
use serde_json::Value;
use clap::{Args, Subcommand};


#[derive(Subcommand, Debug)]
pub enum Cmd {
    /// Everything the install keeps and what is left over; deletes only with --apply
    #[command(display_order = 6)]
    Clean(Clean),
    /// A shell where a repository's last job ran
    #[command(display_order = 8)]
    Enter(Enter),
    /// Replace the runner package with GitHub's latest now
    #[command(display_order = 13)]
    RunnerUpdate(RunnerUpdate),
}

pub fn run(cmd: Cmd, needs: crate::config::Needs) -> i32 {
    match cmd {
        Cmd::Clean(a) => crate::upkeep::clean_cmd(&a.conf.path(needs), a.apply, a.all, a.win),
        Cmd::Enter(a) => crate::upkeep::enter_cmd(&a.conf.path(needs), a.repo, a.win, a.slot, a.mem_mb, a.cmd, a.fork),
        Cmd::RunnerUpdate(a) => crate::upkeep::runner_cmd(&a.conf.path(needs), a.check),
    }
}

#[derive(Args, Debug, PartialEq)]
pub struct Clean {
    #[command(flatten)]
    pub conf: Conf,
    /// Delete the leftovers
    #[arg(long)]
    pub apply: bool,
    /// With --apply: delete everything the install keeps
    #[arg(long)]
    pub all: bool,
    /// What jobs on Windows keep
    #[arg(long)]
    pub win: bool,
}

#[derive(Args, Debug, PartialEq)]
pub struct Enter {
    /// `owner/name`
    #[arg(allow_hyphen_values = true)]
    pub repo: String,
    #[command(flatten)]
    pub conf: Conf,
    /// The scene of its last job on Windows
    #[arg(long)]
    pub win: bool,
    #[arg(long, value_name = "N")]
    pub slot: Option<usize>,
    #[arg(long, value_name = "MB")]
    pub mem_mb: Option<u64>,
    /// Run one command instead of a shell
    #[arg(long, allow_hyphen_values = true, value_name = "STR")]
    pub cmd: Option<String>,
    /// Enter the slot of a fork's pull request
    #[arg(long)]
    pub fork: bool,
}

#[derive(Args, Debug, PartialEq)]
pub struct RunnerUpdate {
    #[command(flatten)]
    pub conf: Conf,
    /// Only say whether an update is due
    #[arg(long)]
    pub check: bool,
}

/// This part's MCP tools: reads of what its commands read.
pub fn tools() -> Vec<Tool> {
    vec![
        Tool { order: 7, call: clean_list, name: "clean_list", description: "Everything this install keeps (state files on this machine, jobs on Windows, the distro, scale sets on GitHub) and what is left over. Same as `ci-pool clean` without --apply: nothing is deleted.", input_schema: none() },
    ]
}

fn clean_list(c: &Ctx, _: &Value) -> Result<Value, String> {
    let token = token(c)?;
    let (cfg, _) = crate::settings::load_full(&c.config, &Gh::for_program(token.clone(), &crate::mcp::tools::program(c)))?;
    json_of(&crate::upkeep::clean_list(&cfg, &token, false, false)?)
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
    fn clean_and_runner_update() {
        let Cmd::Clean(c) = cmd("clean --apply --all --win --config c") else { panic!() };
        assert_eq!(c, Clean { conf: conf("c"), apply: true, all: true, win: true });
        let Cmd::RunnerUpdate(r) = cmd("runner-update --check --config c") else { panic!() };
        assert_eq!(r, RunnerUpdate { conf: conf("c"), check: true });
    }

    #[test]
    fn enter_keeps_everything_after_cmd() {
        let Cmd::Enter(e) = cmd("enter acme/web") else { panic!() };
        assert_eq!(e, Enter { repo: "acme/web".into(), conf: Conf::default(), win: false, slot: None, mem_mb: None, cmd: None, fork: false });
        let Cmd::Enter(e) = cmd("enter acme/web --slot 2 --fork --mem-mb 900 --win --config c --cmd '-x; ls -la --all'") else { panic!() };
        assert_eq!(e, Enter { repo: "acme/web".into(), conf: conf("c"), win: true, slot: Some(2), mem_mb: Some(900), cmd: Some("-x; ls -la --all".into()), fork: true });
        assert!(part::<Cmd>("enter").is_err());
        assert!(part::<Cmd>("enter o/r --nonsense").is_err());
    }
}
