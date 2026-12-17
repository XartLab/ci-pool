//! What the merge protections say of each pull request that needs a look, and writing it: the
//! check run `ci-pool merge protections` (or a deployment), the comment (off unless asked for),
//! and the label that queues a pull request by itself (auto-queue). It works on the pass's list of
//! labelled pull requests (it never reads that list itself); what else it needs of a pull request
//! is read only when the pull request is new or changed, and what it wrote is kept in the
//! queue's state, so a restart or an unchanged pass writes nothing.
use super::wire::Path;
use super::{Reader, Writer, conditions::Open, facts::{Known, Mode}};
use crate::core::{Failed, Pr, State, Written};
use crate::rules::{self, AutoQueue, Protections};
use serde_json::{Value, json};
use std::collections::HashSet;
use std::hash::{Hash, Hasher};

pub const CHECK_NAME: &str = "ci-pool merge protections";
pub const MARK: &str = "<!-- ci-pool:merge-protections -->";

/// Pull requests that are not labelled looked at in one pass: the first look at thousands of open
/// pull requests is spread over passes, the rest waits in the state.
pub const SLICE: usize = 100;
/// A write that keeps failing for one pull request is tried this often, then given up at that head.
pub const MAX_TRIES: u32 = 6;
/// What the state remembers of pull requests that are no longer looked at.
pub const REMEMBERED: usize = 8000;
/// A write given up at this head is tried again this often (seconds), and when any other write of
/// the repository has succeeded.
pub const GIVEN_UP_RETRY: u64 = 3600;


/// Where the protections of one pull request stand, and whether auto-queue takes it.
pub struct Outcome {
    pub number: u64,
    pub head: String,
    pub labelled: bool,
    pub prot: Protections,
    pub auto: AutoQueue,
}

fn digest(parts: &[&str]) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    parts.hash(&mut h);
    h.finish()
}

impl Reader {
    /// The pull requests to judge this pass: the labelled ones of the pass's list; with auto-queue
    /// also the ones that changed since the last look, the ones it waits on and a slice of the
    /// backlog. An unchanged pass reads one conditional page of the listing and nothing else.
    fn protection_targets(&mut self, auto: bool, state: &mut State, ready: &[Pr]) -> Vec<Open> {
        let mut opens = std::mem::take(&mut self.opens);
        let mut targets: Vec<Open> = Vec::new();
        let mut newest = state.looked_until.clone();
        let mut changed: Vec<Open> = Vec::new();
        match opens.recent(self, &state.looked_until, auto) {
            Ok(r) => {
                newest = r.newest;
                let take: HashSet<u64> = r.opens.iter().map(|o| o.number).collect();
                for o in &r.opens {
                    opens.insert(o.clone());
                }
                for (n, b) in r.bodies.into_iter().filter(|(n, _)| take.contains(n)) {
                    let at = r.opens.iter().find(|o| o.number == n).map(|o| o.updated_at.clone()).unwrap_or_default();
                    self.keep_body(n, &at, b);
                }
                changed = r.opens;
            }
            Err(e) => self.said(&e),
        }
        for p in ready {
            match opens.get(p.number, &p.head_sha).cloned() {
                Some(o) => targets.push(o),
                None => {
                    if let Some(Ok(Some((o, body)))) = self.read_gated(&mut opens, p.number) {
                        self.keep_body(p.number, &o.updated_at, body);
                        targets.push(o);
                    }
                }
            }
        }
        // A labelled pull request that left the labelled ones and is closed or merged is forgotten.
        let now_set: std::collections::BTreeSet<u64> = ready.iter().map(|p| p.number).collect();
        let mut still = now_set.clone();
        for n in departed(&state.last_labelled, &now_set) {
            match self.read_gated(&mut opens, n) {
                Some(Ok(None)) => forget(state, n),
                Some(Ok(Some(_))) => {}
                // Not read this time (budget, stop, error): looked at again next pass.
                _ => {
                    still.insert(n);
                }
            }
        }
        state.last_labelled = still;
        if auto {
            let have: HashSet<u64> = targets.iter().map(|t| t.number).collect();
            let mut more: Vec<u64> = Vec::new();
            let add = |n: u64, more: &mut Vec<u64>| {
                if !have.contains(&n) && !more.contains(&n) {
                    more.push(n);
                }
            };
            for o in changed.iter().filter(|o| !o.draft) {
                add(o.number, &mut more);
            }
            for n in state.auto_watch.keys().chain(state.backlog.iter()) {
                add(*n, &mut more);
            }
            let (now_n, later) = slice(more);
            state.backlog = later;
            for n in now_n {
                let o = match changed.iter().find(|o| o.number == n) {
                    Some(o) => Some(o.clone()),
                    None => match self.read_gated(&mut opens, n) {
                        Some(Ok(o)) => o.map(|(o, body)| {
                            self.keep_body(n, &o.updated_at, body);
                            o
                        }),
                        _ => {
                            state.backlog.insert(n);
                            continue;
                        }
                    },
                };
                match o {
                    Some(o) if !o.draft => targets.push(o),
                    Some(_) => {}
                    None => forget(state, n),
                }
            }
        }
        state.looked_until = newest;
        let keep: HashSet<u64> = targets.iter().map(|t| t.number).chain(ready.iter().map(|p| p.number)).collect();
        opens.retain(&keep);
        self.opens = opens;
        self.memos.keep_only(&keep);
        targets
    }

