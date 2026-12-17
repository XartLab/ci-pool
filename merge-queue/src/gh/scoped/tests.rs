//! The scopes half on a fake GitHub: pull request files in pages, uploads and who may make them,
//! notes written by two queues of one repository, and what each pass costs.
use super::*;
use crate::core::PrState;
use queue_settings::Patterns;
use std::sync::{Arc, Mutex};

#[derive(Default)]
struct World {
    gets: Vec<(String, u16, Value)>,
    calls: Vec<String>,
    refs: HashMap<String, String>,
    commits: HashMap<String, (String, Vec<String>)>,
    trees: HashMap<String, BTreeMap<String, String>>,
    n: u32,
    /// Another writer moves the notes ref once, just before this queue updates it.
    race: bool,
    /// The labelled pull requests the queue's own hub hands over.
    ready: Vec<Pr>,
    /// What CI says of every tested commit (None: green), and whether a run may be run again.
    verdict: Option<Verdict>,
    no_retry: bool,
    /// Where the base stands.
    base: String,
    /// The notes' contents answer 500.
    flaky_notes: bool,
    start_fails: bool,
    /// Pull requests whose branch is in another repository.
    forks: std::collections::HashSet<u64>,
    /// Every request the hub inside was asked for the pull requests of the pass, whatever it was.
    listed: u32,
    /// What the hub inside was asked through the methods of the requirements, the protections and
    /// the blind clocks.
    marks: Vec<String>,
    /// The hub inside answers the methods of the requirements and the protections (else: nothing).
    mine: bool,
    /// The hub inside holds this pull request at landing because its tested commit's checks cannot be read.
    unread_hold: Option<u64>,
    /// The hub inside says GitHub's rate limit holds it.
    stop: bool,
}

type W = Arc<Mutex<World>>;

struct Fake(W);

fn bytes64(s: &str) -> String {
    let t = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for c in s.as_bytes().chunks(3) {
        let n = (c[0] as u32) << 16 | (*c.get(1).unwrap_or(&0) as u32) << 8 | *c.get(2).unwrap_or(&0) as u32;
        for i in 0..4 {
            if i <= c.len() { out.push(t[(n >> (18 - 6 * i) & 63) as usize] as char) } else { out.push('=') }
        }
    }
    out
}

impl World {
    fn new_id(&mut self, p: &str) -> String {
        self.n += 1;
        format!("{p}{}", self.n)
    }
    fn commit_tree(&self, c: &str) -> BTreeMap<String, String> {
        self.commits.get(c).and_then(|(t, _)| self.trees.get(t)).cloned().unwrap_or_default()
    }
}

impl Api for Fake {
    fn get(&mut self, path: &Path) -> (u16, Value) {
        let path = &path.decoded();
        let mut w = self.0.lock().unwrap();
        w.calls.push(format!("GET {path}"));
        let p = path.strip_prefix("/repos/o/r/").unwrap_or(path);
        if let Some(r) = p.strip_prefix("git/ref/") {
            return match w.refs.get(&format!("refs/{r}")) {
                Some(c) => (200, json!({"object": {"sha": c}})),
                None => (404, json!({"message": "Not Found"})),
            };
        }
        if let Some(c) = p.strip_prefix("git/commits/") {
            return match w.commits.get(c) {
                Some((t, _)) => (200, json!({"tree": {"sha": t}})),
                None => (404, json!({})),
            };
        }
        if let Some(rest) = p.strip_prefix("contents/") {
            if w.flaky_notes && rest.contains("?ref=refs/notes/") {
                return (500, json!({"message": "oops"}));
            }
            if let Some((tip, r)) = rest.split_once("?ref=refs/notes/") {
                let c = w.refs.get(&format!("refs/notes/{r}")).cloned().unwrap_or_default();
                return match w.commit_tree(&c).get(tip) {
                    Some(text) => (200, json!({"content": bytes64(text)})),
                    None => (404, json!({})),
                };
            }
        }
        match w.gets.iter().filter(|(k, _, _)| path.starts_with(k.as_str())).max_by_key(|(k, _, _)| k.len()) {
            Some((_, s, v)) => (*s, v.clone()),
            None => (404, json!({"message": "Not Found"})),
        }
    }
    fn send(&mut self, method: &str, path: &Path, body: Option<Value>) -> Result<(u16, Value), String> {
        let path = &path.decoded();
        let mut w = self.0.lock().unwrap();
        w.calls.push(format!("{method} {path}"));
        let p = path.strip_prefix("/repos/o/r/").unwrap_or(path);
        let body = body.unwrap_or(Value::Null);
        match (method, p) {
            ("POST", "git/trees") => {
                let mut t = body["base_tree"].as_str().and_then(|b| w.trees.get(b).cloned()).unwrap_or_default();
                for e in body["tree"].as_array().unwrap() {
                    match e["content"].as_str() {
                        Some(c) => t.insert(e["path"].as_str().unwrap().to_string(), c.to_string()),
                        None => {
                            assert!(e["sha"].is_null(), "an entry is a content or a removal");
                            t.remove(e["path"].as_str().unwrap())
                        }
                    };
                }
                let id = w.new_id("t");
                w.trees.insert(id.clone(), t);
                Ok((201, json!({"sha": id})))
            }
            ("POST", "git/commits") => {
                let id = w.new_id("c");
                let parents = body["parents"].as_array().unwrap().iter().map(|p| p.as_str().unwrap().to_string()).collect();
                w.commits.insert(id.clone(), (body["tree"].as_str().unwrap().to_string(), parents));
                Ok((201, json!({"sha": id})))
            }
            ("POST", "git/refs") => {
                let r = body["ref"].as_str().unwrap().to_string();
                if w.refs.contains_key(&r) {
                    return Ok((422, json!({"message": "Reference already exists"})));
                }
                w.refs.insert(r, body["sha"].as_str().unwrap().to_string());
                Ok((201, json!({})))
            }
            ("PATCH", r) if r.starts_with("git/refs/") => {
                let name = format!("refs/{}", &r["git/refs/".len()..]);
                if std::mem::take(&mut w.race) {
                    // The competitor's commit: parent is what we read, so ours no longer follows the ref.
                    let cur = w.refs.get(&name).cloned().unwrap();
                    let t = w.commits[&cur].0.clone();
                    let mut tree = w.trees[&t].clone();
                    tree.insert("competitor".into(), "{}".into());
                    let (tid, cid) = (w.new_id("t"), w.new_id("c"));
                    w.trees.insert(tid.clone(), tree);
                    w.commits.insert(cid.clone(), (tid, vec![cur]));
                    w.refs.insert(name.clone(), cid);
                }
                let new = body["sha"].as_str().unwrap().to_string();
                let cur = w.refs.get(&name).cloned();
                if body["force"] != json!(false) || cur.as_ref().is_none_or(|c| w.commits[&new].1.contains(c)) {
                    w.refs.insert(name, new);
                    Ok((200, json!({})))
                } else {
                    Ok((422, json!({"message": "Update is not a fast forward"})))
                }
            }
            ("DELETE", r) if r.starts_with("git/refs/") => Ok((if w.refs.remove(&format!("refs/{}", &r["git/refs/".len()..])).is_some() { 204 } else { 404 }, json!({}))),
            _ => Err(format!("{method} {path}: not in the fake")),
        }
    }
}

/// The hub inside: the base never moves, jobs can always be run again, what is shown is kept.
struct Inner(Arc<Mutex<Vec<String>>>, W);

