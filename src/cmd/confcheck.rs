//! `ci-pool config`: check the file, print its schema, simulate a pull request.
use crate::cli::Conf;
use clap::{Args, Subcommand};


#[derive(Subcommand, Debug)]
pub enum Cmd {
    /// Check the config file, print its JSON Schema, or say what the pool would do for a pull request
    #[command(display_order = 15)]
    Config(ConfigCmd),
}

pub fn run(cmd: Cmd, needs: crate::config::Needs) -> i32 {
    match cmd {
        Cmd::Config(c) => match c.sub {
            ConfigSub::Validate(v) => crate::confcheck::cmd_validate(&v.files, v.annotations),
            ConfigSub::Schema => crate::confcheck::cmd_schema(),
            ConfigSub::Simulate(s) => crate::simulate::run(&s.target, &s.conf.path(needs)),
        },
    }
}

#[derive(Args, Debug, PartialEq)]
pub struct ConfigCmd {
    #[command(subcommand)]
    pub sub: ConfigSub,
}

#[derive(Subcommand, Debug, PartialEq)]
pub enum ConfigSub {
    /// Every problem of a config file with its line and fix; exit 0 only when it is valid
    Validate(Validate),
    /// The JSON Schema of the config file, made from the program's own settings
    Schema,
    /// What the pool would do for one pull request (owner/name#N); changes nothing
    Simulate(Simulate),
}

#[derive(Args, Debug, PartialEq)]
pub struct Validate {
    /// The files (default: ci-pool.toml beside the program, else the registered service's; none is looked up when files are named)
    #[arg(value_name = "FILE", allow_hyphen_values = true)]
    pub files: Vec<String>,
    /// Also print each problem as a workflow command (`::error file=...,line=N::...`), so a job on a pull request that changes the file shows it on that line
    #[arg(long)]
    pub annotations: bool,
}

#[derive(Args, Debug, PartialEq)]
pub struct Simulate {
    /// `owner/name#N` or the pull request's address
    #[arg(allow_hyphen_values = true)]
    pub target: String,
    #[command(flatten)]
    pub conf: Conf,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::testing::part;

    #[test]
    fn config_has_three_subcommands() {
        let Cmd::Config(c) = part::<Cmd>("config validate a.toml b.toml").unwrap();
        assert_eq!(c.sub, ConfigSub::Validate(Validate { files: vec!["a.toml".into(), "b.toml".into()], annotations: false }));
        let Cmd::Config(c) = part::<Cmd>("config validate --annotations a.toml").unwrap();
        assert_eq!(c.sub, ConfigSub::Validate(Validate { files: vec!["a.toml".into()], annotations: true }));
        let Cmd::Config(c) = part::<Cmd>("config schema").unwrap();
        assert_eq!(c.sub, ConfigSub::Schema);
        let Cmd::Config(c) = part::<Cmd>("config simulate acme/web#4 --config c").unwrap();
        assert_eq!(c.sub, ConfigSub::Simulate(Simulate { target: "acme/web#4".into(), conf: Conf { config: Some("c".into()) } }));
        assert!(part::<Cmd>("config").is_err());
    }
}
