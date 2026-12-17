//! Scopes without GitHub: the doc's own patterns and examples, as data.
use super::*;

fn pats(i: &[&str], e: &[&str]) -> Patterns {
    Patterns { include: i.iter().map(|s| s.to_string()).collect(), exclude: e.iter().map(|s| s.to_string()).collect() }
}
fn f(p: &str) -> ChangedFile {
    ChangedFile { path: p.into(), previous: None }
}
fn mv(from: &str, to: &str) -> ChangedFile {
    ChangedFile { path: to.into(), previous: Some(from.into()) }
}
fn names(s: &PrScopes) -> Vec<&str> {
    s.names.iter().map(String::as_str).collect()
}
fn set(v: &[&str]) -> BTreeSet<String> {
    v.iter().map(|s| s.to_string()).collect()
}

/// The doc's file-patterns example.
fn doc() -> Scopes {
    let mut s = Scopes::default();
    let files: BTreeMap<String, Patterns> = [
        ("python-api", pats(&["api/**/*.py", "libs/shared/**/*.py"], &[])),
        ("frontend", pats(&["web/**/*.{js,jsx,ts,tsx}"], &[])),
        ("docs", pats(&["docs/**/*.md", "docs/**/*.mdx"], &[])),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_string(), v))
    .collect();
    s.files = Some(files);
    s.outside_scope = String::new();
    s
}

#[test]
fn globs_follow_the_documented_syntax() {
    let g = |p: &str, s: &str| Glob::new(p).unwrap().matches(s);
    assert!(g("api/**/*.py", "api/users.py") && g("api/**/*.py", "api/a/b/users.py"));
    assert!(!g("api/**/*.py", "api/users.pyc") && !g("api/**/*.py", "other/api/users.py"));
    assert!(g("web/**/*.{js,jsx,ts,tsx}", "web/login.tsx") && !g("web/**/*.{js,jsx,ts,tsx}", "web/login.css"));
    assert!(g("*.md", "README.md") && !g("*.md", "docs/README.md"));
    assert!(g("docs/**", "docs/a/b.md") && g("config/**/*", "config/x") && g("a?c", "abc") && !g("a?c", "a/c"));
    assert!(g("src/[a-c]*.rs", "src/b.rs") && !g("src/[!a-c]*.rs", "src/b.rs") && g("a\\*b", "a*b"));
    assert!(g("x/{a,b{1,2}}/y", "x/b2/y") && !g("x/{a,b{1,2}}/y", "x/b/y"));
}

#[test]
fn an_unbalanced_pattern_is_an_error_not_a_pattern_that_matches_nothing() {
    assert!(Glob::new("web/**/*.{js,ts").unwrap_err().contains("never closed"));
    assert!(Glob::new("web/}").is_err() && Glob::new("a[bc").is_err());
    let mut s = doc();
    s.files.as_mut().unwrap().insert("bad".into(), pats(&["x/{a"], &[]));
    let e = Rules::new(&s).unwrap_err();
    assert!(e.contains("queue.scopes.files.bad.include"), "{e}");
    assert!(check(&s).is_err() && check(&doc()).is_ok());
}

#[test]
fn a_pull_request_carries_every_scope_one_of_its_files_matches() {
    let r = Rules::new(&doc()).unwrap();
    assert_eq!(names(&r.detect(&[f("api/users.py")], None, false)), ["python-api"]);
    assert_eq!(names(&r.detect(&[f("web/a.ts"), f("web/b.ts")], None, false)), ["frontend"]);
    assert_eq!(names(&r.detect(&[f("libs/shared/auth.py"), f("web/login.tsx")], None, false)), ["frontend", "python-api"]);
    assert_eq!(names(&r.detect(&[f("docs/setup.mdx")], None, false)), ["docs"]);
}

#[test]
fn exclude_removes_a_file_from_a_scope() {
    let mut s = doc();
    s.files.as_mut().unwrap().insert("docs".into(), pats(&["docs/**"], &["docs/generated/**"]));
    let r = Rules::new(&s).unwrap();
    assert_eq!(names(&r.detect(&[f("docs/a.md")], None, false)), ["docs"]);
    assert!(r.detect(&[f("docs/generated/a.md")], None, false).names.is_empty());
}

