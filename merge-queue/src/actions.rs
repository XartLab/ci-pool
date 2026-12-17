//! Workflow actions as pure planners: an action and the facts of a pull request in, the GitHub
//! calls it takes (or the reason it takes none) out. `gh/actions_io.rs` sends the calls; the
//! comment commands and the fixed switches both go through `plan`.
//!
//! There is no rule language: the fixed switches (`switches.rs`) and the comment commands pick
//! the action, this file says what it calls.
use queue_settings::ActionSpec;
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};

/// Where a request goes, as what it names. The pure layer says what a call is about; the caller
/// writes the typed path of it (`gh::wire::Path`, which encodes every name as it goes in), so no
/// planned call carries a path put together by hand.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Route {
    /// `/issues/{n}/labels`
    Labels(u64),
    /// `/issues/{n}/labels/{label}`
    Label(u64, String),
    /// `/issues/{n}/assignees`
    Assignees(u64),
    /// `/pulls/{n}/requested_reviewers`
    Requested(u64),
    /// `/issues/{n}/comments`
    Comments(u64),
    /// `/graphql`
    Graphql,
    /// The reference of a branch (`/git/refs/heads/...`).
    HeadRef(String),
    /// `/pulls/{n}/reviews/{id}/dismissals`
    Dismissal(u64, u64),
    /// `/actions/workflows/{file}/dispatches`
    Dispatch(String),
    /// `/pulls/{n}/update-branch`
    UpdateBranch(u64),
}

/// One request to GitHub.
#[derive(Debug, Clone, PartialEq)]
pub struct Call {
    pub method: &'static str,
    pub route: Route,
    pub body: Option<Value>,
    /// Statuses besides 2xx that are not a failure of this call (a label already gone).
    pub tolerate: &'static [u16],
}

fn call(method: &'static str, route: Route, body: Option<Value>) -> Call {
    Call { method, route, body, tolerate: &[] }
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Review {
    pub id: u64,
    pub user: String,
    /// `APPROVED`, `CHANGES_REQUESTED`, `COMMENTED`, `DISMISSED`.
    pub state: String,
    pub body: String,
    pub commit: String,
}

/// What an action needs to know about one pull request.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct PrFacts {
    pub number: u64,
    pub node_id: String,
    pub title: String,
    pub body: String,
    pub author: String,
    pub open: bool,
    pub merged: bool,
    pub merged_by: String,
    pub draft: bool,
    pub fork: bool,
    pub maintainer_can_modify: bool,
    pub head_sha: String,
    pub head_ref: String,
    pub base_ref: String,
    pub labels: Vec<String>,
    pub assignees: Vec<String>,
    pub requested_users: Vec<String>,
    pub team_members: Vec<String>,
    pub reviews: Vec<Review>,
    /// The base branch holds commits the head does not.
    pub behind: bool,
    pub conflicting: bool,
    /// GitHub has not worked out yet whether the pull request conflicts (`mergeable` is null).
    pub mergeable_unknown: bool,
    /// The head's history is a straight line on top of the base.
    pub linear: bool,
    /// What `delete_head_branch` has to know, read only for it: whether the list of open pull
    /// requests based on the head branch could be read, what it holds, the other open pull
    /// requests with the same head branch, the branch's commit now, and whether it is the
    /// default or a protected branch.
    pub dependents_known: bool,
    pub dependents: Vec<u64>,
    pub same_head: Vec<u64>,
    pub branch_sha: String,
    pub protected_head: bool,
    /// Earlier reviews of the same change, identified by review id.
    pub kept: Vec<u64>,
}

/// What an action needs to know besides the pull request.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Ctx {
    pub repo: String,
    /// The label that queues a pull request.
    pub queue_label: String,
    /// The account the token belongs to.
    pub bot: String,
    /// The pull request's head branch when its name can be written in a path (`gh::wire::ref_url`
    /// accepts it); empty when it cannot.
    pub head_ref: String,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Plan {
    Do(Vec<Call>),
    /// Nothing to do, and why. Not an error: the action ran.
    Skip(String),
}

fn skip(s: &str) -> Plan {
    Plan::Skip(s.to_string())
}

pub const KNOWN: [&str; 16] = ["assign", "backport", "comment", "copy", "delete_head_branch", "dequeue", "dismiss_reviews", "edit", "github_actions", "label", "queue", "rebase", "refresh", "request_reviews", "squash", "update"];

/// The few template words an action text may use: `{{ author }}`, `{{ number }}`, `{{ title }}`,
/// `{{ base }}`, `{{ head }}`. Anything else stays as written.
pub fn template(text: &str, pr: &PrFacts) -> String {
    render(text, pr, "")
}

fn render(text: &str, pr: &PrFacts, destination: &str) -> String {
    use std::fmt::Write;
    queue_settings::template::render(text, |out, name| match name {
        "author" => out.push_str(&pr.author),
        "merged_by" => out.push_str(&pr.merged_by),
        "number" => write!(out, "{}", pr.number).unwrap(),
        "title" => out.push_str(&pr.title),
        "body" => out.push_str(&pr.body),
        "base" => out.push_str(&pr.base_ref),
        "head" => out.push_str(&pr.head_ref),
        "destination_branch" => out.push_str(destination),
        "labels" => out.push_str(&pr.labels.join(", ")),
        "assignees" => mentions(out, pr.assignees.iter().map(String::as_str)),
        "approvers" => {
            let mut approved = BTreeMap::new();
            for r in &pr.reviews {
                match r.state.as_str() {
                    "APPROVED" => { approved.insert(r.user.to_ascii_lowercase(), r.user.as_str()); }
                    "CHANGES_REQUESTED" | "DISMISSED" => { approved.remove(&r.user.to_ascii_lowercase()); }
                    _ => {}
                }
            }
            mentions(out, approved.into_values());
        }
        _ => write!(out, "{{{{ {name} }}}}").unwrap(),
    })
}

fn mentions<'a>(out: &mut String, users: impl Iterator<Item = &'a str>) {
    for (i, user) in users.filter(|s| !s.is_empty()).enumerate() {
        if i != 0 { out.push_str(", "); }
        out.push('@');
        out.push_str(user);
    }
}

fn lower(v: &[String]) -> BTreeSet<String> {
    v.iter().map(|s| s.to_lowercase()).collect()
}

pub fn label_color(name: &str) -> String {
    let hash = name.bytes().fold(2166136261u32, |h, b| (h ^ u32::from(b.to_ascii_lowercase())).wrapping_mul(16777619));
    format!("{:06x}", hash & 0xffffff)
}