    /// One read of a pull request under the look budget: None when the budget is spent or GitHub said
    /// stop (nothing is asked; try again next pass).
    pub(super) fn read_gated(&mut self, opens: &mut super::opens::Opens, n: u64) -> Option<Result<Option<(Open, String)>, String>> {
        if self.waiting_words().is_some() || !super::budget::take_request() {
            return None;
        }
        Some(opens.read_one(self, n))
    }

    /// The verdict for each pull request that needs a look; empty when no protection or
    /// auto-queue is written.
    pub fn protection_outcomes(&mut self, state: &mut State, ready: &[Pr]) -> Vec<Outcome> {
        let Some(rules) = self.rules.clone().filter(|r| r.reports()) else { return Vec::new() };
        let label = self.names.label.clone();
        let open = self.protection_targets(rules.switches.auto_queue, state, ready);
        let prs: Vec<Pr> = open.iter().map(|o| Pr { number: o.number, head_sha: o.head.clone() }).collect();
        let reasons = self.depends_reasons(&prs);
        let needs = rules.needs();
        let mut out = Vec::new();
        let front: Vec<u64> = ready.iter().take(5).map(|p| p.number).collect();
        for o in &open {
            let mode = Mode { fresh: false, front: front.contains(&o.number) };
            let f = self.facts_of(&Known { number: o.number, head_sha: &o.head, updated_at: &o.updated_at }, &needs, mode);
            let dep = reasons.get(&o.number).map(String::as_str);
            out.push(Outcome {
                number: o.number,
                head: o.head.clone(),
                labelled: o.labels.iter().any(|l| queue_settings::same_label(l, &label)),
                prot: rules.protections(&f, dep, self.queue_on),
                auto: rules.auto_queue(&f, dep, self.queue_on),
            });
        }
        out
    }

    /// What a dry run says: one line per pull request, nothing written and nothing remembered.
    pub fn protections_lines(&mut self, state: &mut State, ready: &[Pr]) -> Vec<String> {
        self.protection_outcomes(&mut state.clone(), ready).iter().map(line).collect()
    }

    /// Says what could not be done once, until it works again.
    pub(super) fn said(&mut self, e: &str) {
        if e.is_empty() {
            self.prot_said.clear();
        } else if self.prot_said != e {
            self.note = Some(format!("merge protections: {e}"));
            self.prot_said = e.to_string();
        }
    }
}

/// The labelled pull requests of the last pass that are not labelled now.
fn departed(before: &std::collections::BTreeSet<u64>, now: &std::collections::BTreeSet<u64>) -> Vec<u64> {
    before.difference(now).copied().collect()
}

fn line(o: &Outcome) -> String {
    format!("#{} merge protections: {}{}", o.number, o.prot.title(), rules::auto_row(&o.auto).map(|r| format!("; {r}")).unwrap_or_default())
}

/// What a failed write does to the pull request it failed for, and to nobody else: it is tried
/// again after a wait that doubles (half a minute, at most an hour), `MAX_TRIES` times at the same
/// head, then given up until the head changes. Returns whether to say so now (once, when given up).
fn record_failure(state: &mut State, n: u64, head: &str, why: &str, now: u64) -> bool {
    let f = state.failed.entry(n).or_default();
    if f.head != head {
        *f = Failed { head: head.to_string(), ..Failed::default() };
    }
    f.tries += 1;
    f.last_at = now;
    f.why = why.to_string();
    // Half a minute, doubling, at most an hour; once given up, again every hour.
    f.retry_at = now + if f.tries >= MAX_TRIES { GIVEN_UP_RETRY } else { (30u64 << (f.tries - 1).min(7)).min(3600) };
    let first = f.tries >= MAX_TRIES && !f.given_up;
    f.given_up = f.tries >= MAX_TRIES;
    first
}

#[derive(Debug, PartialEq, Eq)]
enum CommentPlan {
    Write,
    Remove,
    Leave,
}

/// What to do with the comment of the report: write it when asked for and there is something to
/// say; take away the one this queue wrote earlier when `post_comment` is off now or there is
/// nothing to say any more.
/// Whether something was written: the check run (or deployment) was, or the comment was and the
/// call succeeded. A comment that failed is not "a write worked" (that lets given-up ones go again).
fn a_write_worked(check_written: bool, plan: CommentPlan, comment_ok: bool) -> bool {
    check_written || (comment_ok && plan != CommentPlan::Leave)
}

fn comment_plan(wrote_before: bool, wanted: bool, has_items: bool) -> CommentPlan {
    match (wanted && has_items, wrote_before) {
        (true, _) => CommentPlan::Write,
        (false, true) => CommentPlan::Remove,
        (false, false) => CommentPlan::Leave,
    }
}

/// The first `SLICE` of the pull requests still to be looked at, and the rest for later passes.
fn slice(mut more: Vec<u64>) -> (Vec<u64>, std::collections::BTreeSet<u64>) {
    let later = more.split_off(more.len().min(SLICE));
    (more, later.into_iter().collect())
}

/// A pull request that is closed, merged or gone: nothing about it is watched or remembered.
fn forget(state: &mut State, n: u64) {
    state.auto_watch.remove(&n);
    state.backlog.remove(&n);
    state.written.remove(&n);
    state.failed.remove(&n);
    state.auto_labelled.remove(&n);
    state.seen.remove(&n);
}

