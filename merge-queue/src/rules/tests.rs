use super::facts::*;
use super::*;

fn settings(text: &str) -> Settings {
    toml::from_str(text).unwrap_or_else(|e| panic!("{e}"))
}

fn rules(text: &str) -> Rules {
    compile(&settings(text)).unwrap_or_else(|e| panic!("{e:?}"))
}

fn pr() -> Facts {
    Facts { number: 42, title: "feat: add login page".into(), body: "Adds the page.".into(), base: "main".into(), author: "alice".into(), labels: vec!["ready-to-merge".into()], created_at: Some(1000), now: 1000 + 7200, files: vec!["src/login.rs".into()], author_can_write: Some(true), ..Facts::default() }
}

fn check(name: &str, state: CheckState) -> Check {
    Check { name: name.into(), state, app_id: None }
}

#[test]
fn nothing_written_asks_nothing() {
    let r = rules("");
    assert!(!r.active() && !r.reports());
    assert!(r.entry(&Facts::default()).holds() && r.landing(&Facts::default(), None).holds());
    assert_eq!(r.needs(), Needs::default());
    assert_eq!(r.protections(&pr(), None, true).conclusion(), Some("neutral"));
}

#[test]
fn labels_and_bases_and_authors() {
    let r = rules("[enter]\nlabels = [\"reviewed\"]\nblocking_labels = [\"wip\"]\nbases = [\"release\"]\nexclude_authors = [\"@org/bots\", \"bob\"]\nauthors = [\"alice\", \"@org/core\"]\n");
    let mut f = pr();
    f.labels.push("WIP".into());
    f.teams.insert("@org/bots".into(), vec!["x".into()]);
    f.teams.insert("@org/core".into(), vec![]);
    let v = r.entry(&f);
    assert!(v.why.contains("label `reviewed` is missing") && v.why.contains("label `wip` keeps it out") && v.why.contains("base branch `main`"), "{}", v.why);
    assert!(!v.why.contains("author"), "alice is allowed by name: {}", v.why);
    f.author = "carol".into();
    f.teams.insert("@org/bots".into(), vec!["Carol".into()]);
    let v = r.entry(&f);
    assert!(v.why.contains("author `carol` is not one of the authors allowed") && v.why.contains("author `carol` is kept out"), "{}", v.why);
    assert_eq!(r.needs().teams.into_iter().collect::<Vec<_>>(), ["@org/bots", "@org/core"]);
}

#[test]
fn head_milestone_assignee_fork_lock_and_asked_reviews_are_requirements() {
    let r = rules("[enter]\nheads = [\"feature\"]\nmilestones = [\"v2\"]\nassignees = [\"Dana\"]\nno_forks = true\nnot_locked = true\nno_review_requested = true\n");
    let mut f = pr();
    f.head = "hotfix".into();
    f.locked = true;
    f.from_fork = true;
    f.review_requested = vec!["erin".into(), "@org/core".into()];
    let v = r.entry(&f);
    for part in ["head branch `hotfix`", "milestone is none", "not assigned to any of `Dana`", "comes from a fork", "conversation is locked", "a review is still asked of `erin`, `@org/core`"] {
        assert!(v.why.contains(part), "{part}: {}", v.why);
    }
    f.head = "feature".into();
    f.milestone = "v2".into();
    f.assignees = vec!["dana".into()];
    (f.from_fork, f.locked, f.review_requested) = (false, false, vec![]);
    assert!(r.entry(&f).holds(), "{}", r.entry(&f).why);
    assert!(!rules("[enter]\nno_forks = false\n").entry(&pr()).why.contains("fork"));
}