pub fn resolve_labels(a: &mut ActionSpec, initial: &[String]) {
    let have = lower(initial);
    for label in std::mem::take(&mut a.toggle) {
        if have.contains(&label.to_lowercase()) { a.remove.push(label); } else { a.add.push(label); }
    }
    if std::mem::take(&mut a.remove_all) {
        let keep = lower(&a.add);
        a.remove.extend(initial.iter().filter(|l| !keep.contains(&l.to_lowercase())).cloned());
    }
}

pub fn label(a: &ActionSpec, ctx: &Ctx, pr: &PrFacts) -> Plan {
    if a.remove_all || !a.toggle.is_empty() {
        let mut fixed = a.clone();
        resolve_labels(&mut fixed, &pr.labels);
        return label(&fixed, ctx, pr);
    }
    let have = lower(&pr.labels);
    let gone = lower(&a.remove);
    let remove: Vec<_> = pr.labels.iter().filter(|l| gone.contains(&l.to_lowercase())).collect();
    let mut seen = have;
    let add: Vec<_> = a.add.iter().filter(|l| !gone.contains(&l.to_lowercase()) && seen.insert(l.to_lowercase())).collect();
    if pr.labels.len() + add.len() - remove.len() > 100 {
        return Plan::Skip("a pull request holds at most 100 labels: nothing was changed".into());
    }
    let mut calls = Vec::new();
    if !add.is_empty() {
        calls.push(call("POST", Route::Labels(pr.number), Some(json!({"labels": add}))));
    }
    for l in remove {
        calls.push(Call { tolerate: &[404], ..call("DELETE", Route::Label(pr.number, l.clone()), None) });
    }
    if !add.is_empty() && pr.labels.len() + add.len() > 100 { calls.rotate_left(1); }
    if calls.is_empty() { skip("the labels are already as described") } else { Plan::Do(calls) }
}


pub fn assign(a: &ActionSpec, _ctx: &Ctx, pr: &PrFacts) -> Plan {
    let names = |v: &[String]| -> Vec<String> {
        let mut seen = BTreeSet::new();
        let mut result = Vec::new();
        for user in v {
            let rendered = template(user, pr);
            for login in rendered.split(',').map(|s| s.trim().trim_start_matches('@')) {
                if !login.is_empty() && !login.ends_with("[bot]") && seen.insert(login.to_ascii_lowercase()) { result.push(login.to_string()); }
            }
        }
        result
    };
    let adds: Vec<String> = names(&a.add_users).into_iter().chain(names(&a.users)).collect();
    let removes = names(&a.remove_users);
    // Named to be added and removed at once: neither.
    let both: BTreeSet<String> = lower(&adds).intersection(&lower(&removes)).cloned().collect();
    let have = lower(&pr.assignees);
    let mut add: Vec<String> = Vec::new();
    for u in adds.iter().filter(|u| !both.contains(&u.to_lowercase()) && !have.contains(&u.to_lowercase())) {
        if !add.contains(u) {
            add.push(u.clone());
        }
    }
    add.truncate(10);
    let mut remove: Vec<String> = removes.into_iter().filter(|u| !both.contains(&u.to_lowercase()) && have.contains(&u.to_lowercase())).collect();
    remove.truncate(40);
    let mut calls = Vec::new();
    if !add.is_empty() {
        calls.push(call("POST", Route::Assignees(pr.number), Some(json!({"assignees": add}))));
    }
    if !remove.is_empty() {
        calls.push(call("DELETE", Route::Assignees(pr.number), Some(json!({"assignees": remove}))));
    }
    if calls.is_empty() { skip("the assignees are already as described") } else { Plan::Do(calls) }
}

#[cfg(test)]
#[test]
fn assignment_events_expand_people_and_cancel_overlap() {
    use crate::switches::{actions_for, needs_conflicts, Event};
    let set: queue_settings::Settings = toml::from_str("assign_users = {conflicts=['{{author}}'], landed=['{{merged_by}}','next','stay']}\nunassign_users = {landed=['{{assignees}}']}").unwrap();
    set.check_actions().unwrap();
    assert!(needs_conflicts(&set));
    let p = PrFacts { merged_by: "merger".into(), assignees: vec!["old".into(), "stay".into()], ..Default::default() };
    assert!(actions_for(&set, &[Event::Left], &p).is_empty());
    let a = actions_for(&set, &[Event::Landed], &p).remove(0);
    let ctx = Ctx { repo: "o/r".into(), queue_label: String::new(), bot: String::new(), head_ref: String::new() };
    let Plan::Do(calls) = assign(&a, &ctx, &p) else { panic!() };
    assert_eq!(calls[0].body, Some(json!({"assignees":["merger","next"]})));
    assert_eq!(calls[1].body, Some(json!({"assignees":["old"]})));
}

/// `name` or `name@weight`: the name and its weight (at least 1).
fn weighted(s: &str) -> (String, u32) {
    match s.rsplit_once('@') {
        Some((n, w)) if !n.is_empty() => (n.to_string(), w.parse().unwrap_or(1).max(1)),
        _ => (s.to_string(), 1),
    }
}

/// `count` of the weighted names, none twice, chosen by a fixed walk seeded from the pull request
/// number: the same pull request gets the same people on every evaluation.
pub fn pick_weighted(names: &[String], count: usize, seed: u64) -> Vec<String> {
    let mut pool: Vec<(String, u32)> = names.iter().map(|n| weighted(n)).collect();
    let mut out = Vec::new();
    let mut x = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
    while out.len() < count && !pool.is_empty() {
        x = x.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        let total: u64 = pool.iter().map(|p| p.1 as u64).sum();
        let mut at = (x >> 33) % total;
        let i = pool.iter().position(|p| if at < p.1 as u64 { true } else { at -= p.1 as u64; false }).unwrap_or(0);
        out.push(pool.remove(i).0);
    }
    out
}

