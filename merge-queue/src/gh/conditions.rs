//! Where the rules of `crate::rules` meet GitHub: the reasons a pull request does not enter or may
//! not land under the queue's conditions and merge protections.
use super::wire::Path;
use super::{Pr, Reader, decisions_from, review_query};
use crate::core::gate;
use crate::protect;
use serde_json::json;
use std::collections::BTreeMap;
use crate::rules::facts::Facts;
use crate::rules::{Rules, State};
use crate::depends;
use queue_settings::InjectionMode;
use serde_json::Value;

use super::facts::{self, Api};
use crate::rules::{Needs, facts::Check};

// The landing reader has only the live API. It cannot ask the entry reader for a
// memoised pull request, permission or check. A proof is shared for this call alone.
struct AsOfNow<'a>(&'a mut dyn Api);

impl AsOfNow<'_> {
    fn member(&mut self, p: &Pr, needs: &Needs) -> Facts {
        let known = facts::Known { number: p.number, head_sha: &p.head_sha, updated_at: "" };
        let part = facts::read_part(self.0, &known, needs);
        let mut f = facts::assemble(self.0, &mut facts::People::default(), &part, needs, true);
        f.number = p.number;
        f
    }
}

struct Landing<'a> {
    members: BTreeMap<u64, Facts>,
    deps: BTreeMap<u64, Vec<(depends::Dep, depends::Found)>>,
    proof: Option<(&'a str, Result<Vec<Check>, String>)>,
}

impl<'a> Landing<'a> {
    fn read(mut now: AsOfNow<'_>, rules: &Rules, tip: Option<&'a str>, prs: &[Pr]) -> Self {
        let needs = rules.needs();
        let proof = tip.filter(|_| !needs.land_checks.is_empty()).map(|sha| (sha, facts::read_checks(now.0, sha)));
        let members = prs.iter().map(|p| {
            let mut f = now.member(p, &needs);
            if proof.is_none() && !needs.land_checks.is_empty() {
                facts::fill_checks(now.0, &mut f, &p.head_sha);
            }
            (p.number, f)
        }).collect();
        Self { members, proof, deps: BTreeMap::new() }
    }

    fn judge(&mut self, rules: &Rules, p: &Pr, queue_on: bool) -> (Vec<String>, bool, bool, bool) {
        let f = self.members.get_mut(&p.number).expect("read every member");
        // A head proving the tree of the batch is still a head check for its owner.
        let tested = match &self.proof {
            Some((sha, result)) if *sha != p.head_sha => Some(result),
            Some((_, Ok(checks))) => {
                f.checks.clone_from(checks);
                None
            }
            Some((_, Err(why))) => return (vec![format!("the checks of the tested commit could not be read from GitHub: {why}")], true, false, true),
            None => None,
        };
        let reason = depends::reason(p.number, &self.deps);
        land_reasons(rules, f, tested, reason.as_deref(), queue_on)
    }
}

/// Only entry retries need to remember whether a previously unread tip was readable.
/// The answers belong to one `holds` call and never include check lists.
#[derive(Default)]
struct EntryChecks(BTreeMap<String, bool>);

impl EntryChecks {
    const LIMIT: usize = 50;

    fn readable(&mut self, api: &mut dyn Api, tip: &str, needs: &Needs) -> Option<bool> {
        if needs.land_checks.is_empty() {
            return None;
        }
        if let Some(ok) = self.0.get(tip) {
            return Some(*ok);
        }
        let ok = facts::read_checks(api, tip).is_ok();
        if self.0.len() < Self::LIMIT {
            self.0.insert(tip.to_owned(), ok);
        }
        Some(ok)
    }
}

/// Which question is asked: may the pull request enter a batch, or may a tested batch land.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    Enter,
    Land,
}

/// An open pull request of the base branch, as the list `ready` reads has it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Open {
    pub number: u64,
    pub head: String,
    pub draft: bool,
    pub labels: Vec<String>,
    /// When GitHub last changed it.
    pub updated_at: String,
    pub base: String,
    pub author: String,
}

/// A labelled pull request of the pass's shared list, as `Open`.
pub fn open_of(l: &crate::core::Labelled) -> Open {
    Open { number: l.number, head: l.head.clone(), draft: l.draft, labels: l.labels.clone(), updated_at: l.updated.clone(), base: l.base.clone(), author: l.author.clone() }
}

pub fn open_from(pulls: &[Value]) -> Vec<Open> {
    pulls
        .iter()
        .filter_map(|p| Some(Open { number: p["number"].as_u64()?, head: p["head"]["sha"].as_str()?.to_string(), draft: p["draft"].as_bool() == Some(true), updated_at: p["updated_at"].as_str().unwrap_or("").to_string(), base: p["base"]["ref"].as_str().unwrap_or("").to_string(), author: p["user"]["login"].as_str().unwrap_or("").to_string(), labels: p["labels"].as_array().map(|l| l.iter().filter_map(|x| x["name"].as_str().map(str::to_string)).collect()).unwrap_or_default() }))
        .collect()
}

impl Reader {
    fn injection(&self) -> InjectionMode {
        self.rules.as_ref().map(|r| r.injection).unwrap_or_default()
    }

    /// Whether what the base branch's own protection demands is asked at this point:
    /// `queue` asks it to enter and to land, `merge` only to land, `none` never.
    pub(super) fn branch_rules_apply(&self, phase: Phase) -> bool {
        match (self.injection(), phase) {
            (InjectionMode::Queue, _) | (InjectionMode::Merge, Phase::Land) => true,
            _ => false,
        }
    }

