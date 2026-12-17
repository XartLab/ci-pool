//! What the queue's conflict settling did over a period, for `queue --stats`: the files that
//! conflicted grouped by what the rules do with them (with the rule that would settle the ones
//! left), and the pull requests that met a conflict counted by where the resolution landed.
//! Pure: recorded attempts in, figures out.
use super::report::{Attempt, Outcome};
use super::rules::{auto_strategy, strategy_name, suggestion};
use super::{code, Lands, LeftCode};
use queue_settings::Strategy;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

/// How an attempt ended, as the event log keeps it.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "kebab-case")]
pub enum Settled {
    /// Every conflicting file was settled by a rule.
    Resolved,
    /// Some files were left to their author.
    Left,
    /// Merging or pushing failed.
    Failed,
    /// GitHub saw a conflict and the merge by the rules found none.
    NothingToSettle,
    /// The pull request or its base moved before the result could be used.
    MovedOn,
}

/// One file that both sides changed, and what became of it.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct Seen {
    pub path: String,
    /// The strategy that merged it (or was to), empty when no rule covers it.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub strategy: String,
    /// Why it was left; none when merged.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub left: Option<LeftCode>,
}

/// What of an attempt the event log keeps. Attempts that only say "no longer" or "in progress" are not events.
pub fn record(a: &Attempt) -> Option<(Settled, Vec<Seen>)> {
    let settled = match &a.outcome {
        Outcome::Resolved { .. } => Settled::Resolved,
        Outcome::Left => Settled::Left,
        Outcome::Failed { .. } => Settled::Failed,
        Outcome::NothingToSettle => Settled::NothingToSettle,
        Outcome::MovedOn => Settled::MovedOn,
        Outcome::Resolving | Outcome::NoLongerConflicts | Outcome::Held { .. } | Outcome::Limited { .. } | Outcome::Waits { .. } | Outcome::NoCi { .. } | Outcome::TooSlow { .. } => return None,
    };
    let files = a.files.iter().map(|f| Seen { path: f.path.clone(), strategy: f.strategy.clone(), left: f.left.as_ref().map(|l| l.code) }).collect();
    Some((settled, files))
}

/// One attempt as read back from the log.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Logged<'a> {
    pub t: u64,
    pub pr: u64,
    pub lands: Lands,
    pub settled: Settled,
    pub files: &'a [Seen],
}

#[derive(Serialize, Debug, Clone, Default, PartialEq)]
pub struct Landing {
    /// Attempts (a pull request can be tried again after a new commit).
    pub attempts: u64,
    pub resolved: u64,
    pub left: u64,
    pub failed: u64,
    /// Nothing to settle, or moved on.
    pub other: u64,
    pub files_merged: u64,
    pub files_left: u64,
}

#[derive(Serialize, Debug, Clone, PartialEq)]
pub struct FileLine {
    pub path: String,
    pub times: u64,
    /// The strategy that merged it, or why it was left (as of the last time).
    pub handling: String,
    /// The rule that would settle it, for a file that was left.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub suggestion: Option<String>,
}

#[derive(Serialize, Debug, Clone, PartialEq)]
pub struct Recent {
    pub t: u64,
    pub pr: u64,
    pub lands: Lands,
    pub settled: Settled,
    pub files_merged: u64,
    pub files_left: u64,
}

#[derive(Serialize, Debug, Clone, Default, PartialEq)]
pub struct Figures {
    /// Pull requests that met a conflict, each once.
    pub prs: u64,
    /// Builds of a batch in which a rule merged at least one file (the attempts of one pass of the queue share their time).
    pub batches_with_rules: u64,
    /// By where the resolution lands: `batch` (in the batch the queue builds) or `push` (a merge
    /// commit pushed into the pull request).
    pub by_landing: BTreeMap<String, Landing>,
    /// The Conflicts view: files grouped by what the rules do with them.
    pub groups: BTreeMap<String, Vec<FileLine>>,
    /// The Activity view: the latest attempts, newest first.
    pub recent: Vec<Recent>,
}

const RECENT: usize = 10;

