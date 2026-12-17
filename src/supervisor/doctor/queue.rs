//! What `ci-pool doctor` says of the merge queue: where it sends its events, what it keeps and could not read, what it
//! owes, a base known red, what refuses its merges, the holds, the scope patterns and what GitHub says of the branches
//! it lands on.
use super::*;

/// Where the queue sends its events, when it is told to: each address must read as one.
pub(super) fn queue_notify(env: &Env, say: &mut Say) {
    for p in merge_queue::notify::problems(&env.cfg.queue) {
        say("FAIL", format!("merge queue notifications: {p}"), "write a full address such as https://hooks.example.com/queue, or leave the key empty; docs/notifications.md");
    }
}

/// A merge queue start that could not read which queues were open.
pub(super) fn queue_unread(env: &Env, say: &mut Say) {
    let cfg = env.cfg;
    if let Some(f) = merge_queue::unread_list(&format!("{}/queue", cfg.state_dir)) {
        say("WARN", format!("merge queue: a start could not read which queues were open, so their branches may still be there ({f})"), "in repositories with no labelled pull request delete the branches merge-queue/build/* and merge-queue/test/*, then delete that file");
    }
    for f in merge_queue::unread_commands(&cfg.state_dir) {
        say("WARN", format!("comment commands: what they handled could not be read and was moved aside ({f}); that repository started again (comments after its last logged command are read again), and commands that were waiting for a merge are lost"), "look at the file, ask for those commands again, then delete it");
    }
    for g in merge_queue::switches_gave_up(&cfg.state_dir) {
        say("WARN", format!("switches gave up: {g}"), "do what the switch was to do by hand; the pull request's report comment lists it");
    }
}

/// Merge protections writes (check run, comment, label) the queue gave up on.
pub(super) fn protection_writes(env: &Env, say: &mut Say) {
    let failed = merge_queue::protection_failures(&format!("{}/queue", env.cfg.state_dir));
    if !failed.is_empty() {
        say("WARN", format!("merge protections: could not write for {}", failed.join("; ")), "the token needs to write check runs (a GitHub App) or set reporting_method = \"deployments\", and write issues and pull requests; the queue tries again when the pull request gets a new commit");
    }
}

/// What the merge queue's `status.json` says is wrong with a queue: (level, what, fix) per finding.
/// - Passes that panicked, `QUEUE_PANIC_FAIL_PASSES` in a row: FAIL with the message and place.
/// - Tried steps that all failed for `QUEUE_ERROR_FAIL_SECS` (counted over tried passes only): FAIL,
///   with what to do for that kind of error (`merge_queue::core::failing::remedy`, the one place
///   that goes from the error to the words); a label that does not exist is a WARN, because deleting
///   it on purpose is a person's decision.
/// - A pass the rate limit holds is a wait, said elsewhere, never a failure.
pub(super) fn queue_findings(status: Option<&serde_json::Value>) -> Vec<(&'static str, String, String)> {
    use merge_queue::core::failing::{remedy, Kind};
    let held = status.is_some_and(|v| !v["waiting"].is_null());
    let mut out = Vec::new();
    for q in status.and_then(|v| v["queues"].as_array()).into_iter().flatten() {
        let name = q["name"].as_str().unwrap_or("?");
        if let Some((n, said)) = crate::vitals::queue_panicking(q).filter(|(n, _)| *n >= crate::vitals::QUEUE_PANIC_FAIL_PASSES) {
            out.push(("FAIL", format!("merge queue {name}: {n} passes in a row panicked: {said}"), "this is a bug in the queue, not in the setup: report it with this text; one pass that does not panic clears it".to_string()));
        }
        if let Some(w) = q["cannot_write"].as_str() {
            let given = q["tells_given_up"].as_u64().unwrap_or(0);
            let said = if q["cannot_write_suspected"].as_bool() == Some(true) {
                format!("merge queue {name}: {} pull requests are refused ({}): if it is the token, the queue cannot write statuses on this repository; if it is those pull requests (a head commit that is gone), only they are affected ({given} tellings given up)", q["refused_for_repository"].as_u64().unwrap_or(0), w.split(' ').next().unwrap_or(""))
            } else {
                format!("merge queue {name}: the queue cannot write statuses on this repository: {w} ({given} tellings given up)")
            };
            out.push(("WARN", said, "the token (or the GitHub App) needs commit statuses: read and write on this repository; the queue tries again with a growing wait (30 s doubling, at most half an hour) and gives up on one pull request's telling after 6 tries".to_string()));
        }
        if held {
            continue;
        }
        if let Some((e, secs)) = crate::vitals::queue_failing(q).filter(|(_, secs)| *secs >= crate::vitals::QUEUE_ERROR_FAIL_SECS) {
            let r = remedy(&crate::vitals::cause_of(&e, &crate::vitals::queue_cause(q)));
            let level = if r.kind == Kind::LabelMissing { "WARN" } else { "FAIL" };
            out.push((level, format!("merge queue {name}: every tried step has failed for {secs}s: {e}"), r.fix));
        }
    }
    out
}

