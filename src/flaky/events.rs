//! The history of changes of tests' states: an append-only log in the state directory, one JSON
//! object per line, cut by size and by age (like the merge queue's event log). It records what the
//! pool concluded by itself (a test turning flaky, broken, dormant or healthy; automatic
//! quarantine switching on or off), the runs an excuse let through, and changes of `[tests]`.
//! `ci-pool tests log` shows it, `ci-pool tests trend` counts it, `[tests] notify_url` gets it.

use super::Ledger;
use crate::config::Tests;
use crate::testhealth::{actionable, view, State, View};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::io::ErrorKind;

pub const FILE: &str = "test-events.log";
/// Bytes and days the log is kept to.
pub const MAX_BYTES: u64 = 2 * 1024 * 1024;
pub const MAX_DAYS: u64 = 90;
const DAY: u64 = 86_400;
/// Events one call may write, and one pass may send to the notify address.
pub const MAX_PER_PASS: usize = 500;

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
pub struct Event {
    pub at: u64,
    /// `state`, `quarantine` (automatic, on or off), `excuse` (a run let through), `settings`.
    pub kind: String,
    #[serde(default)]
    pub repo: String,
    #[serde(default)]
    pub branch: String,
    #[serde(default)]
    pub workflow: String,
    #[serde(default)]
    pub job: String,
    #[serde(default)]
    pub test: String,
    #[serde(default)]
    pub from: String,
    #[serde(default)]
    pub to: String,
    #[serde(default)]
    pub note: String,
    /// The pull request an `excuse` line is for (0: none, or a line written before this field).
    #[serde(default, skip_serializing_if = "is_zero")]
    pub pr: u64,
    /// The red tests of an `excuse` line that were quarantined: the failures quarantine blocked.
    #[serde(default, skip_serializing_if = "is_zero_count")]
    pub blocked: u32,
}

fn is_zero(n: &u64) -> bool {
    *n == 0
}

fn is_zero_count(n: &u32) -> bool {
    *n == 0
}

/// How many tests the words of an excuse (jobs joined by ` | `, each `name: ` and a
/// `quarantine::Verdict::words`) name as quarantined, the ones past its list of five (`and N more`) included.
pub fn quarantined_in(words: &str) -> u32 {
    words
        .split(" | ")
        .flat_map(|job| job.split("; "))
        .filter_map(|part| part.split_once("quarantined: ").map(|(_, names)| names))
        .flat_map(|names| names.split(", "))
        .map(|name| name.strip_prefix("and ").and_then(|r| r.strip_suffix(" more")).and_then(|n| n.parse::<u32>().ok()).unwrap_or(1))
        .sum()
}

fn clip(s: &str, n: usize) -> String {
    s.chars().take(n).filter(|c| !c.is_control()).collect()
}

fn load(path: &str) -> Result<Option<String>, String> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("{path}: {e}")),
    }
}

fn replace(path: &str, bytes: &[u8]) -> Result<(), String> {
    crate::util::write_atomic(path, bytes).map_err(|e| format!("{path}: {e}"))
}

fn lines(text: &str) -> impl Iterator<Item = &str> {
    text.lines().filter(|line| !line.trim().is_empty())
}

