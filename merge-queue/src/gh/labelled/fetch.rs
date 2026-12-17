//! One read of a repository's labelled pull requests: the questions asked, and the listing read from
//! what they answer. It keeps nothing: `Shared` (the parent) decides when it is asked and what is
//! kept of the answer.
use super::doubt::{suspicious, Doubt, Plan};
use super::{events_path, feed, label_path, list, probe_path, Net, Reply};
use crate::gh::wire::Path;
use crate::core::Labelled;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

/// What question 1's newest item was when it was last answered: the REST list holds issues and pull
/// requests alike, and says "nothing" only when nothing at all carries the label. That is what the
/// listing (pull requests only) is held against.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum Top {
    #[default]
    Unknown,
    Nothing,
    Issue,
    Pull,
}

fn top_of(body: &Value, label: &str) -> Top {
    // The REST list takes labels separated by commas: a label with one in its name cannot be asked for.
    if label.contains(',') {
        return Top::Unknown;
    }
    match body.as_array() {
        Some(a) if a.is_empty() => Top::Nothing,
        Some(a) if a[0]["pull_request"].is_null() => Top::Issue,
        Some(_) => Top::Pull,
        None => Top::Unknown,
    }
}

/// The two answers must agree about there being nothing: when GraphQL lists none and the REST
/// question's newest item is a pull request, or the REST question has nothing and GraphQL lists some,
/// one of them is wrong (or the set moved between the two), and nothing is believed.
fn agree(top: Top, listed: usize) -> Result<(), String> {
    match (top, listed) {
        (Top::Pull, 0) => Err("GitHub's two answers disagree: the REST list has a pull request with the label and the GraphQL list has none".into()),
        (Top::Nothing, n) if n > 0 => Err(format!("GitHub's two answers disagree: the REST list has nothing with the label and the GraphQL list has {n} pull requests")),
        _ => Ok(()),
    }
}

/// What the two questions answered, as last answered.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct Tags {
    /// The ETags of question 1 (the newest labelled item) and question 2 (the issue event feed).
    pub updated: Option<String>,
    pub events: Option<String>,
    /// The ids on the last page of the feed that was judged (newest first): an event of the next page
    /// that is not among them is news, whatever its id (ids are not in the order of time).
    pub seen: Vec<u64>,
    pub top: Top,
}

/// What a read starts from, taken under the lock so the network is asked without it.
pub(super) struct Snap {
    pub tags: Tags,
    pub prev: Option<std::sync::Arc<Vec<Labelled>>>,
    /// How many pull requests the pass was last told of (the listing less what the queue took out;
    /// before any read, what the queue's saved state lists).
    pub told: usize,
    pub doubt: Option<Doubt>,
    /// The greatest `updated` of the last listing GitHub gave: what `refresh` reads back to. Never
    /// moved by anything but a read of the listing.
    pub mark: String,
    /// What the queues of the repository have in a batch under test or waiting (told by each queue at
    /// the end of its pass), less what the queue itself took out: a read that lacks one of these
    /// that the listing before had is not believed at once, whatever the size of the drop.
    pub inflight: BTreeSet<u64>,
}

pub(super) enum Fetched {
    /// Nothing that can change the listing happened: the listing stands; the questions' answers.
    Same { tags: Tags },
    /// The answers of the questions (before the listing, so a change in between is seen next time),
    /// the listing, whether it was read in full, and its `mark`.
    New { tags: Tags, list: Vec<Labelled>, full: bool, mark: String },
    /// GitHub's count and what it listed differ: the set moved while it was read, or the list is cut.
    Uneven { listed: usize, total: usize },
    /// The read dropped from `was` to `now`, or lacks `lost` (members of a batch under test or waiting
    /// that the listing before had), and is not believed yet.
    Suspect { was: usize, now: usize, lost: Vec<u64> },
    /// The label does not exist.
    Missing(crate::core::failing::Failure),
    /// The label did not exist for long enough to be treated as gone, and still does not.
    StillGone,
    /// The repository cannot be reached: it does not exist or this token cannot see it (404), or it was
    /// renamed or moved (301). The words say which.
    Lost(crate::core::failing::Failure),
}

