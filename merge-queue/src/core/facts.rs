//! The facts of one pull request the requirements are judged on: a plain struct, filled in one
//! place (`gh/facts.rs`) and built by hand in tests.
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

/// The latest deployment status of a commit in one environment.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Deployed {
    Success,
    /// `failure` or `error`.
    Failure,
    /// Queued, pending or in progress (or inactive: replaced by a newer one still to come).
    Pending,
}

/// Who wrote a commit and who committed it, as git records it (names and emails, not logins).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommitPeople {
    pub author: String,
    pub author_email: String,
    pub committer: String,
    pub committer_email: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CheckState {
    Success,
    Pending,
    /// Skipped: it ran nothing, so it says nothing about the content.
    Skipped,
    /// Neutral: it ended without a verdict either way.
    Neutral,
    /// Cancelled before it ended.
    Cancelled,
    /// Ended because it ran out of time.
    TimedOut,
    /// GitHub marked it stale: it did not finish and was dropped.
    Stale,
    Failure,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Check {
    pub name: String,
    pub state: CheckState,
    /// The GitHub App that reported it (a commit status has none).
    pub app_id: Option<u64>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Facts {
    /// When the checks were last read, when they were not read again because the pull request is
    /// far back in the queue; None: read just now.
    pub checks_at: Option<i64>,
    pub number: u64,
    pub title: String,
    pub body: String,
    pub base: String,
    pub author: String,
    pub labels: Vec<String>,
    /// Seconds since the epoch.
    pub created_at: Option<i64>,
    /// When the forge last recorded any activity on the pull request.
    pub updated_at: Option<i64>,
    pub now: i64,
    pub files: Vec<String>,
    /// GitHub lists at most 3000 files: the list is cut and says nothing about the rest.
    pub files_truncated: bool,
    /// The head is in another repository.
    pub from_fork: bool,
    /// The name of the head branch.
    pub head: String,
    /// The conversation is locked.
    pub locked: bool,
    /// The title of its milestone; empty: none.
    pub milestone: String,
    /// Logins it is assigned to.
    pub assignees: Vec<String>,
    /// Reviewers (logins, and `@org/team` for a team) whose review is still asked for.
    pub review_requested: Vec<String>,
    /// How many files, added lines and deleted lines the change has, as counted by the forge.
    pub changed_files: u64,
    pub additions: u64,
    pub deletions: u64,
    /// The first line of each commit, as listed (at most 250); `commits_total` is how
    /// many it has.
    pub commit_subjects: Vec<String>,
    /// The git author and committer of each commit, in the order of `commit_subjects`.
    pub commit_people: Vec<CommitPeople>,
    pub commits_total: u64,
    /// The latest deployment of the head commit by environment, for the environments asked for;
    /// an environment with no deployment is not in the map.
    pub deployments: BTreeMap<String, Deployed>,
    /// Whether the author may write to the repository; None: not asked or not readable.
    pub author_can_write: Option<bool>,
    /// Reviewers who may write to the repository and whose latest word is an approval of the
    /// current head; `approved_stale` those whose approval was given on an earlier commit.
    pub approved_by: Vec<String>,
    pub approved_stale: Vec<String>,
    pub changes_requested_by: Vec<String>,
    pub checks: Vec<Check>,
    /// `@org/team` (as written in the settings) to its members' logins.
    pub teams: BTreeMap<String, Vec<String>>,
    /// What could not be read from GitHub: `pull`, `files`, `reviews`, `checks`, `author`, and
    /// `team:@org/name` for a team whose members could not be read. Every fact is known or unknown.
    pub unread: BTreeSet<String>,
}

/// ISO 8601 as seconds since the epoch; a time without a zone is UTC.
pub fn parse_time(text: &str) -> Option<i64> {
    let t = text.trim();
    if let Ok(ts) = t.parse::<jiff::Timestamp>() {
        return Some(ts.as_second());
    }
    let dt: jiff::civil::DateTime = t.parse().ok().or_else(|| format!("{t}T00:00:00").parse().ok().filter(|_| t.len() == 10))?;
    jiff::tz::Offset::UTC.to_timestamp(dt).ok().map(|t| t.as_second())
}

/// A moment as a stable text: `2026-12-16 09:00 UTC`. A report that names the moment does not
/// change every minute the way "in 5 minutes" does.
pub fn moment(secs: i64) -> String {
    jiff::Timestamp::from_second(secs).map(|t| t.strftime("%Y-%m-%d %H:%M UTC").to_string()).unwrap_or_else(|_| secs.to_string())
}

/// `3 days 2 hours`, `5 minutes`, `40 seconds`.
pub fn span(secs: i64) -> String {
    let s = secs.max(0);
    let (d, h, m) = (s / 86400, s % 86400 / 3600, s % 3600 / 60);
    let part = |n: i64, u: &str| format!("{n} {u}{}", if n == 1 { "" } else { "s" });
    match (d, h, m) {
        (0, 0, 0) => part(s, "second"),
        (0, 0, _) => part(m, "minute"),
        (0, _, _) => format!("{} {}", part(h, "hour"), part(m, "minute")),
        _ => format!("{} {}", part(d, "day"), part(h, "hour")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn times_and_spans() {
        assert_eq!(parse_time("2024-06-10T00:00:00Z"), parse_time("2024-06-10T00:00:00"));
        assert_eq!(parse_time("2024-06-10"), parse_time("2024-06-10T00:00:00Z"));
        assert!(parse_time("soon").is_none());
        assert_eq!(moment(parse_time("2026-12-16T09:00:30Z").unwrap()), "2026-12-16 09:00 UTC");
        assert_eq!((span(40), span(300), span(3 * 3600 + 120), span(2 * 86400 + 3600)), ("40 seconds".into(), "5 minutes".into(), "3 hours 2 minutes".into(), "2 days 1 hour".into()));
    }
}
