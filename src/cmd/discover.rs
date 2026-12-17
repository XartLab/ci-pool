//! `ci-pool discover`.
use crate::cli::Conf;
use crate::gh::Gh;
use crate::mcp::tools::{json_of, none, token};
use crate::mcp::{Ctx, Tool};
use serde_json::Value;
use clap::Subcommand;


#[derive(Subcommand, Debug)]
pub enum Cmd {
    /// Which repositories the pool would serve right now
    #[command(display_order = 4)]
    Discover(Conf),
}

pub fn run(cmd: Cmd, needs: crate::config::Needs) -> i32 {
    match cmd {
        Cmd::Discover(a) => crate::discover::net::cmd(&a.path(needs)),
    }
}

/// This part's MCP tools: reads of what its commands read.
pub fn tools() -> Vec<Tool> {
    vec![
        Tool { order: 1, call: discover, name: "discover", description: "Which organizations and repositories the pool would serve right now (those whose workflows name the pool in runs-on), which of them are public, and how many GitHub API calls finding out took. Same as `ci-pool discover`.", input_schema: none() },
    ]
}

fn discover(c: &Ctx, _: &Value) -> Result<Value, String> {
    json_of(&crate::discover::net::look(&c.config, &Gh::for_program(token(c)?, &crate::mcp::tools::program(c)))?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::testing::part;

    fn cmd(line: &str) -> Cmd {
        part::<Cmd>(line).unwrap_or_else(|e| panic!("{line}: {e}"))
    }

    #[test]
    fn discover_takes_a_config() {
        let Cmd::Discover(c) = cmd("discover");
        assert_eq!(c, Conf::default());
        let Cmd::Discover(c) = cmd("discover --config D:/a.toml");
        assert_eq!(c, Conf { config: Some("D:/a.toml".into()) });
    }
}
