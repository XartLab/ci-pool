//! `Depends-On:` lines in a pull request's description: what they say and what to make of what
//! GitHub answers for each. No network in here.
//!
//! The syntax is Mergify's (docs.mergify.com/merge-protections/builtin): one line per dependency,
//! `Depends-On: #123`, `Depends-On: org/repo#123` or `Depends-On: https://github.com/org/repo/pull/123`.
//! GitHub has a dependency API of its own, but it refuses a pull request as the dependent side
//! (`422 Source issue may only be an issue`), so the description is the only place to say it.
use std::collections::BTreeMap;

/// Mergify resolves at most this many; a description that names more resolves none.
pub const MAX_DEPS: usize = 50;

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Dep {
    /// `owner/name`; None = the repository the pull request is in.
    pub repo: Option<String>,
    pub number: u64,
}

impl Dep {
    pub fn label(&self) -> String {
        match &self.repo {
            None => format!("#{}", self.number),
            Some(r) => format!("{r}#{}", self.number),
        }
    }
}

/// What GitHub says about one dependency.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Found {
    /// A merged pull request, or a closed issue.
    Done,
    Open,
    /// A pull request closed without being merged.
    ClosedUnmerged,
    /// Not found, no access, GitHub down: the text says which.
    Unreadable(String),
    /// The description of the pull request itself has not been read, so what it depends on is not
    /// known: it is not judged yet. Not a dependency: the one `Dep` that goes with it is a stand-in
    /// that is never named in words.
    NotRead,
}

