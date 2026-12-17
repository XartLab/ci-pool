//! Fixed switches: the common "when X, do Y" cases as typed settings, each off by default, each
//! one action on one event. There is no rule language. What a pull request looked like at the
//! last look (`Snap`) and what it looks like now give the events (`events`); the settings and
//! the events give the actions (`actions_for`); `actions.rs` says what an action calls.
use crate::actions::PrFacts;
use queue_settings::{ActionSpec, Settings};
use serde::{Deserialize, Serialize};

/// What a pull request looked like at one look.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Snap {
    pub open: bool,
    pub merged: bool,
    /// Carries the queue's label.
    pub queued: bool,
    pub conflicting: bool,
    pub head: String,
    /// The base branch it targets.
    #[serde(default)]
    pub base: String,
    /// The head the pull request was last seen conflicting on (kept while it is clean again): a conflict is
    /// said once per head, however often the base makes the same head clean and conflicting again.
    #[serde(default)]
    pub conflict_head: String,
    /// The backport targets seen on this look (a landed pull request only, from its backport labels):
    /// a label put on a landed pull request after it landed is seen here.
    #[serde(default)]
    pub targets: Vec<String>,
}

impl Snap {
    /// This look with what it keeps from the one before: `conflict_head` follows a conflicting look.
    pub fn after(mut self, prev: Option<&Snap>) -> Snap {
        self.conflict_head = if self.conflicting { self.head.clone() } else { prev.map(|p| p.conflict_head.clone()).unwrap_or_default() };
        self
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Event {
    /// A pull request not seen before, open.
    Opened,
    Entered,
    /// Left the queue without merging (label removed, closed, taken out).
    Left,
    Landed,
    /// A backport label was put on a pull request that had already landed.
    Backport,
    /// Started to conflict with its base.
    Conflicts,
    NewCommits,
}

impl Event {
    /// The name a key is made of: written by hand, so a rename of the variant cannot change keys.
    pub fn name(self) -> &'static str {
        match self {
            Event::Opened => "opened",
            Event::Entered => "entered",
            Event::Left => "left",
            Event::Landed => "landed",
            Event::Backport => "backport",
            Event::Conflicts => "conflicts",
            Event::NewCommits => "new_commits",
        }
    }
}

/// The key of one action of one firing: the pull request, the firing's id, the event, the action's
/// name, and its position among the actions of that name for that event. Nothing in it comes from
/// the settings' text, so editing the configuration or upgrading between the firing and the
/// serving does not make an action look new.
pub fn action_key(pr: u64, firing: u64, ev: Event, name: &str, nth: usize) -> String {
    format!("{pr}.{firing}.{}.{name}.{nth}", ev.name())
}

/// The events between two looks. `prev` None: a pull request that is new.
pub fn events(prev: Option<&Snap>, now: &Snap) -> Vec<Event> {
    let mut out = Vec::new();
    let Some(p) = prev else {
        if now.open {
            out.push(Event::Opened);
            if now.queued {
                out.push(Event::Entered);
            }
        }
        return out;
    };
    if now.merged && !p.merged {
        if p.queued {
            out.push(Event::Landed);
        }
        return out;
    }
    if !now.queued && p.queued && !now.merged {
        out.push(Event::Left);
    }
    if now.merged && p.merged && now.targets.iter().any(|t| !p.targets.contains(t)) {
        out.push(Event::Backport);
    }
    if !p.open || !now.open {
        return out;
    }
    if now.queued && !p.queued {
        out.push(Event::Entered);
    }
    // Once per head: a new commit that still conflicts is said again, the same one is not, however often it
    // went clean and conflicting again in between.
    if now.conflicting && now.head != p.conflict_head {
        out.push(Event::Conflicts);
    }
    if now.head != p.head {
        out.push(Event::NewCommits);
    }
    out
}

/// A refresh may repeat an observed departure, push or landing. The absence of a label alone
/// does not prove a departure, and merging outside the queue does not prove a landing.
pub fn refresh_events(now: &Snap, observed: &[Event]) -> Vec<Event> {
    let mut out = events(None, now);
    if now.open && now.conflicting { out.push(Event::Conflicts); }
    for &event in observed {
        let applies = match event {
            Event::Left => !now.queued && !now.merged,
            Event::Landed | Event::Backport => now.merged,
            Event::NewCommits => now.open,
            Event::Opened | Event::Entered | Event::Conflicts => false,
        };
        if applies { out.push(event); }
    }
    out
}

/// Whether any switch is on: when none is, nothing is read for them.
pub fn active(s: &Settings) -> bool {
    s.delete_head_after_landing
        || [&s.enter_add, &s.enter_remove, &s.leave_add, &s.leave_remove, &s.land_add, &s.land_remove, &s.review_users, &s.review_teams].iter().any(|v| !v.is_empty())
        || !s.review_member_teams.is_empty()
        || s.enter_remove_all || s.leave_remove_all || s.land_remove_all
        || !s.enter_toggle.is_empty() || !s.leave_toggle.is_empty() || !s.land_toggle.is_empty()
        || !s.comment_on_conflict.is_empty()
        || s.dismiss_stale_reviews
        || !s.backport_label_prefix.is_empty()
        || s.assign_author_on_open
        || !s.assign_users.is_empty() || !s.unassign_users.is_empty()
        || s.draft_on_conflict
        || !s.dispatch_on_landing.is_empty()
}

/// Whether the conflict state has to be read for each open pull request.
pub fn needs_conflicts(s: &Settings) -> bool {
    !s.comment_on_conflict.is_empty() || s.draft_on_conflict || s.assign_users.contains_key("conflicts") || s.unassign_users.contains_key("conflicts")
}

/// Who added each label that starts with the prefix, last: from the events of a pull request
/// (GitHub's `labeled` events). A label without such an event has no known labeler.
pub fn labelers(events: &[serde_json::Value], prefix: &str) -> std::collections::BTreeMap<String, String> {
    let mut out = std::collections::BTreeMap::new();
    for e in events.iter().filter(|e| e["event"] == "labeled") {
        if let (Some(l), Some(who)) = (e["label"]["name"].as_str().filter(|l| l.starts_with(prefix)), e["actor"]["login"].as_str()) {
            out.insert(l.to_string(), who.to_string());
        }
    }
    out
}

fn spec(action: &str) -> ActionSpec {
    ActionSpec { action: action.to_string(), ..Default::default() }
}

fn labels(add: &[String], remove: &[String], toggle: &[String], remove_all: bool) -> Option<ActionSpec> {
    (remove_all || !toggle.is_empty() || !add.is_empty() || !remove.is_empty()).then(|| ActionSpec { add: add.to_vec(), remove: remove.to_vec(), toggle: toggle.to_vec(), remove_all, ..spec("label") })
}

/// The branches a landed pull request is to be backported to: the labels that start with the prefix.
pub fn backport_targets(prefix: &str, labels: &[String]) -> Vec<String> {
    if prefix.is_empty() {
        return Vec::new();
    }
    let mut v: Vec<String> = labels.iter().filter_map(|l| l.strip_prefix(prefix)).filter(|b| !b.is_empty()).map(str::to_string).collect();
    v.sort();
    v.dedup();
    v
}

/// Whether the settings call for any action on `ev` at all, whatever the pull request: what has none is not owed, and costs
/// no read of the pull request. (Only a landing looks at the pull request, for the labels that name a backport.)
pub fn can_apply(s: &Settings, ev: Event) -> bool {
    let probe = PrFacts { labels: vec![format!("{}x", s.backport_label_prefix)], ..Default::default() };
    !actions_for(s, &[ev], &probe).is_empty()
}

/// The actions the settings call for on these events, in a fixed order.
pub fn actions_for(s: &Settings, evs: &[Event], pr: &PrFacts) -> Vec<ActionSpec> {
    let mut out = Vec::new();
    for e in evs {
        let mut add = s.assign_users.get(e.name()).cloned().unwrap_or_default();
        let remove = s.unassign_users.get(e.name()).cloned().unwrap_or_default();
        if *e == Event::Opened && s.assign_author_on_open { add.push("{{ author }}".into()); }
        if !add.is_empty() || !remove.is_empty() {
            out.push(ActionSpec { add_users: add, remove_users: remove, ..spec("assign") });
        }
        match e {
            Event::Opened => {
                if !s.review_users.is_empty() || !s.review_teams.is_empty() || !s.review_member_teams.is_empty() {
                    out.push(ActionSpec {
                        users: s.review_users.clone(), teams: s.review_teams.clone(), member_teams: s.review_member_teams.clone(),
                        random_count: s.review_random_count, ..spec("request_reviews")
                    });
                }
            }
            Event::Entered => out.extend(labels(&s.enter_add, &s.enter_remove, &s.enter_toggle, s.enter_remove_all)),
            Event::Left => out.extend(labels(&s.leave_add, &s.leave_remove, &s.leave_toggle, s.leave_remove_all)),
            Event::Landed => {
                out.extend(labels(&s.land_add, &s.land_remove, &s.land_toggle, s.land_remove_all));
                let to = backport_targets(&s.backport_label_prefix, &pr.labels);
                if !to.is_empty() {
                    out.push(s.pick_action("backport", to));
                }
                match &s.dispatch_on_landing {
                    queue_settings::Dispatch::File(file) if !file.is_empty() => out.push(ActionSpec { workflow: file.clone(), ..spec("github_actions") }),
                    queue_settings::Dispatch::List(list) => out.extend(list.iter().map(|job| ActionSpec {
                        workflow: job.workflow.clone(), git_ref: job.git_ref.clone(), inputs: job.inputs.clone(), ..spec("github_actions")
                    })),
                    _ => {}
                }
                if s.delete_head_after_landing {
                    out.push(spec("delete_head_branch"));
                }
            }
            Event::Conflicts => {
                if !s.comment_on_conflict.is_empty() {
                    out.push(ActionSpec { message: s.comment_on_conflict.clone(), ..spec("comment") });
                }
                if s.draft_on_conflict {
                    out.push(ActionSpec { draft: Some(true), ..spec("edit") });
                }
            }
            Event::Backport => {
                let to = backport_targets(&s.backport_label_prefix, &pr.labels);
                if !to.is_empty() {
                    out.push(s.pick_action("backport", to));
                }
            }
            Event::NewCommits => {
                if s.dismiss_stale_reviews {
                    let reviewers = |selection: &queue_settings::Reviewers| match selection {
                        queue_settings::Reviewers::All(all) => queue_settings::Reviewers::All(*all),
                        queue_settings::Reviewers::Named(users) => queue_settings::Reviewers::Named(
                            users.iter().map(|u| crate::actions::template(u, pr)).collect()
                        ),
                    };
                    out.push(ActionSpec {
                        approved: reviewers(&s.dismiss_approvals), changes_requested: reviewers(&s.dismiss_change_requests),
                        message: s.dismiss_message.clone(), dismiss_when: s.dismiss_when, ..spec("dismiss_reviews")
                    });
                }
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn landing_dispatches_each_file_with_its_own_ref_and_inputs() {
        use crate::actions::{Ctx, Plan, plan};
        let text = "dispatch_on_landing = [{workflow='one.yml'}, {workflow='two.yml', ref='release', inputs={pr='{{number}}'}}]";
        let s: Settings = toml::from_str(text).unwrap();
        s.check_actions().unwrap();
        let p = PrFacts { number: 17, base_ref: "main".into(), ..Default::default() };
        let ctx = Ctx { repo: "o/r".into(), queue_label: String::new(), bot: String::new(), head_ref: String::new() };
        let jobs = actions_for(&s, &[Event::Landed], &p);
        let requests: Vec<_> = jobs.iter().map(|a| {
            let Plan::Do(mut calls) = plan(a, &ctx, &p) else { panic!() };
            let c = calls.remove(0);
            (c.route, c.body.unwrap())
        }).collect();
        assert_eq!(requests, vec![
            (crate::actions::Route::Dispatch("one.yml".into()), serde_json::json!({"ref":"main","inputs":{}})),
            (crate::actions::Route::Dispatch("two.yml".into()), serde_json::json!({"ref":"release","inputs":{"pr":"17"}})),
        ]);
        let invalid: Settings = toml::from_str(&text.replace("number", "numbr")).unwrap();
        let err = invalid.check_actions().unwrap_err();
        assert!(err.contains("numbr") && err.contains("number"));
    }

    fn snap(open: bool, merged: bool, queued: bool, conflicting: bool, head: &str) -> Snap {
        Snap { open, merged, queued, conflicting, head: head.into(), base: String::new(), conflict_head: String::new(), targets: Vec::new() }
    }
    fn seen(prev: Option<&Snap>, now: Snap) -> Snap {
        now.after(prev)
    }
    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| x.to_string()).collect()
    }

    #[test]
    fn an_action_key_is_pinned_by_the_firing_the_event_the_name_and_the_position() {
        assert_eq!(action_key(7, 1700000000, Event::Landed, "label", 1), "7.1700000000.landed.label.1");
        assert_eq!(action_key(7, 3, Event::NewCommits, "dismiss_reviews", 0), "7.3.new_commits.dismiss_reviews.0");
    }

    #[test]
    fn events_are_the_changes_between_two_looks() {
        let base = snap(true, false, false, false, "a");
        assert_eq!(events(None, &base), [Event::Opened]);
        assert_eq!(events(None, &snap(true, false, true, false, "a")), [Event::Opened, Event::Entered]);
        assert!(events(None, &snap(false, false, false, false, "a")).is_empty());
        assert!(events(Some(&base), &base).is_empty());
        assert_eq!(events(Some(&base), &snap(true, false, true, false, "a")), [Event::Entered]);
        assert_eq!(events(Some(&snap(true, false, true, false, "a")), &base), [Event::Left]);
        assert_eq!(events(Some(&snap(true, false, true, false, "a")), &snap(false, false, false, false, "a")), [Event::Left], "closed unmerged");
        assert_eq!(events(Some(&snap(true, false, true, false, "a")), &snap(false, true, false, false, "a")), [Event::Landed]);
        assert!(events(Some(&base), &snap(false, true, false, false, "a")).is_empty(), "merged by hand is not a landing");
        assert_eq!(events(Some(&base), &snap(true, false, false, true, "b")), [Event::Conflicts, Event::NewCommits]);
        assert!(events(Some(&seen(None, snap(true, false, false, true, "a"))), &snap(true, false, false, true, "a")).is_empty(), "already conflicting: said once");
        assert_eq!(events(Some(&seen(None, snap(true, false, false, true, "a"))), &snap(true, false, false, true, "b")), [Event::Conflicts, Event::NewCommits], "a new head that still conflicts is said again, once");
    }

    #[test]
    fn a_conflict_is_said_once_per_head_however_often_the_base_flips_it() {
        let mut last = seen(None, snap(true, false, false, false, "a"));
        let mut said = Vec::new();
        for (conflicting, head) in [(true, "a"), (false, "a"), (true, "a"), (false, "a"), (true, "a"), (true, "b"), (false, "b"), (true, "b")] {
            let now = snap(true, false, false, conflicting, head);
            said.push(events(Some(&last), &now).contains(&Event::Conflicts));
            last = seen(Some(&last), now);
        }
        assert_eq!(said, [true, false, false, false, false, true, false, false]);
    }

    #[test]
    fn refresh_requires_evidence_of_a_push_departure_or_queue_landing() {
        use Event::*;
        let open = snap(true, false, false, true, "h");
        assert_eq!(refresh_events(&open, &[]), [Opened, Conflicts]);
        assert_eq!(refresh_events(&open, &[Left, NewCommits]), [Opened, Conflicts, Left, NewCommits]);
        assert_eq!(refresh_events(&snap(true, false, true, false, "h"), &[Left]), [Opened, Entered]);
        let merged = snap(false, true, false, false, "h");
        assert!(refresh_events(&merged, &[Left, NewCommits]).is_empty());
        assert_eq!(refresh_events(&merged, &[Landed]), [Landed]);
    }

    #[test]
    fn nothing_is_on_by_default_and_each_switch_is_one_action_on_one_event() {
        let d = Settings::default();
        assert!(!active(&d));
        let pr = PrFacts { labels: s(&["backport-release/1", "backport-release/2", "x"]), ..Default::default() };
        let all = [Event::Opened, Event::Entered, Event::Left, Event::Landed, Event::Conflicts, Event::NewCommits];
        assert!(actions_for(&d, &all, &pr).is_empty());
        let on = Settings {
            delete_head_after_landing: true,
            enter_add: s(&["queued"]),
            leave_remove: s(&["queued"]),
            land_add: s(&["shipped"]),
            comment_on_conflict: "please rebase".into(),
            review_users: s(&["ann"]),
            review_teams: s(&["o/core"]),
            dismiss_stale_reviews: true,
            backport_label_prefix: "backport-".into(),
            assign_author_on_open: true,
            draft_on_conflict: true,
            dispatch_on_landing: "release.yml".into(),
            ..Default::default()
        };
        assert!(active(&on) && needs_conflicts(&on) && !needs_conflicts(&d));
        let names = |e: &[Event]| actions_for(&on, e, &pr).iter().map(|a| a.action.clone()).collect::<Vec<_>>();
        assert_eq!(names(&[Event::Opened]), ["assign", "request_reviews"]);
        assert_eq!(names(&[Event::Entered]), ["label"]);
        assert_eq!(names(&[Event::Left]), ["label"]);
        assert_eq!(names(&[Event::Landed]), ["label", "backport", "github_actions", "delete_head_branch"]);
        assert_eq!(names(&[Event::Conflicts]), ["comment", "edit"]);
        assert_eq!(names(&[Event::NewCommits]), ["dismiss_reviews"]);
        let landed = actions_for(&on, &[Event::Landed], &pr);
        assert_eq!(landed[1].branches, s(&["release/1", "release/2"]));
        assert_eq!(landed[0].add, s(&["shipped"]));
        assert_eq!(actions_for(&on, &[Event::Landed], &pr)[2].workflow, "release.yml");
        let one = Settings { land_add: s(&["only"]), ..Default::default() };
        assert_eq!(actions_for(&one, &[Event::Landed, Event::Entered], &pr).len(), 1);
    }

    #[test]
    fn the_labeler_of_a_backport_label_is_the_last_who_added_it() {
        let ev: Vec<serde_json::Value> = serde_json::from_str(r#"[
          {"event":"labeled","label":{"name":"bp-a"},"actor":{"login":"x"}},
          {"event":"unlabeled","label":{"name":"bp-a"},"actor":{"login":"y"}},
          {"event":"labeled","label":{"name":"bp-a"},"actor":{"login":"z"}},
          {"event":"labeled","label":{"name":"other"},"actor":{"login":"w"}},
          {"event":"commented"}]"#).unwrap();
        let m = labelers(&ev, "bp-");
        assert_eq!(m.len(), 1);
        assert_eq!(m["bp-a"], "z");
        assert!(labelers(&[], "bp-").is_empty());
    }

    #[test]
    fn backport_labels_name_their_branch_by_the_prefix() {
        assert_eq!(backport_targets("bp-", &s(&["bp-a", "bp-", "other", "bp-a", "bp-b/c"])), s(&["a", "b/c"]));
        assert!(backport_targets("", &s(&["bp-a"])).is_empty());
    }

    #[test]
    fn a_backport_label_put_on_a_landed_pull_request_after_it_landed_is_seen() {
        let set: Settings = toml::from_str("backport_label_prefix = \"backport-\"").unwrap();
        let before = Snap { open: false, merged: true, targets: s(&["rel"]), ..Default::default() };
        let after = Snap { open: false, merged: true, targets: s(&["rel", "rel/2"]), ..Default::default() };
        assert_eq!(events(Some(&before), &after), [Event::Backport]);
        assert!(events(Some(&after), &after).is_empty(), "no new label, no event");
        let pr = PrFacts { labels: s(&["backport-rel", "backport-rel/2"]), ..Default::default() };
        let a = actions_for(&set, &[Event::Backport], &pr);
        assert_eq!(a.iter().map(|x| x.action.as_str()).collect::<Vec<_>>(), ["backport"]);
        assert_eq!(a[0].branches, s(&["rel", "rel/2"]));
        assert!(can_apply(&set, Event::Backport), "the probe carries a backport label");
        assert!(!can_apply(&Settings::default(), Event::Backport), "without the prefix nothing to do");
    }
}
