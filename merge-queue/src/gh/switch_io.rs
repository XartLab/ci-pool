//! The fixed switches over the pull requests that changed. What a pull request looked like at the
//! last look and what it looks like now give events; an event is written into the memory as work
//! the pull request still owes, and leaves it only when each action is done or has failed for
//! good (retried a few times with a growing wait, then said on the pull request, in the log and
//! to `doctor`). A pull request missing from the list did not change and is never taken for closed.
use super::wire::Path;
use super::actions_io::{plain, Io};
use super::fail::{Act, Fail};
use super::commands_io::{guarded, has_label, is_open, log, merged, num, permission, ts};
use super::outbox_io;
use crate::commands::{self, settle, Memory, Owed, Restrict, Settled, Who};
use crate::switches::{self, Event, Snap};
use queue_settings::Settings;
use serde_json::Value;

/// Queued pull requests whose conflict state is read again after their base moved, a pass.
pub const RESCAN_PER_PASS: usize = 50;
/// Landed pull requests kept watched for backport labels put on them later: when there are more, the
/// lowest-numbered are dropped and do not get the backport a later label would name.
pub const MERGED_SNAPS_MAX: usize = 100;
/// Pull requests whose owed actions are served in one pass (each reads the pull request in full): the rest are
/// served in the passes after, the ones due longest ago first.
pub const SERVE_OWED_PER_PASS: usize = 50;

/// An event the settings call no action for is not owed: it would read the pull request, and save the memory,
/// to find that out.
fn owe(set: &Settings, mem: &mut Memory, n: u64, mut evs: Vec<Event>) {
    evs.retain(|e| switches::can_apply(set, *e));
    if evs.is_empty() {
        return;
    }
    let fresh = mem.owed.get(&n).is_none_or(|o| o.id == 0);
    if fresh {
        // Above the clock and above the last: a memory file that was lost does not start again
        // at 1 and give a new firing the id (and the comment markers) of an old one.
        let clock = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
        mem.seq = (mem.seq + 1).max(clock);
    }
    let id = mem.seq;
    let o = mem.owed.entry(n).or_default();
    if fresh {
        o.id = id;
    }
    for e in evs {
        if !o.events.contains(&e) {
            o.events.push(e);
        }
    }
}

/// Keep the identity and sent markers of unfinished work. A settled firing gets a fresh key.
pub(super) fn refresh(set: &Settings, mem: &mut Memory, n: u64, now: &Snap) {
    let observed = mem.replay.get(&n).map_or(&[][..], Vec::as_slice);
    owe(set, mem, n, switches::refresh_events(now, observed));
    if let Some(pending) = mem.owed.get_mut(&n) { pending.next = 0; }
}

/// The base branches that moved since the last look: their queued pull requests are put on the
/// list to be read again (a pull request starts to conflict when its base moves, which does not
/// change the pull request, so the list of changed pull requests never shows it).
fn base_moves(io: &mut Io, mem: &mut Memory) {
    let repo = io.ctx.repo.clone();
    let mut bases: Vec<String> = mem.snaps.values().filter(|s| s.queued && !s.base.is_empty()).map(|s| s.base.clone()).collect();
    bases.sort();
    bases.dedup();
    bases.truncate(50);
    mem.bases.retain(|b, _| bases.contains(b));
    for b in bases {
        let Ok(v) = super::wire::ref_url(&repo, super::wire::Ref::Read, &b).map_err(Fail::other).and_then(|u| io.get(&u)) else { continue };
        let sha = v["object"]["sha"].as_str().unwrap_or("").to_string();
        if mem.bases.insert(b.clone(), sha.clone()).is_some_and(|old| old != sha) {
            let hit: Vec<u64> = mem.snaps.iter().filter(|(_, s)| s.queued && s.base == b).map(|(n, _)| *n).collect();
            for n in hit {
                if !mem.scan.contains(&n) {
                    mem.scan.push(n);
                }
            }
        }
    }
}

