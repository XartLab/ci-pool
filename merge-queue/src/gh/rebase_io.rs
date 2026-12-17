//! Rebasing a pull request's branch onto its base with GitHub's `updatePullRequestBranch`
//! (merge methods `rebase` and `fast-forward`, and `update_method_rebase`). The request and the
//! reading of the answers are pure functions with tests; `Writer::rebase_all` makes the calls.
//!
//! A rebase is a push into the pull request's own branch, so it waits as the conflict pass's push
//! does (`core::pushes_held`, then `core::push_held_now` just before the request): a pause holds
//! every pull request, a freeze or a closed merge window the ones it names. One held is not rebased
//! and not tried; it waits (`Outcome::Later`) and is rebased once the hold lifts.
use super::*;
use crate::core::Rebase;

/// The mutation: rebase the branch onto the base, only if its head is still the one given.
pub const REBASE: &str = crate::actions::REBASE_QUERY;

/// The body of the request for one pull request (its node id) at the head that was tested to be
/// green: GitHub refuses when someone pushed to it since.
pub fn rebase_request(pr_node: &str, head: &str) -> Value {
    json!({"query": REBASE, "variables": {"pr": pr_node, "head": head}})
}

/// Whether a head lacks commits of the base, from `GET /compare/{base}...{head}`.
pub fn behind(compare: &Value) -> Result<bool, String> {
    compare["behind_by"].as_u64().map(|n| n > 0).ok_or_else(|| "the comparison of the pull request with the base has no behind_by".into())
}

/// What the mutation answered: the new head; GitHub's word that it will not rebase (an error of the
/// mutation's own field of a type in `REFUSALS`: a conflict, a head that moved, no right to push to
/// the branch); or no answer about the rebase (a status other than 200, an error of any other type
/// or of the request as a whole, an answer with neither).
pub enum Rebased {
    Head(String),
    Refused(String),
    Unanswered(String),
}

/// The GraphQL error types GitHub gives when it will not rebase this pull request: `UNPROCESSABLE`
/// (a conflict, a head that moved), `FORBIDDEN` (no right to push to its branch). Any other (a
/// rate limit, `INTERNAL`, a timeout, `NOT_FOUND`, none) says nothing about it.
const REFUSALS: [&str; 2] = ["UNPROCESSABLE", "FORBIDDEN"];

pub fn rebased_from(status: u16, answer: &Value) -> Rebased {
    if status != 200 {
        return Rebased::Unanswered(format!("GitHub answered {status} {}", answer["message"].as_str().unwrap_or("")));
    }
    if let Some(e) = answer["errors"].as_array().and_then(|e| e.first()) {
        let why = e["message"].as_str().unwrap_or("no reason given").to_string();
        let refusal = e["path"][0] == "updatePullRequestBranch" && e["type"].as_str().is_some_and(|t| REFUSALS.contains(&t));
        return if refusal { Rebased::Refused(why) } else { Rebased::Unanswered(why) };
    }
    match answer["data"]["updatePullRequestBranch"]["pullRequest"]["headRefOid"].as_str() {
        Some(h) => Rebased::Head(h.to_string()),
        None => Rebased::Unanswered(format!("the answer to the rebase has no new head: {}", answer.to_string().chars().take(200).collect::<String>())),
    }
}

/// What became of one pull request of the batch.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// It holds the base already: it lands at the head it has.
    AsItIs,
    /// GitHub rebased it onto the base: its new head.
    Rebased(String),
    /// GitHub answered that it cannot be rebased at the head that was seen (`refused`): one of the
    /// core's few tries.
    Refused(String),
    /// Not in this build and not a try: GitHub gave no answer about it, or it got a new commit.
    Later(String),
}

/// Rebase what lands, in order: every pull request of the batch, or, when the head itself lands,
/// only the first that can. One that cannot be rebased is told and the rest go on. Returns the
/// pull requests that land, at their heads, and what to tell the core (`Hub::rebased`).
pub fn rebase_each(prs: &[Pr], lands_one: bool, mut one: impl FnMut(&Pr) -> Outcome) -> (Vec<Pr>, Vec<(u64, Rebase)>) {
    let (mut out, mut told) = (Vec::new(), Vec::new());
    for p in prs {
        if lands_one && !out.is_empty() {
            break;
        }
        match one(p) {
            Outcome::AsItIs => out.push(p.clone()),
            Outcome::Rebased(head) => {
                told.push((p.number, Rebase::Head(head.clone())));
                out.push(Pr { number: p.number, head_sha: head });
            }
            Outcome::Refused(why) => told.push((p.number, Rebase::Refused(why))),
            Outcome::Later(why) => told.push((p.number, Rebase::Later(why))),
        }
    }
    (out, told)
}

