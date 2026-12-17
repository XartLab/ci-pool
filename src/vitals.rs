//! What the overview (`ci-pool` with no arguments, `ci-pool status`, the MCP `status` tool) says
//! beyond what is running now: the last 24 hours, and the merge queues as their own state files
//! show them. The supervisor keeps the ledger in its state directory, so the overview never
//! calls GitHub for a number.
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};

const DAY: u64 = 86_400;
/// More than a pool of this size starts in a day; the cap only keeps a runaway file small.
const MAX_EVENTS: usize = 20_000;
/// A file that cannot be written is said once per run of the program, not on every pass.
static WRITE_SAID: AtomicBool = AtomicBool::new(false);

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Ev {
    pub t: u64,
    /// "job": a runner was started for a job. "again": a run was asked to run again.
    pub kind: String,
    /// For "again": the reason, as `outcome::words` says it.
    #[serde(default)]
    pub why: String,
    /// For "job": seconds from the job being queued to its runner starting, when known.
    #[serde(default)]
    pub wait: Option<u64>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Ledger {
    /// When the ledger started, so a young one says it covers less than a day.
    pub since: u64,
    pub ev: Vec<Ev>,
    /// Changed since the last write; only a changed ledger is written.
    #[serde(skip)]
    dirty: bool,
}

impl Ledger {
    pub fn load(path: &str, now: u64) -> Ledger {
        let mut l: Ledger = std::fs::read(path).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
        if l.since == 0 {
            l.since = now;
        }
        l.prune(now);
        l
    }

    /// Writes the file only when the ledger changed since the last write.
    pub fn save(&mut self, path: &str) {
        if !self.dirty {
            return;
        }
        match crate::util::write_atomic(path, &serde_json::to_vec(self).unwrap_or_default()) {
            Ok(()) => self.dirty = false,
            Err(e) => {
                if !WRITE_SAID.swap(true, Ordering::Relaxed) {
                    crate::log!("vitals: cannot write {path}: {e}; the last day is kept in memory and written again at each change");
                }
            }
        }
    }

    fn prune(&mut self, now: u64) {
        let before = self.ev.len();
        self.ev.retain(|e| e.t + DAY > now);
        if self.ev.len() > MAX_EVENTS {
            let drop = self.ev.len() - MAX_EVENTS;
            self.ev.drain(..drop);
        }
        if self.ev.len() < before {
            self.dirty = true;
        }
    }

    pub fn job_started(&mut self, now: u64, wait: Option<u64>) {
        self.ev.push(Ev { t: now, kind: "job".into(), why: String::new(), wait });
        self.dirty = true;
        self.prune(now);
    }

    pub fn run_again(&mut self, now: u64, why: &str) {
        self.ev.push(Ev { t: now, kind: "again".into(), why: why.to_string(), wait: None });
        self.dirty = true;
        self.prune(now);
    }

    /// The fields `status.json` gets: `day`.
    pub fn summary(&self, now: u64) -> Value {
        let recent: Vec<&Ev> = self.ev.iter().filter(|e| e.t + DAY > now).collect();
        let mut waits: Vec<u64> = recent.iter().filter(|e| e.kind == "job").filter_map(|e| e.wait).collect();
        waits.sort_unstable();
        let mut again: BTreeMap<&str, u64> = BTreeMap::new();
        for e in recent.iter().filter(|e| e.kind == "again") {
            *again.entry(e.why.as_str()).or_default() += 1;
        }
        json!({
            "covers_secs": now.saturating_sub(self.since).min(DAY),
            "jobs": recent.iter().filter(|e| e.kind == "job").count(),
            "again": again.values().sum::<u64>(),
            "again_by_kind": again,
            "wait_median_secs": waits.get(waits.len() / 2),
            "waits_known": waits.len(),
        })
    }
}

/// One open merge queue, from its state file (`merge_queue::core::State`) and what its last
/// pass said. The state keeps the batches under test and the parts of a failed batch still to
/// test; the pull requests that carry the label but are not in a batch yet are read from GitHub
/// by the queue on each pass and kept nowhere, so they are not counted here.
pub fn queue_row(name: &str, state: &Value, last: &str, now: u64) -> Value {
    let prs = |v: &Value| v.as_array().map(|a| a.iter().filter_map(Value::as_u64).collect::<Vec<_>>()).unwrap_or_default();
    // The batch at the front, and those tested at the same time on top of it or beside it.
    let mut testing = prs(&state["cur"]["prs"]);
    testing.extend(state["spec"].as_array().into_iter().flatten().flat_map(|b| prs(&b["prs"])));
    // A part of a failed batch is a list of numbers (an older state file) or an object holding one.
    let pending: Vec<u64> = state["pending"].as_array().into_iter().flatten().flat_map(|p| if p.is_array() { prs(p) } else { prs(&p["prs"]) }).collect();
    json!({
        "name": name,
        "testing": testing,
        "testing_secs": state["cur"]["started"].as_u64().filter(|_| !testing.is_empty()).map(|s| now.saturating_sub(s)),
        "retesting": pending,
        "last": last,
        // The base branch is red since a merge nothing tested together: the queue goes on one batch at a time, and a person is told (`doubt` of the queue).
        "base_red": state["doubt"]["red"].as_object().map(|_| json!({"prs": prs(&state["doubt"]["red"]["prs"]), "secs": state["doubt"]["red"]["since"].as_u64().map(|s| now.saturating_sub(s))})),
        // How many passes in a row could not read what pauses and freezes it (nothing started or landed in them).
        "rules_unread": state["rules_unread"].as_u64().unwrap_or(0),
    })
}

/// A queue whose every step has failed for this long needs a person: `doctor` FAILs and the overview
/// lists it (shorter runs are a blip of GitHub, which the queue tries again by itself).
pub const QUEUE_ERROR_FAIL_SECS: u64 = 600;

/// What a queue's entry in the merge queue's `status.json` says of its failing steps: the error and
/// how long the steps that were tried have failed (`error_secs`, counted by the queue across tried
/// passes that followed each other: passes held by a limit, panics and early returns are not in it;
/// None when the last tried step worked).
pub fn queue_failing(entry: &Value) -> Option<(String, u64)> {
    let e = entry["error"].as_str().filter(|e| !e.is_empty())?;
    Some((e.to_string(), entry["error_secs"].as_u64()?))
}

/// What a queue's entry says the failing steps were about, typed (`error_kind`, `error_repo`,
/// `error_label`): `Null` for a status file written before the kind was kept, which the consumer reads
/// from the error's words in the one place that does (`cause_of`).
pub fn queue_cause(entry: &Value) -> Value {
    match entry["error_kind"].as_str() {
        Some(k) => json!({"kind": k, "repo": entry["error_repo"].as_str().unwrap_or(""), "label": entry["error_label"].as_str().unwrap_or("")}),
        None => Value::Null,
    }
}

/// The typed cause of a failing queue: what its entry says, or, for an old status file, what its
/// error's words say.
#[cfg(windows)]
pub fn cause_of(error: &str, cause: &Value) -> merge_queue::core::failing::Cause {
    use merge_queue::core::failing::{of_legacy_words, Cause, Kind};
    match cause["kind"].as_str().and_then(Kind::of_code) {
        Some(kind) => Cause { kind, repo: cause["repo"].as_str().unwrap_or("").to_string(), label: cause["label"].as_str().unwrap_or("").to_string() },
        None => of_legacy_words(error),
    }
}

/// What a queue's entry says of passes that panicked: how many in a row and the last one's message
/// and place (None when its last pass did not panic).
pub fn queue_panicking(entry: &Value) -> Option<(u32, String)> {
    let n = entry["panics"].as_u64().filter(|n| *n > 0)? as u32;
    Some((n, entry["panic"].as_str().unwrap_or("").to_string()))
}

/// Passes in a row that panicked before `doctor` fails and the overview says so.
pub const QUEUE_PANIC_FAIL_PASSES: u32 = 3;

/// Whether the merge queue's `status.json` was written lately enough to be believed: the same rule
/// `doctor` uses (a queue process that died leaves its last words, which say nothing of now).
pub fn status_fresh(ts: Option<u64>, now: u64, poll_secs: u64) -> bool {
    ts.is_some_and(|t| now.saturating_sub(t) < poll_secs * 6 + 60)
}

/// The file the queue keeps for `repo@base` (the same naming as the queue itself uses).
pub fn queue_state_path(dir: &str, name: &str) -> String {
    format!("{dir}/{}.json", name.replace(['/', '\\', ':'], "_"))
}

/// A row per queue the supervisor's merge queue has open, read from its state directory.
pub fn queue_rows(dir: &str, now: u64, poll_secs: u64) -> Vec<Value> {
    let read = |p: &str| std::fs::read(p).ok().and_then(|b| serde_json::from_slice::<Value>(&b).ok());
    let status = read(&format!("{dir}/status.json")).unwrap_or(Value::Null);
    let open = read(&format!("{dir}/open.json")).unwrap_or(Value::Null);
    let names: Vec<String> = open
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|r| Some(format!("{}@{}", r["name"].as_str()?, r["base"].as_str().unwrap_or(""))))
        .collect();
    let fresh = status_fresh(status["ts"].as_u64(), now, poll_secs);
    let held = status["waiting"]["why"].as_str().map(str::to_string);
    let entry_of = |name: &str| status["queues"].as_array().into_iter().flatten().find(|q| q["name"].as_str().is_some_and(|n| n.eq_ignore_ascii_case(name))).cloned().unwrap_or(Value::Null);
    let last_of = |name: &str| entry_of(name)["last"].as_str().unwrap_or("").to_string();
    // The merge queue runs on the Windows host only; the Linux half has no such crate and no such files.
    #[cfg(windows)]
    let notes = merge_queue::gh::conflict_io::memory_notes(dir, now);
    #[cfg(not(windows))]
    let notes: Vec<(String, bool, String)> = Vec::new();
    names
        .iter()
        .map(|n| {
            let state = read(&queue_state_path(dir, n)).unwrap_or(Value::Null);
            let mut row = queue_row(n, &state, &last_of(n), now);
            if fresh {
                match (&held, queue_failing(&entry_of(n))) {
                    // A pass the rate limit holds is a wait, never a failure.
                    (Some(why), _) => row["waiting"] = json!(why),
                    (None, Some((e, secs))) => {
                        row["error"] = json!(e);
                        row["failing_secs"] = json!(secs);
                        row["error_cause"] = queue_cause(&entry_of(n));
                    }
                    _ => {}
                }
                if let Some((n, said)) = queue_panicking(&entry_of(n)) {
                    row["panics"] = json!(n);
                    row["panic"] = json!(said);
                }
            }
            // What the conflict passes could not read of what they remember, while it still matters. A note, not a
            // need: nobody has anything to do, and the overview says it among what the queue is doing.
            let stem = n.replace(['/', '\\', ':'], "_");
            row["notes"] = json!(notes.iter().filter(|(q, urgent, _)| *urgent && *q == stem).map(|(_, _, words)| words.clone()).collect::<Vec<_>>());
            row["needs"] = needs_of(&status, n);
            row
        })
        .collect()
}

