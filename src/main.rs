//! ci-pool: the command line, and where every module is declared.
//!
//! A new module is one line in the list below that names the halves it is built on. The commands
//! of a module are registered in `cmd.rs` and `cmd/<module>.rs`, not here.

// Both halves.
mod caches;
mod cli;
mod cmd;
mod config;
mod exitcode;
mod junit;
mod sha;

// Both halves; the Linux half builds them only for the tests of what the Windows half writes.
#[cfg_attr(unix, allow(dead_code))]
mod admit;
#[cfg_attr(unix, allow(dead_code))]
mod attention;
#[cfg_attr(unix, allow(dead_code))]
mod confcheck;
#[cfg_attr(unix, allow(dead_code))]
mod diagnose;
#[cfg_attr(unix, allow(dead_code))]
mod explain;
#[cfg_attr(unix, allow(dead_code))]
mod flaky;
#[cfg_attr(unix, allow(dead_code))]
mod jobnote;
#[cfg_attr(unix, allow(dead_code))]
mod log;
#[cfg_attr(unix, allow(dead_code))]
mod lru;
#[cfg_attr(unix, allow(dead_code))]
mod mcp;
#[cfg_attr(unix, allow(dead_code))]
mod note;
#[cfg_attr(unix, allow(dead_code))]
mod outcome;
#[cfg_attr(unix, allow(dead_code))]
mod paging;
#[cfg_attr(unix, allow(dead_code))]
mod peaks;
#[cfg_attr(unix, allow(dead_code))]
mod quarantine;
#[cfg_attr(unix, allow(dead_code))]
mod ratelimit;
#[cfg_attr(unix, allow(dead_code))]
mod sched;
#[cfg_attr(unix, allow(dead_code))]
mod simulate;
#[cfg_attr(unix, allow(dead_code))]
mod cieval;
mod supersede;
#[cfg_attr(unix, allow(dead_code))]
mod testhealth;
#[cfg_attr(unix, allow(dead_code))]
mod vitals;

// Both halves; each half uses a part of them.
mod domain;
#[allow(dead_code)]
mod scaleset;
#[allow(dead_code)]
mod topo;
#[allow(dead_code)]
mod prog;
#[allow(dead_code)]
mod util;
#[cfg(test)]
mod testrules;

// The Windows half: the supervisor, the Windows slot, everything that talks to GitHub or the distro.
#[cfg(windows)]
mod bench;
#[cfg_attr(unix, allow(dead_code))]
mod discover;
#[cfg(windows)]
mod gh;
#[cfg(windows)]
mod health;
#[cfg(windows)]
mod onboard;
#[cfg(windows)]
mod settings;
#[cfg(windows)]
mod setup;
#[cfg(windows)]
mod supervisor;
#[cfg(windows)]
mod token;
#[cfg(windows)]
mod testscmd;
#[cfg(windows)]
mod update;
#[cfg(windows)]
mod upkeep;
#[cfg(windows)]
mod winslot;
#[cfg(windows)]
mod winsys;
#[cfg(windows)]
mod wsl;

#[cfg(any(unix, test))]
mod session_scan;

// The Linux half: what runs inside the distro.
#[cfg(unix)]
mod door;
#[cfg(unix)]
mod gc;
#[cfg(unix)]
mod guest;
#[cfg(unix)]
mod slot;
#[cfg(unix)]
mod stamp;

fn main() {
    #[cfg(windows)]
    if let Some(code) = winslot::standin() {
        std::process::exit(code);
    }
    // Started from an install's launcher (`ci-pool.exe` with a `current.json` beside it), a command
    // runs the version `current.json` names, and `run` is the service that tries and judges updates.
    #[cfg(windows)]
    if let Some(code) = update::forward(std::env::args_os().collect()) {
        std::process::exit(code);
    }
    std::process::exit(dispatch(cli::parse()));
}

fn dispatch(cli: cli::Cli) -> i32 {
    // No command: what a person wants first is whether it runs and what to type next.
    #[cfg(windows)]
    let Some(cmd) = cli.cmd else { return supervisor::glance(&cli.glance, config::Needs::Reads) };
    #[cfg(unix)]
    let Some(cmd) = cli.cmd else {
        use clap::CommandFactory;
        let _ = cli::Cli::command().write_help(&mut std::io::stderr());
        return 2;
    };
    cmd::run(cmd)
}
