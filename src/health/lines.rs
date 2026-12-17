//! The lines the overview and `doctor` print of what the supervisor says of itself (`status.json`): the
//! merge queues, the API waits, what needs a person. Moved out of `health.rs`.
use super::*;

/// What a person has stopped in the merge queue (`queue_holds` of status.json): a pause is a line
/// and a thing that needs a person (it is easy to forget); a freeze in force and the merge
/// schedules are lines; a file that cannot be read stops the queue and is said as that.
fn holds(h: &Value, lines: &mut Vec<String>, wrong: &mut Vec<String>) {
    if let Some(e) = h["error"].as_str() {
        wrong.push(format!("merge queue: nothing is tested or merged, its pauses and freezes cannot be read: {} | ci-pool queue holds", e.chars().take(200).collect::<String>()));
    }
    for p in h["pauses"].as_array().into_iter().flatten() {
        let (scope, why) = (p["scope"].as_str().unwrap_or("?"), p["reason"].as_str().unwrap_or(""));
        lines.push(format!("  merge queue PAUSED ({scope}) since {}: {why}", p["since"].as_str().unwrap_or("?")));
        wrong.push(format!("merge queue is paused ({scope}): {why} | ci-pool queue resume"));
    }
    for f in h["freezes"].as_array().into_iter().flatten() {
        let end = f["ends"].as_str().map(|e| format!("until {e}")).unwrap_or_else(|| "until it is deleted".into());
        lines.push(format!("  merge queue FROZEN ({}): {} {end}; testing goes on, merging waits", f["id"].as_str().unwrap_or("?"), f["reason"].as_str().unwrap_or("")));
    }
    if let Some(n) = h["schedules"].as_u64().filter(|n| *n > 0) {
        lines.push(format!("  merge queue: {n} merge schedule(s); outside their hours it tests and does not land (ci-pool queue holds)"));
    }
}

/// The overview's lines about GitHub: requests held back for a rate limit and until when, and
/// lists the pool could not read to their end. A status written before these fields gives none.
fn api_lines(v: &Value) -> Vec<String> {
    let mut out = Vec::new();
    if let Some(w) = v["api_wait"].as_str().filter(|w| !w.is_empty()) {
        out.push(format!("  github: {w}"));
    }
    if let Some(s) = v["api_background_waited_secs"].as_u64().filter(|s| *s as i64 >= crate::ratelimit::STARVED_SAID_SECS) {
        out.push(format!("  github: background work has waited {} minutes for quota: starting jobs uses all but the part kept for it | ci-pool doctor", s / 60));
    }
    let cuts: Vec<&str> = v["api_cuts"].as_object().into_iter().flatten().filter_map(|(_, w)| w.as_str()).collect();
    if !cuts.is_empty() {
        out.push(format!("  github: {} list(s) not read to their end ({}{}) | ci-pool doctor", cuts.len(), cuts[0], if cuts.len() > 1 { ", ..." } else { "" }));
    }
    out
}

