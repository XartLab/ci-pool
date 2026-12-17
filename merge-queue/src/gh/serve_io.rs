//! Running the commands that are owed (`serve_cmds`, `execute`) and the box a person ticked (`tick`):
//! the part of the commands' pass that acts, as `commands_io` is the part that reads and records.
use super::wire::Path;
use super::actions_io::{plain, Io};
use super::commands_io::{checkpoint, comment_stamps, log, permission_now, ts, view};
use super::fail::{Act, Fail};
use super::outbox_io;
use crate::actions::PrFacts;
use crate::commands::{self, Order, Memory, Parsed, Restrict, Step, Who};
use crate::issued::{judge, Basis};
use crate::owed::{hold_up, settle_cmd, CmdOwed, Settled};
use queue_settings::{ActionSpec, Settings};
use serde_json::json;

/// Requests the due commands may make in one pass (their `facts` and what the action reads); the
/// commands past it wait for the next pass, in the same order.
pub const COMMAND_READS_PER_PASS: usize = 300;

/// Run the commands that are owed whose time has come: every `dequeue` first, then one person at a
/// time in turn, each person's oldest first (`owed::service_order`). A command whose
/// action fails is tried again after a growing wait and, after `OWED_TRIES`, said once on the
/// pull request and to `doctor`; one the minute's writes or a rate limit held back costs no try.
/// A comment on an issue that is not a pull request is dropped without a word.
pub(super) fn serve_cmds(io: &mut Io, set: &Settings, dir: &str, mem: &mut Memory) -> Vec<String> {
    let mut lines = Vec::new();
    if !io.write {
        return lines;
    }
    let repo = io.ctx.repo.clone();
    let reads_at_start = io.reads;
    let due: Vec<(u64, String, bool)> = mem.cmds.iter().filter(|(_, c)| c.next <= io.now()).map(|(id, c)| (*id, c.by.clone(), c.text.split_whitespace().next() == Some("dequeue"))).collect();
    io.ack_waiting = !due.is_empty() || mem.outbox.iter().any(|o| o.react > 0);
    let order = crate::owed::service_order(&due.iter().map(|(id, by, dq)| (*id, by.as_str(), *dq)).collect::<Vec<_>>());
    for id in order {
        let Some(mut c) = mem.cmds.get(&id).cloned() else { continue };
        let now = io.now();
        let sent0 = io.sent;
        // The reads of the commands are limited; no room in the budget (or a pause): the rest waits
        // without being read again. A `dequeue` is the stop button: it is first in the order, and it
        // waits for room like the rest.
        if io.reads - reads_at_start >= COMMAND_READS_PER_PASS || !io.room(1) {
            break;
        }
        let Parsed::Order(cmd) = commands::parse(&format!("@x {}", c.text), &["x".to_string()]) else {
            mem.cmds.remove(&id);
            continue;
        };
        let tag = format!("{repo}#{} {}", c.pr, plain(&c.by));
        if !c.tick && overtaken(io, dir, mem, id, &cmd, &tag, &mut lines) {
            continue;
        }
        if cmd.name() == "squash" && !mem.relist {
            // A stop between making the ref that keeps the old head and writing it down leaves a ref
            // the memory does not know: the next listing finds it.
            mem.relist = true;
            let _ = checkpoint(io, dir, mem);
        }
        let full = (matches!(cmd.name(), "copy" | "backport") && set.pick_needs_people(cmd.name()))
            || (cmd == Order::Refresh && crate::switches::needs_conflicts(set));
        let ran = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        if c.tick {
            if let Some(r) = box_first(io, set, mem, &mut c, id, &cmd) {
                return r;
            }
        }
        match if full { io.facts_full(c.pr) } else { io.facts(c.pr) } {
            Ok(f) => match rejudge(io, set, &c, id, &cmd, &f) {
                Verdict::Run => {
                    // Judged on the head it was given on; from here on the branch may be moved by this command itself, and a
                    // later try (after a stop or a lost answer) is not on a replacement head. Written down before the push.
                    if matches!(cmd.name(), "update" | "rebase" | "squash") && !c.pushed {
                        c.pushed = true;
                        if let Some(o) = mem.cmds.get_mut(&id) {
                            o.pushed = true;
                        }
                        let _ = checkpoint(io, dir, mem);
                    }
                    if let Some(r) = label_start(io, set, dir, mem, &mut c, id, &cmd, &f) {
                        return r;
                    }
                    let said = commands::decide(&cmd, &view(&f, &set.label)).reply.is_some();
                    let act = execute(io, set, mem, &cmd, &f, id, c.pr, &c.by);
                    log(io.write, dir, &commands::log_line(ts(), &repo, c.pr, &cmd.text(), "comment", &c.by, id, &f.author, act.went()));
                    let read = said || matches!(cmd.name(), "squash" | "dequeue" | "copy" | "backport") || act.to_read();
                    Ran::Acted(act, read)
                }
                Verdict::Later(e) => Ran::Acted(Act::Later(e), false),
                Verdict::Refuse(reply) => Ran::Refused(reply),
                Verdict::Gone => Ran::Gone,
            },
            Err(e) if e.not_found() => Ran::Gone,
            Err(e) if e.is_later() => Ran::Acted(Act::Later(e), false),
            Err(e) => Ran::Acted(Act::Failed(Fail::new(e.kind, format!("the pull request could not be read: {}", plain(&e.msg)))), true),
        }
    }));
        let (act, read) = match ran {
            Ok(Ran::Acted(act, read)) => (act, read),
            Ok(Ran::Gone) => {
                mem.cmds.remove(&id);
                continue;
            }
            Ok(Ran::Refused(reply)) => {
                mem.cmds.remove(&id);
                mem.react(c.pr, id, "-1");
                if let Some(r) = &reply {
                    mem.say(c.pr, &format!("c{id}"), &format!("**{}**: {}", plain(cmd.name()), plain(r)));
                }
                lines.push(format!("{tag}: `{}` not run: {}", plain(&cmd.text()), plain(&reply.unwrap_or_else(|| "no longer the author's to give".into()))));
                mem.stop_answered(&cmd, id);
                let _ = checkpoint(io, dir, mem);
                continue;
            }
            Err(_) => {
                mem.cmds.remove(&id);
                mem.say(c.pr, &format!("c{id}"), "The command could not be run: the queue stopped on an error it does not understand. Nothing more was done for this comment.");
                lines.push(format!("{tag}: `{}` stopped on a panic; given up", plain(&cmd.text())));
                mem.stop_answered(&cmd, id);
                let _ = checkpoint(io, dir, mem);
                continue;
            }
        };
        outbox_io::backups(io, mem);
        let text = act.text();
        // A try that ended in this process is known to have ended: only a stop leaves a command started.
        c.started = false;
        if let Some(o) = mem.cmds.get_mut(&id) {
            o.started = false;
        }
        if act.went() {
            mem.cmds.remove(&id);
            if !c.tick && commands::orders_the_queue(cmd.name()) {
                mem.obey(id, c.pr);
            }
            mem.react(c.pr, id, "+1");
            // A comment only where there is something to read: the number of a new pull request, the
            // old head a squash kept, a pull request taken out of the queue. A plain success is the reaction.
            if read {
                mem.say(c.pr, &format!("c{id}"), &format!("**{}**: {text}", plain(cmd.name())));
            }
            lines.push(format!("{tag}: `{}`: {text}", plain(cmd.name())));
        } else {
            let failed = matches!(act, Act::Failed(_));
            if !failed && hold_up(&mut c, now) {
                mem.say(c.pr, &format!("c{id}"), &format!("**{}**: still waiting: {text}. It is run as soon as it can be; nothing has been done yet.", plain(cmd.name())));
            }
            match settle_cmd(&mut c, failed, now) {
                Settled::GaveUp => {
                    let said = format!("{tag}: `{}` could not be run in {} tries: {text}", plain(&cmd.text()), c.tries);
                    mem.say(c.pr, &format!("c{id}"), &format!("**{}**: could not be run after {} tries, and it is not tried again: {text}. Comment again to retry.", plain(cmd.name()), c.tries));
                    mem.react(c.pr, id, "-1");
                    mem.gave_up.push(said.clone());
                    lines.push(said);
                    mem.cmds.remove(&id);
                }
                _ => {
                    lines.push(format!("{tag}: `{}` not done yet ({text}); tried again later", plain(cmd.name())));
                    mem.cmds.insert(id, c);
                }
            }
        }
        mem.stop_answered(&cmd, id);
        // On disk before the next one starts when this one wrote anything to GitHub: a stop after the
        // write must not run it again. One that wrote nothing is run again harmlessly, so it waits for
        // the pass's one save at the end.
        if io.sent != sent0 {
            let _ = checkpoint(io, dir, mem);
        }
    }
    lines
}