pub fn request_reviews(a: &ActionSpec, _ctx: &Ctx, pr: &PrFacts) -> Plan {
    let mut taken = lower(&pr.requested_users);
    taken.extend(pr.reviews.iter().map(|r| r.user.to_lowercase()));
    // An explicit weight wins over membership. A person in several teams counts only once.
    let mut seen = BTreeSet::new();
    let names: Vec<String> = a.users.iter().map(|u| template(u, pr)).chain(pr.team_members.iter().cloned())
        .filter(|n| {
            let login = weighted(n).0;
            !login.eq_ignore_ascii_case(&pr.author) && seen.insert(login.to_ascii_lowercase())
        }).collect();
    let free = |n: &String| !taken.contains(&weighted(n).0.to_lowercase());
    let mut users: Vec<String> = if a.random_count > 0 {
        // Those of the names already asked, or who already reviewed, count toward the number: a
        // second try after a lost answer asks for nobody else.
        let already = names.iter().filter(|n| !free(n)).count();
        let need = (a.random_count as usize).saturating_sub(already);
        let free_names: Vec<String> = names.iter().filter(|n| free(n)).cloned().collect();
        pick_weighted(&free_names, need, pr.number)
    } else {
        names.iter().filter(|n| free(n)).map(|n| weighted(n).0).collect()
    };
    users.truncate(15);
    let teams: Vec<String> = a.teams.iter().map(|t| t.rsplit('/').next().unwrap_or(t).to_string()).collect();
    let teams: Vec<String> = teams.into_iter().take(15usize.saturating_sub(users.len())).collect();
    if users.is_empty() && teams.is_empty() {
        return skip("everyone named is the author, a reviewer already, or already asked");
    }
    Plan::Do(vec![call("POST", Route::Requested(pr.number), Some(json!({"reviewers": users, "team_reviewers": teams})))])
}

pub fn comment(a: &ActionSpec, _ctx: &Ctx, pr: &PrFacts) -> Plan {
    if a.message.trim().is_empty() {
        return skip("`message` is required and empty");
    }
    Plan::Do(vec![call("POST", Route::Comments(pr.number), Some(json!({"body": template(&a.message, pr)})))])
}

pub fn edit(a: &ActionSpec, _ctx: &Ctx, pr: &PrFacts) -> Plan {
    let Some(draft) = a.draft else { return skip("`draft` is not set") };
    if draft == pr.draft {
        return skip("the pull request is already in that state");
    }
    let (op, name) = if draft { ("convertPullRequestToDraft", "ConvertToDraft") } else { ("markPullRequestReadyForReview", "MarkReady") };
    let q = format!("mutation {name}($id: ID!) {{ {op}(input: {{pullRequestId: $id}}) {{ pullRequest {{ id }} }} }}");
    Plan::Do(vec![call("POST", Route::Graphql, Some(json!({"query": q, "variables": {"id": pr.node_id}})))])
}

/// Delete the head branch of a pull request that landed, only when nothing speaks against it:
/// every list was read, no other open pull request is based on or comes from the branch, the
/// branch is still at the commit that landed, it is not the default or a protected branch, and
/// it is not in a fork. In doubt it deletes nothing.
pub fn delete_head_branch(_a: &ActionSpec, ctx: &Ctx, pr: &PrFacts) -> Plan {
    if pr.open || !pr.merged {
        return skip("the pull request has not landed");
    }
    if pr.fork {
        return skip("the head branch is in a fork");
    }
    if !pr.dependents_known {
        return skip("the open pull requests that use the branch could not be listed: the branch stays");
    }
    if !pr.dependents.is_empty() || !pr.same_head.is_empty() {
        return Plan::Skip(format!("open pull requests {:?} use this branch: it stays", [pr.dependents.clone(), pr.same_head.clone()].concat()));
    }
    if pr.protected_head {
        return skip("the branch is the default or a protected branch: it stays");
    }
    if pr.branch_sha.is_empty() {
        return skip("the branch is already gone");
    }
    if pr.branch_sha != pr.head_sha {
        return skip("the branch has commits that did not land: it stays");
    }
    if ctx.head_ref.is_empty() {
        return skip("the branch name cannot be put in a path: the branch stays");
    }
    Plan::Do(vec![Call { tolerate: &[404], ..call("DELETE", Route::HeadRef(ctx.head_ref.clone()), None) }])
}

pub fn selected_review(a: &ActionSpec, r: &Review) -> bool {
    match r.state.as_str() {
        "APPROVED" => a.approved.includes(&r.user),
        "CHANGES_REQUESTED" => a.changes_requested.includes(&r.user),
        _ => false,
    }
}

pub fn dismiss_reviews(a: &ActionSpec, _ctx: &Ctx, pr: &PrFacts) -> Plan {
    let always = a.dismiss_when == queue_settings::DismissWhen::Always;
    let msg = if a.message.is_empty() { "Pull request has been modified.".to_string() } else { template(&a.message, pr) };
    let calls: Vec<Call> = pr
        .reviews
        .iter()
        .filter(|r| selected_review(a, r) && (always || (r.commit != pr.head_sha && !pr.kept.contains(&r.id))))
        .map(|r| call("PUT", Route::Dismissal(pr.number, r.id), Some(json!({"message": msg}))))
        .collect();
    if calls.is_empty() { skip("no review to dismiss") } else { Plan::Do(calls) }
}

pub fn github_actions(a: &ActionSpec, _ctx: &Ctx, pr: &PrFacts) -> Plan {
    if a.workflow.is_empty() {
        return skip("`workflow` is required and empty");
    }
    let r = if a.git_ref.is_empty() { pr.base_ref.clone() } else { template(&a.git_ref, pr) };
    let inputs: serde_json::Map<_, _> = a.inputs.iter().map(|(k, v)| (k.clone(), Value::String(template(v, pr)))).collect();
    Plan::Do(vec![call("POST", Route::Dispatch(a.workflow.clone()), Some(json!({"ref": r, "inputs": inputs})))])
}

pub fn queue(ctx: &Ctx, pr: &PrFacts) -> Plan {
    if !pr.open || pr.draft {
        return skip("a draft or closed pull request is not queued");
    }
    label(&ActionSpec { add: vec![ctx.queue_label.clone()], ..Default::default() }, ctx, pr)
}

pub fn dequeue(ctx: &Ctx, pr: &PrFacts) -> Plan {
    label(&ActionSpec { remove: vec![ctx.queue_label.clone()], ..Default::default() }, ctx, pr)
}

fn in_queue(ctx: &Ctx, pr: &PrFacts) -> bool {
    lower(&pr.labels).contains(&ctx.queue_label.to_lowercase())
}

/// The preconditions `update`, `rebase` and `squash` share: open, no conflict, not in the queue.
fn editable(ctx: &Ctx, pr: &PrFacts) -> Option<&'static str> {
    if !pr.open {
        Some("the pull request is not open")
    } else if pr.conflicting {
        Some("the pull request has conflicts")
    } else if pr.mergeable_unknown {
        Some("GitHub has not yet worked out whether the pull request conflicts: try again in a moment")
    } else if in_queue(ctx, pr) {
        Some("the pull request is in the merge queue")
    } else if pr.fork && !pr.maintainer_can_modify {
        Some("it is from a fork that does not let maintainers edit it")
    } else {
        None
    }
}