#[test]
fn a_rename_counts_at_both_paths() {
    let mut s = doc();
    s.files.as_mut().unwrap().insert("shared-config".into(), pats(&["config/**/*"], &[]));
    s.files.as_mut().unwrap().insert("python-api".into(), pats(&["services/api/**/*.py"], &[]));
    s.barrier_files = pats(&["Cargo.lock"], &[]);
    let r = Rules::new(&s).unwrap();
    let got = r.detect(&[mv("services/api/settings.py", "config/settings.py")], None, false);
    assert_eq!(names(&got), ["python-api", "shared-config"]);
    // Moving a file out of a barrier pattern makes the pull request a barrier too.
    assert!(r.detect(&[mv("Cargo.lock", "old/Cargo.lock.bak")], None, false).barrier);
    assert!(!r.detect(&[f("web/a.ts")], None, false).barrier);
}

#[test]
fn a_file_no_pattern_matches_gets_the_outside_scope() {
    let mut s = doc();
    s.outside_scope = "other".into();
    let r = Rules::new(&s).unwrap();
    assert_eq!(names(&r.detect(&[f("tools/x.sh"), f("api/a.py")], None, false)), ["other", "python-api"]);
    s.outside_scope = String::new();
    let none = Rules::new(&s).unwrap().detect(&[f("tools/x.sh")], None, false);
    assert!(none.names.is_empty());
    // With no scope for it, a batch holding it must not let CI skip anything.
    let by: BTreeMap<u64, PrScopes> = [(1, ps(&["api"], false)), (2, none)].into();
    assert!(Meta::of(&[1, 2], &by, "b", &[]).all_scopes);
    assert!(!Meta::of(&[1], &by, "b", &[]).all_scopes);
}

#[test]
fn one_pull_request_with_a_matched_and_an_unmatched_file_tells_ci_to_run_everything() {
    let r = Rules::new(&doc()).unwrap();
    let mixed = r.detect(&[f("api/a.py"), f("tools/x.sh")], None, false);
    assert_eq!(names(&mixed), ["python-api"]);
    assert!(mixed.outside && !mixed.barrier);
    let by: BTreeMap<u64, PrScopes> = [(1, mixed)].into();
    assert!(Meta::of(&[1], &by, "b", &[]).all_scopes, "a file outside every scope: CI cannot skip anything for it");
    let matched = r.detect(&[f("api/a.py")], None, false);
    assert!(!matched.outside && !Meta::of(&[1], &[(1, matched)].into(), "b", &[]).all_scopes);
}

#[test]
fn files_with_no_scope_batches_by_changed_directory_and_nothing_declared_changes_nothing() {
    let mut s = Scopes::default();
    assert!(!Rules::new(&s).unwrap().active);
    assert!(Rules::new(&s).unwrap().detect(&[f("a/b.rs")], None, false).names.is_empty());
    s.files = Some(BTreeMap::new());
    let r = Rules::new(&s).unwrap();
    assert_eq!(names(&r.detect(&[f("a/b/x.rs"), f("a/c/y.rs"), f("top.md")], None, false)), [".", "a/b", "a/c"]);
    s.enabled = false;
    assert!(!Rules::new(&s).unwrap().active);
}

#[test]
fn barrier_files_need_an_include_and_a_files_source() {
    let mut s = doc();
    s.barrier_files = pats(&[], &["x"]);
    assert!(Rules::new(&s).unwrap_err().contains("barrier_files"));
    let mut s = Scopes::default();
    s.manual = true;
    s.manual_app_id = 7;
    s.barrier_files = pats(&["Cargo.lock"], &[]);
    assert!(Rules::new(&s).is_err());
}

