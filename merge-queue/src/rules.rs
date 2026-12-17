//! What a pull request has to meet, as fixed typed settings: `[queue.enter]` to enter the queue,
//! `[queue.land]` to land, and the merge protections' named switches. One pure function over a plain
//! struct of facts says each unmet requirement in words fit for the status comment. No GitHub.
pub use crate::core::facts;
pub mod glob;

use facts::{CheckState, Facts, parse_time, span};
use queue_settings::{InjectionMode, Protections as Switches, ReportingMethod, Requirements, Settings};
use regex::Regex;
use std::collections::BTreeSet;

/// How far a requirement is from holding: waiting ones can come true by themselves (a check
/// still running, a minimum age), unmet ones need a person.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum State {
    Met,
    Waiting,
    Unmet,
}

/// One requirement that does not hold, in words.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Unmet {
    pub text: String,
    pub state: State,
    /// Only time will meet it (a minimum age, `Merge-After`), not a check or a person.
    pub timed: bool,
}

fn unmet(state: State, text: impl Into<String>) -> Unmet {
    Unmet { text: text.into(), state, timed: false }
}

/// A requirement that waits for a moment to come.
fn until(text: impl Into<String>) -> Unmet {
    Unmet { text: text.into(), state: State::Waiting, timed: true }
}

/// One thing in the settings that cannot be used, with the key it is under.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Problem {
    pub key: String,
    pub message: String,
}

impl std::fmt::Display for Problem {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.key, self.message)
    }
}

/// What the facts have to carry for the settings in use: the caller fetches only this.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Needs {
    pub files: bool,
    /// The counts of files and lines (`max_files`, `max_added_lines`, ...); a kept record without them is read again.
    #[serde(default)]
    pub size: bool,
    /// The first line of each commit (`commit_message_regex`, `no_fixup_commits`).
    #[serde(default)]
    pub commits: bool,
    pub reviews: bool,
    pub checks: bool,
    /// Whether the author's permission on the repository matters (auto-queue).
    pub author: bool,
    /// The names of the checks the settings require: a check that has not appeared yet is read for.
    pub check_names: BTreeSet<String>,
    /// The checks `[queue.land]` requires: read on the tested commit; on the pull request's own head
    /// only for a landing without a test.
    pub land_checks: BTreeSet<String>,
    pub teams: BTreeSet<String>,
    /// The environments whose deployments are read (`deployments`).
    #[serde(default)]
    pub deployments: BTreeSet<String>,
}

/// The most environments `deployments` may name.
pub const MAX_DEPLOYMENTS: usize = 8;

/// `[queue.enter]` or `[queue.land]` with its globs compiled.
#[derive(Clone, Debug)]
pub struct Req {
    pub set: Requirements,
    paths: Vec<Regex>,
    exclude: Vec<Regex>,
    commit: Option<Regex>,
    /// `commit_author_regex`, `commit_author_email_regex`, `commit_committer_regex`, `commit_committer_email_regex`.
    people: [Option<Regex>; 4],
}

#[derive(Clone, Debug)]
pub struct Rules {
    pub enter: Req,
    pub land: Req,
    pub switches: Switches,
    title: Option<Regex>,
    together: Vec<(Vec<Regex>, Vec<Regex>)>,
    pub injection: InjectionMode,
    pub deployments: bool,
}

fn globs(list: &[String], key: &str, p: &mut Vec<Problem>) -> Vec<Regex> {
    list.iter()
        .enumerate()
        .filter_map(|(i, g)| glob::compile(g).map_err(|m| p.push(Problem { key: format!("{key}[{i}]"), message: m })).ok())
        .collect()
}