/// Run the switches over `items` (the pull requests that changed). Numbers of the pull requests
/// that could not be dealt with go to `fails`. The first look only notes the state, and reads the
/// conflict state of the queued ones instead of assuming it.
pub(super) fn switch_pass(io: &mut Io, set: &Settings, dir: &str, mem: &mut Memory, items: Option<&[Value]>, fails: &mut Vec<u64>) -> Vec<String> {
    if !switches::active(set) {
        mem.reset_switches();
        return Vec::new();
    }
    let Some(items) = items else { return Vec::new() };
    let repo = io.ctx.repo.clone();
    let first = !mem.switches_ready;
    let mut out = Vec::new();
    let conflicts = switches::needs_conflicts(set);
    // Read again: the ones GitHub had not worked out, and the queued ones whose base moved (a few a pass).
    let mut work: Vec<Value> = items.to_vec();
    let mut pending: Vec<u64> = mem.recheck.keys().copied().chain(mem.scan.iter().copied()).collect();
    pending.sort_unstable();
    pending.dedup();
    pending.truncate(RESCAN_PER_PASS);
    mem.scan.retain(|n| !pending.contains(n));
    for n in pending {
        if work.iter().any(|p| num(p) == Some(n)) {
            continue;
        }
        match io.get(&Path::repo(&repo).then("/pulls").num(n)) {
            Ok(v) => work.push(v),
            Err(_) => {
                mem.scan.push(n);
                fails.push(n);
            }
        }
    }
    for p in &work {
        let Some(n) = num(p) else { continue };
        let head = p["head"]["sha"].as_str().unwrap_or("").to_string();
        guarded(mem, &mut out, &repo, n, &head, |mem| look(io, set, mem, p, n, first, conflicts, fails));
    }
    mem.switches_ready = true;
    if conflicts {
        base_moves(io, mem);
    }
    let now = io.now();
    out.extend(serve_owed(io, set, dir, mem, now));
    out
}

/// The branches of a backport label that may be acted on: the label was added by someone who is
/// allowed to give the `backport` command. `Err` when that cannot be read (tried again).
fn authorized_backports(io: &mut Io, set: &Settings, n: u64, branches: &[String]) -> Result<Vec<String>, Fail> {
    let repo = io.ctx.repo.clone();
    let events = io.pages("events of the pull request", &Path::repo(&repo).then("/issues").num(n).then("/events"))?;
    let who = switches::labelers(&events, &set.backport_label_prefix);
    let restrict = Restrict::of(set);
    let mut ok = Vec::new();
    for b in branches {
        let Some(login) = who.get(&format!("{}{b}", set.backport_label_prefix)).cloned() else { continue };
        let perm = permission(io, &login, super::commands_io::PERM_FRESH)?;
        if commands::allowed("backport", &Who { login, perm, fork_author: false }, &restrict).is_ok() {
            ok.push(b.clone());
        }
    }
    Ok(ok)
}

/// What is worth telling the pull request: the actions that change things beyond a label.
fn reportable(action: &str) -> bool {
    !matches!(action, "label" | "assign" | "request_reviews" | "comment" | "edit" | "queue" | "dequeue")
}

/// A short key for one action of one firing: what its comment is marked with and what the record
/// of what is done is kept under.
/// Do the actions the pull requests owe whose time has come. Each action that is done is written
/// to disk before the next one starts.
fn serve_owed(io: &mut Io, set: &Settings, dir: &str, mem: &mut Memory, now: u64) -> Vec<String> {
    let mut out = Vec::new();
    let mut due: Vec<(u64, u64)> = mem.owed.iter().filter(|(_, o)| o.next <= now).map(|(n, o)| (o.next, *n)).collect();
    due.sort_unstable();
    for (_, n) in due.into_iter().take(SERVE_OWED_PER_PASS) {
        let Some(o) = mem.owed.get(&n).cloned() else { continue };
        let head = mem.snaps.get(&n).map(|s| s.head.clone()).unwrap_or_default();
        let repo = io.ctx.repo.clone();
        let mut said = Vec::new();
        if guarded(mem, &mut said, &repo, n, &head, |mem| serve_one(io, set, dir, mem, n, o, now, &mut out)).is_none() {
            // What panicked is not tried again: it is given up, said, and the pull request goes on.
            if mem.owed.remove(&n).is_some() {
                mem.gave_up.push(format!("{repo}#{n}: the switches stopped on an error the queue does not understand; given up"));
            }
        }
        out.extend(said);
        if io.write {
            let _ = super::commands_io::checkpoint(io, dir, mem);
        }
    }
    out
}