/// A pull request the merge queue landed by squash and has not closed for an hour or more: it
/// stays out of the queue and is tried again by itself (`merge_queue::core::owe`).
pub(super) fn queue_owed(env: &Env, say: &mut Say) {
    let (queues, _) = merge_queue::views::read_dir(&format!("{}/queue", env.cfg.state_dir));
    for q in queues {
        for line in merge_queue::core::owe::late(&q.state, now()) {
            say("WARN", format!("merge queue {}: {line}", q.queue), "the queue keeps trying by itself; the reason says what GitHub refused: usually the token needs pull requests: write (and issues: write where the issues are)");
        }
    }
}

/// What the queue's conflict passes could not read of what they remember (they go on from nothing and
/// hold their pushes for an hour; nobody has to do anything, but it is said where it is looked for).
pub(super) fn conflict_memory(env: &Env, say: &mut Say) {
    let notes = merge_queue::gh::conflict_io::memory_notes(&format!("{}/queue", env.cfg.state_dir), now());
    for (level, what, fix) in conflict_memory_lines(&notes) {
        say(level, what, fix);
    }
}

/// What the doctor says of each queue's notes `(queue, needs a look now, words)`: a memory that could
/// not be read is a WARN that says nothing is to be done (the queue goes on by itself), what was
/// only set aside earlier is listed as a PASS.
pub(super) fn conflict_memory_lines(notes: &[(String, bool, String)]) -> Vec<(&'static str, String, &'static str)> {
    notes
        .iter()
        .map(|(queue, urgent, words)| {
            if *urgent {
                ("WARN", format!("merge queue {queue}: {words}"), "nothing to do: it goes on from nothing, holds its pushes into pull requests for an hour (batches are still settled) and then pushes again; `ci-pool queue --once` shows where it stands")
            } else {
                ("PASS", format!("merge queue {queue}: {words}"), "")
            }
        })
        .collect()
}


/// Queue state files a start could not read: each queue began empty.
pub(super) fn queue_state_unread(env: &Env, say: &mut Say) {
    for f in merge_queue::unread_states(&format!("{}/queue", env.cfg.state_dir)) {
        say("WARN", format!("merge queue: the state of a queue could not be read, so it started empty and a batch it had under test may have left branches ({f})"), "delete merge-queue/build/* and merge-queue/test/* in that repository if they are still there, then delete the file");
    }
}

/// What to say about the queues whose base branch is red since a merge nothing tested together, or whose
/// test of it said nothing (`merge_queue::red_bases`: the queue's name and the words). They go on testing, one pull request at a
/// time on the red base: one that passes lands and mends it.
pub(super) fn red_base_findings(found: &[(String, String)]) -> Vec<(&'static str, String, String)> {
    found.iter().map(|(name, words)| ("WARN", format!("merge queue {name}: {words}"), "a pull request that mends a red base lands by itself (the queue tests them one at a time on it); or look at the base branch's last commit: revert what was merged together, or correct the scopes the queue trusts ([queue.scopes.files]); where the tests of the base say nothing, look at why CI does not answer for it (cancelled, silent, too slow). The base is tested again by itself (after 15 minutes at first) and the queue is as before when a test of it passes".to_string())).collect()
}

/// A queue whose base branch is red since a merge nothing tested together.
pub(super) fn queue_red_base(env: &Env, say: &mut Say) {
    let dir = format!("{}/queue", env.cfg.state_dir);
    for (level, what, fix) in red_base_findings(&merge_queue::red_bases(&dir)) {
        say(level, what, &fix);
    }
    for (level, what, fix) in merge_refused_findings(&merge_queue::merge_refused(&dir)) {
        say(level, what, &fix);
    }
    for (level, what, fix) in cannot_land_findings(&merge_queue::cannot_land(&dir)) {
        say(level, what, &fix);
    }
}

/// What to say about the queues that cannot land at all (`merge_queue::cannot_land`): the base branch refuses the
/// queue even the fast-forward of a commit that was tested.
pub(super) fn cannot_land_findings(found: &[(String, String)]) -> Vec<(&'static str, String, String)> {
    found.iter().map(|(name, words)| ("FAIL", format!("merge queue {name}: {words}"), "let the queue's identity bypass the base branch's protection (a required pull request, status checks or signed commits refuse a push by the queue), or land what the queue has tested by hand; the queue lands again by itself once a move works".to_string())).collect()
}

