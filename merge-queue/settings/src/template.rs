//! Configuration and rendering use the same vocabulary and scan only the original text.
use super::{ActionSpec, Settings};

const NAMES: &[&str] = &["author", "number", "title", "body", "base", "head", "assignees", "approvers", "labels", "destination_branch"];

pub fn distance(a: &str, b: &str) -> usize {
    let mut row: Vec<_> = (0..=b.chars().count()).collect();
    for (i, x) in a.chars().enumerate() {
        let mut diagonal = row[0];
        row[0] = i + 1;
        for (j, y) in b.chars().enumerate() {
            let above = row[j + 1];
            row[j + 1] = (diagonal + usize::from(x != y)).min(above.min(row[j]) + 1);
            diagonal = above;
        }
    }
    row[row.len() - 1]
}

fn parts(text: &str) -> impl Iterator<Item = (&str, Option<&str>)> {
    let mut rest = text;
    std::iter::from_fn(move || {
        if rest.is_empty() { return None; }
        let Some((literal, after)) = rest.split_once("{{") else { return Some((std::mem::take(&mut rest), None)) };
        let Some((name, tail)) = after.split_once("}}") else { return Some((std::mem::take(&mut rest), None)) };
        rest = tail;
        Some((literal, Some(name.trim())))
    })
}

pub fn render(text: &str, mut append: impl FnMut(&mut String, &str)) -> String {
    let mut out = String::with_capacity(text.len());
    for (literal, name) in parts(text) {
        out.push_str(literal);
        if let Some(name) = name { append(&mut out, name); }
    }
    out
}

fn validate(key: &str, text: &str, copy: bool) -> Result<(), String> {
    for name in parts(text).filter_map(|(_, name)| name) {
        if !NAMES.contains(&name) || (!copy && name == "destination_branch") {
            let near = NAMES.iter().filter(|&&k| copy || k != "destination_branch").min_by_key(|k| distance(name, k)).unwrap();
            return Err(format!("queue.{key} unknown template name `{name}` | did you mean `{near}`?"));
        }
    }
    Ok(())
}

fn check_permission(key: &str, level: &str) -> Result<(), String> {
    if level.eq_ignore_ascii_case("anyone") || super::Perm::parse(level).is_some() { return Ok(()); }
    Err(format!("queue.{key} unknown permission `{level}` | use none, read, triage, write, maintain or admin"))
}

impl Settings {
    pub fn check_actions(&self) -> Result<(), String> {
        let style = &self.backport_merge_conflict_style;
        if !style.is_empty() && style != "ours" && style != "theirs" {
            return Err(format!("queue.backport_merge_conflict_style is `{style}` | use empty, ours or theirs (`union` needs a text merge of file contents, which this tool does not do)"));
        }
        if self.backport_label_conflicts.iter().any(|l| l.trim().is_empty()) {
            return Err("queue.backport_label_conflicts holds an empty label".into());
        }
        check_permission("commands_permission", &self.commands_permission)?;
        for (command, level) in &self.command_permissions {
            check_permission("command_permissions", level).map_err(|e| format!("{e} (command `{command}`)"))?;
        }
        for (key, selection) in [("dismiss_approvals", &self.dismiss_approvals), ("dismiss_change_requests", &self.dismiss_change_requests)] {
            if let super::Reviewers::Named(users) = selection {
                for user in users {
                    for name in parts(user).filter_map(|(_, name)| name) {
                        if name != "author" { return Err(format!("queue.{key} unknown person `{name}` | did you mean `author`?")); }
                    }
                }
            }
        }
        validate("comment_on_conflict", &self.comment_on_conflict, false)?;
        validate("dismiss_message", &self.dismiss_message, false)?;
        if let super::Dispatch::List(list) = &self.dispatch_on_landing {
            for (i, job) in list.iter().enumerate() {
                if job.workflow.trim().is_empty() { return Err(format!("queue.dispatch_on_landing entry {} needs a workflow file", i + 1)); }
                for value in std::iter::once(&job.git_ref).chain(job.inputs.values()) {
                    validate("dispatch_on_landing", value, false).map_err(|e| format!("{e} (entry {})", i + 1))?;
                }
            }
        }
        for user in &self.review_users { validate("review_users", user, false)?; }
        for team in &self.review_member_teams {
            if team.split('/').count() > 2 || team.split('/').any(|s| s.trim().is_empty() || s == "." || s == "..") {
                return Err(format!("queue.review_member_teams invalid team `{team}` | use team or org/team"));
            }
        }
        for (key, events) in [("assign_users", &self.assign_users), ("unassign_users", &self.unassign_users)] {
            for (event, users) in events {
                if !matches!(event.as_str(), "opened" | "entered" | "left" | "landed" | "conflicts" | "new_commits") {
                    return Err(format!("queue.{key} unknown event `{event}` | use opened, entered, left, landed, conflicts or new_commits"));
                }
                for user in users {
                    for name in parts(user).filter_map(|(_, name)| name) {
                        let names = ["author", "assignees", "approvers", "merged_by"];
                        if !names.contains(&name) {
                            let near = names.iter().min_by_key(|k| distance(name, k)).unwrap();
                            return Err(format!("queue.{key} unknown person `{name}` | did you mean `{near}`?"));
                        }
                    }
                }
            }
        }
        for (key, text) in [("copy_title", &self.copy_title), ("copy_body", &self.copy_body), ("backport_title", &self.backport_title), ("backport_body", &self.backport_body)] {
            validate(key, text, true)?;
        }
        Ok(())
    }

    pub fn pick_action(&self, kind: &str, branches: Vec<String>) -> ActionSpec {
        let (title, body) = self.pick_text(kind);
        ActionSpec {
            action: kind.into(), branches, title: title.into(), body: body.into(),
            ignore_conflicts: self.backport_ignore_conflicts,
            label_conflicts: self.backport_label_conflicts.clone(),
            merge_conflict_style: self.backport_merge_conflict_style.clone(),
            report_mode: self.backport_report_mode,
            ..Default::default()
        }
    }

    fn pick_text(&self, kind: &str) -> (&str, &str) {
        if kind == "backport" { (&self.backport_title, &self.backport_body) } else { (&self.copy_title, &self.copy_body) }
    }

    pub fn pick_needs_people(&self, kind: &str) -> bool {
        let (title, body) = self.pick_text(kind);
        parts(title).chain(parts(body)).any(|(_, name)| matches!(name, Some("assignees" | "approvers")))
    }
}
