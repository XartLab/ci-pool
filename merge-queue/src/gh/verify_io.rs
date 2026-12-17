//! Reading what a person changed in the pull requests chains run through, without walking the chains again:
//! one GraphQL request (one point) reads up to 50 of them, and a chain that remembers one of them as something
//! else is marked to be found out again (`StackIo::saw`). Every pass reads the next `VERIFY_MEMBERS` remembered
//! members in rotation; the pull requests at the front of the queue are read every step (`Hub::fresh`), and
//! right before a batch is built and before the base moves (`core::gate::fresh_split`, which asks the shared
//! reader's `Hub::fresh`; the answer reaches `StackIo::saw` there too).
use super::stack_io::StackIo;
use crate::core::{Labelled, PrState};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};

/// A pull request of a chain as it was when the chain was found.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Seen {
    pub number: u64,
    pub base: String,
    pub head: String,
}

/// How many remembered members one pass reads in rotation: `VERIFY_REQUESTS` requests of `VERIFY_EACH`
/// pull requests. A chain at the front is read by `Hub::fresh` every step; the rest is read once in
/// about `members / VERIFY_MEMBERS` passes, so a person's change anywhere is seen within that.
pub const VERIFY_REQUESTS: usize = 4;
pub const VERIFY_EACH: usize = 50;
pub const VERIFY_MEMBERS: usize = VERIFY_REQUESTS * VERIFY_EACH;

/// The query that reads these pull requests: aliased `pullRequest(number:)`, one point for up to 50.
fn looks_query(numbers: &[u64]) -> String {
    let each: Vec<String> = numbers.iter().map(|n| format!("p{n}: pullRequest(number: {n}) {{ number state merged baseRefName headRefOid updatedAt labels(first: 100) {{ nodes {{ name }} }} }}")).collect();
    format!("query($o:String!,$r:String!){{repository(owner:$o,name:$r){{ {} }}}}", each.join(" "))
}

/// How many pull requests of a pass whose chunk was answered with an error are asked again one by one: what is
/// left after that is not asked again this pass.
pub const SINGLE_MAX: usize = 50;

/// What `looks` came to.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Looked {
    pub seen: BTreeMap<u64, Labelled>,
    /// Asked about and not known to GitHub any more (NOT_FOUND: deleted, transferred).
    pub gone: BTreeSet<u64>,
    /// Asked about and answered with an error even when asked alone, with what it said.
    pub failed: BTreeMap<u64, String>,
}

/// One request for these numbers: what it gave, the numbers GitHub does not know, and the first error that is
/// not "not found" (a rate limit is an error of the whole call, not of a number).
fn ask(post: &mut dyn FnMut(&str, &Value) -> Result<Value, String>, owner: &str, name: &str, chunk: &[u64]) -> Result<(BTreeMap<u64, Labelled>, BTreeSet<u64>, Option<String>), String> {
    let v = post(&looks_query(chunk), &json!({"o": owner, "r": name}))?;
    let (mut gone, mut bad) = (BTreeSet::new(), None);
    for e in v["errors"].as_array().map(Vec::as_slice).unwrap_or(&[]) {
        let said = || format!("graphql: {}", e.to_string().chars().take(200).collect::<String>());
        match e["type"].as_str() {
            Some("NOT_FOUND") => {
                // Named by its path: ["repository", "p<number>"].
                if let Some(n) = e["path"][1].as_str().and_then(|a| a.strip_prefix('p')).and_then(|n| n.parse::<u64>().ok()) {
                    gone.insert(n);
                }
            }
            Some("RATE_LIMITED") => return Err(said()),
            _ => {
                bad.get_or_insert_with(said);
            }
        }
    }
    let mut seen = BTreeMap::new();
    for n in chunk {
        let node = &v["data"]["repository"][format!("p{n}")];
        if node.is_null() {
            continue;
        }
        let state = node["state"].as_str().unwrap_or("");
        seen.insert(
            *n,
            Labelled {
                number: *n,
                state: if node["merged"].as_bool() == Some(true) || state == "MERGED" {
                    PrState::Merged
                } else if state == "OPEN" {
                    PrState::Open
                } else {
                    PrState::Closed
                },
                base: node["baseRefName"].as_str().unwrap_or("").to_string(),
                head: node["headRefOid"].as_str().unwrap_or("").to_string(),
                updated: node["updatedAt"].as_str().unwrap_or("").to_string(),
                labels: node["labels"]["nodes"].as_array().map(|l| l.iter().filter_map(|x| x["name"].as_str().map(str::to_string)).collect()).unwrap_or_default(),
                ..Labelled::default()
            },
        );
    }
    // A pull request GitHub gave nothing for, and no error says why, is not known to it either.
    if bad.is_none() {
        gone.extend(chunk.iter().filter(|n| !seen.contains_key(n)));
    }
    Ok((seen, gone, bad))
}

