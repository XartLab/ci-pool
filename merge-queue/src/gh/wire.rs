//! The one place a request path is built, and the one place the queue's own comments are told from
//! other people's.
//!
//! A path is a `Path`, and a `Path` can only be made here, from constant text (`lit`, `then`) and
//! from names that are encoded as they go in (`seg`, `branch`, `query`, `num`). Every request
//! function of the reader takes a `&Path`, never a `&str`: a path put together by hand with
//! `format!` does not compile, so a branch or label somebody chose cannot be written into one raw.
//! That matters because the HTTP client reads `#` in a path as the start of a fragment and `?` as the
//! start of a query: a branch named `main#x` written as it is would address `main`, and a push meant
//! for one branch would land on another.
//!
//! ```
//! // What a branch name goes into is made by the constructors, which encode it.
//! use merge_queue::gh::wire::Path;
//! let branch = String::from("main#x");
//! let path = Path::repo("o/r").then("/git/refs/heads").branch(&branch).unwrap();
//! assert_eq!(path.as_str(), "/repos/o/r/git/refs/heads/main%23x");
//! ```
//!
//! ```compile_fail
//! // A path made at run time is not a `Path`: this does not build.
//! use merge_queue::gh::wire::Path;
//! let branch = String::from("main#x");
//! let _ = Path::lit(&format!("/repos/o/r/git/refs/heads/{branch}"));
//! ```
//!
//! ```compile_fail
//! // Nor is a `String` or a `&str` one: the request functions take a `Path` and nothing else.
//! use merge_queue::gh::wire::Path;
//! let _: Path = String::from("/repos/o/r").into();
//! ```
use super::{walk, paging::Step};
use crate::who::{find_own, Author, Found};
use serde_json::Value;
use std::fmt;

/// `git/ref/...` reads a reference, `git/refs/...` writes one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ref {
    Read,
    Write,
}

/// Percent-encode one path segment or one value of a query: every byte but the unreserved ones.
pub fn enc(s: &str) -> String {
    s.bytes().map(|b| if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) { (b as char).to_string() } else { format!("%{b:02X}") }).collect()
}

/// One segment of a path, whatever the text is. Nothing, `.` and `..` are what a client or a server
/// folds into the path before it looks at it (and `%2E` is no better: it is decoded first), so they
/// are written as a name that nothing has (`%00`, and the dots as `%2E`): the answer is "not found",
/// never another place.
fn segment(name: &str) -> String {
    match name {
        "" => "%00".to_string(),
        "." | ".." => name.replace('.', "%2E"),
        _ => enc(name),
    }
}

/// The path of a request. It cannot be made from a `String` or a `&str` that is not `'static`.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Path(String);

impl fmt::Display for Path {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl Path {
    /// A path of constant text, such as `/user`. Only a `'static` string is taken.
    pub fn lit(s: &'static str) -> Path {
        Path(s.to_string())
    }

    /// `/repos/owner/name`, each part one encoded segment.
    pub fn repo(repo: &str) -> Path {
        let (owner, name) = repo.split_once('/').unwrap_or((repo, ""));
        Path(format!("/repos/{}/{}", segment(owner), segment(name)))
    }

    /// `/orgs/name`.
    pub fn org(org: &str) -> Path {
        Path(format!("/orgs/{}", segment(org)))
    }

    /// More constant text, such as `/issues`.
    pub fn then(mut self, s: &'static str) -> Path {
        self.0.push_str(s);
        self
    }

    /// One more segment, whatever text it is (`segment`: a dot-only or empty one is written so that
    /// it names nothing).
    pub fn seg(mut self, name: &str) -> Path {
        self.0 = format!("{}/{}", self.0, segment(name));
        self
    }

    pub fn num(mut self, n: u64) -> Path {
        self.0 = format!("{}/{n}", self.0);
        self
    }

    /// A branch name as segments: each encoded, joined by `/`. A name no branch can have (an empty
    /// segment, `.`, `..`, a control character) is refused rather than written: a client or a server
    /// may fold `..` into the path before it looks at it.
    pub fn branch(self, branch: &str) -> Result<Path, String> {
        self.slashed(branch, "a branch name")
    }

    /// A file's path in a repository as segments, the way `branch` writes a branch name: a path with an
    /// empty segment, `.`, `..` or a control character is refused.
    pub fn file(self, path: &str) -> Result<Path, String> {
        self.slashed(path, "a file path")
    }

