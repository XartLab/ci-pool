//! Merging two commits that GitHub's own merge refused, file by file, over a store of git objects
//! (`Objects`). A file only one side changed is taken from that side; a file both changed is merged
//! by the strategy its rule names; the result is a tree (and, when every file was settled, a merge
//! commit). `Objects` is the one place that talks to GitHub, so everything here runs on an
//! in-memory store in the tests.
use super::guard::Clock;
use super::rules::{pick, strategy_name, By};
use super::strategy::{merge_file, Merged};
use super::{Left, LeftCode};
use queue_settings::{Resolver, Strategy};
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// A file in a commit: its mode (100644, 100755, 120000 for a link, 160000 for a submodule) and blob.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    pub mode: String,
    pub sha: String,
    /// The size of the blob in bytes, as the tree lists it: asked before the blob is downloaded.
    pub size: u64,
}

pub type Files = BTreeMap<String, Entry>;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Change {
    /// Put a file in the tree: an existing blob, or text that becomes one.
    Blob { path: String, mode: String, sha: String },
    Text { path: String, mode: String, text: String },
    Delete { path: String },
}

/// What the merge needs of a repository. The reads are free; the two writes are only made once
/// every file is settled.
pub trait Objects {
    /// The best common ancestor of two commits.
    fn merge_base(&mut self, a: &str, b: &str) -> Result<String, String>;
    /// Every file (not directory) of a commit, by path.
    fn files(&mut self, commit: &str) -> Result<Files, String>;
    fn blob(&mut self, sha: &str) -> Result<Vec<u8>, String>;
    /// The tree of `on` with these changes made to it.
    fn tree(&mut self, on: &str, changes: &[Change]) -> Result<String, String>;
    fn commit(&mut self, tree: &str, parents: &[String], message: &str) -> Result<String, String>;
    /// The time the settling of files may take in this pass, when it is counted (a store in a test
    /// does not count it).
    fn clock(&self) -> Option<Arc<Clock>> {
        None
    }
    /// The places for the threads files are settled on: those of the repository this store is, under the
    /// process's. A store in a test has the places of its own thread.
    fn stuck(&self) -> Arc<super::guard::Stuck> {
        super::guard::Stuck::global().place("", super::guard::STUCK_MAX)
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Caps {
    pub max_files: usize,
    pub max_bytes: u64,
}

/// One file both sides changed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileResult {
    pub path: String,
    /// The strategy that merged it, or that was asked and gave up. Empty: none applied.
    pub strategy: String,
    /// What named the strategy: `rule 2`, `auto`, `no rule`.
    pub by: String,
    pub left: Option<Left>,
}

/// What the merge found: the files that really conflicted and what became of each, and the
/// changes that make the merged tree if all of them are settled.
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct Planned {
    pub base: String,
    pub files: Vec<FileResult>,
    /// Files both sides changed that a line merge completes without help.
    pub clean: usize,
    pub changes: Vec<Change>,
    /// The merge was not tried: the pull request changes more than the caps allow.
    pub capped: Option<Left>,
    /// The merge was not finished: files cannot be settled now (settlings that ran over their time
    /// are still running), and a later pass does it. Nothing is said to the author, nothing is
    /// remembered as tried.
    pub later: Option<String>,
}

impl Planned {
    /// Every conflicting file is settled, and there was at least one: only then is there a
    /// resolution to make. Without one, GitHub saw a conflict this merge does not see.
    pub fn resolves(&self) -> bool {
        self.capped.is_none() && self.later.is_none() && !self.files.is_empty() && self.files.iter().all(|f| f.left.is_none())
    }
    pub fn left(&self) -> Vec<&FileResult> {
        self.files.iter().filter(|f| f.left.is_some()).collect()
    }
    /// GitHub saw a conflict and this merge finds none to settle.
    pub fn nothing_to_settle(&self) -> bool {
        self.capped.is_none() && self.later.is_none() && self.files.is_empty()
    }
}

fn left(code: LeftCode, why: impl Into<String>) -> Left {
    Left { code, why: why.into() }
}

/// What kind of change a file is, for the merge. Mode first: a file that is a link or a submodule
/// on any side is left whatever the content says.
fn kind_left(b: Option<&Entry>, o: Option<&Entry>, t: Option<&Entry>) -> Option<Left> {
    let (Some(o), Some(t)) = (o, t) else {
        return Some(left(LeftCode::Deleted, if o.is_none() { "deleted or renamed on the base side while the pull request changed it" } else { "deleted or renamed by the pull request while the base side changed it" }));
    };
    for e in [Some(o), Some(t), b].into_iter().flatten() {
        match e.mode.as_str() {
            "120000" => return Some(left(LeftCode::Link, "a symbolic link: no strategy merges one")),
            "160000" => return Some(left(LeftCode::Submodule, "a submodule: no strategy merges one")),
            _ => {}
        }
    }
    None
}

/// The tree entry says how big a blob is: a file over the cap is left without a request for it.
fn too_big(entries: [Option<&Entry>; 3], caps: Caps) -> Option<Left> {
    let big = entries.iter().flatten().find(|e| e.size > caps.max_bytes)?;
    Some(left(LeftCode::TooLarge, format!("larger than {} bytes ({} bytes)", caps.max_bytes, big.size)))
}

fn read(objs: &mut dyn Objects, e: Option<&Entry>, caps: Caps) -> Result<Result<String, Left>, String> {
    let Some(e) = e else { return Ok(Ok(String::new())) };
    let bytes = objs.blob(&e.sha)?;
    if bytes.len() as u64 > caps.max_bytes {
        return Ok(Err(left(LeftCode::TooLarge, format!("larger than {} bytes", caps.max_bytes))));
    }
    Ok(match String::from_utf8(bytes) {
        Ok(s) if !s.contains('\0') => Ok(s),
        _ => Err(left(LeftCode::Binary, "not text: no strategy merges it")),
    })
}

/// Settle one file both sides changed: Ok(None) = a line merge completes it (the text is returned
/// in `Settled`), else the strategy of its rule decides.
enum Settled {
    Clean(String),
    Conflict { strategy: Option<Strategy>, by: By, group: Option<String>, outcome: Result<String, Left> },
    /// Settlings that ran over their time are still running: not tried now.
    Later(String),
}

fn settle(rules: &[Resolver], path: &str, (b, o, t): (&str, &str, &str), stuck: &Arc<super::guard::Stuck>) -> Settled {
    let p = pick(rules, path);
    // A rule that says `manual` leaves the file even where a line merge would complete it.
    let by_line_first = p.strategy != Strategy::Manual || p.by == By::Nobody;
    let outcome = match merge_file(p.strategy, path, b, o, t, by_line_first, stuck) {
        Merged::Clean(text) => return Settled::Clean(text),
        Merged::Later(why) => return Settled::Later(why),
        Merged::Done(text) => Ok(text),
        Merged::TooSlow(why) => Err(left(LeftCode::TooSlow, why)),
        Merged::Declined(why) if p.by == By::Nobody => Err(left(LeftCode::NoRule, format!("no rule covers it, and both sides changed the same lines ({why})"))),
        Merged::Declined(why) if p.strategy == Strategy::Manual => Err(left(LeftCode::Manual, why)),
        Merged::Declined(why) => Err(left(LeftCode::Declined, why)),
    };
    Settled::Conflict { strategy: (p.by != By::Nobody).then_some(p.strategy), by: p.by, group: p.group, outcome }
}

/// Merge `theirs` into `ours` by the rules, reading only. `ours` is the base branch's commit (in a
/// batch, with the pull requests ahead of it), `theirs` the pull request's head.
pub fn plan_merge(objs: &mut dyn Objects, rules: &[Resolver], caps: Caps, ours: &str, theirs: &str) -> Result<Planned, String> {
    let base = objs.merge_base(ours, theirs)?;
    let (fb, fo, ft) = (objs.files(&base)?, objs.files(ours)?, objs.files(theirs)?);
    let mut plan = Planned { base: base.clone(), ..Planned::default() };
    let mut both: Vec<&String> = Vec::new();
    let paths: std::collections::BTreeSet<&String> = fb.keys().chain(fo.keys()).chain(ft.keys()).collect();
    for path in paths {
        let (b, o, t) = (fb.get(path), fo.get(path), ft.get(path));
        if o == t || t == b {
            continue;
        }
        if o == b {
            plan.changes.push(match t {
                Some(e) => Change::Blob { path: path.clone(), mode: e.mode.clone(), sha: e.sha.clone() },
                None => Change::Delete { path: path.clone() },
            });
            continue;
        }
        both.push(path);
    }
    if both.len() > caps.max_files {
        plan.capped = Some(left(LeftCode::TooMany, format!("{} files changed on both sides: more than the {} the queue merges (`conflict_max_files`)", both.len(), caps.max_files)));
        return Ok(plan);
    }
    let mut groups: Vec<Option<String>> = Vec::new();
    let mut put: Vec<Option<Change>> = Vec::new();
    // The files of one pull request may take as long to settle in all as a pass gives all of them
    // (what is over is left to the author: the same files take as long on the next try).
    let (clock, mut settling, stuck) = (objs.clock(), Duration::ZERO, objs.stuck());
    for path in both {
        let (b, o, t) = (fb.get(path), fo.get(path), ft.get(path));
        let mut result = FileResult { path: path.clone(), strategy: String::new(), by: String::new(), left: kind_left(b, o, t) };
        let mut change = None;
        let mut group = None;
        if result.left.is_none() {
            let (eb, eo, et) = (b, o.unwrap(), t.unwrap());
            // A file both sides added with different modes is no one's to choose.
            let mode = match eb {
                None => (eo.mode == et.mode).then_some(&eo.mode),
                Some(x) if x.mode == eo.mode => Some(&et.mode),
                Some(x) if x.mode == et.mode || eo.mode == et.mode => Some(&eo.mode),
                Some(_) => None,
            };
            let big = too_big([b, Some(eo), Some(et)], caps);
            let texts = if mode.is_some() && big.is_none() { Some((read(objs, b, caps)?, read(objs, Some(eo), caps)?, read(objs, Some(et), caps)?)) } else { None };
            match (mode, big, texts) {
                (None, ..) => result.left = Some(left(LeftCode::Mode, if eb.is_none() { "both sides added it with a different file mode" } else { "its file mode was changed differently on both sides" })),
                (_, Some(l), _) => result.left = Some(l),
                (_, _, Some((Err(l), _, _) | (_, Err(l), _) | (_, _, Err(l)))) => result.left = Some(l),
                (Some(_), _, Some((Ok(_), Ok(_), Ok(_)))) if clock.as_ref().is_some_and(|c| settling >= c.limit()) => {
                    let limit = clock.as_ref().map(|c| c.limit()).unwrap_or_default();
                    result.left = Some(left(LeftCode::TooSlow, format!("the files of this pull request already took {settling:?} to settle, the most the queue gives them in all ({limit:?})")));
                }
                (Some(mode), _, Some((Ok(tb), Ok(to), Ok(tt)))) => match timed(&clock, &mut settling, || settle(rules, path, (&tb, &to, &tt), &stuck)) {
                    Settled::Later(why) => {
                        plan.later = Some(why);
                        return Ok(plan);
                    }
                    Settled::Clean(text) => {
                        plan.clean += 1;
                        plan.changes.push(Change::Text { path: path.clone(), mode: mode.clone(), text });
                        continue;
                    }
                    Settled::Conflict { strategy, by, group: g, outcome } => {
                        result.strategy = strategy.map(|s| strategy_name(s).to_string()).unwrap_or_default();
                        result.by = match by {
                            By::Rule(i) => format!("rule {}", i + 1),
                            By::Auto => "auto".to_string(),
                            By::Nobody => "no rule".to_string(),
                        };
                        group = g;
                        match outcome {
                            Ok(text) => change = Some(Change::Text { path: path.clone(), mode: mode.clone(), text }),
                            Err(l) => result.left = Some(l),
                        }
                    }
                },
                _ => {}
            }
        }
        plan.files.push(result);
        put.push(change);
        groups.push(group);
    }
    together(&mut plan.files, &mut put, &groups);
    plan.changes.extend(put.into_iter().flatten());
    // The tree the changes make must hold no path as a file and as a folder: GitHub's documentation of the
    // creation of a tree says only that an entry overwrites one of the same path, so what it would do with a file
    // where a folder is (keep one, drop the other, or answer 422) is not something to push on.
    for (file, under) in clashes(&fo, &plan.changes) {
        let why = format!("it is a file on one side and a folder ({}) on the other: the merged tree cannot hold both", super::code(&under));
        plan.files.push(FileResult { path: file, strategy: String::new(), by: String::new(), left: Some(left(LeftCode::Layout, why)) });
    }
    Ok(plan)
}

/// The paths the merged tree (the files of `ours` with `changes` made) would hold as a file and as a folder at
/// once: `(the path that is a file, a path under it)`, each file once.
fn clashes(ours: &Files, changes: &[Change]) -> Vec<(String, String)> {
    let mut over: BTreeMap<&str, bool> = BTreeMap::new();
    for c in changes {
        match c {
            Change::Blob { path, .. } | Change::Text { path, .. } => over.insert(path, true),
            Change::Delete { path } => over.insert(path, false),
        };
    }
    let there = |p: &str| over.get(p).copied().unwrap_or_else(|| ours.contains_key(p));
    let mut out: Vec<(String, String)> = Vec::new();
    for p in over.iter().filter(|(_, put)| **put).map(|(p, _)| *p) {
        // A folder where the path is a file.
        for (i, _) in p.match_indices('/') {
            if there(&p[..i]) {
                out.push((p[..i].to_string(), p.to_string()));
            }
        }
        // A file where the path is a folder.
        let dir = format!("{p}/");
        let from = (std::ops::Bound::Included(dir.as_str()), std::ops::Bound::Unbounded);
        let held = ours.range::<str, _>(from).map(|(k, _)| k.as_str()).take_while(|k| k.starts_with(&dir));
        let put = over.range::<str, _>(from).map(|(k, _)| *k).take_while(|k| k.starts_with(&dir));
        if let Some(q) = held.chain(put).find(|q| there(q)) {
            out.push((p.to_string(), q.to_string()));
        }
    }
    out.sort();
    out.dedup_by(|a, b| a.0 == b.0);
    out
}

/// `f`, and the time it took added to what the files of this plan took, and to the pass's clock.
fn timed<T>(clock: &Option<Arc<Clock>>, settling: &mut Duration, f: impl FnOnce() -> T) -> T {
    let t = Instant::now();
    let out = f();
    let took = t.elapsed();
    *settling += took;
    if let Some(c) = clock {
        c.add(took);
    }
    out
}

/// A manifest and its lockfile have to agree: where one of a group is left, the others are too.
fn together(files: &mut [FileResult], put: &mut [Option<Change>], groups: &[Option<String>]) {
    let stuck: Vec<(usize, String)> = (0..files.len()).filter(|i| files[*i].left.is_some()).filter_map(|i| Some((i, groups[i].clone()?))).collect();
    for i in 0..files.len() {
        let Some(g) = &groups[i] else { continue };
        if files[i].left.is_none() {
            if let Some((j, _)) = stuck.iter().find(|(j, sg)| sg == g && *j != i) {
                files[i].left = Some(left(LeftCode::Together, format!("kept with {}, which is left: a manifest and its lockfile have to agree", super::code(&files[*j].path))));
                put[i] = None;
            }
        }
    }
}

/// The trailer that says what made a merge commit.
pub const SETTLED_BY: &str = "Conflicts-Settled-By: ci-pool merge queue";

/// How many settled files a merge commit names; the others are counted.
pub const NAMED: usize = 20;

/// The message of the merge commit of a plan: the line `first`, then fixed trailer lines saying that the queue
/// settled the conflicts and, for each file it settled, which rule did (`Rule: rule 2 docs/CHANGELOG.md`; `auto`
/// when the rules said `auto = true`), up to `NAMED` files and then `Rule: ... and N more`. A path with a
/// control character in it is written with that character escaped, so a file name never starts a line.
pub fn message_of(first: &str, plan: &Planned) -> String {
    let settled: Vec<&FileResult> = plan.files.iter().filter(|f| f.left.is_none()).collect();
    let mut message = format!("{first}\n\n{SETTLED_BY}");
    for f in settled.iter().take(NAMED) {
        let path: String = f.path.chars().flat_map(|c| if c.is_control() { c.escape_default().collect::<Vec<_>>() } else { vec![c] }).collect();
        message.push_str(&format!("\nRule: {} {path}", if f.by.is_empty() { "none" } else { &f.by }));
    }
    if settled.len() > NAMED {
        message.push_str(&format!("\nRule: ... and {} more", settled.len() - NAMED));
    }
    message
}

/// Make the merge commit of a plan that resolves: the tree of `ours` with the plan's changes, and `first` (see
/// `message_of`) for its message. The commit carries no author or committer of its own: GitHub gives it the
/// identity of the token the queue acts as.
pub fn commit_plan(objs: &mut dyn Objects, plan: &Planned, ours: &str, parents: &[String], first: &str) -> Result<String, String> {
    let tree = objs.tree(ours, &plan.changes)?;
    objs.commit(&tree, parents, &message_of(first, plan))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::conflict::testing::Mem;

    const CAPS: Caps = Caps { max_files: 10, max_bytes: 1000 };
    const F: &str = "100644";

    fn auto() -> Vec<Resolver> {
        vec![Resolver { auto: Some(true), ..Resolver::default() }]
    }

    /// base -> ours (the base branch) and theirs (the pull request).
    fn repo(base: &[(&str, &str, &str)], ours: &[(&str, &str, &str)], theirs: &[(&str, &str, &str)]) -> Mem {
        let mut m = Mem::default();
        m.commit_of("base", &[], base);
        m.commit_of("ours", &["base"], ours);
        m.commit_of("theirs", &["base"], theirs);
        m
    }

    #[test]
    fn both_sides_adding_to_a_changelog_is_settled_by_auto_and_the_rest_comes_along() {
        let mut m = repo(
            &[("CHANGELOG.md", F, "# Log\n\n- one\n"), ("a.rs", F, "a\n"), ("b.rs", F, "b\n")],
            &[("CHANGELOG.md", F, "# Log\n\n- one\n- ours\n"), ("a.rs", F, "a2\n"), ("b.rs", F, "b\n")],
            &[("CHANGELOG.md", F, "# Log\n\n- one\n- theirs\n"), ("a.rs", F, "a\n"), ("b.rs", F, "b3\n"), ("new.rs", F, "n\n")],
        );
        let plan = plan_merge(&mut m, &auto(), CAPS, "ours", "theirs").unwrap();
        assert_eq!(plan.base, "base");
        assert!(plan.resolves());
        assert_eq!(plan.files, vec![FileResult { path: "CHANGELOG.md".into(), strategy: "union".into(), by: "auto".into(), left: None }]);
        let c = commit_plan(&mut m, &plan, "ours", &["ours".to_string(), "theirs".to_string()], "Merge").unwrap();
        assert_eq!(m.text(&c, "CHANGELOG.md").unwrap(), "# Log\n\n- one\n- ours\n- theirs\n");
        assert_eq!((m.text(&c, "a.rs").unwrap(), m.text(&c, "b.rs").unwrap(), m.text(&c, "new.rs").unwrap()), ("a2\n".into(), "b3\n".into(), "n\n".into()));
        assert_eq!(m.parents[&c], ["ours", "theirs"]);
    }

    #[test]
    fn a_file_the_line_merge_completes_is_not_a_conflict_and_leaves_nothing_to_settle() {
        let mut m = repo(&[("x", F, "1\n2\n3\n4\n5\n")], &[("x", F, "A\n2\n3\n4\n5\n")], &[("x", F, "1\n2\n3\n4\nE\n")]);
        let plan = plan_merge(&mut m, &[], CAPS, "ours", "theirs").unwrap();
        assert!(plan.nothing_to_settle() && !plan.resolves());
        assert_eq!(plan.clean, 1);
        assert_eq!(plan.changes, vec![Change::Text { path: "x".into(), mode: F.into(), text: "A\n2\n3\n4\nE\n".into() }]);
    }

    #[test]
    fn a_file_exactly_at_the_byte_cap_is_merged() {
        let prefix = "x".repeat(990);
        let base_text = prefix.clone() + "1\n2\n3\n4\n5\n";
        let ours_text = prefix.clone() + "A\n2\n3\n4\n5\n";
        let theirs_text = prefix.clone() + "1\n2\n3\n4\nE\n";
        let mut m = repo(&[("x", F, &base_text)], &[("x", F, &ours_text)], &[("x", F, &theirs_text)]);
        let plan = plan_merge(&mut m, &[], CAPS, "ours", "theirs").unwrap();
        assert!(plan.nothing_to_settle() && !plan.resolves());
        assert_eq!(plan.clean, 1);
        let merged = prefix + "A\n2\n3\n4\nE\n";
        assert_eq!(plan.changes, vec![Change::Text { path: "x".into(), mode: F.into(), text: merged }]);
    }

    #[test]
    fn a_blob_of_exactly_max_size_is_read_and_merged() {
        let long = "x".repeat(995) + "\n";
        let base_text = format!("1\n{}5\n", long);
        let ours_text = format!("A\n{}5\n", long);
        let theirs_text = format!("1\n{}E\n", long);
        let mut m = repo(&[("x", F, base_text.as_str())], &[("x", F, ours_text.as_str())], &[("x", F, theirs_text.as_str())]);
        let plan = plan_merge(&mut m, &[], CAPS, "ours", "theirs").unwrap();
        assert!(plan.nothing_to_settle() && !plan.resolves());
        assert_eq!(plan.clean, 1);
        let expected_text = format!("A\n{}E\n", long);
        assert_eq!(plan.changes, vec![Change::Text { path: "x".into(), mode: F.into(), text: expected_text }]);
    }

    #[test]
    fn no_rule_means_the_conflicting_file_is_left_and_the_whole_merge_is_not_made() {
        let mut m = repo(&[("a.rs", F, "x\n")], &[("a.rs", F, "y\n")], &[("a.rs", F, "z\n")]);
        let plan = plan_merge(&mut m, &[], CAPS, "ours", "theirs").unwrap();
        assert!(!plan.resolves());
        let f = &plan.left()[0];
        assert_eq!((f.path.as_str(), f.by.as_str(), f.left.as_ref().unwrap().code), ("a.rs", "no rule", LeftCode::NoRule));
        // With auto the file is still a plain source file: merged as usual, so still left.
        assert!(!plan_merge(&mut m, &auto(), CAPS, "ours", "theirs").unwrap().resolves());
        let theirs_rule = vec![Resolver { paths: Some(vec!["*.rs".into()]), strategy: Some(Strategy::Theirs), ..Resolver::default() }];
        let plan = plan_merge(&mut m, &theirs_rule, CAPS, "ours", "theirs").unwrap();
        assert!(plan.resolves());
        assert_eq!(plan.changes, vec![Change::Text { path: "a.rs".into(), mode: F.into(), text: "z\n".into() }]);
    }

    #[test]
    fn manual_leaves_a_file_the_line_merge_would_complete() {
        let mut m = repo(&[("sums", F, "1\n2\n3\n4\n5\n")], &[("sums", F, "A\n2\n3\n4\n5\n")], &[("sums", F, "1\n2\n3\n4\nE\n")]);
        let rules = vec![Resolver { paths: Some(vec!["sums".into()]), strategy: Some(Strategy::Manual), ..Resolver::default() }];
        let plan = plan_merge(&mut m, &rules, CAPS, "ours", "theirs").unwrap();
        assert_eq!(plan.left()[0].left.as_ref().unwrap().code, LeftCode::Manual);
        assert_eq!(plan.left()[0].strategy, "manual");
    }

    #[test]
    fn a_deletion_a_link_a_submodule_a_binary_and_a_big_file_are_left_with_their_reasons() {
        let mut m = repo(
            &[("gone", F, "1\n"), ("link", "120000", "t"), ("sub", "160000", "c"), ("bin", F, "a\0b"), ("big", F, "x"), ("mode", F, "m\n")],
            &[("link", "120000", "t2"), ("sub", "160000", "c2"), ("bin", F, "a\0c"), ("big", F, &"y".repeat(2000)), ("mode", "100755", "m\n")],
            &[("gone", F, "2\n"), ("link", "120000", "t3"), ("sub", "160000", "c3"), ("bin", F, "a\0d"), ("big", F, &"z".repeat(2000)), ("mode", "100644", "m2\n")],
        );
        // The one rule that covers every path, so only the kind of change can leave a file.
        let rules = vec![Resolver { paths: Some(vec!["**".into()]), strategy: Some(Strategy::Ours), ..Resolver::default() }];
        let plan = plan_merge(&mut m, &rules, CAPS, "ours", "theirs").unwrap();
        let code = |p: &str| plan.files.iter().find(|f| f.path == p).unwrap().left.as_ref().map(|l| l.code);
        assert_eq!(code("gone"), Some(LeftCode::Deleted));
        assert_eq!(code("link"), Some(LeftCode::Link));
        assert_eq!(code("sub"), Some(LeftCode::Submodule));
        assert_eq!(code("bin"), Some(LeftCode::Binary));
        assert_eq!(code("big"), Some(LeftCode::TooLarge));
        // The file mode changed on one side and the content on the other: both stay.
        assert!(plan.files.iter().all(|f| f.path != "mode"));
        assert!(plan.changes.contains(&Change::Text { path: "mode".into(), mode: "100755".into(), text: "m2\n".into() }));
    }

    #[test]
    fn a_manifest_and_its_lockfile_are_kept_together_when_one_is_left() {
        let lock = |v: &str| format!("version = 3\n\n[[package]]\nname = \"serde\"\nversion = \"{v}\"\n");
        let toml = |d: &str| format!("[package]\nname = \"x\"\n\n[dependencies]\nserde = \"1\"\n{d}");
        let mut m = repo(
            &[("Cargo.toml", F, &toml("")), ("Cargo.lock", F, &lock("1.0.1"))],
            &[("Cargo.toml", F, &toml("a = \"1\"\n")), ("Cargo.lock", F, &lock("1.0.2"))],
            &[("Cargo.toml", F, &toml("b = \"1\"\n")), ("Cargo.lock", F, &lock("1.0.3"))],
        );
        let rules = vec![Resolver { package_manager: Some("cargo".into()), ..Resolver::default() }];
        let plan = plan_merge(&mut m, &rules, CAPS, "ours", "theirs").unwrap();
        let by = |p: &str| plan.files.iter().find(|f| f.path == p).unwrap().left.as_ref().unwrap().code;
        assert_eq!((by("Cargo.lock"), by("Cargo.toml")), (LeftCode::Declined, LeftCode::Together));
        assert!(plan.changes.iter().all(|c| !matches!(c, Change::Text { path, .. } if path == "Cargo.toml")));
    }

    #[test]
    fn a_merge_of_more_files_than_the_caps_allow_is_not_tried() {
        let many = |t: &str| (0..50).map(|i| (format!("f{i}"), t.to_string())).collect::<Vec<_>>();
        let (b, o, t) = (many("a\n"), many("b\n"), many("c\n"));
        fn view(v: &[(String, String)]) -> Vec<(&str, &str, &str)> {
            v.iter().map(|(p, x)| (p.as_str(), F, x.as_str())).collect()
        }
        let mut m = repo(&view(&b), &view(&o), &view(&t));
        let plan = plan_merge(&mut m, &auto(), Caps { max_files: 5, max_bytes: 1000 }, "ours", "theirs").unwrap();
        assert_eq!(plan.capped.as_ref().unwrap().code, LeftCode::TooMany);
        assert!(!plan.resolves() && !plan.nothing_to_settle());
        assert_eq!(m.trees_made + m.commits_made, 0);
    }

    #[test]
    fn what_only_the_pull_request_deleted_is_deleted_in_the_result() {
        let mut m = repo(&[("old", F, "1\n"), ("CHANGELOG.md", F, "a\n")], &[("old", F, "1\n"), ("CHANGELOG.md", F, "a\nO\n")], &[("CHANGELOG.md", F, "a\nT\n")]);
        let plan = plan_merge(&mut m, &auto(), CAPS, "ours", "theirs").unwrap();
        assert!(plan.resolves());
        assert!(plan.changes.contains(&Change::Delete { path: "old".into() }));
        let c = commit_plan(&mut m, &plan, "ours", &["ours".into(), "theirs".into()], "m").unwrap();
        assert_eq!((m.text(&c, "old"), m.text(&c, "CHANGELOG.md")), (None, Some("a\nO\nT\n".to_string())));
    }

    #[test]
    fn a_file_both_sides_added_with_different_modes_is_left_to_its_author() {
        let mut m = repo(&[("a.rs", F, "a\n")], &[("a.rs", F, "a\n"), ("run.sh", F, "echo\n")], &[("a.rs", F, "a\n"), ("run.sh", "100755", "echo\n")]);
        let plan = plan_merge(&mut m, &auto(), CAPS, "ours", "theirs").unwrap();
        assert!(!plan.resolves(), "{plan:?}");
        assert_eq!(plan.files.iter().map(|f| (f.path.as_str(), f.left.as_ref().map(|l| l.code))).collect::<Vec<_>>(), [("run.sh", Some(LeftCode::Mode))]);
        assert!(plan.changes.is_empty() && plan.clean == 0, "{plan:?}");
        // The same mode on both sides is not a conflict.
        let mut same = repo(&[("a.rs", F, "a\n")], &[("a.rs", F, "a\n"), ("x", "100755", "1\n")], &[("a.rs", F, "a\n"), ("x", "100755", "1\n2\n")]);
        assert!(plan_merge(&mut same, &auto(), CAPS, "ours", "theirs").unwrap().files.iter().all(|f| f.left.as_ref().is_none_or(|l| l.code != LeftCode::Mode)));
    }

    #[test]
    fn a_blob_over_the_size_cap_is_known_from_its_tree_entry_and_never_downloaded() {
        let big = "x".repeat(5000);
        let mut m = repo(&[("big.txt", F, "1\n"), ("n.txt", F, "1\n")], &[("big.txt", F, big.as_str()), ("n.txt", F, "2\n")], &[("big.txt", F, "other\n"), ("n.txt", F, "3\n")]);
        let plan = plan_merge(&mut m, &auto(), CAPS, "ours", "theirs").unwrap();
        let big_file = plan.files.iter().find(|f| f.path == "big.txt").unwrap();
        assert_eq!(big_file.left.as_ref().unwrap().code, LeftCode::TooLarge);
        // n.txt is read (three blobs: the base, ours, theirs); big.txt costs no blob at all.
        assert_eq!(m.blob_reads, 3, "only the small file was downloaded");
    }

    fn plan_of(base: &[(&str, &str, &str)], ours: &[(&str, &str, &str)], theirs: &[(&str, &str, &str)]) -> Planned {
        plan_merge(&mut repo(base, ours, theirs), &auto(), CAPS, "ours", "theirs").unwrap()
    }

    #[test]
    fn a_path_that_is_a_file_on_one_side_and_a_folder_on_the_other_is_left_whichever_side_has_which() {
        let base = [("CHANGELOG.md", F, "# Log\n\n- one\n")];
        let log = |s: &'static str| ("CHANGELOG.md", F, s);
        let (o, t) = (log("# Log\n\n- one\n- ours\n"), log("# Log\n\n- one\n- theirs\n"));
        for (x, y) in [(("x", F, "file\n"), ("x/y.md", F, "folder\n")), (("x/y.md", F, "folder\n"), ("x", F, "file\n")), (("a/b/c", F, "file\n"), ("a/b/c/d/e.md", F, "deep\n"))] {
            let plan = plan_of(&base, &[o, x], &[t, y]);
            assert!(!plan.resolves(), "the changelog is settled by `auto` and the rest is not a merge: {plan:?}");
            let layout: Vec<_> = plan.files.iter().filter(|f| f.left.as_ref().is_some_and(|l| l.code == LeftCode::Layout)).collect();
            let (file, under) = if x.0.len() < y.0.len() { (x.0, y.0) } else { (y.0, x.0) };
            assert!(layout.len() == 1 && layout[0].path == file, "{layout:?}");
            assert!(layout[0].left.as_ref().unwrap().why.contains(&format!("`{under}`")), "{layout:?}");
        }
        // A deletion that makes room is no clash, nor is a name that only starts the same way.
        let with_x = [("CHANGELOG.md", F, "# Log\n\n- one\n"), ("x", F, "file\n")];
        let plan = plan_of(&with_x, &[o, ("x", F, "file\n")], &[t, ("x/y.md", F, "folder\n")]);
        assert!(plan.resolves() && plan.files.iter().all(|f| f.left.is_none()), "the pull request deleted the file and put a folder where it was: {plan:?}");
        let plan = plan_of(&base, &[o, ("x.md", F, "file\n")], &[t, ("x/y.md", F, "folder\n"), ("x-y/z", F, "z\n")]);
        assert!(plan.resolves(), "{plan:?}");
    }

    #[test]
    fn the_message_of_a_merge_says_what_made_it_and_which_rule_settled_each_file_and_stays_short() {
        let file = |path: &str, by: &str| FileResult { path: path.into(), strategy: "union".into(), by: by.into(), left: None };
        let one = Planned { files: vec![file("CHANGELOG.md", "rule 2"), file("docs/a b.md", "auto")], ..Planned::default() };
        assert_eq!(message_of("Merge branch 'main' into f", &one), "Merge branch 'main' into f\n\nConflicts-Settled-By: ci-pool merge queue\nRule: rule 2 CHANGELOG.md\nRule: auto docs/a b.md");
        // A path cannot start a line of its own.
        let tricky = Planned { files: vec![file("a\nSigned-off-by: someone\n.md", "auto")], ..Planned::default() };
        let m = message_of("Merge", &tricky);
        assert_eq!(m.lines().count(), 4, "{m}");
        assert!(m.ends_with("Rule: auto a\\nSigned-off-by: someone\\n.md"), "{m}");
        // Many files: the first ones are named, the rest are counted.
        let many = Planned { files: (0..27).map(|i| file(&format!("f{i}.md"), "auto")).collect(), ..Planned::default() };
        let m = message_of("Merge", &many);
        assert_eq!(m.lines().filter(|l| l.starts_with("Rule: auto f")).count(), NAMED);
        assert!(m.ends_with("\nRule: ... and 7 more") && m.lines().count() == 2 + 1 + NAMED + 1, "{m}");
        assert_eq!(message_of("M", &Planned::default()), "M\n\nConflicts-Settled-By: ci-pool merge queue");
    }
}
