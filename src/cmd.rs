//! Every command, by the part that owns it: one line per part here, the rest in `cmd/<part>.rs`.
//!
//! A part's file holds its argument structs, a `Cmd` enum of its commands (each with the
//! `about` that `--help` shows, `display_order` as its place in that list) and `run`, which
//! calls the library code with values. `cli.rs` is the top-level parser and the pieces shared by
//! commands; `main.rs` hands the parsed command to `run` below. A new part is: its file, a `mod`
//! line, a variant of `Cmd` and an arm of `run`.

use clap::Subcommand;

#[cfg(windows)]
use crate::config::Needs;

#[cfg(windows)]
pub mod setup;
#[cfg(windows)]
pub mod supervisor;
#[cfg(windows)]
pub mod holds;
#[cfg(windows)]
pub mod discover;
#[cfg(windows)]
pub mod upkeep;
#[cfg(windows)]
pub mod bench;
#[cfg(windows)]
pub mod diagnose;
#[cfg(windows)]
pub mod explain;
#[cfg(windows)]
pub mod note;
#[cfg(windows)]
pub mod confcheck;
#[cfg(windows)]
pub mod health;
#[cfg(windows)]
pub mod mcp;
#[cfg(windows)]
pub mod winslot;
#[cfg(windows)]
pub mod scaleset;
#[cfg(windows)]
pub mod testscmd;
#[cfg(windows)]
pub mod update;
#[cfg(windows)]
pub mod queueview;
#[cfg(windows)]
pub mod queueinfo;

// Built on both halves: the Windows half writes these lines and its tests parse them.
pub mod slot;
pub mod gc;
pub mod guest;
#[cfg(unix)]
pub mod topo;
#[cfg(unix)]
pub mod stamp;

#[derive(Subcommand, Debug)]
pub enum Cmd {
    #[cfg(windows)]
    #[command(flatten)]
    Setup(setup::Cmd),
    #[cfg(windows)]
    #[command(flatten)]
    Supervisor(supervisor::Cmd),
    #[cfg(windows)]
    #[command(flatten)]
    Discover(discover::Cmd),
    #[cfg(windows)]
    #[command(flatten)]
    Upkeep(upkeep::Cmd),
    #[cfg(windows)]
    #[command(flatten)]
    Bench(bench::Cmd),
    #[cfg(windows)]
    #[command(flatten)]
    Diagnose(diagnose::Cmd),
    #[cfg(windows)]
    #[command(flatten)]
    Explain(explain::Cmd),
    #[cfg(windows)]
    #[command(flatten)]
    Note(note::Cmd),
    #[cfg(windows)]
    #[command(flatten)]
    Config(confcheck::Cmd),
    #[cfg(windows)]
    #[command(flatten)]
    Health(health::Cmd),
    #[cfg(windows)]
    #[command(flatten)]
    Mcp(mcp::Cmd),
    #[cfg(windows)]
    #[command(flatten)]
    Winslot(winslot::Cmd),
    #[cfg(windows)]
    #[command(flatten)]
    Scaleset(scaleset::Cmd),
    #[cfg(windows)]
    #[command(flatten)]
    Tests(testscmd::Cmd),
    #[cfg(windows)]
    #[command(flatten)]
    QueueInfo(queueinfo::Cmd),
    #[cfg(windows)]
    #[command(flatten)]
    Update(update::Cmd),
    #[cfg(unix)]
    #[command(flatten)]
    Slot(slot::Cmd),
    #[cfg(unix)]
    #[command(flatten)]
    Topo(topo::Cmd),
    #[cfg(unix)]
    #[command(flatten)]
    Gc(gc::Cmd),
    #[cfg(unix)]
    #[command(flatten)]
    Guest(guest::Cmd),
    #[cfg(unix)]
    #[command(flatten)]
    Stamp(stamp::Cmd),
}

