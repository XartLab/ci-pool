//! What `ci-pool doctor` says of the test history.

use super::*;

/// Silent failures of the test history, as `(level, what, fix)`: results refused, the file
/// unreadable or recovered, over its cap or not writable, results dropped while they waited,
/// quarantine entries that cannot be read.
pub fn doctor(state_dir: &str, cfg: &crate::config::Tests, now: u64) -> Vec<(String, String, String)> {
    let mut out = keep::file_checks(state_dir, cfg.pending_bytes, now);
    out.extend(crate::quarantine::doctor(state_dir, now));
    let mut say = |l: &str, w: String, f: &str| out.push((l.into(), w, f.into()));
    for e in crate::quarantine::from_config(&cfg.quarantine).1 {
        say("WARN", format!("config: {e}"), "fix the line in [tests] quarantine");
    }
    for e in crate::quarantine::skips_from_config(&cfg.skip).1 {
        say("WARN", format!("config: {e}"), "fix the line in [tests] skip");
    }
    if let Ok(l) = Ledger::load_checked(state_dir) {
        for (file, b) in l.seen_bad() {
            let location = if b.at == 0 { "The damaged file is still in place".to_string() } else { format!("Backup path {}", seen::bad_name(&file)) };
            say("WARN", format!("tests: the known-tests file {file} did not read ({}). {location}. New tests are unknown until the history has learned for {} days", b.why, seen::LEARN_SECS / 86_400), "check the state directory permissions. The warning clears after the recovered history is written");
        }
        for (repo, entries, refused, _) in l.seen_full() {
            say("WARN", format!("tests: the history of known tests of {repo} is full: {entries} entries of its {} held, {refused} did not fit. Job and block metadata is limited to {} bytes. The pool treats omitted tests as unknown, never as new, so newness cannot trigger a rerun or call-out", cfg.seen_per_repo, seen::METADATA_MAX), "raise [tests] seen_per_repo (at most 1000000) only for the entry limit. For the metadata limit, use fewer or shorter job, branch and workflow names");
        }
        for (repo, m) in l.bound_notes() {
            if m.cut > 0 {
                say("WARN", format!("tests: {} result(s) of {repo} hit a bound during discovery or reporting ({MAX_FAILED} red, {MAX_PASSED} green, {MAX_SKIPPED} skipped, {MAX_LINE} bytes per job). The report is incomplete", m.cut), "split the job's tests across jobs or reduce the size of its reports");
            }
            if m.unread > 0 {
                say("WARN", format!("tests: {} job(s) of {repo} left a report where nothing reads it (last: {})", m.unread, m.unread_path), "name the folder or file in [tests] result_paths");
            }
        }
        for (repo, kind, f) in l.faults(now, 86_400) {
            let fix = match kind.as_str() {
                "changed-files" => "the token must read pull requests of the repository; until it does a pull request's changed tests are not matched",
                "check-run" => "a check run needs a GitHub App token that may write checks; with another token the pool writes a commit status, and that failed too: the token needs commit status rights",
                "event-log" => "check the event log, notification queue and status file named in the error and the state directory permissions",
                "comment" => "check the HTTP status and the token's permission to write issue or pull request comments in this repository",
                "seen-file" => "the known-tests file of the repository could not be written: make the pool's state directory writable; its new tests are judged from memory only until it can",
                "changed-files-blind" => "a run was decided without its changed files after the wait: the token must read pull requests of the repository",
                "notes-cap" => "more runs wait for their new attempt than the pool holds notes for: the attempts of the later ones do not say why they were run again; they are held for two hours, wait for the table to drain",
                "note" => "check the slot's pipe and write access to NOTE in the slot runner directory. The job still runs without the note",
                "had-cap" => "more runs with results than the pool remembers at once: reruns and checks skip the oldest; raise nothing, wait for the table to drain or look for a stuck run",
                "slot-config" => "the slot cannot read its config or the checkout's .ci-pool/tests.toml: result_paths are not applied; fix the file named, or the slot's config path",
                "base-config" => "check the pull request base commit and read access to .ci-pool/tests.toml at that commit",
                "green-rerun" => "check the run attempt's jobs and the token's Actions read and write access",
                "failed-jobs" => "check read access to Actions jobs and logs for the failed attempt",
                "quarantine" => "check permissions on quarantine.json, quarantine.lock and quarantine.log",
                "rerun" | "carry" => "check Actions write access and the state directory named in the error",
                "test-results" => "check the slot version and its result line",
                "run-id" | "run-head" => "check the GitHub job event and run response before using these results",
                _ => "see the pool's log",
            };
            let n = f.in_last(now, 86_400);
            say("WARN", format!("tests: {n}{} {kind} failure(s) for {repo} in the last day, last: {}", if n >= super::jobtime::FAULT_RECENT { "+" } else { "" }, f.last), fix);
        }
        if cfg.rerun_budget_mins > 0 {
            for repo in l.repos_with_reruns() {
                if l.spent_today(&repo, now) >= cfg.rerun_budget_mins.saturating_mul(60) {
                    say("WARN", format!("tests: {repo} has used its {} minutes of reruns for tests today: failures are reported without a rerun until tomorrow", cfg.rerun_budget_mins), "raise [tests] rerun_budget_mins or rerun_budget_percent if that is too little");
                }
            }
        }
    }
    match events::read(state_dir) {
        Err(e) => say("FAIL", format!("tests: cannot read the event log: {e}"), "check the file's permissions and UTF-8 encoding before recording more events"),
        Ok((_, unreadable)) if unreadable > 0 => say("WARN", format!("tests: {unreadable} line(s) of the log of states do not read ({})", events::FILE), "repair the malformed lines; they are left out of `ci-pool tests log`"),
        Ok(_) => {}
    }
    if let Some((l, w, f)) = events::notify_check(cfg, state_dir, now) {
        say(&l, w, &f);
    }
    for r in cfg.off.iter().filter(|r| !is_repo_name(r)) {
        say("WARN", format!("config: [tests] off has \"{r}\", which is not owner/name: the repository is not left out"), "write the repository as owner/name");
    }
    for r in cfg.prevent_off.iter().filter(|r| !is_repo_name(r)) {
        say("WARN", format!("config: [tests] prevent_off has \"{r}\", which is not owner/name: call-outs stay on for it"), "write the repository as owner/name");
    }
    out
}
