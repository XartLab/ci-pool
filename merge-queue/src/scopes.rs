//! Scopes: names for the areas of a repository a pull request touches, and what the queue does
//! with them. No network here: changed files and uploads come in as data, decisions go out.
//!
//! - `Rules::new` compiles the settings (every glob is checked once, a bad one is a config error).
//! - `Rules::detect` turns a pull request's changed files, and what CI uploaded, into `PrScopes`.
//! - `may_join`, `next_pick` decide who may share a batch and in which order a batch is filled
//!   (`may_share_batch` is the pairwise form). With nothing declared they change nothing.
//! - `Meta` is what CI is told about a batch: the pull requests, their scopes, the base.
//!
//! Glob syntax (the doc's, as `*=` in conditions): `*` any run of characters except `/`, `**`
//! any run including `/` (`**/` also matches no directory at all), `?` one character except `/`,
//! `[a-z]` / `[!a-z]` a class, `{js,ts}` alternation (nests), `\` escapes. A `{` or `[` that is
//! not closed is an error, never a pattern that silently matches nothing.
use queue_settings::{Patterns, Scopes};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

use crate::core::Pr;

// ---------------------------------------------------------------- globs

/// The alternatives a pattern with braces stands for, or why it is not a pattern.
pub fn expand_braces(p: &str) -> Result<Vec<String>, String> {
    let cs: Vec<char> = p.chars().collect();
    let (mut depth, mut i, mut open) = (0i32, 0, None);
    while i < cs.len() {
        match cs[i] {
            '\\' => i += 1,
            '[' => i = class_end(&cs, i),
            '{' => {
                if depth == 0 {
                    open = Some(i);
                }
                depth += 1;
            }
            '}' => {
                depth -= 1;
                if depth < 0 {
                    return Err(format!("`{p}`: `}}` without a `{{` before it"));
                }
                if depth == 0 {
                    let o = open.unwrap_or(0);
                    let (head, inner, tail) = (&cs[..o], &cs[o + 1..i], &cs[i + 1..]);
                    let mut out = Vec::new();
                    for alt in split_top(inner) {
                        for rest in expand_braces(&tail.iter().collect::<String>())? {
                            for a in expand_braces(&alt)? {
                                out.push(format!("{}{a}{rest}", head.iter().collect::<String>()));
                            }
                        }
                    }
                    return Ok(out);
                }
            }
            _ => {}
        }
        i += 1;
    }
    if depth > 0 {
        return Err(format!("`{p}`: `{{` is never closed"));
    }
    Ok(vec![p.to_string()])
}

/// Where the `[...]` class that starts at `i` ends (its `]`), or `i` when it is never closed.
fn class_end(cs: &[char], i: usize) -> usize {
    match cs[i + 1..].iter().position(|c| *c == ']') {
        Some(n) if n > 0 => i + 1 + n,
        _ => i,
    }
}

/// Split on commas that are not inside a nested brace.
fn split_top(cs: &[char]) -> Vec<String> {
    let (mut out, mut cur, mut depth, mut i) = (Vec::new(), String::new(), 0, 0);
    while i < cs.len() {
        match cs[i] {
            '\\' if i + 1 < cs.len() => {
                cur.push('\\');
                cur.push(cs[i + 1]);
                i += 1;
            }
            '[' => {
                let e = class_end(cs, i);
                cur.extend(&cs[i..=e.min(cs.len() - 1)]);
                i = e;
            }
            '{' => {
                depth += 1;
                cur.push('{');
            }
            '}' => {
                depth -= 1;
                cur.push('}');
            }
            ',' if depth == 0 => out.push(std::mem::take(&mut cur)),
            c => cur.push(c),
        }
        i += 1;
    }
    out.push(cur);
    out
}

/// A compiled glob: its brace alternatives.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Glob(Vec<Vec<char>>);

impl Glob {
    pub fn new(p: &str) -> Result<Glob, String> {
        let alts = expand_braces(p)?;
        for a in &alts {
            let cs: Vec<char> = a.chars().collect();
            let mut i = 0;
            while i < cs.len() {
                match cs[i] {
                    '\\' => i += 1,
                    '[' => match cs[i + 1..].iter().position(|c| *c == ']') {
                        Some(n) if n > 0 => i += n + 1,
                        _ => return Err(format!("`{p}`: `[` is never closed")),
                    },
                    _ => {}
                }
                i += 1;
            }
        }
        Ok(Glob(alts.iter().map(|a| a.chars().collect()).collect()))
    }
    pub fn matches(&self, path: &str) -> bool {
        let s: Vec<char> = path.chars().collect();
        self.0.iter().any(|p| m(p, &s))
    }
}