impl Hub for Inner {
    fn ready(&mut self) -> Result<Vec<Pr>, String> { Ok(self.1.lock().unwrap().ready.clone()) }
    fn labelled_base(&mut self) -> Result<Vec<crate::core::Labelled>, String> {
        let mut w = self.1.lock().unwrap();
        w.listed += 1;
        Ok(w.ready.iter().map(|p| labelled(p, w.forks.contains(&p.number))).collect())
    }
    fn merge_holds(&mut self, prs: &[Pr], tested: Option<&str>) -> Result<Vec<crate::core::Hold>, String> {
        let mut w = self.1.lock().unwrap();
        w.marks.push(format!("merge_holds {} {tested:?}", prs.len()));
        if !w.mine {
            return Ok(Vec::new());
        }
        if let Some(n) = w.unread_hold {
            return Ok(prs.iter().filter(|p| p.number == n).map(|_| crate::core::Hold { number: n, why: "the checks of the tested commit could not be read from GitHub".into(), waiting: true, timed: false, unread: true }).collect());
        }
        Ok(vec![crate::core::Hold { number: 9, why: "inner".into(), waiting: true, timed: false, unread: false }])
    }
    fn sync_unread(&mut self, state: &mut crate::core::State, ready: Option<&[Pr]>, now: u64) {
        state.unread_pending.clear();
        self.1.lock().unwrap().marks.push(format!("sync_unread {} {now}", ready.is_some()));
    }
    fn stepping(&mut self, now: u64) { self.1.lock().unwrap().marks.push(format!("stepping {now}")); }
    fn clocks_forward(&mut self, by: u64) { self.1.lock().unwrap().marks.push(format!("clocks_forward {by}")); }
    fn stopped(&self) -> Option<String> { self.1.lock().unwrap().stop.then(|| "inner stop".to_string()) }
    fn skip_test_hold(&mut self, p: &Pr) -> Result<Option<String>, String> { Ok(self.1.lock().unwrap().mine.then(|| format!("inner skip {}", p.number))) }
    fn protections(&mut self, _: &mut crate::core::State, ready: &[Pr]) -> Vec<String> { if self.1.lock().unwrap().mine { vec![format!("inner protections {}", ready.len())] } else { Vec::new() } }
    fn protections_on(&self) -> bool { self.1.lock().unwrap().mine }
    fn base_branch(&self) -> String { "main".into() }
    fn queue_label(&self) -> String { "ready-to-merge".into() }
    fn fresh(&mut self, numbers: &[u64]) -> Result<Vec<crate::core::Labelled>, String> {
        let w = self.1.lock().unwrap();
        Ok(w.ready.iter().filter(|p| numbers.contains(&p.number)).map(|p| labelled(p, w.forks.contains(&p.number))).collect())
    }
    fn checks(&mut self, _: &str) -> Result<Verdict, String> { Ok(Verdict::Green) }
    fn runs(&mut self, _: &str) -> Result<Verdict, String> { Ok(self.1.lock().unwrap().verdict.unwrap_or(Verdict::Green)) }
    fn going(&mut self, _: &str) -> Result<bool, String> { Ok(false) }
    fn base_sha(&mut self) -> Result<String, String> { let b = self.1.lock().unwrap().base.clone(); Ok(if b.is_empty() { "base1".into() } else { b }) }
    fn tree(&mut self, _: &str) -> Result<String, String> { Ok("t".into()) }
    fn build(&mut self, _: &str, prs: &[Pr]) -> Result<(String, Vec<u64>), String> { Ok(("tip".into(), prs.iter().map(|p| p.number).collect())) }
    fn start_test(&mut self, _: &str, _: usize) -> Result<(), String> { if self.1.lock().unwrap().start_fails { Err("boom".into()) } else { Ok(()) } }
    fn fast_forward(&mut self, _: &str, _: crate::core::MoveToken) -> Result<bool, String> { Ok(true) }
    fn eject(&mut self, n: u64, why: &str) -> Result<(), String> { self.1.lock().unwrap().marks.push(format!("eject {n} {why}")); Ok(()) }
    fn retry(&mut self, _: &str) -> Result<bool, String> { Ok(!self.1.lock().unwrap().no_retry) }
    fn call_off(&mut self, _: &str) -> Result<(), String> { Ok(()) }
    fn show(&mut self, pr: u64, _: &str, text: &str) { self.0.lock().unwrap().push(format!("#{pr} {text}")); }
    // What the stacks ask of the hub: answered here in a way the defaults of `Hub` never would.
    fn carries_label(&mut self, pr: u64) -> Result<bool, String> { Ok(pr == 77) }
    fn layout(&mut self, prs: &[Pr]) -> Result<crate::core::Layout, String> {
        let mut l = crate::core::Layout::default();
        if prs.iter().any(|p| p.number == 777) {
            l.stranded.insert(9, crate::stacks::Move { from: "b9".into(), to: "main".into() });
        }
        Ok(l)
    }
    fn retarget(&mut self, _: u64, _: &crate::stacks::Move) -> Result<crate::core::Retarget, String> { Ok(crate::core::Retarget::Refused("inside".into())) }
    fn needs(&self) -> Vec<crate::core::stack::Need> { vec![crate::core::stack::Need { pr: Some(5), what: "inside".into(), fix: "fix".into() }] }
    fn checkpoint(&mut self, s: &crate::core::State) -> Result<(), String> { if s.refused.contains_key(&4242) { Err("kept inside".into()) } else { Ok(()) } }
}

fn labelled(p: &Pr, fork: bool) -> crate::core::Labelled {
    crate::core::Labelled { number: p.number, head: p.head_sha.clone(), base: "main".into(), fork, labels: vec!["ready-to-merge".into()], state: PrState::Open, ..Default::default() }
}

/// One pass as the loop makes it: the pass's read of the ready pull requests, then the step.
fn pass(state: &mut crate::core::State, hub: &mut dyn Hub, lim: &crate::core::Limits, now: u64) -> Result<crate::core::Did, String> {
    let ready = hub.ready()?;
    state.begin_pass();
    crate::core::step(state, hub, lim, now, &ready)
}

fn pats(i: &[&str]) -> Patterns {
    Patterns { include: i.iter().map(|s| s.to_string()).collect(), exclude: vec![] }
}

fn cfg() -> Scopes {
    let mut c = Scopes::default();
    c.files = Some([("api".to_string(), pats(&["api/**"])), ("web".to_string(), pats(&["web/**"]))].into());
    c.notes_ref = "ci-pool".into();
    c
}

struct Rig {
    w: W,
}

fn rig(c: &Scopes, base: &str) -> (Scoped, Rig) {
    let w: W = Default::default();
    (scoped(c, base, &w), Rig { w })
}

fn scoped(c: &Scopes, base: &str, w: &W) -> Scoped {
    let mut s = Scoped::new(Box::new(Inner(Default::default(), w.clone())), Box::new(Fake(w.clone())), "o/r".into(), base.into(), true, c).unwrap();
    s.recheck = Duration::ZERO;
    s
}

fn pr(n: u64) -> Pr {
    Pr { number: n, head_sha: format!("h{n}") }
}

/// A pull request's files, as GitHub pages them.
fn list(w: &W, n: u64, files: &[String]) {
    let mut w = w.lock().unwrap();
    for (i, page) in files.chunks(100).enumerate() {
        w.gets.push((format!("/repos/o/r/pulls/{n}/files?per_page=100&page={}", i + 1), 200, Value::Array(page.iter().map(|f| json!({"filename": f})).collect())));
    }
    if files.len() % 100 == 0 {
        w.gets.push((format!("/repos/o/r/pulls/{n}/files?per_page=100&page={}", files.len() / 100 + 1), 200, json!([])));
    }
    if !w.ready.iter().any(|p| p.number == n) {
        w.ready.push(pr(n));
    }
    w.gets.push((format!("/repos/o/r/commits/h{n}/check-runs"), 200, json!({"check_runs": []})));
}
fn named(prefix: &str, n: usize) -> Vec<String> {
    (0..n).map(|i| format!("{prefix}/f{i}.rs")).collect()
}
fn count(w: &W, what: &str) -> usize {
    w.lock().unwrap().calls.iter().filter(|c| c.contains(what)).count()
}
fn meta(prs: &[u64], scopes: &[&str]) -> Meta {
    let by: BTreeMap<u64, scopes::PrScopes> = prs.iter().map(|n| (*n, scopes::PrScopes { names: scopes.iter().map(|s| s.to_string()).collect(), ..Default::default() })).collect();
    Meta::of(prs, &by, "base1", &[])
}