    fn entry_reasons(&mut self, p: &Pr, front: bool, checks: &mut EntryChecks) -> (Vec<String>, bool, bool, bool) {
        let Some(rules) = self.rules.clone().filter(|r| r.active()) else { return (Vec::new(), false, false, false) };
        let needs = rules.needs();
        let mut opens = std::mem::take(&mut self.opens);
        let mut memos = std::mem::take(&mut self.memos);
        // What GitHub says of a labelled pull request (labels, draft, `updated_at`, author, base) is
        // what the pass's shared list says: no request of its own.
        if let Some(l) = self.seen.binary_search_by_key(&p.number, |l| l.number).ok().map(|i| &self.seen[i]).filter(|l| l.head == p.head_sha) {
            opens.insert(open_of(l));
        }
        // What left a batch for an unread fact is read fresh until it has been read once.
        let pending = self.unread_pending.get(&p.number).filter(|u| u.head == p.head_sha).cloned();
        let (f, body) = look(self, &mut opens, &mut memos, p, &needs, super::facts::Mode { fresh: pending.is_some(), front });
        self.opens = opens;
        self.memos = memos;
        self.save_memo_if_due();
        if let Some(b) = body {
            let at = self.opens.get(p.number, &p.head_sha).map(|o| o.updated_at.clone()).unwrap_or_default();
            self.keep_body(p.number, &at, b);
        }
        let (mut why, mut waiting) = enter_verdict(&rules, &f, self.queue_on);
        if let Some(u) = pending {
            let tested_ok = u.tip.as_deref().and_then(|t| checks.readable(self, t, &needs));
            if pending_read(f.unread.is_empty(), tested_ok) {
                self.unread_pending.remove(&p.number);
            } else {
                why.push(unread_words(&u, &f.unread, crate::now()));
                waiting = true;
            }
        }
        (why, waiting, false, false)
    }

    fn landing_reasons(&mut self, p: &Pr, rules: &Rules, landing: &mut Landing<'_>) -> (Vec<String>, bool, bool, bool) {
        let r = landing.judge(rules, p, self.queue_on);
        if r.3 {
            let tip = landing.proof.as_ref().filter(|(_, r)| r.is_err()).map(|(sha, _)| sha.to_string());
            let since = self.unread_pending.get(&p.number).filter(|u| u.head == p.head_sha).map_or(self.step_now.unwrap_or_else(crate::now), |u| u.since);
            self.unread_pending.insert(p.number, crate::core::UnreadPending { head: p.head_sha.clone(), tip, since });
        } else {
            self.unread_pending.remove(&p.number);
        }
        r
    }

    /// Keep what left a batch for an unread fact in step with the state: loaded once, cleaned
    /// against the labelled pull requests (`ready`, when known) and written back.
    pub(super) fn sync_unread(&mut self, state: &mut crate::core::State, ready: Option<&[Pr]>, now: u64) {
        if !self.unread_loaded {
            self.unread_pending = state.unread_pending.clone();
            self.unread_loaded = true;
        }
        if let Some(r) = ready {
            crate::core::prune_unread(&mut self.unread_pending, &mut state.proofs, r, now);
            state.unread_left.retain(|n, _| r.iter().any(|p| p.number == *n));
        }
        state.unread_pending = self.unread_pending.clone();
    }

    /// Landing asks the base branch's rules as they are now, not as they were a minute ago.
    fn fresh_demands(&mut self, phase: Phase) {
        if phase == Phase::Land {
            self.demands_memo = None;
            self.actor_memo = None;
        }
    }

    /// Whether a pull request whose built commit has content CI already judged may land without a
    /// test of its own: its head would have to show the checks `[queue.land]` requires, and one
    /// that only tested commits report never appears there.
    pub(super) fn skip_test_hold_of(&mut self, p: &Pr) -> Result<Option<String>, String> {
        let Some(rules) = self.rules.clone().filter(|r| r.active()) else { return Ok(None) };
        let needs = rules.needs();
        if needs.land_checks.is_empty() {
            return Ok(None);
        }
        let Some(head) = self.listed(p.number).filter(|l| l.head == p.head_sha) else {
            return Ok(Some(format!("could not read #{} to verify who reported its checks", p.number)));
        };
        let mut facts = Facts { from_fork: head.fork, ..Facts::default() };
        super::facts::fill_checks(self, &mut facts, &p.head_sha);
        let v = rules.land_checks(&facts);
        Ok(if v.holds() { None } else { Some(format!("this check is reported only on tested commits and this landing has none ({}): it is tested instead of landing untested", v.why)) })
    }

    /// Which of these pull requests GitHub's own rules keep out: what it reports for each, and what
    /// the base branch's protection and rulesets demand (approvals, changes requested, open
    /// conversations, required checks; see `protect::entry_holds`).
    pub fn holds(&mut self, prs: &[Pr]) -> Result<Vec<(u64, String)>, String> {
        Ok(self.rule_reasons(prs, Phase::Enter, None)?.into_iter().map(|h| (h.number, h.why)).collect())
    }

    /// The same asked about landing: the branch rules (unless left out of the queue), the merge
    /// conditions of the rule that took the pull request and the merge protections. `tip` is the
    /// commit the batch was tested on, whose checks the merge conditions read.
    pub fn merge_holds(&mut self, prs: &[Pr], tip: Option<&str>) -> Result<Vec<crate::core::Hold>, String> {
        self.rule_reasons(prs, Phase::Land, tip)
    }