/// A supervisor may mark changes shown only after both the history and the configured queue
/// accepted them. Read both before replacing either, so an inaccessible queue leaves a retry
/// with the same history. Each line is encoded once, identically for both files.
pub fn record(cfg: &Tests, state_dir: &str, events: &[Event], now: u64) -> Result<(), String> {
    if events.is_empty() {
        return Ok(());
    }
    if events.len() > MAX_PER_PASS {
        return Err(format!("more than {MAX_PER_PASS} test events in one pass"));
    }
    let path = format!("{state_dir}/{FILE}");
    let old = load(&path)?.unwrap_or_default();
    let mut history = String::with_capacity(old.len());
    #[derive(Deserialize)]
    struct Stamp { at: u64 }
    for line in lines(&old) {
        let stamp: Stamp = serde_json::from_str(line).map_err(|e| format!("{path}: {e}"))?;
        if now.saturating_sub(stamp.at) < MAX_DAYS * DAY {
            history.push_str(line);
            history.push('\n');
        }
    }
    let mut pending = Vec::new();
    for e in events {
        let e = Event { test: clip(&e.test, 300), note: clip(&e.note, 300), job: clip(&e.job, 120), ..e.clone() };
        let line = serde_json::to_string(&e).map_err(|err| err.to_string())?;
        if line.len() + 1 > MAX_BYTES as usize {
            return Err(format!("{path}: a test event exceeds {MAX_BYTES} bytes"));
        }
        if now.saturating_sub(e.at) < MAX_DAYS * DAY {
            history.push_str(&line);
            history.push('\n');
        }
        if !cfg.notify_url.is_empty() && !cfg.off.iter().any(|o| o.eq_ignore_ascii_case(&e.repo)) {
            pending.push(line);
        }
    }
    let mut kept = history.as_str();
    while kept.len() > MAX_BYTES as usize {
        kept = kept.split_once('\n').expect("every event ends in a newline").1;
    }
    if pending.is_empty() {
        return replace(&path, kept.as_bytes());
    }
    let mut queue = queued(state_dir)?;
    queue.extend(pending);
    let over = queue.len().saturating_sub(QUEUE_MAX);
    let mut n = notified(state_dir)?;
    replace(&path, kept.as_bytes())?;
    if over > 0 {
        n.overflow += over as u64;
        save_notified(state_dir, &n)?;
    }
    save_queue(state_dir, &queue[over..])
}

/// The events of the log, oldest first. Count bad lines separately from failure to read the file.
pub fn read(state_dir: &str) -> Result<(Vec<Event>, usize), String> {
    let text = load(&format!("{state_dir}/{FILE}"))?.unwrap_or_default();
    let (mut ok, mut bad) = (Vec::new(), 0);
    for l in lines(&text) {
        match serde_json::from_str::<Event>(l) {
            Ok(e) => ok.push(e),
            Err(_) => bad += 1,
        }
    }
    Ok((ok, bad))
}

/// One line of words for an event.
pub fn words(e: &Event) -> String {
    let at = crate::util::fmt_iso(e.at);
    match e.kind.as_str() {
        "state" => format!("{at} {} {} / {} / {}: {} -> {}", e.repo, e.branch, e.job, e.test, e.from, e.to),
        "quarantine" => format!("{at} {} {} / {}: automatic quarantine {} -> {} ({})", e.repo, e.job, e.test, e.from, e.to, e.note),
        "excuse" => format!("{at} {}: {}", e.repo, e.note),
        _ => format!("{at} {}: {}", e.kind, e.note),
    }
}

/// States per day, from the log: tests that turned each way, automatic quarantines switched, and
/// the pull request runs an excuse let through.
#[derive(Serialize, Clone, Debug, Default, PartialEq)]
pub struct Day {
    pub day: String,
    pub flaky: u32,
    pub broken: u32,
    pub dormant: u32,
    pub healthy: u32,
    pub quarantine_on: u32,
    pub quarantine_off: u32,
    /// Runs of pull requests let through because only excused tests failed: run again, or (only
    /// quarantined tests red) left as they were with their check green.
    pub pull_requests_unblocked: u32,
    /// Pull requests (not runs) among those: one that was let through twice in a day is one. A
    /// line from before the pull request was recorded counts as a pull request of its own.
    pub pull_requests_distinct: u32,
    /// Runs of branches (not pull requests) rerun for the same reason.
    pub branch_runs_excused: u32,
    /// Of the runs above, those excused because a red test was quarantined.
    pub runs_excused_by_quarantine: u32,
    /// Red tests those runs had that were quarantined: the failures quarantine blocked.
    pub failures_blocked_by_quarantine: u32,
}

/// The last `days` days (0: all that is kept), oldest first, days with nothing left out.
pub fn trend(events: &[Event], days: u64, now: u64) -> Vec<Day> {
    let from = if days == 0 { 0 } else { (now / DAY).saturating_sub(days - 1) };
    let mut m: BTreeMap<u64, Day> = BTreeMap::new();
    let mut seen: std::collections::HashSet<(u64, &str, u64)> = std::collections::HashSet::new();
    for e in events.iter().filter(|e| e.at / DAY >= from) {
        let d = m.entry(e.at / DAY).or_insert_with(|| Day { day: crate::util::fmt_iso(e.at / DAY * DAY)[..10].to_string(), ..Day::default() });
        match (e.kind.as_str(), e.to.as_str()) {
            ("state", "flaky") => d.flaky += 1,
            ("state", "broken") => d.broken += 1,
            ("state", "dormant") => d.dormant += 1,
            ("state", "healthy") => d.healthy += 1,
            ("quarantine", "on") => d.quarantine_on += 1,
            ("quarantine", "off") => d.quarantine_off += 1,
            ("excuse", to) => {
                if to == "pull_request" {
                    d.pull_requests_unblocked += 1;
                    if e.pr == 0 || seen.insert((e.at / DAY, e.repo.as_str(), e.pr)) {
                        d.pull_requests_distinct += 1;
                    }
                } else {
                    d.branch_runs_excused += 1;
                }
                d.runs_excused_by_quarantine += (e.from == "quarantine") as u32;
                d.failures_blocked_by_quarantine += e.blocked;
            }
            _ => {}
        }
    }
    m.into_values().collect()
}

