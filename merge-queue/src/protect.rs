//! What a base branch demands of whoever lands on it, from both shapes GitHub has for it:
//! classic branch protection (`/branches/{b}/protection`) and repository rulesets
//! (`/rules/branches/{b}`, with each ruleset's bypass list). Everything here is a pure function over
//! JSON answers, so it is tested on recorded answers; `gh.rs` makes the calls.
//!
//! Two questions are answered from one `Protection`:
//! - `entry_holds`: may this pull request be taken into a batch (approvals, requested changes,
//!   open conversations, required checks)?
//! - `landing`: can the queue's own account push its test branches and move the base branch under
//!   these rules (pull requests required, merge queue, linear history, who may bypass)?
//!
//! What could not be read (a 403 for a token without admin rights, a 404) is kept in `unread` and
//! said; it is never taken for "no rule".
use queue_settings::MergeMethod;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

/// Which merge methods these rules let the queue use (`fit::method_fits`).
pub mod fit;

/// One answer of the GitHub API: its status and body. Status 0 = no answer at all.
#[derive(Clone, Debug)]
pub struct Answer {
    pub status: u16,
    pub body: Value,
}

impl Answer {
    pub fn new(status: u16, body: Value) -> Answer {
        Answer { status, body }
    }

    /// The answer of a branch nothing protects: what GitHub says for classic protection.
    pub fn unprotected() -> Answer {
        Answer::new(404, serde_json::json!({"message": "Branch not protected"}))
    }

    fn message(&self) -> String {
        self.body["message"].as_str().unwrap_or("").chars().take(80).collect()
    }
}

/// Where a rule comes from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Source {
    Classic,
    Ruleset { id: u64, name: String },
}

impl Source {
    pub fn label(&self) -> String {
        match self {
            Source::Classic => "branch protection".into(),
            Source::Ruleset { name, .. } => format!("ruleset `{name}`"),
        }
    }
}

/// One rule that can stop a push: its kind is GitHub's own name for it (`pull_request`,
/// `required_linear_history`, `creation`, ...; classic protection is mapped onto the same names).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Rule {
    pub kind: String,
    pub source: Source,
    pub params: Value,
}

/// Who classic protection lets push: `users` by login; `others` = teams or apps are listed too,
/// which cannot be told from the token alone.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Restrict {
    pub users: Vec<String>,
    pub others: bool,
}

/// What a branch demands.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Protection {
    /// The highest number of approving reviews any rule asks for.
    pub approvals: u32,
    pub code_owners: bool,
    pub last_push_approval: bool,
    pub dismiss_stale: bool,
    /// Review conversations must be resolved.
    pub threads: bool,
    /// Branches must be up to date before merging.
    pub strict: bool,
    /// Required status checks, by name.
    pub checks: Vec<String>,
    /// Merge methods a pull request may use, where a rule limits them (the intersection).
    pub methods: Option<Vec<String>>,
    /// A ruleset names reviewers (teams, files) that must approve.
    pub reviewers_rule: bool,
    pub rules: Vec<Rule>,
    pub enforce_admins: bool,
    pub restrict: Option<Restrict>,
    /// Logins that classic protection lets bypass the pull request requirement.
    pub pr_bypass: Vec<String>,
    /// Teams or apps are on that list too: whether the account belongs to one is not read.
    pub pr_bypass_others: bool,
    /// Per ruleset id: whether the token's user may bypass it (`always`, `pull_requests_only`,
    /// `exempt`, `never`); None = the bypass list could not be read.
    pub bypass: BTreeMap<u64, Option<String>>,
    /// Per ruleset id: its name and everyone its bypass list names, as `Team 42 (always)`; None =
    /// the list is not in the answer (GitHub shows it only to a token that administers the ruleset).
    pub bypassers: BTreeMap<u64, (String, Option<Vec<String>>)>,
    /// The repository's plan has neither branch protection nor rulesets (a private repository on
    /// GitHub Free): GitHub says so with a 403, and nothing can be demanded there.
    pub no_feature: bool,
    /// What could not be read, as (what, how to fix).
    pub unread: Vec<(String, String)>,
    /// Classic branch protection exists for the branch.
    pub classic: bool,
    /// Whether the newest commit of the queue's own account on the branch carries a signature GitHub
    /// verifies (`gh::Reader::landed_verified`); None: not read, or the queue has landed none there.
    pub landed_verified: Option<bool>,
}

/// The account the queue runs as.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Actor {
    pub login: String,
    pub admin: bool,
}

/// From `GET /user` and `GET /repos/{repo}`.
pub fn actor_from(user: &Answer, repo: &Answer) -> Actor {
    Actor { login: user.body["login"].as_str().unwrap_or("").to_string(), admin: repo.body["permissions"]["admin"].as_bool().unwrap_or(false) }
}

fn flag(v: &Value, k: &str) -> bool {
    v[k]["enabled"].as_bool().unwrap_or(false)
}

fn logins(v: &Value) -> Vec<String> {
    v.as_array().map(|a| a.iter().filter_map(|x| x["login"].as_str().map(str::to_lowercase)).collect()).unwrap_or_default()
}

fn nonempty(v: &Value) -> bool {
    v.as_array().is_some_and(|a| !a.is_empty())
}

fn strs(v: &Value) -> Vec<String> {
    v.as_array().map(|a| a.iter().filter_map(|x| x.as_str().map(str::to_string)).collect()).unwrap_or_default()
}

/// GitHub's 403 for a repository whose plan has no such feature: an answer, not a refusal.
fn plan_lacks(a: &Answer) -> bool {
    a.status == 403 && a.message().contains("Upgrade to GitHub")
}

/// Why an answer is no answer, and what to do about it.
fn unread(what: &str, a: &Answer) -> (String, String) {
    match a.status {
        401 | 403 => (format!("{what} cannot be read: GitHub answered {} ({})", a.status, a.message()), "the token needs admin rights on the repository to read it (rulesets are readable without)".into()),
        404 => (format!("{what} cannot be read: GitHub answered 404 ({})", a.message()), "check that the repository and the branch exist and the token can see them".into()),
        0 => (format!("{what} cannot be read: no answer ({})", a.message()), "try again; if it stays, check the network and `gh auth status`".into()),
        s => (format!("{what} cannot be read: GitHub answered {s} ({})", a.message()), "try again; if it stays, look at https://www.githubstatus.com".into()),
    }
}

/// The rulesets named by an answer of `/rules/branches/{b}`: (id, source type, source).
pub fn ruleset_ids(rules: &Answer) -> Vec<(u64, String, String)> {
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    for r in rules.body.as_array().filter(|_| rules.status == 200).into_iter().flatten() {
        if let Some(id) = r["ruleset_id"].as_u64() {
            if seen.insert(id) {
                out.push((id, r["ruleset_source_type"].as_str().unwrap_or("Repository").to_string(), r["ruleset_source"].as_str().unwrap_or("").to_string()));
            }
        }
    }
    out
}

