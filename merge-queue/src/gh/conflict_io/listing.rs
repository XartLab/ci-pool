//! The conflict pass's view of the labelled pull requests. It reads no list of its own: the pull
//! requests come from the pass's shared list (`core::Labelled`, read once per repository per pass
//! for every queue of it, `gh::labelled`), handed to `Runner::pass`. Two things are not in that list
//! and are asked here:
//!
//! - the repository's own facts (its default branch and the merge methods it allows), one conditional
//!   `GET /repos/{repo}` that GitHub answers 304 when nothing changed;
//! - whether a pull request merges cleanly with its base (`mergeable`). GitHub works that out for each
//!   pull request, which is why the shared list leaves it out; the pass asks for it only for the pull
//!   requests it is about to work on, `ASK_AT_ONCE` to a request, and not again while the head and the
//!   base commit stand (`Memory::clean`).
//!
//! A failed read is an `Err`, never a shorter list: the scan is skipped for it and nothing that is
//! remembered for a pull request is dropped.
use super::RepoHandle;
use crate::conflict::eligible::{Facts, Mergeable, Methods};
use crate::conflict::run::{Open, ASK_AT_ONCE};
use crate::core::{Labelled, PrState};
use crate::gh::wire::{is_queue_branch, same_branch, Path};
use serde_json::{json, Value};
use std::collections::BTreeMap;

/// What the pull requests are read against: the queue's own names.
pub struct Scope<'a> {
    pub repo: &'a str,
    pub base: &'a str,
    pub label: &'a str,
    /// The label that opts a pull request out of the pushes.
    pub skip: &'a str,
    pub build: &'a str,
    pub test: &'a str,
}

/// What the repository says of itself that decides whether a branch may be written to and how.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RepoFacts {
    pub default_branch: String,
    pub methods: Methods,
}

/// The repository's answer (`GET /repos/{repo}`). A repository with no default branch named is an
/// error: where the queue may write is judged against it.
pub fn repo_facts_from(v: &Value) -> Result<RepoFacts, String> {
    let default_branch = v["default_branch"].as_str().filter(|b| !b.is_empty()).ok_or("GitHub's answer for the repository names no default branch")?.to_string();
    let flag = |k: &str| v[k].as_bool().unwrap_or(true);
    Ok(RepoFacts { default_branch, methods: Methods { merge: flag("allow_merge_commit"), squash: flag("allow_squash_merge"), rebase: flag("allow_rebase_merge") } })
}

/// The pull requests of the shared list that the scan is given: the ones that carry the queue's label
/// (the list is made by that label, but the scan does not rely on it), with the facts the decision
/// reads. One whose branch lives in a repository that is gone is left out. `mergeable` is not known
/// here: `Unknown` until the pass asks.
pub fn open_from(list: &[Labelled], s: &Scope, repo: &RepoFacts) -> Vec<Open> {
    let has = |labels: &[String], l: &str| !l.is_empty() && labels.iter().any(|n| n.eq_ignore_ascii_case(l));
    let mut out = Vec::new();
    for p in list.iter().filter(|p| p.state == PrState::Open) {
        let head_repo = if p.fork { p.head_repo.as_str() } else { s.repo };
        if head_repo.is_empty() || !has(&p.labels, s.label) {
            continue;
        }
        let facts = Facts {
            draft: p.draft,
            opted_out: has(&p.labels, s.skip),
            author: p.author.clone(),
            fork: p.fork,
            head_is_base_or_default: !p.fork && (same_branch(&p.head_ref, s.base) || same_branch(&p.head_ref, &repo.default_branch)),
            own_branch: is_queue_branch(&p.head_ref, s.build, s.test),
            methods: repo.methods,
            mergeable: Mergeable::Unknown,
        };
        // Its base is the queue's own spelling of it when it is that branch.
        let base = if same_branch(&p.base, s.base) { s.base.to_string() } else { p.base.clone() };
        out.push(Open { number: p.number, head: p.head.clone(), base, labels: p.labels.clone(), head_ref: p.head_ref.clone(), head_repo: head_repo.to_string(), facts });
    }
    out
}

/// The question for `n` pull requests of one repository by number, in one request. Every value is a
/// variable.
pub fn mergeable_query(n: usize) -> String {
    let vars: String = (0..n).map(|i| format!(",$n{i}:Int!")).collect();
    let asks: String = (0..n).map(|i| format!(" p{i}:pullRequest(number:$n{i}){{state headRefOid mergeable}}")).collect();
    format!("query($o:String!,$r:String!{vars}){{repository(owner:$o,name:$r){{{asks}}}}}")
}