/// What GitHub says of these pull requests now (see `Hub::fresh`): `post` sends a GraphQL query with its
/// variables and gives the whole answer, `errors` included. A number GitHub does not know is in `gone`. When a
/// request is answered with an error that is not "not found", the numbers it did not give are asked again one
/// by one (at most `SINGLE_MAX` in all), and the ones that fail alone are in `failed`: one number that keeps
/// failing does not make the others unreadable. An `Err` is a request that did not go through, or a rate limit.
pub fn looks(post: &mut dyn FnMut(&str, &Value) -> Result<Value, String>, repo: &str, numbers: &[u64]) -> Result<Looked, String> {
    let (owner, name) = repo.split_once('/').ok_or("repository name has no owner")?;
    let (mut out, mut singles) = (Looked::default(), 0);
    for chunk in numbers.chunks(VERIFY_EACH) {
        let (seen, gone, bad) = ask(post, owner, name, chunk)?;
        out.seen.extend(seen);
        out.gone.extend(gone);
        let Some(first) = bad else { continue };
        let left: Vec<u64> = chunk.iter().copied().filter(|n| !out.seen.contains_key(n) && !out.gone.contains(n)).collect();
        for n in left {
            if singles >= SINGLE_MAX {
                out.failed.insert(n, format!("{first} (not asked alone: {SINGLE_MAX} were already asked one by one in this pass)"));
                continue;
            }
            singles += 1;
            let (seen, gone, bad) = ask(post, owner, name, &[n])?;
            match bad {
                Some(why) => {
                    out.failed.insert(n, why);
                }
                None => {
                    out.seen.extend(seen);
                    out.gone.extend(gone);
                }
            }
        }
    }
    Ok(out)
}

/// What one pass of the rotation read.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Rotated {
    pub read: usize,
    /// Members that could not be read even alone, with what GitHub said: their chains are walked again.
    pub failed: BTreeMap<u64, String>,
}

/// What a person is told about members the rotation could not read, or nothing.
pub fn failed_note(r: &Rotated) -> Option<String> {
    if r.failed.is_empty() {
        return None;
    }
    let list = r.failed.iter().map(|(n, why)| format!("#{n}: {why}")).collect::<Vec<_>>().join("; ");
    Some(format!("a pull request a chain runs through could not be read, so the chains that run through it are walked again and the rotation goes on: {list}"))
}

impl StackIo {
    /// What GitHub says now of pull requests chains run through: a chain one of whose remembered members is no
    /// longer open, is merged, stands on another base or is at another commit, is no longer known to GitHub
    /// (`gone`) or could not be read (`failed`) is not what was found. It is asked again before anything else
    /// (see `ask_order`), and stands until it is. Says how many it marked.
    pub fn saw_looked(&mut self, seen: &BTreeMap<u64, Labelled>, unknown: &BTreeSet<u64>) -> usize {
        let mut marked = 0;
        self.walks.for_each_mut(|_, w| {
            let differs = w.members.iter().any(|m| unknown.contains(&m.number) || seen.get(&m.number).is_some_and(|f| f.state != PrState::Open || f.base != m.base || f.head != m.head));
            if differs && !w.dirty {
                w.dirty = true;
                marked += 1;
            }
        });
        marked
    }

