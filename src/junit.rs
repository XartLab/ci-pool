//! Reads the test results a job leaves behind: JUnit XML, as written by cargo-nextest, pytest,
//! Maven surefire, Gradle, jest-junit and the like.
//!
//! Hand-written (no XML crate is in the dependency tree, and only element names and attributes
//! matter here). Every refusal is a value with a reason, never a panic: a file cut short by a
//! killed job, a file that is not XML, one that is too large, or one nested too deep.
//!
//! `parse` is a pure function of the bytes; `scan` walks a checkout (`scan_with` also the build
//! directories a job kept outside it) with fixed bounds and does not follow links.

use std::fmt;
use std::fs;
use std::path::Path;
use std::time::SystemTime;

/// Largest file read: a bigger one is refused, not cut.
pub const MAX_FILE: u64 = 16 * 1024 * 1024;
const MAX_DEPTH: usize = 64;
const MAX_FILES: usize = 200;
const MAX_TOTAL: u64 = 64 * 1024 * 1024;
const MAX_VISITS: usize = 20_000;
const MAX_WALK_DEPTH: usize = 10;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    Passed,
    Failed,
    Skipped,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Case {
    /// `classname::name`, or `name` alone when the file gives no class.
    pub id: String,
    pub secs: f64,
    pub status: Status,
    /// Reruns the test runner itself did and reported (`flakyFailure`, `rerunFailure`): a case
    /// that is `Passed` with `retries > 0` failed at least once on the same commit.
    pub retries: u32,
    /// The `file` attribute of the test case, when the report has one (cut to 200 characters).
    pub file: String,
    /// The `message` attribute of its first `failure` or `error`, else the text of its body, else its `type` (control characters dropped, cut
    /// to `MAX_MESSAGE` characters): what the report says went wrong; empty for a case that did not fail.
    pub msg: String,
}

/// Characters of a failure's message kept.
pub const MAX_MESSAGE: usize = 2000;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Refusal {
    NotJunit,
    Empty,
    TooLarge(u64),
    Truncated,
    TooDeep,
    Malformed(String),
}

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Refusal::NotJunit => write!(f, "not a JUnit file"),
            Refusal::Empty => write!(f, "empty file"),
            Refusal::TooLarge(n) => write!(f, "{} MB is over the {} MB limit", n / 1_048_576, MAX_FILE / 1_048_576),
            Refusal::Truncated => write!(f, "the file ends inside an element (cut short)"),
            Refusal::TooDeep => write!(f, "elements nested more than {MAX_DEPTH} deep"),
            Refusal::Malformed(m) => write!(f, "malformed XML: {m}"),
        }
    }
}

enum Tok {
    Open { name: String, attrs: Vec<(String, String)>, empty: bool },
    Close(String),
}

struct Lexer<'a> {
    b: &'a [u8],
    i: usize,
    /// Where the tag last returned began.
    tag_start: usize,
}

impl<'a> Lexer<'a> {
    fn find(&self, pat: &[u8]) -> Option<usize> {
        self.b[self.i..].windows(pat.len()).position(|w| w == pat).map(|p| self.i + p)
    }

    /// The next element tag; text between tags is skipped. `Ok(None)` at a clean end.
    fn next(&mut self) -> Result<Option<Tok>, Refusal> {
        loop {
            let Some(rel) = self.b[self.i..].iter().position(|&c| c == b'<') else {
                self.i = self.b.len();
                return Ok(None);
            };
            self.i += rel;
            self.tag_start = self.i;
            let rest = &self.b[self.i..];
            if rest.starts_with(b"<!--") {
                self.i = self.find(b"-->").ok_or(Refusal::Truncated)? + 3;
            } else if rest.starts_with(b"<![CDATA[") {
                self.i = self.find(b"]]>").ok_or(Refusal::Truncated)? + 3;
            } else if rest.starts_with(b"<?") {
                self.i = self.find(b"?>").ok_or(Refusal::Truncated)? + 2;
            } else if rest.starts_with(b"<!") {
                // A doctype: skipped as far as its closing bracket, entities are never expanded.
                let mut depth = 0i32;
                let mut j = self.i;
                loop {
                    let Some(&c) = self.b.get(j) else { return Err(Refusal::Truncated) };
                    match c {
                        b'<' => depth += 1,
                        b'>' => {
                            depth -= 1;
                            if depth == 0 {
                                break;
                            }
                        }
                        _ => {}
                    }
                    j += 1;
                }
                self.i = j + 1;
            } else if rest.starts_with(b"</") {
                let end = self.find(b">").ok_or(Refusal::Truncated)?;
                let name = String::from_utf8_lossy(&self.b[self.i + 2..end]).trim().to_string();
                self.i = end + 1;
                if name.is_empty() {
                    return Err(Refusal::Malformed("empty end tag".into()));
                }
                return Ok(Some(Tok::Close(name)));
            } else {
                return self.open().map(Some);
            }
        }
    }

    fn open(&mut self) -> Result<Tok, Refusal> {
        let b = self.b;
        let mut j = self.i + 1;
        let start = j;
        while j < b.len() && !b[j].is_ascii_whitespace() && b[j] != b'>' && b[j] != b'/' {
            j += 1;
        }
        if j == start {
            return Err(Refusal::Malformed("a '<' that starts no element".into()));
        }
        let name = String::from_utf8_lossy(&b[start..j]).to_string();
        let mut attrs = Vec::new();
        loop {
            while j < b.len() && b[j].is_ascii_whitespace() {
                j += 1;
            }
            match b.get(j) {
                None => return Err(Refusal::Truncated),
                Some(b'>') => {
                    self.i = j + 1;
                    return Ok(Tok::Open { name, attrs, empty: false });
                }
                Some(b'/') => {
                    if b.get(j + 1).is_none() {
                        return Err(Refusal::Truncated);
                    }
                    if b[j + 1] != b'>' {
                        return Err(Refusal::Malformed(format!("stray '/' in <{name}>")));
                    }
                    self.i = j + 2;
                    return Ok(Tok::Open { name, attrs, empty: true });
                }
                Some(_) => {}
            }
            let ks = j;
            while j < b.len() && !b[j].is_ascii_whitespace() && b[j] != b'=' && b[j] != b'>' && b[j] != b'/' {
                j += 1;
            }
            let key = String::from_utf8_lossy(&b[ks..j]).to_string();
            while j < b.len() && b[j].is_ascii_whitespace() {
                j += 1;
            }
            if b.get(j) != Some(&b'=') {
                if j >= b.len() {
                    return Err(Refusal::Truncated);
                }
                return Err(Refusal::Malformed(format!("attribute '{key}' of <{name}> has no value")));
            }
            j += 1;
            while j < b.len() && b[j].is_ascii_whitespace() {
                j += 1;
            }
            let Some(&q) = b.get(j) else { return Err(Refusal::Truncated) };
            if q != b'"' && q != b'\'' {
                return Err(Refusal::Malformed(format!("attribute '{key}' of <{name}> is not quoted")));
            }
            let vs = j + 1;
            let Some(len) = b[vs..].iter().position(|&c| c == q) else { return Err(Refusal::Truncated) };
            attrs.push((key, unescape(&String::from_utf8_lossy(&b[vs..vs + len]))));
            j = vs + len + 1;
        }
    }
}