fn name_ok(s: &str) -> bool {
    !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

fn number(s: &str) -> Option<u64> {
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    s.parse().ok().filter(|n| *n > 0)
}

/// `owner/name#n` or `#n`, or a github.com pull request or issue URL.
fn reference(v: &str, here: &str) -> Option<Dep> {
    let at = |repo: &str, n: u64| Dep { repo: if repo.eq_ignore_ascii_case(here) { None } else { Some(repo.to_string()) }, number: n };
    let repo_ok = |r: &str| r.split_once('/').map(|(o, n)| name_ok(o) && name_ok(n)).unwrap_or(false);
    if let Some(n) = v.strip_prefix('#') {
        return Some(Dep { repo: None, number: number(n)? });
    }
    if let Some(rest) = v.strip_prefix("https://github.com/") {
        let rest = rest.strip_suffix('/').unwrap_or(rest);
        let parts: Vec<&str> = rest.split('/').collect();
        if let [o, n, kind, num] = parts[..] {
            let repo = format!("{o}/{n}");
            if matches!(kind, "pull" | "issues") && repo_ok(&repo) {
                return Some(at(&repo, number(num)?));
            }
        }
        return None;
    }
    let (repo, n) = v.split_once('#')?;
    if !repo_ok(repo) {
        return None;
    }
    Some(at(repo, number(n)?))
}

/// The dependencies a description names, each once, in the order written. `here` is the
/// repository the pull request is in (`owner/name`). Lines inside a fenced code block, an
/// indented code block or an HTML comment (the hints of a pull request template) are not read; a
/// line that has anything besides one reference after the colon is not read either.
pub fn parse(body: &str, here: &str) -> Vec<Dep> {
    let (mut fence, mut comment): (Option<String>, bool) = (None, false);
    let mut out: Vec<Dep> = Vec::new();
    for raw in body.lines() {
        let line = raw.trim_end();
        let t = line.trim_start();
        if let Some(f) = &fence {
            if t.starts_with(f.as_str()) {
                fence = None;
            }
            continue;
        }
        if comment {
            comment = !line.contains("-->");
            continue;
        }
        if t.starts_with("```") || t.starts_with("~~~") {
            fence = Some(t.chars().take(3).collect());
            continue;
        }
        if t.starts_with("<!--") {
            comment = !line.contains("-->");
            continue;
        }
        if line.starts_with("    ") || line.starts_with('\t') {
            continue;
        }
        let Some((key, value)) = t.split_once(':') else { continue };
        if !key.trim_end().eq_ignore_ascii_case("depends-on") {
            continue;
        }
        if let Some(d) = reference(value.trim(), here) {
            if !out.contains(&d) {
                out.push(d);
            }
        }
    }
    out
}

/// Why a pull request waits, if it does. `me` is its number, `all` the dependencies of every ready
/// pull request of the repository with what GitHub said about each: `None` when it waits for
/// nothing.
pub fn reason(me: u64, all: &BTreeMap<u64, Vec<(Dep, Found)>>) -> Option<String> {
    let mine = all.get(&me)?;
    if mine.len() > MAX_DEPS {
        return Some(format!("Depends-On names {} pull requests and at most {MAX_DEPS} are read: none is resolved until the description names fewer", mine.len()));
    }
    if mine.iter().any(|(_, f)| *f == Found::NotRead) {
        return Some("its description has not been read yet, so what it depends on is not known: it is held until it is read (asked again every pass)".into());
    }
    if mine.iter().any(|(d, _)| d.repo.is_none() && d.number == me) {
        return Some("Depends-On names this pull request itself: it can never merge until that line is removed".into());
    }
    if let Some(path) = cycle(me, all) {
        let names: Vec<String> = path.iter().map(|n| format!("#{n}")).collect();
        return Some(format!("Depends-On cycle {}: none of them can merge until one line is removed", names.join(" -> ")));
    }
    let waits: Vec<String> = mine
        .iter()
        .filter_map(|(d, f)| match f {
            Found::Done => None,
            Found::Open => Some(d.label()),
            Found::ClosedUnmerged => Some(format!("{} (closed without merging: reopen it or remove the line)", d.label())),
            Found::Unreadable(why) => Some(format!("{} (cannot be read: {why})", d.label())),
            // Said above, before anything is read as a dependency; nothing is waited for by name.
            Found::NotRead => Some("its description (not read yet)".to_string()),
        })
        .collect();
    if waits.is_empty() {
        None
    } else {
        Some(format!("waits for {}", waits.join(", ")))
    }
}

/// A way from `me` back to `me` through dependencies on other ready pull requests of the same
/// repository, written `me, ..., me`.
fn cycle(me: u64, all: &BTreeMap<u64, Vec<(Dep, Found)>>) -> Option<Vec<u64>> {
    fn walk(at: u64, me: u64, all: &BTreeMap<u64, Vec<(Dep, Found)>>, path: &mut Vec<u64>) -> bool {
        for (d, _) in all.get(&at).map(Vec::as_slice).unwrap_or(&[]) {
            if d.repo.is_some() || d.number == at || !all.contains_key(&d.number) {
                continue;
            }
            if d.number == me {
                path.push(me);
                return true;
            }
            if path.contains(&d.number) {
                continue;
            }
            path.push(d.number);
            if walk(d.number, me, all, path) {
                return true;
            }
            path.pop();
        }
        false
    }
    let mut path = vec![me];
    walk(me, me, all, &mut path).then_some(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn here(n: u64) -> Dep {
        Dep { repo: None, number: n }
    }
    fn there(r: &str, n: u64) -> Dep {
        Dep { repo: Some(r.into()), number: n }
    }

    #[test]
    fn every_documented_form_is_read() {
        let body = "Depends-On: #123\nDepends-On: o/other#4\nDepends-On: https://github.com/o/other/pull/5\nDepends-On: https://github.com/o/other/issues/6\n";
        assert_eq!(parse(body, "o/r"), vec![here(123), there("o/other", 4), there("o/other", 5), there("o/other", 6)]);
    }

    #[test]
    fn the_key_ignores_case_and_spacing_and_the_same_repository_is_this_one() {
        let body = "depends-on:#1\nDEPENDS-ON :   O/R#2  \r\n  Depends-On: https://github.com/o/R/pull/3/\n";
        assert_eq!(parse(body, "o/r"), vec![here(1), here(2), here(3)]);
    }

    #[test]
    fn a_dependency_named_twice_counts_once() {
        assert_eq!(parse("Depends-On: #1\nDepends-On: o/r#1\n", "o/r"), vec![here(1)]);
    }

    #[test]
    fn junk_is_not_a_dependency() {
        for junk in [
            "Depends-On:",
            "Depends-On: 123",
            "Depends-On: #",
            "Depends-On: #0",
            "Depends-On: #12a",
            "Depends-On: #1 and #2",
            "Depends-On: #1, #2",
            "Depends-On: o/r",
            "Depends-On: o/r/x#1",
            "Depends-On: /r#1",
            "Depends-On: https://github.com/o/r/pull/",
            "Depends-On: https://github.com/o/r/commit/3",
            "Depends-On: https://github.com/o/r/pull/3/files",
            "Depends-On: http://github.com/o/r/pull/3",
            "Depends-On: https://example.com/o/r/pull/3",
            "see Depends-On: #1",
            "> Depends-On: #1 is how you say it",
            "Depends-Ons: #1",
            "Depends on: #1",
            "Depends-On: #99999999999999999999999",
        ] {
            assert_eq!(parse(junk, "o/r"), Vec::<Dep>::new(), "{junk:?}");
        }
    }

    #[test]
    fn code_and_comments_are_not_read() {
        let body = "Text\n```\nDepends-On: #1\n```\n~~~md\nDepends-On: #2\n~~~\n<!--\nDepends-On: #3\n-->\n<!-- Depends-On: #4 -->\n    Depends-On: #5\n\tDepends-On: #6\nDepends-On: #7\n";
        assert_eq!(parse(body, "o/r"), vec![here(7)]);
    }

    #[test]
    fn a_fence_ends_only_with_its_own_marker() {
        let body = "```\n~~~\nDepends-On: #1\n```\nDepends-On: #2\n";
        assert_eq!(parse(body, "o/r"), vec![here(2)]);
    }

    fn map(entries: Vec<(u64, Vec<(Dep, Found)>)>) -> BTreeMap<u64, Vec<(Dep, Found)>> {
        entries.into_iter().collect()
    }

    #[test]
    fn open_closed_unmerged_and_unreadable_hold_and_done_does_not() {
        let all = map(vec![(9, vec![(here(1), Found::Done)])]);
        assert_eq!(reason(9, &all), None);
        let all = map(vec![(9, vec![(here(1), Found::Done), (here(2), Found::Open)])]);
        assert_eq!(reason(9, &all).unwrap(), "waits for #2");
        let all = map(vec![(9, vec![(here(2), Found::Open), (there("o/x", 3), Found::ClosedUnmerged), (here(4), Found::Unreadable("404".into()))])]);
        assert_eq!(
            reason(9, &all).unwrap(),
            "waits for #2, o/x#3 (closed without merging: reopen it or remove the line), #4 (cannot be read: 404)"
        );
        assert_eq!(reason(8, &all), None);
    }

    #[test]
    fn a_pull_request_that_names_itself_or_closes_a_loop_says_so() {
        let all = map(vec![(1, vec![(here(1), Found::Open)])]);
        assert!(reason(1, &all).unwrap().contains("itself"));
        let all = map(vec![(1, vec![(here(2), Found::Open)]), (2, vec![(here(3), Found::Open)]), (3, vec![(here(1), Found::Open)]), (4, vec![(here(1), Found::Open)])]);
        assert_eq!(reason(1, &all).unwrap(), "Depends-On cycle #1 -> #2 -> #3 -> #1: none of them can merge until one line is removed");
        assert!(reason(3, &all).unwrap().starts_with("Depends-On cycle #3 -> #1 -> #2 -> #3"));
        // #4 only waits for something that is stuck: it is not part of the loop.
        assert_eq!(reason(4, &all).unwrap(), "waits for #1");
        // A repository elsewhere with the same number is another pull request.
        let all = map(vec![(1, vec![(there("o/x", 2), Found::Open)]), (2, vec![(here(1), Found::Open)])]);
        assert_eq!(reason(1, &all).unwrap(), "waits for o/x#2");
    }

    #[test]
    fn exactly_fifty_dependencies_merge() {
        let many: Vec<(Dep, Found)> = (1..=MAX_DEPS as u64).map(|n| (here(n + 100), Found::Done)).collect();
        let all = map(vec![(9, many)]);
        assert_eq!(reason(9, &all), None);
    }

    #[test]
    fn too_many_dependencies_resolve_none() {
        let many: Vec<(Dep, Found)> = (1..=(MAX_DEPS as u64 + 1)).map(|n| (here(n + 100), Found::Done)).collect();
        let all = map(vec![(9, many)]);
        assert!(reason(9, &all).unwrap().contains("at most 50"));
    }
}