#[test]
fn a_pull_request_updated_too_recently_waits_until_it_has_been_quiet_long_enough() {
    let r = rules("[enter]
min_idle_secs = 600
");
    let mut f = pr();
    f.updated_at = Some(f.now - 100);
    let v = r.entry(&f);
    assert!(!v.holds() && v.why.contains("without an update"), "{}", v.why);
    f.updated_at = Some(f.now - 600);
    assert!(r.entry(&f).holds(), "{}", r.entry(&f).why);
    f.updated_at = None;
    assert!(r.entry(&f).why.contains("last updated could not be read"));
}

#[test]
fn the_numbers_of_pull_requests_taken_are_a_requirement() {
    let r = rules("[enter]
numbers = [5, 9]
");
    let mut f = pr();
    f.number = 7;
    let v = r.entry(&f);
    assert!(!v.holds() && v.why.contains("pull request #7 is not one the queue takes here (#5, #9)"), "{}", v.why);
    f.number = 9;
    assert!(r.entry(&f).holds(), "{}", r.entry(&f).why);
}

#[test]
fn the_size_of_the_change_is_held_to_its_lower_limits_too() {
    let r = rules("[land]\nmin_files = 2\nmin_added_lines = 10\nmin_deleted_lines = 5\nmin_changed_lines = 30\n");
    assert!(r.needs().size, "a lower limit asks for the counts too");
    let mut f = pr();
    (f.changed_files, f.additions, f.deletions) = (1, 9, 4);
    let v = r.landing(&f, None);
    for part in ["1 files, fewer than the 2 required", "9 added lines, fewer than the 10", "4 deleted lines, fewer than the 5", "13 changed lines (added and deleted), fewer than the 30"] {
        assert!(v.why.contains(part), "{part}: {}", v.why);
    }
    (f.changed_files, f.additions, f.deletions) = (2, 20, 10);
    assert!(r.landing(&f, None).holds(), "at a limit is within it: {}", r.landing(&f, None).why);
}

#[test]
fn the_size_of_the_change_is_held_to_its_limits() {
    let r = rules("[enter]\nmax_files = 10\nmax_added_lines = 500\nmax_deleted_lines = 300\nmax_changed_lines = 600\n");
    assert!(r.needs().size, "the counts are asked for only when a limit is set");
    assert!(!rules("[enter]\napprovals = 1\n").needs().size);
    let mut f = pr();
    (f.changed_files, f.additions, f.deletions) = (11, 501, 301);
    let v = r.entry(&f);
    for part in ["11 files, more than the 10 allowed", "501 added lines, more than the 500", "301 deleted lines, more than the 300", "802 changed lines (added and deleted), more than the 600"] {
        assert!(v.why.contains(part), "{part}: {}", v.why);
    }
    (f.changed_files, f.additions, f.deletions) = (10, 400, 200);
    assert!(r.entry(&f).holds(), "at a limit is within it: {}", r.entry(&f).why);
    (f.changed_files, f.additions, f.deletions) = (10_000, 1_000_000, 1_000_000);
    assert!(rules("[enter]\napprovals = 0\n").entry(&f).holds(), "no limit set, nothing asked");
}

#[test]
fn the_git_author_and_committer_of_every_commit_are_held_to_patterns() {
    use crate::core::facts::CommitPeople;
    let r = rules("[enter]\ncommit_author_regex = '^Ann '\ncommit_committer_email_regex = '@x\\.org$'\n");
    assert!(r.needs().commits && !rules("[enter]\napprovals = 1\n").needs().commits);
    let who = |a: &str, ce: &str| CommitPeople { author: a.into(), author_email: "a@x.org".into(), committer: "c".into(), committer_email: ce.into() };
    let mut f = pr();
    f.commit_subjects = vec!["one".into(), "two".into()];
    f.commits_total = 2;
    f.commit_people = vec![who("Ann Lee", "c@x.org"), who("Bob", "c@y.com")];
    let v = r.entry(&f);
    assert!(v.why.contains("the author of commit `two` is `Bob`") && v.why.contains("commit_author_regex"), "{}", v.why);
    assert!(v.why.contains("the committer email of commit `two` is `c@y.com`"), "{}", v.why);
    f.commit_people = vec![who("Ann Lee", "c@x.org"), who("Ann Roe", "d@x.org")];
    assert!(r.entry(&f).holds(), "{}", r.entry(&f).why);
    assert!(compile(&Settings { enter: Requirements { commit_author_email_regex: Some("(".into()), ..Default::default() }, ..Settings::default() }).unwrap_err().iter().any(|p| p.key == "enter.commit_author_email_regex"));
}

#[test]
fn a_deployment_that_succeeded_is_required_per_environment() {
    use crate::core::facts::Deployed;
    let r = rules("[enter]\ndeployments = ['prod', 'stage', 'qa', 'new']\n");
    assert!(r.needs().deployments.len() == 4 && rules("[enter]\napprovals = 1\n").needs().deployments.is_empty());
    let mut f = pr();
    f.deployments = [("prod", Deployed::Success), ("stage", Deployed::Pending), ("qa", Deployed::Failure)].into_iter().map(|(k, v)| (k.to_string(), v)).collect();
    let v = r.entry(&f);
    for part in ["the deployment to `stage` is not finished", "the deployment to `qa` failed", "has not been deployed to `new` yet"] {
        assert!(v.why.contains(part), "{part}: {}", v.why);
    }
    assert!(!v.why.contains("`prod`"));
    f.unread.insert("deployments".into());
    assert!(r.entry(&f).why.contains("the deployments could not be read"));
    let many = vec!["e".to_string(); 9];
    assert!(compile(&Settings { enter: Requirements { deployments: many, ..Default::default() }, ..Settings::default() }).unwrap_err().iter().any(|p| p.key == "enter.deployments"));
}

#[test]
fn commits_are_held_to_a_pattern_and_to_no_fixups() {
    let r = rules("[enter]\ncommit_message_regex = '^(feat|fix): '\nno_fixup_commits = true\n");
    assert!(r.needs().commits && !rules("[enter]\napprovals = 1\n").needs().commits);
    let mut f = pr();
    f.commit_subjects = vec!["feat: add x".into(), "wip".into(), "fixup! feat: add x".into()];
    f.commits_total = 3;
    let v = r.entry(&f);
    for part in ["commit `wip` does not match `^(feat|fix): `", "commit `fixup! feat: add x` is a fixup"] {
        assert!(v.why.contains(part), "{part}: {}", v.why);
    }
    f.commit_subjects = vec!["feat: add x".into(), "fix: y".into()];
    f.commits_total = 2;
    assert!(r.entry(&f).holds(), "{}", r.entry(&f).why);
    f.commits_total = 300;
    assert!(r.entry(&f).why.contains("it has 300 commits and only 2 are listed"), "a cut list says nothing about the rest");
    f.commits_total = 2;
    f.unread.insert("commits".into());
    assert!(r.entry(&f).why.contains("the commits could not be read"));
    let bad = Settings { enter: Requirements { commit_message_regex: Some("(".into()), ..Default::default() }, ..Default::default() };
    let e = compile(&bad).unwrap_err();
    assert_eq!(e[0].key, "enter.commit_message_regex");
}

#[test]
fn approvals_and_changes_requested() {
    let r = rules("[enter]\napprovals = 2\nno_changes_requested = true\n");
    let mut f = pr();
    f.approved_by = vec!["bob".into()];
    f.changes_requested_by = vec!["carol".into()];
    let v = r.entry(&f);
    assert!(v.why.contains("1 more approval(s) needed: 1 of 2") && v.why.contains("changes requested by `carol`") && !v.waiting, "{}", v.why);
    f.approved_by.push("dan".into());
    f.changes_requested_by.clear();
    assert!(r.entry(&f).holds());
    f.unread.insert("reviews".into());
    let v = r.entry(&f);
    assert!(v.waiting && v.why.contains("could not be read"), "{}", v.why);
    assert!(r.needs().reviews && !r.needs().files);
}

#[test]
fn checks_wait_or_fail_and_landing_reads_the_tested_result() {
    let r = rules("[enter]\nchecks = [\"lint\"]\n[land]\nchecks = [\"ci\", \"lint\"]\n");
    let mut f = pr();
    f.checks = vec![check("lint", CheckState::Pending)];
    let v = r.entry(&f);
    assert!(v.waiting && v.why == "check `lint` is still running", "{}", v.why);
    f.checks = vec![check("lint", CheckState::Failure), check("lint", CheckState::Success)];
    assert!(!r.entry(&f).holds() && !r.entry(&f).waiting, "a failure outweighs a success of the same name");
    f.checks = vec![check("lint", CheckState::Success)];
    assert!(r.entry(&f).holds());
    let v = r.landing(&f, Some(&[check("ci", CheckState::Success), check("lint", CheckState::Failure)]));
    assert_eq!(v.why, "check `lint` did not succeed");
    let v = r.landing(&f, Some(&[check("ci", CheckState::Success)]));
    assert!(v.waiting && v.why.contains("`lint` has not reported"));
    assert!(r.landing(&f, Some(&[check("ci", CheckState::Success), check("lint", CheckState::Success)])).holds());
}

#[test]
fn paths_must_and_must_not_be_touched() {
    let r = rules("[enter]\npaths = [\"src/**\"]\nexclude_paths = [\"**/*.lock\", \"infra/{prod,stage}/**\"]\n");
    let mut f = pr();
    assert!(r.entry(&f).holds());
    f.files = vec!["docs/a.md".into(), "Cargo.lock".into(), "infra/prod/x.tf".into()];
    let v = r.entry(&f).why;
    assert!(v.contains("no changed file is under the paths asked for") && v.contains("`Cargo.lock` is changed"), "{v}");
    f.files = vec!["src/a.rs".into(), "infra/stage/x.tf".into()];
    assert!(r.entry(&f).why.contains("`infra/stage/x.tf` is changed"));
    assert!(r.needs().files);
}

#[test]
fn a_minimum_age_waits() {
    let r = rules("[enter]\nmin_age_secs = 10800\n");
    let v = r.entry(&pr());
    assert!(v.waiting && v.why.starts_with("may enter after 1970-01-01 03:16 UTC"), "{}", v.why);
    let mut later = pr();
    later.now += 60;
    assert_eq!(r.entry(&later).why, v.why, "the text names the moment, so it does not change while it waits");
    let mut f = pr();
    f.now += 3600;
    assert!(r.entry(&f).holds());
}

#[test]
fn the_switches_report_each_protection_and_the_worst_decides() {
    let r = rules("[protections]\ntitle_min_length = 25\ntitle_regex = \"^(feat|fix): \"\nbody_min_length = 5\n[[protections.together]]\nwhen_touched = [\"src/**\"]\nalso_touched = [\"CHANGELOG.md\"]\n");
    let p = r.protections(&pr(), None, true);
    assert_eq!(p.title(), "4 protections on, 2 met");
    assert_eq!(p.conclusion(), Some("failure"));
    let why = p.why();
    assert!(why.contains("Title length: the title has 20 characters, at least 25") && why.contains("Changes together: a file under `src/**` is changed, so one under `CHANGELOG.md` must be too"), "{why}");
    let md = p.markdown(None);
    assert!(md.starts_with("### 4 protections on, 2 met") && md.find("🔴").unwrap() < md.find("🟢").unwrap(), "{md}");
    let mut f = pr();
    f.title = "fix: a title that is long enough".into();
    f.files.push("CHANGELOG.md".into());
    let p = r.protections(&f, None, true);
    assert_eq!((p.conclusion(), p.title().as_str()), (Some("success"), "4 protections on, 4 met"));
}

#[test]
fn merge_after_waits_and_a_bad_value_blocks_with_a_note() {
    let r = rules("[protections]\nmerge_after = true\n");
    let mut f = pr();
    assert_eq!(r.protections(&f, None, true).conclusion(), Some("success"), "no line: nothing to wait for");
    f.body = "text\nMerge-After: 2026-12-24T09:00:00Z\n".into();
    f.now = parse_time("2026-12-24T08:00:00Z").unwrap();
    let p = r.protections(&f, None, true);
    assert_eq!(p.conclusion(), None, "time comes by itself: waiting");
    assert!(p.why().contains("may land after 2026-12-24 09:00 UTC"), "{}", p.why());
    f.now += 60;
    assert_eq!(r.protections(&f, None, true).why(), p.why(), "no countdown in the text");
    f.now -= 60;
    f.now += 7200;
    assert_eq!(r.protections(&f, None, true).conclusion(), Some("success"));
    f.body = "Merge-After: #123".into();
    let p = r.protections(&f, None, true);
    assert_eq!(p.conclusion(), Some("failure"));
    assert!(p.why().contains("use `Depends-On`"), "{}", p.why());
}

#[test]
fn an_open_dependency_waits_with_the_queue_and_fails_without() {
    let r = rules("[protections]\nbody_min_length = 1\n");
    let w = r.protections(&pr(), Some("waits for o/r#7"), true);
    let u = r.protections(&pr(), Some("waits for o/r#7"), false);
    assert_eq!((w.conclusion(), u.conclusion()), (None, Some("failure")));
    assert!(w.why().contains("Depends-On: waits for o/r#7"));
}

#[test]
fn auto_queue_takes_a_pull_request_only_when_everything_holds() {
    let r = rules("[enter]\nlabels = [\"reviewed\"]\n[protections]\nauto_queue = true\ntitle_min_length = 5\n");
    let mut f = pr();
    assert!(matches!(r.auto_queue(&f, None, true), AutoQueue::NotYet(w) if w.contains("`reviewed` is missing")));
    f.labels.push("reviewed".into());
    assert_eq!(r.auto_queue(&f, None, true), AutoQueue::Now);
    f.title = "x".into();
    assert!(matches!(r.auto_queue(&f, None, true), AutoQueue::NotYet(w) if w.contains("Title length")));
    assert_eq!(rules("").auto_queue(&f, None, true), AutoQueue::Off);
    assert_eq!(auto_row(&AutoQueue::Now).unwrap(), "Auto-queue: this pull request is queued now");
}

#[test]
fn settings_that_cannot_be_used_name_their_key() {
    let s = settings("[enter]\nauthors = [\"@a/b/c\"]\npaths = [\"src/{a\"]\nlabels = [\"\"]\n[protections]\ntitle_regex = \"(?<=a)b\"\n[[protections.together]]\nwhen_touched = [\"x\"]\n");
    let keys: Vec<String> = compile(&s).unwrap_err().into_iter().map(|p| p.key).collect();
    assert_eq!(keys, ["enter.authors[0]", "enter.labels[0]", "enter.paths[0]", "protections.title_regex", "protections.together[0]"]);
}

#[test]
fn an_approval_given_before_the_last_push_does_not_count() {
    let r = rules("[enter]\napprovals = 1\n");
    let mut f = pr();
    f.approved_stale = vec!["bob".into()];
    let v = r.entry(&f);
    assert!(v.why.contains("1 more approval(s) needed: 0 of 1") && v.why.contains("1 given before the latest push do not count"), "{}", v.why);
    let r = rules("[enter]\napprovals = 1\napprovals_survive_pushes = true\n");
    assert!(r.entry(&f).holds());
}

#[test]
fn an_unread_pull_request_is_waiting_never_met() {
    let r = rules("[enter]\nblocking_labels = [\"wip\"]\n[protections]\nmerge_after = true\ntitle_min_length = 5\n");
    let mut f = Facts::default();
    f.unread.insert("pull".into());
    let v = r.entry(&f);
    assert!(v.waiting && v.why.contains("could not be read from GitHub"), "{}", v.why);
    let p = r.protections(&f, None, true);
    assert_eq!((p.conclusion(), p.items.len()), (None, 2), "{}", p.why());
    assert!(p.items.iter().all(|i| i.state == State::Waiting));
}

#[test]
fn a_list_github_cut_makes_paths_unknown_and_excluded_paths_unmet() {
    let r = rules("[enter]\npaths = [\"src/**\"]\n[land]\nexclude_paths = [\"secrets/**\"]\n");
    let mut f = pr();
    f.files = vec!["docs/a.md".into()];
    f.files_truncated = true;
    let v = r.entry(&f);
    assert!(v.why.contains("more files than GitHub lists") && v.why.contains("cannot be shown that none is under the excluded paths"), "{}", v.why);
    assert!(!v.waiting, "the excluded-paths half is unmet, not waiting");
    let only_paths = rules("[enter]\npaths = [\"src/**\"]\n");
    assert!(only_paths.entry(&f).waiting);
}

#[test]
fn each_conclusion_that_is_not_a_success_is_said_by_name() {
    let r = rules("[enter]\nchecks = [\"ci\"]\n");
    let mut f = pr();
    for (state, word) in [(CheckState::Neutral, "ended neutral"), (CheckState::Cancelled, "was cancelled"), (CheckState::TimedOut, "timed out"), (CheckState::Stale, "is stale"), (CheckState::Failure, "did not succeed")] {
        f.checks = vec![check("ci", state)];
        let v = r.entry(&f);
        assert!(!v.holds() && !v.waiting && v.why.contains(word), "{state:?}: {}", v.why);
    }
    f.checks = vec![check("ci", CheckState::Success), check("ci", CheckState::TimedOut)];
    assert!(r.entry(&f).why.contains("timed out"), "the worst of the checks of one name decides");
}

#[test]
fn skipped_and_neutral_do_not_meet_a_check_and_an_app_can_be_named() {
    let r = rules("[enter]\nchecks = [\"ci\", { name = \"lint\", app_id = 7 }]\n");
    let mut f = pr();
    f.checks = vec![check("ci", CheckState::Skipped), Check { name: "lint".into(), state: CheckState::Success, app_id: Some(9) }];
    let v = r.entry(&f);
    assert!(v.why.contains("`ci` was skipped") && v.why.contains("check `lint` has not reported yet"), "{}", v.why);
    f.checks = vec![check("ci", CheckState::Success), Check { name: "lint".into(), state: CheckState::Success, app_id: Some(7) }];
    assert!(r.entry(&f).holds());
}

#[test]
fn on_a_fork_a_check_without_an_app_does_not_count_but_the_tested_commit_is_ours() {
    let r = rules("[enter]\nchecks = [\"ci\"]\n[land]\nchecks = [\"ci\"]\n");
    let mut f = pr();
    f.from_fork = true;
    f.checks = vec![check("ci", CheckState::Success)];
    assert!(r.entry(&f).why.contains("fork's own workflow"));
    assert!(r.landing(&f, Some(&[check("ci", CheckState::Success)])).holds());
}

#[test]
fn a_team_that_cannot_be_read_leaves_a_matching_login_standing() {
    let r = rules("[enter]\nauthors = [\"@org/core\", \"alice\"]\nexclude_authors = [\"@org/bots\", \"mallory\"]\n");
    let mut f = pr();
    let allow = rules("[enter]\nauthors = [\"@org/core\", \"alice\"]\n");
    assert!(allow.entry(&f).holds(), "alice is listed by name; the unread team does not matter: {}", allow.entry(&f).why);
    f.author = "carol".into();
    let v = r.entry(&f);
    assert!(v.waiting && v.why.contains("allowed authors could not be read") && v.why.contains("excluded authors could not be read"), "{}", v.why);
    f.author = "mallory".into();
    assert!(r.entry(&f).why.contains("is kept out"));
}

#[test]
fn entry_also_asks_what_landing_asks_without_the_test_result() {
    let r = rules("[land]\napprovals = 1\nchecks = [\"ci\"]\nblocking_labels = [\"hold\"]\n");
    let mut f = pr();
    f.labels.push("hold".into());
    let v = r.entry(&f);
    assert!(v.why.contains("label `hold` keeps it out") && v.why.contains("approval") && !v.why.contains("check `ci`"), "{}", v.why);
}

#[test]
fn auto_queue_never_takes_a_fork_or_an_author_without_write_access() {
    let r = rules("[enter]\nlabels = [\"reviewed\"]\n[protections]\nauto_queue = true\n");
    let mut f = pr();
    f.labels.push("reviewed".into());
    f.author_can_write = Some(true);
    assert_eq!(r.auto_queue(&f, None, true), AutoQueue::Now);
    f.from_fork = true;
    assert!(matches!(r.auto_queue(&f, None, true), AutoQueue::NotYet(w) if w.contains("fork")));
    f.from_fork = false;
    f.author_can_write = Some(false);
    assert!(matches!(r.auto_queue(&f, None, true), AutoQueue::NotYet(w) if w.contains("cannot write")));
    f.author_can_write = None;
    assert!(matches!(r.auto_queue(&f, None, true), AutoQueue::Soon(w) if w.contains("could not be read")), "an unread permission is waiting, looked at again");
    assert!(r.needs().author);
}

#[test]
fn auto_queue_without_an_entry_requirement_and_a_team_without_an_organization_are_refused() {
    let s = settings("[protections]\nauto_queue = true\n[enter]\n");
    assert_eq!(compile(&s).unwrap_err()[0].key, "protections.auto_queue");
    let s = settings("[enter]\nauthors = [\"@core\"]\n");
    let e = compile(&s).unwrap_err();
    assert_eq!(e[0].key, "enter.authors[0]");
    assert!(e[0].message.contains("@org/team"));
}

#[test]
fn a_team_the_token_cannot_read_says_which_permission_it_needs() {
    let r = rules("[enter]\nauthors = [\"@org/core\"]\n");
    let mut f = pr();
    f.author = "carol".into();
    f.unread.insert("team:@org/core".into());
    assert!(r.entry(&f).why.contains("tried again later"), "{}", r.entry(&f).why);
    f.unread.insert("team-denied".into());
    let v = r.entry(&f);
    assert!(v.waiting && v.why.contains("read:org") && v.why.contains("Members: read"), "{}", v.why);
}

#[test]
fn a_landing_check_with_no_time_limit_at_all_is_refused() {
    let s = settings("timeout_secs = 0\nno_ci_secs = 0\n[land]\nchecks = [\"ci\"]\n");
    let e = compile(&s).unwrap_err();
    assert_eq!(e[0].key, "land.checks");
    assert!(e[0].message.contains("timeout_secs"));
    assert!(compile(&settings("[land]\nchecks = [\"ci\"]\n")).is_ok(), "the defaults have limits");
    assert!(compile(&settings("timeout_secs = 0\nno_ci_secs = 0\n[enter]\nchecks = [\"ci\"]\n")).is_ok(), "entry checks wait outside the batch");
}

#[test]
fn a_pull_request_not_looked_at_yet_or_stopped_by_the_limit_says_so_and_waits() {
    let r = rules("[enter]\nlabels = [\"x\"]\n[land]\nchecks = [\"ci\"]\n");
    for (key, words) in [("budget", "not looked at yet"), ("limit", "rate limit")] {
        let mut f = Facts::default();
        f.unread.insert(key.into());
        let (e, l) = (r.entry(&f), r.landing(&f, None));
        assert!(e.waiting && l.waiting && e.why.contains(words) && l.why.contains(words), "{key}: {e:?} {l:?}");
    }
}

#[test]
fn a_wait_for_a_moment_is_timed_and_a_wait_for_a_check_is_not() {
    let r = rules("[protections]\nmerge_after = true\n[land]\nchecks = [\"ci\"]\n");
    let mut f = pr();
    f.body = "Merge-After: 2100-01-01T00:00:00Z".into();
    f.checks = vec![check("ci", CheckState::Success)];
    let prot = r.protections(&f, None, true);
    assert!(prot.state() == State::Waiting && prot.timed(), "Merge-After is a moment: {}", prot.title());
    f.checks = vec![check("ci", CheckState::Pending)];
    f.body.clear();
    let v = r.landing(&f, None);
    assert!(v.waiting && !v.timed && !r.protections(&f, None, true).timed(), "a check that may never report is bounded by the CI limit: {v:?}");
    let young = rules("[land]\nmin_age_secs = 10800\n");
    let v = young.landing(&pr(), None);
    assert!(v.waiting && v.timed, "an age that has not passed is a moment: {v:?}");
    assert_eq!(r.needs().land_checks.iter().cloned().collect::<Vec<_>>(), ["ci"], "the names of the checks landing requires are known");
    assert!(!r.needs().checks, "the head's checks are read for nothing that judges the tested commit instead");
}

#[test]
fn a_label_is_matched_the_way_github_matches_it_not_only_in_ascii() {
    let r = rules("[enter]\nlabels = [\"Überprüft\"]\nblocking_labels = [\"ÄRGER\"]\n");
    let mut f = pr();
    f.labels = vec!["überprüft".into(), "ärger".into()];
    let v = r.entry(&f);
    assert!(!v.why.contains("is missing") && v.why.contains("keeps it out"), "{}", v.why);
}