/// What the queue named `name` says a person has to look at (see `merge_queue::core::stack::needs`): one
/// entry each of `{pr, what, fix}`, from the last pass's `status.json`.
pub fn needs_of(status: &Value, name: &str) -> Value {
    let q = status["queues"].as_array().into_iter().flatten().find(|q| q["name"].as_str().is_some_and(|n| n.eq_ignore_ascii_case(name)));
    q.map(|q| q["needs"].clone()).filter(Value::is_array).unwrap_or_else(|| json!([]))
}

/// Every need in a queue `status.json` (those of no single queue first, then each queue's), as the line
/// `ci-pool doctor` says and the fix that goes with it.
pub fn needs_lines(status: &Value) -> Vec<(String, String)> {
    let line = |who: String, n: &Value| (format!("{who}: {}", n["what"].as_str().unwrap_or("?")), n["fix"].as_str().unwrap_or("ci-pool queue --once").to_string());
    let mut out: Vec<(String, String)> = status["needs"].as_array().into_iter().flatten().map(|n| line("merge queue".into(), n)).collect();
    for q in status["queues"].as_array().into_iter().flatten() {
        out.extend(q["needs"].as_array().into_iter().flatten().map(|n| line(format!("merge queue {}", q["name"].as_str().unwrap_or("?")), n)));
    }
    out
}