/// What one pass of writes came to.
#[derive(Default)]
struct Round {
    /// A write was made (a request that GitHub accepted): not "there was nothing to write".
    worked: bool,
    failed_now: Vec<u64>,
    gave_up: Vec<String>,
}

impl Round {
    fn finish(&self, state: &mut State, now: u64) {
        if self.worked {
            resume_given_up(state, now, &self.failed_now);
        }
    }
}

/// Takes in what writing for one pull request came to: a failure is recorded for it alone, a write
/// that was made counts as working, nothing to write counts as nothing.
fn settle(state: &mut State, o: &Outcome, result: Result<bool, String>, now: u64, round: &mut Round) {
    match result {
        Ok(wrote) => {
            state.failed.remove(&o.number);
            round.worked |= wrote;
        }
        // A write the stop kept from being made is owed, nothing more: no try is used up.
        Err(e) if e.starts_with("not sent, ")||e.starts_with("graphql: not sent, ") => {}
        Err(e) => {
            round.failed_now.push(o.number);
            if record_failure(state, o.number, &o.head, &e, now) {
                round.gave_up.push(format!("#{} ({e})", o.number));
            }
        }
    }
}

/// How many given-up pull requests one pass of successful writes wakes, and how long after its
/// last try one may be woken.
pub const WAKE_PER_PASS: usize = 3;
pub const WAKE_MIN_GAP: u64 = 600;

/// A write was made and worked: a hint that GitHub is well again, not a wake-up for everything
/// given up. At most `WAKE_PER_PASS` of them are tried in the next pass, the one tried longest ago
/// first, none tried less than `WAKE_MIN_GAP` ago and none that failed in this pass; the rest keep
/// their hourly turn.
fn resume_given_up(state: &mut State, now: u64, failed_now: &[u64]) {
    let mut due: Vec<(u64, u64)> = state.failed.iter().filter(|(n, f)| f.given_up && !failed_now.contains(n) && f.retry_at > now && now.saturating_sub(f.last_at) >= WAKE_MIN_GAP).map(|(n, f)| (f.last_at, *n)).collect();
    due.sort();
    for (_, n) in due.into_iter().take(WAKE_PER_PASS) {
        if let Some(f) = state.failed.get_mut(&n) {
            f.retry_at = now;
        }
    }
}

/// Whether writes for this pull request are paused after a failure at this head.
fn paused(state: &State, n: u64, head: &str, now: u64) -> bool {
    state.failed.get(&n).is_some_and(|f| f.head == head && now < f.retry_at)
}

impl Writer {
    /// One pass: the check (or deployment), the comment and the auto-queue label made to match
    /// what the protections say, for the pull requests that needed a look. What was written is
    /// kept in `state`. Returns nothing: a dry run is `Reader::protections_lines`.
    pub(super) fn protections_pass(&mut self, state: &mut State, ready: &[Pr]) -> Vec<String> {
        let now = crate::now();
        // A pull request the queue took the label from is not labelled again until it changes.
        for n in std::mem::take(&mut self.0.ejected) {
            if let Ok(v) = self.0.get(&Path::repo(&self.0.names.repo).then("/pulls").num(n)) {
                if let Some(h) = v["head"]["sha"].as_str() {
                    state.auto_labelled.insert(n, h.to_string());
                }
            }
        }
        let outcomes = self.0.protection_outcomes(state, ready);
        let (deployments, comment) = self.0.rules.as_ref().map_or((false, false), |r| (r.deployments, r.switches.post_comment));
        let mut round = Round::default();
        for o in &outcomes {
            state.seen.insert(o.number, now);
            if o.labelled {
                state.auto_labelled.insert(o.number, o.head.clone());
            }
            if matches!(o.auto, AutoQueue::Soon(_)) {
                state.auto_watch.insert(o.number, o.head.clone());
            } else {
                state.auto_watch.remove(&o.number);
            }
            if paused(state, o.number, &o.head, now) {
                continue;
            }
            let label_due = label_wanted(o, state);
            let mut result = match self.publish(o, state, deployments, comment, now, label_due) {
                Some(result) => result,
                None => {
                    if !o.labelled {
                        state.backlog.insert(o.number);
                    }
                    continue;
                }
            };
            if result.is_ok() && label_due {
                let label = self.0.names.label.clone();
                result = self.add_label(o.number, &label).map(|_| true);
                if result.is_ok() {
                    state.auto_labelled.insert(o.number, o.head.clone());
                }
            }
            settle(state, o, result, now, &mut round);
        }
        round.finish(state, now);
        let gave_up = round.gave_up;
        if !gave_up.is_empty() {
            self.0.said(&format!("gave up writing for {} after {MAX_TRIES} tries each; it is tried again every hour, when another write works and when the pull request gets a new commit", gave_up.join(", ")));
        } else if state.failed.is_empty() {
            self.0.said("");
        }
        prune(state);
        Vec::new()
    }

