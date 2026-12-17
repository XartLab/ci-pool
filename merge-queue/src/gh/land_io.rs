//! How the `Writer` builds the commit a batch is tested on, per merge method (`crate::method`
//! plans it), and the sweep of branches an earlier run of the queue left behind. What a squash
//! leaves to do once it landed is `finish_io`.
use super::*;
use crate::message::{self, Needs};
use crate::method::{self, How};
use queue_settings::MergeMethod;

/// How the queue lands, and what the last build left for the core to ask about.
#[derive(Default)]
pub struct Way {
    pub how: How,
    /// What the last build did to particular pull requests (`Hub::rebased`): the new head of a
    /// rebased one, or why one was left out for a reason other than a conflict.
    pub rebased: Vec<(u64, Result<String, String>)>,
    /// The members the last build left out that leave the queue, with why (`Hub::left_out`).
    pub left_out: Vec<(u64, String)>,
    /// Who the token writes commits as (`committer`), once GitHub said.
    pub who: Option<Value>,
}

/// What merging each pull request into the build branch gave.
struct Chain {
    tip: String,
    merged: Vec<u64>,
    /// Each merged pull request with the tree after it; None when merging it changed nothing.
    steps: Vec<(u64, Option<String>)>,
    messages: BTreeMap<u64, String>,
}

impl Writer {
    /// Write a commit. With an `author`, the token's account is named as its committer: GitHub
    /// would write the author as committer too.
    fn commit(&mut self, message: &str, tree: &str, parents: &[&str], author: Option<Value>) -> Result<String, String> {
        let repo = self.0.names.repo.clone();
        let mut body = json!({"message": message, "tree": tree, "parents": parents});
        if let Some(a) = author {
            body["author"] = a;
            if let Some(c) = self.0.committer() {
                body["committer"] = c;
            }
        }
        let (s, v) = self.send("POST", &Path::repo(&repo).then("/git/commits"), Some(body))?;
        match (s, v["sha"].as_str()) {
            (201, Some(sha)) => Ok(sha.to_string()),
            _ => Err(format!("write a commit: {s} {}", v["message"])),
        }
    }

    /// Point the build branch at the base and merge each head into it with GitHub's merge API,
    /// each merge commit's message from the templates; a squash's ends in `method::landed_trailer`.
    /// A merge GitHub refuses is settled by rule when it can be (`on_conflict`, its own merge
    /// commit); else the pull request is not merged.
    fn merge_chain(&mut self, base_sha: &str, prs: &[Pr], how: &How) -> Result<Chain, String> {
        let (repo, branch) = (self.0.names.repo.clone(), self.0.names.build_branch.clone());
        self.point(&branch, base_sha)?;
        let batch: Vec<u64> = prs.iter().map(|p| p.number).collect();
        let need = message::needs(&[&how.title, &how.body]);
        let mut c = Chain { tip: base_sha.to_string(), merged: Vec::new(), steps: Vec::new(), messages: BTreeMap::new() };
        for p in prs {
            let own = if how.method == MergeMethod::Squash { vec![method::landed_trailer(p.number, &p.head_sha)] } else { Vec::new() };
            let text = message::message_with(&how.title, &how.body, &self.0.message_facts(p, need, &batch)?, &own);
            let (s, v) = self.send("POST", &Path::repo(&repo).then("/merges"), Some(json!({"base": branch, "head": p.head_sha, "commit_message": text})))?;
            match s {
                201 => {
                    c.tip = v["sha"].as_str().ok_or("merge returned no sha")?.to_string();
                    let tree = match v["commit"]["tree"]["sha"].as_str() {
                        Some(t) => t.to_string(),
                        None => self.0.tree(&c.tip)?,
                    };
                    c.steps.push((p.number, Some(tree)));
                }
                204 => c.steps.push((p.number, None)),
                409 => {
                    let mut settled = Vec::new();
                    self.on_conflict(&branch, p, &mut c.tip, &mut settled)?;
                    if settled.is_empty() {
                        continue;
                    }
                    let tree = self.0.tree(&c.tip)?;
                    c.steps.push((p.number, Some(tree)));
                }
                _ => return Err(format!("merge #{}: {s} {}", p.number, v["message"])),
            }
            c.merged.push(p.number);
            c.messages.insert(p.number, text);
        }
        Ok(c)
    }

