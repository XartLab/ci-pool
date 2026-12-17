//! What is written back to a pull request after the work is done, kept in the memory until it is
//! written: replies and reactions (`Memory.outbox`), the one comment per pull request that lists
//! what the switches did (`Memory.reports`), and the refs kept for squashed heads. Every write
//! counts against the budget (`writes_per_minute`, `writes_per_hour`); what does not fit waits for
//! the next pass, what a person waits on first and one write for each pull request in turn, and
//! GitHub saying "too often" stops all of it until the time it names (kept in the memory file).
//! Each write is marked as being sent and saved before the request, and marked done (removed)
//! and saved after it: one found marked after a stop first looks whether it went through (a reply
//! by its marker among the comments written since, a reaction among the comment's reactions).
use super::wire::Path;
use super::actions_io::Io;
use super::fail::Fail;
use super::commands_io::checkpoint;
use crate::commands::Memory;
use crate::owed::{mark, OWED_TRIES};
use serde_json::json;

/// The marker of the comment that lists what the switches did.
pub const REPORT_MARK: &str = "<!-- ci-pool:switches -->";
/// Days a squashed pull request's old head is kept.
pub const BACKUP_DAYS: u64 = 30;
/// Refs removed in one pass at most.
const PRUNE_PER_PASS: usize = 5;

fn ok(s: u16) -> bool {
    (200..300).contains(&s)
}

/// Whether an earlier try of `o` (marked as sent at `o.sending`) went through.
fn already_there(io: &mut Io, o: &crate::owed::Out) -> Result<bool, Fail> {
    let repo = io.ctx.repo.clone();
    if o.react > 0 {
        let list = io.pages("reactions of the comment", &Path::repo(&repo).then("/issues/comments").num(o.react).then("/reactions"))?;
        let bot = io.ctx.bot.clone();
        // A reaction is ours when its own author is the account of the token, whatever kind of account that is.
        let ours = |r: &serde_json::Value| r["user"]["login"].as_str().is_some_and(|l| super::actions_io::is_account(l, &bot));
        return Ok(list.iter().any(|r| r["content"] == o.text && ours(r)));
    }
    Ok(io.marked_comment(o.pr, &mark("reply", &o.key), o.sending)?.is_some())
}

