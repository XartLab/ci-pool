//! Jobs on Windows: the slot, its entry and its hook, and the check that runs stand-ins through it.
use crate::cli::Conf;
use clap::{Args, Subcommand};


#[derive(Subcommand, Debug)]
pub enum Cmd {
    /// Run stand-in jobs through the real Windows slot
    #[command(display_order = 22)]
    WinCheck(Conf),
    /// One job on Windows; the supervisor starts it
    #[command(hide = true)]
    WinSlot(WinSlot),
    /// Join a job object, then run a program: `win-in JOB PROGRAM ARGS...`
    #[command(hide = true)]
    WinIn(Words),
    /// The runner's job-started hook on Windows
    #[command(hide = true)]
    WinHook,
}

pub fn run(cmd: Cmd, needs: crate::config::Needs) -> i32 {
    match cmd {
        Cmd::WinCheck(a) => crate::winslot::check(&a, needs),
        Cmd::WinSlot(a) => crate::winslot::run(&a),
        Cmd::WinIn(a) => crate::winslot::inner(&a.words),
        Cmd::WinHook => crate::winslot::hook(),
    }
}

/// `win-slot`: one job on Windows (`winslot::slot_args` writes the line).
#[derive(Args, Debug, PartialEq)]
pub struct WinSlot {
    #[arg(long, default_value_t = 0)]
    pub id: u64,
    #[arg(long, allow_hyphen_values = true)]
    pub repo: String,
    #[arg(long, allow_hyphen_values = true)]
    pub dir: String,
    #[arg(long, default_value_t = 0)]
    pub mem_mb: u64,
    #[arg(long, default_value_t = 28800)]
    pub max_secs: u64,
    #[arg(long, default_value_t = 90)]
    pub idle_kill: u64,
    #[arg(long, default_value_t = 8)]
    pub max_slots: usize,
    #[arg(long)]
    pub public: bool,
    #[arg(long, default_value_t = 0)]
    pub targets: u32,
    #[arg(long, allow_hyphen_values = true, default_value = "")]
    pub cpus: String,
    #[arg(long, default_value_t = 0)]
    pub threads: u32,
    #[arg(long, allow_hyphen_values = true, default_value = "")]
    pub hook_config: String,
    #[arg(long, default_value_t = 0)]
    pub target_cap_mb: u64,
}

/// `win-in JOB PROGRAM ARGS...`: everything after the command name belongs to the program.
#[derive(Args, Debug, PartialEq)]
pub struct Words {
    #[arg(num_args = 0.., trailing_var_arg = true, allow_hyphen_values = true)]
    pub words: Vec<String>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::testing::part;

    fn cmd(line: &str) -> Cmd {
        part::<Cmd>(line).unwrap_or_else(|e| panic!("{line}: {e}"))
    }

    #[test]
    fn win_check_takes_a_config() {
        let Cmd::WinCheck(c) = cmd("win-check") else { panic!() };
        assert_eq!(c, Conf::default());
        let Cmd::WinCheck(c) = cmd("win-check --config D:/a.toml") else { panic!() };
        assert_eq!(c, Conf { config: Some("D:/a.toml".into()) });
    }

    /// The line `wsl` and `winslot` build for the Windows slot, and the one `win-check` builds.
    #[test]
    fn the_lines_the_program_builds_for_windows_parse() {
        use clap::Parser;
        let cfg = crate::config::parse(crate::config::SAMPLE).unwrap();
        let spec = crate::winslot::WinSpec { id: 7, repo: "acme/-web".into(), mem_max_mb: 3000, max_secs: 600, threads: 2, targets: 1, cpus: "0-1".into(), public: true };
        let mut v = vec!["ci-pool".to_string()];
        v.extend(crate::winslot::slot_args(&cfg, &spec, "C:/x/ci-pool.toml"));
        let Some(crate::cmd::Cmd::Winslot(Cmd::WinSlot(w))) = crate::cli::Cli::try_parse_from(&v).unwrap().cmd else { panic!("{v:?}") };
        assert_eq!((w.id, w.repo.as_str(), w.mem_mb, w.max_secs, w.hook_config.as_str(), w.cpus.as_str(), w.threads, w.targets, w.public), (7, "acme/-web", 3000, 600, "C:/x/ci-pool.toml", "0-1", 2, 1, true));
        let Cmd::WinSlot(w) = cmd("win-slot --id 5 --repo check/standin --dir D:/d --mem-mb 64 --max-secs 120 --idle-kill 3 --hook-config D:/c.toml --cpus 0-1 --threads 2 --targets 1") else { panic!() };
        assert_eq!((w.id, w.idle_kill, w.max_slots, w.target_cap_mb, w.public), (5, 3, 8, 0, false));
        let Cmd::WinSlot(w) = cmd("win-slot --repo r --dir d --cpus '' --hook-config ''") else { panic!() };
        assert_eq!((w.id, w.mem_mb, w.max_secs, w.idle_kill, w.max_slots, w.threads, w.targets, w.cpus.as_str()), (0, 0, 28800, 90, 8, 0, 0, ""));
        assert!(part::<Cmd>("win-slot --repo r").is_err());
        assert!(matches!(cmd("win-hook"), Cmd::WinHook));
    }

    #[test]
    fn win_in_passes_the_whole_line_through() {
        let Cmd::WinIn(w) = cmd("win-in job-1 powershell.exe -NoLogo -NoProfile -Command 'Get-ChildItem -Force'") else { panic!() };
        assert_eq!(w.words, ["job-1", "powershell.exe", "-NoLogo", "-NoProfile", "-Command", "Get-ChildItem -Force"]);
        let Cmd::WinIn(w) = cmd("win-in job-1 C:/r/bin/Runner.Listener.exe run") else { panic!() };
        assert_eq!(w.words, ["job-1", "C:/r/bin/Runner.Listener.exe", "run"]);
        let Cmd::WinIn(w) = cmd("win-in") else { panic!() };
        assert!(w.words.is_empty());
        let Cmd::WinIn(w) = cmd("win-in j prog --help --config") else { panic!() };
        assert_eq!(w.words, ["j", "prog", "--help", "--config"]);
    }
}
