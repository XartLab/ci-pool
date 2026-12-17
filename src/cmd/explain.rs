//! `ci-pool explain`.
use crate::cli::Conf;
use clap::{Args, Subcommand};


#[derive(Subcommand, Debug)]
pub enum Cmd {
    /// What would be sent to the model for a failure log, or for each case of a folder (--send sends it and scores the answers)
    #[command(display_order = 11)]
    Explain(Explain),
}

pub fn run(cmd: Cmd, needs: crate::config::Needs) -> i32 {
    match cmd {
        Cmd::Explain(a) => crate::explain::net::cmd(&a.file, &a.conf.path(needs), a.send, a.model.as_deref(), a.times),
    }
}

#[derive(Args, Debug, PartialEq)]
pub struct Explain {
    /// A log file, or a folder of cases (cases.toml)
    #[arg(allow_hyphen_values = true)]
    pub file: String,
    #[command(flatten)]
    pub conf: Conf,
    #[arg(long)]
    pub send: bool,
    /// Ask this model instead of the one in the config
    #[arg(long)]
    pub model: Option<String>,
    /// Ask each case of a folder this many times (a model does not answer the same way twice; 0 is 1); a log file is asked once
    #[arg(long, default_value_t = 1)]
    pub times: u32,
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
    fn explain_takes_a_file_or_a_folder() {
        let Cmd::Explain(x) = cmd("explain C:/logs/a.txt --send --config c");
        assert_eq!(x, Explain { file: "C:/logs/a.txt".into(), conf: conf("c"), send: true, model: None, times: 1 });
        let Cmd::Explain(x) = cmd("explain eval/explain --send --model m-2 --times 3 --config c");
        assert_eq!(x, Explain { file: "eval/explain".into(), conf: conf("c"), send: true, model: Some("m-2".into()), times: 3 });
        assert!(part::<Cmd>("explain eval/explain --times x").is_err());
    }
}