fn m(p: &[char], s: &[char]) -> bool {
    let Some(&c) = p.first() else { return s.is_empty() };
    match c {
        '*' if p.get(1) == Some(&'*') => {
            if p.get(2) == Some(&'/') {
                return m(&p[3..], s) || (1..=s.len()).any(|i| s[i - 1] == '/' && m(&p[3..], &s[i..]));
            }
            (0..=s.len()).any(|i| m(&p[2..], &s[i..]))
        }
        '*' => (0..=s.len()).take_while(|i| !s[..*i].contains(&'/')).any(|i| m(&p[1..], &s[i..])),
        '?' => s.first().is_some_and(|x| *x != '/') && m(&p[1..], &s[1..]),
        '[' => {
            let end = p[1..].iter().position(|c| *c == ']').map(|n| n + 1).unwrap_or(p.len() - 1);
            let (neg, set) = match p.get(1) {
                Some('!') | Some('^') => (true, &p[2..end]),
                _ => (false, &p[1..end]),
            };
            let Some(&x) = s.first() else { return false };
            let (mut hit, mut i) = (false, 0);
            while i < set.len() {
                if i + 2 < set.len() && set[i + 1] == '-' {
                    hit |= set[i] <= x && x <= set[i + 2];
                    i += 3;
                } else {
                    hit |= set[i] == x;
                    i += 1;
                }
            }
            hit != neg && x != '/' && m(&p[end + 1..], &s[1..])
        }
        '\\' if p.len() > 1 => s.first() == Some(&p[1]) && m(&p[2..], &s[1..]),
        c => s.first() == Some(&c) && m(&p[1..], &s[1..]),
    }
}

/// A file matches when an include matches it and no exclude does.
#[derive(Clone, Debug, PartialEq, Eq, Default)]
struct Filter {
    include: Vec<Glob>,
    exclude: Vec<Glob>,
}

impl Filter {
    fn new(p: &Patterns, what: &str) -> Result<Filter, String> {
        let one = |l: &[String], k: &str| l.iter().map(|g| Glob::new(g).map_err(|e| format!("{what}.{k}: {e}"))).collect::<Result<Vec<_>, _>>();
        Ok(Filter { include: one(&p.include, "include")?, exclude: one(&p.exclude, "exclude")? })
    }
    fn matches(&self, path: &str) -> bool {
        self.include.iter().any(|g| g.matches(path)) && !self.exclude.iter().any(|g| g.matches(path))
    }
}

// ---------------------------------------------------------------- detection

/// A file a pull request changes; `previous` is where a renamed file came from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChangedFile {
    pub path: String,
    pub previous: Option<String>,
}

/// What CI uploaded for a head commit (`scopes.manual`): extra scopes, and the barrier flag.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
pub struct Upload {
    #[serde(default)]
    pub scopes: Vec<String>,
    #[serde(default)]
    pub all_scopes: bool,
}

pub const NAME_MAX: usize = 1024;
pub const SCOPES_MAX: usize = 10_000;

/// Read an upload and refuse the whole of it when a name breaks a limit (the pull request then
/// keeps what it had). A lone UTF-16 surrogate cannot reach here: the JSON reader refuses it.
pub fn parse_upload(text: &str) -> Result<Upload, String> {
    let u: Upload = serde_json::from_str(text.trim()).map_err(|e| format!("not a scopes upload: {e}"))?;
    if u.scopes.len() > SCOPES_MAX {
        return Err(format!("{} scopes in one upload, at most {SCOPES_MAX}", u.scopes.len()));
    }
    if let Some(n) = u.scopes.iter().find(|n| n.chars().count() > NAME_MAX || n.contains('\0')) {
        return Err(format!("scope name {:?} is over {NAME_MAX} characters or holds a NUL byte", n.chars().take(40).collect::<String>()));
    }
    Ok(u)
}

/// The scopes of one pull request.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrScopes {
    pub names: BTreeSet<String>,
    /// It changes a file that affects every scope.
    pub barrier: bool,
    /// Why the queue cannot use it yet (CI has not uploaded the scopes of this head commit).
    pub waiting: Option<String>,
    /// Why it counts as touching everything, when that is not for a file it changes.
    pub why: Option<String>,
    /// It changes a file no scope's patterns match, and no `outside_scope` names a scope for such
    /// files: CI cannot tell what that file affects, so the batch is told to run everything.
    #[serde(default)]
    pub outside: bool,
}

