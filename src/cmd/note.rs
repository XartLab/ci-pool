//! `ci-pool note`.
use crate::cli::Conf;
use clap::{Args, Subcommand};


#[derive(Subcommand, Debug)]
pub enum Cmd {
    /// The comment the pool would keep on the pull request for a run; writes nothing
    #[command(display_order = 12)]
    Note(Note),
}

pub fn run(cmd: Cmd, needs: crate::config::Needs) -> i32 {
    match cmd {
        Cmd::Note(a) => crate::note::net::cmd(&a.conf.path(needs), a.repo, a.run_id),
    }
}

#[derive(Args, Debug, PartialEq)]
pub struct Note {
    /// `owner/name`
    #[arg(allow_hyphen_values = true)]
    pub repo: String,
    pub run_id: u64,
    #[command(flatten)]
    pub conf: Conf,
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
    fn note_takes_a_repository_and_a_run() {
        let Cmd::Note(n) = cmd("note acme/web 1234 --config c");
        assert_eq!(n, Note { repo: "acme/web".into(), run_id: 1234, conf: conf("c") });
        assert!(part::<Cmd>("note acme/web").is_err());
    }
}
