//! The GraphQL side of the listing: the queries, how a node is read, the pages, and the owner-wide
//! search. Nothing here keeps anything; `Shared` (the parent) decides when each is asked.
use super::{Net, Reply};
use crate::gh::paging::{walk, Step};
use crate::core::{Labelled, PrState};
use serde_json::{json, Value};
use std::collections::{BTreeSet, HashSet};

/// GitHub's search shows at most this many results of one query, whatever it matched.
pub const SEARCH_LIMIT: usize = 1000;

/// Per listing or owner search, including every search window.
pub(super) const GRAPHQL_PAGES: u32 = 1000;

#[derive(Default)]
struct Cursor {
    after: Option<String>,
    seen: HashSet<String>,
}

impl Cursor {
    fn advance(&mut self, conn: &Value, what: &str) -> Result<(), String> {
        let cursor = conn["pageInfo"]["endCursor"].as_str().ok_or_else(|| format!("{what}: GitHub says there is a next page and gives no cursor"))?;
        if !self.seen.insert(cursor.to_string()) {
            return Err(format!("{what}: GitHub sent the cursor {cursor} twice, so the list does not end"));
        }
        self.after = Some(cursor.to_string());
        Ok(())
    }
}

fn traverse<T>(what: &str, mut fetch: impl FnMut() -> Result<Step<T>, String>) -> Result<T, String> {
    walk(GRAPHQL_PAGES, |_| fetch(), |cut| cut.why(what, || format!("{what}: still incomplete after {GRAPHQL_PAGES} requests | reduce the number of labelled pull requests")))
}

/// What is asked of each pull request, in every query that returns one: the facts the queue and the
/// branches that build on it read (no `mergeable`: it makes GitHub work it out for every page). The
/// labels are all of them: GitHub allows 100 on a pull request (its documentation) and a pull request
/// with more than were read fails the read (`parse`). The last 100 label events give when each
/// label was put on (the queue's order). Two points of rate limit per page of 100, measured with
/// `rateLimit { cost }`: one, and one more for the label events. To add a fact: five places: the
/// field here, its place in `core::Labelled`, its line in `parse` below, the fake's `Pull` and
/// `node()` (`gh/fake.rs`), and the one test that spells a `Labelled` out in full
/// (`labelled/tests.rs`). A nested connection (a list with `first:N` or `last:N`) costs points of its
/// own: `assignees(first:100)` made a page of 100 cost 2 points instead of 1 (measured); measure
/// `rateLimit { cost }` on a full page after adding one.
macro_rules! fields {
    () => {
        "number title body isDraft baseRefName headRefName headRefOid updatedAt createdAt author{login} isCrossRepository headRepository{nameWithOwner} maintainerCanModify reviewDecision milestone{title} mergeCommit{oid} labels(first:100){totalCount nodes{name}} timelineItems(itemTypes:[LABELED_EVENT],last:100){nodes{...on LabeledEvent{createdAt label{name}}}}"
    };
}

/// The whole listing: the open pull requests with the label, by creation, so that a page never moves
/// under a cursor. Every value is a variable; the states, the order and the page size are the shape
/// of the question, not data. `totalCount` is how many GitHub says there are.
pub const LIST_QUERY: &str = concat!("query($o:String!,$r:String!,$l:String!,$after:String){repository(owner:$o,name:$r){pullRequests(states:OPEN,labels:[$l],first:100,after:$after,orderBy:{field:CREATED_AT,direction:ASC}){totalCount pageInfo{hasNextPage endCursor} nodes{", fields!(), "}}}}");

/// What changed: the same, the most recently updated first, so that a read can stop at the first
/// pull request older than what it already holds.
pub const CHANGED_QUERY: &str = concat!("query($o:String!,$r:String!,$l:String!,$after:String){repository(owner:$o,name:$r){pullRequests(states:OPEN,labels:[$l],first:100,after:$after,orderBy:{field:UPDATED_AT,direction:DESC}){totalCount pageInfo{hasNextPage endCursor} nodes{", fields!(), "}}}}");

/// Which repositories hold open pull requests with the label, oldest first: the owner-wide search.
pub const SEARCH_QUERY: &str = "query($q:String!,$after:String){search(query:$q,type:ISSUE,first:100,after:$after){issueCount pageInfo{hasNextPage endCursor} nodes{... on PullRequest{id createdAt repository{nameWithOwner}}}}}";

fn text(v: &Value) -> String {
    v.as_str().unwrap_or("").to_string()
}