fn moved(n: u64) -> String {
    format!("#{n} got a new commit while it was rebased; it is taken up again at that commit")
}

/// What a pull request GitHub did not rebase is, from its head read again after GitHub answered
/// (`now`): a head other than the one `seen` is a new commit (or GitHub rebased it after all), the
/// same head is GitHub's refusal, and a head that could not be read tells neither, so that is no
/// try. GitHub's words are shown, never read.
pub fn refused(n: u64, base: &str, seen: &str, now: Result<&str, &str>, why: &str) -> Outcome {
    match now {
        Ok(h) if h != seen => Outcome::Later(moved(n)),
        Ok(_) => Outcome::Refused(format!("GitHub would not rebase it onto {base}: {why}")),
        Err(e) => Outcome::Later(format!("GitHub would not rebase it onto {base}: {why}; its head could not be read again to tell that from a new commit: {e}")),
    }
}

impl Writer {
    /// Rebase one pull request onto the base when it lacks some of it. Whatever goes wrong is this
    /// pull request's own: the build goes on without it. A read that failed or no answer from
    /// GitHub is no try.
    fn rebase_one(&mut self, base_sha: &str, p: &Pr, batch: &[Pr], held: &mut Option<BTreeMap<u64, String>>) -> Outcome {
        self.try_rebase(base_sha, p, batch, held).unwrap_or_else(|e| Outcome::Later(format!("GitHub gave no answer about rebasing it onto {}: {e}", self.0.names.base)))
    }

    /// Err: a read failed or GitHub gave no answer about the rebase. `held`: why each pull request
    /// of the batch may not be pushed into (`core::pushes_held`), asked once, when the first one
    /// needs a rebase.
    fn try_rebase(&mut self, base_sha: &str, p: &Pr, batch: &[Pr], held: &mut Option<BTreeMap<u64, String>>) -> Result<Outcome, String> {
        let repo = self.0.names.repo.clone();
        if !behind(&self.0.get(&Path::repo(&repo).then("/compare").seg(&format!("{base_sha}...{}", p.head_sha)))?)? {
            return Ok(Outcome::AsItIs);
        }
        let first = held.get_or_insert_with(|| crate::core::pushes_held(self, batch, crate::now())).get(&p.number).cloned();
        if let Some(why) = first.or_else(|| crate::core::push_held_now(self, p)) {
            return Ok(Outcome::Later(format!("its branch is not rebased while {why}")));
        }
        let pull_path = Path::repo(&repo).then("/pulls").num(p.number);
        let head_of = |v: &Value| v["head"]["sha"].as_str().map(str::to_string).ok_or_else(|| format!("#{} has no head", p.number));
        let pull = self.0.get(&pull_path)?;
        if head_of(&pull)? != p.head_sha {
            return Ok(Outcome::Later(moved(p.number)));
        }
        let node = pull["node_id"].as_str().ok_or_else(|| format!("#{} has no node id", p.number))?.to_string();
        let (status, answer) = self.send("POST", &Path::lit("/graphql"), Some(rebase_request(&node, &p.head_sha)))?;
        let why = match rebased_from(status, &answer) {
            Rebased::Head(h) if h != p.head_sha => return Ok(Outcome::Rebased(h)),
            Rebased::Head(_) => "it answered with the head the pull request had, so it has not rebased it".to_string(),
            Rebased::Refused(why) => why,
            Rebased::Unanswered(e) => return Err(e),
        };
        let now = self.0.get(&pull_path).and_then(|v| head_of(&v));
        Ok(refused(p.number, &self.0.names.base, &p.head_sha, now.as_deref().map_err(String::as_str), &why))
    }