/// The settings, compiled. `active` false: the queue treats scopes as not there.
#[derive(Clone, Debug)]
pub struct Rules {
    pub active: bool,
    files: Option<Vec<(String, Filter)>>,
    barrier: Filter,
    pub manual: bool,
    /// `manual` with no `files`: the upload is the only source of scopes.
    pub manual_only: bool,
    pub merge_queue_scope: String,
    outside: String,
}

/// What is wrong with the settings, for `check` at config load.
pub fn check(s: &Scopes) -> Result<(), String> {
    Rules::new(s).map(|_| ())
}

impl Rules {
    pub fn new(s: &Scopes) -> Result<Rules, String> {
        let files = match &s.files {
            Some(f) => Some(f.iter().map(|(k, p)| Ok((k.clone(), Filter::new(p, &format!("queue.scopes.files.{k}"))?))).collect::<Result<Vec<_>, String>>()?),
            None => None,
        };
        s.check()?;
        let b = &s.barrier_files;
        Ok(Rules {
            active: s.enabled && (files.is_some() || s.manual),
            files,
            barrier: Filter::new(b, "queue.scopes.barrier_files")?,
            manual: s.enabled && s.manual,
            manual_only: s.files.is_none(),
            merge_queue_scope: s.merge_queue_scope.clone(),
            outside: s.outside_scope.clone(),
        })
    }

    /// The scopes of a pull request from what it changes and what CI uploaded for its head commit.
    /// Each file counts at both its paths, and only that pull request's own files are looked at.
    /// `fork`: the pull request comes from a fork, so whatever it carries is not believed: no
    /// upload is read, none is waited for, and where an upload is the only source it is a barrier.
    pub fn detect(&self, files: &[ChangedFile], upload: Option<&Upload>, fork: bool) -> PrScopes {
        let mut out = PrScopes::default();
        if !self.active {
            return out;
        }
        let paths: Vec<&str> = files.iter().flat_map(|f| std::iter::once(f.path.as_str()).chain(f.previous.as_deref())).collect();
        if let Some(f) = &self.files {
            if f.is_empty() {
                out.names.extend(paths.iter().map(|p| p.rsplit_once('/').map(|d| d.0).unwrap_or(".").to_string()));
            }
            for p in &paths {
                let hits: Vec<&String> = f.iter().filter(|(_, g)| g.matches(p)).map(|(k, _)| k).collect();
                match (hits.is_empty(), self.outside.is_empty(), f.is_empty()) {
                    (true, false, false) => {
                        out.names.insert(self.outside.clone());
                    }
                    (true, true, false) => out.outside = true,
                    _ => out.names.extend(hits.into_iter().cloned()),
                }
            }
            out.barrier = paths.iter().any(|p| self.barrier.matches(p));
        }
        if self.manual && fork {
            if self.manual_only {
                out.barrier = true;
                out.why = Some("a fork's pull request has no uploaded scopes".into());
            }
        } else if self.manual {
            match upload {
                Some(u) => {
                    out.names.extend(u.scopes.iter().cloned());
                    out.barrier |= u.all_scopes;
                }
                None => out.waiting = Some("waiting for the scopes CI uploads for this commit".into()),
            }
        }
        out.names.remove(&self.merge_queue_scope);
        out
    }

    /// A pull request whose files could not be read in full: it counts as touching everything.
    pub fn unreadable(&self, why: &str) -> PrScopes {
        PrScopes { barrier: true, why: Some(why.to_string()), ..Default::default() }
    }
}

// ---------------------------------------------------------------- batching

/// What the batch chooser needs to know: how to batch, and the scopes of each ready pull request.
/// The default (nothing declared) has no entries and changes nothing.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Picture {
    pub by_pr: BTreeMap<u64, PrScopes>,
}

impl Picture {
    fn of(&self, n: u64) -> PrScopes {
        self.by_pr.get(&n).cloned().unwrap_or_default()
    }
}

/// Whether two pull requests may be tested in one batch: a barrier batches only with barriers,
/// and one that waits for its upload with nothing.
pub fn may_share_batch(a: &PrScopes, b: &PrScopes) -> bool {
    a.waiting.is_none() && b.waiting.is_none() && a.barrier == b.barrier
}