    fn slashed(mut self, name: &str, what: &str) -> Result<Path, String> {
        let segments: Vec<&str> = name.split('/').collect();
        if name.chars().any(char::is_control) || segments.iter().any(|s| matches!(*s, "" | "." | "..")) {
            return Err(format!("{name:?} is not {what} the queue writes a path from"));
        }
        self.0 = format!("{}/{}", self.0, segments.iter().map(|s| enc(s)).collect::<Vec<_>>().join("/"));
        Ok(self)
    }

    /// A branch name as `branch`, and when no branch can have that name, as one segment all
    /// encoded: a read of such a name finds nothing, which is the truth, and never another branch.
    pub fn branch_or_encoded(self, branch: &str) -> Path {
        let whole = Path(format!("{}/{}", self.0, enc(branch).replace('.', "%2E")));
        self.branch(branch).unwrap_or(whole)
    }

    /// `?key=value` or `&key=value`, the value encoded.
    pub fn query(mut self, key: &'static str, value: &str) -> Path {
        self.0 = format!("{}{}{key}={}", self.0, if self.0.contains('?') { '&' } else { '?' }, enc(value));
        self
    }

    pub fn query_num(self, key: &'static str, n: u64) -> Path {
        self.query(key, &n.to_string())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// The path with its percent-escapes undone: what a fake GitHub in a test matches on.
    #[cfg(test)]
    pub fn decoded(&self) -> String {
        let (s, mut out, mut i) = (self.0.as_bytes(), Vec::new(), 0);
        while i < s.len() {
            match s.get(i + 1..i + 3).and_then(|h| std::str::from_utf8(h).ok()).and_then(|h| u8::from_str_radix(h, 16).ok()).filter(|_| s[i] == b'%') {
                Some(v) => {
                    out.push(v);
                    i += 3;
                }
                None => {
                    out.push(s[i]);
                    i += 1;
                }
            }
        }
        String::from_utf8_lossy(&out).into_owned()
    }
}

/// The path that reads or writes the reference of a branch.
pub fn ref_url(repo: &str, op: Ref, branch: &str) -> Result<Path, String> {
    Path::repo(repo).then(if op == Ref::Read { "/git/ref/heads" } else { "/git/refs/heads" }).branch(branch)
}

/// `value` as the quoted term of a search (`label:"..."`), or why it cannot be one: a quote or a
/// backslash is escaped, and a control character has no way in.
pub fn search_term(value: &str) -> Result<String, String> {
    if value.is_empty() || value.chars().any(char::is_control) {
        return Err(format!("{value:?} cannot be a term of a search: it is empty or has a control character"));
    }
    Ok(format!("\"{}\"", value.replace('\\', "\\\\").replace('"', "\\\"")))
}

/// An account name as a term of a search: letters, digits and `-`, `_`, `.` only.
pub fn search_account(owner: &str) -> Result<&str, String> {
    if owner.is_empty() || !owner.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.')) {
        return Err(format!("{owner:?} is not an account name a search can be made for"));
    }
    Ok(owner)
}

/// A branch name the way people write it, reduced to what names the branch: `Main`, ` main`,
/// `refs/heads/main`, `main/` and `main` followed by a zero-width character all mean `main`.
fn plain(name: &str) -> String {
    let mut s: String = name.chars().filter(|c| !c.is_whitespace() && !crate::conflict::hidden(*c)).flat_map(char::to_lowercase).collect();
    loop {
        let before = s.len();
        s = s.trim_matches('/').to_string();
        for prefix in ["refs/heads/", "heads/", "./"] {
            if let Some(rest) = s.strip_prefix(prefix) {
                s = rest.to_string();
            }
        }
        if s.len() == before {
            return s;
        }
    }
}

/// Whether two branch names are the same branch once written the way people write them.
pub fn same_branch(a: &str, b: &str) -> bool {
    plain(a) == plain(b)
}

/// Whether a branch is one the queue builds on: the build or the test branch of this queue, the
/// probe of its build branch, or anything under `merge-queue/` (the branches of the queues of the
/// repository's other bases). The queue never writes into a pull request's branch that is one.
pub fn is_queue_branch(branch: &str, build: &str, test: &str) -> bool {
    plain(branch).starts_with("merge-queue/") || [build.to_string(), test.to_string(), format!("{build}-probe")].iter().any(|n| same_branch(n, branch))
}

/// The comment the queue wrote on pull request `pr` and left again, found by its `mark` when its id was lost: read
/// page by page to the end of the comments (`get` answers one page) and never mistaken for somebody else's that
/// carries the same words (see `who`). `me`: the account the queue writes as, when known. `creator`: the author of
/// the queue's own status on the pull request's head, asked at most once and only when nothing else tells whose a
/// comment is. A pull request with more comments than `PAGE_LIMIT` pages hold is an error that names it, never "no
/// comment": a second comment would be written on every pass.
pub fn find_marked(pr: u64, me: Option<&Author>, mark: &str, mut get: impl FnMut(u32) -> Result<Value, String>, mut creator: impl FnMut() -> Option<Author>) -> Result<Found, String> {
    let fix = "delete the comments that are not needed (a bot that writes one on every push), or take the label off the pull request";
    let (mut maybe, mut proof) = (Vec::new(), None::<Option<Author>>);
    let mut who = || proof.get_or_insert_with(&mut creator).clone();
    let found = walk(&format!("comments of pull request #{pr}"), fix, |page| {
        let v = get(page)?;
        let list = v.as_array().ok_or_else(|| format!("comments of pull request #{pr}: missing list"))?;
        match find_own(list, me, mark, &mut who) {
            Found::Ours(id) => return Ok(Step::Done(Some(id))),
            Found::Maybe(ids) => maybe.extend(ids),
            Found::No => {}
        }
        Ok(if list.len() < 100 { Step::Done(None) } else { Step::more(list) })
    })?;
    Ok(match found {
        Some(id) => Found::Ours(id),
        None if maybe.is_empty() => Found::No,
        None => {
            maybe.truncate(crate::who::TRIED);
            Found::Maybe(maybe)
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const NAMES: [(&str, &str); 9] = [
        ("main", "main"),
        ("feature/x", "feature/x"),
        ("main#x", "main%23x"),
        ("a?b=c", "a%3Fb%3Dc"),
        ("100%", "100%25"),
        ("%2e%2e", "%252e%252e"),
        ("a b", "a%20b"),
        ("é/日本", "%C3%A9/%E6%97%A5%E6%9C%AC"),
        ("a&b", "a%26b"),
    ];

    #[test]
    fn a_branch_goes_into_a_ref_path_as_percent_encoded_segments() {
        for (name, encoded) in NAMES {
            assert_eq!(ref_url("o/r", Ref::Write, name).unwrap().as_str(), format!("/repos/o/r/git/refs/heads/{encoded}"), "{name}");
            assert_eq!(ref_url("o/r", Ref::Read, name).unwrap().as_str(), format!("/repos/o/r/git/ref/heads/{encoded}"), "{name}");
        }
    }

    #[test]
    fn every_kind_of_name_is_encoded_where_it_goes_in() {
        let p = Path::repo("o/r").then("/issues").num(7).then("/labels").seg("needs work/ok#1");
        assert_eq!(p.as_str(), "/repos/o/r/issues/7/labels/needs%20work%2Fok%231");
        let q = Path::repo("o/r").then("/pulls").query("state", "open").query("base", "a&b=c#d").query_num("page", 2);
        assert_eq!(q.as_str(), "/repos/o/r/pulls?state=open&base=a%26b%3Dc%23d&page=2");
        // An account or a repository is not a way out of its place either.
        assert_eq!(Path::repo("o#/r?").as_str(), "/repos/o%23/r%3F");
        assert_eq!(Path::org("a/b").then("/rulesets").num(3).as_str(), "/orgs/a%2Fb/rulesets/3");
        assert_eq!(Path::lit("/user").as_str(), "/user");
    }

    #[test]
    fn a_segment_that_is_nothing_or_dots_is_never_written_as_one_a_client_could_fold_away() {
        let blobs = || Path::repo("o/r").then("/git/blobs");
        assert_eq!(blobs().seg("..").as_str(), "/repos/o/r/git/blobs/%2E%2E");
        assert_eq!(blobs().seg(".").as_str(), "/repos/o/r/git/blobs/%2E");
        assert_eq!(blobs().seg("").as_str(), "/repos/o/r/git/blobs/%00");
        // Names that only contain dots, or begin with them, are names.
        assert_eq!(blobs().seg("...").as_str(), "/repos/o/r/git/blobs/...");
        assert_eq!(blobs().seg("a..b").as_str(), "/repos/o/r/git/blobs/a..b");
        // The account and the repository are segments too.
        assert_eq!(Path::repo("../x").as_str(), "/repos/%2E%2E/x");
        assert_eq!(Path::repo("o/..").as_str(), "/repos/o/%2E%2E");
        assert_eq!(Path::org("..").then("/rulesets").as_str(), "/orgs/%2E%2E/rulesets");
        // What a client does with them: the path it sends is the path that was built.
        for p in [blobs().seg(".."), blobs().seg("."), blobs().seg(""), Path::repo("../x")] {
            let uri: queue_http::Uri = format!("https://api.github.com{p}").parse().unwrap();
            assert_eq!(uri.path(), p.as_str());
            assert!(!uri.path().split('/').skip(1).any(|s| s.is_empty() || s == "." || s == ".."), "{p}");
        }
    }

    #[test]
    fn the_http_client_reads_what_was_built_as_the_path_that_was_meant() {
        for (name, _) in NAMES {
            let path = ref_url("o/r", Ref::Write, name).unwrap();
            let uri: queue_http::Uri = format!("https://api.github.com{path}").parse().unwrap();
            assert_eq!((uri.path(), uri.query()), (path.as_str(), None), "{name}");
        }
        // And written as it is, `#` ends the path: the request would go to `main`.
        let raw: Result<queue_http::Uri, _> = "https://api.github.com/repos/o/r/git/refs/heads/main#x".parse();
        assert!(raw.map_or(true, |u| u.path() != "/repos/o/r/git/refs/heads/main#x"));
    }

    #[test]
    fn a_name_no_branch_can_have_is_refused_instead_of_written() {
        for bad in ["", "/", "a//b", "../x", "a/./b", "x/..", "a\nb", "a\u{0}b", "a\u{7f}"] {
            assert!(ref_url("o/r", Ref::Write, bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn a_name_no_branch_can_have_is_read_as_one_encoded_segment() {
        assert_eq!(Path::repo("o/r").then("/rules/branches").branch_or_encoded("../x").as_str(), "/repos/o/r/rules/branches/%2E%2E%2Fx");
        assert_eq!(Path::repo("o/r").then("/rules/branches").branch_or_encoded("..").as_str(), "/repos/o/r/rules/branches/%2E%2E", "no dot segment is left for a server to fold");
        assert_eq!(Path::repo("o/r").then("/rules/branches").branch_or_encoded("feature/a#b").as_str(), "/repos/o/r/rules/branches/feature/a%23b");
    }

    #[test]
    fn a_term_of_a_search_is_quoted_and_a_name_that_cannot_be_one_is_refused() {
        assert_eq!(search_term("ready-to-merge").unwrap(), "\"ready-to-merge\"");
        assert_eq!(search_term("a\"b\\c").unwrap(), "\"a\\\"b\\\\c\"");
        assert!(search_term("").is_err() && search_term("a\nb").is_err());
        assert_eq!(search_account("my-org_1.x").unwrap(), "my-org_1.x");
        for bad in ["", "a b", "a\" label:x", "a/b", "a:b"] {
            assert!(search_account(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn a_branch_is_the_base_however_it_is_written() {
        for same in [("main", "main"), ("Main", "main"), (" main", "main"), ("refs/heads/main", "main"), ("heads/main", "main"), ("main/", "main"), ("./main", "main"), ("main\u{200b}", "main"), ("ma\u{200d}in", "main"), ("main\u{61c}", "main"), ("ma\u{ad}in", "main"), ("main\u{e0041}", "main"), ("main\u{2028}", "main"), ("refs/heads/refs/heads/Main", "main")] {
            assert!(same_branch(same.0, same.1), "{same:?}");
        }
        for other in [("main2", "main"), ("maint", "main"), ("feature/main", "main"), ("", "main"), ("main", "")] {
            assert!(!same_branch(other.0, other.1), "{other:?}");
        }
    }

    #[test]
    fn the_branches_the_queue_builds_on_are_known_under_any_spelling() {
        for own in ["merge-queue/build/main", "Merge-Queue/Test/main", "refs/heads/merge-queue/build/release", "merge-queue/anything", "custom-build", "heads/custom-test/", "custom-build-probe", "./custom-build"] {
            assert!(is_queue_branch(own, "custom-build", "custom-test"), "{own}");
        }
        for other in ["main", "feature/merge-queue", "merge-queues/x", "custom-builds", "my-merge-queue/build/main"] {
            assert!(!is_queue_branch(other, "custom-build", "custom-test"), "{other}");
        }
    }
}