/// Commands of one pull request count in the order of their comments: a `queue` that a newer `dequeue` (owed or
/// obeyed) came after is not obeyed, and nothing older than the last queue command obeyed is. True: dropped and said.
fn overtaken(io: &mut Io, dir: &str, mem: &mut Memory, id: u64, cmd: &Order, tag: &str, lines: &mut Vec<String>) -> bool {
    let pr = mem.cmds.get(&id).map_or(0, |c| c.pr);
    let why = if matches!(cmd, Order::Queue | Order::Requeue) && mem.overtaken(id, pr) {
        "a newer `dequeue` or queue command on this pull request came after it."
    } else if *cmd == Order::Dequeue && mem.obeyed.get(&pr).is_some_and(|o| *o > id) {
        "a newer queue command on this pull request was obeyed after it."
    } else {
        return false;
    };
    mem.cmds.remove(&id);
    mem.react(pr, id, "-1");
    mem.say(pr, &format!("c{id}"), &format!("**{}**: not run: {why}", plain(cmd.name())));
    lines.push(format!("{tag}: `{}` not run: overtaken by a newer command of the pull request", plain(&cmd.text())));
    mem.stop_answered(cmd, id);
    let _ = checkpoint(io, dir, mem);
    true
}

/// A label that is put on or taken off is written down as started, on disk, before the request (nothing is sent
/// when that cannot be saved). One found started after a stop is run again only when the pull request's events
/// (our account, the label, after the comment) show its request did not go through: a person may have changed the
/// label since, so the label itself says nothing. `Some`: that is the end of it for now.
#[allow(clippy::too_many_arguments)]
fn label_start(io: &mut Io, set: &Settings, dir: &str, mem: &mut Memory, c: &mut CmdOwed, id: u64, cmd: &Order, f: &PrFacts) -> Option<Ran> {
    let step = commands::decide(cmd, &view(f, &set.label)).step;
    if !matches!(step, Step::Enqueue | Step::Dequeue) {
        return None;
    }
    if c.started {
        match io.pages("events of the pull request", &Path::repo(&io.ctx.repo.clone()).then("/issues").num(c.pr).then("/events")) {
            Err(e) if e.is_later() => return Some(Ran::Acted(Act::Later(e), false)),
            Err(e) => return Some(Ran::Acted(Act::Failed(Fail::new(e.kind, format!("the events of the pull request could not be read, to see whether the command had gone through: {}", plain(&e.msg)))), true)),
            Ok(ev) if commands::label_event_by(&ev, &set.label, &io.ctx.bot, step == Step::Enqueue, &c.created) => {
                return Some(Ran::Acted(Act::Done("done before the queue stopped".into()), matches!(cmd.name(), "dequeue")));
            }
            Ok(_) => {}
        }
    }
    c.started = true;
    if let Some(o) = mem.cmds.get_mut(&id) {
        o.started = true;
    }
    checkpoint(io, dir, mem).err().map(|e| Ran::Acted(Act::Failed(Fail::other(format!("nothing was sent: the record that the command was started could not be written: {}", plain(&e)))), true))
}