/// Whether `p` may join a batch that already holds these pull requests. This is the function
/// the batch chooser calls, and the one a scheduler that tests several batches at once asks.
pub fn may_join(batch: &[&PrScopes], p: &PrScopes) -> bool {
    batch.iter().all(|b| may_share_batch(b, p)) && p.waiting.is_none()
}

/// The share two pull requests have of every scope either names, in thousandths.
pub fn closeness(a: &BTreeSet<String>, b: &BTreeSet<String>) -> u32 {
    let u = a.union(b).count();
    if u == 0 { 1000 } else { (a.intersection(b).count() * 1000 / u) as u32 }
}

/// Which of the waiting pull requests (oldest first) goes into the batch next: the oldest when the
/// batch is empty, else the closest in scope to the batch, the oldest among equals. None: no one
/// else may join. A barrier is not passed over: nothing behind one joins a batch that is not
/// itself a barrier batch. Nothing declared: the oldest, as before scopes existed.
pub fn next_pick(pic: &Picture, batch: &[Pr], rest: &[&Pr]) -> Option<usize> {
    if pic.by_pr.is_empty() {
        return (!rest.is_empty()).then_some(0);
    }
    let have: Vec<PrScopes> = batch.iter().map(|p| pic.of(p.number)).collect();
    let have: Vec<&PrScopes> = have.iter().collect();
    let union: BTreeSet<String> = have.iter().flat_map(|h| h.names.iter().cloned()).collect();
    let mut best: Option<(usize, u32)> = None;
    for (i, p) in rest.iter().enumerate() {
        let s = pic.of(p.number);
        if s.barrier && !have.first().is_some_and(|h| h.barrier) && !have.is_empty() {
            break;
        }
        if !may_join(&have, &s) {
            continue;
        }
        let c = if have.is_empty() { 1000 } else { closeness(&union, &s.names) };
        if best.is_none_or(|(_, b)| c > b) {
            best = Some((i, c));
        }
        if have.is_empty() {
            break;
        }
    }
    best.map(|b| b.0)
}

// ---------------------------------------------------------------- batch metadata

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MetaPr {
    pub number: u64,
    pub scopes: Vec<String>,
}

/// A batch that failed and was cut into this one.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FailedBatch {
    /// No draft pull request is opened here: always null.
    pub batch_pr_number: Option<u64>,
    pub batch_pr_head_sha: String,
    pub checked_pull_requests: Vec<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Retry {
    pub attempt: u32,
}

/// What CI is told about a batch (the JSON of Mergify's batch metadata, same keys).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Meta {
    pub scopes: Vec<String>,
    pub all_scopes: bool,
    pub pull_requests: Vec<MetaPr>,
    pub previous_failed_batches: Vec<FailedBatch>,
    pub previous_check_retries: Vec<Retry>,
    pub checking_base_sha: String,
}

impl Meta {
    /// The metadata of a batch of `prs` built on `base`. `trail`: batches that failed since the
    /// queue last had nothing to split; the ones that held every member are this batch's parents.
    pub fn of(prs: &[u64], by_pr: &BTreeMap<u64, PrScopes>, base: &str, trail: &[FailedBatch]) -> Meta {
        let pull_requests: Vec<MetaPr> = prs.iter().map(|n| MetaPr { number: *n, scopes: by_pr.get(n).map(|s| s.names.iter().cloned().collect()).unwrap_or_default() }).collect();
        let scopes: BTreeSet<String> = pull_requests.iter().flat_map(|p| p.scopes.iter().cloned()).collect();
        Meta {
            scopes: scopes.into_iter().collect(),
            // A member with no scope at all may touch anything: CI must not skip for it either.
            all_scopes: prs.iter().any(|n| by_pr.get(n).is_none_or(|s| s.barrier || s.outside || s.names.is_empty())),
            pull_requests,
            previous_failed_batches: trail.iter().filter(|f| prs.iter().all(|n| f.checked_pull_requests.contains(n)) && f.checked_pull_requests.len() > prs.len()).cloned().collect(),
            previous_check_retries: Vec::new(),
            checking_base_sha: base.to_string(),
        }
    }
    /// The same batch after its failed jobs were run again: `attempt` earlier runs are listed.
    pub fn retried(&self, attempt: u32) -> Meta {
        Meta { previous_check_retries: (1..=attempt).map(|a| Retry { attempt: a }).collect(), ..self.clone() }
    }
    pub fn json(&self) -> String {
        serde_json::to_string(self).unwrap_or_default()
    }
    /// The lines `ci-pool queue-info` appends to `$GITHUB_OUTPUT`: the metadata, and the merge
    /// queue scope (`merge_queue_scope`) as true, which says this build is a queue batch.
    pub fn outputs(&self, merge_queue_scope: &str) -> String {
        format!("queue_metadata={}\n{merge_queue_scope}=true\n", self.json())
    }
}