/// Write what the outbox holds, as far as the budget allows. A write that fails is tried again on
/// a later pass and dropped (and said) after `OWED_TRIES`.
pub(super) fn drain(io: &mut Io, dir: &str, mem: &mut Memory) -> Vec<String> {
    let mut lines = Vec::new();
    if !io.write {
        return lines;
    }
    let repo = io.ctx.repo.clone();
    // A stop's answers first, then what a person must read, in the order it was asked for, then the reactions.
    let keys: Vec<String> = mem.outbox.iter().filter(|o| o.stop).chain(mem.outbox.iter().filter(|o| !o.stop && o.react == 0)).chain(mem.outbox.iter().filter(|o| !o.stop && o.react > 0)).map(|o| o.key.clone()).collect();
    for key in keys {
        let Some(pos) = mem.outbox.iter().position(|o| o.key == key) else { continue };
        io.ack = mem.outbox[pos].react > 0;
        let room = io.room(1);
        io.ack = false;
        if !room {
            // Only this kind has no room (a pause or the whole budget stops both, and each is then asked in turn).
            continue;
        }
        let mut o = mem.outbox[pos].clone();
        if o.sending > 0 {
            match already_there(io, &o) {
                Ok(true) => {
                    mem.outbox.remove(pos);
                    continue;
                }
                Ok(false) => {}
                Err(e) if e.is_later() => break,
                Err(_) => continue,
            }
        }
        let (path, body) = if o.react > 0 {
            (Path::repo(&repo).then("/issues/comments").num(o.react).then("/reactions"), json!({"content": o.text}))
        } else {
            (Path::repo(&repo).then("/issues").num(o.pr).then("/comments"), json!({"body": format!("{}\n\n{}", o.text, mark("reply", &o.key))}))
        };
        // Marked as being sent, and saved, before the request.
        let before = mem.outbox[pos].clone();
        o.sending = io.now();
        mem.outbox[pos] = o.clone();
        if let Err(e) = checkpoint(io, dir, mem) {
            // Nothing is written that a restart could not tell it had written.
            mem.outbox[pos] = before;
            lines.push(format!("{repo}#{}: an answer was not written, the record that it is being written could not be saved: {e}", o.pr));
            break;
        }
        io.ack = o.react > 0;
        let sent = io.send("POST", &path, Some(body));
        io.ack = false;
        let gone = |x: &crate::owed::Out| mem_key(x) == key;
        match sent {
            Ok((s, _)) if ok(s) => mem.outbox.retain(|x| !gone(x)),
            // The comment a reaction was for is gone.
            Ok((404, _)) if o.react > 0 => mem.outbox.retain(|x| !gone(x)),
            Err(e) if e.is_later() => {
                unmark(mem, &key);
                let _ = checkpoint(io, dir, mem);
                break;
            }
            Ok((s, v)) if Io::limited(s, &v) => {
                unmark(mem, &key);
                let _ = checkpoint(io, dir, mem);
                break;
            }
            other => {
                // A refusal means nothing was written; no answer at all may mean it was.
                let certain = match &other {
                    Ok((s, _)) => (400..500).contains(s),
                    Err(e) => e.nothing_sent(),
                };
                if let Some(x) = mem.outbox.iter_mut().find(|x| mem_key(x) == key) {
                    x.tries += 1;
                    if certain {
                        x.sending = 0;
                    }
                    if x.tries >= OWED_TRIES {
                        let said = format!("{repo}#{}: an answer could not be written in {} tries ({}); dropped", x.pr, x.tries, other.map(|(s, _)| s.to_string()).unwrap_or_else(|e| e.msg));
                        mem.gave_up.push(said.clone());
                        lines.push(said);
                        mem.outbox.retain(|x| !gone(x));
                    }
                }
            }
        }
    }
    // What each request leaves behind (the entry gone, the budget's times) is saved by the mark of the
    // next one, which is saved before its request, and by this save after the last. A stop in between
    // leaves an entry marked as being sent: it first looks whether it went through.
    let _ = checkpoint(io, dir, mem);
    while mem.gave_up.len() > 50 {
        mem.gave_up.remove(0);
    }
    lines
}

fn mem_key(o: &crate::owed::Out) -> String {
    o.key.clone()
}

fn unmark(mem: &mut Memory, key: &str) {
    if let Some(x) = mem.outbox.iter_mut().find(|x| x.key == key) {
        x.sending = 0;
    }
}