#[allow(clippy::too_many_arguments)]
fn serve_one(io: &mut Io, set: &Settings, dir: &str, mem: &mut Memory, n: u64, mut o: Owed, now: u64, out: &mut Vec<String>) {
    let repo = io.ctx.repo.clone();
    let (mut failed, mut deferred, mut lines, mut bad) = (0usize, 0usize, Vec::new(), Vec::new());
    match io.facts_full(n) {
        // A limit held the read: nothing is consumed and no try is counted.
        Err(e) if e.is_later() => deferred = 1,
        Err(e) => {
            failed = 1;
            bad.push(format!("the pull request could not be read: {}", plain(&e.msg)));
        }
        Ok(facts) => {
            let mut todo = Vec::new();
            for ev in o.events.clone() {
                let mut seen: std::collections::BTreeMap<String, usize> = Default::default();
                for a in switches::actions_for(set, &[ev], &facts) {
                    let nth = seen.entry(a.action.clone()).or_default();
                    todo.push((switches::action_key(n, o.id, ev, &a.action, *nth), a));
                    *nth += 1;
                }
            }
            for (key, a) in todo {
                if o.done.contains(&key) {
                    continue;
                }
                let dispatch = a.action == "github_actions";
                // A dispatch is sent at most once: it was marked as sent, and its answer was not seen.
                if dispatch && o.done.contains(&format!("sent:{key}")) {
                    o.done.push(key.clone());
                    report(mem, n, &["github_actions: the request may not have been sent (its answer was lost, and it is not repeated in case it was). To send it again, run the workflow by hand or dispatch it with the GitHub CLI: gh workflow run <workflow> --repo <repo>".to_string()]);
                    if let Err(e) = persist(io, dir, mem, n, &o) {
                        out.push(format!("{repo}#{n}: cannot save what was done: {e}"));
                    }
                    continue;
                }
                // A comment's earlier try may have posted it: its search starts at the time marked.
                let tag = format!("sending:{key}@");
                io.sending_since = o.done.iter().find_map(|d| d.strip_prefix(&tag)).and_then(|t| t.parse().ok()).unwrap_or(0);
                if a.action == "comment" && io.sending_since == 0 {
                    o.done.push(format!("{tag}{now}"));
                    io.sending_since = 0;
                    // Nothing is sent until the mark that says it may have been is on disk.
                    if let Err(e) = persist(io, dir, mem, n, &o) {
                        o.done.retain(|d| *d != format!("{tag}{now}"));
                        mem.owed.insert(n, o);
                        out.push(format!("{repo}#{n}: not sent, the record that it is being sent could not be saved: {e}"));
                        return;
                    }
                }
                let mut a = a;
                if a.remove_all || !a.toggle.is_empty() {
                    let initial = o.initial_labels.entry(key.clone()).or_insert_with(|| facts.labels.clone());
                    crate::actions::resolve_labels(&mut a, initial);
                    mem.owed.insert(n, o.clone());
                    if io.write && let Err(e) = super::commands_io::checkpoint(io, dir, mem) {
                        out.push(format!("{repo}#{n}: cannot save the label decision: {e}"));
                        return;
                    }
                }
                if a.action == "backport" {
                    match authorized_backports(io, set, n, &a.branches) {
                        Err(e) => {
                            failed += 1;
                            bad.push(format!("backport: {}", plain(&e.msg)));
                            continue;
                        }
                        Ok(b) if b.is_empty() => {
                            o.done.push(key);
                            report(mem, n, &["backport: skipped, the label was not added by someone who may give the command".to_string()]);
                            if let Err(e) = persist(io, dir, mem, n, &o) {
                                out.push(format!("{repo}#{n}: cannot save what was done: {e}"));
                            }
                            continue;
                        }
                        Ok(b) => a.branches = b,
                    }
                }
                if dispatch {
                    o.done.push(format!("sent:{key}"));
                    if let Err(e) = persist(io, dir, mem, n, &o) {
                        o.done.retain(|d| *d != format!("sent:{key}"));
                        mem.owed.insert(n, o);
                        out.push(format!("{repo}#{n}: not sent, the record that it was sent could not be saved: {e}"));
                        return;
                    }
                }
                io.key = key.clone();
                let act = io.act_result(&a, &facts);
                let (ok, wait) = (act.went(), matches!(act, Act::Later(_)));
                let sure = matches!(&act, Act::Failed(f) if f.nothing_sent());
                let text = act.text();
                io.key.clear();
                io.sending_since = 0;
                if a.action == "comment" && (ok || wait || sure) {
                    // Done, or certainly not posted: nothing to look for on the next try.
                    o.done.retain(|d| !d.starts_with(&tag));
                }
                outbox_io::backups(io, mem);
                if dispatch && (!ok) && (wait || sure) {
                    // Nothing was sent, or GitHub said no: the mark is taken back.
                    o.done.retain(|d| *d != format!("sent:{key}"));
                }
                if ok {
                    o.done.push(key);
                    if reportable(&a.action) {
                        report(mem, n, &[format!("{}: {}", a.action, text)]);
                    }
                    if let Err(e) = persist(io, dir, mem, n, &o) {
                        out.push(format!("{repo}#{n}: cannot save what was done: {e}"));
                    }
                } else if wait {
                    deferred += 1;
                } else {
                    failed += 1;
                    bad.push(format!("{}: {text}", a.action));
                }
                if io.write {
                    log(io.write, dir, &commands::log_line(ts(), &repo, n, &a.action, "switch", "", 0, &facts.author, ok));
                }
            }
        }
    }
    // What was done is in `o.done` already; settling only adds what the round brings now.
    let verdict = settle(&mut o, Vec::new(), failed, deferred, now);
    out.push(format!("{repo}#{n}: {:?} -> {:?}", o.events, verdict));
    match verdict {
        Settled::Done => {
            mem.owed.remove(&n);
        }
        Settled::Retry => {
            out.push(format!("{repo}#{n}: {failed} failed, {deferred} put off, tried again in {}s: {}", o.next.saturating_sub(now), bad.join("; ")));
            mem.owed.insert(n, o);
        }
        Settled::GaveUp => {
            let said = format!("{repo}#{n}: given up after {} tries: {}", o.tries, bad.join("; "));
            lines.push(format!("given up after {} tries: {}", o.tries, bad.join("; ")));
            mem.gave_up.push(said.clone());
            if mem.gave_up.len() > 50 {
                mem.gave_up.remove(0);
            }
            out.push(said);
            mem.owed.remove(&n);
        }
    }
    if !lines.is_empty() {
        report(mem, n, &lines);
    }
}

