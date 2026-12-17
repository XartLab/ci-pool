//! The top and the bottom of a pull request's comment: a picture of how far it got (queued,
//! checking, merging, merged) and the folded "So far" table of every state it went through, with
//! times. The history is kept in `Memory::so_far` and written into the report as `so_far`, so a
//! script reads it as well. Also the requeue checkbox of a pull request taken out
//! (`requeue_checkbox`) and reading it back. Pure.
use super::{span, Memory, View, REPORT_MARK};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::time::{Duration, UNIX_EPOCH};

/// One state a pull request was in (a `Stage::code`), from when (seconds since the epoch).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Step {
    pub state: String,
    pub since: u64,
}

/// The most states a history keeps; the oldest go first.
pub const MAX_STEPS: usize = 30;
/// The state written when a ticked box put the label back, until the queue sees the label.
pub const REQUEUED: &str = "requeued";
/// The words of the requeue checkbox; a ticked box is found by them.
pub const REQUEUE: &str = "Put this pull request back in the merge queue";
/// A box is read for this long after the pull request was taken out.
pub const REQUEUE_SECS: u64 = 14 * 86400;

/// The history once the pull request is in state `code` at `now`: a new step when it changed.
pub fn advance(hist: &[Step], code: &str, now: u64) -> Vec<Step> {
    let mut h = hist.to_vec();
    if h.last().map(|s| s.state.as_str()) != Some(code) {
        h.push(Step { state: code.to_string(), since: now });
    }
    let over = h.len().saturating_sub(MAX_STEPS);
    h.drain(..over);
    h
}

const STAGES: [&str; 4] = ["Queued", "Checking", "Merging", "Merged"];

/// How far along `STAGES` a state is.
fn reached(code: &str) -> usize {
    match code {
        "testing" | "bisecting" => 1,
        "refused" => 2,
        "merged" => 3,
        _ => 0,
    }
}

/// `✅ Queued → 🟡 Checking → ⚪ Merging → ⚪ Merged`: done, where it is, not yet. A pull request
/// taken out shows ❌ on the stage it was in when it left.
pub fn picture(code: &str, hist: &[Step]) -> String {
    let dequeued = code == "dequeued";
    let at = if dequeued { hist.iter().rev().map(|s| s.state.as_str()).find(|s| *s != "dequeued").map(reached).unwrap_or(0) } else { reached(code) };
    let mark = |i: usize| match i.cmp(&at) {
        std::cmp::Ordering::Less => "✅",
        std::cmp::Ordering::Equal if code == "merged" => "✅",
        std::cmp::Ordering::Equal if dequeued => "❌",
        std::cmp::Ordering::Equal => "🟡",
        std::cmp::Ordering::Greater => "⚪",
    };
    STAGES.iter().enumerate().map(|(i, s)| format!("{} {s}", mark(i))).collect::<Vec<_>>().join(" → ")
}

fn when(t: u64) -> String {
    UNIX_EPOCH.checked_add(Duration::from_secs(t)).map(|at| humantime::format_rfc3339_seconds(at).to_string()).unwrap_or_else(|| t.to_string())
}

/// The folded table of the states, when each began and how long it lasted. The last one has no
/// length: the comment is not edited only because time passed.
pub fn so_far(hist: &[Step]) -> String {
    let mut t = "<details><summary>So far</summary>\n\n| State | Since | For |\n| --- | --- | --- |\n".to_string();
    for (i, s) in hist.iter().enumerate() {
        let lasted = hist.get(i + 1).map(|n| span(n.since.saturating_sub(s.since))).unwrap_or_else(|| "now".into());
        t.push_str(&format!("| {} | {} | {lasted} |\n", s.state, when(s.since)));
    }
    t.push_str("\n</details>");
    t
}

/// The comment of `v` with the picture under its title, the "So far" table under its text and,
/// for a pull request taken out, the requeue box when `requeue` names the label it puts back; the
/// report carries the history as `so_far`.
pub fn with_progress(mut v: View, code: &str, hist: &[Step], requeue: Option<&str>) -> View {
    v.report["so_far"] = json!(hist);
    let text = v.comment.split(REPORT_MARK).next().unwrap_or("").trim_end().to_string();
    let (head, body) = text.split_once("\n\n").unwrap_or((text.as_str(), ""));
    let mut out = format!("{head}\n\n{}\n\n{body}", picture(code, hist));
    if let Some(label) = requeue.filter(|_| code == "dequeued") {
        out.push_str(&format!("\n\n- [ ] {REQUEUE} (ticking this adds the `{label}` label)"));
    }
    v.comment = format!("{out}\n\n{}\n\n{REPORT_MARK}{} -->", so_far(hist), v.report);
    v
}

/// Whether the requeue box of a comment is ticked.
pub fn requeue_ticked(comment: &str) -> bool {
    comment.lines().map(str::trim_start).any(|l| ["- [x] ", "- [X] ", "* [x] ", "* [X] "].iter().any(|p| l.starts_with(p)) && l.contains(REQUEUE))
}