/// One line for a reload that changed `[tests]`: each key that differs, old to new (the notify
/// address only says it changed: it may carry a token). `None` when nothing differs.
pub fn settings_event(old: &Tests, new: &Tests, at: u64) -> Option<Event> {
    let (a, b) = (serde_json::to_value(old).ok()?, serde_json::to_value(new).ok()?);
    let (a, b) = (a.as_object()?, b.as_object()?);
    let mut parts: Vec<String> = b
        .iter()
        .filter(|(k, v)| a.get(*k) != Some(*v))
        .map(|(k, v)| if k == "notify_url" { "notify_url changed".to_string() } else { format!("{k} {} -> {v}", a.get(k).map(|x| x.to_string()).unwrap_or_default()) })
        .collect();
    parts.sort();
    (!parts.is_empty()).then(|| Event { at, kind: "settings".into(), note: format!("[tests] changed: {}", parts.join("; ")), ..Event::default() })
}

/// The report's section (and so the health issue's) of the newest changes: the last 15, with
/// the counts of the last 14 days. Empty when nothing was recorded.
pub fn section(state_dir: &str) -> String {
    let (events, _) = match read(state_dir) {
        Ok(data) => data,
        Err(e) => return format!("\n## 测试状态的变化\n\n无法读取事件日志：{}\n", md_cell(&e)),
    };
    if events.is_empty() {
        return String::new();
    }
    let mut s = String::from("\n## 测试状态的变化\n\n最近 14 天每天的变化数：\n\n| 日期 | flaky | broken | dormant | healthy | 自动隔离开 | 自动隔离关 | 因豁免而继续的 PR 运行 |\n|---|---|---|---|---|---|---|---|\n");
    for d in trend(&events, 14, crate::util::now()) {
        s.push_str(&format!("| {} | {} | {} | {} | {} | {} | {} | {} |\n", d.day, d.flaky, d.broken, d.dormant, d.healthy, d.quarantine_on, d.quarantine_off, d.pull_requests_unblocked));
    }
    s.push_str("\n最近的变化：\n\n");
    for e in events.iter().rev().take(15).rev() {
        s.push_str(&format!("- {}\n", md_cell(&words(e))));
    }
    s
}

/// What a state change leaves on the record of a test.
#[derive(Clone, Debug, PartialEq)]
pub struct Change {
    pub key: String,
    pub shown: String,
    pub quarantined: bool,
    pub events: Vec<Event>,
}

/// The changes whose events all fit in one write (`MAX_PER_PASS`), and those events: only these
/// are marked written; the rest are found again by the next pass.
pub fn fit(changes: Vec<Change>) -> (Vec<Change>, Vec<Event>) {
    let (mut kept, mut events) = (Vec::new(), Vec::new());
    for c in changes {
        if events.len() + c.events.len() > MAX_PER_PASS {
            break;
        }
        events.extend(c.events.iter().cloned());
        kept.push(c);
    }
    (kept, events)
}

