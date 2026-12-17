//! `ci-pool update`.
use crate::cli::Conf;
use clap::{Args, Subcommand};

#[derive(Subcommand, Debug)]
pub enum Cmd {
    /// Hand the newest release (verified) to the service, which tries it and keeps the old program to go back to
    #[command(display_order = 27)]
    Update(Update),
}

pub fn run(cmd: Cmd, needs: crate::config::Needs) -> i32 {
    match cmd {
        Cmd::Update(a) => crate::update::run(&crate::update::Opts { path: a.conf.path(needs), check: a.check, rollback: a.rollback, allow_downgrade: a.allow_downgrade, wait: a.wait, wait_secs: a.wait_secs, stop_jobs: a.stop_jobs, auto: a.auto, launcher_protocol: a.launcher_protocol }),
    }
}

#[derive(Args, Debug, PartialEq)]
pub struct Update {
    #[command(flatten)]
    pub conf: Conf,
    /// Say the installed version and the newest release; change nothing
    #[arg(long, conflicts_with = "rollback")]
    pub check: bool,
    /// Go back to the program kept from before the last update
    #[arg(long)]
    pub rollback: bool,
    /// Install a release older than the installed version
    #[arg(long)]
    pub allow_downgrade: bool,
    /// Follow the trial until the service has judged it; exit 0 when it is the current program, 1 when it was rejected
    #[arg(long)]
    pub wait: bool,
    /// Seconds to wait: for the supervisor to leave before --stop-jobs ends it, and for --wait
    #[arg(long, default_value_t = 900)]
    pub wait_secs: u64,
    /// End the jobs still running after the wait (they are run again); without it the supervisor finishes them first
    #[arg(long)]
    pub stop_jobs: bool,
    /// Started by the supervisor: never ends a job, never installs unverified
    #[arg(long, hide = true)]
    pub auto: bool,
    /// Print the launcher protocol this program speaks (what `update` asks of a program before it installs it)
    #[arg(long, hide = true)]
    pub launcher_protocol: bool,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::testing::part;

    fn cmd(line: &str) -> Cmd {
        part::<Cmd>(line).unwrap_or_else(|e| panic!("{line}: {e}"))
    }

    #[test]
    fn a_manual_update_cannot_bypass_a_rejected_attestation() {
        assert!(part::<Cmd>("update --no-attestation").is_err());
    }

    #[test]
    fn update_takes_its_flags() {
        let Cmd::Update(u) = cmd("update");
        assert_eq!(u, Update { conf: Conf::default(), check: false, rollback: false, allow_downgrade: false, wait: false, wait_secs: 900, stop_jobs: false, auto: false, launcher_protocol: false });
        let Cmd::Update(u) = cmd("update --check --config c");
        assert!(u.check && u.conf.config.as_deref() == Some("c"));
        let Cmd::Update(u) = cmd("update --rollback --wait-secs 5");
        assert!(u.rollback && u.wait_secs == 5);
        let Cmd::Update(u) = cmd("update --stop-jobs --auto --wait");
        assert!(u.stop_jobs && u.auto && u.wait);
        let Cmd::Update(u) = cmd("update --launcher-protocol");
        assert!(u.launcher_protocol);
        let Cmd::Update(u) = cmd("update --allow-downgrade");
        assert!(u.allow_downgrade);
        assert!(part::<Cmd>("update --check --rollback").is_err());
    }
}
