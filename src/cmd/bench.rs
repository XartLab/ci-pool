//! `ci-pool bench`.
use crate::cli::Conf;
use clap::{Args, Subcommand};


#[derive(Subcommand, Debug)]
pub enum Cmd {
    /// Build time of a repository by threads on this machine, or memory stress with --stress/--raise
    #[command(display_order = 9)]
    Bench(Bench),
}

pub fn run(cmd: Cmd, needs: crate::config::Needs) -> i32 {
    match cmd {
        Cmd::Bench(a) => crate::bench::cmd(&a, needs),
    }
}

#[derive(Args, Debug, PartialEq)]
pub struct Bench {
    /// `owner/name` (not needed with --stress or --raise)
    #[arg(allow_hyphen_values = true)]
    pub repo: Option<String>,
    #[command(flatten)]
    pub conf: Conf,
    /// Jobs that take too much memory, alone and together, while the machine is watched
    #[arg(long)]
    pub stress: bool,
    /// A job that outgrows its memory limit is given more
    #[arg(long)]
    pub raise: bool,
    #[arg(long, default_value_t = 8)]
    pub threads: u32,
    #[arg(long, value_name = "MB")]
    pub mem_mb: Option<u64>,
    #[arg(long)]
    pub sweep: bool,
    #[arg(long)]
    pub keep: bool,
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
    fn bench_takes_its_flags() {
        let Cmd::Bench(b) = cmd("bench acme/web --sweep --threads 4 --mem-mb 1000 --keep --config c");
        assert_eq!(b, Bench { repo: Some("acme/web".into()), conf: conf("c"), stress: false, raise: false, threads: 4, mem_mb: Some(1000), sweep: true, keep: true });
        let Cmd::Bench(b) = cmd("bench --stress");
        assert_eq!((b.repo, b.stress, b.raise, b.threads, b.mem_mb), (None, true, false, 8, None));
        let Cmd::Bench(b) = cmd("bench --raise");
        assert!(b.raise);
    }
}
