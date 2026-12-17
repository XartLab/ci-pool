//! `ci-pool topo`: the hardware layout.

use clap::{Args, Subcommand};

#[derive(Subcommand, Debug)]
pub enum Cmd {
    /// Hardware layout as JSON, or one line per cache domain with --human
    #[command(hide = true)]
    Topo(Topo),
}

pub fn run(cmd: Cmd) -> i32 {
    match cmd {
        Cmd::Topo(a) => topo(a.human),
    }
}

fn topo(human: bool) -> i32 {
    match crate::topo::detect() {
        Ok(t) => {
            if human {
                println!("{} vendor={} family={} model={} target_cpu={}", t.model, t.vendor, t.family, t.model_id, t.target_cpu);
                for d in &t.l3 {
                    println!("l3 id={} kb={} cpus={}", d.id, d.kb, crate::topo::fmt_list(&d.cpus));
                }
            } else {
                println!("{}", serde_json::to_string(&t).unwrap_or_default());
            }
            0
        }
        Err(e) => {
            eprintln!("topo: {e}");
            1
        }
    }
}

#[derive(Args, Debug, PartialEq)]
pub struct Topo {
    #[arg(long)]
    pub human: bool,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::testing::part;

    #[test]
    fn topo_takes_human() {
        let Cmd::Topo(t) = part::<Cmd>("topo --human").unwrap();
        assert!(t.human);
        let Cmd::Topo(t) = part::<Cmd>("topo").unwrap();
        assert!(!t.human);
    }
}
