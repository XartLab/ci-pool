//! Why the supervisor did not start, kept where a person finds it with no supervisor running:
//! `ci-pool-fatal.log` beside the program. The service is started again after every failure (a
//! trigger every 5 minutes, and a restart each minute while it fails), so a start that cannot
//! succeed would add a line a minute for ever. Now the same message as the last line is not added
//! again: that line gets a count and the time it was last seen, rewritten in place (atomically);
//! and the file is cut to `MAX_BYTES`, oldest lines first. `ci-pool` and `ci-pool doctor` read the
//! last line and say it first, until a supervisor has written a status since.

use crate::util::{fmt_iso, parse_iso, write_atomic};
use std::path::Path;

pub(super) const FILE: &str = "ci-pool-fatal.log";

/// The most the file keeps (older lines go first; the last line always stays).
pub(super) const MAX_BYTES: usize = 32 * 1024;

/// A message longer than this is cut (it is one line, whatever the error was).
const MAX_MESSAGE: usize = 2000;

/// One line: the same message, from when to when, and how many starts.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct Entry {
    pub(super) first: u64,
    pub(super) last: u64,
    pub(super) count: u32,
    pub(super) message: String,
}

fn format_line(e: &Entry) -> String {
    format!("{} x{} last {} | {}", fmt_iso(e.first), e.count, fmt_iso(e.last), e.message)
}

/// A line of the new form, or of the old one (`<time> <message>`, one start).
fn parse_line(l: &str) -> Option<Entry> {
    let (head, message) = l.split_once(" | ").map(|(h, m)| (Some(h), m)).unwrap_or((None, l));
    if let Some(h) = head {
        let mut w = h.split_whitespace();
        let (first, count, word, last) = (w.next()?, w.next()?, w.next()?, w.next()?);
        if word == "last" && w.next().is_none() {
            return Some(Entry { first: parse_iso(first)?, last: parse_iso(last)?, count: count.strip_prefix('x')?.parse().ok()?, message: message.to_string() });
        }
    }
    let (t, rest) = l.split_once(' ')?;
    let at = parse_iso(t)?;
    Some(Entry { first: at, last: at, count: 1, message: rest.to_string() })
}

fn one_line(msg: &str) -> String {
    msg.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(MAX_MESSAGE).collect()
}

/// The file's text after a start failed with `msg` at `at`. Pure.
pub(super) fn record(old: &str, msg: &str, at: u64) -> String {
    let msg = one_line(msg);
    let mut lines: Vec<String> = old.lines().filter(|l| !l.trim().is_empty()).map(str::to_string).collect();
    match lines.last().and_then(|l| parse_line(l)).filter(|e| e.message == msg) {
        Some(e) => {
            let n = lines.len();
            lines[n - 1] = format_line(&Entry { last: at.max(e.last), count: e.count.saturating_add(1), ..e });
        }
        None => lines.push(format_line(&Entry { first: at, last: at, count: 1, message: msg })),
    }
    // Oldest lines go until it fits; the last one is the one that matters and stays.
    let mut total: usize = lines.iter().map(|l| l.len() + 1).sum();
    let mut drop = 0;
    while total > MAX_BYTES && drop + 1 < lines.len() {
        total -= lines[drop].len() + 1;
        drop += 1;
    }
    lines.drain(..drop);
    lines.iter().map(|l| format!("{l}\n")).collect()
}

/// Adds a failed start to the file in `dir`.
pub(super) fn append(dir: &Path, msg: &str, at: u64) -> std::io::Result<()> {
    let old = std::fs::read_to_string(dir.join(FILE)).unwrap_or_default();
    write_atomic(dir.join(FILE), record(&old, msg, at).as_bytes())
}

/// The last line of the file in `dir`.
pub(super) fn last_entry(dir: &Path) -> Option<Entry> {
    std::fs::read_to_string(dir.join(FILE)).ok()?.lines().rev().find(|l| !l.trim().is_empty()).and_then(parse_line)
}

/// What a reader says of the last failed start: only while no supervisor has written a status since
/// (`status_at`: when `status.json` was last written; 0: never), because one that started fine
/// answers it. Pure.
pub(super) fn said(e: &Entry, status_at: u64) -> Option<String> {
    if e.last <= status_at {
        return None;
    }
    Some(format!(
        "the supervisor does not start: {} (since {}, {} {}, last {})",
        e.message,
        fmt_iso(e.first),
        e.count,
        if e.count == 1 { "try" } else { "tries" },
        fmt_iso(e.last)
    ))
}

/// The message of the last failed start in `dir`, under the same condition as `say_for`.
pub(super) fn reason_for(dir: &Path, state_dir: Option<&str>) -> Option<String> {
    let status_at = state_dir.and_then(|d| std::fs::read(format!("{d}/status.json")).ok()).and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok()).and_then(|v| v["ts"].as_str().and_then(parse_iso)).unwrap_or(0);
    let e = last_entry(dir)?;
    (e.last > status_at).then_some(e.message)
}

