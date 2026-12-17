//! The three actions that need answers between their steps: `squash` (fold the commits into one and
//! move the branch, keeping the old head), `backport` and `copy` (a branch and a pull request with
//! the changes, for each target). Each asks for the room in the write budget it needs before it
//! starts, and one that a limit stops half way goes on from what exists (the ref that keeps the old
//! head, the tree and the commit it made, the branch, the pull request).
use super::wire::Path;
use super::actions_io::{owner, plain, Io, MADE_KEPT};
use super::fail::{Fail, Kind};
use crate::actions::{self, Changed, PrFacts, Tree};
use queue_settings::ActionSpec;
use serde_json::{json, Value};
use std::collections::BTreeMap;

/// The most pages (of 100) of branches a pattern with `*` is matched against.
pub const BRANCH_PAGES_MAX: u32 = 10;

impl Io {
    pub(super) fn tree_sha(&mut self, commit: &str) -> Result<String, Fail> {
        let repo = self.ctx.repo.clone();
        self.get(&Path::repo(&repo).then("/git/commits").seg(&commit))?["tree"]["sha"].as_str().map(str::to_string).ok_or_else(|| Fail::other(format!("commit {commit} has no tree")))
    }

    pub(super) fn files_of(&mut self, tree: &str) -> Result<Tree, Fail> {
        let repo = self.ctx.repo.clone();
        let v = self.get(&Path::repo(&repo).then("/git/trees").seg(&tree).query("recursive", "1"))?;
        if v["truncated"] == true {
            return Err("the repository tree is too large to read in one request".into());
        }
        Ok(v["tree"].as_array().map(|a| a.iter().filter(|e| e["type"] == "blob").filter_map(|e| Some((e["path"].as_str()?.to_string(), (e["mode"].as_str()?.to_string(), e["sha"].as_str()?.to_string())))).collect()).unwrap_or_default())
    }

    /// The head commit a pull request has right now.
    pub(super) fn head_now(&mut self, n: u64) -> Result<(String, String), Fail> {
        let repo = self.ctx.repo.clone();
        let p = self.fresh_of(n)?;
        Ok((p.head, if p.head_repo.is_empty() { repo } else { p.head_repo }))
    }