    /// None leaves the report and any label for the next pass without recording a refusal.
    /// The check run (or deployment) is written to its final state and recorded first: the comment
    /// is a second thing, and one that cannot be written is said and tried again later, without
    /// holding the pull request back.
    fn publish(&mut self, o: &Outcome, state: &mut State, deployments: bool, comment: bool, now: u64, label_due: bool) -> Option<Result<bool, String>> {
        let body = o.prot.markdown(rules::auto_row(&o.auto).as_deref());
        let conclusion = o.prot.conclusion().unwrap_or("pending");
        let key = to_write(o, state, &body, conclusion, comment, deployments, now);
        if (key.is_some() || label_due) && !state.telling.charge(o.number) {
            return None;
        }
        let Some(key) = key else { return Some(Ok(false)) };
        Some(self.write_report(o, state, (deployments, comment), now, (key, &body, conclusion)))
    }

    fn write_report(&mut self, o: &Outcome, state: &mut State, (deployments, comment): (bool, bool), now: u64, (key, body, conclusion): (u64, &str, &str)) -> Result<bool, String> {
        let known = state.written.get(&o.number).cloned();
        let same = known.as_ref().filter(|m| m.head == o.head && m.digest == key);
        let mut deployment = known.as_ref().filter(|m| m.head == o.head).and_then(|m| m.deployment);
        let mut wrote = false;
        if same.is_none() {
            if deployments {
                deployment = Some(self.deployment(o, conclusion, deployment)?);
            } else {
                self.check(o, body, conclusion)?;
            }
            wrote = true;
        }
        let was = known.as_ref().filter(|m| m.head == o.head).is_some_and(|m| m.commented);
        let plan = comment_plan(was, comment, !o.prot.items.is_empty());
        let (mut commented, mut why, mut retry) = (was, String::new(), 0);
        let done = match plan {
            CommentPlan::Write => self.comment(o.number, Some(format!("{MARK}\n{body}"))).map(|_| true),
            CommentPlan::Remove => self.comment(o.number, None).map(|_| false),
            CommentPlan::Leave => Ok(was),
        };
        match done {
            Ok(c) => {
                commented = c;
                wrote = a_write_worked(wrote, plan, true);
            }
            Err(e) => {
                self.0.said(&format!("comment on #{}: {e}", o.number));
                (why, retry) = (e, now + GIVEN_UP_RETRY);
            }
        }
        state.written.insert(o.number, Written { head: o.head.clone(), digest: key, deployment, commented, comment_why: why, comment_retry_at: retry });
        Ok(wrote)
    }
}

/// The digest of what is to be written for this pull request, or None when it is what was last
/// written for this head (or there is nothing to say and never was).
fn to_write(o: &Outcome, state: &State, body: &str, conclusion: &str, comment: bool, deployments: bool, now: u64) -> Option<u64> {
    let known = state.written.get(&o.number);
    if o.prot.items.is_empty() && known.is_none() {
        return None;
    }
    let key = digest(&[&o.prot.title(), body, conclusion, &(comment as u8).to_string(), &(deployments as u8).to_string()]);
    let same = known.filter(|m| m.head == o.head && m.digest == key);
    // The same report is not written again; a comment that is still owed is tried again when its turn comes.
    let owed = same.is_some_and(|m| now >= m.comment_retry_at && match comment_plan(m.commented, comment, !o.prot.items.is_empty()) { CommentPlan::Write => !m.commented, CommentPlan::Remove => m.commented, CommentPlan::Leave => false });
    (same.is_none() || owed).then_some(key)
}

/// Whether auto-queue puts the label on now: it takes the pull request, which has no label, and
/// the label was not put on or taken off at this very head before (a pull request the queue left
/// out, or whose label a person removed, waits for a new commit).
fn label_wanted(o: &Outcome, state: &State) -> bool {
    o.auto == AutoQueue::Now && !o.labelled && state.auto_labelled.get(&o.number) != Some(&o.head)
}

/// What was written is remembered for the pull requests a look still reaches; the memory of
/// old ones does not grow for ever. Past the bound the ones seen longest ago go first (a closed
/// pull request is never seen again, so it goes before an open one that is looked at).
fn prune(state: &mut State) {
    fn cut<V>(map: &mut std::collections::BTreeMap<u64, V>, seen: &std::collections::BTreeMap<u64, u64>) {
        if map.len() <= REMEMBERED {
            return;
        }
        let mut keys: Vec<u64> = map.keys().copied().collect();
        keys.sort_by_key(|k| seen.get(k).copied().unwrap_or(0));
        for k in keys.into_iter().take(map.len() - REMEMBERED) {
            map.remove(&k);
        }
    }
    let seen = state.seen.clone();
    cut(&mut state.written, &seen);
    cut(&mut state.auto_labelled, &seen);
    cut(&mut state.failed, &seen);
    cut(&mut state.auto_watch, &seen);
    let mut s = std::mem::take(&mut state.seen);
    cut(&mut s, &seen);
    state.seen = s;
}

impl Writer {
    pub(super) fn add_label(&mut self, pr: u64, label: &str) -> Result<(), String> {
        let repo = self.0.names.repo.clone();
        let (s, v) = self.send("POST", &Path::repo(&repo).then("/issues").num(pr).then("/labels"), Some(json!({"labels": [label]})))?;
        if s == 200 { Ok(()) } else { Err(format!("add label {label} to #{pr}: {s} {}", v["message"])) }
    }