/// Write the comment of each pull request whose report has new lines: edited in place, found by
/// its marker when the memory does not know it (a lost answer), posted otherwise.
pub(super) fn flush_reports(io: &mut Io, dir: &str, mem: &mut Memory) {
    if !io.write {
        return;
    }
    let repo = io.ctx.repo.clone();
    for n in mem.report_due.clone() {
        let Some((id, lines)) = mem.reports.get(&n).cloned() else {
            mem.report_due.retain(|x| *x != n);
            continue;
        };
        if !io.room(1) {
            return;
        }
        let body = format!("{REPORT_MARK}\n**What the queue's switches did on this pull request**\n\n{}", lines.iter().map(|l| format!("- {l}")).collect::<Vec<_>>().join("\n"));
        let mut id = id;
        if id != 0 {
            match io.send("PATCH", &Path::repo(&repo).then("/issues/comments").num(id), Some(json!({"body": body}))) {
                Ok((s, _)) if ok(s) => {
                    mem.report_due.retain(|x| *x != n);
                    continue;
                }
                Ok((404, _)) => id = 0,
                _ => continue,
            }
        }
        if id == 0 {
            // A first try posts without looking; one marked as being sent looks among what was written since.
            let since = mem.report_sending.get(&n).copied().unwrap_or(0);
            // A look that fails is an error: the report is neither posted again nor taken for not there.
            let list = if since > 0 {
                match io.pages("comments of the pull request", &Path::repo(&repo).then("/issues").num(n).then("/comments").query("since", &crate::commands::rfc(since.saturating_sub(300) as i64))) {
                    Ok(l) => l,
                    Err(_) => continue,
                }
            } else {
                Vec::new()
            };
            if let Some(found) = super::actions_io::ours(&list, &io.ctx.bot, REPORT_MARK) {
                if io.send("PATCH", &Path::repo(&repo).then("/issues/comments").num(found), Some(json!({"body": body}))).is_ok_and(|(s, _)| ok(s)) {
                    if let Some(e) = mem.reports.get_mut(&n) {
                        e.0 = found;
                    }
                    mem.report_due.retain(|x| *x != n);
                    mem.report_sending.remove(&n);
                }
                continue;
            }
            let was = mem.report_sending.get(&n).copied();
            mem.report_sending.insert(n, io.now());
            if checkpoint(io, dir, mem).is_err() {
                match was {
                    Some(t) => mem.report_sending.insert(n, t),
                    None => mem.report_sending.remove(&n),
                };
                continue;
            }
            if let Ok((201, v)) = io.send("POST", &Path::repo(&repo).then("/issues").num(n).then("/comments"), Some(json!({"body": body}))) {
                if let Some(e) = mem.reports.get_mut(&n) {
                    e.0 = v["id"].as_u64().unwrap_or(0);
                }
                mem.report_due.retain(|x| *x != n);
                mem.report_sending.remove(&n);
                let _ = checkpoint(io, dir, mem);
            }
        }
    }
}

/// Keep the refs the squashes made, and remove the ones older than `BACKUP_DAYS`, a few a pass.
/// What the memory does not know (a lost file, a stop between making a ref and saving it) is
/// found by listing the refs under `refs/ci-pool/squashed/` (once after the memory was lost and before each squash command): its age counts from
/// when it was first seen, so nothing is left behind for ever.
pub(super) fn backups(io: &mut Io, mem: &mut Memory) {
    mem.backups.append(&mut io.backups);
    while mem.backups.len() > 2000 {
        mem.backups.remove(0);
    }
    if !io.write {
        return;
    }
    let now = io.now();
    let repo = io.ctx.repo.clone();
    if mem.relist {
        if let Ok(v) = io.get(&Path::repo(&repo).then("/git/matching-refs/ci-pool/squashed/")) {
            mem.backups_listed = now;
            mem.relist = false;
            for r in v.as_array().into_iter().flatten().filter_map(|r| r["ref"].as_str()) {
                let spec = format!("{repo}|{r}");
                if !mem.backups.iter().any(|(s, _)| *s == spec) {
                    mem.backups.push((spec, now));
                }
            }
        }
    }
    let mut removed = 0;
    for (spec, at) in mem.backups.clone() {
        if at + BACKUP_DAYS * 86400 > now {
            continue;
        }
        let Some((r, full)) = spec.split_once('|') else {
            mem.backups.retain(|(s, _)| *s != spec);
            continue;
        };
        if removed >= PRUNE_PER_PASS || !io.room(1) {
            break;
        }
        removed += 1;
        // 404 and 422: it is gone already.
        // A name no reference can have is written to nothing, and is forgotten.
        let Ok(path) = Path::repo(r).then("/git").file(full) else {
            mem.backups.retain(|(s, _)| *s != spec);
            continue;
        };
        if io.send("DELETE", &path, None).is_ok_and(|(s, _)| ok(s) || s == 404 || s == 422) {
            mem.backups.retain(|(s, _)| *s != spec);
        }
    }
}