    fn rule_reasons(&mut self, prs: &[Pr], phase: Phase, tip: Option<&str>) -> Result<Vec<crate::core::Hold>, String> {
        let (owner, name) = self.names.repo.split_once('/').map(|(o, n)| (o.to_string(), n.to_string())).ok_or("repository name has no owner")?;
        let branch = self.branch_rules_apply(phase);
        self.fresh_demands(phase);
        let rules = self.base_demands();
        let blocked = self.blockers();
        let signed = branch && rules.needs_signed(&self.actor());
        enum Read<'a> {
            Entry(EntryChecks),
            Land(std::sync::Arc<Rules>, Landing<'a>),
            NoRules,
        }
        let mut read = if phase == Phase::Enter {
            Read::Entry(EntryChecks::default())
        } else if let Some(r) = self.rules.clone() {
            let mut read = Landing::read(AsOfNow(self), &r, tip, prs);
            // `depends` reads the by-number rows first. Give it the very descriptions
            // that the protections judge, including edits made during the build.
            for p in prs {
                let f = &read.members[&p.number];
                let row = self.asked.iter_mut().find(|l| l.number == p.number && l.head == p.head_sha)
                    .filter(|_| !f.unread.contains("pull")).ok_or_else(|| format!("could not read #{}", p.number))?;
                row.body.clone_from(&f.body);
            }
            read.deps = self.depends(prs)?;
            for (n, list) in &mut read.deps {
                gate::omit_stack_dependencies(list, &self.stack.below(*n));
            }
            Read::Land(r, read)
        } else {
            Read::NoRules
        };
        let mut out = Vec::new();
        let front: Vec<u64> = prs.iter().take(self.window).map(|p| p.number).collect();
        for chunk in prs.chunks(50) {
            let v = self.graphql(&review_query(chunk), json!({"o": owner, "r": name}))?;
            let decisions = decisions_from(&v, chunk);
            for p in chunk {
                let decision = decisions.iter().find(|(n, _)| *n == p.number).map(|d| d.1.clone()).unwrap_or_default();
                let mut why: Vec<String> = Vec::new();
                if branch {
                    why.extend(gate::hold(&gate::Facts { review: &decision }));
                    let checks = if rules.checks.is_empty() { BTreeMap::new() } else { self.checks_of(&p.head_sha)? };
                    let facts = protect::pr_facts(&v["data"]["repository"][format!("p{}", p.number)], checks);
                    why.extend(protect::entry_holds(&rules, &facts));
                }
                if signed {
                    let a = self.answer(&Path::repo(&self.names.repo).then("/pulls").num(p.number).then("/commits").query("per_page", "100"));
                    match a.body.as_array().filter(|_| a.status == 200) {
                        Some(list) if protect::unsigned(list).is_empty() => {}
                        Some(list) => why.push(format!("commits {} are not signed or not verified by GitHub: {} requires signed commits, so the push is refused; sign them and push again", protect::unsigned(list).join(", "), self.names.base)),
                        None => why.push("its commits could not be read to check their signatures: try again".into()),
                    }
                }
                let (rule, waiting, timed, unread) = match &mut read {
                    Read::Land(rules, read) => self.landing_reasons(p, rules, read),
                    Read::Entry(checks) => self.entry_reasons(p, front.contains(&p.number), checks),
                    Read::NoRules => (Vec::new(), false, false, false),
                };
                let only_waiting = why.is_empty() && blocked.is_empty() && waiting;
                why.extend(rule);
                if !blocked.is_empty() {
                    why.push(format!("the queue cannot land on {}: {}", self.names.base, blocked.join("; ")));
                }
                if !why.is_empty() {
                    out.push(crate::core::Hold { number: p.number, why: why.join("; "), waiting: only_waiting, timed: only_waiting && timed, unread: only_waiting && unread });
                }
            }
        }
        if out.is_empty() {
            self.rulebook.landing = match read {
                Read::Land(_, read) => Some(read.members),
                _ => None,
            };
        }
        Ok(out)
    }

    /// The `Depends-On` reason of each pull request, for the protections report.
    pub fn depends_reasons(&mut self, prs: &[Pr]) -> std::collections::BTreeMap<u64, String> {
        match self.depends(prs) {
            Ok(all) => prs.iter().filter_map(|p| Some((p.number, depends::reason(p.number, &all)?))).collect(),
            Err(_) => Default::default(),
        }
    }
}

/// What a pull request that left a batch for an unread fact is told: what cannot be read and, after an
/// hour, that only a new commit or taking the label off and putting it on again starts over.
pub fn unread_words(u: &crate::core::UnreadPending, keys: &std::collections::BTreeSet<String>, now: u64) -> String {
    let what = match (&u.tip, keys.is_empty()) {
        (Some(t), _) => format!("the checks of the tested commit {}", &t[..t.len().min(8)]),
        (None, false) => keys.iter().cloned().collect::<Vec<_>>().join(", "),
        (None, true) => "something".to_string(),
    };
    if now.saturating_sub(u.since) >= crate::core::UNREAD_NEED_SECS {
        format!("it left a batch because {what} could not be read from GitHub, and it has not been readable for over an hour; push a commit or take the label off and put it on again to start over")
    } else {
        format!("it left a batch because {what} could not be read from GitHub, and it still cannot be")
    }
}

/// Whether what a pull request left a batch for has been read once since: its facts, and for a
/// tested commit's checks (None: that was not it) the read of those.
pub fn pending_read(facts_read: bool, tested_read: Option<bool>) -> bool {
    facts_read && tested_read.unwrap_or(true)
}

/// Landing reasons, where a failed read of the tested commit's checks is not "has not reported":
/// the member waits for the read, and (the last flag) is told it was a read that failed.
pub fn land_reasons(rules: &Rules, f: &Facts, tested: Option<&Result<Vec<Check>, String>>, dependency: Option<&str>, queue_on: bool) -> (Vec<String>, bool, bool, bool) {
    let checks = match tested {
        Some(Ok(c)) => Some(c.as_slice()),
        Some(Err(_)) => Some(&[][..]),
        None => None,
    };
    let r = land_verdict(rules, f, checks, dependency, queue_on);
    if let Some(Err(why)) = tested.filter(|_| r.1) {
        return (vec![format!("the checks of the tested commit could not be read from GitHub: {why}")], true, false, true);
    }
    r
}

/// Why a pull request may not enter a batch, and whether every reason passes by itself.
pub fn enter_verdict(rules: &Rules, f: &Facts, queue_on: bool) -> (Vec<String>, bool) {
    let mut why = Vec::new();
    let e = rules.entry(f);
    let prot = rules.protections(f, None, queue_on);
    let waiting = (e.holds() || e.waiting) && matches!(prot.state(), State::Met | State::Waiting);
    if !e.holds() {
        why.push(e.why);
    }
    if prot.state() != State::Met {
        why.push(format!("merge protections: {}", prot.why()));
    }
    (why, waiting)
}

/// Why a tested batch's member may not land: `[queue.land]` on the tested commit, and the merge
/// protections as they are now (a `Merge-After` or a title changed after entry holds it too).
pub fn land_verdict(rules: &Rules, f: &Facts, tested: Option<&[Check]>, dependency: Option<&str>, queue_on: bool) -> (Vec<String>, bool, bool, bool) {
    let l = rules.landing(f, tested);
    let prot = rules.protections(f, dependency, queue_on);
    let mut why = Vec::new();
    if !l.holds() {
        why.push(l.why.clone());
    }
    if prot.state() != State::Met {
        why.push(format!("merge protections: {}", prot.why()));
    }
    let waiting = (l.holds() || l.waiting) && matches!(prot.state(), State::Met | State::Waiting);
    // A moment that has not come is not a check that may never report: it is not bounded by the CI limit.
    let timed = waiting && (l.holds() || l.timed) && (prot.state() == State::Met || prot.timed());
    // Something that could not be read is not the pull request's fault: the member waits for it.
    let unread = waiting && !f.unread.is_empty();
    (why, waiting, timed, unread)
}