#[test]
fn the_merge_queue_scope_cannot_be_declared_or_carried() {
    let mut s = doc();
    s.files.as_mut().unwrap().insert("merge-queue".into(), pats(&["x/**"], &[]));
    assert!(Rules::new(&s).unwrap_err().contains("merge queue scope"));
    let mut s = Scopes::default();
    s.manual = true;
    s.manual_app_id = 7;
    let up = Upload { scopes: vec!["merge-queue".into(), "api".into()], all_scopes: false };
    assert_eq!(names(&Rules::new(&s).unwrap().detect(&[], Some(&up), false)), ["api"]);
}

#[test]
fn manual_scopes_are_waited_for_and_added_to_the_file_ones() {
    let mut s = doc();
    s.manual = true;
    let r = Rules::new(&s).unwrap();
    let waiting = r.detect(&[f("web/a.ts")], None, false);
    assert!(waiting.waiting.is_some());
    let up = Upload { scopes: vec!["extra".into()], all_scopes: true };
    let got = r.detect(&[f("web/a.ts")], Some(&up), false);
    assert_eq!((names(&got), got.barrier, got.waiting.is_none()), (vec!["extra", "frontend"], true, true));
    // With manual alone the files do not count.
    let mut m = Scopes::default();
    m.manual = true;
    m.manual_app_id = 7;
    assert_eq!(names(&Rules::new(&m).unwrap().detect(&[f("web/a.ts")], Some(&up), false)), ["extra"]);
}