impl Protection {
    /// From the three kinds of answer: classic protection of the branch, the rules that apply to
    /// it, and each ruleset's own record (for its name, whether it is enforced and who may bypass).
    pub fn build(classic: &Answer, rules: &Answer, details: &BTreeMap<u64, Answer>) -> Protection {
        let mut p = Protection::default();
        p.read_classic(classic);
        p.read_rules(rules, details);
        p.checks.sort();
        p.checks.dedup();
        p
    }

    fn read_classic(&mut self, a: &Answer) {
        let classic = |kind: &str| Rule { kind: kind.into(), source: Source::Classic, params: Value::Null };
        match a.status {
            200 => {
                self.classic = true;
                let v = &a.body;
                let c = &v["required_status_checks"];
                if c.is_object() {
                    self.strict |= c["strict"].as_bool().unwrap_or(false);
                    self.checks.extend(strs(&c["contexts"]));
                    self.checks.extend(c["checks"].as_array().into_iter().flatten().filter_map(|x| x["context"].as_str().map(str::to_string)));
                }
                let r = &v["required_pull_request_reviews"];
                if r.is_object() {
                    self.approvals = self.approvals.max(r["required_approving_review_count"].as_u64().unwrap_or(0) as u32);
                    self.code_owners |= r["require_code_owner_reviews"].as_bool().unwrap_or(false);
                    self.last_push_approval |= r["require_last_push_approval"].as_bool().unwrap_or(false);
                    self.dismiss_stale |= r["dismiss_stale_reviews"].as_bool().unwrap_or(false);
                    let allow = &r["bypass_pull_request_allowances"];
                    self.pr_bypass = logins(&allow["users"]);
                    self.pr_bypass_others = nonempty(&allow["teams"]) || nonempty(&allow["apps"]);
                    self.rules.push(classic("pull_request"));
                }
                self.threads |= flag(v, "required_conversation_resolution");
                for (key, kind) in [("required_linear_history", "required_linear_history"), ("required_signatures", "required_signatures"), ("lock_branch", "update"), ("block_creations", "creation")] {
                    if flag(v, key) {
                        self.rules.push(classic(kind));
                    }
                }
                self.enforce_admins = flag(v, "enforce_admins");
                let rs = &v["restrictions"];
                if rs.is_object() {
                    self.restrict = Some(Restrict { users: logins(&rs["users"]), others: nonempty(&rs["teams"]) || nonempty(&rs["apps"]) });
                }
            }
            404 if a.message().to_lowercase().contains("not protected") => {}
            _ if plan_lacks(a) => self.no_feature = true,
            _ => self.unread.push(unread("classic branch protection", a)),
        }
    }

    fn read_rules(&mut self, a: &Answer, details: &BTreeMap<u64, Answer>) {
        let Some(list) = a.body.as_array().filter(|_| a.status == 200) else {
            if plan_lacks(a) {
                self.no_feature = true;
            } else if a.status == 200 {
                self.unread.push(("rulesets cannot be read: GitHub's answer is not a list of rules".into(), "try again; if it stays, report it".into()));
            } else {
                self.unread.push(unread("rulesets", a));
            }
            return;
        };
        let mut warned = BTreeSet::new();
        for r in list {
            let id = r["ruleset_id"].as_u64().unwrap_or(0);
            let detail = details.get(&id).filter(|d| d.status == 200);
            // A ruleset in evaluate mode or switched off stops nothing.
            if detail.is_some_and(|d| d.body["enforcement"].as_str().is_some_and(|e| e != "active")) {
                continue;
            }
            let name = detail.and_then(|d| d.body["name"].as_str()).map(str::to_string).unwrap_or_else(|| format!("#{id}"));
            if id != 0 && warned.insert(id) {
                let mode = detail.and_then(|d| d.body["current_user_can_bypass"].as_str()).map(str::to_string);
                if mode.is_none() {
                    self.unread.push((format!("who may bypass ruleset `{name}` cannot be read"), "the token needs read access to the ruleset (admin on the repository, or the organization's rulesets permission)".into()));
                }
                self.bypass.insert(id, mode);
                self.bypassers.insert(id, (name.clone(), detail.and_then(|d| fit::bypass_actors(&d.body))));
            }
            let kind = r["type"].as_str().unwrap_or("").to_string();
            let params = r["parameters"].clone();
            match kind.as_str() {
                "pull_request" => {
                    self.approvals = self.approvals.max(params["required_approving_review_count"].as_u64().unwrap_or(0) as u32);
                    self.code_owners |= params["require_code_owner_review"].as_bool().unwrap_or(false);
                    self.last_push_approval |= params["require_last_push_approval"].as_bool().unwrap_or(false);
                    self.dismiss_stale |= params["dismiss_stale_reviews_on_push"].as_bool().unwrap_or(false);
                    self.threads |= params["required_review_thread_resolution"].as_bool().unwrap_or(false);
                    if params["allowed_merge_methods"].is_array() {
                        let m = strs(&params["allowed_merge_methods"]);
                        self.methods = Some(match self.methods.take() {
                            None => m,
                            Some(old) => old.into_iter().filter(|x| m.contains(x)).collect(),
                        });
                    }
                }
                "required_status_checks" => {
                    self.strict |= params["strict_required_status_checks_policy"].as_bool().unwrap_or(false);
                    self.checks.extend(params["required_status_checks"].as_array().into_iter().flatten().filter_map(|x| x["context"].as_str().map(str::to_string)));
                }
                "required_reviewers" => self.reviewers_rule = true,
                _ => {}
            }
            self.rules.push(Rule { kind, source: Source::Ruleset { id, name }, params });
        }
    }

    /// Why the queue may not push to this branch: classic protection or a ruleset applies to it, or
    /// what applies could not be read (it is then taken to be guarded). None: nothing guards it.
    pub fn guarded(&self) -> Option<String> {
        if let Some((what, _)) = self.unread.first() {
            return Some(what.clone());
        }
        if self.classic {
            return Some(format!("{} applies to it", Source::Classic.label()));
        }
        self.rules.first().map(|r| format!("{} applies to it", r.source.label()))
    }

    /// The required status checks; None when what is demanded could not be read in full.
    pub fn required(&self) -> Option<Vec<String>> {
        self.unread.is_empty().then(|| self.checks.clone())
    }

    /// Whether pull requests must be reviewed at all.
    fn wants_reviews(&self) -> bool {
        self.approvals > 0 || self.reviewers_rule || self.rules.iter().any(|r| r.kind == "pull_request")
    }