pub fn run(cmd: Cmd) -> i32 {
    #[cfg(windows)]
    let needs = needs_of(&cmd);
    match cmd {
        #[cfg(windows)]
        Cmd::Setup(c) => setup::run(c),
        #[cfg(windows)]
        Cmd::Supervisor(c) => supervisor::run(c, needs),
        #[cfg(windows)]
        Cmd::Discover(c) => discover::run(c, needs),
        #[cfg(windows)]
        Cmd::Upkeep(c) => upkeep::run(c, needs),
        #[cfg(windows)]
        Cmd::Bench(c) => bench::run(c, needs),
        #[cfg(windows)]
        Cmd::Diagnose(c) => diagnose::run(c, needs),
        #[cfg(windows)]
        Cmd::Explain(c) => explain::run(c, needs),
        #[cfg(windows)]
        Cmd::Note(c) => note::run(c, needs),
        #[cfg(windows)]
        Cmd::Config(c) => confcheck::run(c, needs),
        #[cfg(windows)]
        Cmd::Health(c) => health::run(c, needs),
        #[cfg(windows)]
        Cmd::Mcp(c) => mcp::run(c, needs),
        #[cfg(windows)]
        Cmd::Winslot(c) => winslot::run(c, needs),
        #[cfg(windows)]
        Cmd::Scaleset(c) => scaleset::run(c),
        #[cfg(windows)]
        Cmd::Tests(c) => testscmd::run(c, needs),
        #[cfg(windows)]
        Cmd::QueueInfo(c) => queueinfo::run(c),
        #[cfg(windows)]
        Cmd::Update(c) => update::run(c, needs),
        #[cfg(unix)]
        Cmd::Slot(c) => slot::run(c),
        #[cfg(unix)]
        Cmd::Topo(c) => topo::run(c),
        #[cfg(unix)]
        Cmd::Gc(c) => gc::run(c),
        #[cfg(unix)]
        Cmd::Guest(c) => guest::run(c),
        #[cfg(unix)]
        Cmd::Stamp(c) => stamp::run(c),
    }
}

/// What a command does with the config it takes, which is the one thing that decides whether it may fall back to the registered
/// service's config when none sits beside the program: `Reads` (a command that only looks) may, `Changes` (one that writes, drives
/// or acts on an install) never does, because it would act on an install the person did not name. The single place that says so:
/// `run` hands the answer to the command, and the command asks `Conf::path` with it. A command added to any part has to be listed
/// here (the match has no catch-all, so it does not compile until it is), and a test reads the same answer back for each command
/// that takes `--config`. The commands that take no default config at all (`setup` looks the service up itself, the scale set
/// commands take none) say `Changes`, which is what they would be if they did.
#[cfg(windows)]
pub fn needs_of(cmd: &Cmd) -> Needs {
    use Needs::{Changes, Reads};
    match cmd {
        // Prints the install file with the repository filled in: nothing is read or written.
        Cmd::Setup(setup::Cmd::Skill { .. }) => Reads,
        Cmd::Setup(_) | Cmd::Scaleset(_) | Cmd::Bench(_) | Cmd::Winslot(_) => Changes,
        // `update` replaces the program the service runs and writes `current.json` and `launcher.json`'s neighbours:
        // it changes the install it is told to. What only looks (`--check`, the protocol line) reads.
        Cmd::Update(update::Cmd::Update(a)) if a.check || a.launcher_protocol => Reads,
        Cmd::Update(_) => Changes,
        Cmd::Supervisor(c) => match c {
            supervisor::Cmd::Run(_) | supervisor::Cmd::Once(_) | supervisor::Cmd::Cleanup(_) | supervisor::Cmd::Selftest(_) => Changes,
            supervisor::Cmd::Add(a) if !a.dry_run => Changes,
            supervisor::Cmd::Queue(supervisor::Queue { sub: Some(supervisor::QueueSub::Hold(h)), .. }) => crate::supervisor::holds_needs(h),
            supervisor::Cmd::Queue(a) if a.write => Changes,
            supervisor::Cmd::Add(_) | supervisor::Cmd::Queue(_) | supervisor::Cmd::Doctor(_) | supervisor::Cmd::Status(_) | supervisor::Cmd::Health(_) => Reads,
        },
        Cmd::Upkeep(c) => match c {
            upkeep::Cmd::Clean(a) if !a.apply => Reads,
            upkeep::Cmd::Clean(_) | upkeep::Cmd::Enter(_) | upkeep::Cmd::RunnerUpdate(_) => Changes,
        },
        Cmd::Health(health::Cmd::Report(a)) if a.post => Changes,
        Cmd::Health(_) => Reads,
        Cmd::Tests(testscmd::Cmd::Tests(a)) => match &a.sub {
            Some(testscmd::TestsCmd::Quarantine { cmd: testscmd::Quarantine::Add { .. } | testscmd::Quarantine::Rm { .. } | testscmd::Quarantine::Prune { apply: true } }) => Changes,
            _ => Reads,
        },
        Cmd::Explain(explain::Cmd::Explain(a)) if a.send => Changes,
        Cmd::Discover(_) | Cmd::Diagnose(_) | Cmd::Explain(_) | Cmd::Note(_) | Cmd::Config(_) | Cmd::Mcp(_) | Cmd::QueueInfo(_) => Reads,
    }
}