/// One pull request of an answer. An error: a node that lacks what the queue cannot do without, or one
/// with more labels than were read (the one that matters might be among the rest).
pub fn parse(n: &Value) -> Result<Labelled, String> {
    let number = n["number"].as_u64().ok_or("it has no number")?;
    let head = n["headRefOid"].as_str().ok_or_else(|| format!("#{number} has no head"))?.to_string();
    let base = n["baseRefName"].as_str().ok_or_else(|| format!("#{number} has no base"))?.to_string();
    let labels: Vec<String> = n["labels"]["nodes"].as_array().map(|l| l.iter().filter_map(|x| x["name"].as_str().map(str::to_string)).collect()).unwrap_or_default();
    match n["labels"]["totalCount"].as_u64() {
        Some(t) if t as usize <= labels.len() => {}
        Some(t) => return Err(format!("#{number} has {t} labels, more labels than the {} that were read, so what it carries cannot be told", labels.len())),
        None => return Err(format!("#{number} has no count of its labels")),
    }
    Ok(Labelled {
        number,
        title: text(&n["title"]),
        body: text(&n["body"]),
        head,
        head_ref: text(&n["headRefName"]),
        base,
        author: text(&n["author"]["login"]),
        fork: n["isCrossRepository"].as_bool().unwrap_or(false),
        head_repo: text(&n["headRepository"]["nameWithOwner"]),
        maintainer_can_modify: n["maintainerCanModify"].as_bool().unwrap_or(false),
        draft: n["isDraft"].as_bool().unwrap_or(false),
        created: text(&n["createdAt"]),
        updated: text(&n["updatedAt"]),
        labels,
        state: match n["state"].as_str() {
            Some("CLOSED") => PrState::Closed,
            Some("MERGED") => PrState::Merged,
            _ => PrState::Open,
        },
        review_decision: text(&n["reviewDecision"]),
        milestone: text(&n["milestone"]["title"]),
        merge_commit: text(&n["mergeCommit"]["oid"]),
        labelled_at: label_times(&n["timelineItems"]["nodes"]),
    })
}

/// When each label was last put on, from label events (`fields!`): (name in lower case, time), one
/// a label. GitHub writes every time in one form, so the greatest text is the latest time.
fn label_times(events: &Value) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = Vec::new();
    for e in events.as_array().into_iter().flatten() {
        let (Some(name), Some(at)) = (e["label"]["name"].as_str(), e["createdAt"].as_str()) else { continue };
        let name = name.to_lowercase();
        match out.iter_mut().find(|(l, _)| *l == name) {
            Some((_, t)) if t.as_str() < at => *t = at.to_string(),
            Some(_) => {}
            None => out.push((name, at.to_string())),
        }
    }
    out
}

/// What a GraphQL answer must be for its data to be trusted: status 200 and no errors (an answer
/// with some data and some errors is a partial read, and a partial read is a failed one).
pub fn clean(r: &Reply, what: &str) -> Result<(), String> {
    if r.status != 200 {
        return Err(r.failure(what));
    }
    match r.body["errors"].as_array() {
        Some(e) if !e.is_empty() => Err(format!("{what}: {}", r.body["errors"].to_string().chars().take(200).collect::<String>())),
        _ => Ok(()),
    }
}

/// Pages of `query` for the repository, until GitHub says there is no next page or `stop` says a pull
/// request is the first one not wanted. A cut listing is an error for this repository.
fn pages(net: &mut dyn Net, query: &str, repo: &str, label: &str, stop: &dyn Fn(&Labelled) -> bool) -> Result<(Vec<Labelled>, usize), String> {
    let (owner, name) = repo.split_once('/').ok_or_else(|| format!("{repo}: not owner/name"))?;
    let mut cursor = Cursor::default();
    let mut out = Vec::new();
    let what = format!("{repo}: listing the labelled pull requests");
    let total = traverse(&what, || {
        let r = net.graphql(query, &json!({"o": owner, "r": name, "l": label, "after": cursor.after}));
        clean(&r, &what)?;
        let conn = &r.body["data"]["repository"]["pullRequests"];
        let nodes = conn["nodes"].as_array().ok_or_else(|| format!("{what}: GitHub's answer has no list (repository not readable with this token?)"))?;
        let total = conn["totalCount"].as_u64().ok_or_else(|| format!("{what}: GitHub's answer has no count"))? as usize;
        for n in nodes {
            let p = parse(n).map_err(|e| format!("{what}: GitHub's answer for a pull request is not usable: {e}"))?;
            if stop(&p) {
                return Ok(Step::Done(total));
            }
            out.push(p);
        }
        let more = conn["pageInfo"]["hasNextPage"] == true;
        if more {
            cursor.advance(conn, &what)?;
        }
        Ok(Step::page(nodes, (!more).then_some(total)))
    })?;
    Ok((out, total))
}

/// Every open pull request with the label, and how many GitHub says there are.
pub fn list_all(net: &mut dyn Net, repo: &str, label: &str) -> Result<(Vec<Labelled>, usize), String> {
    let (mut out, total) = pages(net, LIST_QUERY, repo, label, &|_| false)?;
    out.sort_by_key(|p| p.number);
    out.dedup_by_key(|p| p.number);
    Ok((out, total))
}

/// The open pull requests with the label that were updated at or after `mark` (an RFC 3339 time as
/// GitHub writes it, so that comparing the text is comparing the times), and how many GitHub says
/// there are in all.
pub fn list_changed(net: &mut dyn Net, repo: &str, label: &str, mark: &str) -> Result<(Vec<Labelled>, usize), String> {
    pages(net, CHANGED_QUERY, repo, label, &|p| p.updated.as_str() < mark)
}