/// What an answer says: for each pull request asked about (number and the head it was listed at) that
/// is still open at that head, whether it merges. Another head means the list is behind, and a pull
/// request GitHub does not know is gone: neither is in the answer. Anything else wrong is an error.
pub fn mergeable_from(r: &Value, asked: &[(u64, &str)]) -> Result<BTreeMap<u64, Mergeable>, String> {
    let unknown = |e: &Value| e["type"].as_str() == Some("NOT_FOUND") && e["path"][0].as_str() == Some("repository") && e["path"][1].as_str().is_some_and(|a| a.starts_with('p'));
    if let Some(bad) = r["errors"].as_array().and_then(|l| l.iter().find(|e| !unknown(e))) {
        return Err(bad.to_string().chars().take(200).collect());
    }
    let repository = &r["data"]["repository"];
    if !repository.is_object() {
        return Err("GitHub's answer has no repository".into());
    }
    let mut out = BTreeMap::new();
    for (i, (number, head)) in asked.iter().enumerate() {
        let n = &repository[format!("p{i}")];
        if n["state"].as_str() != Some("OPEN") || n["headRefOid"].as_str() != Some(head) {
            continue;
        }
        out.insert(
            *number,
            match n["mergeable"].as_str() {
                Some("CONFLICTING") => Mergeable::Conflicting,
                Some("MERGEABLE") => Mergeable::Mergeable,
                _ => Mergeable::Unknown,
            },
        );
    }
    Ok(out)
}