    /// One commit per pull request with exactly the content merging it gave, chained on the base,
    /// written by the pull request's author (`Reader::author_of`). One whose changes the base holds
    /// already is left out (`method::squash_plan` says which); its `changed_files` on GitHub (the
    /// diff against its own merge base) tells it from an empty commit made on purpose.
    fn squash(&mut self, base_sha: &str, c: &mut Chain) -> Result<String, String> {
        let base_tree = self.0.tree(base_sha)?;
        for n in method::in_base_already(&base_tree, &c.steps) {
            let pr = self.0.get(&Path::repo(&self.0.names.repo).then("/pulls").num(n))?;
            if pr["changed_files"].as_u64().unwrap_or(0) > 0 {
                c.steps.retain(|s| s.0 != n);
                c.merged.retain(|m| *m != n);
                let why = format!("everything it changes is on {} already, so it would land as an empty commit; close it, or push what is still missing and queue it again", self.0.names.base);
                self.0.way.left_out.push((n, why));
            }
        }
        let plan = method::squash_plan(&base_tree, &c.steps);
        let mut tip = base_sha.to_string();
        for (n, tree) in &plan {
            let author = self.0.author_of(*n)?;
            tip = self.commit(&c.messages[n], tree, &[&tip], Some(author))?;
        }
        Ok(tip)
    }

    /// One merge commit of the base and the merged tip, holding the tip's content, that names the batch.
    fn batch_commit(&mut self, base_sha: &str, c: &Chain, prs: &[Pr]) -> Result<String, String> {
        let mut items = Vec::new();
        for p in prs.iter().filter(|p| c.merged.contains(&p.number)) {
            let f = self.0.message_facts(p, Needs { pull: true, ..Needs::default() }, &c.merged)?;
            items.push((p.number, f.title, f.author));
        }
        let title = method::batch_title(&items.iter().map(|(n, t, _)| (*n, t.clone())).collect::<Vec<_>>());
        let tree = self.0.tree(&c.tip)?;
        self.commit(&format!("{title}\n\n{}", method::batch_body(&items)), &tree, &[base_sha, &c.tip], None)
    }

    /// `Hub::build` by the merge method: the tip returned is what is tested and what lands.
    pub(super) fn build_as(&mut self, base_sha: &str, prs: &[Pr]) -> Result<(String, Vec<u64>), String> {
        let how = self.0.way.how.clone();
        self.0.way.rebased.clear();
        self.0.way.left_out.clear();
        let mut prs = prs.to_vec();
        if how.rebases() {
            prs = self.rebase_all(base_sha, &prs)?;
            if how.head_lands() {
                // One pull request a batch (the config says so); any other waits for the next.
                let Some(p) = prs.first().cloned() else { return Ok((base_sha.to_string(), Vec::new())) };
                let branch = self.0.names.build_branch.clone();
                self.point(&branch, &p.head_sha)?;
                return Ok((p.head_sha, vec![p.number]));
            }
        }
        let mut c = self.merge_chain(base_sha, &prs, &how)?;
        let tip = match how.method {
            MergeMethod::Squash => self.squash(base_sha, &mut c)?,
            MergeMethod::MergeBatch if c.tip != base_sha => self.batch_commit(base_sha, &c, &prs)?,
            _ => return Ok((c.tip, c.merged)),
        };
        let branch = self.0.names.build_branch.clone();
        self.point(&branch, &tip)?;
        Ok((tip, c.merged))
    }

    /// Where the test branch points now; None when it is not there.
    pub(super) fn test_branch_tip(&mut self, slot: usize) -> Result<Option<String>, String> {
        let branch = super::schedule::slot_branch(&self.0.names.test_branch, slot);
        let path = wire::ref_url(&self.0.names.repo, wire::Ref::Read, &branch)?;
        let a = self.0.answer(&path);
        match a.status {
            200 => Ok(a.body["object"]["sha"].as_str().map(str::to_string)),
            404 => Ok(None),
            s => Err(format!("GET {path}: {s} {}", a.body["message"])),
        }
    }