fn landing_name(l: Lands) -> &'static str {
    match l {
        Lands::Batch => "batch",
        Lands::Push => "push",
    }
}

fn left_group(c: LeftCode) -> &'static str {
    match c {
        LeftCode::NoRule => "left: no rule covers it",
        LeftCode::Manual => "left: its rule says manual",
        LeftCode::Declined => "left: both sides changed the same thing",
        LeftCode::Together => "left: kept with the other file of its package manager",
        LeftCode::TooSlow => "left: settling it took longer than the queue allows",
        LeftCode::Deleted | LeftCode::Link | LeftCode::Submodule | LeftCode::Binary | LeftCode::TooLarge | LeftCode::Mode | LeftCode::Layout | LeftCode::TooMany => "left: not a file a strategy merges",
    }
}

/// The suggestion for a file left, a rule that would settle it.
fn suggest(path: &str, code: LeftCode) -> Option<String> {
    match code {
        LeftCode::NoRule => Some(suggestion(path)),
        LeftCode::Manual => Some("its rule says `manual`; change the rule if the file can be merged by a strategy".into()),
        LeftCode::Declined | LeftCode::Together => match auto_strategy(path) {
            Strategy::Text => Some("only a person can settle it: both sides changed the same thing".into()),
            s => Some(format!("`auto = true` merges it with `{}`; both sides still changed the same thing", strategy_name(s))),
        },
        _ => None,
    }
}

/// Figures from the attempts logged in the window, oldest first.
pub fn compute(attempts: &[Logged]) -> Figures {
    let mut f = Figures::default();
    let mut prs: BTreeSet<u64> = BTreeSet::new();
    let mut batch_ticks: BTreeSet<u64> = BTreeSet::new();
    let mut by_path: BTreeMap<String, (String, FileLine)> = BTreeMap::new();
    for a in attempts {
        prs.insert(a.pr);
        let (merged, left) = (a.files.iter().filter(|x| x.left.is_none()).count() as u64, a.files.iter().filter(|x| x.left.is_some()).count() as u64);
        let l = f.by_landing.entry(landing_name(a.lands).to_string()).or_default();
        l.attempts += 1;
        l.files_merged += merged;
        l.files_left += left;
        match a.settled {
            Settled::Resolved => l.resolved += 1,
            Settled::Left => l.left += 1,
            Settled::Failed => l.failed += 1,
            Settled::NothingToSettle | Settled::MovedOn => l.other += 1,
        }
        if a.lands == Lands::Batch && merged > 0 {
            batch_ticks.insert(a.t);
        }
        for s in a.files {
            let (group, handling, suggestion) = match s.left {
                None => ("settled by a rule".to_string(), format!("merged by `{}`", s.strategy), None),
                Some(c) => (left_group(c).to_string(), left_group(c).trim_start_matches("left: ").to_string(), suggest(&s.path, c)),
            };
            // A path is in the group of its last outcome only.
            let e = by_path.entry(s.path.clone()).or_insert_with(|| (group.clone(), FileLine { path: s.path.clone(), times: 0, handling: handling.clone(), suggestion: None }));
            e.1.times += 1;
            (e.0, e.1.handling, e.1.suggestion) = (group, handling, suggestion);
        }
    }
    f.prs = prs.len() as u64;
    f.batches_with_rules = batch_ticks.len() as u64;
    for (group, line) in by_path.into_values() {
        f.groups.entry(group).or_default().push(line);
    }
    for v in f.groups.values_mut() {
        v.sort_by(|a, b| b.times.cmp(&a.times).then_with(|| a.path.cmp(&b.path)));
    }
    f.recent = attempts
        .iter()
        .rev()
        .take(RECENT)
        .map(|a| Recent { t: a.t, pr: a.pr, lands: a.lands, settled: a.settled, files_merged: a.files.iter().filter(|x| x.left.is_none()).count() as u64, files_left: a.files.iter().filter(|x| x.left.is_some()).count() as u64 })
        .collect();
    f
}