fn req(set: &Requirements, key: &str, p: &mut Vec<Problem>) -> Req {
    for (name, list) in [("authors", &set.authors), ("exclude_authors", &set.exclude_authors)] {
        for (i, a) in list.iter().enumerate() {
            let bad = a.trim().is_empty() || (a.starts_with('@') && (!a[1..].contains('/') || a.matches('/').count() > 1 || a.ends_with('/') || a.starts_with("@/")));
            if bad {
                p.push(Problem { key: format!("{key}.{name}[{i}]"), message: format!("`{a}` is not a login or a team: write `alice` or `@org/team` (a team always names its organization; a personal account has none)") });
            }
        }
    }
    for (name, list) in [("labels", &set.labels), ("blocking_labels", &set.blocking_labels), ("bases", &set.bases)] {
        if let Some(i) = list.iter().position(|x| x.trim().is_empty()) {
            p.push(Problem { key: format!("{key}.{name}[{i}]"), message: "an empty name matches nothing: remove it".into() });
        }
    }
    if set.deployments.len() > MAX_DEPLOYMENTS || set.deployments.iter().any(|d| d.trim().is_empty()) {
        p.push(Problem { key: format!("{key}.deployments"), message: format!("at most {MAX_DEPLOYMENTS} environments, none of them empty (each costs two reads of the forge a pass): remove some") });
    }
    for (i, c) in set.checks.iter().enumerate() {
        if c.name().trim().is_empty() {
            p.push(Problem { key: format!("{key}.checks[{i}]"), message: "an empty check name matches nothing: remove it".into() });
        }
    }
    let commit = set.commit_message_regex.as_ref().and_then(|r| Regex::new(r).map_err(|e| p.push(Problem { key: format!("{key}.commit_message_regex"), message: format!("not a regular expression: {e}; look-around is not supported, write the pattern without it") })).ok());
    let mut person = |name: &str, pattern: &Option<String>| pattern.as_ref().and_then(|r| Regex::new(r).map_err(|e| p.push(Problem { key: format!("{key}.{name}"), message: format!("not a regular expression: {e}; look-around is not supported, write the pattern without it") })).ok());
    let people = [person("commit_author_regex", &set.commit_author_regex), person("commit_author_email_regex", &set.commit_author_email_regex), person("commit_committer_regex", &set.commit_committer_regex), person("commit_committer_email_regex", &set.commit_committer_email_regex)];
    Req { set: set.clone(), commit, people, paths: globs(&set.paths, &format!("{key}.paths"), p), exclude: globs(&set.exclude_paths, &format!("{key}.exclude_paths"), p) }
}

/// The settings as rules, or every problem with its key.
pub fn compile(s: &Settings) -> Result<Rules, Vec<Problem>> {
    let mut p = Vec::new();
    let enter = req(&s.enter, "enter", &mut p);
    let land = req(&s.land, "land", &mut p);
    if s.protections.auto_queue && enter.is_default() {
        p.push(Problem { key: "protections.auto_queue".into(), message: "auto_queue puts a pull request in the queue by itself, so [queue.enter] has to say what it must meet first: write at least one requirement there (for example `labels`, `approvals` or `checks`)".into() });
    }
    if !s.land.checks.is_empty() && s.timeout_secs == 0 && s.no_ci_secs == 0 {
        p.push(Problem { key: "land.checks".into(), message: "a check required at landing can be waited for, and with `timeout_secs` and `no_ci_secs` both 0 the wait has no end | set `timeout_secs` (for example 3600) so a check that never reports ends the wait".into() });
    }
    let title = s.protections.title_regex.as_ref().and_then(|r| Regex::new(r).map_err(|e| p.push(Problem { key: "protections.title_regex".into(), message: format!("not a regular expression: {e}; look-around is not supported, write the pattern without it") })).ok());
    let mut together = Vec::new();
    for (i, t) in s.protections.together.iter().enumerate() {
        let key = format!("protections.together[{i}]");
        if t.when_touched.is_empty() || t.also_touched.is_empty() {
            p.push(Problem { key: key.clone(), message: "needs both `when_touched` and `also_touched`, each at least one glob".into() });
        }
        together.push((globs(&t.when_touched, &format!("{key}.when_touched"), &mut p), globs(&t.also_touched, &format!("{key}.also_touched"), &mut p)));
    }
    if !p.is_empty() {
        return Err(p);
    }
    Ok(Rules { enter, land, switches: s.protections.clone(), title, together, injection: s.branch_protection_injection_mode, deployments: s.protections.reporting_method == ReportingMethod::Deployments })
}

fn who(list: &[String]) -> String {
    list.iter().map(|x| format!("`{x}`")).collect::<Vec<_>>().join(", ")
}

/// Whether the author is on the list, and whether the answer is unknown: a plain login that
/// matches settles it whatever a team that could not be read would say.
fn in_list(f: &Facts, list: &[String]) -> (bool, bool) {
    let (mut hit, mut unknown) = (false, false);
    for a in list {
        match a.strip_prefix('@') {
            Some(_) => match f.teams.get(a) {
                Some(m) => hit |= m.iter().any(|m| m.eq_ignore_ascii_case(&f.author)),
                None => unknown = true,
            },
            None => hit |= a.eq_ignore_ascii_case(&f.author),
        }
    }
    (hit, unknown && !hit)
}

