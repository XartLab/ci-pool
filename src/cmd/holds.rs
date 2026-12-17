//! `ci-pool queue pause|resume|freeze|holds|zones`: stopping the merge queue by hand, and what is
//! in force. The arguments are here; what they do is `supervisor/holds.rs`.
use crate::cli::Conf;
use clap::{Args, Subcommand};

#[derive(Subcommand, Debug, PartialEq)]
pub enum Hold {
    /// Pause the queue: nothing is tested or merged until `resume`; pull requests keep joining, in order
    Pause(Pause),
    /// Take a pause away; the queue goes on in its old order
    #[command(alias = "unpause")]
    Resume(Scope),
    /// Freezes: hold merging back for a time or until removed, for all pull requests or some (testing goes on)
    #[command(subcommand)]
    Freeze(Freeze),
    /// What stops the queue now: pauses, freezes, merge schedules and the latest changes
    Holds(Holds),
    /// The IANA time zone names freezes and schedules accept
    Zones,
}

/// Where a pause applies: every repository, one repository, or one base branch of it.
#[derive(Args, Debug, PartialEq)]
pub struct Scope {
    /// Only this repository (`owner/name`)
    #[arg(long, allow_hyphen_values = true)]
    pub repo: Option<String>,
    /// Only this base branch of --repo
    #[arg(long, allow_hyphen_values = true, requires = "repo")]
    pub base: Option<String>,
    /// The pool's state directory (`state_dir` in the config; the queue keeps its files in `queue` under it), for when the config cannot be used and the queue's directory cannot be told from it without guessing
    #[arg(long, value_name = "DIR", allow_hyphen_values = true)]
    pub state_dir: Option<String>,
    #[command(flatten)]
    pub conf: Conf,
}

#[derive(Args, Debug, PartialEq)]
pub struct Pause {
    /// Why: every waiting pull request says it
    #[arg(long, allow_hyphen_values = true)]
    pub reason: String,
    /// Pause a repository or branch the queue does not serve (it is refused otherwise, with the list of what it serves)
    #[arg(long)]
    pub force: bool,
    #[command(flatten)]
    pub scope: Scope,
}

#[derive(Args, Debug, PartialEq)]
pub struct Show {
    #[command(flatten)]
    pub conf: Conf,
    /// The same as JSON
    #[arg(long)]
    pub json: bool,
}

#[derive(Args, Debug, PartialEq)]
pub struct Holds {
    #[command(flatten)]
    pub show: Show,
    /// Drop every pause and freeze made by command (the file, its copy and the damaged one), for when neither the file nor its copy can be read; the config is untouched
    #[arg(long)]
    pub reset: bool,
    /// Why (with `--reset`): asked for when the file can be read and holds something; who and why are recorded in the queue's event log
    #[arg(long, requires = "reset", allow_hyphen_values = true)]
    pub reason: Option<String>,
    /// The pool's state directory (`state_dir` in the config; the queue keeps its files in `queue` under it), for when the config cannot be used and the queue's directory cannot be told from it without guessing
    #[arg(long, requires = "reset", value_name = "DIR", allow_hyphen_values = true)]
    pub state_dir: Option<String>,
}

#[derive(Subcommand, Debug, PartialEq)]
pub enum Freeze {
    /// The freezes in force or to come, from the config and from commands
    List(Show),
    /// Hold merging back from a time (default: now) until a time (default: until deleted)
    Create(FreezeArgs),
    /// Change a freeze made by command; what is left out stays as it was
    Update {
        /// The freeze (`ci-pool queue freeze list` shows its id)
        id: String,
        #[command(flatten)]
        args: FreezeArgs,
    },
    /// Remove a freeze made by command; one in force needs a reason
    Delete {
        id: String,
        /// Why a freeze in force is lifted early (kept in the history)
        #[arg(long, allow_hyphen_values = true)]
        reason: Option<String>,
        #[command(flatten)]
        conf: Conf,
    },
}