/// What is said of the last failed start in `dir`, given the state directory a status may be in.
pub(super) fn say_for(dir: &Path, state_dir: Option<&str>) -> Option<String> {
    let status_at = state_dir.and_then(|d| std::fs::read(format!("{d}/status.json")).ok()).and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok()).and_then(|v| v["ts"].as_str().and_then(parse_iso)).unwrap_or(0);
    said(&last_entry(dir)?, status_at)
}

#[cfg(test)]
mod tests {
    use super::*;

    const T: u64 = 1_800_000_000;

    #[test]
    fn the_same_failure_over_and_over_is_one_line_with_a_count_and_the_time_it_was_last_seen() {
        let mut text = String::new();
        for n in 0..500u64 {
            text = record(&text, "ci-pool.toml: line 3: unknown key `ownres`", T + n * 60);
        }
        // Before: 500 lines.
        assert_eq!(text.lines().count(), 1, "{text}");
        let e = last_entry_of(&text);
        assert_eq!((e.count, e.first, e.last), (500, T, T + 499 * 60));
        // Another failure is a line of its own, and the first one keeps its count.
        text = record(&text, "gh auth token: not logged in", T + 40_000);
        assert_eq!(text.lines().count(), 2);
        assert_eq!(parse_line(text.lines().next().unwrap()).unwrap().count, 500);
        // The first one back is a new line again: only the last line is the same failure.
        text = record(&text, "ci-pool.toml: line 3: unknown key `ownres`", T + 40_060);
        assert_eq!(text.lines().count(), 3);
    }

    fn last_entry_of(text: &str) -> Entry {
        parse_line(text.lines().last().unwrap()).unwrap()
    }

    #[test]
    fn failures_that_differ_every_time_are_cut_to_the_size_and_the_last_one_stays() {
        let mut text = String::new();
        for n in 0..5000u64 {
            text = record(&text, &format!("start failed in a new way {n}: {}", "x".repeat(100)), T + n);
        }
        assert!(text.len() <= MAX_BYTES, "{}", text.len());
        assert!(last_entry_of(&text).message.starts_with("start failed in a new way 4999"));
        // One message longer than the whole file is cut to a line and stays.
        let big = record("", &"y".repeat(100_000), T);
        assert!(big.len() < MAX_MESSAGE + 100 && big.lines().count() == 1);
    }

    #[test]
    fn a_line_of_the_old_form_is_read_and_a_new_failure_after_it_starts_a_line() {
        let old = "2026-12-14T10:00:00Z another ci-pool holds the lock: x\n2026-12-14T10:01:00Z another ci-pool holds the lock: x\n";
        let e = last_entry_of(old);
        assert_eq!((e.count, e.message.as_str()), (1, "another ci-pool holds the lock: x"));
        let text = record(old, "another ci-pool holds the lock: x", T);
        assert_eq!(text.lines().count(), 2, "the old line stays as it was, the new form starts after it: {text}");
        assert_eq!(last_entry_of(&text).count, 2);
    }

    #[test]
    fn a_reader_says_the_last_failed_start_until_a_status_is_written_after_it() {
        let e = Entry { first: T, last: T + 600, count: 11, message: "no token".into() };
        let said = said(&e, 0).unwrap();
        assert!(said.starts_with("the supervisor does not start: no token (since ") && said.contains("11 tries"), "{said}");
        assert!(super::said(&e, T + 599).is_some() && super::said(&e, T + 600).is_none(), "a status written after the last failure: it started");
        assert!(super::said(&Entry { count: 1, ..e }, 0).unwrap().contains(", 1 try,"));
    }

    #[test]
    fn the_file_is_written_whole_and_read_back() {
        let d = std::env::temp_dir().join(format!("cipool-fatal-{}-{}", std::process::id(), crate::util::now_ms()));
        std::fs::create_dir_all(&d).unwrap();
        assert_eq!(last_entry(&d), None);
        append(&d, "a", T).unwrap();
        append(&d, "a", T + 60).unwrap();
        assert_eq!(last_entry(&d), Some(Entry { first: T, last: T + 60, count: 2, message: "a".into() }));
        assert!(say_for(&d, None).unwrap().contains("2 tries"));
        let state = d.join("state");
        std::fs::create_dir_all(&state).unwrap();
        std::fs::write(state.join("status.json"), serde_json::json!({"ts": fmt_iso(T + 61)}).to_string()).unwrap();
        assert_eq!(say_for(&d, state.to_str()), None, "a supervisor wrote a status after it");
        let _ = std::fs::remove_dir_all(&d);
    }
}