pub fn update(ctx: &Ctx, pr: &PrFacts) -> Plan {
    if let Some(w) = editable(ctx, pr) {
        return skip(w);
    }
    if !pr.behind {
        return skip("the pull request is not behind its base");
    }
    Plan::Do(vec![call("PUT", Route::UpdateBranch(pr.number), Some(json!({"expected_head_sha": pr.head_sha, "update_method": "merge"})))])
}

/// The mutation that rebases a pull request's branch onto its base, only if its head is still the one given.
pub const REBASE_QUERY: &str = "mutation($pr: ID!, $head: GitObjectID!) { updatePullRequestBranch(input: {pullRequestId: $pr, expectedHeadOid: $head, updateMethod: REBASE}) { pullRequest { headRefOid } } }";

pub fn rebase(ctx: &Ctx, pr: &PrFacts) -> Plan {
    if pr.fork {
        return skip("a pull request from a fork is not rebased");
    }
    if let Some(w) = editable(ctx, pr) {
        return skip(w);
    }
    if !pr.behind && pr.linear {
        return skip("the pull request is up to date and its history is linear");
    }
    // The REST route only merges; a rebase is GitHub's GraphQL `updatePullRequestBranch` with `REBASE`, which
    // refuses (an error in the answer) when the head is no longer the one given.
    Plan::Do(vec![call("POST", Route::Graphql, Some(json!({"query": REBASE_QUERY, "variables": {"pr": pr.node_id, "head": pr.head_sha}})))])
}

/// The message of the one commit a squash leaves: `all-commits` (default), `first-commit` or
/// `title+body`.
pub fn squash_message(format: &str, commits: &[String], pr: &PrFacts) -> Result<String, String> {
    match format {
        "" | "all-commits" => Ok(commits.join("\n\n")),
        "first-commit" => commits.first().cloned().ok_or_else(|| "the pull request has no commit".to_string()),
        "title+body" => Ok(format!("{}\n\n{}", pr.title, pr.body).trim_end().to_string()),
        other => Err(format!("squash format `{other}` is not all-commits, first-commit or title+body")),
    }
}

/// What a squash needs to know first: the commits' messages and the merge base. Not a `Call`:
/// the new commit's sha is only known after the first request.
#[derive(Debug, Clone, PartialEq)]
pub struct SquashPlan {
    pub message: String,
    pub parent: String,
}

pub fn squash(a: &ActionSpec, ctx: &Ctx, pr: &PrFacts, commits: &[String], merge_base: &str) -> Result<SquashPlan, String> {
    if let Some(w) = editable(ctx, pr) {
        return Err(w.to_string());
    }
    if commits.len() < 2 {
        return Err("the pull request has a single commit".into());
    }
    Ok(SquashPlan { message: squash_message(&a.commit_message, commits, pr)?, parent: merge_base.to_string() })
}

/// The pull request that carries a copy of a pull request to `target`.
pub fn copy_branch(kind: &str, target: &str, number: u64) -> String {
    format!("ci-pool/{kind}/{target}/pr-{number}")
}

pub fn copy_title(a: &ActionSpec, kind: &str, pr: &PrFacts, target: &str) -> String {
    if a.title.is_empty() { format!("{} ({kind} #{})", pr.title, pr.number) } else { render(&a.title, pr, target) }
}

pub fn copy_body(a: &ActionSpec, kind: &str, pr: &PrFacts, target: &str) -> String {
    if !a.body.is_empty() { return render(&a.body, pr, target); }
    format!("{}\n\n---\nThis is an automatic {kind} of pull request #{} to `{target}` done by ci-pool.", pr.body, pr.number)
}

/// One file of the pull request and what it did.
#[derive(Debug, Clone, PartialEq)]
pub struct Changed {
    pub path: String,
    pub previous: Option<String>,
    /// The blob at the head; None: the file was removed.
    pub blob: Option<String>,
}

pub type Tree = BTreeMap<String, (String, String)>;

/// The files of a pull request applied to a target branch, file by file: a file the pull request
/// changed and the target did not is taken from the head; one both changed differently is a
/// conflict and nothing is applied. `base` and `target` map a path to (mode, blob).
pub fn cherry_pick(changes: &[Changed], base: &Tree, target: &Tree, head_modes: &BTreeMap<String, String>) -> Result<Vec<Value>, Vec<String>> {
    let (entries, conflicts) = cherry_pick_split(changes, base, target, head_modes);
    if conflicts.is_empty() { Ok(entries) } else { Err(conflicts) }
}

/// The same file by file application with what conflicted apart: what applied and the paths that
/// did not, so a caller with a setting for conflicts can go on with the rest.
pub fn cherry_pick_split(changes: &[Changed], base: &Tree, target: &Tree, head_modes: &BTreeMap<String, String>) -> (Vec<Value>, Vec<String>) {
    let mut entries = Vec::new();
    let mut conflicts = Vec::new();
    for c in changes {
        let was = c.previous.as_ref().unwrap_or(&c.path);
        let (b, t) = (base.get(was).map(|x| &x.1), target.get(was).map(|x| &x.1));
        let target_has_new = c.previous.is_some() && target.contains_key(&c.path);
        if t != b && c.blob.as_ref() != t || target_has_new {
            conflicts.push(c.path.clone());
            continue;
        }
        if let Some(p) = &c.previous {
            entries.push(json!({"path": p, "mode": "100644", "type": "blob", "sha": Value::Null}));
        }
        match &c.blob {
            Some(sha) => {
                let mode = head_modes.get(&c.path).cloned().or_else(|| target.get(&c.path).map(|x| x.0.clone())).unwrap_or_else(|| "100644".into());
                entries.push(json!({"path": c.path, "mode": mode, "type": "blob", "sha": sha}));
            }
            None => entries.push(json!({"path": c.path, "mode": "100644", "type": "blob", "sha": Value::Null})),
        }
    }
    (entries, conflicts)
}

/// Most target branches one command or label may name.
pub const MAX_TARGETS: usize = 10;
/// The most branch names and patterns one `backport` or `copy` names: more is refused when the comment is read, so
/// that what a command costs (the pattern against the branches, the text kept) does not follow what was typed.
pub const MAX_TARGET_ARGS: usize = 20;