#[cfg(test)]
mod tests {

    /// Every command that takes `--config` is in this list with what it does with it, read back from `needs_of` (the one place
    /// that says so); a command that is not in the list fails here until it is.
    #[cfg(windows)]
    #[test]
    fn every_command_that_takes_a_config_says_whether_it_reads_or_changes() {
        use crate::config::Needs::{Changes, Reads};
        let cases: &[(&str, crate::config::Needs)] = &[
            ("status", Reads), ("health", Reads), ("doctor", Reads), ("discover", Reads), ("why acme/web", Reads), ("explain f.log", Reads), ("explain f.log --send", Changes), ("note acme/web 7", Reads), ("mcp", Reads),
            ("report", Reads), ("report --post", Changes), ("eval o/r", Reads), ("queue", Reads), ("queue --write", Changes), ("clean", Reads), ("clean --apply", Changes),
            ("add acme/web --dry-run", Reads), ("add acme/web", Changes),
            ("tests", Reads), ("tests show t", Reads), ("tests quarantine list", Reads), ("tests quarantine add t --repo o/r --reason r", Changes), ("tests quarantine rm t", Changes), ("tests quarantine prune", Reads), ("tests quarantine prune --apply", Changes),
            ("tests show t --prompt", Reads), ("tests settings", Reads), ("tests log", Reads), ("tests trend", Reads), ("tests quarantine log", Reads),
            ("config validate", Reads), ("config simulate acme/web#4", Reads),
            ("run", Changes), ("once", Changes), ("cleanup", Changes), ("enter acme/web", Changes), ("bench acme/web", Changes), ("selftest", Changes), ("runner-update", Changes), ("win-check", Changes),
            ("setup", Changes), ("update", Changes), ("update --rollback", Changes), ("update --check", Reads),
        ];
        for (line, want) in cases {
            let cli = crate::cli::testing::p(line).unwrap_or_else(|e| panic!("{line}: {e}"));
            assert_eq!(super::needs_of(&cli.cmd.expect("a command")), *want, "{line}");
        }
        let root = crate::cli::Cli::command();
        let listed: Vec<&str> = cases.iter().map(|(l, _)| l.split(' ').next().unwrap()).collect();
        let missing: Vec<&str> = root
            .get_subcommands()
            .filter(|sub| sub.get_arguments().any(|a| a.get_id() == "config") || sub.get_subcommands().any(|s| s.get_arguments().any(|a| a.get_id() == "config")))
            .map(|sub| sub.get_name())
            .filter(|n| !listed.contains(n))
            .collect();
        assert!(missing.is_empty(), "these take --config and are not in the list above (add them with what `needs_of` says): {missing:?}");
    }

    use crate::cli::Cli;
    #[cfg(windows)]
    use crate::cli::testing::parse_as;
    use clap::CommandFactory;

    /// Every command of this half by name, hidden ones too (sorted). A command added, renamed or
    /// removed shows here, and its `--help` text is checked by `tools/help-check.sh`.
    #[cfg(windows)]
    const NAMES: &[&str] = &[
        "add", "bench", "clean", "cleanup", "config", "discover", "doctor", "enter", "eval", "explain", "health", "mcp", "note", "once", "queue", "queue-info", "report", "run", "runner-update", "scaleset-check", "scaleset-e2e",
        "scaleset-rm", "selftest", "setup", "skill", "status", "tests", "update", "why", "win-check", "win-hook", "win-in", "win-slot",
    ];
    #[cfg(windows)]
    const HIDDEN: &[&str] = &["skill", "win-hook", "win-in", "win-slot"];
    #[cfg(unix)]
    const NAMES: &[&str] = &["gc", "guest-check", "guest-clean", "guest-config", "guest-forget", "guest-info", "guest-install", "guest-reclaim", "guest-sessions", "hook-start", "reclaim", "slot-enter", "slot-exec", "stamp", "topo"];
    #[cfg(unix)]
    const HIDDEN: &[&str] = NAMES;

    /// What `ci-pool --help` lists, in its order.
    #[cfg(windows)]
    const HELP_ORDER: &[&str] = &[
        "setup", "run", "once", "add", "discover", "queue", "clean", "tests", "enter", "bench", "why", "explain", "note", "runner-update", "doctor", "config", "report", "mcp", "status", "health", "cleanup", "selftest", "win-check",
        "scaleset-check", "scaleset-e2e", "scaleset-rm", "queue-info", "update", "eval",
    ];