    /// What the shared reader's `Hub::fresh` answered for `asked` (what it gives is every one that exists; a
    /// number it leaves out is not known to GitHub): the chains that remember one of them as something else
    /// are marked like `saw_looked` does.
    pub fn saw(&mut self, found: &[Labelled], asked: &[u64]) -> usize {
        let seen: BTreeMap<u64, Labelled> = found.iter().map(|f| (f.number, f.clone())).collect();
        let unknown: BTreeSet<u64> = asked.iter().copied().filter(|n| !seen.contains_key(n)).collect();
        self.saw_looked(&seen, &unknown)
    }

    /// Read these pull requests (see `looks`) and mark the chains that remember one of them as something else.
    pub fn verify(&mut self, post: &mut dyn FnMut(&str, &Value) -> Result<Value, String>, repo: &str, numbers: &[u64]) -> Result<Looked, String> {
        let l = looks(post, repo, numbers)?;
        let unknown: BTreeSet<u64> = l.gone.iter().copied().chain(l.failed.keys().copied()).collect();
        self.saw_looked(&l.seen, &unknown);
        Ok(l)
    }

    /// One pass of the rotation: the next `VERIFY_MEMBERS` remembered members are read, so a person's change
    /// anywhere in a chain is seen within `members / VERIFY_MEMBERS` passes. A member that cannot be read, even
    /// alone, is reported and passed by; a request that did not go through leaves the rotation where it was.
    pub fn rotate(&mut self, post: &mut dyn FnMut(&str, &Value) -> Result<Value, String>, repo: &str) -> Result<Rotated, String> {
        let before = self.cursor;
        let nums = self.next_members(VERIFY_MEMBERS);
        if nums.is_empty() {
            return Ok(Rotated::default());
        }
        match self.verify(post, repo, &nums) {
            Ok(l) => Ok(Rotated { read: nums.len(), failed: l.failed }),
            Err(e) => {
                self.cursor = before;
                Err(e)
            }
        }
    }