// ---------------------------------------------------------------- direct merge

/// A merge the queue made, as it is recorded for the pull requests behind it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MergeRecord {
    pub scopes: BTreeSet<String>,
    pub barrier: bool,
    /// Landed by fast-forward: its commits are not a merge the queue made of its own.
    pub fast_forward: bool,
}

/// The scopes of everything the queue merged since a pull request's base, walking back through
/// the records and taking the union. None where that cannot be known: a merge with no scope, a
/// barrier, or a fast-forward is in the way.
pub fn scopes_of_delta(delta: &[MergeRecord]) -> Option<BTreeSet<String>> {
    let mut all = BTreeSet::new();
    for r in delta {
        if r.barrier || r.fast_forward || r.scopes.is_empty() {
            return None;
        }
        all.extend(r.scopes.iter().cloned());
    }
    Some(all)
}

/// Whether a pull request that is behind the base may merge as it is: it needs scopes of its own
/// and is no barrier, and everything it is behind is in other scopes (no scope in common).
pub fn behind_only_elsewhere(pr: &PrScopes, delta: &[MergeRecord]) -> bool {
    if pr.barrier || pr.waiting.is_some() || pr.names.is_empty() {
        return false;
    }
    scopes_of_delta(delta).is_some_and(|d| d.is_disjoint(&pr.names))
}

/// The scopes of each waiting pull request, one line each, for `queue --once`.
pub fn describe(by_pr: &BTreeMap<u64, PrScopes>) -> Vec<String> {
    by_pr
        .iter()
        .map(|(n, s)| {
            let names = if s.names.is_empty() { "none".to_string() } else { s.names.iter().cloned().collect::<Vec<_>>().join(", ") };
            let extra = match (&s.waiting, s.barrier) {
                (Some(w), _) => format!(" ({w})"),
                (None, true) => format!(" (barrier: affects every scope{})", s.why.as_ref().map(|w| format!(", {w}")).unwrap_or_default()),
                (None, false) if s.outside => " (a file outside every scope: CI is told to run everything)".to_string(),
                _ => String::new(),
            };
            format!("#{n} scopes: {names}{extra}")
        })
        .collect()
}

// ---------------------------------------------------------------- what CI reads, and what doctor checks

/// The git ref, under `refs/notes/`, that holds the batch metadata of the queue of one base
/// branch: one for each queue, so two queues of a repository never meet in one ref.
pub fn note_ref(notes_ref: &str, base: &str) -> String {
    format!("{notes_ref}/{base}")
}

/// The `jq` program in docs/scopes.md that turns a note into "true" when the job must run
/// whatever its scope: a barrier, a member with no scope, an `all_scopes` that is missing (unknown).
pub const GATE_JQ: &str = r#"if .all_scopes != false or ((.scopes // []) | length) == 0 then "true" else "false" end"#;

/// What `GATE_JQ` answers, and what a job does with no note at all (a queue build whose note
/// cannot be read): everything runs.
pub fn gate_all(note: Option<&str>) -> bool {
    let Some(v) = note.and_then(|n| serde_json::from_str::<serde_json::Value>(n).ok()) else { return true };
    v["all_scopes"] != serde_json::Value::Bool(false) || v["scopes"].as_array().is_none_or(|a| a.is_empty())
}

/// The patterns of the settings that match none of these paths (the files of the default branch):
/// a pattern that never matches is a scope that silently never applies. Matching is case-sensitive.
pub fn unmatched(s: &Scopes, paths: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    let mut look = |key: String, p: &Patterns| {
        for g in p.include.iter().chain(&p.exclude) {
            if Glob::new(g).is_ok_and(|g| !paths.iter().any(|f| g.matches(f))) {
                out.push(format!("{key}: `{g}`"));
            }
        }
    };
    for (k, p) in s.files.iter().flatten() {
        look(format!("queue.scopes.files.{k}"), p);
    }
    look("queue.scopes.barrier_files".into(), &s.barrier_files);
    out
}

#[cfg(test)]
mod tests;