    #[test]
    fn the_command_names_are_the_ones_listed() {
        let cli = Cli::command();
        let mut names: Vec<&str> = cli.get_subcommands().map(|c| c.get_name()).collect();
        names.sort_unstable();
        assert_eq!(names, NAMES);
    }

    #[test]
    fn the_hidden_commands_are_the_ones_the_program_starts_itself() {
        let cli = Cli::command();
        let mut hidden: Vec<&str> = cli.get_subcommands().filter(|c| c.is_hide_set()).map(|c| c.get_name()).collect();
        hidden.sort_unstable();
        assert_eq!(hidden, HIDDEN);
    }

    #[cfg(windows)]
    #[test]
    fn help_lists_the_commands_in_this_order() {
        let cli = Cli::command();
        let mut shown: Vec<(usize, &str)> = cli.get_subcommands().filter(|c| !c.is_hide_set()).map(|c| (c.get_display_order(), c.get_name())).collect();
        shown.sort();
        assert_eq!(shown.iter().map(|s| s.1).collect::<Vec<_>>(), HELP_ORDER);
        // A place in the list is taken once.
        let mut orders: Vec<usize> = shown.iter().map(|s| s.0).collect();
        orders.dedup();
        assert_eq!(orders.len(), shown.len());
    }

    // What the Windows half writes for the Linux half, parsed by the Linux half's own arguments.
    /// The lines `wsl::slot_args` and `wsl::enter_args` build for the Linux half, through the
    /// real functions; the Linux half's own tests parse the same flags as commands.
    #[cfg(windows)]
    #[test]
    fn the_lines_written_for_the_linux_half_parse() {
                let mut cfg = crate::config::parse(crate::config::SAMPLE).unwrap();
        cfg.env.insert("A".into(), "-1".into());
        for (outside, public, real_paths) in [(false, false, false), (true, false, false), (false, true, true)] {
            let spec = crate::wsl::SlotSpec { id: 3, repo: "acme/web".into(), mem_max_mb: 100, max_secs: 60, threads: 2, targets: 0, cpus: "0-1".into(), public, outside, real_paths };
            let args = crate::wsl::slot_args(&cfg, &spec);
            let at = args.iter().position(|a| a == "slot-exec").unwrap();
            let o: super::slot::SlotOpts = parse_as("slot-exec", &args[at + 1..]);
            assert_eq!((o.id, o.repo.as_str(), o.outside, o.public, o.env.contains(&"A=-1".to_string())), (3, "acme/web", outside, public, true));
            assert_eq!(o.hide.is_empty(), !outside);
            let shell = crate::wsl::enter_args(&cfg, &spec, Some(1), Some("-x --y"));
            let at = shell.iter().position(|a| a == "slot-enter").unwrap();
            let e: super::slot::SlotEnter = parse_as("slot-enter", &shell[at + 1..]);
            assert_eq!((e.slot, e.cmd.as_deref(), e.opts.id), (Some(1), Some("-x --y"), 3));
        }
    }

    /// `wsl::guest_reclaim` and `wsl::guest_clean` write these lines (the flags in this order).
    #[cfg(windows)]
    #[test]
    fn the_lines_written_for_guest_commands_parse() {
        let line = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        let r: super::guest::Reclaim = parse_as("reclaim", &line(&["--slice", "ci.slice"]));
        assert_eq!(r.slice, "ci.slice");
        let c: super::gc::GuestClean = parse_as("guest-clean", &line(&["--config", "/etc/ci-pool/ci-pool.toml", "--apply", "--all"]));
        assert_eq!(c, super::gc::GuestClean { config: "/etc/ci-pool/ci-pool.toml".into(), apply: true, all: true });
        let c: super::gc::GuestClean = parse_as("guest-clean", &line(&["--config", "/etc/ci-pool/ci-pool.toml"]));
        assert_eq!((c.apply, c.all), (false, false));
        // `wsl::guest_forget` writes this line.
        let f: super::gc::GuestForget = parse_as("guest-forget", &line(&["--config", "/etc/ci-pool/ci-pool.toml", "--", "acme/app"]));
        assert_eq!(f, super::gc::GuestForget { config: "/etc/ci-pool/ci-pool.toml".into(), repo: "acme/app".into() });
        // `wsl::guest_reclaim_disk` writes this line.
        let r: super::gc::GuestReclaim = parse_as("guest-reclaim", &line(&["--config", "/etc/ci-pool/ci-pool.toml", "--need-mb", "4200"]));
        assert_eq!(r, super::gc::GuestReclaim { config: "/etc/ci-pool/ci-pool.toml".into(), need_mb: 4200 });
    }
}