/// The question for `n` pull requests of one repository by number, in one request.
pub fn fresh_query(n: usize) -> String {
    let vars: String = (0..n).map(|i| format!(",$n{i}:Int!")).collect();
    let asks: String = (0..n).map(|i| format!(" p{i}:pullRequest(number:$n{i}){{state {}}}", fields!())).collect();
    format!("query($o:String!,$r:String!{vars}){{repository(owner:$o,name:$r){{{asks}}}}}")
}

/// What GitHub says now about these pull requests, in one request: the facts of every one that
/// exists, whatever its state, label or base (the caller judges those). A number GitHub does not know
/// is not in the answer; any other error is a failed read, and so is a pull request with more labels
/// than were read.
pub fn fresh(net: &mut dyn Net, repo: &str, numbers: &[u64]) -> Result<Vec<Labelled>, String> {
    let (owner, name) = repo.split_once('/').ok_or_else(|| format!("{repo}: not owner/name"))?;
    let what = format!("{repo}: reading #{} again just before it is used", numbers.iter().map(u64::to_string).collect::<Vec<_>>().join(", #"));
    let mut vars = json!({"o": owner, "r": name});
    for (i, n) in numbers.iter().enumerate() {
        vars[format!("n{i}")] = json!(n);
    }
    let r = net.graphql(&fresh_query(numbers.len()), &vars);
    if r.status != 200 {
        return Err(r.failure(&what));
    }
    let unknown = |e: &Value| e["type"].as_str() == Some("NOT_FOUND") && e["path"][0].as_str() == Some("repository") && e["path"][1].as_str().is_some_and(|a| a.starts_with('p'));
    if let Some(bad) = r.body["errors"].as_array().and_then(|l| l.iter().find(|e| !unknown(e))) {
        return Err(format!("{what}: {}", bad.to_string().chars().take(200).collect::<String>()));
    }
    let repository = &r.body["data"]["repository"];
    if !repository.is_object() {
        return Err(format!("{what}: GitHub's answer has no repository"));
    }
    let mut out = Vec::new();
    for i in 0..numbers.len() {
        let n = &repository[format!("p{i}")];
        if n.is_null() {
            continue;
        }
        out.push(parse(n).map_err(|e| format!("{what}: {e}"))?);
    }
    Ok(out)
}

/// The repositories under `owner` with an open, non-draft pull request that carries the label, and
/// the reason the search could not see all of them, if it could not.
///
/// GitHub's search shows at most `SEARCH_LIMIT` results of one query. The query is ordered by
/// creation time; when it matched more than it showed, the next query is the same one from the
/// creation time of the last pull request shown (those created at that very second come twice: the
/// repositories are a set). That goes on until a query shows everything it matched. When a whole
/// window of `SEARCH_LIMIT` results was created in one second there is no later time to start from:
/// the search stops there and says so, and what it found stays.
pub fn search_repos(net: &mut dyn Net, owner: &str, label: &str) -> Result<(BTreeSet<String>, Option<String>), String> {
    let what = format!("searching the pull requests with the label under {owner}");
    let (mut repos, mut from) = (BTreeSet::new(), None::<String>);
    let base = format!("is:pr is:open draft:false label:{} user:{} sort:created-asc", crate::gh::wire::search_term(label)?, crate::gh::wire::search_account(owner)?);
    let mut q = base.clone();
    let mut cursor = Cursor::default();
    let (mut shown, mut matched) = (0, 0);
    let problem = traverse(&what, || {
        let r = net.graphql(SEARCH_QUERY, &json!({"q": q, "after": cursor.after}));
        clean(&r, &what)?;
        let s = &r.body["data"]["search"];
        let nodes = s["nodes"].as_array().ok_or_else(|| format!("{what}: GitHub's answer has no list"))?;
        if cursor.after.is_none() {
            matched = s["issueCount"].as_u64().ok_or_else(|| format!("{what}: missing issue count"))? as usize;
        }
        for n in nodes {
            if let Some(repo) = n["repository"]["nameWithOwner"].as_str() {
                repos.insert(repo.to_string());
            }
        }
        shown += nodes.len();
        let more = s["pageInfo"]["hasNextPage"] == true && shown < SEARCH_LIMIT;
        let done = !more && shown >= matched;
        let page = Step::window(nodes, done.then_some(None), from.as_deref());
        if more {
            cursor.advance(s, &what)?;
        } else if !done && !nodes.is_empty() {
            let t = nodes.last().and_then(|n| n["createdAt"].as_str()).ok_or_else(|| format!("{what}: missing creation time for the next search"))?;
            if from.as_deref().is_some_and(|start| t <= start) {
                let said = format!("GitHub's search shows {SEARCH_LIMIT} of the {matched} pull requests with the label under {owner} that were created since {t} and they were all created in one second, so it cannot be asked for the rest: repositories whose labelled pull requests are not among those shown are not found until fewer of them are queued at once");
                return Ok(Step::Done(Some(said)));
            }
            q = format!("{base} created:>={t}");
            from = Some(t.to_string());
            cursor = Cursor::default();
            shown = 0;
        }
        Ok(page)
    })?;
    Ok((repos, problem))
}
