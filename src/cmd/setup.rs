//! `ci-pool setup`.
use crate::cli::Conf;
use crate::mcp::{Ctx, Tool};
use clap::{Args, Subcommand};
use serde_json::Value;


#[derive(Subcommand, Debug)]
pub enum Cmd {
    /// Install or repair everything, one PASS/FAIL/SKIP line per step (safe to repeat); --plan says what it would do
    #[command(display_order = 0)]
    Setup(Setup),
    /// The install file of a release, with the repository filled in (the release workflow publishes its output)
    #[command(hide = true, display_order = 1)]
    Skill {
        /// OWNER/NAME of the repository the release belongs to
        #[arg(long, allow_hyphen_values = true, value_name = "OWNER/NAME")]
        repo: String,
    },
}

pub fn run(cmd: Cmd) -> i32 {
    match cmd {
        Cmd::Setup(a) => {
            let (plan, json) = (a.plan, a.json);
            let o = a.opts();
            if plan { crate::setup::plan_cmd(o, json) } else { crate::setup::run(o) }
        }
        Cmd::Skill { repo } => match crate::setup::skill::fill(crate::setup::skill::SKILL, &repo) {
            Ok(text) => {
                print!("{text}");
                0
            }
            Err(e) => {
                eprintln!("blocked: skill: {e}");
                1
            }
        },
    }
}

/// This part's MCP tools: reads of what its commands read.
pub fn tools() -> Vec<Tool> {
    vec![Tool {
        order: 8,
        call: setup_plan,
        name: "setup_plan",
        description: "What `ci-pool setup` would do on this machine, step by step, and changes nothing: each step is done, todo, blocked or skipped, a blocked one carries the command that fixes it and who runs it (an agent or the person). Same as `ci-pool setup --plan --json`.",
        input_schema: crate::mcp::tools::none(),
    }]
}

fn setup_plan(c: &Ctx, _: &Value) -> Result<Value, String> {
    // The tool reads the install this server was started for; a first install has no config yet.
    let config = std::path::Path::new(&c.config).is_file().then(|| c.config.clone());
    crate::mcp::tools::json_of(&crate::setup::plan_of(crate::setup::Opts { config, wait_secs: 900, ..Default::default() })?)
}

#[derive(Args, Debug, PartialEq)]
pub struct Setup {
    #[command(flatten)]
    pub conf: Conf,
    /// Seconds to let running jobs finish before setup exits without stopping them
    #[arg(long, default_value_t = 900)]
    pub wait_secs: u64,
    /// Name of the WSL distro of a new install (default ci-pool); an existing install keeps its own
    #[arg(long, allow_hyphen_values = true)]
    pub distro: Option<String>,
    /// A root filesystem tar to make the distro from, when there is none (default: download Rocky Linux and check it)
    #[arg(long, allow_hyphen_values = true, value_name = "FILE")]
    pub rootfs: Option<String>,
    /// Where the new distro's disk image goes (default: beside the pool's state)
    #[arg(long, allow_hyphen_values = true, value_name = "DIR")]
    pub distro_dir: Option<String>,
    /// Where a first install lives (default: ci-pool on the fixed drive with the most room that is not the system drive)
    #[arg(long, allow_hyphen_values = true, value_name = "DIR")]
    pub home: Option<String>,
    /// Install without registering the service
    #[arg(long)]
    pub no_task: bool,
    /// Register the service without starting it
    #[arg(long)]
    pub no_start: bool,
    /// Leave out the stand-in job that proves the install at the end
    #[arg(long)]
    pub no_verify: bool,
    /// Run the stand-in proof job also when repairing a pool that already runs (a first install always runs it)
    #[arg(long)]
    pub prove: bool,
    /// The full path of gh.exe, when gh is installed but not on PATH (a gh the install file unpacked itself); it is written to the config as `[host] gh`, and every gh call uses it
    #[arg(long, allow_hyphen_values = true, value_name = "PATH")]
    pub gh: Option<String>,
    /// Only put this program's Linux half into the install's distro and check that it answers (no import, service, config, doctor or proof; fails with one line after 120 seconds)
    #[arg(long)]
    pub guest_only: bool,
    /// Print what setup would do on this machine and change nothing; the exit code is 0 when nothing blocks, 1 when the plan could not be made, 2 when blocked by what an agent can fix, 3 when a person must act, 4 when a run installed but its proof failed (a run, not a plan)
    #[arg(long)]
    pub plan: bool,
    /// With --plan: the plan as JSON
    #[arg(long, requires = "plan")]
    pub json: bool,
}

impl Setup {
    pub fn opts(self) -> crate::setup::Opts {
        crate::setup::Opts {
            config: self.conf.config,
            wait_secs: self.wait_secs,
            distro: self.distro,
            rootfs: self.rootfs,
            distro_dir: self.distro_dir,
            home: self.home,
            no_task: self.no_task,
            no_start: self.no_start,
            no_verify: self.no_verify,
            prove: self.prove,
            guest_only: self.guest_only,
            gh: self.gh,
        }
    }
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
    fn setup_takes_its_flags() {
        let Cmd::Setup(s) = cmd("setup") else { panic!("a setup line is a setup") };
        let none = || Setup { conf: Conf::default(), wait_secs: 900, distro: None, rootfs: None, distro_dir: None, home: None, no_task: false, no_start: false, no_verify: false, prove: false, gh: None, guest_only: false, plan: false, json: false };
        assert_eq!(s, none());
        let Cmd::Setup(s) = cmd("setup --config c --wait-secs 3 --distro d --no-task --no-start") else { panic!("a setup line is a setup") };
        assert_eq!(s, Setup { conf: conf("c"), wait_secs: 3, distro: Some("d".into()), no_task: true, no_start: true, ..none() });
        let Cmd::Setup(s) = cmd("setup --plan --json --rootfs r.wsl --distro-dir D:/x --home E:/p --no-verify") else { panic!("a setup line is a setup") };
        assert_eq!(s, Setup { rootfs: Some("r.wsl".into()), distro_dir: Some("D:/x".into()), home: Some("E:/p".into()), no_verify: true, plan: true, json: true, ..none() });
        let Cmd::Setup(s) = cmd("setup --prove") else { panic!("a setup line is a setup") };
        assert!(s.prove && !s.no_verify && !s.plan);
        // Taking over another account's install is not a thing setup does.
        assert!(part::<Cmd>("setup --take-over").is_err());
        let Cmd::Setup(s) = cmd("setup --guest-only --config c") else { panic!("a setup line is a setup") };
        assert!(s.guest_only && !s.plan && !s.no_task);
        let Cmd::Setup(s) = cmd("setup --gh C:/tools/gh.exe") else { panic!("a setup line is a setup") };
        assert_eq!(s.opts().gh.as_deref(), Some("C:/tools/gh.exe"));
        // The JSON is a form of the plan.
        assert!(part::<Cmd>("setup --json").is_err());
    }
}