/// The facts of one pull request for the requirements, in every configuration the same way:
/// `updated_at` and the labels come from what `opens` holds (filled from the pass's shared list; a
/// pull request it has not named is read once, if the look budget allows); landing (`fresh`) reads
/// everything as of now. Also the description when it was read. The source of the list is
/// replaceable: everything after `opens.get` takes the pull request as listed.
pub(super) fn look(api: &mut dyn super::facts::Api, opens: &mut super::opens::Opens, memos: &mut super::facts::Memos, p: &Pr, needs: &crate::rules::Needs, mode: super::facts::Mode) -> (Facts, Option<String>) {
    let mut body = None;
    if opens.get(p.number, &p.head_sha).is_none() {
        if api.limited() {
            return (super::facts::stub(p.number, "limit"), None);
        }
        if !mode.fresh && !api.allow_new_look() {
            return (super::facts::stub(p.number, "budget"), None);
        }
        let c0 = api.calls();
        if let Ok(Some((_, b))) = opens.read_one(api, p.number) {
            body = Some(b);
        }
        if !mode.fresh {
            let spent = api.calls().saturating_sub(c0);
            api.spend(spent);
        }
    }
    let listed = opens.get(p.number, &p.head_sha).cloned();
    let f = super::facts::facts_memoised(api, memos, &super::facts::Known { number: p.number, head_sha: &p.head_sha, updated_at: listed.as_ref().map_or("", |o| o.updated_at.as_str()) }, needs, mode);
    (f, body)
}

#[cfg(test)]
mod landing_tests {
    //! Whole passes over the scripted GitHub, changing its answers while a batch is in flight.
    use crate::core::{self, Backoff, Did, Hub, Limits, State};
    use crate::gh::fake::{GitHub, REPO, Shared, writer};
    use crate::gh::transport::{Outcome, Reply, Wire};
    use crate::gh::wire::Path;
    use crate::gh::Writer;
    use crate::method::How;
    use serde_json::{Value, json};
    use std::sync::{Arc, Mutex};

    struct Script<F>(Box<dyn Wire>, F);

    impl<F: FnMut(&str, &mut Reply) + Send> Wire for Script<F> {
        fn call(&mut self, method: &str, path: &Path, body: Option<&Value>, etag: Option<&str>, version: Option<&str>) -> Outcome {
            let mut outcome = self.0.call(method, path, body, etag, version);
            if let Outcome::Sent(reply) = &mut outcome {
                (self.1)(path.as_str().split('?').next().unwrap(), reply);
            }
            outcome
        }
    }

    fn answer(reply: &mut Reply, value: Value) {
        reply.status = 200;
        reply.text = value.to_string();
    }

    fn queue(g: &Shared, config: &str, script: impl FnMut(&str, &mut Reply) + Send + 'static) -> Writer {
        let set = toml::from_str(config).unwrap();
        let mut w = writer(g, How::of(&set));
        w.0.rules = Some(Arc::new(crate::rules::compile(&set).unwrap()));
        let dir = std::env::temp_dir().join(format!("mq-landing-{}", std::process::id()));
        w.0.rulebook.source = Some(crate::holds::Source::new(&set, dir.to_str().unwrap(), REPO, "main"));
        w.0.queue_on = true;
        w.0.wire = Box::new(Script(w.0.wire, script));
        w
    }

    fn pass(w: &mut Writer, state: &mut State, t: u64) -> Did {
        w.0.shared().begin_pass();
        let queued = w.ready().unwrap();
        step(w, state, t, &queued)
    }

    fn step(w: &mut Writer, state: &mut State, t: u64, queued: &[core::Pr]) -> Did {
        let lim = Limits { batch_max: 4, timeout_secs: 3600, no_ci_secs: 600, skip_identical: true, reuse_red: false, retries: 0, backoff: Backoff::TODAY, reset_on_external_merge: true, told: 25, rules: Vec::new(), max_interruptions: 2, plan: core::Plan::TODAY };
        state.begin_pass();
        core::step(state, w, &lim, t, queued).unwrap()
    }

    #[test]
    fn a_green_fork_head_with_the_built_tree_still_needs_queue_ci() {
        let mut g = GitHub::new();
        let p = g.pr(1, &[("a", "1")]);
        p["head"]["repo"] = json!({"full_name": "fork/r"});
        p["base"]["repo"] = json!({"full_name": REPO});
        let g = Arc::new(Mutex::new(g));
        let mut w = queue(&g, "[land]\nchecks = ['ci']", |path, reply| {
            if path.ends_with("/status") {
                answer(reply, json!({"statuses": []}));
            } else if path == "/graphql" {
                let mut v: Value = serde_json::from_str(&reply.text).unwrap();
                let repo = &mut v["data"]["repository"];
                let fork = |node: &mut Value| {
                    node["isCrossRepository"] = json!(true);
                    node["headRepository"] = json!({"nameWithOwner": "fork/r"});
                };
                if let Some(node) = repo.get_mut("p0") {
                    fork(node);
                }
                if let Some(list) = repo.get_mut("pullRequests") {
                    fork(&mut list["nodes"][0]);
                }
                answer(reply, v);
            }
        });
        let mut state = State::default();
        let first = pass(&mut w, &mut state, 1);
        assert_eq!(first, Did::Started(vec![1]));
        assert_eq!(g.lock().unwrap().refs["main"], "base0");
        let tip = state.cur.as_ref().unwrap().tip.clone();
        assert_ne!(tip, "h1");
        assert_eq!(pass(&mut w, &mut state, 2), Did::Merged(vec![1]));
        assert_eq!(g.lock().unwrap().refs["main"], tip);
        let holds = w.0.merge_holds(&[core::Pr { number: 1, head_sha: "h1".into() }], Some("h1")).unwrap();
        assert!(holds.iter().any(|h| h.why.contains("fork's own workflow")), "{holds:?}");
    }