    /// Fold the commits of a pull request into one, parented on the merge base, and move the head
    /// branch to it. The head is read again right before the move; if it moved, nothing is written.
    pub(super) fn squash(&mut self, a: &ActionSpec, pr: &PrFacts) -> Result<String, Fail> {
        let repo = self.ctx.repo.clone();
        let mut pr = pr.clone();
        self.with_compare(&mut pr)?;
        let msgs: Vec<String> = self.pages("commits of the pull request", &Path::repo(&repo).then("/pulls").num(pr.number).then("/commits"))?.iter().filter_map(|x| x["commit"]["message"].as_str().map(str::to_string)).collect();
        let cmp = self.get(&Path::repo(&repo).then("/compare").seg(&format!("{}...{}", pr.base_ref, pr.head_sha)))?;
        let base = cmp["merge_base_commit"]["sha"].as_str().unwrap_or("").to_string();
        let ctx = self.ctx.clone();
        let sq = match actions::squash(a, &ctx, &pr, &msgs, &base) {
            Ok(s) => s,
            Err(why) => return Err(Fail::declined(format!("nothing to do: {why}"))),
        };
        if !self.write {
            return Ok(format!("would fold {} commits into one on {}", msgs.len(), &sq.parent[..sq.parent.len().min(8)]));
        }
        // What an earlier try that a limit stopped left is used again: the commit (kept in `made`, and used only when
        // it is read back as exactly this squash) and the ref that keeps the old head. Without that a budget of one
        // write a pass would make the commit every pass and never get to the move.
        let tree = self.tree_sha(&pr.head_sha)?;
        let (now, target) = self.head_now(pr.number)?;
        let made_key = format!("squash|{}|{}", pr.number, pr.head_sha);
        let reusable = self.made.get(&made_key).and_then(|v| v.split(' ').nth(1)).filter(|s| !s.is_empty()).map(str::to_string);
        let mut sha = String::new();
        if let Some(k) = reusable {
            let c = self.get(&Path::repo(&repo).then("/git/commits").seg(&k));
            if c.is_ok_and(|c| c["tree"]["sha"].as_str() == Some(tree.as_str()) && c["message"].as_str() == Some(sq.message.as_str()) && c["parents"].as_array().is_some_and(|p| p.len() == 1 && p[0]["sha"].as_str() == Some(sq.parent.as_str()))) {
                sha = k;
            }
        }
        // The old head is kept first, as a ref that is not a branch (no CI runs on it, no branch
        // list shows it), and read back: a 422 ("exists already") counts only when the ref is at
        // the old head. Without it nothing is moved. The commands' pass removes it after 30 days.
        let backup = format!("refs/ci-pool/squashed/{}/{}", pr.number, pr.head_sha);
        let backup_url = Path::repo(&target).then("/git/ref").file(backup.trim_start_matches("refs/"))?;
        let kept = self.get(&backup_url).is_ok_and(|v| v["object"]["sha"].as_str() == Some(pr.head_sha.as_str()));
        // Up to three writes: the commit, the ref that keeps the old head and the move. Asked for before the first.
        if !self.room_for(usize::from(sha.is_empty()) + usize::from(!kept) + 1) {
            return Err(Fail::new(Kind::Budget, "the write budget of the minute or the hour is used up, or GitHub asked for a pause"));
        }
        if sha.is_empty() {
            let made = self.ok("POST", &Path::repo(&repo).then("/git/commits"), Some(json!({"message": sq.message, "tree": tree, "parents": [sq.parent]})), &[])?;
            sha = made["sha"].as_str().ok_or("the new commit has no sha")?.to_string();
            self.keep_made(&made_key, &tree, &sha);
        }
        if !kept {
            self.ok("POST", &Path::repo(&target).then("/git/refs"), Some(json!({"ref": backup, "sha": pr.head_sha})), &[422]).map_err(|e| Fail::new(e.kind, format!("the old head could not be kept as `{backup}` ({e}); nothing was moved")))?;
            let kept_at = self.get(&backup_url);
            if kept_at.as_ref().map(|v| v["object"]["sha"].as_str().unwrap_or("")).ok() != Some(pr.head_sha.as_str()) {
                return Err(Fail::declined(format!("not done: the old head could not be kept as `{backup}` (it is not there, or is at another commit); nothing was moved")));
            }
            let at = self.now();
            self.backups.push((format!("{target}|{backup}"), at));
        }
        // The holds are asked first and the branch read after them, so what the check takes is not a window
        // for a push to be thrown away.
        self.before_branch_write(&pr)?;
        // The branch is read right before the move. GitHub has no way to move a ref only if it is
        // still at a given commit: a push in the instant between this read and the move is overwritten.
        let tip = self.get(&super::wire::ref_url(&target, super::wire::Ref::Read, &pr.head_ref)?)?["object"]["sha"].as_str().unwrap_or("").to_string();
        if now != pr.head_sha || tip != pr.head_sha {
            return Err(Fail::declined("not done: the pull request got a new commit while the squash was prepared, and the squash would have thrown it away; run it again"));
        }
        self.ok("PATCH", &super::wire::ref_url(&target, super::wire::Ref::Write, &pr.head_ref)?, Some(json!({"sha": sha, "force": true})), &[])?;
        self.made.remove(&made_key);
        let short = |s: &str| s.chars().take(8).collect::<String>();
        let after = self.get(&super::wire::ref_url(&target, super::wire::Ref::Read, &pr.head_ref)?)?["object"]["sha"].as_str().unwrap_or("").to_string();
        let kept = format!("the old head {} is kept as `{backup}` for 30 days", short(&pr.head_sha));
        if after != sha && after != pr.head_sha {
            return Ok(format!("folded {} commits into one, but the branch now holds {}, which is neither the old head nor the squash: someone pushed while it ran. Look at the branch; {kept}", msgs.len(), short(&after)));
        }
        Ok(format!("folded {} commits into one; {kept}", msgs.len()))
    }

