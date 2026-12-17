//! The distro's own commands: facts, checks, install, the runner's start hook (the Linux half;
//! `Reclaim` is built on both halves).

use clap::Args;
#[cfg(unix)]
use clap::Subcommand;

#[cfg(unix)]
#[derive(Subcommand, Debug)]
pub enum Cmd {
    #[command(hide = true)]
    GuestInfo,
    #[command(hide = true)]
    GuestCheck,
    #[command(hide = true)]
    GuestConfig,
    #[command(hide = true)]
    GuestInstall,
    #[command(hide = true)]
    Reclaim(Reclaim),
    #[command(hide = true)]
    HookStart,
}

#[cfg(unix)]
pub fn run(cmd: Cmd) -> i32 {
    match cmd {
        Cmd::GuestInfo => crate::guest::info(),
        Cmd::GuestCheck => crate::guest::check(),
        Cmd::GuestConfig => crate::guest::config(),
        Cmd::GuestInstall => crate::guest::install(),
        Cmd::Reclaim(a) => crate::guest::reclaim(a.slice),
        Cmd::HookStart => crate::guest::hook_start(),
    }
}

#[cfg_attr(windows, allow(dead_code))]
#[derive(Args, Debug, PartialEq)]
pub struct Reclaim {
    #[arg(long, allow_hyphen_values = true, default_value = "")]
    pub slice: String,
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    use super::*;

    #[cfg(unix)]
    #[test]
    fn the_small_guest_commands() {
        use crate::cli::testing::part;
        let cmd = |line: &str| part::<Cmd>(line).unwrap_or_else(|e| panic!("{line}: {e}"));
        let Cmd::Reclaim(r) = cmd("reclaim --slice ci.slice") else { panic!() };
        assert_eq!(r.slice, "ci.slice");
        let Cmd::Reclaim(r) = cmd("reclaim") else { panic!() };
        assert_eq!(r.slice, "");
        assert!(matches!(cmd("guest-info"), Cmd::GuestInfo));
        assert!(matches!(cmd("guest-check"), Cmd::GuestCheck));
        assert!(matches!(cmd("guest-config"), Cmd::GuestConfig));
        assert!(matches!(cmd("guest-install"), Cmd::GuestInstall));
        assert!(matches!(cmd("hook-start"), Cmd::HookStart));
    }
}