fn check_rank(s: CheckState) -> u8 {
    match s {
        CheckState::Failure => 7,
        CheckState::TimedOut => 6,
        CheckState::Cancelled => 5,
        CheckState::Stale => 4,
        CheckState::Neutral => 3,
        CheckState::Skipped => 2,
        CheckState::Pending => 1,
        CheckState::Success => 0,
    }
}

/// Why a team's members are not known: a read that failed (tried again), or the token is taken
/// not to be allowed to read them.
fn team_unread(which: &str, f: &Facts) -> String {
    if f.unread.contains("team-denied") {
        format!("a team in the {which} authors cannot be read with this token: it needs permission to read organization members (a classic token: `read:org`; a GitHub App: the organization permission Members: read), or name the logins instead")
    } else {
        format!("a team in the {which} authors could not be read from GitHub (tried again later)")
    }
}

/// Why nothing about the pull request is known: not looked at yet (the queue looks at new pull
/// requests a few at a time), GitHub's rate limit, or a read that failed.
fn pull_unread(f: &Facts) -> String {
    if f.unread.contains("budget") {
        "not looked at yet: the queue looks at new pull requests a few at a time, this one is next".into()
    } else if f.unread.contains("limit") {
        "GitHub's rate limit stopped the reads for now: tried again in a minute".into()
    } else {
        "the pull request itself could not be read from GitHub".into()
    }
}

impl Req {
    fn is_default(&self) -> bool {
        self.set == Requirements::default()
    }

    /// `enter`: the checks of the head commit are read only for what is judged on them, which is
    /// `[queue.enter]`; `[queue.land]` judges the tested commit's.
    fn needs(&self, n: &mut Needs, enter: bool) {
        let s = &self.set;
        n.files |= !s.paths.is_empty() || !s.exclude_paths.is_empty();
        n.size |= s.sized();
        n.deployments.extend(s.deployments.iter().cloned());
        n.commits |= s.judges_commits();
        n.reviews |= s.approvals > 0 || s.no_changes_requested;
        if enter {
            n.checks |= !s.checks.is_empty();
            n.check_names.extend(s.checks.iter().map(|c| c.name().to_string()));
        } else {
            n.land_checks.extend(s.checks.iter().map(|c| c.name().to_string()));
        }
        n.teams.extend(s.authors.iter().chain(&s.exclude_authors).filter(|a| a.starts_with('@')).cloned());
    }

    /// Every requirement that does not hold, except the checks (those are judged by `judge_checks`,
    /// on the tested result when landing).
    pub fn judge_facts(&self, f: &Facts) -> Vec<Unmet> {
        let s = &self.set;
        let mut out = Vec::new();
        let unread = |k: &str| f.unread.contains(k);
        let pull = !unread("pull");
        let uses_pull = !s.heads.is_empty() || !s.numbers.is_empty() || !s.milestones.is_empty() || !s.assignees.is_empty() || s.no_forks || s.not_locked || s.no_review_requested || !s.bases.is_empty() || !s.labels.is_empty() || !s.blocking_labels.is_empty() || !s.authors.is_empty() || !s.exclude_authors.is_empty() || s.min_age_secs > 0 || s.sized() || s.judges_commits();
        if !pull && uses_pull {
            out.push(unmet(State::Waiting, pull_unread(f)));
        }
        if pull {
            self.judge_pull(f, &mut out);
        }
        if s.approvals > 0 || s.no_changes_requested {
            if unread("reviews") {
                out.push(unmet(State::Waiting, "the reviews could not be read from GitHub"));
            } else {
                let stale = f.approved_stale.len() as u32;
                let have = f.approved_by.len() as u32 + if s.approvals_survive_pushes { stale } else { 0 };
                if have < s.approvals {
                    let note = if stale > 0 && !s.approvals_survive_pushes { format!("; {stale} given before the latest push do not count") } else { String::new() };
                    out.push(unmet(State::Unmet, format!("{} more approval(s) needed: {have} of {} (only people who can write to the repository count{note})", s.approvals - have, s.approvals)));
                }
                if s.no_changes_requested && !f.changes_requested_by.is_empty() {
                    out.push(unmet(State::Unmet, format!("changes requested by {}", who(&f.changes_requested_by))));
                }
            }
        }
        self.judge_paths(f, &mut out);
        self.judge_commits(f, &mut out);
        self.judge_deployments(f, &mut out);
        out
    }

