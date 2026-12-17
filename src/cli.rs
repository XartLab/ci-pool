//! The command line: the top-level parser and the argument pieces commands share. The commands
//! themselves, their flags and defaults are in `cmd/<part>.rs` (read by clap).
//!
//! Commands people type have an `about`; the ones the program starts itself (the Windows half
//! calling the Linux half, the runner's hooks, the supervisor's own children) are hidden.
//! Values of flags that carry text from the config (`--repo`, `--hook`, `--cmd`, ...) may start
//! with `-`, as they always could.

#[cfg(windows)]
use clap::Args;
use clap::Parser;

#[derive(Parser, Debug)]
#[command(name = "ci-pool", version, about = "A pool of self-hosted GitHub Actions runners and a merge queue")]
#[command(args_conflicts_with_subcommands = true)]
pub struct Cli {
    /// With no command: whether the pool runs, what it runs and what needs a person.
    #[cfg(windows)]
    #[command(flatten)]
    pub glance: Conf,
    #[command(subcommand)]
    pub cmd: Option<crate::cmd::Cmd>,
}

/// `--config FILE`: the config of the commands on Windows (default: `ci-pool.toml` beside the program;
/// a command that only reads takes the registered service's config when none is beside the program).
#[cfg(windows)]
#[derive(Args, Debug, Default, PartialEq)]
pub struct Conf {
    /// The config file (default: ci-pool.toml beside the program; a command that only reads falls back to the registered service's, one that changes something does not)
    #[arg(long, value_name = "FILE")]
    pub config: Option<String>,
}

#[cfg(windows)]
impl Conf {
    /// The config of a command, which has to say whether it only reads or changes something.
    pub fn path(&self, needs: crate::config::Needs) -> String {
        match &self.config {
            Some(c) => {
                crate::config::config_was_named();
                c.clone()
            }
            None => crate::config::default_path(needs),
        }
    }
}


pub fn parse() -> Cli {
    Cli::parse()
}

/// What the tests of the commands share: parse a line as the whole program does, or as one part's
/// commands alone.
#[cfg(test)]
pub mod testing {
    use super::Cli;
    use clap::Parser;

    pub fn p(line: &str) -> Result<Cli, clap::Error> {
        Cli::try_parse_from(argv(line))
    }

    /// The line as one part's own commands: `part::<supervisor::Cmd>("once --spawn")`.
    pub fn part<C: clap::Subcommand>(line: &str) -> Result<C, clap::Error> {
        let m = C::augment_subcommands(clap::Command::new("ci-pool")).try_get_matches_from(argv(line))?;
        C::from_arg_matches(&m)
    }

    #[cfg(windows)]
    /// A struct of flags parsed on its own, the way the line another part writes for it is.
    pub fn parse_as<A: clap::Args + clap::FromArgMatches>(name: &'static str, argv: &[String]) -> A {
        let line = std::iter::once(name.to_string()).chain(argv.iter().cloned());
        let m = A::augment_args(clap::Command::new(name)).try_get_matches_from(line).unwrap_or_else(|e| panic!("{name} {argv:?}: {e}"));
        A::from_arg_matches(&m).unwrap()
    }

    fn argv(line: &str) -> Vec<String> {
        let mut v = vec!["ci-pool".to_string()];
        v.extend(shell_words(line));
        v
    }

    /// Splits on spaces; a word in single quotes keeps its spaces.
    fn shell_words(s: &str) -> Vec<String> {
        let (mut out, mut cur, mut q, mut any) = (Vec::new(), String::new(), false, false);
        for c in s.chars() {
            match c {
                '\'' => {
                    q = !q;
                    any = true;
                }
                ' ' if !q => {
                    if any || !cur.is_empty() {
                        out.push(std::mem::take(&mut cur));
                    }
                    any = false;
                }
                c => cur.push(c),
            }
        }
        if any || !cur.is_empty() {
            out.push(cur);
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::testing::p;
    use super::*;
    use clap::CommandFactory;

    #[test]
    fn the_definition_is_consistent() {
        Cli::command().debug_assert();
    }

    #[test]
    fn an_unknown_flag_or_command_is_a_usage_error() {
        for line in ["nonsense", "--nonsense", "doctor --nonsense", "enter o/r --nonsense", "mcp --x", "slot-exec --nonsense", "topo --nonsense", "gc --config x --nonsense"] {
            let e = p(line).err().unwrap_or_else(|| panic!("{line} was accepted"));
            assert_eq!(e.exit_code(), 2, "{line}");
        }
    }

    #[test]
    fn help_and_version_end_well() {
        let one = if cfg!(windows) { "doctor --help" } else { "slot-exec --help" };
        for line in ["--help", "--version", one] {
            let e = p(line).err().unwrap();
            assert_eq!(e.exit_code(), 0, "{line}");
        }
    }

    #[cfg(windows)]
    #[test]
    fn no_arguments_is_the_summary_and_flags_without_a_command_are_too() {
        let c = p("").unwrap();
        assert!(c.cmd.is_none() && c.glance == Conf::default());
        let c = p("--config C:/x/ci-pool.toml").unwrap();
        assert!(c.cmd.is_none() && c.glance == Conf { config: Some("C:/x/ci-pool.toml".to_string()) });
    }

    #[cfg(unix)]
    #[test]
    fn no_arguments_parses_to_no_command() {
        assert!(p("").unwrap().cmd.is_none());
    }
}
