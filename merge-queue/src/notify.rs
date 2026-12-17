//! Queue events sent out as they happen: to a URL as JSON (`notify_url`), to a Slack incoming
//! webhook as one line of text (`notify_slack_url`), or to a command that gets the JSON on its
//! standard input (`notify_command`). `notify_events` chooses which; everything is off by default.
//! docs/notifications.md is the reader's description of each field.
//!
//! The events are the queue's event log (`events`), handed over by the tick that wrote them
//! (`post`). They go to one thread of their own through a bounded channel, so a slow or dead
//! receiver never holds the queue: what does not fit is dropped and said once. A failed delivery
//! is said once per kind of failure and per channel; nothing is tried again.
//!
//! `payload`, `slack` and `sentence` are pure.
use crate::events::{Event, Kind};
use crate::views::{kind_name, outcome_words};
use queue_settings::{NotifyEvent, Settings};
use serde_json::{json, Value};
use std::sync::mpsc::{sync_channel, Receiver, SyncSender, TrySendError};
use std::sync::Mutex;
use std::time::Duration;

/// Events waiting for the thread that sends them; more are dropped.
const BACKLOG: usize = 1000;
/// How long one delivery may take.
const WAIT_SECS: u64 = 20;

/// The kind of an event, as `notify_events` names it. No default arm: a new kind of event must
/// be given a name in `NotifyEvent` before it builds.
pub fn kind_of(k: &Kind) -> NotifyEvent {
    match k {
        Kind::Entered { .. } => NotifyEvent::Entered,
        Kind::Started { .. } => NotifyEvent::Started,
        Kind::Ended { .. } => NotifyEvent::Ended,
        Kind::Retried { .. } => NotifyEvent::Retried,
        Kind::Split { .. } => NotifyEvent::Split,
        Kind::StoppedEarly { .. } => NotifyEvent::StoppedEarly,
        Kind::Combined { .. } => NotifyEvent::Combined,
        Kind::Landed { .. } => NotifyEvent::Landed,
        Kind::Left { .. } => NotifyEvent::Left,
        Kind::Frozen | Kind::WindowClosed => NotifyEvent::Frozen,
        Kind::Thawed | Kind::WindowOpened => NotifyEvent::Thawed,
        Kind::Conflict { .. } => NotifyEvent::Conflict,
        Kind::FreezeEnded { .. } => NotifyEvent::FreezeEnded,
        Kind::Flaky { .. } => NotifyEvent::Flaky,
        Kind::HoldsReset { .. } => NotifyEvent::HoldsReset,
    }
}

pub fn wanted(set: &Settings, e: &Event) -> bool {
    set.notify_events.is_empty() || set.notify_events.contains(&kind_of(&e.kind))
}

/// Whether anything is to be sent at all.
pub fn configured(set: &Settings) -> bool {
    !(set.notify_url.is_empty() && set.notify_slack_url.is_empty() && set.notify_command.is_empty())
}

/// The pull requests an event is about, in the order it names them.
pub fn prs_of(k: &Kind) -> Vec<u64> {
    match k {
        Kind::Entered { pr } | Kind::Left { pr, .. } | Kind::Conflict { pr, .. } => vec![*pr],
        Kind::Started { prs, .. } | Kind::Ended { prs, .. } | Kind::Retried { prs, .. } | Kind::Split { prs, .. } | Kind::StoppedEarly { prs, .. } | Kind::Combined { prs, .. } | Kind::Landed { prs, .. } | Kind::Flaky { prs, .. } => prs.clone(),
        Kind::Frozen | Kind::Thawed | Kind::WindowClosed | Kind::WindowOpened | Kind::FreezeEnded { .. } | Kind::HoldsReset { .. } => Vec::new(),
    }
}