    /// Whether pushes of this account get past one rule.
    fn passes(&self, r: &Rule, who: &Actor) -> Pass {
        match &r.source {
            // Without the account's name nothing can be said of the classic rules.
            Source::Classic if who.login.is_empty() => Pass::Unknown,
            Source::Classic if who.admin && !self.enforce_admins => Pass::Yes,
            Source::Classic if r.kind == "pull_request" && self.pr_bypass.contains(&who.login.to_lowercase()) => Pass::Yes,
            Source::Classic if r.kind == "pull_request" && self.pr_bypass_others => Pass::Unknown,
            Source::Classic => Pass::No,
            // `pull_requests_only` lets an actor past only through a pull request: the queue pushes.
            Source::Ruleset { id, .. } => match self.bypass.get(id) {
                Some(Some(m)) if m == "always" || m == "exempt" => Pass::Yes,
                Some(Some(_)) => Pass::No,
                _ => Pass::Unknown,
            },
        }
    }

    /// Whether the commits of a pull request must be signed for this account's push to be let in.
    pub fn needs_signed(&self, who: &Actor) -> bool {
        self.rules.iter().any(|r| r.kind == "required_signatures" && self.passes(r, who) != Pass::Yes)
    }

    /// One line on what is demanded, for a PASS line of `doctor`.
    pub fn summary(&self) -> String {
        let mut parts = Vec::new();
        if self.approvals > 0 {
            parts.push(format!("{} approving review(s)", self.approvals));
        }
        if self.code_owners {
            parts.push("code owner review".into());
        }
        if self.threads {
            parts.push("resolved conversations".into());
        }
        if !self.checks.is_empty() {
            parts.push(format!("{} required check(s)", self.checks.len()));
        }
        for k in ["required_linear_history", "merge_queue", "required_signatures"] {
            if self.rules.iter().any(|r| r.kind == k) {
                parts.push(k.replace('_', " "));
            }
        }
        let mut from: Vec<String> = self.rules.iter().map(|r| r.source.label()).collect();
        from.sort();
        from.dedup();
        if self.no_feature && parts.is_empty() {
            return "nothing: this repository's plan has no branch protection or rulesets".into();
        }
        format!("{} (from {})", if parts.is_empty() { "nothing that stops a push".to_string() } else { parts.join(", ") }, if from.is_empty() { "no rule".to_string() } else { from.join(", ") })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Pass {
    Yes,
    No,
    Unknown,
}

/// A required check that no push reports: on the queue's test branch (which runs the workflows'
/// `push` trigger) it would never appear, so a merge waiting for it would wait forever.
pub fn never_reported(required: &[String], reported: &[String]) -> Vec<String> {
    required.iter().filter(|r| !reported.iter().any(|x| x == *r)).cloned().collect()
}

/// One finding about whether the queue can land: PASS, WARN or FAIL as `doctor` says them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Finding {
    pub level: &'static str,
    pub what: String,
    pub fix: String,
}

fn finding(level: &'static str, what: impl Into<String>, fix: impl Into<String>) -> Finding {
    Finding { level, what: what.into(), fix: fix.into() }
}

fn effect(kind: &str) -> Option<&'static str> {
    Some(match kind {
        "pull_request" => "requires pull requests, so GitHub refuses a push of a commit that no pull request made",
        "merge_queue" => "has GitHub's own merge queue on, which takes every merge itself and refuses the queue's push",
        "required_linear_history" => "requires linear history, but the queue lands merge commits",
        "update" => "forbids updating the branch",
        "creation" => "forbids creating the branch, so the queue cannot start a batch",
        "deletion" => "forbids deleting the branch, so the queue cannot clean up after a batch",
        "required_status_checks" => "requires status checks before a push",
        _ => return None,
    })
}

/// Whether a branch name satisfies a `branch_name_pattern` rule; None = cannot be told (regex).
fn name_ok(branch: &str, params: &Value) -> Option<bool> {
    let (op, pat) = (params["operator"].as_str()?, params["pattern"].as_str()?);
    let hit = match op {
        "starts_with" => branch.starts_with(pat),
        "ends_with" => branch.ends_with(pat),
        "contains" => branch.contains(pat),
        _ => return None,
    };
    Some(hit != params["negate"].as_bool().unwrap_or(false))
}

fn exempt_how(r: &Rule, who: &str) -> String {
    match &r.source {
        Source::Classic => format!("make {who} an administrator while \"Do not allow bypassing the above settings\" is off, or list it under \"Allow specified actors to bypass required pull requests\" in the branch protection; or turn the rule off"),
        Source::Ruleset { name, .. } => format!("add {who} to the bypass list of ruleset `{name}` with mode Exempt (Settings > Rules > Rulesets > {name} > Bypass list); modes Always and Pull requests only still stop a direct push"),
    }
}

/// `landing_as` for the default merge method, `merge`.
pub fn landing(base: &str, p: &Protection, queue_branches: &[(String, Protection)], who: &Actor, reported: Option<&[String]>) -> Vec<Finding> {
    landing_as(MergeMethod::Merge, base, p, queue_branches, who, reported)
}