/// The pull requests whose requeue box is worth reading at `now`, with their comment: taken out
/// (the history ends in `dequeued`) less than `REQUEUE_SECS` ago and not on the label list again.
pub fn requeue_candidates(mem: &Memory, ready: &[u64], now: u64) -> Vec<(u64, u64)> {
    mem.so_far
        .iter()
        .filter(|(n, h)| !ready.contains(n) && h.last().is_some_and(|s| s.state == "dequeued" && now < s.since.saturating_add(REQUEUE_SECS)))
        .filter_map(|(n, _)| Some((*n, mem.prs.get(n)?.comment_id?)))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::surface::{view, Applied, Reason, Settings, Stage};

    fn steps(s: &[(&str, u64)]) -> Vec<Step> {
        s.iter().map(|(state, since)| Step { state: state.to_string(), since: *since }).collect()
    }

    #[test]
    fn a_history_gets_a_step_only_when_the_state_changes_and_keeps_the_last_ones() {
        let h = advance(&[], "queued", 10);
        let h = advance(&h, "queued", 20);
        let h = advance(&h, "testing", 30);
        assert_eq!(h, steps(&[("queued", 10), ("testing", 30)]));
        let mut long = Vec::new();
        for i in 0..40 {
            long = advance(&long, if i % 2 == 0 { "held" } else { "queued" }, i);
        }
        assert_eq!((long.len(), long[0].since), (MAX_STEPS, 10));
    }

    #[test]
    fn the_picture_shows_how_far_a_pull_request_got_and_where_it_left() {
        assert_eq!(picture("queued", &[]), "🟡 Queued → ⚪ Checking → ⚪ Merging → ⚪ Merged");
        assert_eq!(picture("bisecting", &[]), "✅ Queued → 🟡 Checking → ⚪ Merging → ⚪ Merged");
        assert_eq!(picture("refused", &[]), "✅ Queued → ✅ Checking → 🟡 Merging → ⚪ Merged");
        assert_eq!(picture("merged", &[]), "✅ Queued → ✅ Checking → ✅ Merging → ✅ Merged");
        let h = steps(&[("queued", 0), ("testing", 60), ("dequeued", 600)]);
        assert_eq!(picture("dequeued", &h), "✅ Queued → ❌ Checking → ⚪ Merging → ⚪ Merged");
        assert_eq!(picture("dequeued", &steps(&[("held", 0), ("dequeued", 9)])), "❌ Queued → ⚪ Checking → ⚪ Merging → ⚪ Merged");
    }

    #[test]
    fn the_comment_carries_the_picture_the_so_far_table_and_the_history_in_its_report() {
        let set = Settings::default();
        let stage = Stage::Dequeued { reason: Reason::CiFailed, why: "CI failed on the merged result".into(), evidence: vec![] };
        let h = steps(&[("queued", 1_797_235_200), ("testing", 1_797_235_500), ("dequeued", 1_797_236_100)]);
        let v = with_progress(view(&set, "ready-to-merge", 7, &stage), "dequeued", &h, None);
        assert!(v.comment.starts_with("**Merge queue: Dequeued**\n\n✅ Queued → ❌ Checking"), "{}", v.comment);
        assert!(v.comment.contains("| queued | 2026-12-14T08:00:00Z | about 5 min |\n| testing | 2026-12-14T08:05:00Z | about 10 min |\n| dequeued | 2026-12-14T08:15:00Z | now |"), "{}", v.comment);
        assert!(!v.comment.contains(REQUEUE));
        let back = crate::surface::report_of(&v.comment).unwrap();
        assert_eq!((back["so_far"][1]["state"].as_str(), back["so_far"][2]["since"].as_u64(), back["reason"].as_str()), (Some("testing"), Some(1_797_236_100), Some("ci-failed")));
        assert_eq!(back, v.report);
        // The check run keeps its words: no picture, no table, no box.
        assert!(!v.check.summary.contains("So far") && !v.check.summary.contains('✅'));
        let v = with_progress(view(&set, "ready-to-merge", 7, &stage), "dequeued", &h, Some("ready-to-merge"));
        assert!(v.comment.contains(&format!("- [ ] {REQUEUE} (ticking this adds the `ready-to-merge` label)")));
        // Only a pull request taken out has the box.
        let q = Stage::Queued { position: 1, of: 1, eta: None };
        assert!(!with_progress(view(&set, "ready-to-merge", 7, &q), "queued", &h[..1], Some("ready-to-merge")).comment.contains(REQUEUE));
    }

    #[test]
    fn a_ticked_box_is_read_back_and_only_recent_dequeued_pull_requests_are_asked() {
        assert!(requeue_ticked(&format!("text\n\n- [x] {REQUEUE} (ticking this adds the `l` label)\n")));
        assert!(requeue_ticked(&format!("  * [X] {REQUEUE}")));
        assert!(!requeue_ticked(&format!("- [ ] {REQUEUE}")));
        assert!(!requeue_ticked("- [x] something else"));
        let mut mem = Memory::default();
        for (n, last, id) in [(1, "dequeued", Some(11)), (2, "dequeued", None), (3, "queued", Some(33)), (4, "dequeued", Some(44)), (5, REQUEUED, Some(55))] {
            mem.so_far.insert(n, steps(&[("queued", 0), (last, 100)]));
            mem.prs.insert(n, Applied { comment_id: id, outcome: true, ..Applied::default() });
        }
        // #2 has no comment, #3 is not out, #4 is back on the list, #5 was put back already.
        assert_eq!(requeue_candidates(&mem, &[4], 200), vec![(1, 11)]);
        assert!(requeue_candidates(&mem, &[], 100 + REQUEUE_SECS).is_empty());
    }
}