#[derive(Args, Debug, PartialEq, Default)]
pub struct FreezeArgs {
    /// Why: every held-back pull request says it (required to create)
    #[arg(long, allow_hyphen_values = true)]
    pub reason: Option<String>,
    /// When it begins, `2026-12-24T18:00` (in --timezone, or with an offset); default: now
    #[arg(long, allow_hyphen_values = true)]
    pub start: Option<String>,
    /// When it ends; default: when it is deleted
    #[arg(long, allow_hyphen_values = true)]
    pub end: Option<String>,
    /// The zone --start and --end are written in (an IANA name such as Europe/Paris, listed by `ci-pool queue zones`, or an offset like +05:30); default: UTC
    #[arg(long, allow_hyphen_values = true)]
    pub timezone: Option<String>,
    /// Hold back only pull requests whose base branch matches this glob (`main`, `release/*`; repeatable: any one fits)
    #[arg(long, allow_hyphen_values = true)]
    pub base: Vec<String>,
    /// Hold back only pull requests that carry this label (repeatable: any one fits)
    #[arg(long, allow_hyphen_values = true)]
    pub label: Vec<String>,
    /// Do not hold back pull requests that carry this label (repeatable)
    #[arg(long, allow_hyphen_values = true)]
    pub without_label: Vec<String>,
    /// Hold back only pull requests by this author (repeatable: any one fits)
    #[arg(long, allow_hyphen_values = true)]
    pub author: Vec<String>,
    /// Do not hold back pull requests by this author (repeatable)
    #[arg(long, allow_hyphen_values = true)]
    pub without_author: Vec<String>,
    /// Let through pull requests whose base branch matches this glob (every --except-* given must hold)
    #[arg(long, allow_hyphen_values = true)]
    pub except_base: Vec<String>,
    /// Let through pull requests that carry this label
    #[arg(long, allow_hyphen_values = true)]
    pub except_label: Vec<String>,
    /// Let through pull requests that carry none of these labels
    #[arg(long, allow_hyphen_values = true)]
    pub except_without_label: Vec<String>,
    /// Let through pull requests by this author
    #[arg(long, allow_hyphen_values = true)]
    pub except_author: Vec<String>,
    /// Let through pull requests by none of these authors
    #[arg(long, allow_hyphen_values = true)]
    pub except_without_author: Vec<String>,
    /// Only in this repository (`owner/name`, repeatable); default: every one the queue serves
    #[arg(long, allow_hyphen_values = true)]
    pub repo: Vec<String>,
    #[command(flatten)]
    pub conf: Conf,
}