    fn judge_pull(&self, f: &Facts, out: &mut Vec<Unmet>) {
        let s = &self.set;
        if !s.bases.is_empty() && !s.bases.iter().any(|b| *b == f.base) {
            out.push(unmet(State::Unmet, format!("base branch `{}` is not one the queue takes here ({})", f.base, who(&s.bases))));
        }
        if !s.heads.is_empty() && !s.heads.iter().any(|h| *h == f.head) {
            out.push(unmet(State::Unmet, format!("head branch `{}` is not one the queue takes here ({})", f.head, who(&s.heads))));
        }
        if !s.numbers.is_empty() && !s.numbers.contains(&f.number) {
            out.push(unmet(State::Unmet, format!("pull request #{} is not one the queue takes here ({})", f.number, s.numbers.iter().map(|n| format!("#{n}")).collect::<Vec<_>>().join(", "))));
        }
        if !s.milestones.is_empty() && !s.milestones.iter().any(|m| *m == f.milestone) {
            let now = if f.milestone.is_empty() { "none".to_string() } else { format!("`{}`", f.milestone) };
            out.push(unmet(State::Unmet, format!("milestone is {now}: it has to be one of {}", who(&s.milestones))));
        }
        if !s.assignees.is_empty() && !f.assignees.iter().any(|a| s.assignees.iter().any(|x| x.eq_ignore_ascii_case(a))) {
            out.push(unmet(State::Unmet, format!("it is not assigned to any of {}", who(&s.assignees))));
        }
        if s.no_forks && f.from_fork {
            out.push(unmet(State::Unmet, "it comes from a fork, and forks are kept out"));
        }
        if s.not_locked && f.locked {
            out.push(unmet(State::Unmet, "its conversation is locked: unlock it"));
        }
        if s.no_review_requested && !f.review_requested.is_empty() {
            out.push(unmet(State::Unmet, format!("a review is still asked of {}", who(&f.review_requested))));
        }
        for l in s.labels.iter().filter(|l| !f.labels.iter().any(|x| queue_settings::same_label(x, l))) {
            out.push(unmet(State::Unmet, format!("label `{l}` is missing: add it")));
        }
        for l in s.blocking_labels.iter().filter(|l| f.labels.iter().any(|x| queue_settings::same_label(x, l))) {
            out.push(unmet(State::Unmet, format!("label `{l}` keeps it out: remove it")));
        }
        if !s.authors.is_empty() {
            match in_list(f, &s.authors) {
                (true, _) => {}
                (false, true) => out.push(unmet(State::Waiting, team_unread("allowed", f))),
                (false, false) => out.push(unmet(State::Unmet, format!("author `{}` is not one of the authors allowed ({})", f.author, who(&s.authors)))),
            }
        }
        if !s.exclude_authors.is_empty() {
            match in_list(f, &s.exclude_authors) {
                (true, _) => out.push(unmet(State::Unmet, format!("author `{}` is kept out ({})", f.author, who(&s.exclude_authors)))),
                (false, true) => out.push(unmet(State::Waiting, team_unread("excluded", f))),
                (false, false) => {}
            }
        }
        for (what, have, most) in [("files", f.changed_files, s.max_files), ("added lines", f.additions, s.max_added_lines), ("deleted lines", f.deletions, s.max_deleted_lines), ("changed lines (added and deleted)", f.additions + f.deletions, s.max_changed_lines)] {
            if most > 0 && have > u64::from(most) {
                out.push(unmet(State::Unmet, format!("it changes {have} {what}, more than the {most} allowed: split it")));
            }
        }
        for (what, have, least) in [("files", f.changed_files, s.min_files), ("added lines", f.additions, s.min_added_lines), ("deleted lines", f.deletions, s.min_deleted_lines), ("changed lines (added and deleted)", f.additions + f.deletions, s.min_changed_lines)] {
            if least > 0 && have < u64::from(least) {
                out.push(unmet(State::Unmet, format!("it changes {have} {what}, fewer than the {least} required")));
            }
        }
        if s.min_age_secs > 0 {
            match f.created_at {
                Some(c) if f.now - c >= s.min_age_secs as i64 => {}
                Some(c) => out.push(until(format!("may enter after {} (it has to be open for {})", facts::moment(c + s.min_age_secs as i64), span(s.min_age_secs as i64)))),
                None => out.push(unmet(State::Waiting, "when the pull request was opened could not be read")),
            }
        }
        if s.min_idle_secs > 0 {
            match f.updated_at {
                Some(u) if f.now - u >= s.min_idle_secs as i64 => {}
                Some(u) => out.push(until(format!("may enter after {} (it has to go {} without an update)", facts::moment(u + s.min_idle_secs as i64), span(s.min_idle_secs as i64)))),
                None => out.push(unmet(State::Waiting, "when the pull request was last updated could not be read")),
            }
        }
    }