/// What a ticked box does before it runs: a box that needs more than write access is refused, and the tick is
/// taken off the comment (its result is not ignored: a box that cannot be reset is not run, and is tried again).
/// `None`: go on and run it.
fn box_first(io: &mut Io, set: &Settings, mem: &mut Memory, c: &mut CmdOwed, id: u64, cmd: &Order) -> Option<Ran> {
    if c.reset {
        let shows = mem.controls.get(&c.pr).is_some_and(|x| x.1);
        let path = Path::repo(&io.ctx.repo).then("/issues/comments").num(id);
        match io.send("PATCH", &path, Some(json!({"body": commands::controls_body(shows)}))) {
            Ok((s, _)) if (200..300).contains(&s) || s == 404 => {
                c.reset = false;
                if let Some(o) = mem.cmds.get_mut(&id) {
                    o.reset = false;
                }
            }
            Ok((s, _)) => return Some(Ran::Acted(Act::Failed(Fail::of_status(s, format!("the check box could not be reset: {s}"))), true)),
            Err(e) if e.is_later() => return Some(Ran::Acted(Act::Later(e), false)),
            Err(e) => return Some(Ran::Acted(Act::Failed(e), true)),
        }
    }
    (!Restrict::of(set).box_ok(cmd.name())).then(|| Ran::Refused(Some(format!("The check box does not run `{}`: it needs more than write access here. Use the comment command.", cmd.name()))))
}

/// What a command owed comes to when it is judged again at the moment it is run.
enum Verdict {
    Run,
    /// A limit stopped the reading: it stays owed, no try counted.
    Later(Fail),
    /// Not obeyed, and said (or not, for a bot).
    Refuse(Option<String>),
    /// The comment is gone: nothing is run, nothing is said.
    Gone,
}