impl Ledger {
    /// Tests whose state, as a reader sees it (`view`), or whose automatic quarantine differs
    /// from what the log last said. A record from before this log is brought up to date without
    /// an event. Pure: `apply_shown` records that the changes were written. At most
    /// `MAX_PER_PASS` changes per call; the rest come in the next pass.
    pub fn transitions(&self, cfg: &Tests, now: u64) -> Vec<Change> {
        let mut out = Vec::new();
        for (k, h) in &self.health {
            if out.len() >= MAX_PER_PASS {
                break;
            }
            let Some((repo, branch, job, workflow)) = super::workflow::split_hkey(k) else { continue };
            let last = self.jobs.get(&super::workflow::Scope::new(repo, branch, workflow, job).job_key()).copied().unwrap_or(0);
            let v = view(h, now, last);
            let word = v.word().to_string();
            let q = !matches!(v, View::Dormant | View::Healthy) && actionable(h, now) && ((cfg.auto_quarantine && h.state == State::Flaky) || (cfg.quarantine_broken && h.state == State::Broken));
            if word == h.shown && q == h.shown_q {
                continue;
            }
            let base = Event { at: now, repo: repo.into(), branch: branch.into(), workflow: workflow.into(), job: job.into(), test: h.name.clone(), ..Event::default() };
            let mut events = Vec::new();
            if !h.shown.is_empty() {
                if word != h.shown {
                    events.push(Event { kind: "state".into(), from: h.shown.clone(), to: word.clone(), note: crate::testhealth::confidence(h), ..base.clone() });
                }
                if q != h.shown_q {
                    let (from, to) = if q { ("off", "on") } else { ("on", "off") };
                    events.push(Event { kind: "quarantine".into(), from: from.into(), to: to.into(), note: format!("{} test", word), ..base });
                }
            }
            out.push(Change { key: k.clone(), shown: word, quarantined: q, events });
        }
        out
    }

    /// Records what `transitions` returned as written.
    pub fn apply_shown(&mut self, changes: &[Change]) {
        for c in changes {
            if let Some(h) = self.health.get_mut(&c.key) {
                h.shown = c.shown.clone();
                h.shown_q = c.quarantined;
            }
        }
    }
}

/// The notify address's own record: how many were sent, and the last failure.
#[derive(Serialize, Deserialize, Default, Clone, Debug, PartialEq)]
pub struct Notified {
    pub sent: u64,
    /// Changes waiting, and changes dropped from a full queue.
    pub queued: u64,
    pub overflow: u64,
    pub failed: u64,
    pub last_error: String,
    pub last_error_at: u64,
    pub last_ok_at: u64,
}

pub const NOTIFY_FILE: &str = "test-notify.json";

fn notified(state_dir: &str) -> Result<Notified, String> {
    let path = format!("{state_dir}/{NOTIFY_FILE}");
    match load(&path)? {
        Some(text) => serde_json::from_str(&text).map_err(|e| format!("{path}: {e}")),
        None => Ok(Notified::default()),
    }
}

impl Notified {
    fn last_try_failed(&self) -> bool {
        // A pump stops at the first failure. When both happened in one second, failure was last.
        self.failed != 0 && self.last_error_at >= self.last_ok_at
    }
}

/// What `doctor` says of the notify address: nothing when none is set, a failure when the last
/// try failed and no later one worked.
pub fn notify_check(cfg: &Tests, state_dir: &str, now: u64) -> Option<(String, String, String)> {
    if cfg.notify_url.is_empty() {
        return None;
    }
    let (n, waiting) = match notified(state_dir).and_then(|n| Ok((n, queued(state_dir)?.len()))) {
        Ok(pair) => pair,
        Err(e) => return Some(("FAIL".into(), format!("tests: cannot read notification state: {e}"), "check the queue and status files and state directory permissions".into())),
    };
    if n.last_try_failed() {
        Some(("FAIL".into(), format!("tests: the notify address does not take the state changes ({} sent, {} failed, last {} ago): {}", n.sent, n.failed, format!("{} min", now.saturating_sub(n.last_error_at) / 60), n.last_error), "check [tests] notify_url: it must accept a JSON POST and answer 2xx".into()))
    } else {
        let status = if n.sent == 0 { "no notification delivered yet" } else { "notify address answers" };
        Some((if n.overflow > 0 { "WARN" } else { "PASS" }.into(), format!("tests: {status} ({} sent, {waiting} waiting{})", n.sent, if n.overflow > 0 { format!(", {} dropped from a full queue", n.overflow) } else { String::new() }), if n.overflow > 0 { "the oldest changes were dropped; see `ci-pool tests log`".into() } else { String::new() }))
    }
}

/// An address with only its scheme and host: a path or query can carry a token.
pub fn masked(url: &str) -> String {
    crate::config::masked_address(url)
}

/// The body one change is sent as.
pub fn payload(e: &Event) -> serde_json::Value {
    serde_json::json!({"source": "ci-pool", "text": format!("ci-pool: {}", words(e)), "event": e})
}