/// Write down what is done so far, before the next action starts: a stop between two actions
/// does not make the first one run again.
fn persist(io: &mut Io, dir: &str, mem: &mut Memory, n: u64, o: &Owed) -> Result<(), String> {
    mem.owed.insert(n, o.clone());
    if io.write {
        return super::commands_io::checkpoint(io, dir, mem);
    }
    Ok(())
}

/// Add lines to the comment of the pull request that lists what the switches did; it is written
/// (edited in place) by `outbox_io::flush_reports`, as far as the minute allows.
fn report(mem: &mut Memory, n: u64, lines: &[String]) {
    let e = mem.reports.entry(n).or_insert((0, Vec::new()));
    e.1.extend(lines.iter().map(|l| plain(l)));
    while e.1.len() > 30 {
        e.1.remove(0);
    }
    if !mem.report_due.contains(&n) {
        mem.report_due.push(n);
    }
}

/// What one pull request that changed looks like now, against what it looked like at the last
/// look: the events between the two are owed.
#[allow(clippy::too_many_arguments)]
fn look(io: &mut Io, set: &Settings, mem: &mut Memory, p: &Value, n: u64, first: bool, conflicts: bool, fails: &mut Vec<u64>) {
    let repo = io.ctx.repo.clone();
    let prev = mem.snaps.get(&n).cloned();
    if !is_open(p) {
        mem.recheck.remove(&n);
        let labels: Vec<String> = p["labels"].as_array().map(|a| a.iter().filter_map(|l| l["name"].as_str().map(str::to_string)).collect()).unwrap_or_default();
        let targets = switches::backport_targets(&set.backport_label_prefix, &labels);
        let merged_now = merged(p);
        if merged_now && !set.backport_label_prefix.is_empty() {
            // A landed pull request stays watched (at most `MERGED_SNAPS_MAX` of them): a backport
            // label put on it after it landed still opens the backport.
            let snap = Snap {
                open: false, merged: true, queued: false, conflicting: false,
                head: prev.as_ref().map(|x| x.head.clone()).unwrap_or_default(),
                base: prev.as_ref().map(|x| x.base.clone()).unwrap_or_default(),
                conflict_head: prev.as_ref().map(|x| x.conflict_head.clone()).unwrap_or_default(),
                targets: targets.clone(),
            };
            if let Some(x) = &prev {
                let events = switches::events(Some(x), &snap);
                mem.replay.remove(&n);
                if !events.is_empty() { mem.replay.insert(n, events.clone()); }
                owe(set, mem, n, events);
            }
            mem.snaps.insert(n, snap);
            let mut kept: Vec<u64> = mem.snaps.iter().filter(|(_, s)| !s.open).map(|(k, _)| *k).collect();
            while kept.len() > MERGED_SNAPS_MAX {
                let drop = kept.remove(0);
                mem.snaps.remove(&drop);
            }
        } else {
            mem.snaps.remove(&n);
            if let (Some(x), false) = (prev, first) {
                let snap = Snap { open: false, merged: merged_now, queued: false, conflicting: false, head: x.head.clone(), base: x.base.clone(), conflict_head: x.conflict_head.clone(), targets };
                let events = switches::events(Some(&x), &snap);
                mem.replay.remove(&n);
                if !events.is_empty() { mem.replay.insert(n, events.clone()); }
                owe(set, mem, n, events);
            }
        }
        return;
    }
    let queued = has_label(p, &set.label);
    let was = prev.as_ref().is_some_and(|x| x.conflicting);
    let mut conflicting = was;
    if conflicts && (!first || queued) {
        let full = if p.get("mergeable").is_some() { Ok(p.clone()) } else { io.get(&Path::repo(&repo).then("/pulls").num(n)) };
        match full {
            // `mergeable` null: GitHub has not worked it out; the last known state stays and it is asked again.
            Ok(v) if v["mergeable"].is_null() => {
                let t = mem.recheck.entry(n).or_insert(0);
                *t += 1;
                if *t > 5 {
                    mem.recheck.remove(&n);
                }
            }
            Ok(v) => {
                mem.recheck.remove(&n);
                conflicting = v["mergeable"] == false || v["mergeable_state"] == "dirty";
            }
            Err(_) => {
                fails.push(n);
                return;
            }
        }
    }
    let snap = Snap { open: true, merged: false, queued, conflicting, head: p["head"]["sha"].as_str().unwrap_or("").to_string(), base: p["base"]["ref"].as_str().unwrap_or("").to_string(), ..Default::default() }.after(prev.as_ref());
    if prev.is_none() { mem.replay.remove(&n); }
    if !first {
        let events = switches::events(prev.as_ref(), &snap);
        for &event in &events {
            match event {
                Event::Entered => {
                    if let Some(history) = mem.replay.get_mut(&n) { history.retain(|e| *e != Event::Left); }
                }
                Event::NewCommits | Event::Left => {
                    let history = mem.replay.entry(n).or_default();
                    if !history.contains(&event) { history.push(event); }
                }
                _ => {}
            }
        }
        owe(set, mem, n, events);
    }
    mem.snaps.insert(n, snap);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::Owed;
    use serde_json::json;

    #[test]
    fn a_read_that_a_rate_limit_held_is_put_off_and_costs_no_try() {
        let set = Settings { review_users: vec!["bob".into()], ..Settings::default() };
        let mut io = Io::new("o/r", "t", true, "bot", "ready");
        io.stand_in(Box::new(|_, _, _| (429, json!({"message": "You have exceeded a secondary rate limit"}))));
        let mut mem = Memory::default();
        let mut out = Vec::new();
        let now = io.now();
        for _ in 0..(crate::owed::OWED_TRIES * 2) {
            serve_one(&mut io, &set, "", &mut mem, 7, Owed { id: 1, events: vec![Event::Opened], ..Default::default() }, now, &mut out);
        }
        let o = mem.owed.get(&7).expect("still owed");
        assert_eq!((o.tries, mem.gave_up.len()), (0, 0), "a limit is not a failure: {out:?}");
    }

    #[test]
    fn an_event_no_switch_is_set_for_is_not_owed_and_one_that_is_set_for_is() {
        let only_landing = Settings { dispatch_on_landing: queue_settings::Dispatch::File("ci.yml".into()), ..Settings::default() };
        let mut mem = Memory::default();
        owe(&only_landing, &mut mem, 1, vec![Event::Opened, Event::Entered, Event::Left, Event::Conflicts, Event::NewCommits]);
        assert!(mem.owed.is_empty(), "{:?}", mem.owed);
        owe(&only_landing, &mut mem, 1, vec![Event::Opened, Event::Landed]);
        assert_eq!(mem.owed[&1].events, vec![Event::Landed]);
    }
}