#[test]
fn an_upload_over_a_limit_is_refused_whole() {
    assert_eq!(parse_upload(r#"{"scopes":["a","b"],"all_scopes":true}"#).unwrap().scopes, ["a", "b"]);
    assert!(parse_upload(&format!(r#"{{"scopes":["{}"]}}"#, "x".repeat(1025))).is_err());
    assert!(parse_upload(&format!(r#"{{"scopes":["{}"]}}"#, "x".repeat(1024))).is_ok());
    assert!(parse_upload(r#"{"scopes":["a\u0000b"]}"#).is_err());
    assert!(parse_upload(r#"{"scopes":["a\ud800b"]}"#).is_err(), "an unpaired surrogate");
    let many = format!(r#"{{"scopes":[{}]}}"#, (0..10_001).map(|i| format!("\"s{i}\"")).collect::<Vec<_>>().join(","));
    assert!(parse_upload(&many).unwrap_err().contains("at most"));
    assert!(parse_upload("nonsense").is_err());
}

fn ps(n: &[&str], barrier: bool) -> PrScopes {
    PrScopes { names: set(n), barrier, waiting: None, why: None, outside: false }
}
fn pic(v: &[(u64, PrScopes)]) -> Picture {
    Picture { by_pr: v.iter().cloned().collect() }
}
fn pr(n: u64) -> Pr {
    Pr { number: n, head_sha: format!("h{n}") }
}
/// Fill a batch of `max` the way `batch::pick` does.
fn fill(p: &Picture, order: &[u64], max: usize) -> Vec<u64> {
    let all: Vec<Pr> = order.iter().map(|n| pr(*n)).collect();
    let mut rest: Vec<&Pr> = all.iter().collect();
    let mut batch: Vec<Pr> = Vec::new();
    while batch.len() < max {
        let Some(i) = next_pick(p, &batch, &rest) else { break };
        batch.push(rest.remove(i).clone());
    }
    batch.iter().map(|p| p.number).collect()
}

#[test]
fn serial_mode_prefers_pull_requests_that_overlap_and_leaves_the_unrelated_one_for_later() {
    // The doc's figure: 101 frontend+api, 214 frontend, 305 api+docs travel together; 412 tooling waits.
    let p = pic(&[(101, ps(&["frontend", "api"], false)), (412, ps(&["tooling"], false)), (214, ps(&["frontend"], false)), (305, ps(&["api", "docs"], false))]);
    assert_eq!(fill(&p, &[101, 412, 214, 305], 3), [101, 214, 305]);
    // Needed to fill the requested size, the unrelated one comes in last.
    assert_eq!(fill(&p, &[101, 412, 214, 305], 4), [101, 214, 305, 412]);
}

#[test]
fn nothing_declared_takes_the_oldest_first_as_before() {
    assert_eq!(fill(&Picture::default(), &[7, 3, 9], 2), [7, 3]);
    assert!(may_share_batch(&PrScopes::default(), &PrScopes::default()));
}

#[test]
fn a_barrier_batches_only_with_barriers_and_nothing_behind_it_passes() {
    let p = pic(&[(1, ps(&["a"], false)), (2, ps(&[], true)), (3, ps(&["a"], false)), (4, ps(&[], true))]);
    assert_eq!(fill(&p, &[1, 2, 3, 4], 4), [1], "3 waits behind barrier 2");
    assert_eq!(fill(&p, &[2, 3, 4], 4), [2, 4], "barriers together, 3 not with them");
    assert!(!may_share_batch(&ps(&["a"], false), &ps(&["a"], true)));
}

#[test]
fn a_pull_request_waiting_for_its_upload_joins_nothing() {
    let w = PrScopes { waiting: Some("w".into()), ..Default::default() };
    let p = pic(&[(1, w.clone()), (2, ps(&["a"], false))]);
    assert_eq!(fill(&p, &[1, 2], 2), [2]);
    assert!(!may_share_batch(&w, &w));
}

#[test]
fn batch_metadata_has_the_documented_shape() {
    let by: BTreeMap<u64, PrScopes> = [(123, ps(&["backend"], false)), (124, ps(&["frontend"], false)), (125, ps(&[], false)), (126, ps(&[], true))].into();
    let trail = [FailedBatch { batch_pr_number: None, batch_pr_head_sha: "a1b2".into(), checked_pull_requests: vec![123, 124, 125, 126] }];
    let m = Meta::of(&[123, 124], &by, "f4a9", &trail);
    let v: serde_json::Value = serde_json::from_str(&m.json()).unwrap();
    assert_eq!(v["scopes"], serde_json::json!(["backend", "frontend"]));
    assert_eq!(v["all_scopes"], false);
    assert_eq!(v["pull_requests"], serde_json::json!([{"number": 123, "scopes": ["backend"]}, {"number": 124, "scopes": ["frontend"]}]));
    assert_eq!(v["previous_failed_batches"][0]["batch_pr_head_sha"], "a1b2");
    assert_eq!(v["previous_failed_batches"][0]["batch_pr_number"], serde_json::Value::Null);
    assert_eq!((v["previous_check_retries"].as_array().unwrap().len(), v["checking_base_sha"].as_str()), (0, Some("f4a9")));
    assert!(Meta::of(&[123, 126], &by, "b", &[]).all_scopes, "a barrier makes all_scopes true");
    // A batch is not its own parent, and an unrelated failure is not a parent.
    assert!(Meta::of(&[123, 124, 125, 126], &by, "b", &trail).previous_failed_batches.is_empty());
    assert!(Meta::of(&[127], &by, "b", &trail).previous_failed_batches.is_empty());
    let r = m.retried(2);
    assert_eq!(r.previous_check_retries, [Retry { attempt: 1 }, Retry { attempt: 2 }]);
    assert!(m.outputs("merge-queue").starts_with("queue_metadata={") && m.outputs("mq").ends_with("\nmq=true\n"));
}

#[test]
fn the_dry_run_names_each_pull_requests_scopes() {
    let by: BTreeMap<u64, PrScopes> = [(1, ps(&["a", "b"], false)), (2, ps(&[], false)), (3, ps(&[], true)), (4, PrScopes { waiting: Some("w".into()), ..Default::default() })].into();
    assert_eq!(describe(&by), ["#1 scopes: a, b", "#2 scopes: none", "#3 scopes: none (barrier: affects every scope)", "#4 scopes: none (w)"]);
}

fn rec(n: &[&str], barrier: bool, ff: bool) -> MergeRecord {
    MergeRecord { scopes: set(n), barrier, fast_forward: ff }
}

#[test]
fn a_pull_request_behind_only_in_other_scopes_may_merge_as_it_is() {
    let mine = ps(&["web"], false);
    // Behind by merges in api and docs: no scope in common.
    assert!(behind_only_elsewhere(&mine, &[rec(&["api"], false, false), rec(&["docs", "api"], false, false)]));
    assert_eq!(scopes_of_delta(&[rec(&["api"], false, false), rec(&["docs"], false, false)]), Some(set(&["api", "docs"])));
    // A shared scope, a merge with no scope, a barrier or a fast-forward in the way: test it.
    assert!(!behind_only_elsewhere(&mine, &[rec(&["web", "api"], false, false)]));
    assert!(!behind_only_elsewhere(&mine, &[rec(&[], false, false)]));
    assert!(!behind_only_elsewhere(&mine, &[rec(&["api"], true, false)]));
    assert!(!behind_only_elsewhere(&mine, &[rec(&["api"], false, true)]));
    // The pull request itself needs scopes and no barrier.
    assert!(!behind_only_elsewhere(&ps(&[], false), &[rec(&["api"], false, false)]));
    assert!(!behind_only_elsewhere(&ps(&["web"], true), &[rec(&["api"], false, false)]));
    assert!(behind_only_elsewhere(&mine, &[]), "not behind at all");
}

#[test]
fn a_bad_pattern_is_refused_when_the_config_is_read() {
    let ok = "owners = [\"o\"]\n[queue.scopes.files.web]\ninclude = [\"web/**/*.{js,ts}\"]\n";
    assert!(crate::parse(ok).is_ok());
    let bad = ok.replace("{js,ts}", "{js,ts");
    let e = crate::parse(&bad).unwrap_err();
    assert!(e.contains("queue.scopes.files.web.include") && e.contains("never closed"), "{e}");
    assert!(crate::parse("owners = [\"o\"]\n[queue.scopes]\nmerge_queue_scope = \"x\"\nbogus = 1\n").is_err());
}


#[test]
fn a_pattern_that_can_never_match_is_refused_with_how_to_fix_it() {
    for bad in ["/web/**", "./web/**", "!web/generated/**", ""] {
        let mut s = doc();
        s.files.as_mut().unwrap().insert("x".into(), pats(&[bad], &[]));
        let e = check(&s).unwrap_err();
        assert!(e.contains("queue.scopes.files.x") && e.contains('|'), "{bad:?}: {e}");
    }
    let mut s = doc();
    s.barrier_files = pats(&["/Cargo.lock"], &[]);
    assert!(check(&s).unwrap_err().contains("barrier_files"));
    // The same refusal where the config is read (`config validate` goes through it).
    let e = crate::parse("owners = [\"o\"]\n[queue.scopes.files.x]\ninclude = [\"./x/**\"]\n").unwrap_err();
    assert!(e.contains("leading `/`, `./` or `!`"), "{e}");
}

#[test]
fn a_bracket_class_may_hold_a_brace_and_matching_is_case_sensitive() {
    let g = |p: &str, s: &str| Glob::new(p).unwrap().matches(s);
    assert!(g("a/[{]/b", "a/{/b") && !g("a/[{]/b", "a/x/b"));
    assert!(g("a/{[}],x}/b", "a/}/b") && g("a/{[}],x}/b", "a/x/b"));
    assert!(g("README.md", "README.md") && !g("README.md", "readme.md") && !g("web/**", "Web/a.ts"));
}

#[test]
fn an_upload_alone_needs_the_app_that_may_make_it() {
    let mut s = Scopes::default();
    s.manual = true;
    let e = check(&s).unwrap_err();
    assert!(e.contains("manual_app_id") && e.contains('|'), "{e}");
    s.manual_app_id = 7;
    assert!(check(&s).is_ok());
    // Beside patterns the upload only adds, so no App is needed.
    let mut b = doc();
    b.manual = true;
    assert!(check(&b).is_ok());
    let e = crate::parse("owners = [\"o\"]\n[queue.scopes]\nmanual = true\n").unwrap_err();
    assert!(e.contains("manual_app_id"), "{e}");
}

#[test]
fn a_fork_gets_no_upload_and_is_a_barrier_where_the_upload_is_the_only_source() {
    let up = Upload { scopes: vec!["docs".into()], all_scopes: false };
    let mut only = Scopes::default();
    only.manual = true;
    only.manual_app_id = 7;
    let r = Rules::new(&only).unwrap();
    let got = r.detect(&[f("a")], Some(&up), true);
    assert!(got.barrier && got.names.is_empty() && got.waiting.is_none() && got.why.is_some());
    let mut both = doc();
    both.manual = true;
    let r = Rules::new(&both).unwrap();
    let got = r.detect(&[f("api/a.py")], Some(&up), true);
    assert_eq!((names(&got), got.barrier, got.waiting.is_none()), (vec!["python-api"], false, true), "its upload is not read, nor waited for");
}

#[test]
fn a_pattern_that_matches_no_file_of_the_tree_is_named() {
    let mut s = doc();
    s.barrier_files = pats(&["Cargo.lock", "Gemfile.lock"], &[]);
    let paths: Vec<String> = ["api/a.py", "web/a.tsx", "docs/x.md", "Cargo.lock"].iter().map(|p| p.to_string()).collect();
    let got = unmatched(&s, &paths);
    assert_eq!(got, ["queue.scopes.files.docs: `docs/**/*.mdx`", "queue.scopes.files.python-api: `libs/shared/**/*.py`", "queue.scopes.barrier_files: `Gemfile.lock`"]);
    assert!(unmatched(&Scopes::default(), &paths).is_empty());
}

#[test]
fn each_queue_has_its_own_notes_ref() {
    assert_eq!(note_ref("ci-pool", "main"), "ci-pool/main");
    assert_ne!(note_ref("ci-pool", "main"), note_ref("ci-pool", "release/1"));
}
#[test]
fn the_documented_workflow_uses_that_gate_the_notes_of_its_own_queue_and_runs_everything_when_it_cannot_read() {
    let doc = include_str!("../../../docs/scopes.md");
    assert!(doc.contains(GATE_JQ), "docs/scopes.md must hold the gate program exactly as GATE_JQ");
    for needle in ["refs/notes/ci-pool/$base", "git notes --ref \"ci-pool/$base\" show HEAD", "merge-queue/test/", "if: ${{ always() }}", "needs: [detect-scopes", "queue-info", "case-sensitive"] {
        assert!(doc.contains(needle), "docs/scopes.md does not show `{needle}`");
    }
    let m = Meta::of(&[1], &BTreeMap::new(), "b", &[]);
    let v: serde_json::Value = serde_json::from_str(&m.json()).unwrap();
    for k in ["scopes", "all_scopes", "pull_requests", "previous_failed_batches", "previous_check_retries", "checking_base_sha"] {
        assert!(v.get(k).is_some() && doc.contains(k), "{k}");
    }
}
#[test]
fn a_scope_without_an_include_and_the_github_actions_app_are_refused_with_the_fix() {
    let mut s = doc();
    s.files.as_mut().unwrap().insert("empty".into(), pats(&[], &["x/**"]));
    let e = check(&s).unwrap_err();
    assert!(e.contains("queue.scopes.files.empty") && e.contains("no `include`") && e.contains("add an include"), "{e}");
    let mut m = Scopes::default();
    m.manual = true;
    m.manual_app_id = queue_settings::ACTIONS_APP_ID;
    let e = check(&m).unwrap_err();
    assert!(e.contains("15368") && e.contains("any workflow of the repository") && e.contains("App of your own"), "{e}");
    m.manual_app_id = 4242;
    assert!(check(&m).is_ok());
}

#[test]
fn the_dry_run_says_why_a_file_outside_every_scope_runs_everything() {
    let r = Rules::new(&doc()).unwrap();
    let by: BTreeMap<u64, PrScopes> = [(1, r.detect(&[f("api/a.py"), f("tools/x.sh")], None, false)), (2, r.detect(&[f("api/a.py")], None, false))].into();
    let said = describe(&by);
    assert!(said[0].starts_with("#1 scopes: python-api") && said[0].contains("a file outside every scope: CI is told to run everything"), "{said:?}");
    assert!(!said[1].contains("outside"), "{said:?}");
}