pub const QUEUE_FILE: &str = "test-notify-queue.log";
/// Changes waiting for the notify address; past it the oldest go and `Notified.overflow` counts them.
pub const QUEUE_MAX: usize = 1000;
/// Requests one pass makes, and how long each may take.
pub const NOTIFY_PER_PASS: usize = 3;
const NOTIFY_TIMEOUT_SECS: u64 = 2;
/// After a failure the address is left alone this long.
const NOTIFY_BACKOFF_SECS: u64 = 60;

fn queued(state_dir: &str) -> Result<Vec<String>, String> {
    let path = format!("{state_dir}/{QUEUE_FILE}");
    let text = load(&path)?.unwrap_or_default();
    lines(&text).map(|line| {
        serde_json::from_str::<Event>(line).map_err(|e| format!("{path}: {e}"))?;
        Ok(line.to_owned())
    }).collect()
}

fn save_queue(state_dir: &str, lines: &[String]) -> Result<(), String> {
    replace(&format!("{state_dir}/{QUEUE_FILE}"), lines.join("\n").as_bytes())
}

fn save_notified(state_dir: &str, n: &Notified) -> Result<(), String> {
    replace(&format!("{state_dir}/{NOTIFY_FILE}"), &serde_json::to_vec(n).map_err(|e| e.to_string())?)
}

/// Sends the oldest queued changes, at most `NOTIFY_PER_PASS` requests of `NOTIFY_TIMEOUT_SECS`
/// each, one JSON POST per change. What was taken stays out of the queue; the first failure ends
/// the pass, leaves the rest queued and holds the address back for `NOTIFY_BACKOFF_SECS`. The
/// outcome is recorded for `doctor`.
#[cfg(windows)]
pub fn pump(cfg: &Tests, state_dir: &str, now: u64) -> Result<(), String> {
    use std::time::Duration;
    if cfg.notify_url.is_empty() {
        return Ok(());
    }
    let q = queued(state_dir)?;
    let mut n = notified(state_dir)?;
    if q.is_empty() || n.last_try_failed() && now.saturating_sub(n.last_error_at) < NOTIFY_BACKOFF_SECS {
        return Ok(());
    }
    let agent: ureq::Agent = ureq::Agent::config_builder().http_status_as_error(false).timeout_global(Some(Duration::from_secs(NOTIFY_TIMEOUT_SECS))).user_agent("ci-pool").build().into();
    let mut sent = 0;
    for line in q.iter().take(NOTIFY_PER_PASS) {
        let e = serde_json::from_str::<Event>(line).map_err(|e| format!("{QUEUE_FILE}: {e}"))?;
        let res = agent.post(&cfg.notify_url).header("Content-Type", "application/json").send(payload(&e).to_string().as_bytes()).map_err(|e| e.to_string()).and_then(|r| if r.status().is_success() { Ok(()) } else { Err(format!("status {}", r.status().as_u16())) });
        match res {
            Ok(()) => {
                sent += 1;
                n.sent += 1;
                n.last_ok_at = now;
            }
            Err(m) => {
                n.failed += 1;
                n.last_error = clip(&m.replace(&cfg.notify_url, &masked(&cfg.notify_url)), 200);
                n.last_error_at = now;
                break;
            }
        }
    }
    n.queued = (q.len() - sent) as u64;
    save_notified(state_dir, &n)?;
    if sent > 0 {
        save_queue(state_dir, &q[sent..])?;
    }
    Ok(())
}

/// Bound each field before composing a verdict, then quote the composed text at the Markdown boundary.
pub fn field(s: &str) -> &str {
    match s.char_indices().nth(200) {
        Some((i, _)) => &s[..i],
        None => s,
    }
}

pub fn inert(s: &str) -> String {
    s.chars().map(|c| match c {
        '@' => '＠', '`' => '｀', '<' => '＜', '>' => '＞', '&' => '＆',
        '[' => '［', ']' => '］', '*' => '＊', '_' => '＿', '#' => '＃',
        '\\' => '＼', '|' => '｜', '~' => '～',
        c if c.is_control() => ' ',
        c => c,
    }).collect()
}