/// The overview's lines for memory, disk, the merge queue and the last 24 hours, one each when
/// all is well; a status written before these fields existed gives none. The second list is what
/// needs a person, as `what | command`.
pub fn vitals(v: &Value) -> (Vec<String>, Vec<String>) {
    let (mut lines, mut wrong) = (Vec::new(), Vec::new());
    let list = |k: &str| v[k].as_array().map(Vec::as_slice).unwrap_or(&[]);
    let mem: Vec<String> = list("memory")
        .iter()
        .map(|m| {
            let side = if list("memory").len() > 1 { format!("{}: ", m["side"].as_str().unwrap_or("?")) } else { String::new() };
            let wait = m["waiting_mb"].as_u64().map(|w| format!("; the largest job waiting for memory needs {}", size(w))).unwrap_or_default();
            format!("{side}jobs hold {} of {}{wait}", size(m["used_mb"].as_u64().unwrap_or(0)), size(m["budget_mb"].as_u64().unwrap_or(0)))
        })
        .collect();
    if !mem.is_empty() {
        lines.push(format!("  memory: {}", mem.join(" | ")));
    }
    let disks = list("disks");
    if !disks.is_empty() {
        let part: Vec<String> = disks
            .iter()
            .map(|d| {
                let (path, floor) = (d["path"].as_str().unwrap_or("?"), size(d["floor_mb"].as_u64().unwrap_or(0)));
                let free = d["free_mb"].as_u64().map(size).unwrap_or_else(|| "not readable".into());
                format!("{path} {free} free (floor {floor}){}", if d["held"].as_bool() == Some(true) { ", JOBS HELD" } else { "" })
            })
            .collect();
        lines.push(format!("  disk: {}", part.join(" | ")));
        for d in disks.iter().filter(|d| d["held"].as_bool() == Some(true)) {
            wrong.push(format!("jobs are held: {} has {} free, under its floor of {} | the pool frees what idle slots keep by itself; if it stays short, free space on that drive or move the distro's image (ci-pool doctor)", d["path"].as_str().unwrap_or("?"), d["free_mb"].as_u64().map(size).unwrap_or_default(), size(d["floor_mb"].as_u64().unwrap_or(0))));
        }
    }
    lines.extend(api_lines(v));
    if let Some(cause) = v["tests_history_unread"]["cause"].as_str() {
        let retry = v["tests_history_unread"]["retry_in_secs"].as_u64().unwrap_or(0);
        lines.push(format!("  test history: kept in memory only since {} ({cause}); the pool reads the file again in {} and merges what it gathered", v["tests_history_unread"]["since"].as_str().unwrap_or("?"), since(retry)));
        wrong.push(format!("the test history is not written: {cause} | close what holds tests.json open or give the pool's user read access (ci-pool doctor); nothing is lost while the pool runs"));
    }
    if let (Some(age), Some(false)) = (v["discovery_found_age_secs"].as_u64().filter(|a| *a >= crate::discover::FOUND_STALE_SECS), v["discovery_looked"].as_bool()) {
        lines.push(format!("  discovery: serving what a look found {} ago; no look of the accounts has ended since the pool started | ci-pool doctor", since(age)));
    }
    // A queue the config switches on whose loop is not running is not "on": its start failed, and
    // the reason is what a person needs.
    if v["merge_queue_on"].as_bool() != Some(true) && v["queue_config"]["enabled"].as_bool() == Some(true) && let Some(e) = v["queue_config"]["not_started"].as_str() {
        lines.push("  merge queue: switched on in the config but NOT RUNNING".into());
        wrong.push(format!("merge queue is switched on in the config but its loop is not running, nothing is tested or merged: {} | ci-pool config validate, then fix the file: the supervisor starts the queue when a reload finds it usable", e.chars().take(200).collect::<String>()));
    }
    if v["merge_queue_on"].as_bool() == Some(true) {
        let rows = list("merge_queue");
        if rows.is_empty() {
            lines.push("  merge queue: on, no queue open".into());
        }
        for n in list("merge_queue_needs") {
            wrong.push(format!("merge queue: {} | {}", n["what"].as_str().unwrap_or("?"), n["fix"].as_str().unwrap_or("ci-pool doctor")));
        }
        for q in rows {
            let prs_of = |v: &Value| v.as_array().map(|a| a.iter().filter_map(Value::as_u64).map(|n| format!("#{n}")).collect::<Vec<_>>()).unwrap_or_default();
            let prs = |k: &str| prs_of(&q[k]);
            let (testing, again) = (prs("testing"), prs("retesting"));
            let mut t = if testing.is_empty() { "nothing under test".to_string() } else { format!("{} under test for {}", testing.join(" "), since(q["testing_secs"].as_u64().unwrap_or(0))) };
            if !again.is_empty() {
                t.push_str(&format!(", {} still to retest ({})", again.len(), again.join(" ")));
            }
            for note in q["notes"].as_array().into_iter().flatten().filter_map(Value::as_str) { t.push_str(&format!("; {note}")); }
            lines.push(format!("  merge queue {}: {t}", q["name"].as_str().unwrap_or("?")));
            if q["base_red"].is_object() {
                let merged = prs_of(&q["base_red"]["prs"]);
                lines.push(format!("  merge queue {}: the base branch is red since the merge of {}, tested one pull request at a time", q["name"].as_str().unwrap_or("?"), merged.join(" ")));
                wrong.push(format!("merge queue {}: the base branch is red since the merge of {} that nothing tested together, so the queue tests one pull request at a time on it | a pull request that mends it lands; or revert the merge or correct the scopes (ci-pool doctor)", q["name"].as_str().unwrap_or("?"), merged.join(" ")));
            }
            if let Some(why) = q["waiting"].as_str() {
                lines.push(format!("  merge queue {}: waiting, not failing: {why}", q["name"].as_str().unwrap_or("?")));
            }
            if let (Some(e), Some(secs)) = (q["error"].as_str(), q["failing_secs"].as_u64()) {
                lines.push(format!("  merge queue {}: every tried step has failed for {}: {e}", q["name"].as_str().unwrap_or("?"), since(secs)));
                // What to do is for the kind of error (one function, shared with `doctor` and the words
                // the members get); a label that is gone is a person's decision, said but not a problem.
                let r = merge_queue::core::failing::remedy(&crate::vitals::cause_of(e, &q["error_cause"]));
                if secs >= crate::vitals::QUEUE_ERROR_FAIL_SECS {
                    if r.kind == merge_queue::core::failing::Kind::LabelMissing {
                        lines.push(format!("  merge queue {}: {}", q["name"].as_str().unwrap_or("?"), r.fix));
                    } else {
                        wrong.push(format!("merge queue {}: its steps have failed for {}: {e} | {}", q["name"].as_str().unwrap_or("?"), since(secs), r.fix));
                    }
                }
            }
            if let Some(n) = q["panics"].as_u64().filter(|n| *n >= u64::from(crate::vitals::QUEUE_PANIC_FAIL_PASSES)) {
                wrong.push(format!("merge queue {}: {n} passes in a row panicked: {} | report it with this text; one pass that does not panic clears it", q["name"].as_str().unwrap_or("?"), q["panic"].as_str().unwrap_or("")));
            }
            let unread = q["rules_unread"].as_u64().unwrap_or(0);
            if unread >= UNREAD_PASSES {
                wrong.push(format!("merge queue {}: for {unread} passes in a row it could not read what pauses and freezes it, so nothing starts and nothing lands | ci-pool queue holds (the file, or its config, cannot be read)", q["name"].as_str().unwrap_or("?")));
            }
            for n in q["needs"].as_array().into_iter().flatten() {
                wrong.push(format!("merge queue {}: {} | {}", q["name"].as_str().unwrap_or("?"), n["what"].as_str().unwrap_or("?"), n["fix"].as_str().unwrap_or("ci-pool doctor")));
            }
            if q["testing_secs"].as_u64().is_some_and(|s| s >= 7200) {
                wrong.push(format!("merge queue {}: the batch has been under test for {} | ci-pool queue --once", q["name"].as_str().unwrap_or("?"), since(q["testing_secs"].as_u64().unwrap_or(0))));
            }
        }
        holds(&v["queue_holds"], &mut lines, &mut wrong);
    }
    let d = &v["day"];
    if let Some(jobs) = d["jobs"].as_u64() {
        let covers = d["covers_secs"].as_u64().unwrap_or(0);
        let window = if covers >= 86_000 { "last 24 h".to_string() } else { format!("last {} (recording started then)", since(covers)) };
        let again = d["again"].as_u64().unwrap_or(0);
        let kinds: Vec<String> = d["again_by_kind"].as_object().into_iter().flatten().map(|(k, n)| format!("{n}x {k}")).collect();
        let reruns = if again == 0 { "none run again".to_string() } else { format!("{again} run again ({})", kinds.join("; ")) };
        let wait = d["wait_median_secs"].as_u64().map(|w| format!(", median wait for a runner {}", since(w))).unwrap_or_default();
        lines.push(format!("  {window}: {jobs} jobs, {reruns}{wait}"));
    }
    (lines, wrong)
}