    fn judge_deployments(&self, f: &Facts, out: &mut Vec<Unmet>) {
        use crate::core::facts::Deployed;
        if self.set.deployments.is_empty() {
            return;
        }
        if f.unread.contains("deployments") {
            out.push(unmet(State::Waiting, "the deployments could not be read"));
            return;
        }
        for env in &self.set.deployments {
            match f.deployments.get(env) {
                Some(Deployed::Success) => {}
                Some(Deployed::Pending) => out.push(unmet(State::Waiting, format!("the deployment to `{env}` is not finished"))),
                Some(Deployed::Failure) => out.push(unmet(State::Unmet, format!("the deployment to `{env}` failed: deploy it again"))),
                None => out.push(unmet(State::Waiting, format!("the head commit has not been deployed to `{env}` yet"))),
            }
        }
    }

    fn judge_commits(&self, f: &Facts, out: &mut Vec<Unmet>) {
        let s = &self.set;
        if !s.judges_commits() {
            return;
        }
        if f.unread.contains("commits") {
            out.push(unmet(State::Waiting, "the commits could not be read"));
            return;
        }
        if s.no_fixup_commits {
            if let Some(c) = f.commit_subjects.iter().find(|c| ["fixup!", "squash!", "amend!"].iter().any(|p| c.starts_with(p))) {
                out.push(unmet(State::Unmet, format!("commit `{c}` is a fixup: squash it into the commit it fixes")));
            }
        }
        if let (Some(re), Some(raw)) = (&self.commit, &s.commit_message_regex) {
            if let Some(c) = f.commit_subjects.iter().find(|c| !re.is_match(c)) {
                out.push(unmet(State::Unmet, format!("commit `{c}` does not match `{raw}`: reword it")));
            }
        }
        let named = [("author", "commit_author_regex", &s.commit_author_regex), ("author email", "commit_author_email_regex", &s.commit_author_email_regex), ("committer", "commit_committer_regex", &s.commit_committer_regex), ("committer email", "commit_committer_email_regex", &s.commit_committer_email_regex)];
        for (i, (what, key, raw)) in named.iter().enumerate() {
            let (Some(re), Some(raw)) = (&self.people[i], raw) else { continue };
            let of = |c: &crate::core::facts::CommitPeople| [&c.author, &c.author_email, &c.committer, &c.committer_email][i].clone();
            if let Some((n, c)) = f.commit_people.iter().enumerate().find(|(_, c)| !re.is_match(&of(c))) {
                let subject = f.commit_subjects.get(n).map(String::as_str).unwrap_or("");
                out.push(unmet(State::Unmet, format!("the {what} of commit `{subject}` is `{}`, which does not match `{raw}` ({key}): commit again as someone who matches", of(c))));
            }
        }
        if f.commits_total as usize > f.commit_subjects.len() {
            out.push(unmet(State::Unmet, format!("it has {} commits and only {} are listed, so the rest cannot be checked: squash it", f.commits_total, f.commit_subjects.len())));
        }
    }

    fn judge_paths(&self, f: &Facts, out: &mut Vec<Unmet>) {
        let s = &self.set;
        if self.paths.is_empty() && self.exclude.is_empty() {
            return;
        }
        if f.unread.contains("files") {
            out.push(unmet(State::Waiting, "the changed files could not be read from GitHub"));
            return;
        }
        if let Some(p) = f.files.iter().find(|p| self.exclude.iter().any(|g| g.is_match(p))) {
            out.push(unmet(State::Unmet, format!("`{p}` is changed, and paths ({}) must not be", who(&s.exclude_paths))));
        } else if f.files_truncated && !self.exclude.is_empty() {
            out.push(unmet(State::Unmet, format!("this pull request changes more files than GitHub lists ({}), so it cannot be shown that none is under the excluded paths ({})", f.files.len(), who(&s.exclude_paths))));
        }
        if !self.paths.is_empty() && !f.files.iter().any(|p| self.paths.iter().any(|g| g.is_match(p))) {
            if f.files_truncated {
                out.push(unmet(State::Waiting, format!("this pull request changes more files than GitHub lists ({}), so the paths asked for ({}) cannot be checked", f.files.len(), who(&s.paths))));
            } else {
                out.push(unmet(State::Unmet, format!("no changed file is under the paths asked for ({})", who(&s.paths))));
            }
        }
    }