/// A test name or other text from outside as one inert piece of a markdown table cell: a mention
/// (`@name`), markup, a link or a cell break does not act.
pub fn md_cell(s: &str) -> String {
    s.chars().take(300).map(|c| match c {
        '|' => "\\|".to_string(),
        '@' => "@\u{200b}".to_string(),
        '`' | '<' | '>' | '[' | ']' | '*' | '_' | '#' | '!' | '\\' => format!("\\{c}"),
        c if c.is_control() => " ".to_string(),
        c => c.to_string(),
    }).collect()
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::testhealth::Health;
    use std::io::Write;

    fn dir() -> String {
        static N: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let d = std::env::temp_dir().join(format!("cipool-ev-{}-{}", std::process::id(), N.fetch_add(1, std::sync::atomic::Ordering::Relaxed)));
        std::fs::create_dir_all(&d).unwrap();
        d.to_string_lossy().to_string()
    }

    fn ev(at: u64, kind: &str, to: &str) -> Event {
        Event { at, kind: kind.into(), to: to.into(), test: "t".into(), repo: "o/r".into(), ..Event::default() }
    }

    #[test]
    fn event_delivery_preserves_an_unreadable_log_and_reports_it_to_doctor() {
        let d = dir();
        let path = format!("{d}/{FILE}");
        let mut original = vec![b' '; MAX_BYTES as usize];
        original.extend_from_slice(b"\xff\n");
        std::fs::write(&path, &original).unwrap();
        let checks = crate::flaky::doctor(&d, &Tests::default(), 100);
        let result = record(&Tests::default(), &d, &[ev(100, "state", "broken")], 100);
        assert!(result.is_err(), "append returned {result:?}, {} bytes left", std::fs::metadata(&path).unwrap().len());
        assert!(std::fs::read(&path).unwrap() == original);
        assert!(checks.iter().any(|(level, what, _)| level == "FAIL" && what.contains(FILE)), "{checks:?}");
        std::fs::remove_dir_all(d).unwrap();
    }

    #[test]
    fn event_delivery_expires_old_events_even_in_a_small_log() {
        let d = dir();
        let now = 200 * DAY;
        record(&Tests::default(), &d, &[ev(now - 100 * DAY, "state", "broken")], now - 100 * DAY).unwrap();
        let recent = ev(now, "state", "healthy");
        record(&Tests::default(), &d, std::slice::from_ref(&recent), now).unwrap();
        assert_eq!(read(&d).unwrap(), (vec![recent], 0));
        std::fs::remove_dir_all(d).unwrap();
    }

    #[test]
    fn event_delivery_bounds_the_log_including_the_incoming_batch() {
        let d = dir();
        let first = ev(1, "state", "flaky");
        let mut text = serde_json::to_string(&first).unwrap();
        text.push_str(&" ".repeat(MAX_BYTES as usize - text.len() - 1));
        text.push('\n');
        let path = format!("{d}/{FILE}");
        std::fs::write(&path, text).unwrap();
        let latest = ev(2, "state", "healthy");
        record(&Tests::default(), &d, std::slice::from_ref(&latest), 2).unwrap();
        let bytes = std::fs::metadata(path).unwrap().len();
        assert!(bytes <= MAX_BYTES, "{bytes} bytes");
        assert_eq!(read(&d).unwrap().0.last(), Some(&latest));
        std::fs::remove_dir_all(d).unwrap();
    }

    #[test]
    fn the_log_is_appended_read_back_and_cut_by_size_and_by_age() {
        let d = dir();
        let now = 200 * DAY;
        record(&Tests::default(), &d, &[ev(now - 100 * DAY, "state", "flaky"), ev(now - 20 * DAY, "state", "broken")], now - 20 * DAY).unwrap();
        let (v, bad) = read(&d).unwrap();
        assert_eq!((v.len(), bad), (2, 0));
        // Twenty days later the first line has expired, and the new events cross the size cap.
        let pad = Event { note: "x".repeat(300), ..ev(now, "state", "healthy") };
        let many: Vec<Event> = (0..MAX_PER_PASS).map(|_| pad.clone()).collect();
        for _ in 0..16 {
            record(&Tests::default(), &d, &many, now).unwrap();
        }
        let len = std::fs::metadata(format!("{d}/{FILE}")).unwrap().len();
        assert!(len <= MAX_BYTES, "{len}");
        assert!(read(&d).unwrap().0.iter().all(|e| e.at + MAX_DAYS * DAY > now), "the 100-day-old line went when the file was cut");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn the_changes_written_are_only_those_that_fit_and_the_rest_wait_for_the_next_pass() {
        let c = |n: usize| Change { key: format!("k{n}"), shown: "flaky".into(), quarantined: false, events: vec![ev(1, "state", "flaky"), ev(1, "quarantine", "on")] };
        let (kept, events) = fit((0..400).map(c).collect());
        assert_eq!((kept.len(), events.len()), (250, 500), "500 events fit, so 250 changes of two");
    }

    #[test]
    fn an_address_shows_only_scheme_and_host_and_the_payload_has_text_for_a_chat_webhook() {
        assert_eq!(masked("https://user:pw@hooks.example.com/services/T0/B0/secret?x=1"), "https://hooks.example.com/...");
        assert_eq!(masked("nonsense"), "(not an address)");
        let p = payload(&ev(5, "state", "flaky"));
        assert!(p["text"].as_str().unwrap().starts_with("ci-pool: ") && p["event"]["to"] == "flaky");
    }

    #[test]
    fn control_characters_are_dropped_from_what_is_written_and_old_lines_go_at_the_cut() {
        let d = dir();
        let now = 300 * DAY;
        let bad = Event { test: "a\nb\u{7}c".into(), ..ev(now, "state", "flaky") };
        record(&Tests::default(), &d, &[bad], now).unwrap();
        assert_eq!(read(&d).unwrap().0[0].test, "abc");
        let line = serde_json::to_string(&Event { note: "x".repeat(300), ..ev(now - 100 * DAY, "state", "broken") }).unwrap();
        let mut old = String::new();
        while (old.len() as u64) <= MAX_BYTES {
            old.push_str(&line);
            old.push('\n');
        }
        std::fs::write(format!("{d}/{FILE}"), old).unwrap();
        record(&Tests::default(), &d, &[ev(now, "state", "healthy")], now).unwrap();
        assert!(read(&d).unwrap().0.iter().all(|e| e.at + MAX_DAYS * DAY > now), "the lines older than 90 days went with the cut");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_line_that_does_not_read_is_counted() {
        let d = dir();
        record(&Tests::default(), &d, &[ev(1, "state", "flaky")], 1).unwrap();
        std::fs::OpenOptions::new().append(true).open(format!("{d}/{FILE}")).unwrap().write_all(b"not json\n").unwrap();
        assert_eq!(read(&d).unwrap().1, 1);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn the_trend_counts_each_day_and_the_pull_requests_an_excuse_let_through() {
        let now = 50 * DAY + 10;
        let evs = vec![ev(now - 2 * DAY, "state", "flaky"), ev(now - 2 * DAY, "quarantine", "on"), ev(now, "state", "healthy"), ev(now, "excuse", "pull_request"), ev(now, "excuse", "branch"), ev(now - 9 * DAY, "state", "broken")];
        let t = trend(&evs, 3, now);
        assert_eq!(t.len(), 2, "{t:?}");
        assert_eq!((t[0].flaky, t[0].quarantine_on, t[1].healthy, t[1].pull_requests_unblocked, t[1].branch_runs_excused), (1, 1, 1, 1, 1));
        assert_eq!(trend(&evs, 0, now).len(), 3, "0: everything kept");
    }

    #[test]
    fn the_trend_counts_a_pull_request_once_a_day_however_many_of_its_runs_an_excuse_let_through() {
        let on = |repo: &str, pr: u64, at: u64| Event { repo: repo.into(), pr, ..ev(at, "excuse", "pull_request") };
        let evs = [on("o/a", 7, 10), on("o/a", 7, 20), on("o/b", 7, 30), on("o/a", 8, 40), on("o/a", 0, 50), on("o/a", 0, 60), on("o/a", 7, DAY + 5)];
        let t = trend(&evs, 0, DAY + 10);
        assert_eq!((t[0].pull_requests_unblocked, t[0].pull_requests_distinct), (6, 5), "#7 of o/a twice, #7 of o/b, #8, and two lines with no number");
        assert_eq!((t[1].pull_requests_unblocked, t[1].pull_requests_distinct), (1, 1), "the next day it counts again");
    }

    #[test]
    fn the_trend_counts_the_runs_let_through_because_a_red_test_was_quarantined() {
        let q = Event { from: "quarantine".into(), ..ev(10, "excuse", "pull_request") };
        let t = trend(&[q, ev(10, "excuse", "pull_request")], 0, 10);
        assert_eq!((t[0].pull_requests_unblocked, t[0].runs_excused_by_quarantine), (2, 1));
    }

    #[test]
    fn the_trend_counts_the_quarantined_tests_that_were_red_in_the_runs_it_let_through() {
        let q = |n: u32| Event { from: "quarantine".into(), blocked: n, ..ev(10, "excuse", "pull_request") };
        let t = trend(&[q(3), q(2)], 0, 10);
        assert_eq!((t[0].runs_excused_by_quarantine, t[0].failures_blocked_by_quarantine), (2, 5));
        let v = crate::quarantine::Verdict { quarantined: (0..8).map(|i| format!("t{i}")).collect(), flaky: vec!["f".into()], ..Default::default() };
        assert_eq!(quarantined_in(&format!("unit: {} | e2e: {}", v.words(), v.words())), 16, "the five named and the three more of each job, not the flaky one");
        assert_eq!(quarantined_in("known flaky: f"), 0);
    }

    #[test]
    fn a_change_of_state_is_one_event_once_and_a_record_from_before_is_adopted_silently() {
        let mut l = Ledger::default();
        let cfg = Tests::default();
        let mut h = Health { name: "t::a".into(), state: State::Broken, since: 100, fail_commits: 2, last_seen: 100, ..Health::default() };
        l.health.insert("o/r\tmain\tj\tabcd1234".into(), h.clone());
        let first = l.transitions(&cfg, 200);
        assert_eq!((first.len(), first[0].events.len(), first[0].shown.as_str()), (1, 0, "broken"), "a record without a shown state: no event");
        l.apply_shown(&first);
        assert!(l.transitions(&cfg, 200).is_empty(), "nothing changed");
        h = l.health.values().next().unwrap().clone();
        h.state = State::Flaky;
        h.since = 100;
        l.health.insert("o/r\tmain\tj\tabcd1234".into(), h);
        let t = l.transitions(&cfg, 100 + 7200);
        assert_eq!(t[0].events.iter().map(|e| (e.kind.as_str(), e.from.as_str(), e.to.as_str())).collect::<Vec<_>>(), [("state", "broken", "flaky"), ("quarantine", "off", "on")], "flaky for an hour: the pool acts on it");
        l.apply_shown(&t);
        let off = Tests { auto_quarantine: false, ..Tests::default() };
        let t2 = l.transitions(&off, 100 + 7200);
        assert_eq!(t2[0].events.iter().map(|e| (e.kind.as_str(), e.to.as_str())).collect::<Vec<_>>(), [("quarantine", "off")], "switching it off in the settings is a change too");
    }

    #[test]
    fn a_reload_that_changes_the_settings_is_one_line_naming_the_keys() {
        let a = Tests::default();
        assert!(settings_event(&a, &a, 5).is_none());
        let b = Tests { rerun_attempts: 2, notify_url: "https://x.invalid/secret".into(), ..Tests::default() };
        let e = settings_event(&a, &b, 5).unwrap();
        assert_eq!(e.kind, "settings");
        assert!(e.note.contains("rerun_attempts 1 -> 2") && e.note.contains("notify_url changed") && !e.note.contains("secret"), "{}", e.note);
    }

    #[test]
    fn the_notify_check_is_silent_without_an_address_and_fails_after_a_failure() {
        let d = dir();
        assert!(notify_check(&Tests::default(), &d, 100).is_none());
        let cfg = Tests { notify_url: "https://x.invalid/hook".into(), ..Tests::default() };
        assert_eq!(notify_check(&cfg, &d, 100).unwrap().0, "PASS");
        let n = Notified { failed: 1, last_error: "status 500".into(), last_error_at: 90, ..Notified::default() };
        std::fs::write(format!("{d}/{NOTIFY_FILE}"), serde_json::to_string(&n).unwrap()).unwrap();
        let c = notify_check(&cfg, &d, 100).unwrap();
        assert!(c.0 == "FAIL" && c.1.contains("status 500"));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_name_from_a_report_cannot_mention_anyone_or_open_markup_in_the_health_issue() {
        let s = md_cell("@octocat `x` | [a](http://b) <img>\nz");
        assert!(!s.contains("@o") && !s.contains('|') || s.contains("\\|"));
        assert!(s.contains("@\u{200b}octocat") && s.contains("\\`x\\`") && s.contains("\\[a\\]") && s.contains("\\<img\\>") && !s.contains('\n'), "{s}");
    }
}