    #[test]
    fn a_retry_after_an_unread_review_must_read_the_external_status_again() {
        let mut g = GitHub::new();
        g.pr(1, &[("a", "1")]);
        let base = g.push_main(&[("m", "2")]);
        let g = Arc::new(Mutex::new(g));
        let (mut final_read, mut failed, mut statuses) = (false, false, 0);
        let mut w = queue(&g, "[land]\napprovals = 1\nchecks = ['external']", move |path, reply| {
            if path.ends_with("/git/ref/heads/merge-queue/test/main") {
                final_read = true;
            } else if path.ends_with("/reviews") {
                if final_read && !failed {
                    failed = true;
                    reply.status = 502;
                } else {
                    answer(reply, json!([{"user":{"login":"reviewer"},"commit_id":"h1","state":"APPROVED"}]));
                }
            } else if path.ends_with("/permission") {
                answer(reply, json!({"permission":"write"}));
            } else if path.ends_with("/status") {
                statuses += 1;
                let result = if statuses == 1 { "success" } else { "failure" };
                answer(reply, json!({"statuses":[{"context":"external","state":result}]}));
            }
        });
        let mut st = State::default();
        assert_eq!(pass(&mut w, &mut st, 1), Did::Started(vec![1]));
        let held = pass(&mut w, &mut st, 2);
        assert!(matches!(&held, Did::Held(h) if h[0].1.contains("reviews could not be read")), "{held:?}");
        assert_eq!(w.0.unread_pending[&1].tip, None);
        let tip = st.cur.as_ref().unwrap().tip.clone();
        let request = format!("GET /repos/o/r/commits/{tip}/status");
        let reads = || g.lock().unwrap().requests.iter().filter(|r| **r == request).count();
        assert_eq!(reads(), 1);
        assert_eq!(pass(&mut w, &mut st, 3), Did::CalledOff(vec![], vec![1]));
        assert_eq!(reads(), 2);
        let g = g.lock().unwrap();
        assert_eq!(g.refs["main"], base);
        assert!(g.comments.iter().any(|(_, c)| c.contains("`external` did not succeed")), "{:?}", g.comments);
    }

    #[test]
    fn a_dependency_added_after_the_green_recheck_holds_the_landing() {
        dependency_added_during_landing("[protections]\ntitle_min_length = 5");
        dependency_added_during_landing("");
    }

    fn dependency_added_during_landing(config: &str) {
        let mut g = GitHub::new();
        g.pr(1, &[("a", "1")]);
        let base = g.push_main(&[("m", "2")]);
        let g = Arc::new(Mutex::new(g));
        let edit = g.clone();
        // The line is added once the batch is started: the start reads the test branch too (it is not pushed again
        // when it is at the commit already), and what is read then is not yet the green recheck.
        let armed = Arc::new(Mutex::new(false));
        let when = armed.clone();
        let mut w = queue(&g, config, move |path, reply| {
            if path.ends_with("/git/ref/heads/merge-queue/test/main") {
                if *when.lock().unwrap() {
                    edit.lock().unwrap().pulls.get_mut(&1).unwrap()["body"] = json!("Depends-On: #99");
                }
            } else if path.ends_with("/issues/99") {
                answer(reply, json!({"state":"open", "pull_request":{"merged_at":null}}));
            }
        });
        let mut st = State::default();
        assert_eq!(pass(&mut w, &mut st, 1), Did::Started(vec![1]));
        *armed.lock().unwrap() = true;
        let did = pass(&mut w, &mut st, 2);
        assert!(matches!(&did, Did::Held(h) if h[0].1.contains("Depends-On") && h[0].1.contains("waits for #99")), "{did:?}");
        let g = g.lock().unwrap();
        assert_eq!(g.refs["main"], base);
        assert_eq!(g.requests.iter().filter(|r| r.ends_with("/issues/99")).count(), 1);
    }

    #[test]
    fn a_release_label_added_during_a_known_green_build_freezes_that_landing() {
        let mut g = GitHub::new();
        g.pr(1, &[("a", "1")]);
        let g = Arc::new(Mutex::new(g));
        let edit = g.clone();
        let mut w = queue(&g, "[[freeze]]\nreason = 'release'\nlabels = ['release']\n[protections]\ntitle_min_length = 5", move |path, _| {
            if path.ends_with("/merges") {
                edit.lock().unwrap().pulls.get_mut(&1).unwrap()["labels"].as_array_mut().unwrap().push(json!({"name":"release"}));
            }
        });
        let mut state = State::default();
        state.known.push_back((w.tree("h1").unwrap(), true));
        let did = pass(&mut w, &mut state, 1);
        assert!(matches!(&did, Did::Frozen(why) if why.contains("release")), "{did:?}");
        assert_eq!(g.lock().unwrap().refs["main"], "base0");
    }

    #[test]
    fn a_missing_member_row_refuses_the_scope_read() {
        let g = Arc::new(Mutex::new(GitHub::new()));
        let config = "[[freeze]]\nreason = 'audit'\nauthors = ['bottom']";
        let mut w = queue(&g, config, |_, _| {});
        w.0.shared().begin_pass();
        let rows = w.facts(&[core::Pr { number: 9, head_sha: "h9".into() }]).unwrap();
        let held = core::rules::stops(&w.rules().unwrap(), None, &rows, &[9], 1);
        assert!(held.get(&9).is_some_and(|s| s.why().contains("could not read #9")), "{held:?}");
    }

    #[test]
    fn an_unlabelled_stack_bottom_obeys_its_authors_freeze() {
        bottom_is_held("[[freeze]]\nreason = 'audit'\nauthors = ['bottom']", |d| matches!(d, Did::Frozen(_)));
    }

    #[test]
    fn an_unlabelled_stack_bottom_obeys_its_authors_schedule() {
        bottom_is_held("[[schedule]]\nname = 'nightly'\nends = '2000-01-01T00:00'\nauthors = ['bottom']", |d| matches!(d, Did::Scheduled(..)));
    }