    /// The required checks. `tested`: the checks of the commit a batch was tested on, read
    /// instead of the pull request's own when landing.
    pub fn judge_checks(&self, f: &Facts, tested: Option<&[facts::Check]>) -> Vec<Unmet> {
        let mut out = Vec::new();
        if self.set.checks.is_empty() {
            return out;
        }
        if f.unread.contains("checks") && tested.is_none() {
            let mut why = String::from("the checks could not be read from GitHub");
            if let Some(detail) = f.unread.iter().find_map(|k| k.strip_prefix("checks: ")) {
                why.push_str(": ");
                why.push_str(detail);
            }
            out.push(unmet(State::Waiting, why));
            return out;
        }
        let have = tested.unwrap_or(&f.checks);
        let fork = f.from_fork && tested.is_none();
        for spec in &self.set.checks {
            let c = spec.name();
            let mine: Vec<&facts::Check> = have.iter().filter(|x| x.name == c && spec.app_id().is_none_or(|a| x.app_id == Some(a))).collect();
            if fork && spec.app_id().is_none() {
                out.push(unmet(State::Unmet, format!("check `{c}` could have been reported by the fork's own workflow: name the app that must report it (`{{ name = \"{c}\", app_id = ... }}`)")));
                continue;
            }
            match mine.iter().map(|x| x.state).max_by_key(|s| check_rank(*s)) {
                Some(CheckState::Success) => {}
                Some(CheckState::Pending) => out.push(unmet(State::Waiting, format!("check `{c}` is still running"))),
                Some(CheckState::Skipped) => out.push(unmet(State::Unmet, format!("check `{c}` was skipped, which does not count as passing"))),
                Some(CheckState::Neutral) => out.push(unmet(State::Unmet, format!("check `{c}` ended neutral, which does not count as passing"))),
                Some(CheckState::Cancelled) => out.push(unmet(State::Unmet, format!("check `{c}` was cancelled"))),
                Some(CheckState::TimedOut) => out.push(unmet(State::Unmet, format!("check `{c}` timed out"))),
                Some(CheckState::Stale) => out.push(unmet(State::Unmet, format!("check `{c}` is stale: it was dropped before it finished"))),
                Some(CheckState::Failure) => out.push(unmet(State::Unmet, format!("check `{c}` did not succeed"))),
                None => out.push(unmet(State::Waiting, format!("check `{c}` has not reported yet"))),
            }
        }
        if let (Some(t), None) = (f.checks_at, tested) {
            for u in &mut out {
                u.text = format!("{} (checks last read at {})", u.text, facts::moment(t));
            }
        }
        out
    }
}

/// Why a pull request may not enter (or land); nothing when it may.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Verdict {
    pub why: String,
    pub waiting: bool,
    /// Everything it waits for is a moment that has not come.
    pub timed: bool,
}

impl Verdict {
    pub fn holds(&self) -> bool {
        self.why.is_empty()
    }
}

fn verdict(u: Vec<Unmet>) -> Verdict {
    let waiting = !u.is_empty() && u.iter().all(|x| x.state == State::Waiting);
    Verdict { waiting, timed: waiting && u.iter().all(|x| x.timed), why: u.into_iter().map(|x| x.text).collect::<Vec<_>>().join("; ") }
}

/// One merge protection that is switched on, and where it stands.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Item {
    pub name: &'static str,
    pub state: State,
    pub why: String,
    pub timed: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AutoQueue {
    Off,
    Now,
    /// Something a person has to do first (a label, an approval): looked at again when the pull
    /// request changes.
    NotYet(String),
    /// Only something that comes by itself is missing (a check running, a time): looked at again
    /// every pass until it holds.
    Soon(String),
}

/// The verdict of the merge protections for one pull request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Protections {
    pub items: Vec<Item>,
}

impl Protections {
    /// Everything it waits for is a moment that has not come (a `Merge-After`).
    pub fn timed(&self) -> bool {
        self.state() == State::Waiting && self.items.iter().filter(|i| i.state == State::Waiting).all(|i| i.timed)
    }

    /// The worst of the protections; met when none is on.
    pub fn state(&self) -> State {
        self.items.iter().map(|a| a.state).max().unwrap_or(State::Met)
    }

    pub fn why(&self) -> String {
        self.items.iter().filter(|a| a.state != State::Met).map(|a| format!("{}: {}", a.name, a.why)).collect::<Vec<_>>().join("; ")
    }