/// What to say about the queues whose base branch refuses the merge commits they make (`merge_queue::merge_refused`:
/// the queue's name and the words, with what GitHub said): they land batch by batch, each by fast-forward to the
/// commit that was tested, which is slower but loses nothing.
pub(super) fn merge_refused_findings(found: &[(String, String)]) -> Vec<(&'static str, String, String)> {
    found.iter().map(|(name, words)| ("WARN", format!("merge queue {name}: {words}"), "let the queue's identity bypass the base branch's protection (required status checks on the commit, pull request or signed commits: a merge commit the queue makes has no checks), or accept one batch at a time; the queue tries merging again when it is reloaded".to_string())).collect()
}

/// The merge queue ran lately, or is off.
pub(super) fn merge_queue(env: &Env, say: &mut Say) {
    let cfg = env.cfg;
    if cfg.queue.enabled {
        let q: Option<serde_json::Value> = std::fs::read_to_string(format!("{}/queue/status.json", cfg.state_dir)).ok().and_then(|t| serde_json::from_str(&t).ok());
        match q.as_ref().and_then(|v| v["ts"].as_u64()).map(|t| now().saturating_sub(t)) {
            Some(s) if s < cfg.queue.poll_secs * 6 + 60 => {
                let queues = q.as_ref().and_then(|v| v["queues"].as_array().map(Vec::len)).unwrap_or(0);
                // A pass the rate limit holds is a wait, said below; it is no failure.
                let found = queue_findings(q.as_ref());
                let said_already = !found.is_empty();
                for (level, what, fix) in found {
                    say(level, what, &fix);
                }
                let error = q.as_ref().and_then(|v| v["error"].as_str()).filter(|e| !e.is_empty()).filter(|_| !said_already);
                let waiting = q.as_ref().is_some_and(|v| !v["waiting"].is_null());
                match error {
                    Some(e) if waiting => say("WARN", format!("merge queue passed {s}s ago over {queues} queues and is held: {e}"), "nothing to fix: it goes on by itself when GitHub's limit ends; fewer queues or a longer `poll_secs` spends less of it"),
                    Some(e) => say("WARN", format!("merge queue passed {s}s ago over {queues} queues; last error: {e}"), "the error names the repository and the cause; the queue asks again every pass"),
                    None => say("PASS", format!("merge queue passed {s}s ago over {queues} queues"), ""),
                }
            }
            Some(s) => say("WARN", format!("merge queue last passed {s}s ago"), "it runs inside the supervisor: start it with `ci-pool run`"),
            None => say("WARN", "merge queue has never run here".into(), "it runs inside the supervisor: start it with `ci-pool run`"),
        }
        // What the queue keeps failing at, or cannot see: one line each with the pull request and the fix.
        for (what, fix) in q.iter().flat_map(crate::vitals::needs_lines) {
            say("WARN", what, &fix);
        }
    } else {
        say("PASS", format!("merge queue is off: `ci-pool queue --once` shows what it would land (label {})", cfg.queue.label), "");
    }
}

/// What stops the merge queue by hand or by the clock: a damaged file stops it, a pause is forgotten easily.
pub(super) fn queue_holds(env: &Env, say: &mut Say) {
    if env.cfg.queue.enabled {
        let dir = format!("{}/queue", env.cfg.state_dir);
        for (level, what, fix) in super::holds::doctor_lines(&env.cfg.queue, &dir, now()) {
            say(level, what, &fix);
        }
        let read = |p: String| std::fs::read_to_string(p).ok().and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok());
        let edited_ago = std::fs::metadata(env.path).and_then(|m| m.modified()).ok().and_then(|t| t.elapsed().ok()).map(|d| d.as_secs());
        if let Some((level, what, fix)) = queue_config_line(&merge_queue::settings_signature(&env.cfg.queue), read(format!("{dir}/status.json")).as_ref(), read(format!("{}/status.json", env.cfg.state_dir)).as_ref(), env.cfg.queue.poll_secs, edited_ago) {
            say(level, what, &fix);
        }
    }
}

