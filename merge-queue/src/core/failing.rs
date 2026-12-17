//! A queue whose steps keep failing, counted over the passes that really tried a step.
//!
//! A pass that was held (the rate limit), panicked or returned early did not try anything: it
//! neither extends a run of failures nor is counted in it, and the time between two tried failures
//! counts only when no pass that tried nothing lies between them (the same cure as for the blind
//! flag, `State::begin_pass`). The run is kept in the saved state, so a restart neither forgets what
//! was counted nor tells the members again.
use super::{InMemory, State};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

/// What a failing queue's error is about, which decides what a person is told to do.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Kind {
    /// The label the queue follows does not exist in the repository.
    LabelMissing,
    /// The repository cannot be reached: 404 (gone, or not visible to this token) or moved.
    Unreachable,
    /// Anything else: the token, the network, GitHub.
    #[default]
    Other,
}

impl Kind {
    pub fn code(self) -> &'static str {
        match self {
            Kind::LabelMissing => "label-missing",
            Kind::Unreachable => "unreachable",
            Kind::Other => "other",
        }
    }

    pub fn of_code(code: &str) -> Option<Kind> {
        [Kind::LabelMissing, Kind::Unreachable, Kind::Other].into_iter().find(|k| k.code() == code)
    }
}

/// Why a queue cannot work, typed: what kind of cause, and the names the remedy needs. It is made
/// where the cause is known (the three constructors below, called by the reader of the labelled pull
/// requests), travels beside the words (`Hub::cause`, `Failing::cause`, `status.json`), and decides the
/// remedy: nothing reads the kind back out of words except `of_legacy_words`, for status files written
/// before the kind was kept.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Cause {
    pub kind: Kind,
    pub repo: String,
    pub label: String,
}

/// A cause with its words for a person.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Failure {
    pub cause: Cause,
    pub words: String,
}

/// The label the queue follows does not exist in `repo`.
pub fn label_missing(label: &str, repo: &str) -> Failure {
    Failure { cause: Cause { kind: Kind::LabelMissing, repo: repo.into(), label: label.into() }, words: format!("the label `{label}` does not exist in {repo}: the queue holds what it has and does nothing on it") }
}

/// GitHub answers 404 for `repo`: it does not exist, or this token cannot see it.
pub fn unreachable(repo: &str) -> Failure {
    Failure { cause: Cause { kind: Kind::Unreachable, repo: repo.into(), label: String::new() }, words: format!("GitHub answers 404 for {repo}: it does not exist, or this token cannot see it") }
}

/// `repo` was moved (301); `new` is its name now, when known.
pub fn moved(repo: &str, new: Option<&str>) -> Failure {
    let words = match new {
        Some(new) => format!("GitHub says {repo} was renamed or moved (301): it is {new} now; the queue does not follow it by itself, the configuration has to name {new}"),
        None => format!("GitHub says {repo} was moved (301) and does not say where to"),
    };
    Failure { cause: Cause { kind: Kind::Unreachable, repo: repo.into(), label: String::new() }, words }
}

/// The cause of an error text from a status file written before `error_kind` was kept: the one place
/// where words are read back, for those files only.
pub fn of_legacy_words(error: &str) -> Cause {
    let between = |from: &str, to: &str| error.split_once(from).and_then(|(_, r)| r.split_once(to)).map(|(a, _)| a.to_string());
    if let (Some(label), Some(repo)) = (between("the label `", "` does not exist in "), error.split_once("` does not exist in ").map(|(_, r)| r.split(':').next().unwrap_or("").to_string())) {
        return Cause { kind: Kind::LabelMissing, repo, label };
    }
    if error.contains("GitHub answers 404 for") || error.contains("(301)") {
        let repo = between("404 for ", ":").or_else(|| between("GitHub says ", " was")).unwrap_or_default();
        return Cause { kind: Kind::Unreachable, repo, label: String::new() };
    }
    Cause::default()
}

/// What to do about a failing queue: the one place that goes from the cause to the words.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Remedy {
    pub kind: Kind,
    /// What a person does, as a sentence (names the command where there is one).
    pub fix: String,
}

