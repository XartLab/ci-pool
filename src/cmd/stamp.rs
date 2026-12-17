//! `ci-pool stamp`.

use clap::Subcommand;

#[derive(Subcommand, Debug)]
pub enum Cmd {
    #[command(hide = true)]
    Stamp,
}

pub fn run(cmd: Cmd) -> i32 {
    match cmd {
        Cmd::Stamp => crate::stamp::run(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stamp_takes_nothing() {
        assert!(matches!(crate::cli::testing::part::<Cmd>("stamp"), Ok(Cmd::Stamp)));
    }
}