    /// Delete the queue's branches in this repository that belong to no open queue (`leftovers`).
    /// The branches under the prefix are read to the last page.
    pub fn sweep(&mut self, prefix: &str, keep: &[String]) -> Result<Vec<String>, String> {
        let repo = self.0.names.repo.clone();
        // A prefix may end in `/`, which `Path::branch` refuses: each part of it is one more segment
        // here, and the listing is narrowed to the queue's own branches by `leftovers`.
        let listing = prefix.split('/').filter(|s| !s.is_empty()).fold(Path::repo(&repo).then("/git/matching-refs/heads"), Path::seg);
        let mut names: Vec<String> = Vec::new();
        walk(&format!("matching refs of {repo}"), "remove obsolete queue branches before retrying cleanup", |page| {
            let refs = self.0.get(&listing.clone().query_num("per_page", 100).query_num("page", u64::from(page)))?;
            let list = refs.as_array().ok_or_else(|| format!("{repo}: missing matching refs list"))?;
            for item in list {
                names.push(item["ref"].as_str().ok_or_else(|| format!("{repo}: missing ref name"))?.to_string());
            }
            Ok(if list.len() < 100 { paging::Step::Done(()) } else { paging::Step::more(list) })
        })?;
        let gone = leftovers(&names, prefix, keep);
        for b in &gone {
            let (s, v) = self.send("DELETE", &wire::ref_url(&repo, wire::Ref::Write, b)?, None)?;
            if !matches!(s, 204 | 404 | 422) {
                return Err(format!("delete {b}: {s} {}", v["message"]));
            }
        }
        Ok(gone)
    }
}

impl Reader {
    /// Whether the queue can push its branches and land under the rules of the base branch, with
    /// its merge method; and which methods fit and who may bypass the rules (`protect::fit`).
    pub fn landing(&mut self) -> Vec<protect::Finding> {
        let base = self.names.base.clone();
        let p = self.demands(&base, true);
        let reported = self.reported().ok();
        let mut out = self.landing_of(&p, reported.as_deref());
        let (who, m, u) = (self.actor(), self.way.how.method, self.way.how.update_rebase);
        out.extend(protect::fit::findings(m, u, &base, &p, &who));
        out
    }
}

/// Whether the queue can work under the protection and rulesets of one base branch: what `doctor`
/// says per queue in use. Reads GitHub; writes nothing.
pub fn landing(cfg: &crate::Config, token: &str, repo: &str, base: &str) -> Vec<protect::Finding> {
    let names = Names { repo: repo.to_string(), base: base.to_string(), label: cfg.queue.label.clone(), build_branch: cfg.queue.build_branch(base), test_branch: cfg.queue.test_branch(base), land_branch: cfg.queue.land_branch(base) };
    let mut reader = Reader::new(names, token);
    reader.way.how = crate::method::How::of(&cfg.queue);
    if cfg.queue.merge_method_from_repository || cfg.queue.commit_title_from_repository || cfg.queue.commit_body_from_repository {
        let policy = super::repo_policy::read(&mut reader, repo);
        match policy.and_then(|p| crate::method::How::from_repository(&cfg.queue, &p)) {
            Ok(how) => reader.way.how = how,
            Err(e) => return vec![protect::Finding { level: "FAIL", what: e, fix: "fix what is said, or set merge_method and leave merge_method_from_repository off".into() }],
        }
    }
    reader.landing()
}

/// Delete what earlier runs of the queue left of its branches in `repo` (see `Writer::sweep`).
pub fn sweep(repo: &str, prefix: &str, keep: &[String], token: &str) -> Result<Vec<String>, String> {
    let names = Names { repo: repo.to_string(), base: String::new(), label: String::new(), build_branch: String::new(), test_branch: String::new(), land_branch: String::new() };
    Writer(Reader::new(names, token)).sweep(prefix, keep)
}