/// The lines `queue --stats` prints for them; none when no conflict was met.
pub fn render(f: &Figures) -> Vec<String> {
    if f.prs == 0 {
        return Vec::new();
    }
    let mut o = vec![format!("  conflicts met by {} pull request(s); batches where a rule merged files: {}", f.prs, f.batches_with_rules)];
    for (name, l) in &f.by_landing {
        o.push(format!("    landing in the {name}: {} attempts: {} resolved, {} left to the author, {} failed, {} other; files merged {}, left {}", l.attempts, l.resolved, l.left, l.failed, l.other, l.files_merged, l.files_left));
    }
    for (group, files) in &f.groups {
        o.push(format!("    {group}:"));
        for x in files.iter().take(5) {
            let tip = x.suggestion.as_deref().map(|s| format!(" -> {s}")).unwrap_or_default();
            o.push(format!("      {} x{} ({}){tip}", code(&x.path), x.times, x.handling));
        }
        if files.len() > 5 {
            o.push(format!("      ... and {} more", files.len() - 5));
        }
    }
    o
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::conflict::report::{Attempt, Outcome};
    use crate::conflict::tree::FileResult;
    use crate::conflict::Left;

    fn seen(path: &str, strategy: &str, left: Option<LeftCode>) -> Seen {
        Seen { path: path.into(), strategy: strategy.into(), left }
    }

    fn at<'a>(t: u64, pr: u64, lands: Lands, settled: Settled, files: &'a [Seen]) -> Logged<'a> {
        Logged { t, pr, lands, settled, files }
    }

    #[test]
    fn what_an_attempt_leaves_in_the_log_is_its_outcome_and_a_line_per_file_and_no_more() {
        let files = vec![
            FileResult { path: "Cargo.lock".into(), strategy: "lockfile".into(), by: "auto".into(), left: None },
            FileResult { path: "a.rs".into(), strategy: String::new(), by: "no rule".into(), left: Some(Left { code: LeftCode::NoRule, why: "long text".into() }) },
        ];
        let a = Attempt { pr: 1, head: "h".into(), onto: "o".into(), base: "main".into(), lands: Lands::Push, outcome: Outcome::Left, files };
        let (s, seen) = record(&a).unwrap();
        assert_eq!(s, Settled::Left);
        assert_eq!(seen, vec![self::seen("Cargo.lock", "lockfile", None), self::seen("a.rs", "", Some(LeftCode::NoRule))]);
        let json = serde_json::to_string(&seen).unwrap();
        assert_eq!(json, r#"[{"path":"Cargo.lock","strategy":"lockfile"},{"path":"a.rs","left":"no-rule"}]"#);
        assert_eq!(serde_json::from_str::<Vec<Seen>>(&json).unwrap(), seen);
        let mut quiet = a.clone();
        quiet.outcome = Outcome::Resolving;
        assert!(record(&quiet).is_none());
        quiet.outcome = Outcome::NoLongerConflicts;
        assert!(record(&quiet).is_none());
    }

    #[test]
    fn groups_are_sorted_by_times_descending_then_by_path_ascending() {
        let a = seen("b.txt", "", Some(LeftCode::NoRule));
        let b = seen("a.txt", "", Some(LeftCode::NoRule));
        let files1 = [a.clone()];
        let files2 = [a.clone(), b.clone()];
        let log = [at(1, 1, Lands::Push, Settled::Left, &files1), at(2, 2, Lands::Push, Settled::Left, &files2)];
        let f = compute(&log);
        let group = &f.groups["left: no rule covers it"];
        assert_eq!(group.len(), 2);
        assert_eq!((group[0].path.as_str(), group[0].times), ("b.txt", 2));
        assert_eq!((group[1].path.as_str(), group[1].times), ("a.txt", 1));
    }

    #[test]
    fn no_attempts_give_no_figures_and_no_lines() {
        let f = compute(&[]);
        assert_eq!((f.prs, f.batches_with_rules), (0, 0));
        assert!(f.by_landing.is_empty() && f.groups.is_empty() && f.recent.is_empty());
        assert!(render(&f).is_empty());
    }

    #[test]
    fn counts_go_by_where_the_resolution_lands_and_a_pull_request_tried_twice_is_one_pull_request() {
        let lock = [seen("Cargo.lock", "lockfile", None), seen("CHANGELOG.md", "union", None)];
        let src = [seen("a.rs", "", Some(LeftCode::NoRule))];
        let log = [
            at(100, 1, Lands::Batch, Settled::Resolved, &lock),
            at(100, 2, Lands::Batch, Settled::Resolved, &lock[..1]),
            at(200, 3, Lands::Batch, Settled::Left, &src),
            at(300, 3, Lands::Push, Settled::Left, &src),
            at(400, 3, Lands::Push, Settled::Resolved, &lock),
            at(500, 4, Lands::Push, Settled::Failed, &[]),
            at(600, 5, Lands::Push, Settled::NothingToSettle, &[]),
        ];
        let f = compute(&log);
        assert_eq!((f.prs, f.batches_with_rules), (5, 1));
        let batch = &f.by_landing["batch"];
        assert_eq!((batch.attempts, batch.resolved, batch.left, batch.files_merged, batch.files_left), (3, 2, 1, 3, 1));
        let push = &f.by_landing["push"];
        assert_eq!((push.attempts, push.resolved, push.left, push.failed, push.other, push.files_merged), (4, 1, 1, 1, 1, 2));
        assert_eq!(f.recent.len(), 7);
        assert_eq!((f.recent[0].pr, f.recent[0].settled), (5, Settled::NothingToSettle));
        assert_eq!(f.recent.last().unwrap().pr, 1);
    }

    #[test]
    fn files_are_grouped_by_what_the_rules_do_and_a_file_left_names_the_rule_that_would_settle_it() {
        let a = [seen("Cargo.lock", "lockfile", None), seen("notes.txt", "", Some(LeftCode::NoRule)), seen("data.bin", "", Some(LeftCode::Binary)), seen("src/x.py", "python", Some(LeftCode::Declined))];
        let log = [at(1, 1, Lands::Batch, Settled::Left, &a), at(2, 2, Lands::Batch, Settled::Resolved, &a[..1])];
        let f = compute(&log);
        assert_eq!(f.groups["settled by a rule"], vec![FileLine { path: "Cargo.lock".into(), times: 2, handling: "merged by `lockfile`".into(), suggestion: None }]);
        let none = &f.groups["left: no rule covers it"][0];
        assert_eq!(none.path, "notes.txt");
        assert!(none.suggestion.as_deref().unwrap().contains("paths = [\"notes.txt\"]"), "{none:?}");
        let giving_up = &f.groups["left: both sides changed the same thing"][0];
        assert!(giving_up.suggestion.as_deref().unwrap().contains("both sides"), "{giving_up:?}");
        assert!(f.groups["left: not a file a strategy merges"][0].suggestion.is_none());
        let text = render(&f).join("\n");
        assert!(text.contains("`Cargo.lock` x2 (merged by `lockfile`)") && text.contains("landing in the batch: 2 attempts: 1 resolved, 1 left"), "{text}");
    }

    #[test]
    fn a_file_is_in_the_group_of_its_latest_outcome_only() {
        let (a, b) = ([seen("x.txt", "", Some(LeftCode::NoRule))], [seen("x.txt", "union", None)]);
        let f = compute(&[at(1, 1, Lands::Push, Settled::Left, &a), at(2, 2, Lands::Push, Settled::Resolved, &b)]);
        assert_eq!(f.groups.len(), 1, "{:?}", f.groups);
        assert_eq!(f.groups["settled by a rule"], vec![FileLine { path: "x.txt".into(), times: 2, handling: "merged by `union`".into(), suggestion: None }]);
    }

    #[test]
    fn the_list_of_latest_attempts_is_cut_to_ten_and_a_group_to_five_lines() {
        let many: Vec<Seen> = (0..8).map(|i| seen(&format!("f{i}.txt"), "", Some(LeftCode::NoRule))).collect();
        let log: Vec<Logged> = (0..12).map(|i| at(i, i, Lands::Push, Settled::Left, &many)).collect();
        let f = compute(&log);
        assert_eq!(f.recent.len(), 10);
        assert!(render(&f).iter().any(|l| l.contains("... and 3 more")));
    }
}