#[test]
fn files_are_read_in_pages_of_a_hundred_and_five_pages_are_the_most() {
    let (mut s, r) = rig(&cfg(), "main");
    list(&r.w, 1, &named("api", 250));
    assert!(matches!(s.files(1), FilesRead::Full(f) if f.len() == 250));
    assert_eq!(count(&r.w, "pulls/1/files"), 3);
    list(&r.w, 2, &named("api", 499));
    assert!(matches!(s.files(2), FilesRead::Full(f) if f.len() == 499));
    list(&r.w, 4, &named("api", 500));
    assert_eq!(s.files(4), FilesRead::TooMany, "five full pages: whether there is more is not known, so it is not listed in full");
    list(&r.w, 3, &named("api", 520));
    assert_eq!(s.files(3), FilesRead::TooMany);
}

#[test]
fn a_pull_request_with_more_files_than_are_read_counts_as_touching_everything_and_says_so() {
    let (mut s, r) = rig(&cfg(), "main");
    let shown = Arc::new(Mutex::new(Vec::new()));
    s.inner = Box::new(Inner(shown.clone(), r.w.clone()));
    list(&r.w, 1, &named("api", 520));
    list(&r.w, 2, &["web/a.ts".to_string()]);
    let pic = s.scopes(&[pr(1), pr(2)]).unwrap();
    assert!(pic.by_pr[&1].barrier && pic.by_pr[&1].why.as_deref().unwrap().contains("500 files or more"), "{:?}", pic.by_pr[&1]);
    assert!(!pic.by_pr[&2].barrier && pic.by_pr[&2].names.contains("web"));
    assert!(shown.lock().unwrap().iter().any(|t| t.starts_with("#1 scopes: counts as touching everything")), "{:?}", shown.lock().unwrap());
    let m = Meta::of(&[1], &pic.by_pr, "b", &[]);
    assert!(m.all_scopes);
    assert!(s.described().iter().any(|l| l.starts_with("#1") && l.contains("barrier") && l.contains("500 files")));
}

#[test]
fn a_listing_that_fails_holds_that_pull_request_for_the_pass_and_never_the_queue() {
    let (mut s, r) = rig(&cfg(), "main");
    r.w.lock().unwrap().gets.push(("/repos/o/r/pulls/1/files".into(), 502, json!({"message": "Bad Gateway"})));
    list(&r.w, 2, &["web/a.ts".to_string()]);
    for _ in 0..2 {
        let pic = s.scopes(&[pr(1), pr(2)]).expect("one pull request's error is not the queue's");
        assert!(pic.by_pr[&1].waiting.as_deref().unwrap().contains("502"), "{:?}", pic.by_pr[&1]);
        assert!(!pic.by_pr[&2].barrier);
        assert!(!scopes::may_share_batch(&pic.by_pr[&1], &pic.by_pr[&2]));
    }
    // It keeps failing: it stops being on hold and counts as touching everything, alone.
    let pic = s.scopes(&[pr(1), pr(2)]).unwrap();
    assert!(pic.by_pr[&1].barrier && pic.by_pr[&1].waiting.is_none() && pic.by_pr[&1].why.as_deref().unwrap().contains("3 passes"), "{:?}", pic.by_pr[&1]);
    // And a listing that comes back clears the count.
    r.w.lock().unwrap().gets.push(("/repos/o/r/pulls/1/files?per_page=100&page=1".into(), 200, json!([{"filename": "api/x.rs"}])));
    let pic = s.scopes(&[pr(1), pr(2)]).unwrap();
    assert_eq!(pic.by_pr[&1].names.iter().collect::<Vec<_>>(), ["api"]);
}

#[test]
fn a_pull_requests_scopes_are_the_same_in_whichever_batch_it_is_considered() {
    let (mut s, r) = rig(&cfg(), "main");
    list(&r.w, 1, &["api/a.rs".to_string()]);
    list(&r.w, 2, &["web/a.ts".to_string()]);
    list(&r.w, 3, &["api/b.rs".to_string(), "web/b.ts".to_string()]);
    let one = s.scopes(&[pr(1), pr(2)]).unwrap().by_pr[&1].clone();
    let other = s.scopes(&[pr(1), pr(3)]).unwrap().by_pr[&1].clone();
    assert_eq!((one.names.len(), &one), (1, &other));
}

#[test]
fn a_pass_over_unchanged_pull_requests_asks_github_nothing() {
    let mut c = cfg();
    c.manual = true;
    let (mut s, r) = rig(&c, "main");
    s.recheck = Duration::from_secs(3600);
    list(&r.w, 1, &["api/a.rs".to_string()]);
    list(&r.w, 2, &["web/a.ts".to_string()]);
    let first = s.scopes(&[pr(1), pr(2)]).unwrap();
    assert!(first.by_pr[&1].waiting.is_some(), "manual: waiting for an upload");
    let after_first = r.w.lock().unwrap().calls.len();
    assert!(after_first > 0);
    for _ in 0..5 {
        assert_eq!(s.scopes(&[pr(1), pr(2)]).unwrap(), first);
    }
    assert_eq!(r.w.lock().unwrap().calls.len(), after_first, "five more passes, no request");
    // A new head commit is asked again; what the labelled set no longer holds is forgotten.
    r.w.lock().unwrap().ready = vec![Pr { number: 1, head_sha: "h1b".into() }];
    r.w.lock().unwrap().gets.push(("/repos/o/r/commits/h1b/check-runs".into(), 200, json!({"check_runs": []})));
    s.ready().unwrap();
    let _ = s.scopes(&[Pr { number: 1, head_sha: "h1b".into() }]).unwrap();
    assert!(r.w.lock().unwrap().calls.len() > after_first);
    assert!(s.known.keys().all(|k| k.0 == 1 && k.1 == "h1b"), "{:?}", s.known.keys().collect::<Vec<_>>());
    // Once the wait is over the upload is looked for again: two requests for each waiting pull request.
    s.recheck = Duration::ZERO;
    let before = r.w.lock().unwrap().calls.len();
    let _ = s.scopes(&[Pr { number: 1, head_sha: "h1b".into() }]).unwrap();
    assert_eq!(r.w.lock().unwrap().calls.len() - before, 2);
}

fn check_run(app: u64, summary: &str) -> Value {
    json!({"check_runs": [{"app": {"id": app}, "output": {"summary": summary}}]})
}

