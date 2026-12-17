//! The scale-set checks.
use clap::{Args, Subcommand};


#[derive(Subcommand, Debug)]
pub enum Cmd {
    /// Create a scale set, hold one poll, mint and remove one runner, delete it all
    #[command(display_order = 23)]
    ScalesetCheck(ScalesetCheck),
    /// Wait for one job on a new scale set and run it in the distro
    #[command(display_order = 24)]
    ScalesetE2e(ScalesetE2e),
    /// Delete one scale set by name
    #[command(display_order = 25)]
    ScalesetRm(ScalesetRm),
}

pub fn run(cmd: Cmd) -> i32 {
    match cmd {
        Cmd::ScalesetCheck(a) => crate::scaleset::check(a.repo, a.name, a.gh),
        Cmd::ScalesetE2e(a) => crate::scaleset::e2e(a.repo, a.name, a.distro, a.secs, a.gh),
        Cmd::ScalesetRm(a) => crate::scaleset::rm(a.repo, a.name, a.gh),
    }
}

#[derive(Args, Debug, PartialEq)]
pub struct ScalesetCheck {
    /// The `gh` to take the token from (a full path); the one on `PATH` when not given.
    #[arg(long, allow_hyphen_values = true, default_value = "")]
    pub gh: String,
    #[arg(long, allow_hyphen_values = true)]
    pub repo: String,
    #[arg(long, allow_hyphen_values = true, default_value = "cp-check")]
    pub name: String,
}

#[derive(Args, Debug, PartialEq)]
pub struct ScalesetE2e {
    /// The `gh` to take the token from (a full path); the one on `PATH` when not given.
    #[arg(long, allow_hyphen_values = true, default_value = "")]
    pub gh: String,
    #[arg(long, allow_hyphen_values = true)]
    pub repo: String,
    #[arg(long, allow_hyphen_values = true)]
    pub name: String,
    #[arg(long, allow_hyphen_values = true, default_value = "ci-pool")]
    pub distro: String,
    #[arg(long, default_value_t = 600)]
    pub secs: u64,
}

#[derive(Args, Debug, PartialEq)]
pub struct ScalesetRm {
    /// The `gh` to take the token from (a full path); the one on `PATH` when not given.
    #[arg(long, allow_hyphen_values = true, default_value = "")]
    pub gh: String,
    #[arg(long, allow_hyphen_values = true)]
    pub repo: String,
    #[arg(long, allow_hyphen_values = true)]
    pub name: String,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::testing::part;

    fn cmd(line: &str) -> Cmd {
        part::<Cmd>(line).unwrap_or_else(|e| panic!("{line}: {e}"))
    }

    #[test]
    fn the_scale_set_commands() {
        let Cmd::ScalesetCheck(s) = cmd("scaleset-check --repo a/b") else { panic!() };
        assert_eq!((s.repo.as_str(), s.name.as_str()), ("a/b", "cp-check"));
        let Cmd::ScalesetCheck(s) = cmd("scaleset-check --repo a/b --name n") else { panic!() };
        assert_eq!(s.name, "n");
        let Cmd::ScalesetE2e(s) = cmd("scaleset-e2e --repo a/b --name n") else { panic!() };
        assert_eq!(s, ScalesetE2e { gh: String::new(), repo: "a/b".into(), name: "n".into(), distro: "ci-pool".into(), secs: 600 });
        let Cmd::ScalesetE2e(s) = cmd("scaleset-e2e --repo a/b --name n --distro d --secs 5") else { panic!() };
        assert_eq!((s.distro.as_str(), s.secs), ("d", 5));
        let Cmd::ScalesetRm(s) = cmd("scaleset-rm --repo a/b --name n") else { panic!() };
        assert_eq!((s.repo.as_str(), s.name.as_str()), ("a/b", "n"));
        assert!(part::<Cmd>("scaleset-rm --repo a/b").is_err() && part::<Cmd>("scaleset-check").is_err());
    }
}
