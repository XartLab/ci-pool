//! Commands kept until their pull request merges, and the vouch of a queue command: a push after
//! `queue` voids it unless the pull request still changes the same things (decided by content,
//! `Io::same_change`, never by who pushed).
use super::wire::Path;
use super::actions_io::{plain, Io};
use super::commands_io::{guarded, has_label, is_open, log, merged, num, ts, Seen};
use crate::commands::{self, Control, Memory};
use crate::owed::CmdOwed;
use queue_settings::{ActionSpec, Settings};
use serde_json::{json, Value};

pub fn waiting_and_pushes(io: &mut Io, set: &Settings, dir: &str, mem: &mut Memory, items: &[Value], fails: &mut Vec<u64>) -> Vec<String> {
    let repo = io.ctx.repo.clone();
    let mut lines = Vec::new();
    for p in items {
        let Some(pr) = num(p) else { continue };
        let at = p["head"]["sha"].as_str().unwrap_or("").to_string();
        let mut said = Vec::new();
        guarded(mem, &mut said, &repo, pr, &at, |mem| {
            if !is_open(p) {
                if mem.waiting.contains_key(&pr) {
                    if merged(p) {
                        lines.extend(serve_waiting(mem, pr));
                    } else {
                        mem.waiting.remove(&pr);
                    }
                }
                mem.queued_head.remove(&pr);
            } else if let Some(queued) = mem.queued_head.get(&pr).cloned() {
                let head = p["head"]["sha"].as_str().unwrap_or("").to_string();
                if !has_label(p, &set.label) {
                    mem.queued_head.remove(&pr);
                } else if head != queued {
                    // A push voids the command unless the pull request still changes the same things
                    // (the base merged in, a rebase, the queue's own squash): decided by content, not by who pushed
                    // and not by a commit the queue remembers pushing, which a later push can restore.
                    if io.same_change(p["base"]["ref"].as_str().unwrap_or(""), &queued, &head) {
                        mem.queued_head.insert(pr, head);
                    } else {
                        match void_queued(io, dir, mem, pr, &head, &repo) {
                            Some(l) => lines.extend(l),
                            None => fails.push(pr),
                        }
                    }
                }
            }
        });
        lines.extend(said);
    }
    lines
}

/// The commands kept for a merge that has happened become commands owed, in one step and with no request: from here
/// each is run, retried through a limit or a failure, judged again in full and answered by the commands' own pass
/// (`serve_cmds`), which keeps it on disk until it is done. What does not fit in the memory's limit of commands owed
/// stays kept and goes in a later pass.
fn serve_waiting(mem: &mut Memory, pr: u64) -> Vec<String> {
    let mut lines = Vec::new();
    for (id, text, by) in mem.waiting.remove(&pr).unwrap_or_default() {
        if mem.cmds.contains_key(&id) {
            continue;
        }
        if mem.cmds.len() >= crate::owed::CMDS_MAX {
            mem.waiting.entry(pr).or_default().push((id, text, by));
            continue;
        }
        lines.push(format!("#{pr}: `{}` asked by `{}` is owed now that the pull request merged", plain(&text), plain(&by)));
        mem.cmds.insert(id, CmdOwed { pr, by, text, ..Default::default() });
    }
    lines
}

fn void_queued(io: &mut Io, dir: &str, mem: &mut Memory, pr: u64, head: &str, repo: &str) -> Option<Vec<String>> {
    let f = io.facts(pr).ok()?;
    let pusher = io.get(&Path::repo(&repo).then("/commits").seg(&head)).ok().and_then(|c| c["author"]["login"].as_str().map(plain)).unwrap_or_else(|| "someone".into());
    let done = io.act_result(&ActionSpec { action: "dequeue".into(), ..Default::default() }, &f);
    // A label that could not be taken off stays owed: the command is still held and the next pass tries again.
    if io.write && !done.went() {
        return None;
    }
    let out = done.text();
    if io.write {
        mem.say(pr, &format!("void.{head}"), &format!("The queue command is void: `{pusher}` pushed a commit after it was given, and it vouched only for the commits that were there ({out})."));
        log(io.write, dir, &commands::log_line(ts(), repo, pr, "dequeue", "push", &pusher, 0, &f.author, true));
    }
    mem.queued_head.remove(&pr);
    Some(vec![format!("{repo}#{pr}: taken out of the queue: `{pusher}` pushed after the queue command")])
}