    /// The next `max` remembered members to read, in rotation (the numbers in order, from where the last
    /// pass stopped, and round again): every member of every chain is read once in `members / max` passes.
    pub fn next_members(&mut self, max: usize) -> Vec<u64> {
        let mut all: BTreeSet<u64> = BTreeSet::new();
        self.walks.iter().for_each(|(_, w)| all.extend(w.members.iter().map(|m| m.number)));
        let all: Vec<u64> = all.into_iter().collect();
        let start = all.partition_point(|n| *n <= self.cursor);
        let mut out: Vec<u64> = all[start..].iter().take(max).copied().collect();
        if out.len() < max {
            out.extend(all[..start].iter().take(max - out.len()).copied());
        }
        self.cursor = if out.len() == all.len() || out.is_empty() { 0 } else { *out.last().unwrap_or(&0) };
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gh::stack_io::{chains, labelled_all, ready_with, Fetched, WALK_FOR};
        use crate::gh::wire::Path;
    use crate::protect::Answer;
    use std::cell::RefCell;
    use std::rc::Rc;

    fn pr(n: u64, base: &str, head: &str, labels: &[&str], body: &str) -> Value {
        json!({"number": n, "state": "open", "draft": false, "title": format!("title {n}"), "user": {"login": "alice"}, "body": body,
               "base": {"ref": base, "repo": {"full_name": "o/r"}}, "head": {"sha": format!("s{n}"), "ref": head, "repo": {"full_name": "o/r"}},
               "labels": labels.iter().map(|l| json!({"name": l})).collect::<Vec<_>>()})
    }

    /// A repository whose pull requests a person changes between passes (`edit`). Each read is answered the way
    /// GitHub answers it from what they are now: the listing of a label, `pulls/N`, the lookup of a head branch
    /// (any state), and GraphQL `pullRequest(number:)` aliases. Anything else is a failure of the test.
    #[derive(Clone)]
    struct Live {
        prs: Rc<RefCell<BTreeMap<u64, Value>>>,
        /// Lookups of a head branch (a link of a chain) so far.
        links: Rc<RefCell<usize>>,
        /// How many pull requests each GraphQL request was for.
        gql: Rc<RefCell<Vec<usize>>>,
        /// Pull requests GitHub answers an error for whenever a request asks for one of them (and gives no data).
        bad: Rc<RefCell<BTreeSet<u64>>>,
    }

    impl Live {
        fn new(prs: Vec<Value>) -> Live {
            let prs = prs.into_iter().map(|p| (p["number"].as_u64().unwrap(), p)).collect();
            Live { prs: Rc::new(RefCell::new(prs)), links: Rc::default(), gql: Rc::default(), bad: Rc::default() }
        }
        fn edit(&self, n: u64, f: impl FnOnce(&mut Value)) {
            f(self.prs.borrow_mut().get_mut(&n).unwrap());
        }
        /// The pull request is gone (deleted, transferred): GitHub does not know the number.
        fn delete(&self, n: u64) {
            self.prs.borrow_mut().remove(&n);
        }
        fn close(&self, n: u64) {
            self.edit(n, |p| p["state"] = json!("closed"));
        }
        fn merge(&self, n: u64) {
            self.edit(n, |p| {
                p["state"] = json!("closed");
                p["merged_at"] = json!("2026-01-01T00:00:00Z");
            });
        }
        fn get(&self) -> impl FnMut(&Path) -> Answer {
            let me = self.clone();
            move |path: &Path| {
                let path = path.as_str();
                let prs = me.prs.borrow();
                if let Some(rest) = path.strip_prefix("/repos/o/r/issues?") {
                    let page: usize = rest.rsplit("page=").next().unwrap().parse().unwrap();
                    let items: Vec<Value> = prs
                        .values()
                        .filter(|p| p["state"] == "open" && p["labels"].as_array().unwrap().iter().any(|l| l["name"] == "ready-to-merge"))
                        .skip((page - 1) * 100)
                        .take(100)
                        .map(|p| json!({"number": p["number"], "pull_request": {}}))
                        .collect();
                    return Answer::new(200, Value::Array(items));
                }
                if let Some(n) = path.strip_prefix("/repos/o/r/pulls/").and_then(|n| n.parse::<u64>().ok()) {
                    return Answer::new(200, prs.get(&n).cloned().unwrap_or(Value::Null));
                }
                if let Some(head) = path.strip_prefix("/repos/o/r/pulls?state=all&head=o%3A").and_then(|r| r.split('&').next()) {
                    *me.links.borrow_mut() += 1;
                    return Answer::new(200, Value::Array(prs.values().filter(|p| p["head"]["ref"].as_str() == Some(head)).cloned().collect()));
                }
                panic!("the queue asked for {path}")
            }
        }
        fn post(&self) -> impl FnMut(&str, &Value) -> Result<Value, String> {
            let me = self.clone();
            move |query: &str, _vars: &Value| {
                let asked: Vec<u64> = query.split("pullRequest(number: ").skip(1).map(|r| r.split(')').next().unwrap().parse().unwrap()).collect();
                me.gql.borrow_mut().push(asked.len());
                if asked.iter().any(|n| me.bad.borrow().contains(n)) {
                    return Ok(json!({"data": null, "errors": [{"type": "INTERNAL", "message": "something went wrong"}]}));
                }
                let (prs, mut node, mut errors) = (me.prs.borrow(), serde_json::Map::new(), Vec::new());
                for n in asked {
                    match prs.get(&n) {
                        None => {
                            node.insert(format!("p{n}"), Value::Null);
                            errors.push(json!({"type": "NOT_FOUND", "path": ["repository", format!("p{n}")]}));
                        }
                        Some(p) => {
                            let state = if p["merged_at"].is_string() { "MERGED" } else if p["state"] == "open" { "OPEN" } else { "CLOSED" };
                            node.insert(
                                format!("p{n}"),
                                json!({"number": n, "state": state, "merged": p["merged_at"].is_string(), "baseRefName": p["base"]["ref"], "headRefOid": p["head"]["sha"], "updatedAt": "", "labels": {"nodes": p["labels"].clone()}}),
                            );
                        }
                    }
                }
                let mut v = json!({"data": {"repository": Value::Object(node)}});
                if !errors.is_empty() {
                    v["errors"] = Value::Array(errors);
                }
                Ok(v)
            }
        }
    }

    /// What one pass of the reader comes to, in the order `Reader::ready` does it: the rotation first, then the
    /// labelled ones, the chains below them, and the queue.
    struct Pass {
        queue: BTreeSet<u64>,
        fetched: Fetched,
        /// Lookups of a link, and GraphQL requests, made by this pass.
        links: usize,
        gql: usize,
    }

    fn pass(live: &Live, io: &mut StackIo) -> Pass {
        let (links, gql) = (*live.links.borrow(), live.gql.borrow().len());
        io.rotate(&mut live.post(), "o/r").unwrap();
        let mut get = live.get();
        let all = labelled_all(&mut get, "o/r", "ready-to-merge").unwrap();
        let fetched = chains(&mut get, &all, "o/r", "main", true, &mut io.walks, WALK_FOR);
        let (ready, _) = ready_with(&fetched.pulls, "main", "ready-to-merge", "o/r", true, &[], Some(&fetched.roots));
        Pass { queue: ready.iter().map(|p| p.number).collect(), fetched, links: *live.links.borrow() - links, gql: live.gql.borrow().len() - gql }
    }

    /// #1 labelled, standing on #2001, which carries no label (it is in the queue because #1 is).
    fn pair() -> Live {
        Live::new(vec![pr(2001, "main", "lo1", &[], ""), pr(1, "lo1", "hi1", &["ready-to-merge"], "Depends-On: #2001")])
    }

    fn io() -> StackIo {
        let mut io = StackIo::default();
        io.on = true;
        io
    }

    #[test]
    fn a_parent_a_person_closed_leaves_the_queue_with_its_child_in_the_next_pass_not_when_the_walk_is_old() {
        let (live, mut io) = (pair(), io());
        assert_eq!(pass(&live, &mut io).queue, BTreeSet::from([1, 2001]));
        // Nothing changed: the walk is believed, nothing is walked again, and the parent is read once (one request).
        let again = pass(&live, &mut io);
        assert_eq!((again.queue.clone(), again.links, again.gql), (BTreeSet::from([1, 2001]), 0, 1));
        // A person closes #2001 (its label was never there to take off). Nothing about #1 changed: its stamp is the same.
        live.close(2001);
        let seen = pass(&live, &mut io);
        assert!(seen.queue.is_empty(), "#1 stands on a branch of a closed pull request: {:?}", seen.queue);
        assert_eq!((seen.links, seen.gql), (1, 1));
    }

    #[test]
    fn a_parent_a_person_pointed_elsewhere_or_merged_or_pushed_to_is_seen_in_the_next_pass() {
        for what in ["retargeted", "merged", "pushed"] {
            let (live, mut io) = (pair(), io());
            assert_eq!(pass(&live, &mut io).queue, BTreeSet::from([1, 2001]));
            match what {
                "retargeted" => live.edit(2001, |p| p["base"]["ref"] = json!("other")),
                "merged" => live.merge(2001),
                _ => live.edit(2001, |p| p["head"]["sha"] = json!("new")),
            }
            let seen = pass(&live, &mut io);
            assert_eq!(seen.links, 1, "{what}: the chain was walked again");
            match what {
                // Its parent landed: #1 is left on a branch that no longer matters and waits to be pointed at `main`.
                "merged" => assert!(seen.queue.is_empty() && seen.fetched.stranded.contains_key(&1), "{what}: {:?}", seen.queue),
                "retargeted" => assert!(seen.queue.is_empty(), "{what}: {:?}", seen.queue),
                // A new commit does not take it out of the queue: the batch built on the old one is called off by its head.
                _ => assert_eq!(seen.queue, BTreeSet::from([1, 2001]), "{what}"),
            }
        }
    }

    #[test]
    fn what_a_person_changed_that_the_chain_does_not_depend_on_does_not_walk_it_again() {
        let (live, mut io) = (pair(), io());
        pass(&live, &mut io);
        // A label on the parent, a title and a failed rotation read: nothing the walk is made of.
        live.edit(2001, |p| {
            p["labels"] = json!([{"name": "bug"}]);
            p["title"] = json!("another title");
        });
        let seen = pass(&live, &mut io);
        assert_eq!((seen.links, seen.queue), (0, BTreeSet::from([1, 2001])));
        let mut down = |_: &str, _: &Value| -> Result<Value, String> { Err("graphql: 502".into()) };
        assert_eq!(io.rotate(&mut down, "o/r").unwrap_err(), "graphql: 502");
        assert_eq!(pass(&live, &mut io).links, 0);
    }

    /// 1000 tops, each on an unlabelled pull request that stands on an unlabelled one of its own: 2 links each.
    fn thousand_tops_with_two_links() -> Live {
        let mut prs = Vec::new();
        for n in 1..=1000u64 {
            prs.push(pr(2000 + n, "main", &format!("lo{n}"), &[], ""));
            prs.push(pr(3000 + n, &format!("lo{n}"), &format!("mid{n}"), &[], &format!("Depends-On: #{}", 2000 + n)));
            prs.push(pr(n, &format!("mid{n}"), &format!("hi{n}"), &["ready-to-merge"], &format!("Depends-On: #{}", 3000 + n)));
        }
        Live::new(prs)
    }

    #[test]
    fn the_rotation_is_sent_through_the_readers_own_throttle_and_a_limit_it_is_told_holds_it_back_once_said() {
        use crate::gh::reader_http::{reader, serve};
        let (live, mut io) = (pair(), io());
        pass(&live, &mut io);
        assert!(!io.next_members(50).is_empty(), "the pass remembered the members of its chains");
        io.cursor = 0;
        // GitHub answers the first request with the last of the graphql allowance: the next one waits for its reset.
        let reset = crate::gh::epoch() + 90;
        let s = serve(move |_| (200, vec![("x-ratelimit-remaining", "0".into()), ("x-ratelimit-reset", reset.to_string()), ("x-ratelimit-resource", "graphql".into())], "{\"data\":{\"repository\":{}}}".into()));
        let mut r = reader(&s, "main");
        r.stack = io;
        r.verify_rotation();
        assert_eq!((s.count(), r.calls, r.note.take()), (1, 1, None), "the first rotation is one request through post_graphql");
        let waiting = r.shared().waiting(crate::gh::clock::Mono::now()).expect("the reader was told to wait");
        assert!(waiting.why.contains("graphql"), "{waiting:?}");
        // The next passes' rotations are not sent while it lasts; the first says so, the next ones do not say it again.
        let at = r.stack.cursor;
        r.verify_rotation();
        let said = r.note.take().expect("said once");
        assert!(said.contains("not sent") && said.contains("tried again next pass"), "{said}");
        r.verify_rotation();
        assert_eq!((s.count(), r.calls, r.note.take(), r.stack.cursor), (1, 1, None, at), "nothing more went out, nothing was said again, and the rotation stayed where it was");
        // Reads are another allowance and are not held.
        assert!(r.shared().blocks("core", crate::gh::clock::Mono::now()).is_none());
    }

    #[test]
    fn at_a_thousand_tops_a_pass_costs_four_graphql_requests_and_a_change_far_back_is_seen_within_ten_passes() {
        let (live, mut io) = (thousand_tops_with_two_links(), io());
        // Finding every chain costs what it did (120 lookups a pass); that is not what is counted here.
        let mut passes = 0;
        while pass(&live, &mut io).fetched.roots.len() < 1000 || passes < 12 {
            passes += 1;
            assert!(passes < 40, "the chains were never all found");
        }
        // Steady state: nothing changed, so a pass walks nothing and reads 4 x 50 of the 2000 remembered members.
        let steady = pass(&live, &mut io);
        assert_eq!((steady.links, steady.gql, steady.queue.len()), (0, 4, 3000));
        assert!(live.gql.borrow().iter().rev().take(4).all(|n| *n == 50));
        // A person closes a pull request below a top: how many passes until the queue stops returning that top.
        // The rotation reads the members in order of number, 200 a pass. #4000 is the last of 2000: with the rotation
        // at its start that is the longest wait there is (10 passes); #2001 is the first (1 pass).
        let mut passes_until = |changed: u64, top: u64| {
            io.cursor = 0;
            live.close(changed);
            for i in 1..=15 {
                let p = pass(&live, &mut io);
                assert!(p.gql == 4 && p.links <= 120, "pass {i}: {} GraphQL, {} links", p.gql, p.links);
                if !p.queue.contains(&top) {
                    return i;
                }
            }
            panic!("#{changed} was never seen");
        };
        assert_eq!((passes_until(4000, 1000), passes_until(2001, 1)), (10, 1));
        println!("a change at the far end of 2000 members was seen after 10 passes, at the near end after 1; a pass with nothing to walk made 4 GraphQL requests of 50 and 0 lookups");
    }

    #[test]
    fn a_member_that_keeps_failing_does_not_stop_the_rotation_and_is_passed_by_with_its_chain_walked_again() {
        let (live, mut io) = (thousand_tops_with_two_links(), io());
        let mut passes = 0;
        while pass(&live, &mut io).fetched.roots.len() < 1000 || passes < 12 {
            passes += 1;
            assert!(passes < 40, "the chains were never all found");
        }
        // GitHub answers an error to every request that asks for #2005 (the sixth of the first chunk).
        live.bad.borrow_mut().insert(2005);
        io.cursor = 0;
        let mut post = live.post();
        let before = live.gql.borrow().len();
        let r = io.rotate(&mut post, "o/r").unwrap();
        let asked = live.gql.borrow().len() - before;
        assert_eq!((r.read, r.failed.keys().copied().collect::<Vec<_>>()), (200, vec![2005]));
        // 4 chunks, and the 50 numbers of the chunk that failed asked one by one (never more than that in a pass).
        assert_eq!(asked, 4 + SINGLE_MAX, "{:?}", &live.gql.borrow()[before..]);
        assert_eq!(io.cursor, 2200, "the rotation went past it");
        // The chain that runs through it is walked again at the next opportunity (#5 stands on #3005 on #2005: 2 links).
        let walked = pass(&live, &mut io);
        assert_eq!(walked.links, 2, "#5's chain");
        assert_eq!(walked.queue.len(), 3000);
        // And the rotation reaches the far end of the round: a change to #4000 is seen after 10 passes from the start.
        io.cursor = 0;
        live.close(4000);
        let mut seen_after = None;
        for i in 1..=12 {
            let p = pass(&live, &mut io);
            if !p.queue.contains(&1000) {
                seen_after = Some(i);
                break;
            }
        }
        assert_eq!(seen_after, Some(10), "the rotation never got past #2005");
    }

    #[test]
    fn a_failing_member_is_said_in_words_and_a_rate_limit_is_not_asked_about_one_by_one() {
        let mut r = Rotated::default();
        assert_eq!(failed_note(&r), None);
        r.failed.insert(2005, "graphql: boom".into());
        r.failed.insert(2007, "graphql: boom".into());
        let said = failed_note(&r).unwrap();
        assert!(said.contains("#2005: graphql: boom") && said.contains("#2007") && said.contains("walked again"), "{said}");
        // A rate limit is an error of the whole call: nothing is asked again, and the rotation stays where it was.
        let live = thousand_tops_with_two_links();
        let mut io = io();
        while pass(&live, &mut io).fetched.roots.len() < 1000 {}
        io.cursor = 0;
        let mut limited = |_: &str, _: &Value| -> Result<Value, String> { Ok(json!({"errors": [{"type": "RATE_LIMITED", "message": "slow down"}]})) };
        assert!(io.rotate(&mut limited, "o/r").unwrap_err().contains("RATE_LIMITED"));
        assert_eq!(io.cursor, 0);
    }

    #[test]
    fn a_remembered_parent_github_no_longer_knows_makes_its_walk_dirty_at_once() {
        let (live, mut io) = (pair(), io());
        assert_eq!(pass(&live, &mut io).queue, BTreeSet::from([1, 2001]));
        // #2001 is deleted (or the repository moved): GitHub answers NOT_FOUND for the number. Nothing about #1 changed.
        live.delete(2001);
        let seen = pass(&live, &mut io);
        assert_eq!((seen.links, seen.gql), (1, 1), "the chain was walked again in this pass");
        assert!(seen.queue.is_empty(), "{:?}", seen.queue);
    }

    #[test]
    fn the_rotation_reads_every_remembered_member_once_a_round_and_a_failed_read_leaves_it_where_it_was() {
        let (live, mut io) = (thousand_tops_with_two_links(), io());
        while pass(&live, &mut io).fetched.roots.len() < 1000 {}
        io.cursor = 0;
        let mut read = BTreeSet::new();
        for _ in 0..10 {
            let n = io.next_members(VERIFY_MEMBERS);
            assert_eq!(n.len(), 200);
            assert!(read.is_disjoint(&n.iter().copied().collect()), "no member twice in a round");
            read.extend(n);
        }
        assert_eq!(read.len(), 2000);
        // Round again from the start.
        assert_eq!(io.next_members(3), vec![2001, 2002, 2003]);
        assert_eq!(io.cursor, 2003);
        // A read that failed is not skipped: the next pass takes the same ones.
        let mut down = |_: &str, _: &Value| -> Result<Value, String> { Err("graphql: 502".into()) };
        let before = io.cursor;
        assert!(io.rotate(&mut down, "o/r").is_err());
        assert_eq!(io.cursor, before);
    }

    #[test]
    fn one_graphql_request_reads_up_to_fifty_pull_requests_and_leaves_out_what_github_does_not_know() {
        let live = Live::new((1..=120u64).map(|n| pr(n, "main", &format!("b{n}"), &["ready-to-merge", "x"], "")).collect());
        let mut post = live.post();
        let mut numbers: Vec<u64> = (1..=120).collect();
        numbers.push(9999);
        let got = looks(&mut post, "o/r", &numbers).unwrap();
        assert_eq!(*live.gql.borrow(), vec![50, 50, 21]);
        assert_eq!((got.seen.len(), got.gone.iter().copied().collect::<Vec<_>>(), got.failed.len()), (120, vec![9999], 0), "#9999 does not exist and is not an error");
        assert_eq!(got.seen[&7], Labelled { number: 7, state: PrState::Open, base: "main".into(), head: "s7".into(), labels: vec!["ready-to-merge".into(), "x".into()], ..Labelled::default() });
        assert!(looks_query(&[7]).contains("labels(first: 100)"));
        // Any other error is an error: nothing is judged from half an answer.
        let mut broken = |_: &str, _: &Value| -> Result<Value, String> { Ok(json!({"errors": [{"type": "RATE_LIMITED", "message": "slow down"}]})) };
        assert!(looks(&mut broken, "o/r", &[1]).unwrap_err().contains("RATE_LIMITED"));
    }
}