    /// The check run of the protections on the head commit: made once, then updated in place.
    fn check(&mut self, o: &Outcome, body: &str, conclusion: &str) -> Result<(), String> {
        let repo = self.0.names.repo.clone();
        let mut b = json!({"name": CHECK_NAME, "head_sha": o.head, "output": {"title": o.prot.title(), "summary": body.chars().take(60_000).collect::<String>()}});
        if conclusion == "pending" {
            b["status"] = json!("in_progress");
        } else {
            b["status"] = json!("completed");
            b["conclusion"] = json!(conclusion);
        }
        let found = self.0.get(&Path::repo(&repo).then("/commits").seg(&o.head).then("/check-runs").query("check_name", CHECK_NAME)).ok().and_then(|v| v["check_runs"].as_array().and_then(|l| l.first().and_then(|c| c["id"].as_u64())));
        let (s, v) = match found {
            Some(id) => self.send("PATCH", &Path::repo(&repo).then("/check-runs").num(id), Some(b))?,
            None => self.send("POST", &Path::repo(&repo).then("/check-runs"), Some(b))?,
        };
        match s {
            200 | 201 => Ok(()),
            401 | 403 | 404 => Err(format!("{}: {s} {} (only a GitHub App token can write check runs; set reporting_method = \"deployments\" to report with a personal token)", super::surface_io::REFUSED, v["message"])),
            _ => Err(format!("check run of #{}: {s} {}", o.number, v["message"])),
        }
    }

    /// The verdict as a deployment named like the check, for a workflow that reads deployments.
    fn deployment(&mut self, o: &Outcome, conclusion: &str, known: Option<u64>) -> Result<u64, String> {
        let repo = self.0.names.repo.clone();
        if let Some(id) = known {
            return self.deployment_status(o, conclusion, id).map(|_| id);
        }
        let (s, v) = self.send("POST", &Path::repo(&repo).then("/deployments"), Some(json!({"ref": o.head, "environment": CHECK_NAME, "auto_merge": false, "required_contexts": [], "transient_environment": true, "description": o.prot.title()})))?;
        let Some(id) = v["id"].as_u64().filter(|_| s == 201) else { return Err(format!("deployment for #{}: {s} {}", o.number, v["message"])) };
        self.deployment_status(o, conclusion, id).map(|_| id)
    }

    /// The state of the one deployment of a pull request's head: said again, never made again.
    fn deployment_status(&mut self, o: &Outcome, conclusion: &str, id: u64) -> Result<(), String> {
        let repo = self.0.names.repo.clone();
        let state = match conclusion {
            "success" | "neutral" => "success",
            "failure" => "failure",
            _ => "pending",
        };
        let (s, v) = self.send("POST", &Path::repo(&repo).then("/deployments").num(id).then("/statuses"), Some(json!({"state": state, "description": o.prot.title().chars().take(140).collect::<String>()})))?;
        if s == 201 { Ok(()) } else { Err(format!("deployment status of #{}: {s} {}", o.number, v["message"])) }
    }

    /// The one comment of the protections: written or edited with `body`, deleted when it is None.
    /// Only a comment of this token's own login is edited or deleted (without a login nothing is
    /// touched); every answer is checked, a refusal is an error like any failed write.
    fn comment(&mut self, pr: u64, body: Option<String>) -> Result<(), String> {
        let repo = self.0.names.repo.clone();
        // An App installation token cannot read its own login: the comment is then found by its
        // marker among the comments of bots, as the report comment of the surface is.
        let me = self.0.actor().login.to_lowercase();
        let id = super::walk(&format!("protection comments of {repo}#{pr}"), "remove obsolete comments", |page| {
            let v = self.0.get(&Path::repo(&repo).then("/issues").num(pr).then("/comments").query("per_page", "100").query_num("page", u64::from(page)))?;
            let list = v.as_array().ok_or_else(|| format!("{repo}#{pr}: missing comments list"))?;
            let id = own_comment(list, &me);
            Ok(if id.is_some() || list.len() < 100 { super::paging::Step::Done(id) } else { super::paging::Step::more(list) })
        })?;
        let (what, s, v, ok): (&str, u16, Value, &[u16]) = match (id, body) {
            (Some(i), Some(b)) => {
                let (s, v) = self.send("PATCH", &Path::repo(&repo).then("/issues/comments").num(i), Some(json!({"body": b})))?;
                ("edit the comment", s, v, &[200])
            }
            (Some(i), None) => {
                let (s, v) = self.send("DELETE", &Path::repo(&repo).then("/issues/comments").num(i), None)?;
                ("delete the comment", s, v, &[204, 404])
            }
            (None, Some(b)) => {
                let (s, v) = self.send("POST", &Path::repo(&repo).then("/issues").num(pr).then("/comments"), Some(json!({"body": b})))?;
                ("write the comment", s, v, &[201])
            }
            (None, None) => return Ok(()),
        };
        answered(what, pr, s, &v, ok)
    }
}

/// The comment of the queue's own among a page of comments: marked, and written by this login; with no
/// login known (an App installation token) one written by a bot: a person's comment is never touched.
fn own_comment(list: &[Value], me: &str) -> Option<u64> {
    let ours = |c: &Value| if me.is_empty() { c["user"]["type"].as_str() == Some("Bot") } else { c["user"]["login"].as_str().is_some_and(|l| l.to_lowercase() == me) };
    list.iter().find(|c| c["body"].as_str().is_some_and(|b| b.contains(MARK)) && ours(c)).and_then(|c| c["id"].as_u64())
}

