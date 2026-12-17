//! The commands that run a job in the distro (the Linux half; the structs are built on both halves).

use clap::Args;
#[cfg(unix)]
use clap::Subcommand;

#[cfg(unix)]
#[derive(Subcommand, Debug)]
pub enum Cmd {
    /// One job in the distro; the supervisor starts it
    #[command(hide = true)]
    SlotExec(SlotOpts),
    /// A shell in the slot of a repository's last job
    #[command(hide = true)]
    SlotEnter(SlotEnter),
}

#[cfg(unix)]
pub fn run(cmd: Cmd) -> i32 {
    match cmd {
        Cmd::SlotExec(a) => crate::slot::run(&a),
        Cmd::SlotEnter(a) => crate::slot::enter_cmd(&a),
    }
}

/// Built on both halves: the Windows half writes this line, and its tests parse it.
#[cfg_attr(windows, allow(dead_code))]
#[derive(Args, Debug, PartialEq)]
pub struct SlotOpts {
    #[arg(long, default_value_t = 0)]
    pub id: u64,
    #[arg(long, allow_hyphen_values = true)]
    pub repo: String,
    #[arg(long, allow_hyphen_values = true)]
    pub user: String,
    #[arg(long, allow_hyphen_values = true)]
    pub slots: String,
    #[arg(long, allow_hyphen_values = true)]
    pub cache: String,
    #[arg(long, allow_hyphen_values = true)]
    pub runner: String,
    #[arg(long, allow_hyphen_values = true, default_value = "")]
    pub hook: String,
    #[arg(long, allow_hyphen_values = true, default_value = "")]
    pub guest_config: String,
    #[arg(long, default_value_t = 2)]
    pub threads: u32,
    #[arg(long, default_value_t = 0)]
    pub targets: u32,
    #[arg(long, default_value_t = 0)]
    pub target_cap_mb: u64,
    #[arg(long, default_value_t = 90)]
    pub idle_kill: u64,
    #[arg(long, default_value_t = 28800)]
    pub max_secs: u64,
    #[arg(long, default_value_t = 8)]
    pub max_slots: usize,
    #[arg(long, default_value_t = 0)]
    pub kill_used_mb: u64,
    #[arg(long)]
    pub public: bool,
    #[arg(long, allow_hyphen_values = true)]
    pub job_root: Option<String>,
    #[arg(long)]
    pub outside: bool,
    #[arg(long, allow_hyphen_values = true)]
    pub hide: Vec<String>,
    /// `KEY=VALUE`, repeatable
    #[arg(long, allow_hyphen_values = true)]
    pub env: Vec<String>,
}

#[cfg_attr(windows, allow(dead_code))]
#[derive(Args, Debug, PartialEq)]
pub struct SlotEnter {
    #[command(flatten)]
    pub opts: SlotOpts,
    #[arg(long)]
    pub slot: Option<usize>,
    #[arg(long, allow_hyphen_values = true)]
    pub cmd: Option<String>,
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    use super::*;
    #[cfg(unix)]
    use crate::cli::testing::part;

    #[cfg(unix)]
    fn cmd(line: &str) -> Cmd {
        part::<Cmd>(line).unwrap_or_else(|e| panic!("{line}: {e}"))
    }

    #[cfg(unix)]
    const SLOT: &str = "slot-exec --id 7 --repo acme/web --user runner --slots /var/ci/slots --cache /var/ci/cache --runner /opt/ci/runner --hook /opt/ci/bin/hook-start.sh --guest-config /etc/ci-pool/ci-pool.toml --threads 4 --targets 1 --target-cap-mb 9 --idle-kill 80 --max-secs 600 --max-slots 3 --kill-used-mb 500";

    #[cfg(unix)]
    #[test]
    fn slot_exec_takes_every_flag_the_windows_half_writes() {
        let Cmd::SlotExec(o) = cmd(&format!("{SLOT} --job-root /var/ci/job --outside --hide /home --hide /root --public --env A=1 --env B=-2 --env C=")) else { panic!() };
        assert_eq!((o.id, o.repo.as_str(), o.user.as_str(), o.slots.as_str(), o.cache.as_str(), o.runner.as_str()), (7, "acme/web", "runner", "/var/ci/slots", "/var/ci/cache", "/opt/ci/runner"));
        assert_eq!((o.hook.as_str(), o.guest_config.as_str(), o.threads, o.targets, o.target_cap_mb, o.idle_kill, o.max_secs, o.max_slots, o.kill_used_mb), ("/opt/ci/bin/hook-start.sh", "/etc/ci-pool/ci-pool.toml", 4, 1, 9, 80, 600, 3, 500));
        assert_eq!((o.job_root.as_deref(), o.outside, o.public), (Some("/var/ci/job"), true, true));
        assert_eq!(o.hide, ["/home", "/root"]);
        assert_eq!(o.env, ["A=1", "B=-2", "C="]);
    }

    #[cfg(unix)]
    #[test]
    fn slot_exec_defaults_and_empty_values() {
        let Cmd::SlotExec(o) = cmd("slot-exec --repo r --user u --slots s --cache c --runner n --hook '' --guest-config '' --job-root ''") else { panic!() };
        assert_eq!((o.id, o.hook.as_str(), o.guest_config.as_str(), o.threads, o.targets, o.target_cap_mb, o.idle_kill, o.max_secs, o.max_slots, o.kill_used_mb), (0, "", "", 2, 0, 0, 90, 28800, 8, 0));
        assert_eq!((o.job_root.as_deref(), o.outside, o.public, o.hide.len(), o.env.len()), (Some(""), false, false, 0, 0));
        assert!(part::<Cmd>("slot-exec --repo r").is_err());
    }

    #[cfg(unix)]
    #[test]
    fn slot_enter_takes_the_slot_line_plus_slot_and_cmd() {
        let Cmd::SlotEnter(e) = cmd(&format!("{} --slot 2 --cmd '-e; ls --all'", SLOT.replace("slot-exec", "slot-enter"))) else { panic!() };
        assert_eq!((e.slot, e.cmd.as_deref(), e.opts.id, e.opts.repo.as_str()), (Some(2), Some("-e; ls --all"), 7, "acme/web"));
        let Cmd::SlotEnter(e) = cmd(&SLOT.replace("slot-exec", "slot-enter")) else { panic!() };
        assert_eq!((e.slot, e.cmd), (None, None));
    }
}
