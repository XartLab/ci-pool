//! What the base branch demands of a pull request and of the queue's own pushes (classic protection
//! and rulesets, see `protect`), read through the same conditional requests as everything else.
use super::*;

impl Reader {
    /// What `branch` demands: classic protection (only for a branch that exists, `classic`) and the
    /// rulesets that apply to its name, each with its bypass list.
    pub fn demands(&mut self, branch: &str, classic: bool) -> protect::Protection {
        let repo = self.names.repo.clone();
        let c = if classic { self.answer(&Path::repo(&repo).then("/branches").branch_or_encoded(branch).then("/protection")) } else { Answer::unprotected() };
        let rules = self.answer(&Path::repo(&repo).then("/rules/branches").branch_or_encoded(branch));
        let mut details = BTreeMap::new();
        for (id, kind, source) in protect::ruleset_ids(&rules) {
            let mut a = self.answer(&Path::repo(&repo).then("/rulesets").num(id));
            if a.status != 200 && kind == "Organization" {
                a = self.answer(&Path::org(&source).then("/rulesets").num(id));
            }
            details.insert(id, a);
        }
        protect::Protection::build(&c, &rules, &details)
    }

    /// What the queue's base branch demands, read again at most once a minute (and with ETags
    /// when it is). What could not be read, and what stops the queue, is said once per change
    /// through `note`.
    pub fn base_demands(&mut self) -> protect::Protection {
        self.refresh_base();
        self.demands_memo.as_ref().map(|m| m.1.clone()).unwrap_or_default()
    }

    /// What stops the queue from working on the base branch at all (see `protect::blockers`).
    pub fn blockers(&mut self) -> Vec<String> {
        self.refresh_base();
        self.demands_memo.as_ref().map(|m| m.2.clone()).unwrap_or_default()
    }

    fn refresh_base(&mut self) {
        if self.demands_memo.as_ref().is_some_and(|m| m.0.elapsed() < Duration::from_secs(60)) {
            return;
        }
        let base = self.names.base.clone();
        let p = self.demands(&base, true);
        let blocked = protect::blockers(&self.landing_of(&p, None));
        let unread: Vec<String> = p.unread.iter().map(|u| u.0.clone()).collect();
        let mut said = Vec::new();
        if unread != self.unread_said && !unread.is_empty() {
            said.push(format!("the rules of {base} are not read in full, so pull requests are taken in on what GitHub's own review decision says: {}", unread.join("; ")));
        }
        if blocked != self.blocked_said && !blocked.is_empty() {
            said.push(format!("the queue cannot land on {base}, so no pull request is taken in: {}", blocked.join("; ")));
        }
        if !said.is_empty() {
            self.note = Some(said.join(" || "));
        }
        self.unread_said = unread;
        self.blocked_said = blocked.clone();
        self.demands_memo = Some((Instant::now(), p, blocked));
    }

    /// The checks reported on a commit, by name: check runs and commit statuses.
    pub fn checks_of(&mut self, sha: &str) -> Result<BTreeMap<String, protect::CheckState>, String> {
        let commit = Path::repo(&self.names.repo).then("/commits").seg(sha);
        let runs = super::facts::list_all(self, &commit.clone().then("/check-runs"), "check_runs", super::runs::PAGE_LIMIT)?;
        let statuses = super::facts::list_all(self, &commit.then("/status"), "statuses", super::runs::PAGE_LIMIT)?;
        Ok(protect::check_states(&runs, &statuses))
    }

    /// The names a push to the default branch reported on its tip: what a push to the queue's
    /// test branch would report too.
    pub fn reported(&mut self) -> Result<Vec<String>, String> {
        let default = self.default_branch()?;
        let tip = self.branch_sha(&default)?;
        Ok(self.checks_of(&tip)?.into_keys().collect())
    }

    /// The account the queue writes as: `GET /user` once for the life of the reader (one request, not the two
    /// that `actor` makes, and not again after the answer is a refusal), else what is known from before.
    pub fn who(&mut self) -> Option<crate::who::Author> {
        if !self.user_asked {
            let a = self.answer(&Path::lit("/user"));
            match a.status {
                200 => {
                    self.me = crate::who::Author::of(&a.body).or(self.me.take());
                    self.user_asked = true;
                }
                // No account to name: the token is an App's installation. Not a rate limit, which passes.
                401 | 404 => self.user_asked = true,
                403 if !a.body["message"].as_str().is_some_and(|m| m.to_ascii_lowercase().contains("rate limit")) => self.user_asked = true,
                _ => {}
            }
        }
        self.me.clone()
    }