pub fn run(h: &Hold) -> i32 {
    crate::supervisor::holds_cmd(h)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::testing::part;

    fn hold(line: &str) -> Hold {
        part::<Hold>(line).unwrap_or_else(|e| panic!("{line}: {e}"))
    }

    #[test]
    fn a_pause_needs_a_reason_and_may_name_where() {
        let Hold::Pause(p) = hold("pause --reason 'CI incident' --repo o/r --base main --config c") else { panic!() };
        assert_eq!((p.reason.as_str(), p.scope.repo.as_deref(), p.scope.base.as_deref(), p.scope.conf.config.as_deref()), ("CI incident", Some("o/r"), Some("main"), Some("c")));
        assert!(part::<Hold>("pause").is_err(), "the reason is not optional");
        assert!(part::<Hold>("pause --reason x --base main").is_err(), "a branch belongs to a repository");
        let Hold::Pause(p) = hold("pause --reason x --repo o/r --force") else { panic!() };
        assert!(p.force && !matches!(hold("pause --reason x"), Hold::Pause(Pause { force: true, .. })));
    }

    #[test]
    fn holds_may_be_reset_for_a_file_that_cannot_be_read() {
        assert!(matches!(hold("holds --reset"), Hold::Holds(Holds { reset: true, reason: None, .. })));
        assert!(matches!(hold("holds --reset --reason cleaning-up"), Hold::Holds(Holds { reset: true, reason: Some(r), .. }) if r == "cleaning-up"));
        assert!(part::<Hold>("holds --reason because").is_err(), "a reason is for a reset");
        assert!(matches!(hold("holds --json"), Hold::Holds(Holds { reset: false, reason: None, state_dir: None, show: Show { json: true, .. } })));
        assert!(part::<Hold>("freeze list --reset").is_err(), "only `holds` drops everything");
    }

    #[test]
    fn a_state_directory_may_be_named_for_the_commands_that_work_without_a_usable_config() {
        let Hold::Pause(p) = hold("pause --reason x --state-dir D:/pool/state") else { panic!() };
        assert_eq!(p.scope.state_dir.as_deref(), Some("D:/pool/state"));
        assert!(matches!(hold("resume --state-dir s"), Hold::Resume(Scope { state_dir: Some(d), .. }) if d == "s"));
        assert!(matches!(hold("holds --reset --state-dir s"), Hold::Holds(Holds { reset: true, state_dir: Some(d), .. }) if d == "s"));
        assert!(part::<Hold>("holds --state-dir s").is_err(), "a listing reads the config; only the reset can do without it");
        assert!(part::<Hold>("freeze create --reason x --state-dir s").is_err(), "freezes read the config");
    }

    #[test]
    fn resume_has_the_name_unpause_too() {
        for line in ["resume", "unpause --repo o/r"] {
            assert!(matches!(hold(line), Hold::Resume(_)), "{line}");
        }
    }

    #[test]
    fn a_freeze_is_created_with_its_times_scope_and_exceptions() {
        let Hold::Freeze(Freeze::Create(a)) = hold("freeze create --reason release --timezone Europe/Paris --start 2026-12-24T18:00 --end 2026-12-25T06:00 --base main --label release --except-label hotfix --repo o/r") else { panic!() };
        assert_eq!((a.reason.as_deref(), a.timezone.as_deref(), a.start.as_deref(), a.end.as_deref()), (Some("release"), Some("Europe/Paris"), Some("2026-12-24T18:00"), Some("2026-12-25T06:00")));
        assert_eq!((a.base, a.label, a.except_label, a.repo), (vec!["main".to_string()], vec!["release".to_string()], vec!["hotfix".to_string()], vec!["o/r".to_string()]));
        let Hold::Freeze(Freeze::Create(a)) = hold("freeze create --reason x --without-label wip --without-label draft --author alice --without-author bot --except-author bob --except-without-label hold --except-base release/*") else { panic!() };
        assert_eq!((a.without_label, a.author, a.without_author, a.except_author, a.except_without_label, a.except_base), (vec!["wip".to_string(), "draft".to_string()], vec!["alice".to_string()], vec!["bot".to_string()], vec!["bob".to_string()], vec!["hold".to_string()], vec!["release/*".to_string()]));
        assert!(part::<Hold>("freeze create --reason x -c base=main").is_err(), "there is no condition language: fields are flags");
        let Hold::Freeze(Freeze::Create(a)) = hold("freeze create --reason now") else { panic!() };
        assert_eq!((a.start, a.end), (None, None));
    }

    #[test]
    fn a_freeze_is_listed_updated_and_deleted_by_its_id() {
        assert!(matches!(hold("freeze list --json"), Hold::Freeze(Freeze::List(Show { json: true, .. }))));
        let Hold::Freeze(Freeze::Update { id, args }) = hold("freeze update f2 --end 2026-12-30") else { panic!() };
        assert_eq!((id.as_str(), args.end.as_deref(), args.reason), ("f2", Some("2026-12-30"), None));
        let Hold::Freeze(Freeze::Delete { id, reason, .. }) = hold("freeze delete f2 --reason 'shipped early'") else { panic!() };
        assert_eq!((id.as_str(), reason.as_deref()), ("f2", Some("shipped early")));
        assert!(part::<Hold>("freeze delete").is_err());
    }
}
