//! `ci-pool mcp`.
use crate::cli::Conf;
use clap::Subcommand;


#[derive(Subcommand, Debug)]
pub enum Cmd {
    /// The read-only commands as tools for an agent, on standard input and output
    #[command(display_order = 17)]
    Mcp(Conf),
}

pub fn run(cmd: Cmd, needs: crate::config::Needs) -> i32 {
    match cmd {
        Cmd::Mcp(a) => crate::mcp::tools::run(&a.path(needs)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::testing::part;

    fn cmd(line: &str) -> Cmd {
        part::<Cmd>(line).unwrap_or_else(|e| panic!("{line}: {e}"))
    }

    #[test]
    fn mcp_takes_a_config() {
        let Cmd::Mcp(c) = cmd("mcp");
        assert_eq!(c, Conf::default());
        let Cmd::Mcp(c) = cmd("mcp --config D:/a.toml");
        assert_eq!(c, Conf { config: Some("D:/a.toml".into()) });
        assert!(part::<Cmd>("mcp --x").is_err());
    }
}