/// Whether the queue can work under these rules, landing with `method`. `p` is the base branch;
/// `queue_branches` the rules that apply to the queue's own build and test branches (by branch
/// name); `reported` the names a push to the default branch reported (None: not read).
pub fn landing_as(method: MergeMethod, base: &str, p: &Protection, queue_branches: &[(String, Protection)], who: &Actor, reported: Option<&[String]>) -> Vec<Finding> {
    let mut out: Vec<Finding> = Vec::new();
    let me = if who.login.is_empty() { "the account the queue runs as".to_string() } else { format!("`{}`", who.login) };
    let judge = |branch: &str, prot: &Protection, kinds: &[&str], own: bool, out: &mut Vec<Finding>| {
        for r in &prot.rules {
            let signed = r.kind == "required_signatures";
            let bad_name = own && r.kind == "branch_name_pattern" && name_ok(branch, &r.params) != Some(true);
            let text = if bad_name {
                match name_ok(branch, &r.params) {
                    Some(_) => format!("a branch name rule ({}) refuses the name of `{branch}`", r.source.label()),
                    None => format!("a branch name rule ({}) is a regular expression: whether `{branch}` fits it cannot be told here", r.source.label()),
                }
            } else if signed && prot.landed_verified.is_some() {
                let ok = prot.landed_verified == Some(true);
                let text = format!("{branch} requires signed commits ({}): the newest commit the queue landed there {}", r.source.label(), if ok { "is verified" } else { "is not verified" });
                out.push(if ok { finding("PASS", text, "") } else { finding("FAIL", text, "let GitHub sign what the queue lands (a token that signs, or a merge method whose commits GitHub signs), or let the queue's account bypass the rule") });
                continue;
            } else if signed {
                format!("{branch} requires signed commits ({}): {}, and whether they carry its signature is not read here", r.source.label(), fit::made_by(method))
            } else if kinds.contains(&r.kind.as_str()) {
                format!("{branch} {} ({})", effect(&r.kind).unwrap_or("has a rule that stops pushes"), r.source.label())
            } else {
                continue;
            };
            match prot.passes(r, who) {
                Pass::Yes => {}
                Pass::No if !signed && !(r.kind == "branch_name_pattern" && name_ok(branch, &r.params).is_none()) => out.push(finding("FAIL", text, exempt_how(r, &me))),
                _ => out.push(finding("WARN", format!("{text}; whether {me} may bypass it is not known"), exempt_how(r, &me))),
            }
        }
    };
    // Linear history stops only a method that pushes merge commits there: to the base the merge
    // methods, to the build branch every method that merges with GitHub's merge API.
    let lin = |yes: bool| if yes { "required_linear_history" } else { "" };
    judge(base, p, &["pull_request", "merge_queue", lin(method.merge_commits()), "update"], false, &mut out);
    for (name, q) in queue_branches {
        judge(name, q, &["pull_request", "merge_queue", lin(!method.rebases(false)), "update", "creation", "deletion", "required_status_checks"], true, &mut out);
    }
    if let Some(rs) = &p.restrict {
        let listed = rs.users.contains(&who.login.to_lowercase());
        if !listed && !(who.admin && !p.enforce_admins) {
            let text = format!("{base} limits who may push to it, and {me} is not among the people listed");
            let fix = format!("add {me} to \"Restrict who can push to matching branches\", or make it an administrator while administrators are not included");
            out.push(if rs.others || who.login.is_empty() { finding("WARN", format!("{text} (teams or apps are listed too: whether it belongs to one is not read)"), fix) } else { finding("FAIL", text, fix) });
        }
    }
    if let Some(m) = &p.methods {
        out.extend(fit::allowed(method, base, m));
    }
    if p.strict {
        out.push(finding("PASS", format!("{base} asks branches to be up to date: the queue tests a commit that already holds the current base, so it is met"), ""));
    }
    if !p.checks.is_empty() {
        match reported {
            None => out.push(finding("WARN", format!("which of the {} required checks of {base} a push reports was not read", p.checks.len()), "run `ci-pool config simulate owner/name#N` for one pull request")),
            Some(rep) => {
                let missing = never_reported(&p.checks, rep);
                if !missing.is_empty() {
                    out.push(finding("FAIL", format!("required on {base} but not reported by the last push there: {}", missing.join(", ")), "the queue tests a branch of its own, so a check only a `pull_request` trigger runs never turns green there: add a `push` trigger for `merge-queue/test/**` to its workflow, or drop it from the required checks"));
                }
            }
        }
    }
    for (what, fix) in &p.unread {
        out.push(finding("WARN", what.clone(), fix.clone()));
    }
    for (_, q) in queue_branches {
        for (what, fix) in q.unread.iter().filter(|u| !p.unread.contains(u)) {
            out.push(finding("WARN", what.clone(), fix.clone()));
        }
    }
    if !out.iter().any(|f| f.level != "PASS") {
        out.push(finding("PASS", format!("{base} demands {}; the queue can push its branches and land", p.summary()), ""));
    }
    out
}

/// What stops the queue outright: the FAIL findings, with how to fix each. A pull request would be
/// refused at the push whatever its content, so none is taken in while any stands. A check that no
/// push reports is left out (it needs a commit to compare with; `doctor` says it).
pub fn blockers(findings: &[Finding]) -> Vec<String> {
    findings.iter().filter(|f| f.level == "FAIL" && !f.what.starts_with("required on")).map(|f| format!("{} | {}", f.what, f.fix)).collect()
}

/// The commits (as `GET /pulls/{n}/commits` lists them) that GitHub does not call verified, by short sha.
pub fn unsigned(commits: &[Value]) -> Vec<String> {
    commits.iter().filter(|c| c["commit"]["verification"]["verified"].as_bool() != Some(true)).map(|c| c["sha"].as_str().unwrap_or("?").chars().take(7).collect()).collect()
}

/// What a check says about a commit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CheckState {
    Passed,
    Pending,
    Failed,
}

/// The checks reported on a commit, by name, from its check runs and its commit statuses. GitHub
/// counts a skipped or neutral run as passed for a required check. Where a name has two
/// reports the worse one counts.
pub fn check_states(runs: &[Value], statuses: &[Value]) -> BTreeMap<String, CheckState> {
    let mut out: BTreeMap<String, CheckState> = BTreeMap::new();
    let mut put = |name: &str, s: CheckState| {
        let rank = |s: CheckState| match s {
            CheckState::Passed => 0,
            CheckState::Pending => 1,
            CheckState::Failed => 2,
        };
        let e = out.entry(name.to_string()).or_insert(s);
        if rank(s) > rank(*e) {
            *e = s;
        }
    };
    for r in runs {
        let Some(name) = r["name"].as_str() else { continue };
        put(
            name,
            match (r["status"].as_str() == Some("completed"), r["conclusion"].as_str().unwrap_or("")) {
                (false, _) => CheckState::Pending,
                (true, "success" | "skipped" | "neutral") => CheckState::Passed,
                (true, _) => CheckState::Failed,
            },
        );
    }
    for s in statuses {
        let Some(name) = s["context"].as_str() else { continue };
        put(
            name,
            match s["state"].as_str().unwrap_or("") {
                "success" => CheckState::Passed,
                "pending" => CheckState::Pending,
                _ => CheckState::Failed,
            },
        );
    }
    out
}

/// What is known about one pull request, from GraphQL (`review_query`) and its checks.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PrFacts {
    /// GitHub's `reviewDecision`; empty when it reports none.
    pub decision: String,
    /// Distinct reviewers whose latest review approves; None = not read.
    pub approvals: Option<u32>,
    pub changes_requested: bool,
    /// Review conversations still open; None = not read or more than were listed.
    pub unresolved: Option<u32>,
    pub checks: BTreeMap<String, CheckState>,
}

/// The review facts of one pull request from its node in the GraphQL answer.
pub fn pr_facts(node: &Value, checks: BTreeMap<String, CheckState>) -> PrFacts {
    let author = node["author"]["login"].as_str().unwrap_or("");
    let reviews = node["latestOpinionatedReviews"]["nodes"].as_array();
    let by = |state: &str| reviews.map(|l| l.iter().filter(|r| r["state"].as_str() == Some(state) && r["author"]["login"].as_str() != Some(author)).count() as u32);
    let threads = &node["reviewThreads"];
    let listed = threads["nodes"].as_array();
    let unresolved = listed.filter(|l| threads["totalCount"].as_u64().is_some_and(|t| t as usize <= l.len())).map(|l| l.iter().filter(|t| t["isResolved"].as_bool() != Some(true)).count() as u32);
    PrFacts { decision: node["reviewDecision"].as_str().unwrap_or("").to_string(), approvals: by("APPROVED"), changes_requested: by("CHANGES_REQUESTED").unwrap_or(0) > 0, unresolved, checks }
}