/// Whether a name may be a target branch: git's rules for a ref name (no `..`, no leading `-` or
/// `/`, no control characters or space, none of `~^:?*[\`, no `@{`, no `//`, no part that starts
/// with `.` or ends with `.lock`, not ending in `/` or `.`), and none of the characters that
/// would be markup or shell in a reply or a log (backtick, quote, `<>&|;$!(){}`).
pub fn valid_branch(name: &str) -> Result<(), String> {
    let bad = |why: &str| Err(format!("`{}` is not a branch name that is accepted: {why}", name.chars().filter(|c| c.is_alphanumeric() || "._/-+@".contains(*c)).take(60).collect::<String>()));
    if name.is_empty() || name.len() > 200 {
        return bad("empty or too long");
    }
    if name.starts_with('-') || name.starts_with('/') || name.ends_with('/') || name.ends_with('.') || name.contains("..") || name.contains("//") || name.contains("@{") || name == "@" {
        return bad("it breaks a rule for ref names");
    }
    if name.chars().any(|c| c.is_control() || c.is_whitespace() || "~^:?*[\\`\"'<>&|;$!(){}".contains(c)) {
        return bad("it holds a character that is not allowed");
    }
    if name.split('/').any(|s| s.starts_with('.') || s.ends_with(".lock")) {
        return bad("a part starts with `.` or ends with `.lock`");
    }
    Ok(())
}

/// The target branches of a `backport` or `copy` and what was left out and why. A name must be a
/// valid branch name; a pattern with `*` is expanded only against the branches that exist (the
/// listed ones); at most `MAX_TARGETS` are kept.
pub fn targets(spec: &[String], existing: &[String]) -> (Vec<String>, Vec<String>) {
    let mut out: Vec<String> = Vec::new();
    let mut said: Vec<String> = Vec::new();
    for s in spec {
        if s.contains('*') {
            if s.matches('*').count() > 2 {
                said.push("a pattern may hold at most two `*`".to_string());
                continue;
            }
            if let Err(e) = valid_branch(&s.replace('*', "x")) {
                said.push(e);
                continue;
            }
            out.extend(existing.iter().filter(|b| glob(s, b)).cloned());
        } else {
            match valid_branch(s) {
                Ok(()) => out.push(s.clone()),
                Err(e) => said.push(e),
            }
        }
    }
    out.sort();
    out.dedup();
    if out.len() > MAX_TARGETS {
        said.push(format!("at most {MAX_TARGETS} target branches are done at once: {} were left out", out.len() - MAX_TARGETS));
        out.truncate(MAX_TARGETS);
    }
    (out, said)
}

/// `*` matches any run of characters (also none), everything else itself; by characters, so a
/// name with non-ASCII letters is safe.
pub fn glob(pat: &str, s: &str) -> bool {
    fn go(p: &[char], s: &[char]) -> bool {
        match p.split_first() {
            None => s.is_empty(),
            Some(('*', rest)) => (0..=s.len()).any(|i| go(rest, &s[i..])),
            Some((c, rest)) => s.first() == Some(c) && go(rest, &s[1..]),
        }
    }
    go(&pat.chars().collect::<Vec<_>>(), &s.chars().collect::<Vec<_>>())
}