/// The doctor's line for a queue that runs with other `[queue]` settings than the file says: the
/// loop the supervisor runs writes the signature of what it took into its status file, and the
/// supervisor says in its own whether the last reload was refused. A file edited a moment ago is
/// not yet a difference: the supervisor sees it within a pass and hands it over at the next.
pub(in crate::supervisor) fn queue_config_line(file_signature: &str, queue_status: Option<&serde_json::Value>, pool_status: Option<&serde_json::Value>, poll_secs: u64, edited_ago: Option<u64>) -> Option<(&'static str, String, String)> {
    if let Some(e) = pool_status.map(|v| &v["queue_config"]).filter(|c| c["enabled"].as_bool() == Some(true) && c["running"].as_bool() == Some(false)).and_then(|c| c["not_started"].as_str()) {
        return Some(("FAIL", format!("merge queue is switched on in the config but its loop is not running, so nothing is tested or merged: {e}"), "`ci-pool config validate` names what is wrong; fix the file and the supervisor starts the queue by itself when it reloads it, no restart is needed".to_string()));
    }
    if let Some(d) = pool_status.and_then(|v| v["queue_config"]["drift"].as_str()).filter(|d| d.contains("refused")) {
        return Some(("WARN", format!("merge queue: {d}"), "`ci-pool config validate` says what is wrong with the file; fix it and the queue takes it at its next pass".to_string()));
    }
    let c = queue_status?.get("config")?;
    let running = c["signature"].as_str()?;
    if running == file_signature || edited_ago.is_some_and(|a| a <= poll_secs * 2 + 60) {
        return None;
    }
    Some((
        "WARN",
        format!("merge queue runs with a [queue] config that differs from the file ({} freeze(s) and {} schedule(s) in force there, the file says otherwise)", c["freezes"], c["schedules"]),
        "a supervisor that runs hands a changed file to the queue within a minute: check that `ci-pool run` is running (`ci-pool` says), and its log for `the reloaded config is refused`".to_string(),
    ))
}

/// What `doctor` says of the patterns of `[queue.scopes]` in one served repository.
pub(super) fn scope_line(repo: &str, found: Result<Vec<String>, String>) -> (&'static str, String, String) {
    match found {
        Ok(p) if p.is_empty() => ("PASS", format!("scopes {repo}: every pattern matches a file of the default branch"), String::new()),
        Ok(p) => ("WARN", format!("scopes {repo}: no file of the default branch matches {}", p.join("; ")), "fix the pattern (paths are relative to the root and case-sensitive), or remove it: a scope that never applies silently leaves its jobs to run on everything".into()),
        Err(e) => ("WARN", format!("scopes {repo}: the patterns could not be checked: {e}"), "try again; the token needs to read the repository's contents".into()),
    }
}

/// What `doctor` says when the repositories with a queue could not be listed.
pub(super) fn listing_warning(e: &str) -> (&'static str, String, String) {
    ("WARN", format!("scopes: the repositories with a queue could not be listed: {e}"), "try again; the token needs to search pull requests of the owners".into())
}

/// Every repository the scopes apply to: the listed ones and those with a labelled pull request.
pub(super) fn scope_repos(listed: &[String], in_use: &[(String, String)]) -> Vec<String> {
    let mut all: Vec<String> = listed.to_vec();
    for (r, _) in in_use {
        if !all.iter().any(|a| a.eq_ignore_ascii_case(r)) {
            all.push(r.clone());
        }
    }
    all
}

/// The patterns of `[queue.scopes]` match something, in each served repository.
pub(super) fn scope_patterns(env: &Env, say: &mut Say) {
    let s = &env.cfg.queue.scopes;
    let declared = s.enabled && (s.files.as_ref().is_some_and(|f| f.values().any(|p| !p.include.is_empty())) || !s.barrier_files.include.is_empty());
    let Ok(token) = gh::token(&env.cfg.host.gh) else { return };
    if !declared || !env.cfg.queue.enabled {
        return;
    }
    // The queue follows its label in every repository of the owners, so the repositories to look
    // at are the ones it is in use in, besides those listed by hand.
    let in_use = merge_queue::in_use(&queue_config(env.cfg, env.path), &token).unwrap_or_else(|e| {
        let (level, what, fix) = listing_warning(&e);
        say(level, what, &fix);
        Vec::new()
    });
    for repo in scope_repos(&env.cfg.repos, &in_use) {
        let (level, what, fix) = scope_line(&repo, merge_queue::silent_patterns(s, &repo, &token));
        say(level, what, &fix);
    }
}

/// Where the queue is in use: can it push its branches and land under the base branch's rules?
pub(super) fn branch_protection(env: &Env, say: &mut Say) {
    let cfg = env.cfg;
    let Ok(token) = gh::token(&cfg.host.gh) else { return };
    let qc = queue_config(cfg, env.path);
    match merge_queue::in_use(&qc, &token) {
        Ok(list) if list.is_empty() => say("PASS", format!("branch protection: no pull request carries `{}` now, so no queue's rules are read", cfg.queue.label), ""),
        Ok(list) => {
            for (repo, base) in list {
                for f in merge_queue::landing(&qc, &token, &repo, &base) {
                    say(f.level, format!("merge queue {repo}@{base}: {}", f.what), &f.fix);
                }
            }
        }
        Err(e) => say("WARN", format!("branch protection: the queues in use could not be listed: {e}"), "try again; the token needs to search pull requests of the owners"),
    }
}