/// A write that GitHub refused (any status that is not one of `ok`) is an error, so it is tried
/// again, reported and never recorded as done.
fn answered(what: &str, pr: u64, status: u16, v: &Value, ok: &[u16]) -> Result<(), String> {
    if ok.contains(&status) { Ok(()) } else { Err(format!("{what} of #{pr}: {status} {}", v["message"].as_str().unwrap_or(""))) }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn outcome(head: &str, labelled: bool, auto: AutoQueue, prot_text: &str) -> Outcome {
        let s: queue_settings::Settings = toml::from_str(&format!("[protections]\nmerge_after = true\nauto_queue = true\n[enter]\nlabels = [\"{prot_text}\"]\n")).unwrap();
        let rules = rules::compile(&s).unwrap();
        let f = rules::facts::Facts { number: 5, title: "t".into(), now: 100, author_can_write: Some(true), ..Default::default() };
        Outcome { number: 5, head: head.into(), labelled, prot: rules.protections(&f, None, true), auto }
    }

    #[test]
    fn an_unchanged_pass_writes_nothing_even_after_a_restart() {
        let o = outcome("h1", false, AutoQueue::NotYet("x".into()), "a");
        let mut state = State::default();
        let body = o.prot.markdown(rules::auto_row(&o.auto).as_deref());
        let conclusion = o.prot.conclusion().unwrap_or("pending");
        let key = to_write(&o, &state, &body, conclusion, false, false, 0).expect("first time it is written");
        state.written.insert(5, Written { head: "h1".into(), digest: key, deployment: Some(9), ..Default::default() });
        // The state goes to disk and comes back: a restart.
        let state: State = serde_json::from_str(&serde_json::to_string(&state).unwrap()).unwrap();
        assert_eq!(to_write(&o, &state, &body, conclusion, false, false, 0), None, "same head, same report: no check, no status, no comment");
        let moved = outcome("h2", false, AutoQueue::NotYet("x".into()), "a");
        assert!(to_write(&moved, &state, &body, conclusion, false, false, 0).is_some(), "a new head is written");
        assert!(to_write(&o, &state, &body, conclusion, true, false, 0).is_some(), "turning the comment on is written");
    }

    #[test]
    fn a_pull_request_the_queue_left_out_is_not_labelled_again_until_its_head_changes() {
        let mut state = State::default();
        let now = outcome("h1", false, AutoQueue::Now, "a");
        assert!(label_wanted(&now, &state), "never labelled: auto-queue labels it");
        state.auto_labelled.insert(5, "h1".into());
        assert!(!label_wanted(&now, &state), "the label is gone at the same head: left out or removed by a person");
        assert!(label_wanted(&outcome("h2", false, AutoQueue::Now, "a"), &state), "a new commit lets it in again");
        assert!(!label_wanted(&outcome("h2", true, AutoQueue::Now, "a"), &state), "already labelled");
        assert!(!label_wanted(&outcome("h3", false, AutoQueue::Soon("x".into()), "a"), &state));
        // It does not need `show_state`: the memory is the queue's state, which a restart keeps.
        let back: State = serde_json::from_str(&serde_json::to_string(&state).unwrap()).unwrap();
        assert_eq!(back.auto_labelled.get(&5).map(String::as_str), Some("h1"));
    }

    #[test]
    fn the_first_look_at_thousands_is_spread_over_passes() {
        let (mut left, mut passes, mut looked) = ((1..=10_000u64).collect::<Vec<_>>(), 0, 0);
        while !left.is_empty() {
            let (now, later) = slice(left);
            assert!(now.len() <= SLICE);
            looked += now.len();
            left = later.into_iter().collect();
            passes += 1;
        }
        assert_eq!((looked, passes), (10_000, 10_000 / SLICE));
    }

    #[test]
    fn turning_post_comment_off_removes_the_comment_written_before() {
        assert_eq!(comment_plan(true, false, true), CommentPlan::Remove, "off now, written before");
        assert_eq!(comment_plan(false, false, true), CommentPlan::Leave, "off and never written: nothing to touch");
        assert_eq!(comment_plan(false, true, true), CommentPlan::Write);
        assert_eq!(comment_plan(true, true, false), CommentPlan::Remove, "nothing to say any more");
    }

    #[test]
    fn a_closed_or_gone_pull_request_is_forgotten_everywhere() {
        let mut st = State::default();
        st.auto_watch.insert(5, "h".into());
        st.backlog.insert(5);
        st.written.insert(5, Written::default());
        st.failed.insert(5, Failed::default());
        st.auto_labelled.insert(5, "h".into());
        st.seen.insert(5, 1);
        st.auto_watch.insert(6, "h".into());
        forget(&mut st, 5);
        assert!(st.auto_watch.keys().eq([6].iter()) && st.backlog.is_empty() && st.written.is_empty() && st.failed.is_empty() && st.auto_labelled.is_empty() && st.seen.is_empty());
    }

    #[test]
    fn a_failed_write_waits_longer_each_time_then_is_given_up_once_for_that_pull_request_alone() {
        let mut st = State::default();
        let mut said = Vec::new();
        let mut at = 1000;
        for i in 1..=8 {
            said.push(record_failure(&mut st, 5, "h", "502", at));
            assert!(paused(&st, 5, "h", at), "paused right after a failure (try {i})");
            at = st.failed[&5].retry_at;
        }
        assert_eq!(said, [false, false, false, false, false, true, false, false], "said once, when given up");
        assert!(st.failed[&5].given_up && paused(&st, 5, "h", at - 1) && !paused(&st, 5, "h", at), "given up at this head: an hour between tries");
        assert!(!paused(&st, 5, "h2", 0) && !paused(&st, 6, "h", 0), "a new head, and any other pull request, are not held back");
        let mut st = State::default();
        let waits: Vec<u64> = (1..=8).map(|_| { record_failure(&mut st, 5, "h", "502", 0); st.failed[&5].retry_at }).collect();
        assert_eq!(waits, [30, 60, 120, 240, 480, 3600, 3600, 3600], "half a minute, doubling; once given up, an hour");
    }

    #[test]
    fn a_given_up_write_is_tried_again_when_its_hour_has_passed_or_another_write_worked() {
        let mut st = State::default();
        for _ in 0..MAX_TRIES {
            record_failure(&mut st, 5, "h", "502", 1000);
        }
        record_failure(&mut st, 6, "h", "502", 1000);
        assert!(paused(&st, 5, "h", 1000 + 3599) && !paused(&st, 5, "h", 1000 + 3600), "after an hour");
        resume_given_up(&mut st, 1100, &[]);
        assert!(paused(&st, 5, "h", 1100), "tried ten minutes ago or less: not hurried by someone else's success");
        resume_given_up(&mut st, 1000 + WAKE_MIN_GAP, &[]);
        assert!(!paused(&st, 5, "h", 1000 + WAKE_MIN_GAP), "another write worked and its last try is old enough: it goes again");
        assert!(paused(&st, 6, "h", 1010), "one that is only waiting is not hurried");
        let mut again = State::default();
        for _ in 0..MAX_TRIES {
            record_failure(&mut again, 5, "h", "502", 1000);
        }
        resume_given_up(&mut again, 2000, &[5]);
        assert!(paused(&again, 5, "h", 2000), "not the one that failed in this very pass");
    }

    #[test]
    fn a_given_up_write_is_tried_once_an_hour_however_often_others_have_nothing_to_write() {
        let (bad, quiet) = (Outcome { number: 5, ..outcome("h", false, AutoQueue::Off, "a") }, Outcome { number: 6, ..outcome("h", false, AutoQueue::Off, "a") });
        let mut st = State::default();
        let (mut tries, mut now) = (0, 1000u64);
        while now < 1000 + 3 * 3600 {
            let mut round = Round::default();
            if !paused(&st, 5, "h", now) {
                tries += 1;
                settle(&mut st, &bad, Err("403".into()), now, &mut round);
            }
            settle(&mut st, &quiet, Ok(false), now, &mut round);
            round.finish(&mut st, now);
            now += 20;
        }
        assert!(tries <= 6 + 3 + 1, "six tries to give up (about half an hour), then once an hour: {tries}");
        let mut round = Round::default();
        settle(&mut st, &quiet, Ok(true), now, &mut round);
        round.finish(&mut st, now);
        assert!(!paused(&st, 5, "h", now), "a write that was made lets the given-up one go again");
    }

    #[test]
    fn a_failed_comment_is_not_a_write_that_worked() {
        assert!(!a_write_worked(false, CommentPlan::Write, false), "the comment failed and nothing else was written");
        assert!(a_write_worked(false, CommentPlan::Write, true));
        assert!(a_write_worked(true, CommentPlan::Write, false), "the check run was written");
        assert!(!a_write_worked(false, CommentPlan::Leave, true), "nothing to do is nothing written");
    }

    #[test]
    fn a_comment_that_cannot_be_written_is_owed_later_and_does_not_hold_the_check_back() {
        let o = outcome("h1", false, AutoQueue::NotYet("x".into()), "a");
        let body = o.prot.markdown(rules::auto_row(&o.auto).as_deref());
        let conclusion = o.prot.conclusion().unwrap_or("pending");
        let mut st = State::default();
        let key = to_write(&o, &st, &body, conclusion, true, false, 0).unwrap();
        // The check run is written and recorded; the comment failed, to be tried in an hour.
        st.written.insert(5, Written { head: "h1".into(), digest: key, comment_why: "403".into(), comment_retry_at: 3600, ..Default::default() });
        assert_eq!(to_write(&o, &st, &body, conclusion, true, false, 100), None, "nothing is written again before the comment's turn");
        assert_eq!(to_write(&o, &st, &body, conclusion, true, false, 3600), Some(key), "then the owed comment is tried");
        assert!(!paused(&st, 5, "h1", 100), "and the pull request is not paused: its label and the rest go on");
    }

    /// 1000 given-up pull requests, a pass every 20 s for `hours`; `works(pass)`: whether a write
    /// elsewhere is made in that pass, `heals(pass)`: whether a try now succeeds. Returns (tries, pass at which none is left).
    fn outage(hours: u64, works: &dyn Fn(u64) -> bool, heals: &dyn Fn(u64) -> bool) -> (u64, Option<u64>) {
        let mut st = State::default();
        for n in 1..=1000 {
            for _ in 0..MAX_TRIES {
                record_failure(&mut st, n, "h", "502", 1000);
            }
        }
        let (mut tries, mut gone) = (0, None);
        for pass in 0..hours * 180 {
            let now = 1000 + 3600 + pass * 20;
            let mut round = Round::default();
            let mut ok = Vec::new();
            for n in st.failed.keys().copied().collect::<Vec<_>>() {
                if !paused(&st, n, "h", now) {
                    tries += 1;
                    if heals(pass) {
                        ok.push(n)
                    } else {
                        record_failure(&mut st, n, "h", "502", now);
                        round.failed_now.push(n)
                    }
                }
            }
            for n in ok {
                st.failed.remove(&n);
                round.worked = true;
            }
            round.worked |= works(pass);
            round.finish(&mut st, now);
            if st.failed.is_empty() && gone.is_none() {
                gone = Some(pass);
            }
        }
        (tries, gone)
    }

    #[test]
    fn a_success_elsewhere_is_a_hint_not_a_wake_up_for_a_thousand_given_up_writes() {
        let (every, _) = outage(3, &|_| true, &|_| false);
        let (tenth, _) = outage(3, &|p| p % 10 == 0, &|_| false);
        let (never, _) = outage(3, &|_| false, &|_| false);
        // 540 passes: at most 3 woken in each, and each one's own hourly turn (1000 an hour).
        assert!(every <= 3 * 540 + 3 * 1000, "a write every pass: {every}");
        assert!(tenth <= 3 * 54 + 3 * 1000 && never <= 3 * 1000 + 1000, "{tenth} {never}");
        // The fault clears after an hour: all 1000 are written within an hour of passes.
        let (_, gone) = outage(3, &|p| p > 180, &|p| p > 180);
        assert!(gone.is_some_and(|p| p <= 180 + 181), "recovered after {gone:?} passes");
        eprintln!("GIVEN-UP tries in 3 h: every pass {every}, every 10th {tenth}, none {never}; recovered after {gone:?} passes");
    }

    #[test]
    fn a_write_the_stop_kept_from_being_made_is_owed_not_failed() {
        let o = outcome("h", false, AutoQueue::Off, "a");
        let mut st = State::default();
        let mut round = Round::default();
        for _ in 0..20 {
            settle(&mut st, &o, Err("not sent, GitHub's rate limit on `core`: waiting".to_string()), 100, &mut round);
        }
        assert!(st.failed.is_empty() && round.failed_now.is_empty() && !round.worked, "nothing is recorded, nothing is given up");
    }

    #[test]
    fn a_refused_comment_write_is_an_error_not_a_done_write() {
        let refused = json!({"message": "Resource not accessible by integration"});
        assert!(answered("edit the comment", 5, 403, &refused, &[200]).unwrap_err().contains("403 Resource not accessible"));
        assert!(answered("write the comment", 5, 422, &refused, &[201]).is_err());
        assert!(answered("delete the comment", 5, 500, &refused, &[204, 404]).is_err(), "a refused removal (post_comment turned off) is retried");
        assert!(answered("delete the comment", 5, 204, &Value::Null, &[204, 404]).is_ok() && answered("delete the comment", 5, 404, &Value::Null, &[204, 404]).is_ok(), "already gone is done");
    }

    #[test]
    fn only_a_marked_comment_of_this_login_is_the_queues_and_without_a_login_none_is() {
        let list = vec![json!({"id": 1, "body": format!("{MARK} x"), "user": {"login": "someone"}}), json!({"id": 2, "body": format!("{MARK} y"), "user": {"login": "Bot"}}), json!({"id": 3, "body": "plain", "user": {"login": "bot"}})];
        assert_eq!(own_comment(&list, "bot"), Some(2));
        assert_eq!(own_comment(&list, ""), None, "no login: a person's comment that merely carries the marker is not ours");
        let mut bots = list.clone();
        bots.push(json!({"id": 9, "body": format!("{MARK} z"), "user": {"login": "app[bot]", "type": "Bot"}}));
        assert_eq!(own_comment(&bots, ""), Some(9), "an App installation token cannot read its login: the marker among bots finds it");
    }

    #[test]
    fn a_labelled_pull_request_that_left_the_labelled_ones_is_looked_at_once_more() {
        let set = |v: &[u64]| v.iter().copied().collect::<std::collections::BTreeSet<u64>>();
        assert_eq!(departed(&set(&[1, 2, 3]), &set(&[2, 4])), [1, 3]);
        assert!(departed(&set(&[]), &set(&[2])).is_empty());
    }

    #[test]
    fn what_the_state_remembers_is_cut_down_by_last_seen_not_by_number() {
        let mut st = State::default();
        for n in 0..(REMEMBERED as u64 + 50) {
            st.written.insert(n, Written::default());
            // The lowest numbers are the ones still looked at; the highest were seen long ago.
            st.seen.insert(n, if n < 50 { 2_000_000 } else { 1_000_000 - n });
        }
        prune(&mut st);
        assert_eq!(st.written.len(), REMEMBERED);
        assert!((0..50).all(|n| st.written.contains_key(&n)), "open pull requests that are looked at stay, whatever their number");
        assert!(!st.written.contains_key(&(REMEMBERED as u64 + 49)), "the one not seen for longest goes");
    }
}