    /// Rebase what lands (`rebase_each`). What became of each is kept for the core (`Hub::rebased`);
    /// the ones that land are returned at their heads.
    pub(super) fn rebase_all(&mut self, base_sha: &str, prs: &[Pr]) -> Result<Vec<Pr>, String> {
        let lands_one = self.0.way.how.head_lands();
        let mut held = None;
        let (out, told) = rebase_each(prs, lands_one, |p| self.rebase_one(base_sha, p, prs, &mut held));
        self.0.rebase_told = told;
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_rebase_asks_for_a_rebase_at_the_head_that_was_seen() {
        let r = rebase_request("PR_kw1", "abc123");
        let q = r["query"].as_str().unwrap();
        assert!(q.contains("updateMethod: REBASE") && q.contains("expectedHeadOid: $head") && q.contains("pullRequestId: $pr") && q.contains("headRefOid"), "{q}");
        assert_eq!(r["variables"], json!({"pr": "PR_kw1", "head": "abc123"}));
    }

    #[test]
    fn the_answer_is_a_new_head_githubs_refusal_or_no_answer() {
        let ok = json!({"data": {"updatePullRequestBranch": {"pullRequest": {"headRefOid": "new1"}}}});
        assert!(matches!(rebased_from(200, &ok), Rebased::Head(h) if h == "new1"));
        // An error of the mutation's own field is GitHub's word about this pull request.
        let refused = json!({"data": {"updatePullRequestBranch": null}, "errors": [{"type": "UNPROCESSABLE", "path": ["updatePullRequestBranch"], "message": "Merge conflict during rebase"}]});
        assert!(matches!(rebased_from(200, &refused), Rebased::Refused(w) if w == "Merge conflict during rebase"));
        // A rate limit, an error of the whole request (a timeout), another status, nothing: no answer.
        let limited = json!({"errors": [{"type": "RATE_LIMITED", "path": ["updatePullRequestBranch"], "message": "API rate limit exceeded"}]});
        let timeout = json!({"errors": [{"message": "Something went wrong while executing your query. This may be the result of a timeout"}]});
        for (status, answer) in [(200, limited), (200, timeout), (502, Value::Null), (429, json!({"message": "secondary rate limit"})), (403, json!({"message": "secondary rate limit"})), (200, json!({"data": {}})), (200, ok)] {
            let unanswered = matches!(rebased_from(status, &answer), Rebased::Unanswered(_));
            assert_eq!(unanswered, status != 200 || answer["data"]["updatePullRequestBranch"].is_null(), "{status} {answer}");
        }
    }

    #[test]
    fn only_the_error_types_github_gives_for_a_refusal_count_any_other_error_of_the_mutation_is_no_try() {
        let answer = |kind: Option<&str>, why: &str| {
            let mut e = json!({"path": ["updatePullRequestBranch"], "message": why});
            if let Some(k) = kind {
                e["type"] = json!(k);
            }
            json!({"data": {"updatePullRequestBranch": null}, "errors": [e]})
        };
        // A conflict, a head that moved, no right to push to the branch: GitHub's word about it.
        for (kind, why) in [("UNPROCESSABLE", "Merge conflict during rebase"), ("UNPROCESSABLE", "head moved"), ("UNPROCESSABLE", "Expected head sha did not match"), ("FORBIDDEN", "Resource not accessible by integration")] {
            assert!(matches!(rebased_from(200, &answer(Some(kind), why)), Rebased::Refused(w) if w == why), "{kind}: {why}");
        }
        // Anything else on the mutation's own field says nothing about this pull request.
        for (kind, why) in [(Some("INTERNAL"), "Something went wrong"), (Some("SERVICE_UNAVAILABLE"), "try again"), (Some("TIMEOUT"), "timed out"), (Some("NOT_FOUND"), "no such pull request"), (Some("RATE_LIMITED"), "API rate limit exceeded"), (None, "Something went wrong while executing your query")] {
            assert!(matches!(rebased_from(200, &answer(kind, why)), Rebased::Unanswered(w) if w == why), "{kind:?}: {why}");
        }
    }

    fn pr(n: u64) -> Pr {
        Pr { number: n, head_sha: format!("h{n}") }
    }

    #[test]
    fn one_that_cannot_be_rebased_is_told_and_the_rest_go_on() {
        let (out, told) = rebase_each(&[pr(1), pr(2), pr(3), pr(4)], false, |p| match p.number {
            1 => Outcome::Refused("GitHub would not rebase it onto main: conflict".into()),
            2 => Outcome::Rebased("r2".into()),
            3 => Outcome::Later("GitHub gave no answer about rebasing it onto main: 502".into()),
            _ => Outcome::AsItIs,
        });
        assert_eq!(out, [Pr { number: 2, head_sha: "r2".into() }, pr(4)]);
        let later = Rebase::Later("GitHub gave no answer about rebasing it onto main: 502".into());
        assert_eq!(told, [(1, Rebase::Refused("GitHub would not rebase it onto main: conflict".into())), (2, Rebase::Head("r2".into())), (3, later)]);
    }

    #[test]
    fn when_the_head_lands_only_the_first_that_can_land_is_rebased() {
        let mut asked = Vec::new();
        let (out, told) = rebase_each(&[pr(1), pr(2), pr(3)], true, |p| {
            asked.push(p.number);
            if p.number == 1 { Outcome::Refused("no".into()) } else { Outcome::Rebased(format!("r{}", p.number)) }
        });
        assert_eq!(asked, [1, 2], "the third is not rebased: it would not land");
        assert_eq!(out, [Pr { number: 2, head_sha: "r2".into() }]);
        assert_eq!(told.len(), 2);
    }

    #[test]
    fn a_refusal_is_told_from_the_head_read_again_never_from_githubs_words() {
        let held = |now: Result<&str, &str>, why: &str| refused(7, "main", "h7", now, why);
        // GitHub's words name a moved head, but the head is the one seen: GitHub refused.
        assert_eq!(held(Ok("h7"), "Expected head sha did not match"), Outcome::Refused("GitHub would not rebase it onto main: Expected head sha did not match".into()));
        // Any words, a head that moved: a new commit (or GitHub rebased it after all), taken up at it.
        assert!(matches!(held(Ok("h8"), "Merge conflict"), Outcome::Later(w) if w.starts_with("#7 got a new commit while it was rebased")));
        // A head that could not be read again tells neither: no try.
        let Outcome::Later(unread) = held(Err("GET /pulls/7: 502"), "conflict") else { panic!("an unread head counted") };
        assert!(unread.starts_with("GitHub would not rebase it onto main: conflict") && unread.contains("502"), "{unread}");
    }

    use super::super::fake::{self, GitHub, Shared};
    use crate::core::Hub;
    use crate::method::How;
    use std::sync::{Arc, Mutex};

    /// #1 behind `main`; with `conflict`, `main` changed its file too, so GitHub refuses the rebase.
    fn behind_main(conflict: bool) -> GitHub {
        let mut g = GitHub::new();
        g.pr(1, &[("a", "1")]);
        g.push_main(&[(if conflict { "a" } else { "m" }, "2")]);
        g
    }

    /// One build of #1 that rebases it, with request `fail` answered so: what the core is told, and
    /// every request made.
    fn rebase_told(mut g: GitHub, fail: Option<(usize, u16)>) -> (Vec<(u64, Rebase)>, Vec<String>) {
        // One record of GitHub's limits is the process's: a run that heard a limit starts the next one clean.
        let _ = crate::gh::limit::Limits::for_test();
        let base = g.refs["main"].clone();
        g.fail_at = fail;
        let s: Shared = Arc::new(Mutex::new(g));
        let mut w = fake::writer(&s, How { update_rebase: true, ..How::default() });
        let _ = w.build(&base, &[pr(1)]);
        let told = w.rebased();
        let asked = s.lock().unwrap().requests.clone();
        (told, asked)
    }

    #[test]
    fn only_githubs_answer_at_an_unmoved_head_counts_never_a_failed_request() {
        for conflict in [false, true] {
            let (told, asked) = rebase_told(behind_main(conflict), None);
            // The rebase's requests: compare; what holds a push into the pull request's branch (the
            // freezing issue, and the listing for the facts a freeze judges: in a pass it is read
            // already); the pull request; the mutation; after a refusal the pull request read again.
            let ours = asked.iter().position(|r| r == "GET /repos/o/r/pulls/1").unwrap() + 2 + usize::from(conflict);
            assert_eq!(asked[ours - 1 - usize::from(conflict)], "POST /graphql", "{asked:?}");
            assert_eq!(asked[..ours].iter().filter(|r| r.starts_with("GET")).count(), 4 + usize::from(conflict), "{asked:?}");
            assert_eq!(matches!(told.as_slice(), [(1, Rebase::Refused(_))]), conflict, "{told:?}");
            for at in 0..ours {
                for status in [0, 502, 429] {
                    let (told, _) = rebase_told(behind_main(conflict), Some((at, status)));
                    assert!(matches!(told.as_slice(), [(1, Rebase::Later(_))]), "request {at} ({}) answered {status}: {told:?}", asked[at]);
                }
            }
        }
    }

    #[test]
    fn a_head_is_behind_when_the_base_has_commits_it_lacks() {
        assert!(behind(&json!({"behind_by": 2, "ahead_by": 1})).unwrap());
        assert!(!behind(&json!({"behind_by": 0, "ahead_by": 3})).unwrap());
        assert!(behind(&json!({"message": "Not Found"})).is_err());
    }
}