#[test]
fn where_the_upload_is_the_only_source_only_the_configured_apps_check_run_is_believed() {
    let mut c = Scopes::default();
    c.manual = true;
    c.manual_app_id = 7;
    let (mut s, r) = rig(&c, "main");
    r.w.lock().unwrap().gets.push(("/repos/o/r/commits/h1/check-runs".into(), 200, check_run(9, r#"{"scopes":["docs"]}"#)));
    r.w.lock().unwrap().gets.push(("/repos/o/r/contents/.ci-pool/scopes.json".into(), 200, json!({"content": bytes64(r#"{"scopes":["docs"]}"#)})));
    assert_eq!(s.upload("h1"), Ok(None), "another app's run, and the file in the head commit, are the author's");
    assert_eq!(count(&r.w, "contents/"), 0, "the file is not even read");
    r.w.lock().unwrap().gets.push(("/repos/o/r/commits/h1/check-runs".into(), 200, check_run(7, r#"{"scopes":["api"],"all_scopes":true,"head_sha":"someone-elses"}"#)));
    let u = s.upload("h1").unwrap().unwrap();
    assert_eq!((u.scopes, u.all_scopes), (vec!["api".to_string()], true), "the upload's own head sha is not used");
}

#[test]
fn beside_patterns_an_upload_only_adds_and_the_head_commits_file_counts() {
    let mut c = cfg();
    c.manual = true;
    let (mut s, r) = rig(&c, "main");
    r.w.lock().unwrap().gets.push(("/repos/o/r/contents/.ci-pool/scopes.json".into(), 200, json!({"content": bytes64(r#"{"scopes":["extra"],"all_scopes":false}"#)})));
    list(&r.w, 1, &["api/a.rs".to_string()]);
    let got = s.scopes(&[pr(1)]).unwrap().by_pr[&1].clone();
    assert_eq!(got.names.iter().cloned().collect::<Vec<_>>(), ["api", "extra"], "the patterns' scopes stay");
    assert!(!got.barrier && got.waiting.is_none());
}

#[test]
fn a_forks_pull_request_gets_no_upload_and_is_a_barrier_where_the_upload_is_the_only_source() {
    let mut only = Scopes::default();
    only.manual = true;
    only.manual_app_id = 7;
    let (mut s, r) = rig(&only, "main");
    r.w.lock().unwrap().forks.insert(1);
    r.w.lock().unwrap().ready = vec![pr(1)];
    r.w.lock().unwrap().gets.push(("/repos/o/r/pulls/1/files".into(), 200, json!([{"filename": "a"}])));
    r.w.lock().unwrap().gets.push(("/repos/o/r/commits/h1/check-runs".into(), 200, check_run(7, r#"{"scopes":["docs"]}"#)));
    let got = s.scopes(&[pr(1)]).unwrap().by_pr[&1].clone();
    assert!(got.barrier && got.waiting.is_none() && got.names.is_empty(), "{got:?}");
    assert_eq!(count(&r.w, "check-runs"), 0, "no upload is read for a fork");
    // With patterns beside it the fork has its pattern scopes and nothing to wait for.
    let mut c = cfg();
    c.manual = true;
    let (mut s, r) = rig(&c, "main");
    list(&r.w, 1, &["api/a.rs".to_string()]);
    r.w.lock().unwrap().forks.insert(1);
    r.w.lock().unwrap().ready = vec![pr(1)];
    let got = s.scopes(&[pr(1)]).unwrap().by_pr[&1].clone();
    assert!(!got.barrier && got.waiting.is_none() && got.names.contains("api"));
}

#[test]
fn a_note_is_added_to_the_ref_of_its_queue_and_read_back() {
    let (mut s, r) = rig(&cfg(), "main");
    s.write_note("tipA", &meta(&[1], &["api"])).unwrap();
    s.write_note("tipB", &meta(&[2], &["web"])).unwrap();
    assert!(r.w.lock().unwrap().refs.contains_key("refs/notes/ci-pool/main"));
    assert_eq!(s.read_note("tipA").unwrap().scopes, ["api"]);
    assert_eq!(s.read_note("tipB").unwrap().scopes, ["web"], "the second note did not replace the first");
    assert!(s.read_note("tipC").is_none());
    assert_eq!(count(&r.w, "\"force\""), 0);
}

#[test]
fn a_ref_another_writer_moved_is_read_again_not_forced() {
    let (mut s, r) = rig(&cfg(), "main");
    s.write_note("tipA", &meta(&[1], &["api"])).unwrap();
    r.w.lock().unwrap().race = true;
    s.write_note("tipB", &meta(&[2], &["web"])).unwrap();
    let w = r.w.lock().unwrap();
    let c = w.refs["refs/notes/ci-pool/main"].clone();
    let t = w.commit_tree(&c);
    assert!(t.contains_key("tipA") && t.contains_key("tipB") && t.contains_key("competitor"), "{:?}", t.keys());
    assert_eq!(w.calls.iter().filter(|c| c.starts_with("PATCH")).count(), 2, "refused once, done on the second try");
}

#[test]
fn two_queues_of_one_repository_keep_their_own_notes_and_a_tidy_removes_only_its_own() {
    let w: W = Default::default();
    let (mut main, mut rel) = (scoped(&cfg(), "main", &w), scoped(&cfg(), "release/1", &w));
    main.write_note("tipM", &meta(&[1], &["api"])).unwrap();
    rel.write_note("tipR", &meta(&[2], &["web"])).unwrap();
    assert!(w.lock().unwrap().refs.contains_key("refs/notes/ci-pool/main") && w.lock().unwrap().refs.contains_key("refs/notes/ci-pool/release/1"));
    assert!(main.read_note("tipR").is_none() && rel.read_note("tipM").is_none());
    main.tidy().unwrap();
    assert!(!w.lock().unwrap().refs.contains_key("refs/notes/ci-pool/main"));
    assert_eq!(rel.read_note("tipR").unwrap().scopes, ["web"], "the other queue's notes are still there");
}

#[test]
fn a_dry_run_reads_but_writes_nothing() {
    let w: W = Default::default();
    let mut s = Scoped::new(Box::new(Inner(Default::default(), w.clone())), Box::new(Fake(w.clone())), "o/r".into(), "main".into(), false, &cfg()).unwrap();
    s.publish("tip", &meta(&[1], &["api"]));
    s.tidy().unwrap();
    assert!(w.lock().unwrap().calls.is_empty());
}

#[test]
fn after_a_restart_a_rerun_rewrites_the_note_from_the_one_that_was_written() {
    let w: W = Default::default();
    let mut first = scoped(&cfg(), "main", &w);
    first.publish("tip", &meta(&[1], &["api"]));
    assert!(first.retry("tip").unwrap());
    assert_eq!(first.read_note("tip").unwrap().previous_check_retries.len(), 1);
    // The queue restarts: nothing is remembered, the note is.
    let mut second = scoped(&cfg(), "main", &w);
    assert!(second.retry("tip").unwrap());
    let m = second.read_note("tip").unwrap();
    assert_eq!(m.previous_check_retries, [scopes::Retry { attempt: 1 }, scopes::Retry { attempt: 2 }]);
}

#[test]
fn github_base64_with_its_newlines_is_read_back() {
    assert_eq!(unbase64("eyJz\nY29wZXMiOltd\nfQ==\n").as_deref(), Some(r#"{"scopes":[]}"#));
    assert_eq!(unbase64("!!!"), None);
    assert_eq!(unbase64(&bytes64("hello, notes")).as_deref(), Some("hello, notes"));
    assert_eq!(Path::lit("/x").query("check_name", "ci-pool scopes").as_str(), "/x?check_name=ci-pool%20scopes");
}

fn lim() -> crate::core::Limits {
    crate::core::Limits { batch_max: 2, timeout_secs: 0, no_ci_secs: 0, skip_identical: false, reuse_red: false, retries: 0, backoff: crate::core::Backoff::TODAY, reset_on_external_merge: true, told: 25, rules: Vec::new(), max_interruptions: 2, plan: Default::default() }
}

/// Requests that read what a pull request touches (not notes, not statuses).
fn reads(w: &W) -> usize {
    w.lock().unwrap().calls.iter().filter(|c| c.contains("/pulls/") || c.contains("/check-runs") || c.contains(".ci-pool/scopes.json")).count()
}

/// The most one request that reads a pull request was made: a pull request is read once for each
/// head commit, whatever the queue asks.
fn most_asked_twice(w: &W) -> usize {
    let mut seen: HashMap<String, usize> = HashMap::new();
    for c in w.lock().unwrap().calls.iter().filter(|c| c.contains("/pulls/") || c.contains("/check-runs") || c.contains(".ci-pool/scopes.json")) {
        *seen.entry(c.clone()).or_default() += 1;
    }
    seen.values().copied().max().unwrap_or(0)
}

#[test]
fn the_queues_own_passes_read_the_pull_requests_they_look_at_once_and_nothing_after() {
    use crate::core::{PICK_LOOK, PICK_ROTATE};
    let (look, rotate) = (PICK_LOOK as u64, PICK_ROTATE as u64);
    for (manual, per_pr) in [(0, 1), (1, 3), (2, 1)] {
        for n in [10u64, 100, 1000] {
            let mut c = cfg();
            c.manual = manual > 0;
            if manual == 2 {
                // The upload is the only source: no patterns, so no listing of files.
                c.files = None;
                c.manual_app_id = 7;
            }
            let (mut s, r) = rig(&c, "main");
            s.recheck = Duration::from_secs(3600);
            let prs: Vec<Pr> = (1..=n).map(pr).collect();
            for p in &prs {
                list(&r.w, p.number, &["api/a.rs".to_string()]);
            }
            r.w.lock().unwrap().ready = prs.clone();
            let mut state = crate::core::State::default();
            // pick reads the pull requests it looks at, not every labelled one (a pass is bounded
            // whatever is queued); start asks about the batch it picked: that must be the memo.
            let d = pass(&mut state, &mut s, &lim(), 0).unwrap();
            assert!(matches!(d, crate::core::Did::Started(_)) || manual > 0, "{d:?}");
            let first = reads(&r.w) as u64;
            assert_eq!(first, n.min(look) * per_pr, "first pass (pick, then start), {n} labelled, manual={manual}");
            eprintln!("requests: {n} labelled, source {manual}: first pass {first}, notes {}", r.w.lock().unwrap().calls.len() - first as usize);
            // Lookups of a few of those, as the queue makes them: nothing is read again. Passes in
            // which a batch starts look at the same pull requests; passes in which none can (they
            // wait for an upload) go on in the rotation, `PICK_ROTATE` more pull requests a pass,
            // each read once.
            s.scopes(&prs[..2]).unwrap();
            assert_eq!(reads(&r.w) as u64, first, "a lookup of known pull requests, {n} labelled, manual={manual}");
            for _ in 0..3 {
                state.cur = None;
                let _ = pass(&mut state, &mut s, &lim(), 0);
            }
            let grown = reads(&r.w) as u64;
            if manual == 0 {
                assert_eq!(grown, first, "unchanged passes over {n} labelled");
            }
            assert!(grown >= first && grown <= (n * per_pr).min(first + 3 * rotate * per_pr), "unchanged passes over {n} labelled, manual={manual}: {first} -> {grown}");
            // Every landing moves the base: that is not a reason to read anything again.
            for b in ["base2", "base3"] {
                r.w.lock().unwrap().base = b.into();
                state.cur = None;
                let _ = pass(&mut state, &mut s, &lim(), 0);
            }
            let moved = reads(&r.w) as u64;
            if manual == 0 {
                assert_eq!(moved, first, "passes after the base moved, {n} labelled");
            }
            assert!(moved >= grown && moved <= (n * per_pr).min(grown + 2 * rotate * per_pr), "passes after the base moved, {n} labelled, manual={manual}: {grown} -> {moved}");
            assert!(r.w.lock().unwrap().calls.iter().all(|c| c.contains("/pulls/") || c.contains("/contents/") || c.contains("/check-runs") || c.contains("/git/")), "nothing lists the open pull requests");
            assert_eq!(most_asked_twice(&r.w), 1, "no pull request was read twice at one head commit, {n} labelled, manual={manual}");
            // One pull request is pushed to: only that one is read again, at its new head.
            {
                let mut w = r.w.lock().unwrap();
                w.gets.push(("/repos/o/r/commits/h1b/check-runs".into(), 200, json!({"check_runs": []})));
                w.ready[0] = Pr { number: 1, head_sha: "h1b".into() };
            }
            state.cur = None;
            let _ = pass(&mut state, &mut s, &lim(), 0);
            let pushed = reads(&r.w) as u64;
            if manual == 0 {
                assert_eq!(pushed, moved + per_pr, "a new head of one pull request costs one pull request's reads, {n} labelled");
            }
            assert!(pushed >= moved + per_pr, "a new head of one pull request costs its reads, {n} labelled, manual={manual}: {moved} -> {pushed}");
            eprintln!("requests: {n} labelled, source {manual}: a new head {per_pr}, a base move 0");
            // The memo follows the labelled set the queue was handed, nothing else.
            r.w.lock().unwrap().ready = prs[1..6].to_vec();
            s.ready().unwrap();
            assert_eq!(s.known.len(), 5);
        }
    }
}

#[test]
fn a_lookup_of_some_pull_requests_forgets_none_of_the_others() {
    let (mut s, r) = rig(&cfg(), "main");
    let prs: Vec<Pr> = (1..=10).map(pr).collect();
    for p in &prs {
        list(&r.w, p.number, &["api/a.rs".to_string()]);
    }
    s.scopes(&prs).unwrap();
    s.scopes(&prs[..2]).unwrap();
    s.scopes(&prs).unwrap();
    assert_eq!(reads(&r.w), 10, "ten pull requests, ten reads, however the queue asks");
}

#[test]
fn an_answer_that_is_not_an_answer_is_never_remembered_and_never_read_as_no() {
    let mut c = cfg();
    c.manual = true;
    let (mut s, r) = rig(&c, "main");
    list(&r.w, 1, &["api/a.rs".to_string()]);
    // The pass's list does not hold it (gone from the label meanwhile): not a pull request to believe, and not remembered.
    r.w.lock().unwrap().ready.clear();
    let got = s.scopes(&[pr(1)]).unwrap().by_pr[&1].clone();
    assert!(got.waiting.as_deref().unwrap().contains("not in the pass's list"), "{got:?}");
    assert!(s.known.is_empty(), "nothing is memoised from a failed read");
    r.w.lock().unwrap().ready = vec![pr(1)];
    r.w.lock().unwrap().gets.push(("/repos/o/r/contents/.ci-pool/scopes.json".into(), 200, json!({"content": bytes64(r#"{"scopes":["extra"]}"#)})));
    let got = s.scopes(&[pr(1)]).unwrap().by_pr[&1].clone();
    assert_eq!(got.names.iter().cloned().collect::<Vec<_>>(), ["api", "extra"], "its upload counts: it was never a fork");
    assert!(!s.known[&(1, "h1".to_string())].fork);
    // The upload's own reads fail too: a 500 is not "no upload", and not a barrier at once either.
    let (mut s, r) = rig(&c, "main");
    list(&r.w, 1, &["api/a.rs".to_string()]);
    r.w.lock().unwrap().gets.push(("/repos/o/r/commits/h1/check-runs".into(), 503, json!({})));
    let got = s.scopes(&[pr(1)]).unwrap().by_pr[&1].clone();
    assert!(got.waiting.is_some() && !got.barrier && s.known.is_empty(), "{got:?}");
    assert!(s.upload("h1").is_err());
}

#[test]
fn where_both_sources_are_read_the_file_and_the_check_run_are_added_together() {
    let mut c = cfg();
    c.manual = true;
    let (mut s, r) = rig(&c, "main");
    r.w.lock().unwrap().gets.push(("/repos/o/r/contents/.ci-pool/scopes.json".into(), 200, json!({"content": bytes64(r#"{"scopes":["from-file"]}"#)})));
    r.w.lock().unwrap().gets.push(("/repos/o/r/commits/h1/check-runs".into(), 200, check_run(9, r#"{"scopes":["from-run"],"all_scopes":true}"#)));
    let u = s.upload("h1").unwrap().unwrap();
    assert_eq!((u.scopes, u.all_scopes), (vec!["from-file".to_string(), "from-run".to_string()], true));
    // An unreadable file does not hide the check run's upload.
    r.w.lock().unwrap().gets.push(("/repos/o/r/contents/.ci-pool/scopes.json".into(), 200, json!({"content": bytes64("{not json")})));
    let u = s.upload("h1").unwrap().unwrap();
    assert_eq!((u.scopes, u.all_scopes), (vec!["from-run".to_string()], true));
}

#[test]
fn the_wait_between_two_asks_doubles_up_to_an_hour_and_nothing_is_asked_inside_it() {
    let m = Duration::from_secs(60);
    assert_eq!([1, 2, 3, 4].map(|n| backoff(m, n).as_secs()), [60, 120, 240, 480]);
    assert_eq!((backoff(m, 7).as_secs(), backoff(m, 60).as_secs(), backoff(Duration::ZERO, 9).as_secs()), (3600, 3600, 0));
    let (mut s, r) = rig(&cfg(), "main");
    s.recheck = m;
    r.w.lock().unwrap().gets.push(("/repos/o/r/pulls/1/files".into(), 502, json!({"message": "Bad Gateway"})));
    s.scopes(&[pr(1)]).unwrap();
    let after_one = count(&r.w, "pulls/1/files");
    for _ in 0..20 {
        assert!(s.scopes(&[pr(1)]).unwrap().by_pr[&1].waiting.is_some());
    }
    assert_eq!(count(&r.w, "pulls/1/files"), after_one, "a failing pull request is not asked again inside its wait");
    // Time passes: asked again, and the wait is longer.
    let key = (1u64, "h1".to_string());
    s.held.get_mut(&key).unwrap().next = Instant::now();
    s.scopes(&[pr(1)]).unwrap();
    assert_eq!(count(&r.w, "pulls/1/files"), after_one + 1);
    assert!(s.held[&key].next > Instant::now() + Duration::from_secs(100), "the second wait is two minutes");
    // After the third failure it is a barrier, and it is still asked again, never given up on.
    s.held.get_mut(&key).unwrap().next = Instant::now();
    let b = s.scopes(&[pr(1)]).unwrap().by_pr[&1].clone();
    assert!(b.barrier);
    s.held.get_mut(&key).unwrap().next = Instant::now();
    s.scopes(&[pr(1)]).unwrap();
    assert_eq!(count(&r.w, "pulls/1/files"), after_one + 3, "a barrier because of failures is retried too");
    // And an answer clears it all.
    r.w.lock().unwrap().gets.push(("/repos/o/r/pulls/1/files?per_page=100&page=1".into(), 200, json!([{"filename": "web/x.ts"}])));
    s.held.get_mut(&key).unwrap().next = Instant::now();
    let ok = s.scopes(&[pr(1)]).unwrap().by_pr[&1].clone();
    assert!(!ok.barrier && ok.names.contains("web") && s.held.is_empty());
}

#[test]
fn a_pull_request_waiting_for_an_upload_is_asked_less_and_less_and_then_runs_everything() {
    let mut c = cfg();
    c.manual = true;
    c.manual_wait_secs = 0;
    let (mut s, r) = rig(&c, "main");
    let shown = Arc::new(Mutex::new(Vec::new()));
    s.inner = Box::new(Inner(shown.clone(), r.w.clone()));
    s.recheck = Duration::from_secs(3600);
    list(&r.w, 1, &["api/a.rs".to_string()]);
    let first = s.scopes(&[pr(1)]).unwrap().by_pr[&1].clone();
    assert!(first.waiting.is_some());
    assert!(shown.lock().unwrap().iter().any(|t| t.starts_with("#1") && t.contains("waiting for the upload")), "{:?}", shown.lock().unwrap());
    let key = (1u64, "h1".to_string());
    // Inside the wait it is not asked about; the interval doubles each time.
    let calls = r.w.lock().unwrap().calls.len();
    s.scopes(&[pr(1)]).unwrap();
    assert_eq!(r.w.lock().unwrap().calls.len(), calls);
    s.known.get_mut(&key).unwrap().at = Instant::now() - Duration::from_secs(3601);
    // The wait (0s here) is over: it counts as touching everything and says so.
    let done = s.scopes(&[pr(1)]).unwrap().by_pr[&1].clone();
    assert!(done.barrier && done.waiting.is_none() && done.why.as_deref().unwrap().contains("no upload of scopes"), "{done:?}");
    assert!(shown.lock().unwrap().iter().any(|t| t.starts_with("#1 scopes: counts as touching everything")), "{:?}", shown.lock().unwrap());
    let calls = r.w.lock().unwrap().calls.len();
    for _ in 0..3 {
        s.scopes(&[pr(1)]).unwrap();
    }
    assert_eq!(r.w.lock().unwrap().calls.len(), calls, "a barrier is final for that head commit");
}

/// A queue with `n` pull requests ready, one batch started and its note written.
fn started(n: u64) -> (Scoped, Rig, crate::core::State) {
    let (mut s, r) = rig(&cfg(), "main");
    let prs: Vec<Pr> = (1..=n).map(pr).collect();
    for p in &prs {
        list(&r.w, p.number, &["api/a.rs".to_string()]);
    }
    r.w.lock().unwrap().ready = prs;
    let mut state = crate::core::State::default();
    let d = pass(&mut state, &mut s, &lim(), 0).unwrap();
    assert!(matches!(d, crate::core::Did::Started(_)), "{d:?}");
    assert!(s.read_note("tip").is_some(), "the batch is told to CI");
    (s, r, state)
}

#[test]
fn whichever_way_a_batch_ends_through_the_queues_step_its_note_goes() {
    use crate::core::Did;
    let cases: Vec<(&str, u64, Box<dyn Fn(&mut World)>, u64, Box<dyn Fn(&Did) -> bool>)> = vec![
        ("red", 2, Box::new(|w| { w.verdict = Some(Verdict::Red); w.no_retry = true }), 0, Box::new(|d| matches!(d, Did::Split(..)))),
        ("timeout", 2, Box::new(|w| w.verdict = Some(Verdict::Pending)), 100, Box::new(|d| matches!(d, Did::Split(..)))),
        ("cancel", 2, Box::new(|w| { w.verdict = Some(Verdict::Interrupted); w.no_retry = true }), 0, Box::new(|d| matches!(d, Did::Split(..)))),
        ("eject", 1, Box::new(|w| { w.verdict = Some(Verdict::Red); w.no_retry = true }), 0, Box::new(|d| matches!(d, Did::Ejected(..)))),
        ("called off", 2, Box::new(|w| w.ready.truncate(1)), 0, Box::new(|d| matches!(d, Did::CalledOff(..)))),
        ("base moved", 2, Box::new(|w| w.base = "base9".into()), 0, Box::new(|d| matches!(d, Did::Rebuild(..)))),
        ("landed", 2, Box::new(|_| {}), 0, Box::new(|d| !matches!(d, Did::Waiting(_)))),
    ];
    for (name, n, change, now, expect) in cases {
        let (mut s, r, mut state) = started(n);
        change(&mut r.w.lock().unwrap());
        let mut l = lim();
        l.timeout_secs = if now > 0 { 10 } else { 0 };
        let d = pass(&mut state, &mut s, &l, now).unwrap();
        assert!(expect(&d), "{name}: {d:?}");
        assert!(s.read_note("tip").is_none(), "{name}: the batch ended ({d:?}) and its note is still there");
    }
}

#[test]
fn a_removal_nobody_answered_is_owed_and_done_at_the_next_chance_and_the_list_is_bounded() {
    let (mut s, r) = rig(&cfg(), "main");
    s.publish("tipA", &meta(&[1], &["api"]));
    r.w.lock().unwrap().flaky_notes = true;
    s.ended("tipA");
    assert_eq!(s.owed, ["tipA"], "GitHub did not say: the note is not taken for gone");
    r.w.lock().unwrap().flaky_notes = false;
    assert!(s.read_note("tipA").is_some());
    s.publish("tipB", &meta(&[2], &["web"]));
    assert!(s.owed.is_empty() && s.read_note("tipA").is_none() && s.read_note("tipB").is_some());
    r.w.lock().unwrap().flaky_notes = true;
    for i in 0..300 {
        s.ended(&format!("x{i}"));
    }
    assert!(s.owed.len() <= OWED_MAX);
}

#[test]
fn a_note_that_cannot_be_read_is_not_a_note_that_is_not_there() {
    let (mut s, r) = rig(&cfg(), "main");
    s.publish("tip", &meta(&[1], &["api"]));
    assert!(s.retry("tip").unwrap());
    assert_eq!(s.read_note("tip").unwrap().previous_check_retries.len(), 1);
    let mut after_restart = scoped(&cfg(), "main", &r.w);
    r.w.lock().unwrap().flaky_notes = true;
    assert!(after_restart.retry("tip").unwrap());
    assert!(after_restart.read_note_checked("tip").is_err() && !after_restart.told.contains_key("tip"), "the count is not started again from nothing");
    r.w.lock().unwrap().flaky_notes = false;
    assert!(after_restart.retry("tip").unwrap());
    assert_eq!(after_restart.read_note("tip").unwrap().previous_check_retries.len(), 2, "attempts 1 and 2");
}

#[test]
fn the_contents_file_failing_is_an_error_not_no_upload() {
    let mut c = cfg();
    c.manual = true;
    let (mut s, r) = rig(&c, "main");
    r.w.lock().unwrap().gets.push(("/repos/o/r/commits/h1/check-runs".into(), 200, json!({"check_runs": []})));
    assert_eq!(s.upload("h1"), Ok(None));
    r.w.lock().unwrap().gets.push(("/repos/o/r/contents/.ci-pool/scopes.json".into(), 502, json!({"message": "Bad Gateway"})));
    assert!(s.upload("h1").unwrap_err().contains("502"));
}

#[test]
fn the_wait_for_an_upload_ends_although_the_base_keeps_moving() {
    let mut c = cfg();
    c.manual = true;
    c.manual_wait_secs = 0;
    let (mut s, r) = rig(&c, "main");
    s.recheck = Duration::ZERO;
    list(&r.w, 1, &["api/a.rs".to_string()]);
    r.w.lock().unwrap().ready = vec![pr(1)];
    let mut state = crate::core::State::default();
    for i in 0..4 {
        r.w.lock().unwrap().base = format!("base{i}");
        let _ = pass(&mut state, &mut s, &lim(), 0);
    }
    let said = s.described();
    assert!(said.iter().any(|l| l.starts_with("#1") && l.contains("barrier") && l.contains("no upload of scopes")), "{said:?}");
}

#[test]
fn a_batch_that_ends_takes_its_note_with_it_so_the_ref_does_not_grow() {
    let (mut s, r) = rig(&cfg(), "main");
    for i in 0..30 {
        let tip = format!("tip{i}");
        s.publish(&tip, &meta(&[i], &["api"]));
        assert!(s.read_note(&tip).is_some());
        s.ended(&tip);
        assert!(s.read_note(&tip).is_none(), "{tip} ended");
    }
    let w = r.w.lock().unwrap();
    let c = w.refs["refs/notes/ci-pool/main"].clone();
    assert!(w.commit_tree(&c).is_empty(), "{:?}", w.commit_tree(&c).keys());
    // A batch still under test keeps its note.
    drop(w);
    s.publish("live", &meta(&[1], &["api"]));
    s.publish("gone", &meta(&[2], &["web"]));
    s.ended("gone");
    assert!(s.read_note("live").is_some() && s.read_note("gone").is_none());
}

#[test]
fn the_sixty_fifth_commit_in_flight_still_has_its_note_to_be_read_back_on_a_rerun() {
    let (mut s, _r) = rig(&cfg(), "main");
    for i in 0..=TOLD_MAX {
        s.publish(&format!("tip{i}"), &meta(&[1], &["api"]));
    }
    assert!(s.told.len() <= TOLD_MAX && !s.told.contains_key("tip0"), "the first one is no longer remembered");
    assert!(s.retry("tip0").unwrap());
    assert_eq!(s.read_note("tip0").unwrap().previous_check_retries, [scopes::Retry { attempt: 1 }], "read back from its note, not lost");
}

#[test]
fn what_was_told_is_bounded() {
    let (mut s, _r) = rig(&cfg(), "main");
    for i in 0..500 {
        s.publish(&format!("tip{i}"), &meta(&[1], &["api"]));
    }
    assert!(s.told.len() <= TOLD_MAX);
}

#[test]
fn when_the_owed_list_is_full_it_is_tried_before_the_oldest_is_dropped() {
    let (mut s, r) = rig(&cfg(), "main");
    for i in 0..OWED_MAX {
        s.publish(&format!("x{i}"), &meta(&[1], &["api"]));
    }
    r.w.lock().unwrap().flaky_notes = true;
    for i in 0..OWED_MAX {
        s.ended(&format!("x{i}"));
    }
    assert_eq!(s.owed.len(), OWED_MAX);
    // GitHub is back; one more batch ends with the list full: the oldest is settled, not evicted unread.
    r.w.lock().unwrap().flaky_notes = false;
    s.publish("late", &meta(&[2], &["web"]));
    s.ended("late");
    assert!(s.owed.is_empty(), "{:?}", s.owed);
    for i in 0..OWED_MAX {
        assert!(s.read_note(&format!("x{i}")).is_none(), "x{i} was left behind");
    }
    // Still down: the newest are kept, and it is said once.
    r.w.lock().unwrap().flaky_notes = true;
    for i in 0..(OWED_MAX + 5) {
        s.ended(&format!("y{i}"));
    }
    assert_eq!((s.owed.len(), s.owed.last().map(String::as_str)), (OWED_MAX, Some("y68")));
    assert!(s.note().unwrap().contains("64 removals are owed") && s.owed_said);
}

#[test]
fn what_is_owed_is_kept_in_the_queues_state_over_a_restart() {
    let (mut s, r, mut state) = started(2);
    r.w.lock().unwrap().flaky_notes = true;
    r.w.lock().unwrap().verdict = Some(Verdict::Red);
    r.w.lock().unwrap().no_retry = true;
    pass(&mut state, &mut s, &lim(), 0).unwrap();
    assert_eq!(state.owed, ["tip"], "saved with the rest of the state");
    let saved = serde_json::to_string(&state).unwrap();
    // A new process: a hub that knows nothing, the state read back.
    let mut fresh = scoped(&cfg(), "main", &r.w);
    let mut state: crate::core::State = serde_json::from_str(&saved).unwrap();
    {
        let w = r.w.lock().unwrap();
        let c = w.refs["refs/notes/ci-pool/main"].clone();
        assert!(w.commit_tree(&c).contains_key("tip"), "still there: GitHub did not answer");
    }
    {
        let mut w = r.w.lock().unwrap();
        w.flaky_notes = false;
        w.verdict = None;
        w.ready.clear();
    }
    let _ = pass(&mut state, &mut fresh, &lim(), 0);
    assert!(fresh.read_note("tip").is_none(), "the removal was done after the restart");
    assert!(state.owed.is_empty());
}

#[test]
fn a_test_that_could_not_be_started_leaves_no_note_behind() {
    let (mut s, r) = rig(&cfg(), "main");
    let prs: Vec<Pr> = (1..=2).map(pr).collect();
    for p in &prs {
        list(&r.w, p.number, &["api/a.rs".to_string()]);
    }
    r.w.lock().unwrap().ready = prs;
    r.w.lock().unwrap().start_fails = true;
    let mut state = crate::core::State::default();
    assert!(pass(&mut state, &mut s, &lim(), 0).is_err());
    assert!(state.cur.is_none() && s.read_note("tip").is_none(), "published, then the start failed: the note is removed");
    // And if GitHub does not answer then, it is owed.
    r.w.lock().unwrap().flaky_notes = true;
    assert!(pass(&mut state, &mut s, &lim(), 0).is_err());
    assert_eq!(state.owed, ["tip"]);
}

#[test]
fn only_the_last_few_trees_are_kept() {
    let mut c = Vec::new();
    for i in 0..30 {
        remember_tree(&mut c, ("o/r".into(), format!("sha{i}")), vec![format!("f{i}")]);
    }
    assert_eq!(c.len(), TREES_MAX);
    assert_eq!(c[0].0.1, "sha22");
    remember_tree(&mut c, ("o/r".into(), "sha29".into()), vec![]);
    assert_eq!(c.len(), TREES_MAX, "a tree met again is not kept twice");
}

/// What may share a batch is read from the scopes and from nothing else: the shape a pull request has is
/// the picture the scopes hold for it, so the batches' independence and the note CI reads cannot disagree.
#[test]
fn what_may_share_a_batch_is_the_one_picture_of_the_scopes_and_is_read_once() {
    let (mut s, r) = rig(&cfg(), "main");
    list(&r.w, 1, &["api/a.rs".to_string()]);
    list(&r.w, 2, &["web/a.ts".to_string()]);
    list(&r.w, 3, &["api/b.rs".to_string(), "web/b.ts".to_string()]);
    let prs = [pr(1), pr(2), pr(3)];
    let shapes = s.shape(&prs).unwrap();
    let picture = s.scopes(&prs).unwrap();
    assert_eq!(shapes, crate::core::shape::of_picture(&picture));
    assert_eq!(shapes[&1].names().into_iter().collect::<Vec<_>>(), ["api"]);
    assert_eq!(shapes[&3].names().into_iter().collect::<Vec<_>>(), ["api", "web"]);
    assert!(!shapes[&1].barrier && !shapes[&2].barrier);
    assert_eq!(count(&r.w, "pulls/1/files"), 1, "the files of a pull request are read once, whoever asks");
}

/// A wrapper hub answers every method of the hub it wraps: the ones that decide what may land, what
/// the rate limit holds back and what the blind clocks move would otherwise fall back to the trait's
/// "nothing" for every queue that has scope rules or a notes ref.
#[test]
fn a_scoped_hub_answers_what_the_hub_inside_answers_to_every_method_of_the_requirements_and_the_clocks() {
    use crate::core::Hold;
    let (mut s, r) = rig(&cfg(), "main");
    r.w.lock().unwrap().mine = true;
    r.w.lock().unwrap().stop = true;
    assert_eq!(s.merge_holds(&[pr(1)], Some("tip")).unwrap(), vec![Hold { number: 9, why: "inner".into(), waiting: true, timed: false, unread: false }]);
    assert_eq!(s.skip_test_hold(&pr(4)).unwrap().as_deref(), Some("inner skip 4"));
    assert_eq!(s.stopped().as_deref(), Some("inner stop"));
    assert!(s.protections_on());
    let mut st = crate::core::State::default();
    assert_eq!(s.protections(&mut st, &[pr(1), pr(2)]), vec!["inner protections 2".to_string()]);
    st.unread_pending.insert(3, crate::core::UnreadPending { head: "h".into(), tip: None, since: 1 });
    s.sync_unread(&mut st, None, 55);
    assert!(st.unread_pending.is_empty(), "the unread pruning of the hub inside ran");
    s.stepping(70);
    s.clocks_forward(12);
    let marks = r.w.lock().unwrap().marks.clone();
    assert_eq!(marks, vec!["merge_holds 1 Some(\"tip\")", "sync_unread false 55", "stepping 70", "clocks_forward 12"]);
}

/// The same for every method of the trait, by name: a method added to `Hub` that `Scoped` does not
/// write falls back to its default for such queues.
#[test]
fn scoped_writes_every_method_of_the_hub_trait() {
    let src = |p: &str| std::fs::read_to_string(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src").join(p)).unwrap().replace("\r\n", "\n");
    let core = src("core/hub.rs");
    let trait_text = &core[core.find("pub trait Hub").unwrap()..];
    let trait_text = &trait_text[..trait_text.find("\n}\n").unwrap()];
    let wrapper = src("gh/scoped.rs");
    let imp = &wrapper[wrapper.find("impl Hub for Scoped").unwrap()..];
    let imp = &imp[..imp.find("\n}\n").unwrap()];
    let names = |t: &str| -> Vec<String> { t.lines().filter_map(|l| l.strip_prefix("    fn ").map(|r| r.split(|c: char| !(c.is_alphanumeric() || c == '_')).next().unwrap().to_string())).collect() };
    let have = names(imp);
    let missing: Vec<String> = names(trait_text).into_iter().filter(|n| !have.contains(n)).collect();
    assert!(missing.is_empty(), "`impl Hub for Scoped` must write {missing:?}: forward them to `self.inner`");
}

/// What a member that left a batch for something that could not be read costs is counted in the
/// state by the queue's own step; through a wrapper hub the same hold reaches it, so the third time
/// takes the member out.
#[test]
fn through_a_scoped_hub_a_member_whose_checks_cannot_be_read_still_leaves_the_queue_the_third_time() {
    use crate::core::Did;
    let (mut s, r, mut state) = started(2);
    {
        let mut w = r.w.lock().unwrap();
        w.mine = true;
        w.unread_hold = Some(2);
    }
    let timed = crate::core::Limits { timeout_secs: 100, ..lim() };
    let mut leaves = 0;
    for t in 1..2000u64 {
        if r.w.lock().unwrap().marks.iter().any(|m| m.starts_with("eject 2 ")) {
            break;
        }
        // As the queue's pass does: the hub inside sees what the list says before the step.
        let ready = s.ready().unwrap();
        s.sync_unread(&mut state, Some(&ready), t * 600);
        if let Ok(Did::CalledOff(_, gone)) = pass(&mut state, &mut s, &timed, t * 600) {
            if gone == vec![2] {
                leaves += 1;
            }
        }
    }
    let marks = r.w.lock().unwrap().marks.clone();
    let tail = &marks[marks.len().saturating_sub(6)..];
    assert_eq!(leaves, 3, "{tail:?}");
    assert!(marks.iter().any(|m| m.starts_with("eject 2 ") && m.contains("3 times")), "{tail:?}");
}

/// `Scoped` stands for the hub inside, so every method of `Hub` is passed on: one left out would
/// fall back to its default and the inner hub would never hear it.
#[test]
fn every_method_of_hub_is_passed_on() {
    let names = |src: &str, start: &str| -> Vec<String> {
        let body = &src[src.find(start).unwrap_or_else(|| panic!("{start}"))..];
        let body = &body[..body.find("\n}\n").unwrap()];
        let mut v: Vec<String> = body.split("fn ").skip(1).map(|s| s.split(['(', '<']).next().unwrap_or("").to_string()).collect();
        v.sort();
        v
    };
    let hub = names(include_str!("../../core/hub.rs"), "pub trait Hub {");
    let ours = names(include_str!("../scoped.rs"), "impl Hub for Scoped {");
    let missing: Vec<&String> = hub.iter().filter(|n| !ours.contains(n)).collect();
    assert!(hub.len() > 20 && missing.is_empty(), "add these to `impl Hub for Scoped` in gh/scoped.rs, each passed to `self.inner`: {missing:?}");
}

#[test]
fn what_the_stacks_ask_of_the_hub_reaches_the_hub_inside_and_is_not_answered_by_the_defaults() {
    let (mut s, _r) = rig(&cfg(), "main");
    // Nothing is ready: the default of `carries_label` would say no for every number.
    assert_eq!(s.carries_label(77), Ok(true));
    assert_eq!(s.carries_label(78), Ok(false));
    assert!(s.layout(&[pr(777)]).unwrap().stranded.contains_key(&9) && s.layout(&[pr(1)]).unwrap().stranded.is_empty());
    assert_eq!(s.retarget(5, &crate::stacks::Move { from: "b5".into(), to: "main".into() }), Ok(crate::core::Retarget::Refused("inside".into())));
    assert_eq!(s.needs().iter().map(|n| (n.pr, n.what.as_str())).collect::<Vec<_>>(), vec![(Some(5), "inside")]);
    assert_eq!(s.checkpoint(&crate::core::State::default()), Ok(()));
    assert_eq!(s.checkpoint(&crate::core::State { refused: [(4242, "x".to_string())].into(), ..Default::default() }), Err("kept inside".into()));
}
