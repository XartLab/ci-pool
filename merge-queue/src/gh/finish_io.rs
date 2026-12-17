//! What a squash leaves to do once the base branch holds it. GitHub does not call a squashed pull
//! request merged (its own commits are not in the base's history), so the queue closes it and the
//! issues it closes. Which pull requests those are is kept in the queue's own state (`core::owe`),
//! written before the base moves; these are the calls behind it. Nothing reads the base's history
//! for what landed: a `Queue-Landed` line there is for people only.
use super::*;
use queue_settings::MergeMethod;

const CLOSING_QUERY: &str = "query($o:String!,$r:String!,$n:Int!){repository(owner:$o,name:$r){pullRequest(number:$n){closingIssuesReferences(first:50){nodes{number state repository{nameWithOwner}}}}}}";

impl Reader {
    /// The open issues pull request `n` closes when it merges: (repository, number).
    fn closing_issues(&mut self, n: u64) -> Result<Vec<(String, u64)>, String> {
        let (o, r) = self.names.repo.split_once('/').ok_or("repository name has no owner")?;
        let v = self.graphql(CLOSING_QUERY, json!({"o": o, "r": r, "n": n}))?;
        let nodes = v["data"]["repository"]["pullRequest"]["closingIssuesReferences"]["nodes"].as_array().cloned().unwrap_or_default();
        Ok(nodes.iter().filter(|i| i["state"] == "OPEN").filter_map(|i| Some((i["repository"]["nameWithOwner"].as_str()?.to_string(), i["number"].as_u64()?))).collect())
    }

    /// Who a squash commit of pull request `n` is by: its author as GitHub names them (the profile
    /// name, else the login) with GitHub's private address.
    pub(super) fn author_of(&mut self, n: u64) -> Result<Value, String> {
        // The login comes with the shared reader's facts; the account itself is read for its id and name.
        if self.listed(n).is_none() {
            self.fresh(&[n])?;
        }
        let login = self.listed(n).map(|l| l.author.clone()).filter(|a| !a.is_empty()).ok_or_else(|| format!("#{n} names no author"))?;
        let user = self.get(&Path::lit("/users").seg(&login))?;
        let id = user["id"].as_u64().ok_or_else(|| format!("GitHub gives no id for the account {login}"))?;
        let name = user["name"].as_str().filter(|s| !s.trim().is_empty()).unwrap_or(&login);
        Ok(json!({"name": name, "email": format!("{id}+{login}@users.noreply.github.com")}))
    }

    /// The account the token writes as, named like `author_of`; None while GitHub does not say
    /// (asked again next time; meanwhile GitHub writes the author as committer). Who the queue is
    /// comes from `who` (`/user`, else what its own comment said: an App's token has no `/user`),
    /// and only when neither knows from GraphQL's `viewer`.
    pub(super) fn committer(&mut self) -> Option<Value> {
        if self.way.who.is_none() {
            let named = |l: &str, id: u64| json!({"name": l, "email": format!("{id}+{l}@users.noreply.github.com")});
            if let Some(me) = self.who() {
                self.way.who = Some(named(&me.login, me.id));
                return self.way.who.clone();
            }
            let v = self.graphql("query{viewer{login databaseId}}", json!({}));
            let me = v.as_ref().ok().map(|v| &v["data"]["viewer"]);
            match me.and_then(|m| Some((m["login"].as_str()?, m["databaseId"].as_u64()?))) {
                Some((l, id)) => self.way.who = Some(named(l, id)),
                None => self.note = Some(format!("who the token is could not be read (`/user`, the queue's own comment, GraphQL viewer), so a squash commit names its author as committer too: {}", v.err().unwrap_or_default())),
            }
        }
        self.way.who.clone()
    }
}