    /// `backport` and `copy`: for each target branch a branch and a pull request with the changes of this one.
    pub(super) fn pick(&mut self, a: &ActionSpec, pr: &PrFacts) -> Result<String, Fail> {
        let repo = self.ctx.repo.clone();
        if a.action == "copy" && pr.fork && !self.fork_copy {
            return Err(Fail::declined("not done: this is a fork's pull request, and `copy` would write its content to a branch of this repository with the queue's token. It is refused unless `copy_fork_pull_requests` is set."));
        }
        let mut existing: Vec<String> = Vec::new();
        if a.branches.iter().any(|b| b.contains('*')) {
            let (list, cut) = self.pages_upto("branches", &Path::repo(&repo).then("/branches"), BRANCH_PAGES_MAX, |p| (p, false))?;
            if cut {
                return Err(Fail::declined(format!("nothing to do: the repository has more than {} branches, too many to match a pattern against; name the branches", BRANCH_PAGES_MAX * 100)));
            }
            existing = list.iter().filter_map(|x| x["name"].as_str().map(str::to_string)).collect();
        }
        let (targets, mut said) = actions::targets(&a.branches, &existing);
        if targets.is_empty() {
            said.push("nothing to do: no valid target branch".into());
            return Err(Fail::declined(said.join("\n")));
        }
        let kind = if a.action == "copy" { "copy" } else { "backport" };
        let (parent, files) = self.source(pr)?;
        let ptree = self.tree_sha(&parent)?;
        let htree = self.tree_sha(&pr.head_sha)?;
        let (base, heads) = (self.files_of(&ptree)?, self.files_of(&htree)?);
        let modes: BTreeMap<String, String> = heads.iter().map(|(p, (m, _))| (p.clone(), m.clone())).collect();
        let mut again: Option<Fail> = None;
        for t in targets {
            let line = match self.pick_one(a, pr, kind, &t, &files, &base, &modes) {
                Ok(s) => s,
                // A limit stops the rest too: what is done stays (the next try finds its branch and
                // pull request and goes on from there), and nothing is consumed.
                Err(e) if e.is_later() => {
                    again = Some(e);
                    break;
                }
                Err(e) => {
                    // A failed request may be tried again; a refusal (a conflict, a branch in the way) will not change.
                    if !e.nothing_sent() {
                        again.get_or_insert(e.clone());
                    }
                    format!("{}: {}", crate::conflict::code(&t), plain(&e.msg))
                }
            };
            said.push(line);
        }
        if a.report_mode && !said.is_empty() && self.write && !self.key.is_empty() {
            let mark = crate::owed::mark("action", &self.key);
            if self.marked_comment(pr.number, &mark, self.sending_since)?.is_none() {
                if !self.room_for(1) {
                    return Err(Fail::new(Kind::Budget, "the write budget of the minute or the hour is used up, or GitHub asked for a pause"));
                }
                self.ok("POST", &Path::repo(&repo).then("/issues").num(pr.number).then("/comments"), Some(json!({"body": format!("{}\n\n{}", said.join("\n"), mark)})), &[])?;
            }
        }
        match again {
            Some(f) if f.is_later() => Err(f),
            Some(f) => Err(Fail::new(f.kind, said.join("\n"))),
            None => Ok(said.join("\n")),
        }
    }

    /// Write down what a `copy` or `backport` has made so far for a branch (at most `MADE_KEPT`, the oldest out).
    pub(super) fn keep_made(&mut self, key: &str, tree: &str, commit: &str) {
        while self.made.len() >= MADE_KEPT && !self.made.contains_key(key) {
            let Some(first) = self.made.keys().next().cloned() else { break };
            self.made.remove(&first);
        }
        self.made.insert(key.to_string(), format!("{tree} {commit}").trim_end().to_string());
    }

    /// The commit the changes start from and the files between it and the head: every commit of
    /// the pull request, whatever way it was merged. A pull request that holds a merge commit is not copied.
    pub(super) fn source(&mut self, pr: &PrFacts) -> Result<(String, Vec<Changed>), Fail> {
        let repo = self.ctx.repo.clone();
        let commits = self.pages("commits of the pull request", &Path::repo(&repo).then("/pulls").num(pr.number).then("/commits"))?;
        if commits.iter().any(|c| c["parents"].as_array().map(|p| p.len() != 1).unwrap_or(true)) {
            return Err(Fail::declined("the pull request holds a merge commit (or a root commit): it is not copied"));
        }
        let from = commits.first().and_then(|c| c["parents"][0]["sha"].as_str()).unwrap_or("").to_string();
        if from.is_empty() || pr.head_sha.is_empty() {
            return Err(Fail::declined("cannot tell which commits the pull request is"));
        }
        let cmp = self.get(&Path::repo(&repo).then("/compare").seg(&format!("{from}...{}", pr.head_sha)))?;
        let list = cmp["files"].as_array().cloned().unwrap_or_default();
        if list.len() >= 300 {
            return Err(Fail::declined("the pull request changes 300 files or more: too many to copy file by file"));
        }
        let files = list
            .iter()
            .filter_map(|f| {
                let removed = f["status"] == "removed";
                Some(Changed { path: f["filename"].as_str()?.to_string(), previous: f["previous_filename"].as_str().map(str::to_string), blob: if removed { None } else { f["sha"].as_str().map(str::to_string) } })
            })
            .collect();
        Ok((from, files))
    }