struct Asked {
    tag: Option<String>,
    moved: bool,
    body: Value,
}

/// One conditional question; an answer that is not 200 or 304 is returned as it is (`Err`).
fn ask(net: &mut dyn Net, path: &Path, sent: Option<&str>) -> Result<Asked, Reply> {
    let r = net.get(path, sent);
    match r.status {
        304 => Ok(Asked { tag: sent.map(str::to_string), moved: false, body: Value::Null }),
        200 => Ok(Asked { tag: r.etag, moved: true, body: r.body }),
        _ => Err(r),
    }
}

/// The number in the address a 301 gives for a moved repository (`.../repositories/{id}/...`).
pub(super) fn repository_id(url: &str) -> Option<u64> {
    let rest = url.split("/repositories/").nth(1)?;
    rest.split(|c: char| !c.is_ascii_digit()).next()?.parse().ok()
}

/// What a repository that was moved is called now: the answer of a 301 names it by number, and the
/// number is asked for once. The configuration is not changed by this: a person (or the discovery of
/// the owner's repositories) names the new one.
fn moved_failure(net: &mut dyn Net, repo: &str, moved: &Reply) -> crate::core::failing::Failure {
    let now = repository_id(moved.body["url"].as_str().unwrap_or("")).map(|id| net.get(&Path::lit("/repositories").num(id), None)).and_then(|r| (r.status == 200).then(|| r.body["full_name"].as_str().map(str::to_string)).flatten());
    match now {
        Some(new) => crate::core::failing::moved(repo, Some(&new)),
        None => crate::core::failing::moved(repo, None),
    }
}

/// What the answer of the repository's own address (`GET /repos/{repo}`) says: `Some(words)` when it
/// is gone or not visible to this token (404 for both) or moved (301); `None` when it is anything
/// else, which says nothing about whether the repository can be reached.
pub(super) fn repository_failure(net: &mut dyn Net, repo: &str, own: &Reply) -> Option<crate::core::failing::Failure> {
    match own.status {
        404 => Some(crate::core::failing::unreachable(repo)),
        301 => Some(moved_failure(net, repo, own)),
        _ => None,
    }
}

/// The words of `repository_failure`.
pub(super) fn repository_words(net: &mut dyn Net, repo: &str, own: &Reply) -> Option<String> {
    repository_failure(net, repo, own).map(|f| f.words)
}

/// What a refusal of question 1 says about the repository itself: `Some(words)` when it is gone, not
/// visible to this token (404 for both, from the repository's own address too) or moved (301); `None`
/// when it is something else, which is an error of this read like any other.
fn lost_repository(net: &mut dyn Net, repo: &str, refused: &Reply) -> Option<crate::core::failing::Failure> {
    match refused.status {
        301 => Some(moved_failure(net, repo, refused)),
        404 => {
            let own = net.get(&Path::repo(repo), None);
            repository_failure(net, repo, &own)
        }
        _ => None,
    }
}

/// The queue's members the listing before had (or, before any listing, the saved state: it is what put
/// them in flight) and this read lacks.
fn lost_members(s: &Snap, list: &[Labelled]) -> Vec<u64> {
    let gone = |n: &u64| !list.iter().any(|p| p.number == *n);
    let was = |n: &u64| s.prev.as_ref().is_none_or(|p| p.iter().any(|x| x.number == *n));
    s.inflight.iter().copied().filter(was).filter(gone).collect()
}

/// Whether the label exists: 200 or 404 (GitHub ignores case here too); anything else is an error.
fn label_exists(net: &mut dyn Net, repo: &str, label: &str) -> Result<bool, String> {
    let r = net.get(&label_path(repo, label), None);
    match r.status {
        200 => Ok(true),
        404 => Ok(false),
        _ => Err(r.failure(&format!("{repo}: asking whether the label `{label}` exists"))),
    }
}

enum Read {
    Done { list: Vec<Labelled>, full: bool, mark: String },
    Uneven { listed: usize, total: usize },
}

fn newest(list: &[Labelled]) -> String {
    list.iter().map(|p| p.updated.as_str()).max().unwrap_or("").to_string()
}