/// The five predefined entities and numeric references; anything else is left as written.
fn unescape(s: &str) -> String {
    if !s.contains('&') {
        return s.to_string();
    }
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(p) = rest.find('&') {
        out.push_str(&rest[..p]);
        rest = &rest[p..];
        let Some(semi) = rest.find(';').filter(|&e| e <= 10) else {
            out.push('&');
            rest = &rest[1..];
            continue;
        };
        let ent = &rest[1..semi];
        let ch = match ent {
            "lt" => Some('<'),
            "gt" => Some('>'),
            "amp" => Some('&'),
            "quot" => Some('"'),
            "apos" => Some('\''),
            _ => ent
                .strip_prefix("#x")
                .and_then(|h| u32::from_str_radix(h, 16).ok())
                .or_else(|| ent.strip_prefix('#').and_then(|d| d.parse().ok()))
                .and_then(char::from_u32),
        };
        match ch {
            Some(c) => out.push(c),
            None => out.push_str(&rest[..=semi]),
        }
        rest = &rest[semi + 1..];
    }
    out.push_str(rest);
    out
}

/// The text of a failure's body (character data and CDATA, entities read, control characters
/// dropped, trimmed, cut to `MAX_MESSAGE` characters): what a report says when it has no `message`.
fn body_text(raw: &[u8]) -> String {
    let (mut out, mut at) = (String::new(), 0);
    while at < raw.len() {
        let rest = &raw[at..];
        let (chunk, step, literal) = if rest.starts_with(b"<![CDATA[") {
            let end = rest.windows(3).position(|w| w == b"]]>").unwrap_or(rest.len());
            (&rest[9.min(end)..end], (end + 3).min(rest.len()), true)
        } else if rest.starts_with(b"<!--") {
            (&rest[..0], rest.windows(3).position(|w| w == b"-->").map_or(rest.len(), |p| p + 3), true)
        } else {
            let end = rest.iter().skip(1).position(|&c| c == b'<').map_or(rest.len(), |p| p + 1);
            (&rest[..end], end, false)
        };
        let text = String::from_utf8_lossy(chunk);
        out.push_str(&if literal { text.into_owned() } else { unescape(&text) });
        at += step;
    }
    out.trim().chars().filter(|c| !c.is_control() || *c == '\n').take(MAX_MESSAGE).collect()
}

fn attr<'a>(attrs: &'a [(String, String)], key: &str) -> &'a str {
    attrs.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str()).unwrap_or("")
}

struct Building {
    id: String,
    secs: f64,
    status: Status,
    retries: u32,
    file: String,
    msg: String,
    /// Where the body of the first `failure` or `error` begins, when it said nothing in `message`.
    body_at: Option<usize>,
}

fn finish(b: Building, out: &mut Vec<Case>) {
    out.push(Case { id: b.id, secs: b.secs, status: b.status, retries: b.retries, file: b.file, msg: b.msg });
}

/// The test cases of one JUnit document. A name an empty pair of parentheses ends (`works()`, as
/// JUnit 5 reports methods through one build tool and not through another) is read without them,
/// so moving a project between Maven, Gradle and the like keeps its tests' history. Shapes read: `testsuites > testsuite > testcase`, a
/// single `testsuite` root, suites nested in suites; `failure` and `error` make a case failed,
/// `skipped` makes it skipped; `flakyFailure`, `flakyError`, `rerunFailure` and `rerunError`
/// count as reruns (cargo-nextest and surefire write them for a test that passed on a retry).
#[cfg(test)]
pub fn parse(bytes: &[u8]) -> Result<Vec<Case>, Refusal> {
    parse_doc(bytes).map(|d| d.0)
}

/// The property of a report that names the job in the history (`<property name="ci-pool.job"
/// value="...">`): the first one in the document.
pub const JOB_PROPERTY: &str = "ci-pool.job";