/// The most pull requests without the label that get the pre-enqueue box in one pass
/// (`queue_controls_unlabelled`); the rest wait for the next pass.
pub(crate) const CONTROLS_UNLABELLED_MAX: usize = 10;

/// The queue check boxes on the pull requests that carry the label, and the pre-enqueue box on
/// the open ones that do not: ticking it asks for the queue, and the entry rules still decide
/// (one comment per open pull request; the tick is taken as an owed command (`CmdOwed::tick`,
/// keyed by the comment with the boxes) and saved before anything is done for it; when that
/// cannot be saved the comment is left over (the cursor stays behind it).
pub(super) fn controls(io: &mut Io, set: &Settings, dir: &str, mem: &mut Memory, seen: &[Seen], items: &[Value], fails: &mut Vec<u64>, left: &mut Vec<(u64, String)>) -> Vec<String> {
    if !set.queue_controls_comment {
        return Vec::new();
    }
    let repo = io.ctx.repo.clone();
    let mut lines = Vec::new();
    let mut fresh = 0;
    for p in items.iter().filter(|p| is_open(p)) {
        let Some(n) = num(p) else { continue };
        let at = p["head"]["sha"].as_str().unwrap_or("").to_string();
        let mut said = Vec::new();
        guarded(mem, &mut said, &repo, n, &at, |mem| {
            let left = has_label(p, &set.dequeued_label);
            match mem.controls.get(&n).copied() {
                // Past the bound this pass: the pull request is left unread, so the next pass reads it again.
                None if set.queue_controls_unlabelled && fresh >= CONTROLS_UNLABELLED_MAX && !has_label(p, &set.label) => fails.push(n),
                None if has_label(p, &set.label) || set.queue_controls_unlabelled => {
                    let labelled = has_label(p, &set.label);
                    if !labelled {
                        fresh += 1;
                    }
                    let what = if labelled { "the queue check boxes" } else { "the pre-enqueue check box" };
                    lines.push(format!("{repo}#{n}: would post {what}"));
                    if io.write {
                        match io.send("POST", &Path::repo(&repo).then("/issues").num(n).then("/comments"), Some(json!({"body": commands::controls_body(left)}))) {
                            Ok((201, v)) => {
                                mem.controls.insert(n, (v["id"].as_u64().unwrap_or(0), left));
                            }
                            _ => fails.push(n),
                        }
                    }
                }
                Some((id, shows)) if shows != left && io.write => match io.send("PATCH", &Path::repo(&repo).then("/issues/comments").num(id), Some(json!({"body": commands::controls_body(left)}))) {
                    Ok((s, _)) if (200..300).contains(&s) => {
                        mem.controls.insert(n, (id, left));
                    }
                    _ => fails.push(n),
                },
                _ => {}
            }
        });
        lines.extend(said);
    }
    for (n, (id, _)) in mem.controls.clone() {
        let Some((c, t)) = seen.iter().find(|c| c.id == id).and_then(|c| commands::ticked(&c.body).map(|t| (c, t))) else { continue };
        if mem.ticked.get(&id) == Some(&c.updated) {
            continue;
        }
        let name = if t == Control::Requeue { "requeue" } else { "queue" };
        if !io.write {
            lines.push(format!("{repo}#{n}: check box `{name}` would be run"));
            continue;
        }
        if mem.cmds.contains_key(&id) || mem.cmds.len() >= crate::owed::CMDS_MAX {
            left.push((id, c.updated.clone()));
            continue;
        }
        let (cmds_before, ticked_before) = (mem.cmds.clone(), mem.ticked.get(&id).cloned());
        mem.cmds.insert(id, CmdOwed { pr: n, text: name.to_string(), tick: true, reset: true, ..Default::default() });
        mem.ticked.insert(id, c.updated.clone());
        if let Err(e) = super::commands_io::checkpoint(io, dir, mem) {
            mem.cmds = cmds_before;
            match ticked_before {
                Some(u) => mem.ticked.insert(id, u),
                None => mem.ticked.remove(&id),
            };
            left.push((id, c.updated.clone()));
            lines.push(format!("{repo}#{n}: check box `{name}` not taken, the record of it could not be written: {e}"));
            continue;
        }
        lines.push(format!("{repo}#{n}: check box `{name}` is owed"));
    }
    lines
}