    /// The comment the queue just wrote says who wrote it, whatever the token is.
    pub fn learn(&mut self, written: &serde_json::Value) {
        if let Some(a) = crate::who::Author::of(&written["user"]) {
            self.me = Some(a);
        }
    }

    /// The author of the queue's own status (one of `contexts`) on the head of pull request `pr`: who the queue is
    /// when nothing else says. Two requests, asked only when a comment cannot be told from the queue's without it.
    pub fn status_author(&mut self, pr: u64, contexts: &[&str]) -> Option<crate::who::Author> {
        let repo = self.names.repo.clone();
        let sha = self.get(&Path::repo(&repo).then("/pulls").num(pr)).ok()?["head"]["sha"].as_str()?.to_string();
        let list = self.get(&Path::repo(&repo).then("/commits").seg(&sha).then("/statuses").query("per_page", "100")).ok()?;
        list.as_array()?.iter().filter(|s| s["context"].as_str().is_some_and(|c| contexts.contains(&c))).find_map(|s| crate::who::Author::of(&s["creator"]))
    }

    /// The account this token acts as, and whether it administers the repository.
    pub fn actor(&mut self) -> protect::Actor {
        if let Some(a) = &self.actor_memo {
            return a.clone();
        }
        let user = self.answer(&Path::lit("/user"));
        let repo = self.answer(&Path::repo(&self.names.repo));
        let a = protect::actor_from(&user, &repo);
        // Kept only when both answers came: a blip is not remembered for the life of the process.
        if user.status == 200 && repo.status == 200 {
            self.actor_memo = Some(a.clone());
        }
        a
    }

    /// Whether the newest commit of `login` among the latest `LANDED_LOOK` of the base branch is
    /// verified by GitHub. None: the list could not be read, or none of them is the queue's.
    pub fn landed_verified(&mut self, login: &str) -> Option<bool> {
        let list = self.get(&Path::repo(&self.names.repo).then("/commits").query("sha", &self.names.base).query("per_page", &LANDED_LOOK.to_string())).ok()?;
        verified_of(list.as_array()?, login)
    }

    pub(super) fn landing_of(&mut self, p: &protect::Protection, reported: Option<&[String]>) -> Vec<protect::Finding> {
        let queue: Vec<(String, protect::Protection)> = [self.names.build_branch.clone(), self.names.test_branch.clone()].into_iter().map(|b| (b.clone(), self.demands(&b, false))).collect();
        let who = self.actor();
        let mut p = p.clone();
        if p.rules.iter().any(|r| r.kind == "required_signatures") {
            p.landed_verified = self.landed_verified(&who.login);
        }
        protect::landing_as(self.way.how.method, &self.names.base, &p, &queue, &who, reported)
    }
}

/// How many of the newest commits of a base branch are looked at for one the queue landed.
pub const LANDED_LOOK: usize = 30;

/// `verification.verified` of the first commit whose committer is `login`.
pub fn verified_of(commits: &[serde_json::Value], login: &str) -> Option<bool> {
    commits.iter().find(|c| !login.is_empty() && c["committer"]["login"].as_str().is_some_and(|l| l.eq_ignore_ascii_case(login)))?["commit"]["verification"]["verified"].as_bool()
}

#[cfg(test)]
mod landed_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn the_newest_commit_of_the_queue_says_whether_what_it_lands_is_verified() {
        let list = [json!({"committer": {"login": "someone"}, "commit": {"verification": {"verified": false}}}), json!({"committer": {"login": "Queue-Bot"}, "commit": {"verification": {"verified": true}}}), json!({"committer": {"login": "queue-bot"}, "commit": {"verification": {"verified": false}}})];
        assert_eq!(verified_of(&list, "queue-bot"), Some(true));
        assert_eq!(verified_of(&list[..1], "queue-bot"), None, "none of the queue's");
        assert_eq!(verified_of(&list, ""), None, "an account that is not known matches nobody");
    }
}