/// Why a pull request is not taken into a batch under these rules; None = nothing in the rules
/// stops it. What cannot be read counts against it: a pull request is not let through on a guess.
pub fn entry_holds(p: &Protection, f: &PrFacts) -> Option<String> {
    let mut why: Vec<String> = Vec::new();
    if p.wants_reviews() {
        match f.approvals {
            Some(n) if n < p.approvals => why.push(format!("needs {} approving review(s), has {n}: get another approval", p.approvals)),
            None if p.approvals > 0 => why.push("its reviews could not be read: try again".to_string()),
            _ => {}
        }
        if f.changes_requested {
            why.push("a reviewer requested changes: fix them, then ask the reviewer to approve again".into());
        }
    }
    if p.reviewers_rule && f.decision != "APPROVED" {
        why.push("the rules name reviewers that must approve, and GitHub does not call it approved yet: ask them".into());
    }
    if p.threads {
        match f.unresolved {
            Some(0) => {}
            Some(n) => why.push(format!("{n} review conversation(s) are not resolved: resolve them")),
            None => why.push("its review conversations could not be counted: resolve them all or try again".into()),
        }
    }
    for c in &p.checks {
        match f.checks.get(c) {
            None => why.push(format!("required check `{c}` has not reported on this commit (a check only a `push` trigger runs never shows on a pull request: add `pull_request` to it)")),
            Some(CheckState::Failed) => why.push(format!("required check `{c}` failed on this commit")),
            Some(_) => {}
        }
    }
    (!why.is_empty()).then(|| why.join("; "))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn ok(v: Value) -> Answer {
        Answer::new(200, v)
    }

    /// Recorded shape of `GET /repos/{r}/branches/{b}/protection` (classic).
    fn classic() -> Answer {
        ok(json!({
            "url": "https://api.github.com/repos/o/r/branches/main/protection",
            "required_status_checks": {"strict": true, "contexts": ["build"], "checks": [{"context": "build", "app_id": 15368}, {"context": "lint", "app_id": -1}]},
            "enforce_admins": {"enabled": false},
            "required_pull_request_reviews": {"dismiss_stale_reviews": true, "require_code_owner_reviews": true, "require_last_push_approval": false, "required_approving_review_count": 2, "bypass_pull_request_allowances": {"users": [{"login": "Queue-Bot"}], "teams": [], "apps": []}},
            "restrictions": {"users": [{"login": "Queue-Bot"}], "teams": [], "apps": []},
            "required_linear_history": {"enabled": true},
            "allow_force_pushes": {"enabled": false},
            "required_conversation_resolution": {"enabled": true},
            "required_signatures": {"enabled": false},
            "lock_branch": {"enabled": false},
            "block_creations": {"enabled": false}
        }))
    }

    /// Recorded shape of `GET /repos/{r}/rules/branches/{b}`.
    fn rules() -> Answer {
        ok(json!([
            {"type": "pull_request", "ruleset_source_type": "Repository", "ruleset_source": "o/r", "ruleset_id": 11, "parameters": {"required_approving_review_count": 3, "dismiss_stale_reviews_on_push": false, "require_code_owner_review": false, "require_last_push_approval": true, "required_review_thread_resolution": true, "allowed_merge_methods": ["squash", "rebase"]}},
            {"type": "required_status_checks", "ruleset_source_type": "Organization", "ruleset_source": "o", "ruleset_id": 12, "parameters": {"strict_required_status_checks_policy": false, "required_status_checks": [{"context": "test", "integration_id": 1}]}},
            {"type": "required_linear_history", "ruleset_source_type": "Repository", "ruleset_source": "o/r", "ruleset_id": 11},
            {"type": "merge_queue", "ruleset_source_type": "Repository", "ruleset_source": "o/r", "ruleset_id": 11, "parameters": {}},
            {"type": "branch_name_pattern", "ruleset_source_type": "Repository", "ruleset_source": "o/r", "ruleset_id": 11, "parameters": {"name": "p", "negate": false, "operator": "starts_with", "pattern": "feature/"}}
        ]))
    }

    fn details(mode11: Option<&str>) -> BTreeMap<u64, Answer> {
        let mut d = BTreeMap::new();
        d.insert(11, match mode11 {
            Some(m) => ok(json!({"id": 11, "name": "main rules", "enforcement": "active", "current_user_can_bypass": m, "bypass_actors": [{"actor_id": 5, "actor_type": "RepositoryRole", "bypass_mode": "always"}]})),
            None => Answer::new(404, json!({"message": "Not Found"})),
        });
        d.insert(12, ok(json!({"id": 12, "name": "org checks", "enforcement": "active", "current_user_can_bypass": "never"})));
        d
    }

    fn bot() -> Actor {
        Actor { login: "queue-bot".into(), admin: false }
    }

    #[test]
    fn classic_protection_is_read_into_what_it_demands() {
        let p = Protection::build(&classic(), &ok(json!([])), &BTreeMap::new());
        assert_eq!((p.approvals, p.code_owners, p.dismiss_stale, p.threads, p.strict), (2, true, true, true, true));
        assert_eq!(p.checks, vec!["build", "lint"]);
        assert!(p.rules.iter().any(|r| r.kind == "required_linear_history" && r.source == Source::Classic));
        assert!(p.rules.iter().all(|r| r.kind != "required_signatures"));
        assert_eq!(p.pr_bypass, vec!["queue-bot"]);
        assert_eq!(p.restrict, Some(Restrict { users: vec!["queue-bot".into()], others: false }));
        assert!(p.unread.is_empty());
    }

    #[test]
    fn rulesets_are_read_with_the_highest_approval_count_and_the_methods_they_agree_on() {
        let p = Protection::build(&Answer::unprotected(), &rules(), &details(Some("exempt")));
        assert_eq!(p.approvals, 3);
        assert!(p.last_push_approval && p.threads);
        assert_eq!(p.checks, vec!["test"]);
        assert_eq!(p.methods, Some(vec!["squash".to_string(), "rebase".to_string()]));
        assert_eq!(p.bypass.get(&11), Some(&Some("exempt".to_string())));
        assert_eq!(ruleset_ids(&rules()), vec![(11, "Repository".into(), "o/r".into()), (12, "Organization".into(), "o".into())]);
        // classic and rulesets together: the higher count and both sets of checks.
        let both = Protection::build(&classic(), &rules(), &details(Some("exempt")));
        assert_eq!((both.approvals, both.checks.len()), (3, 3));
    }

    #[test]
    fn no_protection_at_all_is_an_answer_and_nothing_is_demanded() {
        let p = Protection::build(&Answer::unprotected(), &ok(json!([])), &BTreeMap::new());
        assert_eq!(p, Protection::default());
        assert_eq!(p.required(), Some(vec![]));
        assert_eq!(entry_holds(&p, &PrFacts::default()), None);
        let l = landing("main", &p, &[], &bot(), Some(&[]));
        assert_eq!(l.len(), 1);
        assert!(l[0].level == "PASS" && l[0].what.contains("nothing that stops a push"), "{l:?}");
    }

    #[test]
    fn a_private_repository_on_the_free_plan_has_nothing_to_read_and_says_so() {
        let free = Answer::new(403, json!({"message": "Upgrade to GitHub Pro or make this repository public to enable this feature."}));
        let p = Protection::build(&free, &free, &BTreeMap::new());
        assert!(p.no_feature && p.unread.is_empty());
        assert_eq!(p.required(), Some(vec![]));
        let l = landing("main", &p, &[], &bot(), Some(&[]));
        assert!(l.len() == 1 && l[0].level == "PASS" && l[0].what.contains("plan has no branch protection"), "{l:?}");
    }

    #[test]
    fn a_branch_that_is_not_found_and_a_token_without_admin_say_what_could_not_be_read() {
        let denied = Answer::new(403, json!({"message": "Resource not accessible by personal access token"}));
        let p = Protection::build(&denied, &rules(), &details(Some("always")));
        assert_eq!(p.required(), None, "an unread demand is not an empty one");
        assert!(p.unread[0].0.starts_with("classic branch protection cannot be read: GitHub answered 403"), "{:?}", p.unread);
        assert!(p.unread[0].1.contains("admin rights"));
        let gone = Answer::new(404, json!({"message": "Branch not found"}));
        let p = Protection::build(&gone, &Answer::new(404, json!({"message": "Not Found"})), &BTreeMap::new());
        assert_eq!(p.unread.len(), 2);
        assert!(p.unread[0].0.contains("404"));
        let none = Answer::new(0, json!({"message": "timed out"}));
        assert!(Protection::build(&Answer::unprotected(), &none, &BTreeMap::new()).unread[0].0.contains("no answer"));
        let l = landing("main", &Protection::build(&denied, &ok(json!([])), &BTreeMap::new()), &[], &bot(), Some(&[]));
        assert!(l.iter().any(|f| f.level == "WARN" && f.what.contains("cannot be read") && !f.fix.is_empty()), "{l:?}");
        assert!(l.iter().all(|f| f.level != "PASS"));
    }

    #[test]
    fn a_ruleset_whose_bypass_list_is_unreadable_is_said_and_not_assumed_exempt() {
        let p = Protection::build(&Answer::unprotected(), &rules(), &details(None));
        assert!(p.unread.iter().any(|u| u.0.contains("who may bypass ruleset `#11`")), "{:?}", p.unread);
        let l = landing("main", &p, &[], &bot(), Some(&["test".into()]));
        assert!(l.iter().any(|f| f.level == "WARN" && f.what.contains("requires pull requests") && f.what.contains("is not known")), "{l:?}");
        assert!(l.iter().all(|f| f.level != "FAIL" || f.what.contains("org checks") || f.what.contains("test")), "{l:?}");
    }

    #[test]
    fn a_ruleset_in_evaluate_mode_stops_nothing() {
        let mut d = details(Some("never"));
        d.insert(11, ok(json!({"id": 11, "name": "dry", "enforcement": "evaluate", "current_user_can_bypass": "never"})));
        d.insert(12, ok(json!({"id": 12, "name": "off", "enforcement": "disabled"})));
        let p = Protection::build(&Answer::unprotected(), &rules(), &d);
        assert!(p.rules.is_empty() && p.approvals == 0, "{p:?}");
    }

    #[test]
    fn exempt_and_always_let_the_queue_land_the_other_modes_do_not() {
        for (mode, fails) in [("exempt", false), ("always", false), ("pull_requests_only", true), ("never", true)] {
            let p = Protection::build(&Answer::unprotected(), &rules(), &details(Some(mode)));
            let l = landing("main", &p, &[], &bot(), Some(&["test".into()]));
            let pr = l.iter().any(|f| f.level == "FAIL" && f.what.contains("requires pull requests"));
            assert_eq!(pr, fails, "{mode}: {l:?}");
            if fails {
                assert!(l.iter().any(|f| f.fix.contains("Exempt") && f.fix.contains("main rules")), "{l:?}");
            }
        }
    }

    #[test]
    fn classic_rules_are_passed_by_an_administrator_who_is_not_included_or_by_a_listed_bypass() {
        let strong = Actor { login: "someone".into(), admin: true };
        let p = Protection::build(&classic(), &ok(json!([])), &BTreeMap::new());
        let fails = |who: &Actor| landing("main", &p, &[], who, Some(&["build".into(), "lint".into()])).iter().filter(|f| f.level == "FAIL").map(|f| f.what.clone()).collect::<Vec<_>>();
        assert!(fails(&strong).is_empty(), "{:?}", fails(&strong));
        // listed under the bypass allowances and the push restrictions: only linear history is left.
        let f = fails(&bot());
        assert_eq!(f.len(), 1, "{f:?}");
        assert!(f[0].contains("requires linear history"));
        let f = fails(&Actor { login: "other".into(), admin: false });
        assert!(f.iter().any(|x| x.contains("requires pull requests")) && f.iter().any(|x| x.contains("limits who may push")), "{f:?}");
        let strict = Protection::build(&ok(json!({"enforce_admins": {"enabled": true}, "required_pull_request_reviews": {"required_approving_review_count": 1}})), &ok(json!([])), &BTreeMap::new());
        assert!(landing("main", &strict, &[], &strong, None).iter().any(|f| f.level == "FAIL"));
    }

    #[test]
    fn the_native_merge_queue_and_linear_history_stop_the_queue() {
        let p = Protection::build(&Answer::unprotected(), &rules(), &details(Some("never")));
        let l = landing("main", &p, &[], &bot(), Some(&["test".into()]));
        assert!(l.iter().any(|f| f.level == "FAIL" && f.what.contains("own merge queue")), "{l:?}");
        assert!(l.iter().any(|f| f.level == "FAIL" && f.what.contains("linear history")), "{l:?}");
        assert!(l.iter().any(|f| f.level == "WARN" && f.what.contains("only the methods squash, rebase")), "{l:?}");
    }

    #[test]
    fn a_required_check_no_push_reports_fails() {
        let p = Protection::build(&Answer::unprotected(), &ok(json!([{"type": "required_status_checks", "ruleset_source_type": "Repository", "ruleset_source": "o/r", "ruleset_id": 12, "parameters": {"required_status_checks": [{"context": "build"}, {"context": "lint"}]}}])), &details(Some("exempt")));
        let l = landing("main", &p, &[], &bot(), Some(&["build".into()]));
        assert!(l.iter().any(|f| f.level == "FAIL" && f.what == "required on main but not reported by the last push there: lint" && f.fix.contains("push")), "{l:?}");
        assert!(landing("main", &p, &[], &bot(), Some(&["build".into(), "lint".into()])).iter().all(|f| f.level != "FAIL"));
        assert_eq!(never_reported(&["a".into(), "b".into()], &["a".into()]), vec!["b"]);
    }

    #[test]
    fn rules_on_the_queue_s_own_branches_are_named_with_the_branch() {
        let on_branch = ok(json!([
            {"type": "creation", "ruleset_source_type": "Repository", "ruleset_source": "o/r", "ruleset_id": 21},
            {"type": "deletion", "ruleset_source_type": "Repository", "ruleset_source": "o/r", "ruleset_id": 21},
            {"type": "branch_name_pattern", "ruleset_source_type": "Repository", "ruleset_source": "o/r", "ruleset_id": 21, "parameters": {"operator": "starts_with", "pattern": "feature/", "negate": false}},
            {"type": "branch_name_pattern", "ruleset_source_type": "Repository", "ruleset_source": "o/r", "ruleset_id": 21, "parameters": {"operator": "regex", "pattern": "^x", "negate": false}}
        ]));
        let mut d = BTreeMap::new();
        d.insert(21, ok(json!({"id": 21, "name": "branch hygiene", "enforcement": "active", "current_user_can_bypass": "pull_requests_only"})));
        let q = Protection::build(&Answer::unprotected(), &on_branch, &d);
        let l = landing("main", &Protection::default(), &[("merge-queue/test/main".into(), q.clone())], &bot(), Some(&[]));
        let fails: Vec<&str> = l.iter().filter(|f| f.level == "FAIL").map(|f| f.what.as_str()).collect();
        assert!(fails.iter().any(|w| w.starts_with("merge-queue/test/main forbids creating the branch")), "{l:?}");
        assert!(fails.iter().any(|w| w.contains("forbids deleting the branch")), "{l:?}");
        assert!(fails.iter().any(|w| w.contains("refuses the name of `merge-queue/test/main`")), "{l:?}");
        assert!(l.iter().any(|f| f.level == "WARN" && f.what.contains("regular expression")), "{l:?}");
        // a name that fits the pattern is fine
        assert_eq!(name_ok("feature/x", &json!({"operator": "starts_with", "pattern": "feature/"})), Some(true));
        assert_eq!(name_ok("x", &json!({"operator": "contains", "pattern": "y", "negate": true})), Some(true));
        // exempt lifts them all
        d.insert(21, ok(json!({"id": 21, "name": "branch hygiene", "enforcement": "active", "current_user_can_bypass": "exempt"})));
        let q = Protection::build(&Answer::unprotected(), &on_branch, &d);
        assert!(landing("main", &Protection::default(), &[("merge-queue/test/main".into(), q)], &bot(), Some(&[])).iter().all(|f| f.level != "FAIL"));
    }

    #[test]
    fn signing_is_said_as_a_warning_because_it_is_not_read() {
        let p = Protection::build(&ok(json!({"required_signatures": {"enabled": true}})), &ok(json!([])), &BTreeMap::new());
        let l = landing("main", &p, &[], &bot(), Some(&[]));
        assert!(l.iter().any(|f| f.level == "WARN" && f.what.contains("requires signed commits")), "{l:?}");
    }

    fn node(decision: &str, reviews: Value, threads: Value) -> Value {
        json!({"reviewDecision": decision, "author": {"login": "author"}, "latestOpinionatedReviews": {"nodes": reviews}, "reviewThreads": threads})
    }

    #[test]
    fn a_pull_request_without_the_approvals_or_with_changes_requested_is_not_taken() {
        let p = Protection::build(&Answer::unprotected(), &rules(), &details(Some("exempt")));
        let none = BTreeMap::new();
        let two = json!([{"state": "APPROVED", "author": {"login": "a"}}, {"state": "APPROVED", "author": {"login": "b"}}, {"state": "APPROVED", "author": {"login": "author"}}]);
        let f = pr_facts(&node("REVIEW_REQUIRED", two, json!({"totalCount": 0, "nodes": []})), none.clone());
        assert_eq!(f.approvals, Some(2), "the author's own approval does not count");
        assert!(entry_holds(&p, &f).unwrap().contains("needs 3 approving review(s), has 2"));
        let three = json!([{"state": "APPROVED", "author": {"login": "a"}}, {"state": "APPROVED", "author": {"login": "b"}}, {"state": "APPROVED", "author": {"login": "c"}}, {"state": "CHANGES_REQUESTED", "author": {"login": "d"}}]);
        let f = pr_facts(&node("CHANGES_REQUESTED", three, json!({"totalCount": 0, "nodes": []})), BTreeMap::from([("test".to_string(), CheckState::Passed)]));
        let why = entry_holds(&p, &f).unwrap();
        assert!(why.contains("requested changes") && !why.contains("needs"), "{why}");
        let ok3 = json!([{"state": "APPROVED", "author": {"login": "a"}}, {"state": "APPROVED", "author": {"login": "b"}}, {"state": "APPROVED", "author": {"login": "c"}}]);
        let f = pr_facts(&node("APPROVED", ok3, json!({"totalCount": 0, "nodes": []})), BTreeMap::from([("test".to_string(), CheckState::Passed)]));
        assert_eq!(entry_holds(&p, &f), None);
    }

    #[test]
    fn open_conversations_hold_only_where_the_rules_ask_for_them_resolved() {
        let open = json!({"totalCount": 2, "nodes": [{"isResolved": true}, {"isResolved": false}]});
        let rev = json!([]);
        let on = Protection { threads: true, ..Default::default() };
        let f = pr_facts(&node("", rev.clone(), open.clone()), BTreeMap::new());
        assert_eq!(f.unresolved, Some(1));
        assert!(entry_holds(&on, &f).unwrap().contains("1 review conversation(s) are not resolved"));
        assert_eq!(entry_holds(&Protection::default(), &f), None);
        let many = json!({"totalCount": 150, "nodes": [{"isResolved": true}]});
        let f = pr_facts(&node("", rev, many), BTreeMap::new());
        assert_eq!(f.unresolved, None);
        assert!(entry_holds(&on, &f).unwrap().contains("could not be counted"));
    }

    #[test]
    fn a_required_check_that_is_missing_or_failed_holds_and_one_that_runs_does_not() {
        let p = Protection { checks: vec!["build".into(), "lint".into(), "test".into()], ..Default::default() };
        let runs = vec![json!({"name": "build", "status": "completed", "conclusion": "success"}), json!({"name": "lint", "status": "completed", "conclusion": "failure"}), json!({"name": "test", "status": "in_progress"})];
        let f = PrFacts { checks: check_states(&runs, &[]), ..Default::default() };
        let why = entry_holds(&p, &f).unwrap();
        assert!(why.contains("`lint` failed") && !why.contains("`test`") && !why.contains("`build`"), "{why}");
        let f = PrFacts { checks: check_states(&runs[..1], &[json!({"context": "lint", "state": "success"})]), ..Default::default() };
        assert!(entry_holds(&p, &f).unwrap().contains("`test` has not reported"));
        // skipped counts as passed; the worse of two reports counts
        let c = check_states(&[json!({"name": "a", "status": "completed", "conclusion": "skipped"})], &[json!({"context": "a", "state": "error"})]);
        assert_eq!(c.get("a"), Some(&CheckState::Failed));
        assert_eq!(check_states(&[json!({"name": "a", "status": "completed", "conclusion": "skipped"})], &[]).get("a"), Some(&CheckState::Passed));
    }

    #[test]
    fn named_reviewers_need_githubs_own_approval_and_zero_approvals_still_block_requested_changes() {
        let p = Protection::build(&Answer::unprotected(), &ok(json!([{"type": "required_reviewers", "ruleset_source_type": "Repository", "ruleset_source": "o/r", "ruleset_id": 11, "parameters": {"required_reviewers": []}}, {"type": "pull_request", "ruleset_source_type": "Repository", "ruleset_source": "o/r", "ruleset_id": 11, "parameters": {"required_approving_review_count": 0}}])), &details(Some("exempt")));
        assert!(p.reviewers_rule && p.approvals == 0);
        let f = PrFacts { decision: "REVIEW_REQUIRED".into(), approvals: Some(0), changes_requested: true, unresolved: Some(0), ..Default::default() };
        let why = entry_holds(&p, &f).unwrap();
        assert!(why.contains("requested changes") && why.contains("name reviewers"), "{why}");
        assert_eq!(entry_holds(&p, &PrFacts { decision: "APPROVED".into(), approvals: Some(1), unresolved: Some(0), ..Default::default() }), None);
    }

    #[test]
    fn a_team_on_the_bypass_list_makes_the_answer_unknown_not_no_and_blockers_name_the_fix() {
        let c = ok(json!({"required_pull_request_reviews": {"required_approving_review_count": 1, "bypass_pull_request_allowances": {"users": [], "teams": [{"slug": "release"}], "apps": []}}}));
        let p = Protection::build(&c, &ok(json!([])), &BTreeMap::new());
        let l = landing("main", &p, &[], &bot(), None);
        assert!(l.iter().any(|f| f.level == "WARN" && f.what.contains("requires pull requests")), "{l:?}");
        assert!(blockers(&l).is_empty());
        let p = Protection::build(&Answer::unprotected(), &rules(), &details(Some("never")));
        let b = blockers(&landing("main", &p, &[], &bot(), Some(&[])));
        assert!(b.iter().any(|x| x.contains("requires pull requests") && x.contains(" | add `queue-bot`")), "{b:?}");
    }

    #[test]
    fn unsigned_commits_are_named_and_the_signature_rule_is_waived_for_a_bypass() {
        let commits = [json!({"sha": "aaaaaaaaaa", "commit": {"verification": {"verified": true}}}), json!({"sha": "bbbbbbbbbbbb", "commit": {"verification": {"verified": false}}}), json!({"sha": "cccccccc", "commit": {}})];
        assert_eq!(unsigned(&commits), vec!["bbbbbbb", "ccccccc"]);
        let sig = ok(json!([{"type": "required_signatures", "ruleset_source_type": "Repository", "ruleset_source": "o/r", "ruleset_id": 11}]));
        assert!(Protection::build(&Answer::unprotected(), &sig, &details(Some("never"))).needs_signed(&bot()));
        assert!(!Protection::build(&Answer::unprotected(), &sig, &details(Some("exempt"))).needs_signed(&bot()));
        assert!(!Protection::default().needs_signed(&bot()));
    }

    #[test]
    fn an_account_that_could_not_be_read_blocks_nothing_it_cannot_judge() {
        let p = Protection::build(&classic(), &ok(json!([])), &BTreeMap::new());
        let l = landing("main", &p, &[], &Actor::default(), Some(&["build".into(), "lint".into()]));
        assert!(blockers(&l).is_empty() && l.iter().any(|f| f.level == "WARN"), "{l:?}");
    }

    #[test]
    fn the_actor_is_the_login_and_the_admin_right_of_the_token() {
        let a = actor_from(&ok(json!({"login": "me"})), &ok(json!({"permissions": {"admin": true, "push": true}})));
        assert_eq!(a, Actor { login: "me".into(), admin: true });
        assert_eq!(actor_from(&Answer::new(401, json!({})), &Answer::new(404, json!({}))), Actor::default());
    }

    #[test]
    fn a_branch_is_guarded_by_classic_protection_by_a_ruleset_or_by_what_could_not_be_read() {
        let none = Protection::build(&Answer::unprotected(), &ok(json!([])), &BTreeMap::new());
        assert_eq!(none.guarded(), None);
        let classic_only = Protection::build(&classic(), &ok(json!([])), &BTreeMap::new());
        assert_eq!(classic_only.guarded().as_deref(), Some("branch protection applies to it"));
        // A ruleset alone, even one that asks nothing of a push, is a rule of the branch.
        let ruleset = Protection::build(&Answer::unprotected(), &rules(), &details(Some("exempt")));
        assert_eq!(ruleset.guarded().as_deref(), Some("ruleset `main rules` applies to it"));
        // A ruleset that is only evaluated, not enforced, stops nothing.
        let mut evaluate = details(Some("exempt"));
        evaluate.insert(11, ok(json!({"id": 11, "name": "main rules", "enforcement": "evaluate"})));
        evaluate.insert(12, ok(json!({"id": 12, "name": "org checks", "enforcement": "disabled"})));
        assert_eq!(Protection::build(&Answer::unprotected(), &rules(), &evaluate).guarded(), None);
        // Not being able to read is not "no rule".
        let denied = Protection::build(&Answer::new(403, json!({"message": "Resource not accessible by integration"})), &ok(json!([])), &BTreeMap::new());
        assert!(denied.guarded().unwrap().contains("classic branch protection cannot be read"), "{:?}", denied.guarded());
        let no_rulesets = Protection::build(&Answer::unprotected(), &Answer::new(500, json!({})), &BTreeMap::new());
        assert!(no_rulesets.guarded().unwrap().contains("rulesets cannot be read"));
        // A plan without the feature has nothing that could guard.
        let free = Answer::new(403, json!({"message": "Upgrade to GitHub Pro or make this repository public to enable this feature."}));
        assert_eq!(Protection::build(&free, &free, &BTreeMap::new()).guarded(), None);
    }
}