    /// The open pull request that comes from a branch of this repository, if there is one.
    pub(super) fn open_from(&mut self, branch: &str, base: &str) -> Result<Option<u64>, Fail> {
        let repo = self.ctx.repo.clone();
        let v = self.pages("pull requests from the branch", &Path::repo(&repo).then("/pulls").query("state", "open").query("head", &format!("{}:{branch}", owner(&repo))))?;
        // Only one that still goes into this target: a copy pull request retargeted elsewhere is not this copy.
        Ok(v.iter().find(|p| p["base"]["ref"].as_str() == Some(base)).and_then(|p| p["number"].as_u64()))
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn pick_one(&mut self, a: &ActionSpec, pr: &PrFacts, kind: &str, target: &str, files: &[Changed], base: &Tree, modes: &BTreeMap<String, String>) -> Result<String, Fail> {
        let repo = self.ctx.repo.clone();
        // The branch is named as GitHub has it (it finds a branch whatever the case typed), in the new branch,
        // the pull request and every reply.
        let (tip, resolved) = match self.get(&super::wire::ref_url(&repo, super::wire::Ref::Read, target)?) {
            Ok(v) => (v["object"]["sha"].as_str().unwrap_or("").to_string(), v["ref"].as_str().and_then(|r| r.strip_prefix("refs/heads/")).unwrap_or(target).to_string()),
            Err(e) if e.not_found() => return Err(Fail::declined("there is no such branch")),
            Err(e) => return Err(e),
        };
        let target = resolved.as_str();
        let branch = actions::copy_branch(if kind == "copy" { "copy" } else { "bp" }, target, pr.number);
        let existing = match self.get(&super::wire::ref_url(&repo, super::wire::Ref::Read, &branch)?) {
            Ok(v) => {
                if let Some(n) = self.open_from(&branch, target)? {
                    return Ok(format!("{}: already done, see #{n}", crate::conflict::code(target)));
                }
                Some(v["object"]["sha"].as_str().unwrap_or("").to_string())
            }
            Err(e) if e.not_found() => None,
            Err(e) => return Err(e),
        };
        let ttree = self.tree_sha(&tip)?;
        let theirs = self.files_of(&ttree)?;
        let (mut entries, mut left): (Vec<Value>, Vec<String>);
        {
            let (applied, conflicts) = actions::cherry_pick_split(files, base, &theirs, modes);
            entries = applied;
            left = conflicts;
            if !left.is_empty() && a.merge_conflict_style == "theirs" {
                // The pull request's version wins on the files both sides changed; a file the pull
                // request deleted and the target changed has no version to take and stays behind.
                for path in left.clone() {
                    let Some(c) = files.iter().find(|c| c.path == path) else { continue };
                    let Some(sha) = &c.blob else { continue };
                    if let Some(p) = &c.previous {
                        entries.push(json!({"path": p, "mode": "100644", "type": "blob", "sha": Value::Null}));
                    }
                    let mode = modes.get(&c.path).cloned().unwrap_or_else(|| "100644".into());
                    entries.push(json!({"path": c.path, "mode": mode, "type": "blob", "sha": sha}));
                    left.retain(|p| p != &path);
                }
            }
            let settled = left.is_empty() || a.merge_conflict_style == "ours" || a.merge_conflict_style == "theirs";
            if !settled && !a.ignore_conflicts {
                return Err(Fail::declined(format!("conflict in {}: the change was not applied (it is never forced); do it by hand", left.iter().map(|c| plain(c)).collect::<Vec<_>>().join(", "))));
            }
        }
        let title = actions::copy_title(a, kind, pr, target);
        let mut body = actions::copy_body(a, kind, pr, target);
        if !left.is_empty() {
            body.push_str(&format!("\n\n> The change conflicts with `{target}` in {} and is left as the branch has it: do not merge before it is done by hand.", left.iter().map(|c| plain(c)).collect::<Vec<_>>().join(", ")));
        }
        if !self.write {
            return Ok(format!("would open a pull request `{}` from {} into {} ({} file entries)", plain(&title), crate::conflict::code(&branch), crate::conflict::code(target), entries.len()));
        }
        // What an earlier try made and a limit stopped before the branch: the tree, then the commit.
        // Each is used again when it is read back as exactly this one, and made again if not.
        let made_key = format!("{branch}|{tip}|{}", pr.head_sha);
        let (mut new_tree, mut sha) = match self.made.get(&made_key) {
            Some(v) => {
                let mut it = v.split(' ');
                (it.next().unwrap_or("").to_string(), it.next().unwrap_or("").to_string())
            }
            None => (String::new(), String::new()),
        };
        if !new_tree.is_empty() && self.get(&Path::repo(&repo).then("/git/trees").seg(&new_tree)).is_err() {
            (new_tree, sha) = (String::new(), String::new());
        }
        // The writes this target still needs, asked for before the first: a tree, a commit and a ref
        // (unless they exist), the pull request, labels and assignees.
        let mut labels: Vec<String> = a.labels.clone();
        if !left.is_empty() {
            labels.extend(a.label_conflicts.iter().cloned());
        }
        let build = existing.is_none();
        let need = usize::from(new_tree.is_empty()) + if build { usize::from(sha.is_empty()) + 1 } else { 0 } + 1 + usize::from(!labels.is_empty()) + usize::from(!a.assignees.is_empty());
        if !self.room_for(need) {
            return Err(Fail::new(Kind::Budget, "the write budget of the minute or the hour is used up, or GitHub asked for a pause"));
        }
        if new_tree.is_empty() {
            let tree = self.ok("POST", &Path::repo(&repo).then("/git/trees"), Some(json!({"base_tree": ttree, "tree": entries})), &[])?;
            new_tree = tree["sha"].as_str().ok_or("the new tree has no sha")?.to_string();
            self.keep_made(&made_key, &new_tree, "");
        }
        if new_tree == ttree {
            self.made.remove(&made_key);
            return Err(Fail::declined(format!("{}: nothing to do, it already has these changes", crate::conflict::code(target))));
        }
        let parented = |c: &Value| c["tree"]["sha"].as_str() == Some(new_tree.as_str()) && c["parents"].as_array().is_some_and(|p| p.len() == 1 && p[0]["sha"].as_str() == Some(tip.as_str()));
        if let Some(have) = existing {
            // A branch left by an earlier try that stopped before the pull request was opened: it is
            // used only when it is exactly the commit this try would make (same tree, same parent).
            let c = self.get(&Path::repo(&repo).then("/git/commits").seg(&have))?;
            if !parented(&c) {
                return Err(Fail::declined(format!("the branch {} exists, is not what this would make and has no open pull request; it is not overwritten", crate::conflict::code(&branch))));
            }
        } else {
            if !sha.is_empty() && !self.get(&Path::repo(&repo).then("/git/commits").seg(&sha)).is_ok_and(|c| parented(&c)) {
                sha.clear();
            }
            if sha.is_empty() {
                let msg = format!("{title}\n\n(cherry picked from pull request #{})", pr.number);
                let c = self.ok("POST", &Path::repo(&repo).then("/git/commits"), Some(json!({"message": msg, "tree": new_tree, "parents": [tip]})), &[])?;
                sha = c["sha"].as_str().ok_or("the new commit has no sha")?.to_string();
                self.keep_made(&made_key, &new_tree, &sha);
            }
            self.ok("POST", &Path::repo(&repo).then("/git/refs"), Some(json!({"ref": format!("refs/heads/{branch}"), "sha": sha})), &[])?;
        }
        let opened = self.ok("POST", &Path::repo(&repo).then("/pulls"), Some(json!({"title": title, "head": branch, "base": target, "body": body})), &[])?;
        self.made.remove(&made_key);
        let n = opened["number"].as_u64().unwrap_or(0);
        let labels: Vec<String> = labels.iter().map(|l| actions::template(l, pr)).collect();
        if !labels.is_empty() {
            self.ok("POST", &Path::repo(&repo).then("/issues").num(n).then("/labels"), Some(json!({"labels": labels})), &[])?;
        }
        if !a.assignees.is_empty() {
            self.ok("POST", &Path::repo(&repo).then("/issues").num(n).then("/assignees"), Some(json!({"assignees": a.assignees})), &[])?;
        }
        Ok(format!("{}: opened #{n}", crate::conflict::code(target)))
    }
}