pub fn remedy(cause: &Cause) -> Remedy {
    let (repo, label) = (if cause.repo.is_empty() { "<owner/name>" } else { cause.repo.as_str() }, if cause.label.is_empty() { "<label>" } else { cause.label.as_str() });
    let fix = match cause.kind {
        Kind::LabelMissing => format!("create the label (`gh label create {label} --repo {repo}`) or set `[queue] label` in the config to one that exists; the queue goes on by itself when it does"),
        Kind::Unreachable => format!("the token or GitHub App must be able to see {repo}: check its access to that repository (`gh auth status`, the App's repository access), and that it was not renamed (a 301 names the new one, which the config must name)"),
        Kind::Other => "fix the token, the network or GitHub's access to the repository: the error names the cause".to_string(),
    };
    Remedy { kind: cause.kind, fix }
}

/// The longest a commit status description can be (GitHub cuts at 140 characters).
pub const STATUS_MAX: usize = 140;

/// Where the whole words go, besides the commit status: what the settings write on a pull request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Details {
    /// The queue's own comment (`status_comments = "all"`).
    Comment,
    /// Only the check run.
    CheckRun,
    /// Neither: the status is all a pull request gets.
    Nowhere,
}

/// What a member's commit status says when the queue cannot work: one short fixed sentence per kind of
/// error that fits whole (no repository name in it, so it fits for every repository). The whole words
/// with what to do (`members_words`) are in the queue's comment and the check run's summary on the pull
/// request when the settings write them (`surface::Stage::Failing`); with neither, the status says what
/// to do in its short form.
pub fn status_words(kind: Kind, details: Details) -> &'static str {
    match (kind, details) {
        (Kind::LabelMissing, Details::Comment) => "Merge queue: the label it follows does not exist. Details in the queue's comment on this pull request.",
        (Kind::Unreachable, Details::Comment) => "Merge queue: cannot reach this repository with its token. Details in the queue's comment on this pull request.",
        (Kind::Other, Details::Comment) => "Merge queue: cannot work on this repository now (token, network or GitHub). Details in the queue's comment on this pull request.",
        (Kind::LabelMissing, Details::CheckRun) => "Merge queue: the label it follows does not exist. Details in the merge queue check run on this pull request.",
        (Kind::Unreachable, Details::CheckRun) => "Merge queue: cannot reach this repository with its token. Details in the merge queue check run on this pull request.",
        (Kind::Other, Details::CheckRun) => "Merge queue: cannot work on this repository now (token, network or GitHub). Details in the merge queue check run on this pull request.",
        (Kind::LabelMissing, Details::Nowhere) => "Merge queue stopped: its label does not exist. Create it (gh label create) or set [queue] label.",
        (Kind::Unreachable, Details::Nowhere) => "Merge queue stopped: cannot reach this repository. Check the token's or App's access to it.",
        (Kind::Other, Details::Nowhere) => "Merge queue stopped: token, network or GitHub failed. Check the token and the network.",
    }
}

/// What a member of the batch is told in full when the queue cannot work: the error and what a person does.
pub fn members_words(error: &str, cause: &Cause) -> String {
    format!("the queue cannot work on this repository: {error} (whoever runs the queue has to: {})", remedy(cause).fix)
}

/// What of the run a restart needs, as one value: when it began, whether it is due, who was told with
/// what words. The counters (steps below the bound, seconds, the last error) are not in it.
pub fn restart_needs(f: &Option<Failing>) -> Option<(u64, bool, Option<(String, Cause)>, BTreeSet<u64>)> {
    f.as_ref().map(|f| (f.since, f.due(), f.said.clone(), f.told.clone()))
}

/// Tried steps that failed (in a row, not counting passes that tried nothing) before the members
/// of the batch are told.
pub const TELL_AFTER_STEPS: u32 = 20;
/// Seconds of failing, counted across tried passes that followed each other, before they are told.
pub const TELL_AFTER_SECS: u64 = 3600;

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Failing {
    /// When the run began (the first tried step that failed).
    pub since: u64,
    /// When the last tried step that failed ended.
    pub last: u64,
    /// Seconds counted: only the stretches between tried failures that followed each other.
    pub secs: u64,
    /// Tried steps that failed in the run.
    pub steps: u32,
    /// The error of the last of them.
    pub error: String,
    /// What the last of them was about (typed; a file without it reads as `Other`).
    #[serde(default)]
    pub cause: Cause,
    /// The error and its cause at the moment of the first telling, kept so that an error that changes
    /// text is not told again and a later member gets the same words.
    #[serde(default)]
    pub said: Option<(String, Cause)>,
    /// The pull requests already told.
    #[serde(default)]
    pub told: BTreeSet<u64>,
}

