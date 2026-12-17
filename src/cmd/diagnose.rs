//! `ci-pool why`.
use crate::cli::Conf;
use clap::{Args, Subcommand};


#[derive(Subcommand, Debug)]
pub enum Cmd {
    /// The last failed runs of a repository, each failed job with its reason
    #[command(display_order = 10)]
    Why(Why),
}

pub fn run(cmd: Cmd, needs: crate::config::Needs) -> i32 {
    match cmd {
        Cmd::Why(a) => crate::diagnose::net::cmd(&a.conf.path(needs), a.repo, a.runs),
    }
}

#[derive(Args, Debug, PartialEq)]
pub struct Why {
    /// `owner/name`
    #[arg(allow_hyphen_values = true)]
    pub repo: String,
    #[command(flatten)]
    pub conf: Conf,
    #[arg(long, default_value_t = 5)]
    pub runs: u32,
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
    fn why_takes_a_repository() {
        let Cmd::Why(w) = cmd("why acme/web --runs 9 --config c");
        assert_eq!(w, Why { repo: "acme/web".into(), conf: conf("c"), runs: 9 });
        let Cmd::Why(w) = cmd("why acme/web");
        assert_eq!(w.runs, 5);
    }
}