/// The calls of a simple action; the ones that need an answer in between (`squash`, `backport`,
/// `copy`) are run by `gh/actions_io.rs` with the helpers above.
pub fn plan(a: &ActionSpec, ctx: &Ctx, pr: &PrFacts) -> Plan {
    match a.action.as_str() {
        "label" => label(a, ctx, pr),
        "assign" => assign(a, ctx, pr),
        "request_reviews" => request_reviews(a, ctx, pr),
        "comment" => comment(a, ctx, pr),
        "edit" => edit(a, ctx, pr),
        "delete_head_branch" => delete_head_branch(a, ctx, pr),
        "dismiss_reviews" => dismiss_reviews(a, ctx, pr),
        "github_actions" => github_actions(a, ctx, pr),
        "queue" => queue(ctx, pr),
        "dequeue" => dequeue(ctx, pr),
        "update" => update(ctx, pr),
        "rebase" => rebase(ctx, pr),
        "refresh" => skip("the refresh command schedules the applicable actions"),
        "squash" | "backport" | "copy" => skip("this action needs answers from GitHub between its steps; it is run by the sender"),
        other => Plan::Skip(format!("unknown action `{other}`")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pr() -> PrFacts {
        PrFacts { number: 7, author: "ann".into(), open: true, head_sha: "h".into(), head_ref: "feat".into(), base_ref: "main".into(), title: "T".into(), body: "B".into(), linear: true, ..Default::default() }
    }
    fn ctx() -> Ctx {
        Ctx { repo: "o/r".into(), queue_label: "ready-to-merge".into(), bot: "bot".into(), head_ref: "feat".into() }
    }
    fn spec(a: &str) -> ActionSpec {
        ActionSpec { action: a.into(), ..Default::default() }
    }
    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| x.to_string()).collect()
    }
    fn calls(p: Plan) -> Vec<Call> {
        match p {
            Plan::Do(c) => c,
            Plan::Skip(w) => panic!("skipped: {w}"),
        }
    }

    #[test]
    fn retrying_a_toggle_uses_the_original_labels() {
        let mut p = pr();
        p.labels = s(&["old", "stay"]);
        let set = queue_settings::Settings { enter_toggle: s(&["old", "new"]), enter_remove_all: true, enter_add: s(&["stay"]), ..Default::default() };
        assert!(crate::switches::active(&set));
        let mut a = crate::switches::actions_for(&set, &[crate::switches::Event::Entered], &p).remove(0);
        resolve_labels(&mut a, &p.labels);
        assert_eq!(calls(label(&a, &ctx(), &p))[0].body, Some(json!({"labels":["new"]})));
        p.labels.extend(s(&["new", "later"]));
        let rest = calls(label(&a, &ctx(), &p));
        assert_eq!(rest.len(), 1);
        assert_eq!(rest[0].route, Route::Label(7, "old".into()));
    }

    #[test]
    fn label_touches_only_the_difference_and_refuses_past_a_hundred() {
        let mut p = pr();
        p.labels = s(&["a", "b"]);
        let c = calls(label(&ActionSpec { add: s(&["a", "c"]), remove: s(&["b", "zz"]), ..spec("label") }, &ctx(), &p));
        assert_eq!((c[0].method, c[0].route.clone(), c[0].body.clone()), ("POST", Route::Labels(7), Some(json!({"labels": ["c"]}))));
        assert_eq!((c[1].method, c[1].route.clone(), c.len(), c[1].tolerate), ("DELETE", Route::Label(7, "b".into()), 2, &[404u16][..]));
        assert!(matches!(label(&ActionSpec { add: s(&["a"]), ..spec("label") }, &ctx(), &p), Plan::Skip(_)));
        let t = calls(label(&ActionSpec { toggle: s(&["a", "n"]), ..spec("label") }, &ctx(), &p));
        assert_eq!((t[0].method, t[1].method), ("POST", "DELETE"));
        assert_eq!(calls(label(&ActionSpec { remove_all: true, ..spec("label") }, &ctx(), &p)).len(), 2);
        p.labels = (0..100).map(|i| format!("l{i}")).collect();
        assert!(matches!(label(&ActionSpec { add: s(&["new"]), ..spec("label") }, &ctx(), &p), Plan::Skip(w) if w.contains("100")));
    }

    #[test]
    fn assign_skips_bots_cancels_a_name_on_both_sides_and_caps() {
        let mut p = pr();
        p.assignees = s(&["old", "cat"]);
        let a = ActionSpec { add_users: s(&["{{ author }}", "dependabot[bot]", "cat", "x", "y"]), remove_users: s(&["old", "x", "nobody"]), ..spec("assign") };
        let c = calls(assign(&a, &ctx(), &p));
        assert_eq!(c[0].body, Some(json!({"assignees": ["ann", "y"]})));
        assert_eq!((c[1].method, c[1].body.clone()), ("DELETE", Some(json!({"assignees": ["old"]}))));
        let many = ActionSpec { add_users: (0..30).map(|i| format!("u{i}")).collect(), ..spec("assign") };
        assert_eq!(calls(assign(&many, &ctx(), &pr()))[0].body.as_ref().unwrap()["assignees"].as_array().unwrap().len(), 10);
    }

    #[test]
    fn request_reviews_skips_the_author_and_those_already_in_and_picks_by_weight() {
        let mut p = pr();
        p.requested_users = s(&["bob"]);
        p.reviews = vec![Review { user: "cy".into(), ..Default::default() }];
        let a = ActionSpec { users: s(&["ann", "bob", "cy", "dee"]), teams: s(&["o/core"]), ..spec("request_reviews") };
        assert_eq!(calls(request_reviews(&a, &ctx(), &p))[0].body, Some(json!({"reviewers": ["dee"], "team_reviewers": ["core"]})));
        assert!(matches!(request_reviews(&ActionSpec { users: s(&["ann"]), ..spec("request_reviews") }, &ctx(), &p), Plan::Skip(_)));
        let r = ActionSpec { users: s(&["a@1", "b@1", "c@5"]), random_count: 2, ..spec("request_reviews") };
        let first = calls(request_reviews(&r, &ctx(), &pr()))[0].body.clone();
        assert_eq!(first.as_ref().unwrap()["reviewers"].as_array().unwrap().len(), 2);
        assert_eq!(calls(request_reviews(&r, &ctx(), &pr()))[0].body, first, "same pull request, same people");
        // A second try after the first one went through (its answer lost) asks for nobody else.
        let asked: Vec<String> = first.as_ref().unwrap()["reviewers"].as_array().unwrap().iter().map(|u| u.as_str().unwrap().to_string()).collect();
        let again = PrFacts { requested_users: asked, ..pr() };
        assert!(matches!(request_reviews(&r, &ctx(), &again), Plan::Skip(_)), "two were asked, two are wanted");
        let one = PrFacts { requested_users: vec!["a".into()], ..pr() };
        let rest = calls(request_reviews(&r, &ctx(), &one))[0].body.clone().unwrap();
        assert_eq!(rest["reviewers"].as_array().unwrap().len(), 1, "one was asked already, one more is wanted");
        let big = ActionSpec { users: (0..20).map(|i| format!("u{i}")).collect(), ..spec("request_reviews") };
        assert_eq!(calls(request_reviews(&big, &ctx(), &pr()))[0].body.as_ref().unwrap()["reviewers"].as_array().unwrap().len(), 15);
    }

    #[test]
    fn action_text_uses_current_people_and_never_expands_inserted_text() {
        let mut p = pr();
        p.title = "{{ body }}".into();
        p.labels = s(&["one", "two"]);
        p.assignees = s(&["user", "other"]);
        p.reviews = [("first", "APPROVED"), ("First", "CHANGES_REQUESTED"), ("last", "APPROVED"), ("last", "COMMENTED")]
            .into_iter().map(|(user, state)| Review { id: 1, user: user.into(), state: state.into(), body: String::new(), commit: "h".into() }).collect();
        let text = "{{assignees}} / {{ approvers }} / {{labels}} / {{  title }} {{body}}";
        let a = ActionSpec { message: text.into(), workflow: "ci.yml".into(), inputs: [("who".into(), text.into())].into(), ..Default::default() };
        let expected = "@user, @other / @last / one, two / {{ body }} B";
        assert_eq!(calls(comment(&a, &ctx(), &p))[0].body.as_ref().unwrap()["body"], expected);
        assert_eq!(calls(github_actions(&a, &ctx(), &p))[0].body.as_ref().unwrap()["inputs"]["who"], expected);
    }

    #[test]
    fn each_copy_uses_its_own_destination_and_configured_text() {
        let set: queue_settings::Settings = toml::from_str("copy_title = '{{destination_branch}} #{{number}}'\ncopy_body = '{{base}} {{head}}'\nbackport_title = '{{author}}'\nbackport_body = '{{body}} to {{destination_branch}}'").unwrap();
        let p = pr();
        for (kind, title, body) in [("copy", "rel #7", "main feat"), ("backport", "ann", "B to rel")] {
            let a = set.pick_action(kind, s(&["rel"]));
            assert_eq!(copy_title(&a, kind, &p, "rel"), title);
            assert_eq!(copy_body(&a, kind, &p, "rel"), body);
        }
    }

    #[test]
    fn comment_edit_and_dispatch_are_the_calls_the_docs_name() {
        assert!(matches!(comment(&spec("comment"), &ctx(), &pr()), Plan::Skip(_)));
        assert_eq!(calls(comment(&ActionSpec { message: "hi #{{ number }}".into(), ..spec("comment") }, &ctx(), &pr()))[0].body, Some(json!({"body": "hi #7"})));
        let mut p = pr();
        p.node_id = "N".into();
        let e = calls(edit(&ActionSpec { draft: Some(true), ..spec("edit") }, &ctx(), &p));
        assert!(e[0].body.as_ref().unwrap()["query"].as_str().unwrap().contains("convertPullRequestToDraft"));
        assert!(matches!(edit(&ActionSpec { draft: Some(false), ..spec("edit") }, &ctx(), &p), Plan::Skip(_)));
        let g = ActionSpec { workflow: "ci.yml".into(), inputs: [("k".to_string(), "v".to_string())].into(), ..spec("github_actions") };
        assert_eq!(calls(github_actions(&g, &ctx(), &pr()))[0].body, Some(json!({"ref": "main", "inputs": {"k": "v"}})));
    }

    fn landed() -> PrFacts {
        PrFacts { open: false, merged: true, head_sha: "h".into(), branch_sha: "h".into(), head_ref: "feat/x#1".into(), dependents_known: true, ..pr() }
    }

    #[test]
    fn a_head_branch_is_deleted_only_when_every_check_passed() {
        let a = spec("delete_head_branch");
        let c = calls(delete_head_branch(&a, &ctx(), &landed()));
        assert_eq!((c[0].method, c[0].route.clone(), c[0].tolerate), ("DELETE", Route::HeadRef("feat".into()), &[404u16][..]), "the branch is named, the caller writes its path");
        let nameless = Ctx { head_ref: String::new(), ..ctx() };
        assert!(matches!(delete_head_branch(&a, &nameless, &landed()), Plan::Skip(w) if w.contains("cannot be put in a path")), "a name that is no path: the branch stays");
        let no = |f: &dyn Fn(&mut PrFacts), why: &str| {
            let mut p = landed();
            f(&mut p);
            assert!(matches!(delete_head_branch(&a, &ctx(), &p), Plan::Skip(w) if w.contains(why)), "{why}");
        };
        no(&|p| p.dependents_known = false, "could not be listed");
        no(&|p| p.dependents = vec![9], "[9]");
        no(&|p| p.same_head = vec![8], "[8]");
        no(&|p| p.fork = true, "fork");
        no(&|p| p.protected_head = true, "protected");
        no(&|p| p.branch_sha = "newer".into(), "did not land");
        no(&|p| p.branch_sha = String::new(), "already gone");
        no(&|p| p.open = true, "not landed");
        no(&|p| p.merged = false, "not landed");
    }

    #[test]
    fn dismiss_reviews_leaves_the_reviews_the_facts_say_are_kept() {
        let mut p = pr();
        p.reviews = vec![
            Review { id: 1, user: "a".into(), state: "APPROVED".into(), commit: "old".into(), ..Default::default() },
            Review { id: 2, user: "b".into(), state: "CHANGES_REQUESTED".into(), commit: "old".into(), ..Default::default() },
            Review { id: 3, user: "c".into(), state: "APPROVED".into(), commit: "h".into(), ..Default::default() },
        ];
        assert_eq!(calls(dismiss_reviews(&spec("dismiss_reviews"), &ctx(), &p)).len(), 2);
        assert_eq!(calls(dismiss_reviews(&ActionSpec { changes_requested: queue_settings::Reviewers::All(false), ..spec("dismiss_reviews") }, &ctx(), &p)).len(), 1);
        assert_eq!(calls(dismiss_reviews(&ActionSpec { dismiss_when: queue_settings::DismissWhen::Always, ..spec("dismiss_reviews") }, &ctx(), &p)).len(), 3);
        p.kept = vec![1];
        let c = calls(dismiss_reviews(&spec("dismiss_reviews"), &ctx(), &p));
        assert_eq!(c.len(), 1);
        assert_eq!(c[0].route, Route::Dismissal(7, 2));
    }

    #[test]
    fn dismissal_settings_select_each_state_and_render_the_push_message() {
        use crate::switches::{actions_for, Event};
        let mut p = pr();
        for (id, user, state) in [(1, "a", "APPROVED"), (2, "b", "CHANGES_REQUESTED"), (3, "c", "APPROVED"), (4, "b", "COMMENTED")] {
            p.reviews.push(Review { id, user: user.into(), state: state.into(), commit: "old".into(), ..Default::default() });
        }
        p.kept.push(1);
        let run = |settings: &str| {
            let s: queue_settings::Settings = toml::from_str(&format!("dismiss_stale_reviews=true\ndismiss_message='Pushed by {{{{author}}}}'\n{settings}")).unwrap();
            s.check_actions().unwrap();
            let action = actions_for(&s, &[Event::NewCommits], &p).remove(0);
            plan(&action, &ctx(), &p)
        };
        let c = calls(run("dismiss_approvals=['A']\ndismiss_change_requests=['B']"));
        assert_eq!(c.len(), 1);
        assert!(matches!(c[0].route, Route::Dismissal(_, 2)));
        assert_eq!(c[0].body, Some(json!({"message":"Pushed by ann"})));
        let c = calls(run("dismiss_approvals=['A']\ndismiss_change_requests=false\ndismiss_when='always'"));
        assert_eq!(c.len(), 1);
        assert!(matches!(c[0].route, Route::Dismissal(_, 1)));
        assert!(matches!(run("dismiss_approvals=false\ndismiss_change_requests=false"), Plan::Skip(_)));
    }

    #[test]
    fn user_selectors_resolve_the_author_and_assignments_also_resolve_the_merger() {
        use crate::switches::{actions_for, Event};
        let s: queue_settings::Settings = toml::from_str("assign_users={landed=['{{ author }}','{{ merged_by }}','named']}\ndismiss_stale_reviews=true\ndismiss_approvals=['{{ author }}']").unwrap();
        s.check_actions().unwrap();
        let mut p = pr();
        p.merged_by = "merger".into();
        p.reviews = ["ann", "other"].into_iter().enumerate().map(|(i, user)| Review {
            id: i as u64 + 1, user: user.into(), state: "APPROVED".into(), commit: "old".into(), ..Default::default()
        }).collect();
        let run = |event| calls(plan(&actions_for(&s, &[event], &p)[0], &ctx(), &p));
        let dismissals = run(Event::NewCommits);
        assert_eq!(dismissals.len(), 1);
        assert!(matches!(dismissals[0].route, Route::Dismissal(_, 1)));
        assert_eq!(run(Event::Landed)[0].body, Some(json!({"assignees":["ann", "merger", "named"]})));
    }

    #[test]
    fn queue_update_rebase_follow_their_preconditions() {
        let mut p = pr();
        assert_eq!(calls(queue(&ctx(), &p))[0].body, Some(json!({"labels": ["ready-to-merge"]})));
        p.labels = s(&["ready-to-merge"]);
        assert!(matches!(queue(&ctx(), &p), Plan::Skip(_)));
        assert_eq!(calls(dequeue(&ctx(), &p))[0].method, "DELETE");
        assert!(matches!(update(&ctx(), &p), Plan::Skip(w) if w.contains("queue")));
        let mut p = pr();
        assert!(matches!(update(&ctx(), &p), Plan::Skip(w) if w.contains("behind")));
        p.behind = true;
        assert_eq!(calls(update(&ctx(), &p))[0].body.as_ref().unwrap()["update_method"], "merge");
        p.node_id = "N".into();
        let c = &calls(rebase(&ctx(), &p))[0];
        assert!(matches!(c.route, Route::Graphql), "the REST route only merges: a rebase goes through updateMethod REBASE");
        let b = c.body.as_ref().unwrap();
        assert!(b["query"].as_str().unwrap().contains("updateMethod: REBASE"), "{b}");
        assert_eq!((b["variables"]["pr"].as_str(), b["variables"]["head"].as_str()), (Some("N"), Some(p.head_sha.as_str())));
        p.fork = true;
        assert!(matches!(rebase(&ctx(), &p), Plan::Skip(w) if w.contains("fork")));
        assert!(matches!(update(&ctx(), &p), Plan::Skip(w) if w.contains("maintainers")));
        p.maintainer_can_modify = true;
        assert!(matches!(update(&ctx(), &p), Plan::Do(_)));
        p.conflicting = true;
        assert!(matches!(update(&ctx(), &p), Plan::Skip(_)));
        p.conflicting = false;
        p.mergeable_unknown = true;
        assert!(matches!(update(&ctx(), &p), Plan::Skip(w) if w.contains("not yet worked out")), "unknown is not 'no conflict'");
    }

    #[test]
    fn squash_messages_and_copy_names() {
        let c = s(&["one", "two"]);
        let p = pr();
        assert_eq!(squash_message("", &c, &p).unwrap(), "one\n\ntwo");
        assert_eq!(squash_message("first-commit", &c, &p).unwrap(), "one");
        assert_eq!(squash_message("title+body", &c, &p).unwrap(), "T\n\nB");
        assert!(squash_message("x", &c, &p).is_err());
        assert!(squash(&spec("squash"), &ctx(), &p, &s(&["one"]), "m").unwrap_err().contains("single"));
        assert_eq!(squash(&spec("squash"), &ctx(), &p, &c, "m").unwrap().parent, "m");
        assert_eq!(copy_branch("bp", "release/1", 7), "ci-pool/bp/release/1/pr-7");
        assert_eq!(copy_title(&spec("backport"), "backport", &p, "rel"), "T (backport #7)");
        assert!(copy_body(&spec("copy"), "copy", &p, "rel").contains("automatic copy of pull request #7"));
    }

    #[test]
    fn a_pattern_matches_by_characters_so_a_non_ascii_branch_name_cannot_panic() {
        assert!(glob("*", "release/\u{e9}1"));
        assert!(glob("release/*", "release/\u{e9}\u{4e2d}1"));
        assert!(glob("r*/\u{e9}*", "release/\u{e9}1") && !glob("rel*", "\u{e9}release"));
        assert!(glob("a*b*c", "a--b--c") && !glob("a*b", "a--c"));
        let existing = s(&["release/\u{e9}1", "release/2", "dev"]);
        assert_eq!(targets(&s(&["release/*"]), &existing).0, s(&["release/2", "release/\u{e9}1"]));
    }

    #[test]
    fn branch_names_follow_gits_rules_and_the_targets_are_capped() {
        for ok in ["main", "release/1.2", "feature/\u{e9}", "a-b_c+d@e"] {
            assert!(valid_branch(ok).is_ok(), "{ok}");
        }
        for bad in ["", "-x", "/x", "x/", "a..b", "a b", "a~b", "a^b", "a:b", "a?b", "a*b", "a[b", "a\\b", "x.lock", "a/.b", "a/b.lock/c", "a@{b", "a//b", "x.", "a\u{1}b", "a`b", "a\"b", "a<b", "a;b", "a$b", "@"] {
            assert!(valid_branch(bad).is_err(), "{bad:?}");
        }
        let (got, said) = targets(&s(&["ok", "-bad", "also ok", "x*"]), &s(&["xa"]));
        assert_eq!(got, s(&["ok", "xa"]));
        assert_eq!(said.len(), 2);
        let many: Vec<String> = (0..15).map(|i| format!("b{i}")).collect();
        let (got, said) = targets(&many, &[]);
        assert_eq!(got.len(), MAX_TARGETS);
        assert!(said[0].contains("at most 10"));
        let all = s(&["a1", "a2"]);
        assert_eq!(targets(&s(&["*"]), &all).0, all, "a pattern is expanded against branches that exist only");
        assert!(targets(&s(&["nope"]), &all).0 == s(&["nope"]), "a plain name is checked for existence by the sender");
    }

    fn tree(v: &[(&str, &str)]) -> Tree {
        v.iter().map(|(p, b)| (p.to_string(), ("100644".to_string(), b.to_string()))).collect()
    }

    #[test]
    fn a_cherry_pick_applies_files_the_target_left_alone_and_reports_the_rest() {
        let base = tree(&[("a", "1"), ("b", "1"), ("c", "1")]);
        let target = tree(&[("a", "1"), ("b", "9"), ("c", "1")]);
        let ch = |p: &str, b: Option<&str>| Changed { path: p.into(), previous: None, blob: b.map(String::from) };
        let ok = cherry_pick(&[ch("a", Some("2")), ch("new", Some("3")), ch("c", None)], &base, &target, &BTreeMap::new()).unwrap();
        assert_eq!(ok.len(), 3);
        assert_eq!(ok[0]["sha"], "2");
        assert_eq!(ok[2]["sha"], Value::Null);
        assert_eq!(cherry_pick(&[ch("a", Some("2")), ch("b", Some("2"))], &base, &target, &BTreeMap::new()).unwrap_err(), s(&["b"]));
        assert!(cherry_pick(&[ch("b", Some("9"))], &base, &target, &BTreeMap::new()).is_ok());
        let moved = Changed { path: "d".into(), previous: Some("a".into()), blob: Some("1".into()) };
        let e = cherry_pick(&[moved], &base, &target, &BTreeMap::new()).unwrap();
        assert_eq!((e[0]["path"].as_str(), e[0]["sha"].is_null(), e[1]["path"].as_str()), (Some("a"), true, Some("d")));
    }

    #[test]
    fn every_known_action_has_a_planner_and_the_removed_ones_are_unknown() {
        for k in KNOWN {
            let p = plan(&spec(k), &ctx(), &pr());
            assert!(!matches!(&p, Plan::Skip(w) if w.starts_with("unknown action")), "{k}");
        }
        for gone in ["close", "merge", "review", "nope"] {
            assert!(matches!(plan(&spec(gone), &ctx(), &pr()), Plan::Skip(w) if w.starts_with("unknown action")), "{gone}");
        }
    }
}