impl Failing {
    /// Whether the run is long enough for the members to be told.
    pub fn due(&self) -> bool {
        self.steps >= TELL_AFTER_STEPS && self.secs >= TELL_AFTER_SECS
    }
}

impl State {
    /// The end of a pass that tried a step: `None` if it worked (the run ends), the error if it
    /// failed. A pass that tried nothing must not call this.
    pub fn note_tried(&mut self, error: Option<(String, Cause)>, t: u64) {
        let Some((e, cause)) = error else {
            self.failing = None;
            self.tried = InMemory(false);
            return;
        };
        let chained = self.chained.0;
        let f = self.failing.get_or_insert_with(|| Failing { since: t, last: t, ..Default::default() });
        if chained {
            f.secs += t.saturating_sub(f.last);
        }
        f.last = t;
        f.steps = f.steps.saturating_add(1);
        f.error = e;
        f.cause = cause;
        self.tried = InMemory(true);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_kind_of_error_has_its_own_remedy_from_the_typed_cause_and_the_members_get_the_words_of_it() {
        let label = label_missing("ready-to-merge", "o/a");
        assert_eq!(remedy(&label.cause).kind, Kind::LabelMissing);
        let fix = remedy(&label.cause).fix;
        assert!(fix.contains("gh label create ready-to-merge --repo o/a") && fix.contains("[queue] label"), "{fix}");
        // A label name with a backtick or a colon in it: the cause carries it whole, no words are parsed.
        let odd = label_missing("a`b:c d", "o/a");
        assert!(remedy(&odd.cause).fix.contains("gh label create a`b:c d --repo o/a"), "{}", remedy(&odd.cause).fix);
        let gone = unreachable("o/b");
        assert_eq!(remedy(&gone.cause).kind, Kind::Unreachable);
        let fix = remedy(&gone.cause).fix;
        assert!(fix.contains("o/b") && fix.contains("repository"), "{fix}");
        for m in [moved("o/c", Some("o/d")), moved("o/c", None)] {
            let r = remedy(&m.cause);
            assert!(r.kind == Kind::Unreachable && r.fix.contains("o/c") && r.fix.contains("301"), "{r:?}");
        }
        let other = remedy(&Cause::default());
        assert!(other.kind == Kind::Other && other.fix.contains("token, the network"), "{other:?}");
        for (k, d) in [Kind::LabelMissing, Kind::Unreachable, Kind::Other].into_iter().flat_map(|k| [Details::Comment, Details::CheckRun, Details::Nowhere].map(move |d| (k, d))) {
            let w = status_words(k, d);
            assert!(w.chars().count() <= STATUS_MAX, "{k:?} {d:?}: a status is cut at {STATUS_MAX} characters: {w}");
            assert_eq!(w.contains("comment"), d == Details::Comment, "{w}");
            assert_eq!(w.contains("check run"), d == Details::CheckRun, "{w}");
            assert_eq!(Kind::of_code(k.code()), Some(k));
        }
        let words = members_words(&gone.words, &gone.cause);
        assert!(words.starts_with("the queue cannot work on this repository: GitHub answers 404 for o/b") && words.contains(&remedy(&gone.cause).fix), "{words}");
    }

    #[test]
    fn a_status_file_from_before_the_kind_was_kept_is_read_back_from_its_words_in_this_one_place() {
        for f in [label_missing("ready", "o/a"), unreachable("o/b"), moved("o/c", Some("o/d")), moved("o/c", None)] {
            let back = of_legacy_words(&f.words);
            assert_eq!((back.kind, back.repo), (f.cause.kind, f.cause.repo), "{}", f.words);
        }
        assert_eq!(of_legacy_words("GitHub did not answer").kind, Kind::Other);
    }
}

/// What a member of the batch under test is shown while the queue cannot work: the whole words, once the
/// run of failed steps is long enough to have told them (`Failing::due`). None while it is not, and for a
/// label that does not exist (nobody is told of that).
pub fn shown_words(state: &super::State) -> Option<String> {
    state.failing.as_ref().filter(|f| f.due() && f.cause.kind != Kind::LabelMissing).map(|f| match &f.said {
        Some((e, c)) => members_words(e, c),
        None => members_words(&f.error, &f.cause),
    })
}