impl Writer {
    /// `Hub::owes`: under the squash method, each member with its own commit. `build_as` chained
    /// those on the base in the members' order, so they are the tip's latest commits, the last
    /// member's first. Only their places are read, nothing of their messages.
    pub(super) fn squashes_of(&mut self, members: &[Pr], tip: &str) -> Result<Vec<(u64, String)>, String> {
        if self.0.way.how.method != MergeMethod::Squash || members.is_empty() {
            return Ok(Vec::new());
        }
        let (repo, per) = (self.0.names.repo.clone(), members.len().min(100));
        let mut shas: Vec<String> = Vec::new();
        super::walk(&format!("squash commits under {tip}"), "reduce the batch size", |page| {
            let v = self.0.get(&Path::repo(&repo).then("/commits").query("sha", tip).query_num("per_page", per as u64).query_num("page", u64::from(page)))?;
            let list = v.as_array().ok_or_else(|| format!("{tip}: missing squash commits"))?;
            for c in list {
                shas.push(c["sha"].as_str().ok_or_else(|| format!("{tip}: missing squash commit SHA"))?.to_string());
            }
            Ok(paging::Step::page(list, (shas.len() >= members.len() || list.len() < per).then_some(())))
        })?;
        shas.truncate(members.len());
        if shas.len() != members.len() || shas[0] != tip {
            return Err(format!("the squash commits of {} pull requests under {tip} could not be read ({} found)", members.len(), shas.len()));
        }
        Ok(members.iter().zip(shas.iter().rev()).map(|(p, c)| (p.number, c.clone())).collect())
    }

    /// `Hub::contains`: from `GET /compare/{commit}...{tip}`; a commit GitHub does not know is not there.
    pub(super) fn has_commit(&mut self, tip: &str, commit: &str) -> Result<bool, String> {
        if tip == commit {
            return Ok(true);
        }
        let path = Path::repo(&self.0.names.repo).then("/compare").seg(&format!("{commit}...{tip}")).query_num("per_page", 1);
        let a = self.0.answer(&path);
        match a.status {
            200 => a.body["behind_by"].as_u64().map(|n| n == 0).ok_or_else(|| format!("GET {path}: no behind_by")),
            404 => Ok(false),
            s => Err(format!("GET {path}: {s} {}", a.body["message"])),
        }
    }

    /// `Hub::finish`: a pull request closed already (by an earlier pass, as the close comes last,
    /// or by a person) is done; one with a new commit stays open to land the rest. With no head
    /// given (an entry written before heads were kept) there is none to compare: it is closed.
    pub(super) fn finish_squash(&mut self, p: &Pr, commit: &str) -> Result<(), String> {
        let n = p.number;
        // Asked of GitHub now, by number, as every action is (`Hub::fresh`): one it does not know is done.
        let now = self.0.fresh(&[n])?;
        let Some(pr) = now.iter().find(|f| f.number == n) else { return Ok(()) };
        let new_commit = !p.head_sha.is_empty() && pr.head != p.head_sha;
        if pr.state != crate::core::PrState::Open || new_commit {
            return Ok(());
        }
        self.finish(p, commit)
    }

    /// Close the issues a landed pull request closes (when its base is the default branch), say
    /// where it landed, then close it. The close comes last: a pull request still open has
    /// something left to do, which the queue's state still owes.
    fn finish(&mut self, p: &Pr, commit: &str) -> Result<(), String> {
        let (repo, n) = (self.0.names.repo.clone(), p.number);
        if self.0.default_branch()? == self.0.names.base {
            for (r, i) in self.0.closing_issues(n)? {
                let (s, v) = self.send("PATCH", &Path::repo(&r).then("/issues").num(i), Some(json!({"state": "closed", "state_reason": "completed"})))?;
                if s != 200 {
                    self.0.note = Some(format!("close {r}#{i}, which #{n} closes: {s} {} (the token needs issues: write there)", v["message"]));
                }
            }
        }
        if self.0.legacy_comment {
            let short: String = commit.chars().take(12).collect();
            self.say_on(n, "success", &format!("landed as {short} by squash: closed, not merged, as its own commits are not on {}", self.0.names.base));
        }
        match self.send("PATCH", &Path::repo(&repo).then("/pulls").num(n), Some(json!({"state": "closed"})))? {
            (200, _) => Ok(()),
            (s, v) => Err(format!("close #{n} after squashing it: {s} {} (the token needs pull requests: write)", v["message"])),
        }
    }
}