enum Ran {
    Acted(Act, bool),
    Refused(Option<String>),
    Gone,
}

/// The whole judgement of a command that was owed, with what is read now: the comment as it is
/// (unless it was read in this pass), the author's permission as of this pass, the pull request's
/// fork and head. A command that cannot be checked is not run.
fn rejudge(io: &mut Io, set: &Settings, c: &CmdOwed, id: u64, cmd: &Order, f: &PrFacts) -> Verdict {
    // A ticked box has no comment to judge: GitHub does not say who ticked it, only that they could edit the comment.
    if c.tick {
        return Verdict::Run;
    }
    let unreadable = |what: &str, e: Fail| if e.is_later() { Verdict::Later(e) } else { Verdict::Refuse(Some(format!("{what} could not be read again before the command was run, so it was not run. Comment again."))) };
    let (created, updated) = if io.judged_now.contains(&id) {
        (c.created.clone(), c.updated.clone())
    } else {
        match comment_stamps(io, id) {
            Ok(t) => t,
            Err(e) if e.not_found() => return Verdict::Gone,
            Err(e) => return unreadable("the comment", e),
        }
    };
    let perm = match permission_now(io, &c.by) {
        Ok(p) => p,
        Err(e) => return unreadable("the permission of whoever commented", e),
    };
    let who = Who { login: c.by.clone(), perm, fork_author: f.fork && f.author.eq_ignore_ascii_case(&c.by) };
    let basis = Basis { name: cmd.name(), bot: false, created: &created, updated: &updated, head_then: &c.head, head_now: Some(&f.head_sha), own_push: c.pushed };
    match judge(&basis, &who, &Restrict::of(set)) {
        Ok(()) => Verdict::Run,
        Err(r) => Verdict::Refuse(r.reply()),
    }
}

/// Run a command and say what came of it: whether it went through, and the answer.
#[allow(clippy::too_many_arguments)]
pub(super) fn execute(io: &mut Io, set: &Settings, mem: &mut Memory, cmd: &Order, f: &PrFacts, id: u64, pr: u64, by: &str) -> Act {
    let d = commands::decide(cmd, &view(f, &set.label));
    let action = |name: &str| ActionSpec { action: name.to_string(), commit_message: if let Order::Squash(x) = cmd { x.clone() } else { String::new() }, ..Default::default() };
    if commands::cancels_waiting(cmd) {
        mem.waiting.remove(&pr);
        mem.queued_head.remove(&pr);
    }
    let act = match &d.step {
        Step::Enqueue => {
            mem.queued_head.insert(pr, f.head_sha.clone());
            // The label goes on; the queue takes the pull request when it meets what the queue asks, and says what is missing.
            let unmet = if io.write { io.entry_unmet(f) } else { Vec::new() };
            match io.act_result(&action("queue"), f) {
                // Noted, not Done: a person must read what is missing, so it is written as a comment and not only a reaction.
                Act::Done(t) if !unmet.is_empty() => Act::Noted(format!("{t}. It does not meet what the queue asks yet, so it waits outside the queue: {}", unmet.join("; "))),
                other => other,
            }
        }
        Step::Dequeue => io.act_result(&action("dequeue"), f),
        Step::Refresh => {
            if crate::switches::active(set) {
                let now = crate::switches::Snap {
                    open: f.open, merged: f.merged, queued: f.open && view(f, &set.label).queued,
                    conflicting: f.conflicting, ..Default::default()
                };
                super::switch_io::refresh(set, mem, pr, &now);
            }
            Act::Done("the applicable actions are scheduled for re-evaluation".into())
        }
        Step::Run(n) => io.act_result(&action(n), f),
        Step::Pick(kind, branches) => io.act_result(&set.pick_action(kind, branches.clone()), f),
        Step::Wait | Step::Nothing => Act::Done(String::new()),
    };
    if matches!(d.step, Step::Wait) {
        match mem.wait(pr, id, &cmd.text(), by) {
            Ok(true) => {}
            Ok(false) => return Act::Done("The same command is already waiting for the merge.".to_string()),
            Err(why) => return Act::Failed(Fail::other(format!("not kept for the merge: {why}"))),
        }
    }
    let compose = |done: String| match d.reply.clone() {
        Some(r) if done.is_empty() => r,
        Some(r) => format!("{r} {done}"),
        None if done.is_empty() => "done".into(),
        None => done,
    };
    match act {
        Act::Done(t) => Act::Done(compose(t)),
        Act::Noted(t) => Act::Noted(compose(t)),
        other => other,
    }
}