/// `parse`, and the value of the `ci-pool.job` property (control characters dropped, at most 64
/// characters; "" when the report has none).
pub fn parse_doc(bytes: &[u8]) -> Result<(Vec<Case>, String), Refusal> {
    if bytes.len() as u64 > MAX_FILE {
        return Err(Refusal::TooLarge(bytes.len() as u64));
    }
    let bytes = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF][..]).unwrap_or(bytes);
    if bytes.iter().all(|c| c.is_ascii_whitespace()) {
        return Err(Refusal::Empty);
    }
    let mut lx = Lexer { b: bytes, i: 0, tag_start: 0 };
    let mut stack: Vec<String> = Vec::new();
    let mut cases = Vec::new();
    let mut job = String::new();
    let mut cur: Option<Building> = None;
    let mut root_seen = false;
    while let Some(tok) = lx.next()? {
        match tok {
            Tok::Open { name, attrs, empty } => {
                if stack.is_empty() {
                    if root_seen {
                        return Err(Refusal::Malformed("a second root element".into()));
                    }
                    root_seen = true;
                    if name != "testsuites" && name != "testsuite" {
                        return Err(Refusal::NotJunit);
                    }
                }
                if name == "property" && job.is_empty() && attr(&attrs, "name") == JOB_PROPERTY {
                    job = attr(&attrs, "value").chars().filter(|c| !c.is_control()).take(64).collect();
                }
                if name == "testcase" {
                    let (class, n) = (attr(&attrs, "classname"), attr(&attrs, "name"));
                    let n = n.strip_suffix("()").filter(|m| !m.is_empty()).unwrap_or(n);
                    let id = if class.is_empty() { n.to_string() } else { format!("{class}::{n}") };
                    let secs = attr(&attrs, "time").trim().parse::<f64>().ok().filter(|t| t.is_finite() && *t >= 0.0).unwrap_or(0.0);
                    let file = attr(&attrs, "file").chars().take(200).collect();
                    let b = Building { id, secs, status: Status::Passed, retries: 0, file, msg: String::new(), body_at: None };
                    if empty {
                        finish(b, &mut cases);
                    } else {
                        cur = Some(b);
                    }
                } else if let Some(b) = cur.as_mut().filter(|_| stack.last().map(|s| s == "testcase").unwrap_or(false)) {
                    match name.as_str() {
                        "failure" | "error" => {
                            if b.status != Status::Failed {
                                let said = attr(&attrs, "message");
                                b.body_at = Some(lx.i).filter(|_| said.is_empty() && !empty);
                                b.msg = (if said.is_empty() { attr(&attrs, "type") } else { said }).chars().filter(|c| !c.is_control() || *c == '\n').take(MAX_MESSAGE).collect();
                            }
                            b.status = Status::Failed;
                        }
                        "skipped" if b.status == Status::Passed => b.status = Status::Skipped,
                        "flakyFailure" | "flakyError" | "rerunFailure" | "rerunError" => b.retries += 1,
                        _ => {}
                    }
                }
                if !empty {
                    if stack.len() >= MAX_DEPTH {
                        return Err(Refusal::TooDeep);
                    }
                    stack.push(name);
                }
            }
            Tok::Close(name) => match stack.pop() {
                Some(open) if open == name && (name == "failure" || name == "error") => {
                    if let Some(b) = cur.as_mut() {
                        if let Some(from) = b.body_at.take() {
                            let said = body_text(&bytes[from..lx.tag_start]);
                            if !said.is_empty() {
                                b.msg = said;
                            }
                        }
                    }
                }
                None => return Err(Refusal::Malformed(format!("</{name}> closes nothing"))),
                Some(open) if open != name => return Err(Refusal::Malformed(format!("<{open}> is closed by </{name}>"))),
                Some(_) => {
                    if name == "testcase" {
                        if let Some(b) = cur.take() {
                            finish(b, &mut cases);
                        }
                    }
                }
            },
        }
    }
    if !root_seen {
        return Err(Refusal::NotJunit);
    }
    if !stack.is_empty() {
        return Err(Refusal::Truncated);
    }
    Ok((cases, job))
}

/// What a walk over a checkout found.
#[derive(Debug, Default)]
pub struct Scan {
    pub cases: Vec<Case>,
    /// Candidates charged against the file limit, including non-suite XML.
    pub files: usize,
    /// Files or directories that could not be read or parsed, with the reason.
    pub refused: Vec<(String, String)>,
    /// Discovery was incomplete: a bound was hit or a report was left unread.
    pub cut: bool,
    /// XML files that open like a JUnit report but lie where nothing reads them: at most `MAX_UNREAD`.
    pub unread: Vec<String>,
    /// The job's name in the history as a report says it (`JOB_PROPERTY`), the first one found.
    pub job: String,
}

pub const MAX_UNREAD: usize = 5;
/// Files whose first bytes are looked at for `<testsuite` when their name and place say nothing.
const MAX_PEEKS: usize = 200;
const PEEK_BYTES: usize = 2048;

/// Directories that hold build output; only their result folders are entered.
const HEAVY: [&str; 2] = ["target", "build"];
const RESULT_DIRS: [&str; 7] = ["nextest", "surefire-reports", "failsafe-reports", "test-results", "test-reports", "reports", "junit"];
const SKIP: [&str; 4] = ["node_modules", ".git", ".venv", "venv"];

fn looks_like_results(path_in_root: &str, file: &str) -> bool {
    let f = file.to_ascii_lowercase();
    if !f.ends_with(".xml") {
        return false;
    }
    let p = path_in_root.to_ascii_lowercase();
    f.starts_with("test-") || f.contains("junit") || f.contains("nextest") || f.contains("test-result") || f.contains("testresult") || RESULT_DIRS.iter().any(|d| p.split('/').any(|seg| seg == *d))
}

/// Walks `root` for JUnit files (by name or folder) and reads them. Links are not followed and
/// only regular files are opened; file count, bytes, entries visited and depth are bounded.
#[cfg(test)]
pub fn scan(root: &Path) -> Scan {
    scan_with(root, &[], SystemTime::UNIX_EPOCH)
}

/// `scan` of a checkout, and of build directories kept outside it (the directory a job was given
/// as `CARGO_TARGET_DIR`: nextest writes its report to `<dir>/nextest/<profile>/junit.xml`).
/// A build directory is `HEAVY` throughout: only its result folders are entered, never the
/// gigabytes of build output beside them. It lives from job to job, so a file in it counts only
/// when it was written at or after `since` (the start of this job); one an earlier job left is
/// not this job's result. The bounds are shared by every directory walked.
#[cfg(test)]
pub fn scan_with(root: &Path, build_dirs: &[&Path], since: SystemTime) -> Scan {
    scan_globs(root, build_dirs, since, &[])
}

/// `scan_with`, and also the files and folders `globs` name (`[tests] result_paths`).
pub fn scan_globs(root: &Path, build_dirs: &[&Path], since: SystemTime, globs: &[String]) -> Scan {
    // The host and repository each validate their own list. Walk their entire union once.
    Walk { globs, ..Walk::default() }.scan(root, build_dirs, since)
}

#[derive(Default)]
struct Walk<'a> {
    s: Scan,
    visits: usize,
    bytes: u64,
    peeks: usize,
    globs: &'a [String],
}