/// One sentence for people. `slack`: pull requests as links, and `&`, `<`, `>` escaped as Slack wants.
pub fn sentence(e: &Event, slack: bool) -> String {
    let repo = e.queue.split_once('@').map(|x| x.0).unwrap_or(&e.queue);
    let esc = |s: &str| if slack { s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;") } else { s.to_string() };
    let pr = |n: &u64| if slack { format!("<https://github.com/{repo}/pull/{n}|#{n}>") } else { format!("#{n}") };
    let list = |l: &[u64]| l.iter().map(pr).collect::<Vec<_>>().join(", ");
    let what = match &e.kind {
        Kind::Entered { pr: n } => format!("{} entered the merge queue", pr(n)),
        Kind::Started { prs, retest: true, .. } => format!("testing {} (a smaller batch of a failed one)", list(prs)),
        Kind::Started { prs, .. } => format!("testing {}", list(prs)),
        Kind::Ended { prs, outcome, .. } => format!("the batch {}: {}", list(prs), outcome_words(*outcome)),
        Kind::Retried { prs, failed: true, attempt, .. } => format!("CI failed on {}, running the failed jobs again (attempt {attempt})", list(prs)),
        Kind::Retried { prs, attempt, .. } => format!("CI was cancelled on {}, running it again (attempt {attempt})", list(prs)),
        Kind::Split { first, second, .. } => format!("the batch failed, testing {} then {}", list(first), list(second)),
        Kind::StoppedEarly { prs, checks, .. } => format!("the batch {} failed again on the checks that failed before ({}): its other runs were stopped", list(prs), esc(&checks.join(", "))),
        Kind::Combined { prs, .. } => format!("merged {} on a base that had moved: not tested together with what landed meanwhile", list(prs)),
        Kind::Flaky { prs, .. } => format!("the batch {}: it failed and passed when its failed jobs ran again, so the failure was not real", list(prs)),
        Kind::Landed { prs, tested: true } => format!("merged {}", list(prs)),
        Kind::Landed { prs, .. } => format!("merged {} without a test of its own: CI had passed on this content", list(prs)),
        Kind::Left { pr: n, reason, why } => {
            let code = serde_json::to_value(reason).ok().and_then(|v| v.as_str().map(str::to_string)).unwrap_or_default();
            if why.is_empty() { format!("{} left the merge queue ({code})", pr(n)) } else { format!("{} left the merge queue ({code}): {}", pr(n), esc(why)) }
        }
        Kind::Frozen => "merging is frozen".into(),
        Kind::Thawed => "merging is unfrozen".into(),
        Kind::WindowClosed => "a tested batch waits for its merge window".into(),
        Kind::WindowOpened => "the merge window is open".into(),
        Kind::Conflict { pr: n, lands, settled, .. } => format!("{}: {}", pr(n), crate::views::settled_words(*lands, *settled)),
        Kind::FreezeEnded { reason, .. } => format!("a freeze reached its end and was removed: {}", esc(reason)),
        Kind::HoldsReset { who, why, dropped } => format!("{} dropped every pause and freeze made by command ({}): {}", esc(who), esc(why), esc(dropped)),
    };
    format!("{}: {what}", esc(&e.queue))
}

/// What `notify_url` and `notify_command` get (docs/notifications.md). Pure.
pub fn payload(e: &Event) -> Value {
    let (repo, base) = e.queue.split_once('@').unwrap_or((&e.queue, ""));
    let time = std::time::UNIX_EPOCH.checked_add(Duration::from_secs(e.t)).map(|at| humantime::format_rfc3339_seconds(at).to_string()).unwrap_or_default();
    json!({
        "v": 1,
        "source": "ci-pool merge queue",
        "event": kind_name(&e.kind),
        "queue": e.queue,
        "repo": repo,
        "base": base,
        "t": e.t,
        "time": time,
        "prs": prs_of(&e.kind),
        "text": sentence(e, false),
        "data": serde_json::to_value(e).unwrap_or(Value::Null),
    })
}

/// What `notify_slack_url` gets. Pure.
pub fn slack(e: &Event) -> Value {
    json!({"text": sentence(e, true)})
}

/// An address as it may be written down: its scheme and host only. The rest of a webhook's
/// address is often its password (Slack's path is), so doctor and the log never print it.
pub fn shown(url: &str) -> String {
    match crate::webhook::parse(url) {
        Ok(u) => match (u.scheme.as_deref(), u.host.as_deref().filter(|h| !h.is_empty())) {
            (Some(s), Some(h)) => format!("{s}://{h}"),
            (Some(s), None) => format!("{s}://"),
            (None, Some(h)) => h.to_string(),
            (None, None) => "no scheme or host".into(),
        },
        Err(_) => "an address that does not read".into(),
    }
}

/// `text` with `url` and every other address in it cut down to what `shown` keeps.
fn scrub(text: &str, url: &str) -> String {
    let text = if url.is_empty() { text.to_string() } else { text.replace(url, &shown(url)) };
    let (mut out, mut rest) = (String::new(), text.as_str());
    while let Some(i) = [rest.find("http://"), rest.find("https://")].into_iter().flatten().min() {
        let end = rest[i..].find(|c: char| c.is_whitespace() || "\"'<>()[]{}`,;".contains(c)).map_or(rest.len(), |n| i + n);
        out.push_str(&rest[..i]);
        out.push_str(&shown(&rest[i..end]));
        rest = &rest[end..];
    }
    out + rest
}

/// Why a configured address cannot be used, one line each: what `doctor` says.
pub fn problems(set: &Settings) -> Vec<String> {
    let mut out = Vec::new();
    for (key, url) in [("notify_url", &set.notify_url), ("notify_slack_url", &set.notify_slack_url)] {
        if url.is_empty() {
            continue;
        }
        match crate::webhook::parse(url) {
            Ok(_) if crate::webhook::is_github_api(url) => out.push(format!("queue.{key} names the GitHub API | use a webhook receiver instead")),
            Ok(u) if matches!(u.scheme.as_deref(), Some("http") | Some("https")) && u.host.as_deref().is_some_and(|h| !h.is_empty()) => {}
            Ok(_) => out.push(format!("queue.{key} ({}) is not an http:// or https:// address with a host", shown(url))),
            Err(e) => out.push(format!("queue.{key} does not read as an address: {e}")),
        }
    }
    out
}

fn agent(limit: Duration) -> crate::webhook::Hook {
    crate::webhook::hook(limit)
}

/// POST a JSON body; anything but a 2xx answer is a failure. The failure names no address whole.
pub fn post_json(agent: &crate::webhook::Hook, url: &str, body: &Value) -> Result<(), String> {
    let s = agent.post_json(url, body.to_string()).map_err(|e| scrub(&e, url))?;
    if (200..300).contains(&s) { Ok(()) } else { Err(format!("HTTP {s}")) }
}

/// Run `command` through the shell with the event's JSON on its standard input and the event's
/// name in `CI_POOL_EVENT` (its queue in `CI_POOL_QUEUE`). It and all it starts are stopped by
/// `limit` (`command::run`).
pub fn run_command(command: &str, e: &Event, body: &Value, limit: Duration) -> Result<(), String> {
    command::run(command, &[("CI_POOL_EVENT", kind_name(&e.kind)), ("CI_POOL_QUEUE", &e.queue)], body.to_string().into_bytes(), limit)
}

/// Says a failure once: the same failure again is not repeated, a success after one is said.
fn report(last: &mut String, channel: &str, e: &Event, r: Result<(), String>, say: fn(&str)) {
    match r {
        Ok(()) if !last.is_empty() => {
            say(&format!("queue notifications: {channel} works again"));
            last.clear();
        }
        Ok(()) => {}
        Err(x) if x != *last => {
            say(&format!("queue notifications: {channel} failed on the `{}` event of {} ({}); the queue goes on, the same failure is not said again", kind_name(&e.kind), e.queue, scrub(&x, "")));
            *last = x;
        }
        Err(_) => {}
    }
}

fn deliver(rx: Receiver<Event>, set: Settings, say: fn(&str), limit: Duration) {
    let agent = agent(limit);
    let mut last = [String::new(), String::new(), String::new()];
    for e in rx {
        if !wanted(&set, &e) {
            continue;
        }
        let body = payload(&e);
        if !set.notify_url.is_empty() {
            report(&mut last[0], "notify_url", &e, post_json(&agent, &set.notify_url, &body), say);
        }
        if !set.notify_slack_url.is_empty() {
            report(&mut last[1], "notify_slack_url", &e, post_json(&agent, &set.notify_slack_url, &slack(&e)), say);
        }
        if !set.notify_command.is_empty() {
            report(&mut last[2], "notify_command", &e, run_command(&set.notify_command, &e, &body, limit), say);
        }
    }
}

struct Outbox {
    tx: SyncSender<Event>,
    say: fn(&str),
    /// Events were dropped since the backlog was last below its bound.
    full: bool,
}

static OUTBOX: Mutex<Option<Outbox>> = Mutex::new(None);

/// Send the events `post` is given from now on, as `set` says; nothing when nothing is
/// configured. Called again, it replaces what was started before.
pub fn start(set: &Settings, say: fn(&str)) {
    start_with(set, say, Duration::from_secs(WAIT_SECS))
}

/// `start` with `limit` for each delivery.
fn start_with(set: &Settings, say: fn(&str), limit: Duration) {
    let Ok(mut g) = OUTBOX.lock() else { return };
    *g = None;
    if !configured(set) {
        return;
    }
    let (tx, rx) = sync_channel(BACKLOG);
    let s = set.clone();
    match std::thread::Builder::new().name("queue-notify".into()).spawn(move || deliver(rx, s, say, limit)) {
        Ok(_) => *g = Some(Outbox { tx, say, full: false }),
        Err(e) => say(&format!("queue notifications: could not start the thread that sends them: {e}")),
    }
}

/// Hand the events of one tick over to be sent. Never waits.
pub fn post(evs: &[Event]) {
    if evs.is_empty() {
        return;
    }
    let Ok(mut g) = OUTBOX.lock() else { return };
    let Some(o) = g.as_mut() else { return };
    for e in evs {
        match o.tx.try_send(e.clone()) {
            Ok(()) => o.full = false,
            Err(TrySendError::Full(_)) if !o.full => {
                (o.say)(&format!("queue notifications: {BACKLOG} events wait to be sent, later ones are dropped until they are"));
                o.full = true;
            }
            Err(_) => {}
        }
    }
}

mod command;
#[cfg(test)]
mod tests;