/// What no single queue owns and a person has to look at: the owners whose labelled pull requests are
/// more than the search shows.
pub fn queue_needs(dir: &str) -> Vec<Value> {
    std::fs::read(format!("{dir}/status.json")).ok().and_then(|b| serde_json::from_slice::<Value>(&b).ok()).and_then(|v| v["needs"].as_array().cloned()).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(windows)]
    #[test]
    fn a_queue_row_carries_the_hold_on_pushes_after_an_unreadable_memory_until_it_is_over() {
        let dir = std::env::temp_dir().join(format!("ci-pool-queue-rows-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("conflicts")).unwrap();
        let d = dir.to_string_lossy().to_string();
        std::fs::write(dir.join("open.json"), r#"[{"name": "o/a", "base": "main"}]"#).unwrap();
        std::fs::write(dir.join("conflicts").join("o_a@main.json"), r#"{"version": 1, "hold_until": 4600}"#).unwrap();
        std::fs::write(dir.join("conflicts").join("o_a@main.json.unread.1000"), "{ no").unwrap();
        let note = |now: u64| queue_rows(&d, now, 20)[0]["notes"][0].as_str().map(str::to_string);
        let held = note(1000).expect("held");
        assert!(held.contains("held for another 60 min") && held.contains("kept beside it as o_a@main.json.unread.1000"), "{held}");
        let row = queue_rows(&d, 1000, 20);
        assert_eq!(row[0]["needs"], json!([]), "it is a note, not a need: {row:?}");
        assert_eq!(note(4600), None, "the hold is over: nothing needs a look, and the file set aside is only listed by doctor");
        std::fs::write(dir.join("conflicts").join("o_a@main.json"), "{ cut").unwrap();
        assert!(note(5000).unwrap().contains("cannot be read"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn what_a_queue_keeps_failing_at_is_read_from_its_status_for_the_doctor_and_the_overview() {
        let status = json!({"ts": 1, "needs": [{"pr": null, "what": "o: more than 1000 pull requests carry the label", "fix": "take the label off"}],
            "queues": [{"name": "o/a@main", "last": "idle", "needs": [{"pr": 7, "what": "#7 stands on b6 and pointing it at main failed: 502", "fix": "change the base branch of #7 to main on GitHub"}]},
                       {"name": "o/b@main", "last": "idle"}]});
        let lines = needs_lines(&status);
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0], ("merge queue: o: more than 1000 pull requests carry the label".to_string(), "take the label off".to_string()));
        assert_eq!(lines[1].0, "merge queue o/a@main: #7 stands on b6 and pointing it at main failed: 502");
        assert_eq!(needs_of(&status, "O/A@main").as_array().map(Vec::len), Some(1));
        assert_eq!(needs_of(&status, "o/b@main"), json!([]));
        assert!(needs_lines(&json!({})).is_empty());
    }

    #[test]
    fn the_ledger_counts_a_day_and_forgets_the_rest() {
        let mut l = Ledger { since: 1000, ev: vec![], dirty: false };
        l.job_started(1000, Some(30));
        l.job_started(2000, Some(10));
        l.job_started(3000, None);
        l.run_again(3100, "the disk filled up");
        l.run_again(3200, "the disk filled up");
        l.run_again(3300, "the pool stopped while the job ran");
        let s = l.summary(4000);
        assert_eq!((s["jobs"].as_u64(), s["again"].as_u64(), s["waits_known"].as_u64(), s["wait_median_secs"].as_u64()), (Some(3), Some(3), Some(2), Some(30)));
        assert_eq!(s["again_by_kind"]["the disk filled up"], 2);
        assert_eq!(s["covers_secs"], 3000);
        // A day later the first events are gone, and the ledger covers a full day.
        l.job_started(1000 + DAY + 1, Some(5));
        let s = l.summary(1000 + DAY + 1);
        assert_eq!((s["jobs"].as_u64(), s["covers_secs"].as_u64()), (Some(3), Some(DAY)));
        assert!(Ledger::default().summary(5)["wait_median_secs"].is_null());
    }

    #[test]
    fn the_ledger_is_written_only_when_it_changed() {
        let dir = std::env::temp_dir().join(format!("ci-pool-vitals-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("day.json").to_string_lossy().into_owned();
        let mut l = Ledger { since: 1000, ..Default::default() };
        l.job_started(1000, Some(3));
        l.save(&path);
        assert!(std::path::Path::new(&path).exists());
        // Nothing new: saving again writes nothing, so a deleted file stays deleted.
        std::fs::remove_file(&path).unwrap();
        l.save(&path);
        assert!(!std::path::Path::new(&path).exists());
        // A new event is written, and a loaded ledger starts clean.
        l.run_again(1100, "the disk filled up");
        l.save(&path);
        let mut back = Ledger::load(&path, 1200);
        assert_eq!(back.ev, l.ev);
        std::fs::remove_file(&path).unwrap();
        back.save(&path);
        assert!(!std::path::Path::new(&path).exists());
        // Pruning what a day has passed over is a change too.
        let mut old = Ledger::load(&path, 1000 + DAY + 1);
        old.ev = l.ev.clone();
        old.prune(1000 + DAY + 50);
        old.save(&path);
        assert!(std::path::Path::new(&path).exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_queues_failing_steps_are_read_from_its_status_entry() {
        let e = json!({"name": "o/a@main", "last": "x", "error": "GitHub did not answer", "error_since": 400, "error_secs": 90});
        assert_eq!(queue_failing(&e), Some(("GitHub did not answer".to_string(), 90)), "the seconds the queue counted, not the time since the first failure");
        assert_eq!(queue_failing(&json!({"name": "o/a@main", "error": null, "error_since": null, "error_secs": null})), None);
        assert_eq!(queue_failing(&json!({"name": "o/a@main"})), None);
        // A status file a dead process left is not believed; a held pass is a wait.
        assert!(status_fresh(Some(1000), 1000 + 6 * 10 + 59, 10) && !status_fresh(Some(1000), 1000 + 6 * 10 + 60, 10) && !status_fresh(None, 1000, 10));
        let dir = std::env::temp_dir().join(format!("ci-pool-vitals-failing-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let d = dir.to_string_lossy().to_string();
        let write = |name: &str, v: Value| std::fs::write(dir.join(name), v.to_string()).unwrap();
        write("open.json", json!([{"name": "o/a", "base": "main"}]));
        let queue = json!({"name": "o/a@main", "last": "x", "error": "GitHub did not answer", "error_since": 400, "error_secs": 900});
        write("status.json", json!({"ts": 1000, "queues": [queue.clone()]}));
        assert_eq!(queue_rows(&d, 1020, 10)[0]["failing_secs"], 900);
        assert!(queue_rows(&d, 1000 + 100_000, 10)[0]["error"].is_null(), "a queue process that died: its words are old");
        write("status.json", json!({"ts": 1000, "waiting": {"until": 1500, "why": "GitHub's rate limit"}, "queues": [queue]}));
        let r = &queue_rows(&d, 1020, 10)[0];
        assert!(r["error"].is_null() && r["waiting"] == "GitHub's rate limit", "held by a limit: a wait, not a failure");
        // Passes that panicked are shown with the message and place.
        write("status.json", json!({"ts": 1000, "queues": [{"name": "o/a@main", "panics": 3, "panic": "boom at src/x.rs:9"}]}));
        let r = &queue_rows(&d, 1020, 10)[0];
        assert_eq!((r["panics"].as_u64(), r["panic"].as_str()), (Some(3), Some("boom at src/x.rs:9")));
        assert_eq!(queue_panicking(&json!({"panics": 0})), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_queue_row_says_what_is_under_test_and_for_how_long() {
        let st = json!({"cur": {"prs": [4, 7], "started": 900, "tip": "x"}, "pending": [[9], [11, 12]]});
        let r = queue_row("o/a@main", &st, "waiting for CI on [4, 7]", 1000);
        assert_eq!((&r["testing"], &r["testing_secs"], &r["retesting"]), (&json!([4, 7]), &json!(100), &json!([9, 11, 12])));
        let idle = queue_row("o/a@main", &json!({"cur": null, "pending": []}), "idle", 1000);
        assert!(idle["testing"].as_array().unwrap().is_empty() && idle["testing_secs"].is_null());
        assert_eq!(queue_state_path("d", "o/a@main"), "d/o_a@main.json");
    }

    #[test]
    fn a_queue_row_says_when_the_base_branch_is_held_red() {
        let ok = queue_row("o/a@main", &json!({"cur": null, "pending": [], "doubt": {"seq": 1, "landings": [], "probe": null, "red": null}}), "", 1000);
        assert!(ok["base_red"].is_null());
        let st = json!({"cur": null, "pending": [[9]], "doubt": {"seq": 1, "red": {"commit": "c", "prs": [3, 5], "since": 940}}});
        assert_eq!(queue_row("o/a@main", &st, "", 1000)["base_red"], json!({"prs": [3, 5], "secs": 60}));
        assert!(queue_row("o/a@main", &json!({"cur": null}), "", 1000)["base_red"].is_null(), "a state written before it has none");
    }

    #[test]
    fn a_queue_row_counts_the_batches_tested_at_once_and_the_parts_of_a_split_in_either_shape() {
        let st = json!({"cur": {"prs": [4], "started": 900}, "spec": [{"prs": [5, 6], "started": 950}], "pending": [{"prs": [9], "round": 1}, [11, 12]]});
        let r = queue_row("o/a@main", &st, "", 1000);
        assert_eq!((&r["testing"], &r["testing_secs"], &r["retesting"]), (&json!([4, 5, 6]), &json!(100), &json!([9, 11, 12])));
    }
}