/// Of `refs` (full names, `refs/heads/...`), the queue's own branches whose base branch has no open
/// queue (`keep`): `<prefix>build/<base>`, its `-probe`, and `<prefix>test/<base>`. Other branches
/// under the prefix are not the queue's and stay.
pub fn leftovers(refs: &[String], prefix: &str, keep: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    for r in refs {
        let Some(name) = r.strip_prefix("refs/heads/") else { continue };
        let Some(rest) = name.strip_prefix(prefix) else { continue };
        // The base as the name writes it (`queue_settings::branch_part`); the slots of a queue that is open are its own.
        let kept = |part: &str| keep.iter().any(|k| queue_settings::branch_part(k) == part);
        let base = match (rest.strip_prefix("build/"), rest.strip_prefix("test/")) {
            (Some(b), _) => b.strip_suffix("-probe").filter(|x| !kept(b) && !x.is_empty()).unwrap_or(b),
            (_, Some(b)) => queue_settings::without_slot(b),
            _ => continue,
        };
        if !base.is_empty() && !kept(base) {
            out.push(name.to_string());
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sweep_stops_on_repeated_refs_and_never_deletes_from_an_incomplete_list() {
        use crate::gh::reader_http::{reader, serve};
        for repeat in [true, false] {
            let mut n = 0;
            let s = serve(move |_| {
                n += 1;
                if n > PAGE_LIMIT {
                    return (500, vec![], "unexpected request".into());
                }
                let page = if repeat { 1 } else { n };
                let refs: Vec<_> = (0..100).map(|i| json!({"ref": format!("refs/heads/mq/build/{page}-{i}")})).collect();
                (200, vec![], json!(refs).to_string())
            });
            let err = Writer(reader(&s, "main")).sweep("mq/", &[]).unwrap_err();
            assert_eq!(s.count(), if repeat { 2 } else { PAGE_LIMIT as usize });
            assert!(s.hits.lock().unwrap().iter().all(|h| h.method == "GET" && h.path.contains("matching-refs")));
            assert!(err.contains("o/r") && err.contains(if repeat { "repeat" } else { "10000" }), "{err}");
        }
    }

    #[test]
    fn test_branch_tip_returns_err_on_non_200_non_404() {
        use crate::gh::reader_http::{reader, serve};
        let s = serve(move |_| (500, vec![], json!({"message": "boom"}).to_string()));
        let err = Writer(reader(&s, "main")).test_branch_tip(0).unwrap_err();
        assert!(err.contains("GET") && err.contains("500") && err.contains("boom"));
    }

    #[test]
    fn leftovers_are_the_queues_branches_of_bases_no_open_queue_has() {
        let refs: Vec<String> = ["merge-queue/build/main", "merge-queue/test/main", "merge-queue/build/main-probe", "merge-queue/build/release/1.0", "merge-queue/test/old", "merge-queue/notes", "feature/x", "merge-queue/build/dev-probe"].iter().map(|b| format!("refs/heads/{b}")).collect();
        assert_eq!(leftovers(&refs, "merge-queue/", &["main".to_string()]), ["merge-queue/build/release/1.0", "merge-queue/test/old", "merge-queue/build/dev-probe"]);
        assert_eq!(leftovers(&refs, "merge-queue/", &[]).len(), 6);
        assert!(leftovers(&refs, "mq/", &[]).is_empty());
    }

    /// Finding 27: the slots of a queue that is open, and a base with an `@` in it, are not left over.
    #[test]
    fn the_slots_of_an_open_queue_and_a_base_with_an_at_sign_are_not_leftovers() {
        let s = queue_settings::Settings::default();
        let bases = ["main", "main@1"];
        let mut refs: Vec<String> = Vec::new();
        for b in bases {
            for slot in 0..3 {
                refs.push(format!("refs/heads/{}", crate::gh::schedule::slot_branch(&s.test_branch(b), slot)));
            }
            refs.push(format!("refs/heads/{}", s.build_branch(b)));
        }
        refs.push("refs/heads/merge-queue/test/gone@2".to_string());
        let keep: Vec<String> = bases.iter().map(|b| b.to_string()).collect();
        assert_eq!(leftovers(&refs, "merge-queue/", &keep), ["merge-queue/test/gone@2"]);
        assert_eq!(leftovers(&refs, "merge-queue/", &["main".to_string()]).len(), 5, "main@1 has no open queue: its branches and slots go");
    }
}