impl RepoHandle<'_> {
    /// The pull requests the scan is given: the pass's shared list and the repository's own facts.
    pub fn open_set(&mut self, list: &[Labelled]) -> Result<Vec<Open>, String> {
        let (repo, base, label, build, test) = {
            let n = &self.w.0.names;
            (n.repo.clone(), n.base.clone(), n.label.clone(), n.build_branch.clone(), n.test_branch.clone())
        };
        let skip = self.w.0.conflicts.skip_label.clone();
        let facts = repo_facts_from(&self.w.0.get(&Path::repo(&repo))?)?;
        Ok(open_from(list, &Scope { repo: &repo, base: &base, label: &label, skip: &skip, build: &build, test: &test }, &facts))
    }

    /// Whether these pull requests merge cleanly now, as GitHub says: `ASK_AT_ONCE` to a request.
    pub fn mergeables(&mut self, open: &[&Open]) -> Result<BTreeMap<u64, Mergeable>, String> {
        let repo = self.w.0.names.repo.clone();
        let (owner, name) = repo.split_once('/').ok_or_else(|| format!("{repo:?} is not owner/name"))?;
        let mut out = BTreeMap::new();
        for chunk in open.chunks(ASK_AT_ONCE) {
            let mut vars = json!({"o": owner, "r": name});
            for (i, o) in chunk.iter().enumerate() {
                vars[format!("n{i}")] = json!(o.number);
            }
            let what = format!("{repo}: asking whether #{} merge cleanly", chunk.iter().map(|o| o.number.to_string()).collect::<Vec<_>>().join(", #"));
            let r = self.w.0.post_graphql(&mergeable_query(chunk.len()), &vars);
            if r.status != 200 {
                return Err(r.failure(&what));
            }
            let asked: Vec<(u64, &str)> = chunk.iter().map(|o| (o.number, o.head.as_str())).collect();
            out.extend(mergeable_from(&r.body, &asked).map_err(|e| format!("{what}: {e}"))?);
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn listed(number: u64) -> Labelled {
        Labelled { number, head: format!("h{number}"), head_ref: "feature".into(), base: "main".into(), author: "alice".into(), head_repo: "o/r".into(), labels: vec!["ready-to-merge".into()], ..Labelled::default() }
    }

    fn repo(default: &str) -> RepoFacts {
        RepoFacts { default_branch: default.into(), methods: Methods { merge: true, squash: true, rebase: false } }
    }

    fn scope<'a>(base: &'a str, skip: &'a str) -> Scope<'a> {
        Scope { repo: "o/r", base, label: "ready-to-merge", skip, build: "merge-queue/build/main", test: "merge-queue/test/main" }
    }

    fn read(list: &[Labelled], base: &str, skip: &str) -> Vec<Open> {
        open_from(list, &scope(base, skip), &repo("trunk"))
    }

    #[test]
    fn what_the_shared_list_and_the_repository_say_become_the_facts_the_decision_reads() {
        let o = &read(&[listed(7)], "main", "no-conflict-resolution")[0];
        assert_eq!((o.number, o.head.as_str(), o.base.as_str(), o.head_ref.as_str(), o.head_repo.as_str()), (7, "h7", "main", "feature", "o/r"));
        assert_eq!(o.labels, ["ready-to-merge"]);
        let f = &o.facts;
        assert_eq!((f.mergeable, f.draft, f.opted_out, f.fork, f.head_is_base_or_default, f.own_branch), (Mergeable::Unknown, false, false, false, false, false), "nothing is known of mergeable until the pass asks");
        assert_eq!((f.author.as_str(), f.methods.merge, f.methods.rebase), ("alice", true, false));
        let draft = Labelled { draft: true, labels: vec!["Ready-To-Merge".into(), "no-conflict-resolution".into()], head_ref: "./Main".into(), ..listed(8) };
        let f = &read(&[draft], "main", "no-conflict-resolution")[0].facts;
        assert_eq!((f.draft, f.opted_out, f.head_is_base_or_default), (true, true, true), "the base under another spelling is still the base");
        // The default branch counts too, when it is not the base.
        assert!(read(&[Labelled { head_ref: "trunk".into(), base: "release".into(), ..listed(9) }], "release", "")[0].facts.head_is_base_or_default);
        // An empty skip label opts nobody out.
        assert!(!read(&[Labelled { labels: vec![String::new(), "ready-to-merge".into()], ..listed(10) }], "main", "")[0].facts.opted_out);
    }

    #[test]
    fn a_pull_request_without_the_label_or_not_open_is_skipped_and_the_base_is_carried_in_the_queues_spelling() {
        let gone = Labelled { labels: vec!["bug".into()], ..listed(7) };
        let closed = Labelled { state: PrState::Closed, ..listed(8) };
        assert!(read(&[gone, closed], "main", "s").is_empty());
        let other = read(&[Labelled { base: "release".into(), ..listed(7) }, Labelled { base: "refs/heads/Main".into(), ..listed(8) }], "main", "s");
        assert_eq!(other.iter().map(|o| (o.number, o.base.as_str())).collect::<Vec<_>>(), [(7, "release"), (8, "main")]);
    }

    #[test]
    fn a_fork_is_marked_as_one_and_one_with_no_repository_left_is_skipped() {
        let fork = Labelled { fork: true, head_repo: "alice/r".into(), head_ref: "main".into(), ..listed(7) };
        let o = &read(&[fork], "main", "s")[0];
        assert_eq!((o.head_repo.as_str(), o.facts.fork, o.facts.head_is_base_or_default), ("alice/r", true, false), "a fork's `main` is not this repository's");
        assert!(read(&[Labelled { fork: true, head_repo: String::new(), ..listed(8) }], "main", "s").is_empty());
    }

    #[test]
    fn a_pull_request_from_a_branch_the_queue_builds_on_is_marked() {
        for own in ["merge-queue/build/main", "merge-queue/test/main", "merge-queue/build/main-probe", "Merge-Queue/Build/release", "refs/heads/merge-queue/test/main"] {
            let o = &read(&[Labelled { head_ref: own.into(), ..listed(7) }], "main", "s")[0];
            assert!(o.facts.own_branch, "{own}");
        }
        assert!(!read(&[Labelled { head_ref: "feature/merge-queue".into(), ..listed(7) }], "main", "s")[0].facts.own_branch);
    }

    #[test]
    fn the_repository_is_read_for_its_default_branch_and_the_methods_it_allows_and_one_without_a_default_branch_is_an_error() {
        let f = repo_facts_from(&json!({"default_branch": "trunk", "allow_merge_commit": true, "allow_squash_merge": false})).unwrap();
        assert_eq!((f.default_branch.as_str(), f.methods), ("trunk", Methods { merge: true, squash: false, rebase: true }), "a method GitHub does not name is allowed");
        for bad in [json!({}), json!({"default_branch": ""}), json!({"default_branch": 3})] {
            assert!(repo_facts_from(&bad).unwrap_err().contains("no default branch"), "{bad}");
        }
    }

    #[test]
    fn the_question_for_mergeable_is_one_request_for_many_pull_requests_and_every_value_is_a_variable() {
        let q = mergeable_query(3);
        for needed in ["$n0:Int!", "$n2:Int!", "p1:pullRequest(number:$n1)", "state headRefOid mergeable", "repository(owner:$o,name:$r)"] {
            assert!(q.contains(needed), "{needed} in {q}");
        }
        assert!(!q.contains("o/r") && !q.contains("search("), "{q}");
        assert_eq!(q.matches("pullRequest(").count(), 3);
    }

    #[test]
    fn an_answer_for_another_head_or_a_pull_request_that_is_not_open_is_not_taken_and_an_unknown_one_is_unknown() {
        let node = |state: &str, head: &str, mergeable: &str| json!({"state": state, "headRefOid": head, "mergeable": mergeable});
        let answer = json!({"data": {"repository": {"p0": node("OPEN", "h7", "CONFLICTING"), "p1": node("OPEN", "newer", "MERGEABLE"), "p2": node("MERGED", "h9", "UNKNOWN"), "p3": node("OPEN", "h10", "UNKNOWN"), "p4": null, "p5": node("OPEN", "h12", "MERGEABLE")}}, "errors": [{"type": "NOT_FOUND", "path": ["repository", "p4"], "message": "gone"}]});
        let asked = [(7, "h7"), (8, "h8"), (9, "h9"), (10, "h10"), (11, "h11"), (12, "h12")];
        let got = mergeable_from(&answer, &asked).unwrap();
        assert_eq!(got.into_iter().collect::<Vec<_>>(), [(7, Mergeable::Conflicting), (10, Mergeable::Unknown), (12, Mergeable::Mergeable)]);
        // Any other error is a failed read, and so is an answer with no repository.
        let bad = json!({"data": {"repository": {}}, "errors": [{"type": "RATE_LIMITED", "message": "slow down"}]});
        assert!(mergeable_from(&bad, &asked).unwrap_err().contains("RATE_LIMITED"));
        assert!(mergeable_from(&json!({"data": {"repository": null}}), &asked).unwrap_err().contains("no repository"));
    }
}