    /// `success`, `failure`, or None while it waits; neutral when no protection is on.
    pub fn conclusion(&self) -> Option<&'static str> {
        if self.items.is_empty() {
            return Some("neutral");
        }
        match self.state() {
            State::Met => Some("success"),
            State::Unmet => Some("failure"),
            State::Waiting => None,
        }
    }

    pub fn title(&self) -> String {
        if self.items.is_empty() {
            return "No merge protections switched on".into();
        }
        let ok = self.items.iter().filter(|a| a.state == State::Met).count();
        format!("{} protection{} on, {ok} met", self.items.len(), if self.items.len() == 1 { "" } else { "s" })
    }

    /// The report: failing protections first, then those that wait, then those that hold; an
    /// `Auto-queue` row at the end when asked for.
    pub fn markdown(&self, auto: Option<&str>) -> String {
        let mut order: Vec<&Item> = self.items.iter().collect();
        order.sort_by_key(|a| std::cmp::Reverse(a.state));
        let mut out = format!("### {}\n\n", self.title());
        for a in order {
            let (mark, tail) = match a.state {
                State::Met => ("🟢", String::new()),
                State::Waiting => ("🟡", format!(": {}", a.why)),
                State::Unmet => ("🔴", format!(": {}", a.why)),
            };
            out.push_str(&format!("- {mark} {}{tail}\n", a.name));
        }
        if let Some(row) = auto {
            out.push_str(&format!("\n**{row}**\n"));
        }
        out
    }
}

/// The row that tells what auto-queue will do: only a report, it never changes the verdict.
pub fn auto_row(a: &AutoQueue) -> Option<String> {
    match a {
        AutoQueue::Off => None,
        AutoQueue::Now => Some("Auto-queue: this pull request is queued now".into()),
        AutoQueue::NotYet(w) | AutoQueue::Soon(w) => Some(format!("Auto-queue: will queue it once everything above holds ({w})")),
    }
}

fn item(name: &'static str, u: Vec<Unmet>) -> Item {
    let state = u.iter().map(|x| x.state).max().unwrap_or(State::Met);
    let timed = state == State::Waiting && u.iter().filter(|x| x.state == State::Waiting).all(|x| x.timed);
    Item { name, state, timed, why: u.into_iter().map(|x| x.text).collect::<Vec<_>>().join("; ") }
}

impl Rules {
    /// Whether anything is asked beyond the label.
    pub fn active(&self) -> bool {
        !self.enter.is_default() || !self.land.is_default() || self.reports()
    }

    /// Whether the merge protections have anything to report (a switch on, or auto-queue).
    pub fn reports(&self) -> bool {
        let s = &self.switches;
        s.merge_after || s.title_min_length > 0 || self.title.is_some() || s.body_min_length > 0 || !s.together.is_empty() || s.auto_queue
    }

    pub fn needs(&self) -> Needs {
        let mut n = Needs::default();
        self.enter.needs(&mut n, true);
        self.land.needs(&mut n, false);
        n.files |= !self.switches.together.is_empty();
        n.author |= self.switches.auto_queue;
        n
    }

    /// May the pull request enter a batch (besides carrying the label)? Everything of
    /// `[queue.land]` that does not depend on the test result is asked here too, so a pull
    /// request that could not land anyway waits outside, tested by nobody and holding nobody.
    pub fn entry(&self, f: &Facts) -> Verdict {
        if f.unread.contains("budget") || f.unread.contains("limit") {
            return Verdict { why: pull_unread(f), waiting: true, timed: false };
        }
        let mut u = self.enter.judge_facts(f);
        u.extend(self.enter.judge_checks(f, None));
        u.extend(self.land.judge_facts(f));
        verdict(u)
    }

    /// May the tested batch land? `tested`: the checks of the commit it was tested on (None: the
    /// pull request's own, for a landing without a test).
    pub fn landing(&self, f: &Facts, tested: Option<&[facts::Check]>) -> Verdict {
        if f.unread.contains("budget") || f.unread.contains("limit") {
            return Verdict { why: pull_unread(f), waiting: true, timed: false };
        }
        let mut u = self.land.judge_facts(f);
        u.extend(self.land.judge_checks(f, tested));
        verdict(u)
    }

    /// Whether the head can meet the landing checks without a queue test.
    pub fn land_checks(&self, head: &Facts) -> Verdict {
        verdict(self.land.judge_checks(head, None))
    }

