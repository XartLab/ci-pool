//! The distro's disk and cache upkeep (the Linux half; the structs are built on both halves).

use clap::Args;
#[cfg(unix)]
use clap::Subcommand;

#[cfg(unix)]
#[derive(Subcommand, Debug)]
pub enum Cmd {
    /// Disk and cache upkeep in the distro (a timer runs it)
    #[command(hide = true)]
    Gc(Gc),
    #[command(hide = true)]
    GuestClean(GuestClean),
    #[command(hide = true)]
    GuestForget(GuestForget),
    #[command(hide = true)]
    GuestReclaim(GuestReclaim),
    /// How many commands of someone else run in the distro: a count, it changes nothing.
    #[command(hide = true)]
    GuestSessions,
}

#[cfg(unix)]
pub fn run(cmd: Cmd) -> i32 {
    match cmd {
        Cmd::Gc(a) => crate::gc::run(a.config, a.dry_run),
        Cmd::GuestClean(a) => crate::gc::clean(a.config, a.apply, a.all),
        Cmd::GuestForget(a) => crate::gc::forget_cmd(a.config, a.repo),
        Cmd::GuestReclaim(a) => crate::gc::reclaim_cmd(a.config, a.need_mb),
        Cmd::GuestSessions => crate::gc::sessions_cmd(),
    }
}

#[cfg(unix)]
#[derive(Args, Debug, PartialEq)]
pub struct Gc {
    #[arg(long, allow_hyphen_values = true)]
    pub config: String,
    #[arg(long)]
    pub dry_run: bool,
}

/// `guest-clean`: lists what the pool keeps in the distro; with --apply removes leftovers.
#[cfg_attr(windows, allow(dead_code))]
#[derive(Args, Debug, PartialEq)]
pub struct GuestClean {
    #[arg(long, allow_hyphen_values = true, default_value = "/etc/ci-pool/ci-pool.toml")]
    pub config: String,
    #[arg(long)]
    pub apply: bool,
    #[arg(long)]
    pub all: bool,
}

/// `guest-forget`: removes what idle slots keep of one repository (its work directories and
/// the state parked beside them).
#[cfg_attr(windows, allow(dead_code))]
#[derive(Args, Debug, PartialEq)]
pub struct GuestForget {
    #[arg(long, allow_hyphen_values = true, default_value = "/etc/ci-pool/ci-pool.toml")]
    pub config: String,
    /// `owner/name`
    #[arg(allow_hyphen_values = true)]
    pub repo: String,
}

/// `guest-reclaim`: removes what idle slots keep, the slot used longest ago first, until
/// `need_mb` are freed, and trims the filesystems so the distro's image can be compacted.
#[cfg_attr(windows, allow(dead_code))]
#[derive(Args, Debug, PartialEq)]
pub struct GuestReclaim {
    #[arg(long, allow_hyphen_values = true, default_value = "/etc/ci-pool/ci-pool.toml")]
    pub config: String,
    #[arg(long)]
    pub need_mb: u64,
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    use super::*;

    #[cfg(unix)]
    #[test]
    fn the_disk_commands_in_the_distro() {
        use crate::cli::testing::part;
        let cmd = |line: &str| part::<Cmd>(line).unwrap_or_else(|e| panic!("{line}: {e}"));
        // The units provisioned in the distro: `gc --config /etc/ci-pool/ci-pool.toml`.
        let Cmd::Gc(g) = cmd("gc --config /etc/ci-pool/ci-pool.toml --dry-run") else { panic!() };
        assert_eq!(g, Gc { config: "/etc/ci-pool/ci-pool.toml".into(), dry_run: true });
        assert!(part::<Cmd>("gc").is_err());
        let Cmd::GuestClean(g) = cmd("guest-clean") else { panic!() };
        assert_eq!(g, GuestClean { config: "/etc/ci-pool/ci-pool.toml".into(), apply: false, all: false });
        let Cmd::GuestClean(g) = cmd("guest-clean --config /x --apply --all") else { panic!() };
        assert_eq!(g, GuestClean { config: "/x".into(), apply: true, all: true });
    }
}