impl Walk<'_> {
    fn scan(mut self, root: &Path, build_dirs: &[&Path], since: SystemTime) -> Scan {
        let roots = std::iter::once((root, "", None)).chain(build_dirs.iter().map(|d| (*d, "$CARGO_TARGET_DIR/", Some(since))));
        for (dir, label, start) in roots {
            match self.dir(dir, label, start) {
                Ok(true) => {}
                Ok(false) => {
                    self.s.cut = true;
                    break;
                }
                Err(e) => self.s.refused.push((format!("{label}."), e.to_string())),
            }
        }
        self.s.cut |= !self.s.unread.is_empty();
        self.s
    }

    /// False stops all roots when the shared visit, file or byte budget runs out.
    fn dir(&mut self, root: &Path, label: &str, since: Option<SystemTime>) -> std::io::Result<bool> {
        let mut stack = vec![(root.to_path_buf(), String::new(), 0usize)];
        while let Some((dir, rel, depth)) = stack.pop() {
            let mut rd = match fs::read_dir(&dir) {
                Err(e) if since.is_some() && depth == 0 && e.kind() == std::io::ErrorKind::NotFound => continue,
                other => other?,
            };
            // Bound the allocation before sorting, even in a single enormous directory.
            let mut entries = rd.by_ref().take(MAX_VISITS - self.visits).collect::<std::io::Result<Vec<_>>>()?;
            self.visits += entries.len();
            let overflow = rd.next().transpose()?.is_some();
            entries.sort_by_key(|e| e.file_name());
            for e in entries {
                let ft = e.file_type()?;
                let name = e.file_name().to_string_lossy().to_string();
                let here = if rel.is_empty() { name.clone() } else { format!("{rel}/{name}") };
                if ft.is_dir() {
                    if SKIP.contains(&name.as_str()) {
                        continue;
                    }
                    let parent_heavy = if rel.is_empty() { since.is_some() } else { rel.rsplit('/').next().is_some_and(|p| HEAVY.contains(&p)) };
                    if parent_heavy && !RESULT_DIRS.contains(&name.as_str()) && !self.globs.iter().any(|g| glob_enters(g, &here)) {
                        continue;
                    }
                    if depth == MAX_WALK_DEPTH {
                        self.s.cut = true;
                    } else {
                        stack.push((e.path(), here, depth + 1));
                    }
                } else if looks_like_results(&here, &name) || self.globs.iter().any(|g| glob_match(g, &here)) {
                    match self.report(&e, since) {
                        Ok(true) => {}
                        Ok(false) => return Ok(false),
                        Err(reason) => self.s.refused.push((format!("{label}{here}"), reason)),
                    }
                } else if ft.is_file() && name.to_ascii_lowercase().ends_with(".xml") && label.is_empty() && self.s.unread.len() < MAX_UNREAD {
                    if self.peeks == MAX_PEEKS {
                        self.s.cut = true;
                        continue;
                    }
                    self.peeks += 1;
                    match opens_like_junit(&e.path()) {
                        Ok(true) => self.s.unread.push(here),
                        Ok(false) => {}
                        Err(err) => self.s.refused.push((here, err.to_string())),
                    }
                }
            }
            if overflow {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// Charge every current candidate before parsing, whatever its root element turns out to be.
    fn report(&mut self, entry: &fs::DirEntry, since: Option<SystemTime>) -> Result<bool, String> {
        let md = entry.metadata().map_err(|e| e.to_string())?;
        if !md.is_file() {
            return Err("not a regular file".into());
        }
        if let Some(start) = since {
            if md.modified().map_err(|e| e.to_string())? < start {
                return Ok(true);
            }
        }
        if self.s.files == MAX_FILES {
            return Ok(false);
        }
        self.s.files += 1;
        if md.len() > MAX_FILE {
            return Err(Refusal::TooLarge(md.len()).to_string());
        }
        let remaining = MAX_TOTAL - self.bytes;
        if md.len() > remaining {
            return Ok(false);
        }
        // Enforce both limits on the opened file too, in case it grew since metadata().
        let data = crate::util::read_regular(&entry.path(), MAX_FILE.min(remaining))?;
        self.bytes += data.len() as u64;
        match parse_doc(&data) {
            Ok((cases, job)) => {
                self.s.cases.extend(cases);
                if self.s.job.is_empty() {
                    self.s.job = job;
                }
            }
            Err(Refusal::NotJunit) => {}
            Err(r) => return Err(r.to_string()),
        }
        Ok(true)
    }
}

/// Whether the first bytes of a file say it is a JUnit report.
fn opens_like_junit(path: &Path) -> std::io::Result<bool> {
    use std::io::Read;
    let mut buf = [0u8; PEEK_BYTES];
    let n = fs::File::open(path)?.read(&mut buf)?;
    let head = String::from_utf8_lossy(&buf[..n]);
    Ok(head.contains("<testsuite"))
}

/// `*` (inside one path part) and `**` (any number of parts, also none) against a path from the
/// checkout. A glob naming a folder matches every file below it.
pub fn glob_match(glob: &str, path: &str) -> bool {
    // One backtrack point (the last star) is enough for a match with stars: the cost is the
    // product of the two lengths, however many stars there are.
    fn star_match<G, S>(g: &[G], s: &[S], is_star: impl Fn(&G) -> bool, eq: impl Fn(&G, &S) -> bool) -> bool {
        let (mut i, mut j, mut star, mut mark) = (0, 0, None, 0);
        while j < s.len() {
            if i < g.len() && is_star(&g[i]) {
                star = Some(i);
                mark = j;
                i += 1;
            } else if i < g.len() && eq(&g[i], &s[j]) {
                i += 1;
                j += 1;
            } else if let Some(st) = star {
                i = st + 1;
                mark += 1;
                j = mark;
            } else {
                return false;
            }
        }
        g[i..].iter().all(is_star)
    }
    fn wild(g: &str, s: &str) -> bool {
        star_match(g.as_bytes(), s.as_bytes(), |c| *c == b'*', |a, b| a == b)
    }
    let mut g: Vec<&str> = glob.trim_end_matches('/').split('/').collect();
    let p: Vec<&str> = path.split('/').collect();
    if p.len() > MAX_WALK_DEPTH + 2 {
        return false;
    }
    // A glob that ends before the path does names a folder: it matches what is below it.
    if g.last() != Some(&"**") {
        g.push("**");
    }
    star_match(&g, &p, |x| *x == "**", |a, b| wild(a, b))
}

/// Whether going into folder `dir` can lead to something `glob` names (so it is not skipped as
/// build output).
fn glob_enters(glob: &str, dir: &str) -> bool {
    // Once the fixed prefix matches, ** can absorb any remaining directory components.
    glob.trim_end_matches('/').split('/').take_while(|part| *part != "**").zip(dir.split('/')).all(|(part, name)| glob_match(part, name))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ids(c: &[Case], st: Status) -> Vec<&str> {
        c.iter().filter(|c| c.status == st).map(|c| c.id.as_str()).collect()
    }

    #[test]
    fn a_testcase_file_attribute_is_kept_bounded() {
        let long = "p".repeat(500);
        let xml = format!(r#"<testsuite><testcase classname="a.B" name="x" file="tests/test_a.py"><failure/></testcase><testcase classname="a.B" name="y" file="{long}"/></testsuite>"#);
        let c = parse(xml.as_bytes()).unwrap();
        assert_eq!(c[0].file, "tests/test_a.py");
        assert!(c[1].file.len() <= 200);
    }

    #[test]
    fn globs_name_folders_and_files_with_stars_and_a_double_star_for_depth() {
        assert!(glob_match("out/*.xml", "out/a.xml") && !glob_match("out/*.xml", "out/x/a.xml"));
        assert!(glob_match("out/**/*.xml", "out/x/y/a.xml") && glob_match("out/**/*.xml", "out/a.xml"));
        assert!(glob_match("reports", "reports/a/b.xml"), "a folder matches what is below it");
        assert!(!glob_match("reports", "other/a.xml"));
        let (many, deep) = ("*a".repeat(20) + "b", format!("{}/{}", "a".repeat(40), "a".repeat(40)));
        assert!(!glob_match(&many, &deep), "a pattern of many stars does not take exponential time");
        assert!(!glob_match(&format!("{}x", "**/".repeat(10)), &"a/".repeat(20)));
        assert!(glob_enters("build/out/**/*.xml", "build") && glob_enters("build/out/**/*.xml", "build/out") && !glob_enters("build/out/**/*.xml", "src"));
    }

    #[test]
    fn a_report_in_a_folder_the_guess_does_not_look_in_is_read_when_named_and_said_when_not() {
        let d = tmp("globs");
        std::fs::create_dir_all(d.join("weird/place")).unwrap();
        std::fs::write(d.join("weird/place/out.xml"), r#"<testsuite><testcase classname="a.B" name="x"/></testsuite>"#).unwrap();
        let before = SystemTime::now() - std::time::Duration::from_secs(3600);
        let none = scan_globs(&d, &[], before, &[]);
        assert!(none.cases.is_empty(), "not where the pool looks");
        assert_eq!(none.unread.len(), 1, "but it looks like a report: it is said");
        assert!(none.unread[0].ends_with("out.xml"));
        let named = scan_globs(&d, &[], before, &["weird/**/*.xml".to_string()]);
        assert_eq!((named.cases.len(), named.unread.len()), (1, 0));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_report_names_its_job_with_the_ci_pool_job_property_the_first_one_counts() {
        let xml = r#"<testsuites><testsuite name="a"><properties><property name="other" value="x"/><property name="ci-pool.job" value="unit-{matrix}"/></properties><testcase name="t"/></testsuite><testsuite name="b"><properties><property name="ci-pool.job" value="later"/></properties></testsuite></testsuites>"#;
        assert_eq!(parse_doc(xml.as_bytes()).unwrap().1, "unit-{matrix}");
        assert_eq!(parse_doc(br#"<testsuite><testcase name="t"/></testsuite>"#).unwrap().1, "");
    }

    #[test]
    fn the_first_failure_message_is_kept_cut_and_clean_and_a_pass_has_none() {
        let long = "m".repeat(5000);
        let xml = format!(r#"<testsuite><testcase classname="a" name="one"><failure message="x &lt; y&#10;line2">t</failure><failure message="second"/></testcase><testcase classname="a" name="two"><error type="E"/></testcase><testcase classname="a" name="three"><failure message="{long}"/></testcase><testcase classname="a" name="ok"/><testcase classname="a" name="bell"><failure message="a&#7;b"/></testcase></testsuite>"#);
        let c = parse(xml.as_bytes()).unwrap();
        let msg = |n: &str| c.iter().find(|x| x.id == format!("a::{n}")).unwrap().msg.clone();
        assert_eq!(msg("one"), "x < y\nline2", "the first failure's message, a newline kept");
        assert_eq!(msg("two"), "E", "an error with no message gives its type");
        assert_eq!(msg("three").chars().count(), MAX_MESSAGE);
        assert_eq!(msg("ok"), "");
        assert_eq!(msg("bell"), "ab", "control characters are dropped");
    }

    #[test]
    fn a_failure_with_no_message_gives_the_text_of_its_body() {
        let xml = r#"<testsuite><testcase classname="a" name="one"><failure type="E">  boom &lt;1&gt;
line2  </failure></testcase><testcase classname="a" name="two"><error><![CDATA[a < b]]></error></testcase><testcase classname="a" name="three"><failure message="said">body</failure></testcase><testcase classname="a" name="four"><failure type="T"></failure></testcase></testsuite>"#;
        let cases = parse(xml.as_bytes()).unwrap();
        let msg = |n: &str| cases.iter().find(|c| c.id == format!("a::{n}")).unwrap().msg.clone();
        assert_eq!(msg("one"), "boom <1>\nline2", "the body, trimmed and unescaped, beats the type");
        assert_eq!(msg("two"), "a < b", "a CDATA body is read as written");
        assert_eq!(msg("three"), "said", "a message is not replaced by the body");
        assert_eq!(msg("four"), "T", "an empty body leaves the type");
    }

    #[test]
    fn a_test_keeps_one_identity_whether_the_build_tool_writes_empty_parentheses_after_its_name_or_not() {
        let xml = |n: &str| format!(r#"<testsuite><testcase classname="a.B" name="{n}"/><testcase classname="a.B" name="{n}" time="1"><failure/></testcase></testsuite>"#);
        let c = parse(xml("works()").as_bytes()).unwrap();
        assert_eq!(c.iter().map(|c| c.id.as_str()).collect::<Vec<_>>(), ["a.B::works", "a.B::works"]);
        assert_eq!(c[0].id, parse(xml("works").as_bytes()).unwrap()[0].id, "Gradle's name and Maven's are one test");
        assert_eq!(parse(xml("param(int)[1]").as_bytes()).unwrap()[0].id, "a.B::param(int)[1]", "arguments stay: they tell parameterised cases apart");
        assert_eq!(parse(xml("()").as_bytes()).unwrap()[0].id, "a.B::()", "a name that is only parentheses is left as written");
    }

    #[test]
    fn reads_the_plain_shape_with_failure_error_skipped() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<testsuites><testsuite name="s" tests="4">
 <testcase classname="a.B" name="ok" time="0.5"/>
 <testcase classname="a.B" name="bad" time="1.25"><failure message="x &lt; y">trace</failure></testcase>
 <testcase classname="a.B" name="boom"><error type="E"/></testcase>
 <testcase classname="a.B" name="later"><skipped/></testcase>
</testsuite></testsuites>"#;
        let c = parse(xml.as_bytes()).unwrap();
        assert_eq!(c.len(), 4);
        assert_eq!(ids(&c, Status::Passed), ["a.B::ok"]);
        assert_eq!(ids(&c, Status::Failed), ["a.B::bad", "a.B::boom"]);
        assert_eq!(ids(&c, Status::Skipped), ["a.B::later"]);
        assert_eq!(c[1].secs, 1.25);
    }

    #[test]
    fn nextest_shape_reads_flaky_failure_as_a_pass_after_reruns() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<testsuites name="nextest-run" tests="2" failures="0" errors="0" uuid="u" timestamp="2026-01-01T00:00:00.000+00:00" time="0.1">
    <testsuite name="my-crate::bin/my-bin" tests="2" disabled="0" errors="0" failures="0">
        <testcase name="tests::steady" classname="my-crate::bin/my-bin" timestamp="t" time="0.01"/>
        <testcase name="tests::wobbly" classname="my-crate::bin/my-bin" timestamp="t" time="0.02">
            <flakyFailure timestamp="t" time="0.01" type="test failure with exit code 101"><system-out>x</system-out><system-err>y</system-err></flakyFailure>
            <flakyFailure timestamp="t" time="0.01" type="test failure with exit code 101"/>
        </testcase>
    </testsuite>
</testsuites>"#;
        let c = parse(xml.as_bytes()).unwrap();
        assert_eq!(c[0].id, "my-crate::bin/my-bin::tests::steady");
        assert_eq!((c[1].status, c[1].retries), (Status::Passed, 2));
    }

    #[test]
    fn pytest_shape_single_root_testsuite() {
        let xml = r#"<?xml version="1.0" encoding="utf-8"?><testsuite name="pytest" errors="0" failures="1" skipped="1" tests="3" time="0.2"><testcase classname="tests.test_x" name="test_a" time="0.001"></testcase><testcase classname="tests.test_x" name="test_b[1-2]" time="0.002"><failure message="assert 1 == 2">def test_b(): ...</failure></testcase><testcase classname="tests.test_x" name="test_c" time="0"><skipped type="pytest.skip" message="no">reason</skipped></testcase></testsuite>"#;
        let c = parse(xml.as_bytes()).unwrap();
        assert_eq!(ids(&c, Status::Failed), ["tests.test_x::test_b[1-2]"]);
        assert_eq!(ids(&c, Status::Skipped), ["tests.test_x::test_c"]);
        assert_eq!(c.len(), 3);
    }

    #[test]
    fn nested_suites_and_a_class_less_case() {
        let xml = "<testsuites><testsuite name='o'><testsuite name='i'><testcase name='lone'><failure/></testcase></testsuite></testsuite></testsuites>";
        let c = parse(xml.as_bytes()).unwrap();
        assert_eq!((c[0].id.as_str(), c[0].status), ("lone", Status::Failed));
    }

    #[test]
    fn entities_cdata_comments_and_doctype_are_handled_without_expansion() {
        let xml = "\u{feff}<!DOCTYPE testsuite [<!ENTITY e \"boom\">]><testsuite><!-- <testcase name='no'/> --><testcase name=\"a&amp;b &#65;&#x42; &e;\"><system-out><![CDATA[<testcase name='x'/>]]></system-out></testcase></testsuite>";
        let c = parse(xml.as_bytes()).unwrap();
        assert_eq!(c.len(), 1);
        assert_eq!(c[0].id, "a&b AB &e;");
    }

    #[test]
    fn a_failure_in_system_out_text_or_outside_a_case_does_not_count() {
        let xml = "<testsuite><failure/><testcase name='t'><system-out>&lt;failure/&gt;</system-out></testcase></testsuite>";
        assert_eq!(parse(xml.as_bytes()).unwrap()[0].status, Status::Passed);
    }

    #[test]
    fn refuses_with_a_reason_never_panics() {
        assert_eq!(parse(b"").unwrap_err(), Refusal::Empty);
        assert_eq!(parse(b"  \n").unwrap_err(), Refusal::Empty);
        assert_eq!(parse(b"<html><body/></html>").unwrap_err(), Refusal::NotJunit);
        assert_eq!(parse(b"not xml at all").unwrap_err(), Refusal::NotJunit);
        assert!(matches!(parse(b"<testsuite><testcase name='a'></testsuite>").unwrap_err(), Refusal::Malformed(_)));
        assert!(matches!(parse(b"</testsuite>").unwrap_err(), Refusal::Malformed(_)));
        assert!(matches!(parse(b"<testsuite a=1/>").unwrap_err(), Refusal::Malformed(_)));
        assert!(matches!(parse(b"<testsuite/><testsuite/>").unwrap_err(), Refusal::Malformed(_)));
        let big = vec![b' '; MAX_FILE as usize + 1];
        assert!(matches!(parse(&big).unwrap_err(), Refusal::TooLarge(_)));
        let deep = format!("<testsuites>{}", "<testsuite>".repeat(MAX_DEPTH + 1));
        assert_eq!(parse(deep.as_bytes()).unwrap_err(), Refusal::TooDeep);
    }

    #[test]
    fn every_prefix_of_a_good_file_is_refused_or_read_but_never_panics() {
        let xml = "<?xml version=\"1.0\"?><testsuites><testsuite name=\"s\"><testcase classname=\"a\" name=\"b\" time=\"1\"><failure message=\"m\">t</failure></testcase><!-- c --></testsuite></testsuites>";
        for n in 0..xml.len() {
            let r = parse(&xml.as_bytes()[..n]);
            if n < xml.len() {
                assert!(r.is_err(), "prefix of {n} bytes was accepted");
            }
        }
        assert_eq!(parse(&xml.as_bytes()[..xml.len() - 1]).unwrap_err(), Refusal::Truncated);
        assert!(parse(xml.as_bytes()).is_ok());
    }

    #[test]
    fn scan_finds_results_by_name_or_folder_skips_build_output_and_reports_refusals() {
        let d = std::env::temp_dir().join(format!("cipool-junit-{}-{}", std::process::id(), crate::util::now_ms()));
        let w = |p: &str, c: &str| {
            let f = d.join(p);
            fs::create_dir_all(f.parent().unwrap()).unwrap();
            fs::write(f, c).unwrap();
        };
        let good = "<testsuite><testcase name='a'/></testsuite>";
        w("target/nextest/ci/junit.xml", good);
        w("target/debug/junit.xml", good);
        w("build/test-results/test/TEST-x.xml", good);
        w("build/other/TEST-y.xml", good);
        w("node_modules/p/junit.xml", good);
        w("reports/cut.xml", "<testsuite><testcase name='a'>");
        w("pom.xml", "<project/>");
        w("test-results/notes.xml", "<html/>");
        let s = scan(&d);
        assert_eq!(s.cases.len(), 2, "{s:?}");
        assert_eq!(s.refused.len(), 1);
        assert_eq!(s.refused[0].0, "reports/cut.xml");
        assert!(s.refused[0].1.contains("cut short"));
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn modules_of_a_maven_or_gradle_build_are_each_read() {
        let d = tmp("modules");
        let good = "<testsuite><testcase classname='p.C' name='m'/></testsuite>";
        put(&d, "core/target/surefire-reports/TEST-p.C.xml", good);
        put(&d, "services/api/target/surefire-reports/TEST-p.D.xml", good);
        put(&d, "services/api/target/classes/TEST-not-results.xml", good);
        put(&d, "lib/build/test-results/integrationTest/TEST-p.E.xml", good);
        let s = scan(&d);
        assert_eq!((s.cases.len(), s.files), (3, 3), "{s:?}");
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn a_test_is_its_class_and_name_whatever_tool_wrote_the_file() {
        let c = parse(b"<testsuite><testcase classname='p.C$Inner' name='m(int)[1]'/><testcase name='bare'/></testsuite>").unwrap();
        assert_eq!(c.iter().map(|c| c.id.as_str()).collect::<Vec<_>>(), ["p.C$Inner::m(int)[1]", "bare"]);
    }

    fn tmp(tag: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("cipool-junit-{tag}-{}-{}", std::process::id(), crate::util::now_ms()));
        fs::create_dir_all(&d).unwrap();
        d
    }

    fn put(root: &Path, p: &str, c: &str) {
        let f = root.join(p);
        fs::create_dir_all(f.parent().unwrap()).unwrap();
        fs::write(f, c).unwrap();
    }

    #[test]
    fn repository_globs_after_a_full_host_list_still_find_ordinary_failures() {
        let d = tmp("combined");
        put(&d, "junit.xml", "<testsuite><testcase name='Q'><failure/></testcase></testsuite>");
        put(&d, "custom/out.xml", "<testsuite><testcase name='R'><failure/></testcase></testsuite>");
        let mut globs: Vec<_> = (0..crate::config::MAX_GLOBS).map(|i| format!("host-{i}/*.xml")).collect();
        globs.push("custom/out.xml".into());
        let s = scan_globs(&d, &[], SystemTime::UNIX_EPOCH, &globs);
        fs::remove_dir_all(d).unwrap();
        assert_eq!(ids(&s.cases, Status::Failed), ["Q", "R"], "{s:?}");
        assert!(!s.cut && s.refused.is_empty() && s.unread.is_empty());
    }

    #[test]
    fn a_recursive_glob_reaches_custom_build_output() {
        let d = tmp("recursive");
        put(&d, "build/custom/out.xml", "<testsuite><testcase name='R'><failure/></testcase></testsuite>");
        let s = scan_globs(&d, &[], SystemTime::UNIX_EPOCH, &["**/*.xml".into()]);
        fs::remove_dir_all(d).unwrap();
        assert_eq!(ids(&s.cases, Status::Failed), ["R"]);
        assert!(!s.cut && s.refused.is_empty());
    }

    #[test]
    fn a_known_unread_report_makes_the_scan_incomplete() {
        let d = tmp("partial");
        put(&d, "junit.xml", "<testsuite><testcase name='Q'><failure/></testcase></testsuite>");
        put(&d, "custom/out.xml", "<testsuite><testcase name='R'><failure/></testcase></testsuite>");
        let s = scan(&d);
        fs::remove_dir_all(d).unwrap();
        assert_eq!(s.unread, ["custom/out.xml"]);
        assert!(s.cut);
    }

    #[cfg(windows)]
    #[test]
    fn a_configured_file_that_cannot_be_opened_is_refused() {
        use std::os::windows::fs::OpenOptionsExt;
        let d = tmp("locked");
        put(&d, "custom/out.xml", "<testsuite><testcase name='R'><failure/></testcase></testsuite>");
        let lock = fs::OpenOptions::new().read(true).share_mode(0).open(d.join("custom/out.xml")).unwrap();
        let s = scan_globs(&d, &[], SystemTime::UNIX_EPOCH, &["custom/out.xml".into()]);
        drop(lock);
        fs::remove_dir_all(d).unwrap();
        assert_eq!(s.refused.len(), 1, "{s:?}");
        assert_eq!(s.refused[0].0, "custom/out.xml");
    }

    #[test]
    fn every_candidate_counts_before_parsing_even_non_suite_xml() {
        let d = tmp("candidates");
        for i in 0..MAX_FILES - 1 {
            put(&d, &format!("reports/a{i}.xml"), "<project/>");
        }
        put(&d, "reports/y.xml", "<testsuite><testcase name='last'/></testsuite>");
        let at = scan(&d);
        put(&d, "reports/z.xml", "<testsuite><testcase name='over'/></testsuite>");
        let over = scan(&d);
        fs::remove_dir_all(d).unwrap();
        assert!(!at.cut && at.refused.is_empty());
        assert_eq!(ids(&at.cases, Status::Passed), ["last"]);
        assert!(over.cut);
        assert_eq!(ids(&over.cases, Status::Passed), ["last"]);
    }

    #[test]
    fn file_and_total_bytes_are_checked_before_parsing_the_last_candidate() {
        let d = tmp("bytes");
        let last = "<testsuite><testcase name='last'/></testsuite>";
        let mut remaining = MAX_TOTAL - last.len() as u64;
        while remaining > 0 {
            let name = format!("reports/a{remaining}.xml");
            put(&d, &name, "<project/>");
            let size = remaining.min(MAX_FILE);
            fs::OpenOptions::new().write(true).open(d.join(name)).unwrap().set_len(size).unwrap();
            remaining -= size;
        }
        put(&d, "reports/z.xml", last);
        let at = scan(&d);
        put(&d, "reports/z.xml", &format!("{last} "));
        let over = scan(&d);
        let big = fs::File::create(d.join("junit.xml")).unwrap();
        big.set_len(MAX_FILE + 1).unwrap();
        drop(big);
        let too_large = scan(&d);
        fs::remove_dir_all(d).unwrap();
        assert!(!at.cut && at.refused.is_empty());
        assert_eq!(ids(&at.cases, Status::Passed), ["last"]);
        assert!(over.cut && over.cases.is_empty(), "{over:?}");
        assert_eq!(too_large.refused[0].0, "junit.xml");
    }

    #[test]
    fn directory_depth_and_peek_exhaustion_are_visible() {
        let d = tmp("discovery");
        let deep = "dir/".repeat(MAX_WALK_DEPTH);
        put(&d, &format!("{deep}junit.xml"), "<testsuite><testcase name='last'/></testsuite>");
        for i in 0..MAX_PEEKS {
            put(&d, &format!("a{i}.xml"), "<project/>");
        }
        let at = scan(&d);
        put(&d, "z.xml", "<testsuite/>");
        let peek = scan(&d);
        fs::remove_file(d.join("z.xml")).unwrap();
        put(&d, &format!("{deep}more/junit.xml"), "<testsuite/>");
        let depth = scan(&d);
        fs::remove_dir_all(d).unwrap();
        assert!(!at.cut && at.refused.is_empty());
        assert_eq!(ids(&at.cases, Status::Passed), ["last"]);
        assert!(peek.cut);
        assert!(depth.cut);
    }

    #[test]
    fn the_last_visit_is_allowed_and_another_entry_cuts_discovery() {
        let d = tmp("visits");
        let scan_last = || Walk { visits: MAX_VISITS - 1, ..Walk::default() }.scan(&d, &[], SystemTime::UNIX_EPOCH);
        put(&d, "junit.xml", "<testsuite><testcase name='last'/></testsuite>");
        let at = scan_last();
        put(&d, "junit2.xml", "<testsuite><testcase name='another'/></testsuite>");
        let over = scan_last();
        fs::remove_dir_all(d).unwrap();
        assert!(!at.cut && at.refused.is_empty());
        assert_eq!(ids(&at.cases, Status::Passed), ["last"]);
        assert!(over.cut);
        assert_eq!(over.cases.len(), 1);
    }

    #[test]
    fn a_build_dir_outside_the_checkout_gives_its_result_folders_and_only_files_written_since_the_job_began() {
        let d = tmp("outside");
        let (co, kept) = (d.join("work/repo/repo"), d.join("cache/target/o_r/0"));
        let two = "<testsuites><testsuite><testcase classname='k' name='one'/><testcase classname='k' name='two'><failure/></testcase></testsuite></testsuites>";
        let one = "<testsuite><testcase name='in-tree'/></testsuite>";
        put(&co, "junit.xml", one);
        put(&kept, "nextest/ci/junit.xml", two);
        put(&kept, "nextest/old/junit.xml", two);
        put(&kept, "debug/junit.xml", two);
        put(&kept, "debug/deps/TEST-x.xml", two);
        put(&kept, "release/test-results/junit.xml", two);
        put(&kept, "doc/reports/junit.xml", two);
        put(&kept, "nextest/ci/cut.xml", "<testsuite><testcase name='a'>");
        let began = SystemTime::now() - std::time::Duration::from_secs(3600);
        let stale = fs::OpenOptions::new().write(true).open(kept.join("nextest/old/junit.xml")).unwrap();
        stale.set_modified(began - std::time::Duration::from_secs(3600)).unwrap();
        drop(stale);

        let s = scan_with(&co, &[kept.as_path()], began);
        let mut ids: Vec<&str> = s.cases.iter().map(|c| c.id.as_str()).collect();
        ids.sort();
        assert_eq!(ids, ["in-tree", "k::one", "k::two"], "the checkout, and nextest/ci of the build dir, not its build output or an earlier job's report: {s:?}");
        assert_eq!((s.files, s.cut), (3, false));
        assert_eq!(s.refused.len(), 1);
        assert_eq!(s.refused[0].0, "$CARGO_TARGET_DIR/nextest/ci/cut.xml");

        // Without the build dir only the checkout is read; `scan` does that.
        assert_eq!(scan_with(&co, &[], began).cases.len(), 1);
        assert_eq!(scan(&co).cases.len(), 1);
        // A build dir that is not there is nothing, not an error.
        assert_eq!(scan_with(&co, &[d.join("nope").as_path()], began).cases.len(), 1);
        // Nothing in it was written since a job that began later.
        let later = SystemTime::now() + std::time::Duration::from_secs(3600);
        assert_eq!(scan_with(&co, &[kept.as_path()], later).cases.len(), 1);
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn the_bounds_are_shared_by_the_checkout_and_the_build_dir() {
        let d = tmp("bounds");
        let (co, kept) = (d.join("co"), d.join("kept"));
        let good = "<testsuite><testcase name='a'/></testsuite>";
        for i in 0..MAX_FILES - 50 {
            put(&co, &format!("reports/r{i:03}.xml"), good);
        }
        for i in 0..100 {
            put(&kept, &format!("nextest/ci/j{i:03}.xml"), good);
        }
        // Build output of a size no walk could afford is not entered.
        for i in 0..50 {
            put(&kept, &format!("debug/deps/TEST-{i}.xml"), good);
        }
        let s = scan_with(&co, &[kept.as_path()], SystemTime::UNIX_EPOCH);
        assert_eq!((s.files, s.cut), (MAX_FILES, true), "{} cases", s.cases.len());
        assert_eq!(s.cases.len(), MAX_FILES);
        let _ = fs::remove_dir_all(&d);
    }
}