    /// The switched-on protections. `depends`: why a `Depends-On` line keeps it back, if one does.
    pub fn protections(&self, f: &Facts, depends: Option<&str>, queue_on: bool) -> Protections {
        let s = &self.switches;
        let mut items = Vec::new();
        let pull = !f.unread.contains("pull");
        let blind = |name: &'static str| item(name, vec![unmet(State::Waiting, pull_unread(f))]);
        if s.merge_after {
            let line = f.body.lines().find_map(|l| l.trim().strip_prefix("Merge-After:").map(|v| v.trim().to_string()));
            let u = match line.as_deref().map(|v| (v, parse_time(v))) {
                _ if !pull => vec![unmet(State::Waiting, pull_unread(f))],
                None => Vec::new(),
                Some((v, None)) => vec![unmet(State::Unmet, format!("`Merge-After: {v}` is not a date and time: write it like `Merge-After: 2026-12-24T09:00:00Z`; until then the pull request is held{}", if v.contains('#') || v.contains('/') { " (to wait for another pull request use `Depends-On`)" } else { "" }))],
                Some((v, Some(t))) if t > f.now => vec![until(format!("`Merge-After: {v}`: may land after {}", facts::moment(t)))],
                Some(_) => Vec::new(),
            };
            items.push(item("Merge-After", u));
        }
        if s.title_min_length > 0 {
            let n = f.title.chars().count() as u32;
            items.push(if !pull { blind("Title length") } else { item("Title length", if n >= s.title_min_length { vec![] } else { vec![unmet(State::Unmet, format!("the title has {n} characters, at least {} are asked", s.title_min_length))] }) });
        }
        if let Some(r) = &self.title {
            items.push(if !pull { blind("Title format") } else { item("Title format", if r.is_match(&f.title) { vec![] } else { vec![unmet(State::Unmet, format!("the title `{}` does not match `{}`", f.title, r.as_str()))] }) });
        }
        if s.body_min_length > 0 {
            let n = f.body.chars().count() as u32;
            items.push(if !pull { blind("Description length") } else { item("Description length", if n >= s.body_min_length { vec![] } else { vec![unmet(State::Unmet, format!("the description has {n} characters, at least {} are asked", s.body_min_length))] }) });
        }
        for (t, (when, also)) in s.together.iter().zip(&self.together) {
            let touched = f.files.iter().any(|p| when.iter().any(|g| g.is_match(p)));
            let u = if f.unread.contains("files") {
                vec![unmet(State::Waiting, "the changed files could not be read from GitHub")]
            } else if touched && !f.files.iter().any(|p| also.iter().any(|g| g.is_match(p))) {
                vec![unmet(State::Unmet, format!("a file under {} is changed, so one under {} must be too", who(&t.when_touched), who(&t.also_touched)))]
            } else if f.files_truncated && !touched {
                vec![unmet(State::Waiting, "this pull request changes more files than GitHub lists, so it cannot be shown which paths it touches")]
            } else {
                vec![]
            };
            items.push(item("Changes together", u));
        }
        if let Some(d) = depends {
            items.push(item("Depends-On", vec![unmet(if queue_on { State::Waiting } else { State::Unmet }, d)]));
        }
        Protections { items }
    }

    /// Does auto-queue take this pull request now? Never a pull request from a fork, nor one
    /// whose author cannot write to the repository: the label is what lets code run.
    pub fn auto_queue(&self, f: &Facts, depends: Option<&str>, queue_on: bool) -> AutoQueue {
        if !self.switches.auto_queue {
            return AutoQueue::Off;
        }
        let (mut hard, mut soft) = (Vec::new(), Vec::new());
        if f.from_fork {
            hard.push("a pull request from a fork is never queued by itself".to_string());
        }
        match f.author_can_write {
            Some(true) => {}
            Some(false) => hard.push(format!("author `{}` cannot write to the repository, so the queue does not queue it by itself", f.author)),
            None => soft.push("whether the author can write to the repository could not be read".to_string()),
        }
        for u in self.enter.judge_facts(f).into_iter().chain(self.enter.judge_checks(f, None)) {
            if u.state == State::Waiting { soft.push(u.text) } else { hard.push(u.text) }
        }
        let p = self.protections(f, depends, queue_on);
        match p.state() {
            State::Met => {}
            State::Waiting => soft.push(p.why()),
            State::Unmet => hard.push(p.why()),
        }
        if !hard.is_empty() {
            hard.extend(soft);
            AutoQueue::NotYet(hard.join("; "))
        } else if !soft.is_empty() {
            AutoQueue::Soon(soft.join("; "))
        } else {
            AutoQueue::Now
        }
    }
}

#[cfg(test)]
mod tests;