    fn bottom_is_held(config: &str, held: fn(&Did) -> bool) {
        use crate::gh::stack_io::{Listing, StackIo, from_pull};
        let mut g = GitHub::new();
        let bottom = g.pr(1, &[("a", "1")]);
        bottom["user"]["login"] = json!("bottom");
        bottom["labels"] = json!([]);
        let top = g.pr(2, &[("b", "2")]);
        top["base"]["ref"] = json!("b1");
        top["body"] = json!("Depends-On: #1");
        for p in g.pulls.values_mut() {
            p["head"]["ref"] = json!(format!("b{}", p["number"]));
            p["head"]["repo"] = json!({"full_name":REPO});
        }
        let pulls = g.pulls.values().map(|p| from_pull(p).unwrap()).collect();
        let listing = Listing { pulls, roots: [(2, "main".into())].into(), native: Vec::new(), same: false, stranded: Default::default() };
        let base = g.push_main(&[("m", "2")]);
        let g = Arc::new(Mutex::new(g));
        let mut w = queue(&g, config, |path, reply| {
            if path.ends_with("/issues/1") {
                answer(reply, json!({"state":"open", "pull_request":{"merged_at":null}}));
            }
        });
        w.0.stack = StackIo::from_settings(&toml::from_str("stacks = true").unwrap());
        w.0.stack.settle(listing, "main", "ready-to-merge", REPO);
        let ready = w.0.stack.ready();
        assert_eq!(ready.iter().map(|p| p.number).collect::<Vec<_>>(), [1, 2]);
        let mut s = State::default();
        let t = 1_800_000_000;
        w.0.shared().begin_pass();
        w.0.labelled_all().unwrap();
        let first = step(&mut w, &mut s, t, &ready);
        assert!(matches!(first, Did::Started(_)), "{first:?}");
        w.0.shared().begin_pass();
        w.0.labelled_all().unwrap();
        let did = step(&mut w, &mut s, t + 1, &ready);
        assert!(held(&did), "{did:?}");
        assert_eq!(g.lock().unwrap().refs["main"], base);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gh::Names;
    use crate::gh::facts::tests::FakeApi;
    use crate::gh::facts::{Memos, Mode};
    use crate::gh::opens::Opens;
    use crate::rules::Needs;
    use serde_json::json;

    /// 1000 labelled pull requests, none changed after the first pass but one: the requests each
    /// configuration makes (the pull requests, files, reviews, checks, people; the listing itself is
    /// the shared reader's and costs nothing here).
    fn thousand(needs: Needs) -> [usize; 4] {
        let listing: Vec<Value> = (1..=1000).map(|n| json!({"number": n, "updated_at": format!("2026-03-01T00:{:02}:{:02}Z", 59 - n / 60 % 60, 59 - n % 60), "body": "", "head": {"sha": "h"}, "labels": [{"name": "ready-to-merge"}], "draft": false})).collect();
        let (perm, w) = (format!("/repos/o/r/collaborators/bob/permission"), json!({"permission": "write", "user": {"permissions": {"push": true}}}));
        let mut api = FakeApi::default().on("/repos/o/r/pulls?state=open", Value::Array(listing[..100].to_vec())).on("/repos/o/r/commits/", json!({"check_runs": [{"name": "ci", "status": "completed", "conclusion": "success"}], "statuses": []})).on(&perm, w);
        api = api.on("*/files?", json!([])).on("*/reviews?", json!([]));
        // Longer numbers first: the fake answers by prefix.
        for n in (1..=1000u64).rev() {
            api = api.on(&format!("/repos/o/r/pulls/{n}"), json!({"number": n, "title": "t", "state": "open", "user": {"login": "bob"}, "base": {"ref": "main"}, "head": {"sha": "h", "repo": {"full_name": "o/r"}}, "updated_at": format!("2026-03-01T00:{:02}:{:02}Z", 59 - n / 60 % 60, 59 - n % 60), "labels": [], "draft": false}));
        }
        let (mut opens, mut memos) = (Opens::default(), Memos::default());
        let mut pass = |api: &mut FakeApi, clock: i64| {
            api.clock = clock;
            api.asked.clear();
            // What the pass's shared list says of each (head, labels, `updated_at`): no request here.
            for o in open_from(&listing) {
                opens.insert(o);
            }
            // Three calls per pull request in a pass (entry, batch, landing) but landing is fresh: count enter-phase only.
            for n in 1..=1000u64 {
                look(api, &mut opens, &mut memos, &Pr { number: n, head_sha: "h".into() }, &needs, Mode { fresh: false, front: n <= 20 });
            }
            api.asked.len()
        };
        [pass(&mut api, 0), pass(&mut api, 10), pass(&mut api, 15), pass(&mut api, 40)]
    }

    #[test]
    fn a_failed_read_of_the_tested_commits_checks_waits_instead_of_not_having_reported() {
        let r = rules("timeout_secs = 3600\n[land]\nchecks = [\"ci\"]\n");
        let f = Facts { number: 1, now: 100, ..Default::default() };
        let missing = land_reasons(&r, &f, Some(&Ok(Vec::new())), None, true);
        assert!(missing.1 && !missing.3 && missing.0[0].contains("has not reported"), "an absent check: {missing:?}");
        let failed = land_reasons(&r, &f, Some(&Err("502".into())), None, true);
        assert!(failed.1 && failed.3 && failed.0[0].contains("could not be read"), "a read that failed is unread, not the member's fault: {failed:?}");
        let cut = land_reasons(&r, &f, Some(&Err("read 10000 entries of tip".into())), None, true);
        assert!(cut.1 && cut.3 && cut.0[0].contains("10000"));
    }

    #[test]
    fn the_checks_of_a_tested_commit_are_read_once_a_tick_for_every_member() {
        let mut api = FakeApi::default().on("*/check-runs?", json!({"check_runs": []})).on("*/status?", json!({"statuses": []}));
        let needs = Needs { land_checks: ["ci".to_string()].into(), ..Default::default() };
        let mut entry = EntryChecks::default();
        assert_eq!(entry.readable(&mut api, "tip", &needs), Some(true));
        assert_eq!(api.asked.len(), 2);
        api.asked.clear();
        api.answers.clear();
        assert_eq!(entry.readable(&mut api, "tip", &needs), Some(true));
        assert_eq!(entry.readable(&mut api, "tip", &Needs::default()), None);
        assert!(api.asked.is_empty(), "no extra read for the next member or without required checks");
        assert_eq!(EntryChecks::default().readable(&mut api, "tip", &needs), Some(false));
        for i in 1..=EntryChecks::LIMIT {
            entry.readable(&mut api, &i.to_string(), &needs);
        }
        assert_eq!(entry.0.len(), EntryChecks::LIMIT);
    }

    #[test]
    fn what_left_a_batch_for_an_unread_fact_is_kept_with_the_state_and_cleaned_with_the_pull_request() {
        let mut r = reader("queue");
        let mut st = crate::core::State::default();
        st.unread_pending.insert(7, crate::core::UnreadPending { head: "h".into(), tip: Some("tip".into()), since: 10 });
        st.proofs.push_back(("tree".into(), "tip".into()));
        // After a restart the reader has it again.
        r.sync_unread(&mut st, None, 20);
        assert!(r.unread_pending.contains_key(&7));
        // Still labelled with the same head: kept, and the proof stays within the hour.
        r.sync_unread(&mut st, Some(&[Pr { number: 7, head_sha: "h".into() }]), 30);
        assert!(st.unread_pending.contains_key(&7) && st.proofs.len() == 1);
        // An hour on, the proof of the commit whose checks cannot be read is dropped.
        r.sync_unread(&mut st, Some(&[Pr { number: 7, head_sha: "h".into() }]), 10 + crate::core::UNREAD_NEED_SECS);
        assert!(st.proofs.is_empty() && st.unread_pending.contains_key(&7));
        // A new commit starts over.
        r.sync_unread(&mut st, Some(&[Pr { number: 7, head_sha: "h2".into() }]), 10 + crate::core::UNREAD_NEED_SECS);
        assert!(st.unread_pending.is_empty() && r.unread_pending.is_empty());
    }

    #[test]
    fn after_an_hour_the_pull_request_is_told_what_cannot_be_read_and_how_to_start_over() {
        let u = crate::core::UnreadPending { head: "h".into(), tip: Some("0123456789".into()), since: 0 };
        let none = Default::default();
        assert!(!unread_words(&u, &none, 100).contains("start over"));
        let w = unread_words(&u, &none, crate::core::UNREAD_NEED_SECS);
        assert!(w.contains("01234567") && w.contains("push a commit") && w.contains("label"), "{w}");
    }

    #[test]
    fn what_a_pull_request_left_a_batch_for_must_be_read_once_before_it_enters_another() {
        assert!(!pending_read(false, None), "its facts cannot be read yet");
        assert!(!pending_read(true, Some(false)), "the tested commit's checks still cannot");
        assert!(pending_read(true, Some(true)) && pending_read(true, None));
    }

    #[test]
    fn landing_does_not_trust_what_the_base_branch_demanded_a_minute_ago() {
        let mut r = reader("queue");
        r.demands_memo = Some((std::time::Instant::now(), Default::default(), Vec::new()));
        r.fresh_demands(Phase::Enter);
        assert!(r.demands_memo.is_some(), "entry may use it");
        r.fresh_demands(Phase::Land);
        assert!(r.demands_memo.is_none(), "landing reads it again");
    }

    #[test]
    fn every_request_of_a_first_look_is_gated_including_the_read_of_a_pull_request_the_listing_did_not_name() {
        let mut api = FakeApi::default().on("/repos/o/r/pulls?state=open", json!([]));
        for n in (1..=10u64).rev() {
            api = api.on(&format!("/repos/o/r/pulls/{n}"), json!({"number": n, "title": "t", "state": "open", "base": {"ref": "main"}, "head": {"sha": "h", "repo": {"full_name": "o/r"}}, "updated_at": "t", "labels": []}));
        }
        api.new_looks = Some(5);
        let (mut opens, mut memos) = (Opens::default(), Memos::default());
        let needs = Needs::default();
        let mut budget = Vec::new();
        for n in 1..=10u64 {
            let (f, _) = look(&mut api, &mut opens, &mut memos, &Pr { number: n, head_sha: "h".into() }, &needs, Mode::default());
            budget.push(f.unread.contains("budget"));
        }
        let looked = budget.iter().filter(|b| !**b).count();
        assert!((1..=3).contains(&looked) && budget[..looked].iter().all(|b| !*b), "a few looks, the front first, the rest wait: {budget:?}");
        assert!(api.asked.iter().filter(|p| p.contains("/pulls/")).count() <= 2 * looked + 1, "and at most the one read that ran the budget out, none for the rest was made for the others: {:?}", api.asked);
        api.limited = true;
                let asked = api.asked.len();
        let (f, _) = look(&mut api, &mut opens, &mut memos, &Pr { number: 9, head_sha: "h".into() }, &needs, Mode { fresh: true, front: false });
        assert_eq!(api.asked.len(), asked, "nothing is asked during a limit, not even to read a pull request: {:?}", api.asked);
        assert!(f.unread.contains("limit"), "landing does not keep asking during a limit: {f:?}");
    }

    #[test]
    fn the_memory_works_the_same_in_every_configuration_not_only_with_a_protection_switch() {
        let ci: std::collections::BTreeSet<String> = ["ci".to_string()].into();
        let enter_only = thousand(Needs { files: true, ..Needs::default() });
        let land_only = thousand(Needs { land_checks: ci.clone(), ..Needs::default() });
        let enter_checks = thousand(Needs { checks: true, check_names: ci, ..Needs::default() });
        let protections = thousand(Needs { reviews: true, author: true, ..Needs::default() });
        for (name, c) in [("enter only", enter_only), ("land only", land_only), ("enter checks", enter_checks), ("protections", protections)] {
            assert!(c[0] >= 1000, "{name}: the first pass reads each once: {c:?}");
            assert!(c[1] <= 3 && c[2] <= 3, "{name}: an unchanged pass inside the checks' timer asks for nothing: {c:?}");
            // Head checks are read only for [queue.enter] checks, and later only for the front window (20, two requests each).
            let after = if name == "enter checks" { 3 + 2 * 20 } else { 3 };
            assert!(c[3] <= after, "{name}: after the timer: {c:?}");
            eprintln!("COUNTS {name}: first {} unchanged {} {} after the timer {}", c[0], c[1], c[2], c[3]);
        }
        assert!(land_only[0] < 3000, "land only never reads the head's checks: {land_only:?}");
    }

    fn reader(mode: &str) -> Reader {
        let s: queue_settings::Settings = toml::from_str(&format!("branch_protection_injection_mode = \"{mode}\"")).unwrap();
        let mut r = Reader::new(Names { repo: "o/r".into(), base: "main".into(), label: "ready-to-merge".into(), build_branch: "b".into(), test_branch: "t".into(), land_branch: "l".into() }, "x");
        r.rules = Some(std::sync::Arc::new(crate::rules::compile(&s).unwrap()));
        r
    }

    #[test]
    fn the_descriptions_kept_outside_the_listing_are_bounded_pruned_and_never_stale() {
        use crate::gh::opens::Opens;
        let open = |n: u64, at: &str| Open { number: n, head: "h".into(), draft: false, labels: vec![], updated_at: at.into(), base: "main".into(), author: "a".into() };
        let mut r = reader("queue");
        // An edited description is seen: the old one is not served for the new `updated_at`.
        r.opens.insert(open(1, "t1"));
        r.keep_body(1, "t1", "Depends-On: #5".into());
        assert_eq!(r.body_of(1), "Depends-On: #5");
        r.opens.insert(open(1, "t2"));
        assert_eq!(r.body_of(1), "", "the pull request changed since the description was read");
        r.keep_body(1, "t2", "no dependency now".into());
        assert_eq!(r.body_of(1), "no dependency now");
        // 10 000 pull requests that keep changing never hold more than the bound.
        for pass in 0..100u64 {
            r.prune_bodies();
            for n in pass * 100 + 1..=pass * 100 + 100 {
                r.opens.insert(open(n, "t"));
                r.keep_body(n, "t", format!("body {n}"));
            }
            assert!(r.bodies.len() <= crate::gh::deps::BODIES_MAX);
        }
        // Past the bound the oldest passes' descriptions go, never this pass's own: 6000 pull requests
        // read in one pass are all held, and the pass after it brings the count back to the bound.
        let mut r = reader("queue");
        r.prune_bodies();
        for n in 1..=6000u64 {
            r.opens.insert(open(n, "t"));
            r.keep_body(n, "t", format!("Depends-On: #{}", n + 1));
        }
        assert!((1..=6000u64).all(|n| r.body_of(n) == format!("Depends-On: #{}", n + 1)), "the newest 100 (the slice judged this pass) are not lost, nor any other of this pass");
        r.prune_bodies();
        for n in 6001..=6100u64 {
            r.opens.insert(open(n, "t"));
            r.keep_body(n, "t", "new".into());
        }
        assert_eq!(r.bodies.len(), crate::gh::deps::BODIES_MAX, "the next pass evicts the oldest down to the bound");
        assert!((6001..=6100u64).all(|n| r.body_of(n) == "new") && r.body_of(1).is_empty(), "this pass's are kept, the oldest are gone");
        // A description that is not held is read (inside the budget), or the pull request is not
        // judged yet: a local server stands in for GitHub, the first answer is a failure.
        let answers = std::sync::Arc::new(std::sync::Mutex::new(vec![(500u16, "{\"message\":\"boom\"}".to_string()), (500u16, "{\"message\":\"boom\"}".to_string()), (200, "{\"number\":7,\"state\":\"open\",\"body\":\"Depends-On: #7\",\"base\":{\"ref\":\"main\"},\"head\":{\"sha\":\"h\"},\"updated_at\":\"t\",\"labels\":[],\"user\":{\"login\":\"a\"}}".to_string())]));
        let server = crate::gh::reader_http::serve(move |_| {
            let mut a = answers.lock().unwrap();
            let (s, b) = if a.len() > 1 { a.remove(0) } else { a[0].clone() };
            (s, vec![], b)
        });
        let mut r = reader("queue").at(&server.api);
        r.opens.insert(open(7, "t"));
        assert!(!r.body_held(7));
        let found = r.depends(&[Pr { number: 7, head_sha: "h".into() }]).unwrap();
        assert_eq!(found.get(&7).map(|v| v.iter().map(|(_, f)| f.clone()).collect::<Vec<_>>()), Some(vec![crate::gh::Found::NotRead]), "no description, no judgement: {found:?}");
        let words = r.depends_reasons(&[Pr { number: 7, head_sha: "h".into() }]);
        let said = words.get(&7).cloned().unwrap_or_default();
        assert!(said.contains("has not been read yet") && !said.contains("itself") && !said.contains("remove that line"), "what the author is shown: {said}");
        // The read works the next time, and the pull request is judged on what it says (here a
        // description that names itself, which is a self-dependency for real).
        let again = r.depends_reasons(&[Pr { number: 7, head_sha: "h".into() }]);
        assert!(again.get(&7).is_some_and(|w| w.contains("names this pull request itself")), "{again:?}");
        assert!(server.count() >= 2);
        // What `opens` no longer knows is dropped at the start of a pass.
        r.keep_body(7, "t", "gone".into());
        r.keep_body(10_000, "t", "kept".into());
        r.opens = Opens::default();
        r.opens.insert(open(10_000, "t"));
        r.prune_bodies();
        assert_eq!(r.bodies.keys().copied().collect::<Vec<_>>(), vec![10_000]);
    }

    #[test]
    fn blind_time_moves_the_unread_clocks_of_both_hubs() {
        use crate::core::{Hub, UnreadPending};
        let pending = || UnreadPending { head: "h".into(), tip: None, since: 100 };
        let mut w = crate::gh::Writer(reader("queue"));
        w.0.unread_pending.insert(7, pending());
        w.clocks_forward(50);
        assert_eq!(w.0.unread_pending[&7].since, 150, "a member waiting for an unreadable fact is not charged for time the queue could not look");
        let mut ro = crate::gh::ReadOnly(reader("queue"));
        ro.0.unread_pending.insert(7, pending());
        ro.clocks_forward(50);
        assert_eq!(ro.0.unread_pending[&7].since, 150);
    }

    fn rules(t: &str) -> Rules {
        crate::rules::compile(&toml::from_str(t).unwrap()).unwrap()
    }

    #[test]
    fn landing_asks_the_merge_protections_as_they_are_now() {
        let r = rules("[protections]\ntitle_min_length = 10\nmerge_after = true\n");
        let mut f = Facts { number: 1, title: "short".into(), now: 100, author_can_write: Some(true), ..Default::default() };
        let (why, waiting, _, _) = land_verdict(&r, &f, None, None, true);
        assert!(why[0].contains("merge protections") && why[0].contains("Title length") && !waiting, "an edited title holds it: {why:?}");
        f.title = "a long enough title".into();
        assert!(land_verdict(&r, &f, None, None, true).0.is_empty());
        f.body = "Merge-After: 2100-01-01T00:00:00Z".into();
        let (why, waiting, timed, _) = land_verdict(&r, &f, None, None, true);
        assert!(why[0].contains("may land after 2100-01-01 00:00 UTC") && waiting && timed, "a moment, not a check: {why:?}");
    }

    #[test]
    fn the_injection_mode_says_when_the_branch_rules_are_asked() {
        let ask = |mode: &str| {
            let r = reader(mode);
            (r.branch_rules_apply(Phase::Enter), r.branch_rules_apply(Phase::Land))
        };
        assert_eq!(ask("queue"), (true, true));
        assert_eq!(ask("merge"), (false, true));
        assert_eq!(ask("none"), (false, false));
        assert_eq!(Reader::new(Names { repo: "o/r".into(), base: "main".into(), label: "l".into(), build_branch: "b".into(), test_branch: "t".into(), land_branch: "l".into() }, "x").branch_rules_apply(Phase::Enter), true, "no rules written: today's behaviour");
    }
}