fn read_all(net: &mut dyn Net, repo: &str, label: &str) -> Result<Read, String> {
    let (all, total) = list::list_all(net, repo, label)?;
    if all.len() != total {
        return Ok(Read::Uneven { listed: all.len(), total });
    }
    let mark = newest(&all);
    Ok(Read::Done { list: all, full: true, mark })
}

/// What changed since `mark`: the changed pull requests merged into `prev`, or the whole listing
/// when the merged one does not have the size GitHub says the set has (something left the set that a
/// read of changes cannot show). The new mark comes from what GitHub listed, never from `prev`,
/// whose entries `fresh` may have written newer times into.
fn refresh(net: &mut dyn Net, repo: &str, label: &str, prev: &[Labelled], mark: &str) -> Result<Read, String> {
    let (changed, total) = list::list_changed(net, repo, label, mark)?;
    let new_mark = changed.iter().map(|p| p.updated.as_str()).fold(mark, |a, b| a.max(b)).to_string();
    let mut merged: BTreeMap<u64, Labelled> = prev.iter().map(|p| (p.number, p.clone())).collect();
    for p in changed {
        merged.insert(p.number, p);
    }
    if merged.len() == total {
        return Ok(Read::Done { list: merged.into_values().collect(), full: false, mark: new_mark });
    }
    read_all(net, repo, label)
}

pub(super) fn fetch(net: &mut dyn Net, repo: &str, label: &str, s: &Snap, plan: Plan) -> Result<Fetched, String> {
    if matches!(s.doubt, Some(Doubt::Gone { .. })) && !label_exists(net, repo, label)? {
        return Ok(Fetched::StillGone);
    }
    let what = format!("{repo}: asking whether the labelled pull requests changed");
    let q1 = match ask(net, &probe_path(repo, label), s.tags.updated.as_deref()) {
        Ok(a) => a,
        Err(r) => return lost_repository(net, repo, &r).map(Fetched::Lost).ok_or_else(|| r.failure(&what)),
    };
    let q2 = ask(net, &events_path(repo), s.tags.events.as_deref()).map_err(|r| r.failure(&format!("{repo}: asking whether anything happened to its pull requests")))?;
    let listed = |n: u64| s.prev.as_ref().is_some_and(|p| p.iter().any(|x| x.number == n));
    let judged = q2.moved.then(|| feed::judge(&q2.body, &s.tags.seen, label, &listed));
    let relevant = judged.as_ref().is_some_and(|j| j.relevant);
    let tags = Tags { updated: q1.tag, events: q2.tag, seen: judged.map_or_else(|| s.tags.seen.clone(), |j| j.ids), top: if q1.moved { top_of(&q1.body, label) } else { s.tags.top } };
    if plan == Plan::Probe && !(q1.moved || relevant) {
        return Ok(Fetched::Same { tags });
    }
    let read = match (&s.prev, plan) {
        (Some(prev), Plan::Probe) => refresh(net, repo, label, prev, &s.mark)?,
        _ => read_all(net, repo, label)?,
    };
    let (list, full, mark) = match read {
        Read::Done { list, full, mark } => (list, full, mark),
        Read::Uneven { listed, total } => return Ok(Fetched::Uneven { listed, total }),
    };
    agree(tags.top, list.len()).map_err(|e| format!("{repo}: {e}"))?;
    // A drop being confirmed is held against what it was when the doubt began, not against what
    // the listing shrank to since (a pull request `fresh` found gone is part of that drop).
    let before = match &s.doubt {
        Some(Doubt::Suspect { was, .. }) => s.told.max(*was),
        _ => s.told,
    };
    let lost = lost_members(s, &list);
    if suspicious(before, list.len()) || !lost.is_empty() {
        if s.doubt.is_none() {
            return Ok(Fetched::Suspect { was: before, now: list.len(), lost });
        }
        if !label_exists(net, repo, label)? {
            return Ok(Fetched::Missing(crate::core::failing::label_missing(label, repo)));
        }
    }
    Ok(Fetched::New { tags, list, full, mark })
}
