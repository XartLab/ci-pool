//! What needs a person, said where nobody has to look it up: `attention.json` in the state
//! directory (`attention.rs` keeps the file and decides what changed), the first lines of `ci-pool`
//! and `ci-pool doctor`, the MCP `status` tool, and `[host] on_attention` when it is set. The
//! health issue goes through GitHub, so it is silent exactly when GitHub is the trouble.
//!
//! Every entry is derived from the status the supervisor writes each pass (`wants`, pure), so the
//! file empties by itself when the cause is gone and says the same as the status does.

use super::hook::Hook;
use super::reload::{Failing, RELOAD_ATTENTION_FAILS};
use super::*;
use crate::attention::{self, Changes, Entry, Want};
use serde_json::Value;

/// GitHub holding requests back this long is something a person is told.
pub(super) const LIMITED_ATTENTION_SECS: u64 = 1800;
/// The link to the distro being down this long is too (it is tried again by itself meanwhile).
pub(super) const GUEST_DOWN_ATTENTION_SECS: u64 = 300;

/// For how long something has lasted, from a pass to the next: `Some(since)` while it is on.
pub(super) fn lasting(map: &mut BTreeMap<&'static str, u64>, key: &'static str, on: bool, at: u64) -> u64 {
    if on {
        at.saturating_sub(*map.entry(key).or_insert(at))
    } else {
        map.remove(key);
        0
    }
}

/// What has lasted for how long, for the entries that wait before they are one.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(super) struct Held {
    /// Seconds GitHub has held requests back without a break (0: not held).
    pub(super) limited: u64,
    /// Seconds the link to the distro has been down (0: it is up).
    pub(super) guest_down: u64,
}

/// What needs a person, from the words of `status.json`. Pure.
pub(super) fn wants(v: &Value, held: Held) -> Vec<Want> {
    let mut out: Vec<Want> = Vec::new();
    let text = |x: &Value, k: &str| x[k].as_str().unwrap_or("").to_string();
    if v["token_rejected"].is_object() {
        let last = text(&v["token_rejected"], "last");
        out.push(Want {
            key: "github:token".into(),
            message: format!("GitHub refuses the token the pool uses (401){}", if last.is_empty() { String::new() } else { format!(": {last}") }),
            fix: "run: gh auth login (a token set in the GH_TOKEN environment of the service is read once: change it there and restart the pool)".into(),
        });
    }
    for (what, key, fix) in [
        ("file", "reload:file", "edit the config file as the message says (it is read again every minute); `ci-pool config validate` says the same"),
        ("look", "reload:look", "`ci-pool discover` shows the failure; check `gh auth status` and the owners in the config"),
    ] {
        let f = &v["reload"][what];
        let n = f["failures"].as_u64().unwrap_or(0);
        if n >= RELOAD_ATTENTION_FAILS as u64 {
            let message = if what == "file" {
                format!("the config file does not load ({n} times in a row since {}); the previous config stays in force: {}", text(f, "since"), text(f, "last"))
            } else {
                format!("the look of the accounts keeps failing ({n} times in a row since {}); what was found before stays in force: {}", text(f, "since"), text(f, "last"))
            };
            out.push(Want { key: key.into(), message, fix: fix.into() });
        }
    }
    for p in v["parts"].as_array().into_iter().flatten() {
        let streak = p["streak"].as_u64().unwrap_or(0);
        if streak >= contain::ATTENTION_STREAK as u64 {
            let part = text(p, "part");
            out.push(Want {
                key: format!("part:{part}"),
                message: format!("the {part} part failed {} times, last: {}", p["failures"].as_u64().unwrap_or(0), text(p, "last")),
                fix: "the log has the line `contain:` with where it was; the rest of the pool goes on and the part is tried again by itself. Report it, and restart the pool only when no job runs (a restart ends the running jobs)".into(),
            });
        }
    }
    // What a part set aside item by item (`aside.rs`): the same item this many times in a row, or this many items at once (which
    // no one of them explains), is a matter for a person like a part that fails.
    let mut aside: BTreeMap<String, (usize, u64, u64, String)> = BTreeMap::new();
    for it in v["items_aside"].as_array().into_iter().flatten() {
        let (streak, failures) = (it["streak"].as_u64().unwrap_or(0), it["failures"].as_u64().unwrap_or(0));
        let e = aside.entry(text(it, "part")).or_default();
        e.0 += 1;
        e.2 += failures;
        if streak >= e.1 {
            e.3 = format!("{}: {}", text(it, "item"), text(it, "last"));
        }
        e.1 = e.1.max(streak);
    }
    for (part, (items, streak, failures, last)) in aside {
        let key = format!("part:{part}");
        if (streak >= contain::ATTENTION_STREAK as u64 || items >= contain::ATTENTION_STREAK as usize) && !out.iter().any(|w| w.key == key) {
            out.push(Want {
                key,
                message: format!("the {part} part set {items} item(s) aside after errors ({failures} in all, one of them {streak} times in a row), last: {last}"),
                fix: "the log has the lines `contain:` with where each was; the rest of the pool goes on and each item is tried again by itself after a wait. Report it, and restart the pool only when no job runs (a restart ends the running jobs)".into(),
            });
        }
    }
    // A part whose items keep panicking over the day, however many items there are and however far apart: the table of items forgets
    // each after a while, so the count over the day is what says that it keeps happening.
    for d in v["faults_day"].as_array().into_iter().flatten() {
        let (part, n) = (text(d, "part"), d["count"].as_u64().unwrap_or(0));
        let key = format!("part:{part}");
        if n >= contain::ATTENTION_STREAK as u64 && !out.iter().any(|w| w.key == key) {
            out.push(Want {
                key,
                message: format!("the {part} part had {n} errors in the last day, the last of {}: {}", text(d, "item"), text(d, "last")),
                fix: "the log has the lines `contain:` with where each was; the rest of the pool goes on and each item is tried again by itself after a wait. Report it, and restart the pool only when no job runs (a restart ends the running jobs)".into(),
            });
        }
    }
    if held.limited >= LIMITED_ATTENTION_SECS {
        out.push(Want {
            key: "github:limited".into(),
            message: format!("GitHub has held the pool's requests back for {} min: {}", held.limited / 60, v["api_wait"].as_str().unwrap_or("")),
            fix: "nothing to do but wait for the limit to lift (`ci-pool doctor` says which one); a token of another account with its own allowance is the other way".into(),
        });
    }
    for unit in v["earlier_units"]["units"].as_array().into_iter().flatten() {
        if unit["seen_for_secs"].as_u64().is_some_and(|s| s >= 6 * 3600) {
            let name = text(unit, "name");
            out.push(Want {
                key: format!("earlier:{name}"),
                message: format!("{name} from an earlier supervisor has blocked compaction for at least 6 hours"),
                fix: format!("check that the job has ended before stopping its unit with `wsl -d \"{}\" -u root -- systemctl stop {name}`", text(v, "distro")),
            });
        }
    }
    // The distro closed to jobs (its image compacted, a restart) for longer than compacting is allowed to take: it is not coming back
    // by itself, and every job of the distro waits.
    let closed_for = v["distro_closed"]["for_secs"].as_u64().unwrap_or(0);
    // The clock is the one compacting goes by (from the closing of the distro), and what is left after its deadline for the last try,
    // the stop and the sync is allowed: a run within its limits never gets here.
    if closed_for >= crate::upkeep::CLOSED_ATTENTION_SECS {
        out.push(Want {
            key: "distro:closed".into(),
            message: format!("the distro has taken no job for {} min: {}", closed_for / 60, text(&v["distro_closed"], "why")),
            fix: "`ci-pool doctor` says what the distro does; end what holds it (a `diskpart` or `wsl --terminate` that does not return), or restart the pool when no job runs".into(),
        });
    }
    if let Some(said) = v["distro_marker_stuck"].as_str() {
        out.push(Want { key: "distro:marker".into(), message: said.to_string(), fix: "remove the file named above (the pool does not stop the distro again for it), then `ci-pool doctor`".into() });
    }
    let rival = &v["distro_rival"];
    if held.guest_down >= GUEST_DOWN_ATTENTION_SECS && !v["guest_ok"].as_bool().unwrap_or(true) && rival.is_object() {
        // What is true: another install serves the distro. Nothing here is broken, and `ci-pool setup` would not mend it.
        out.push(Want { key: "guest:rival".into(), message: format!("{} (for {} min)", text(rival, "words"), held.guest_down / 60), fix: text(rival, "fix") });
    } else if held.guest_down >= GUEST_DOWN_ATTENTION_SECS && !v["guest_ok"].as_bool().unwrap_or(true) {
        // A distro that does not answer is restarted by the pool only when it knows that nothing runs in it: when it cannot say so (it
        // has not looked at what an earlier supervisor left, a job runs, another install serves it) it does not, and says why.
        let wait = v["distro_stop_wait"].as_str().filter(|w| !w.is_empty());
        out.push(Want {
            key: "guest:link".into(),
            message: format!("the link to the distro has been down for {} min: {}{}", held.guest_down / 60, text(v, "guest_msg"), wait.map(|w| format!(" | the pool does not restart it: {w}")).unwrap_or_default()),
            fix: if wait.is_some() { "`ci-pool doctor` says which step failed; when no job runs in the distro, `wsl --terminate <distro>` restarts it (the pool did not, for the reason above), and `ci-pool setup` repairs the install".into() } else { "`ci-pool doctor` says which step failed; `ci-pool setup` repairs the install".into() },
        });
    }
    out
}

/// The sub-struct of `Pool` for what needs a person.
pub(super) struct Attend {
    /// What `attention.json` holds.
    entries: Vec<Entry>,
    /// What has lasted, for the entries that wait.
    lasting: BTreeMap<&'static str, u64>,
    /// When the file was last written (0: not since the program started).
    last_write: u64,
    /// The hook (`hook.rs`): a worker thread, so a slow hook delays the next call and never the pool.
    pub(super) hook: Hook,
    /// When a failed write of the file was last said in the log (a write that keeps failing is said once a minute).
    save_said: u64,
}

/// The file is written again after this long though nothing changed, so a reader can tell a pool
/// that runs and has nothing to say from one that stopped (`attention::STALE_SECS`).
const REFRESH_SECS: u64 = 240;

/// Whether the file is written in this pass.
pub(super) fn write_due(changed: bool, last_write: u64, at: u64) -> bool {
    changed || last_write == 0 || at >= last_write + REFRESH_SECS
}

impl Attend {
    /// What the file held when the program started: an entry that is still wanted keeps its start.
    pub(super) fn load(state_dir: &str) -> Attend {
        Attend { entries: attention::load(state_dir).0, lasting: BTreeMap::new(), last_write: 0, hook: Hook::default(), save_said: 0 }
    }

    pub(super) fn entries(&self) -> &[Entry] {
        &self.entries
    }
}

/// `failing` as `status.json` says it.
pub(super) fn failing_json(f: &Option<Failing>) -> Value {
    match f {
        Some(f) => serde_json::json!({"failures": f.count, "since": fmt_iso(f.since), "last": f.last}),
        None => Value::Null,
    }
}

impl Pool {
    /// After the status was written: what needs a person is brought up to date in the file, and the
    /// hook is told of what appeared or cleared. Written only when something changed (an entry
    /// that lasts is not rewritten) and now and then so a reader can tell a pool that runs from one
    /// that stopped.
    pub(super) fn attention_pass(&mut self, v: &Value) {
        let at = now();
        let guest_down = lasting(&mut self.attend.lasting, "guest", !self.guest.ok, at);
        let limited = lasting(&mut self.attend.lasting, "limited", !self.gh.waits().is_empty(), at);
        let wanted = wants(v, Held { limited, guest_down });
        let (entries, changes) = attention::reconcile(&self.attend.entries, &wanted, at);
        let changed = entries != self.attend.entries;
        if write_due(changed, self.attend.last_write, at) {
            match attention::save(&self.cfg.state_dir, &entries, at) {
                Ok(()) => self.attend.last_write = at,
                Err(e) => {
                    if at >= self.attend.save_said + 60 {
                        self.attend.save_said = at;
                        log!("attention.json: {e}{}", if changed { " (nobody is told of what changed until the file holds it; tried again at the next pass)" } else { "" });
                    }
                    // What the file does not hold is not told to anyone: the same changes come out of the next pass, and
                    // are told when the file was written (an entry the hook heard of is one a reader of the file can find).
                    if changed {
                        return;
                    }
                }
            }
        }
        self.attend.entries = entries;
        self.tell(at, &changes);
    }

    /// The log says each change; the hook hears each once (as `hook.rs` lets through), with a limit of time; none set: only the log says it.
    /// Called in every pass that wrote what is wanted, so that what the hook's pacer held back is told when its minute is over.
    pub(super) fn tell(&mut self, at: u64, changes: &Changes) {
        for (event, e) in attention::hook_calls(changes) {
            log!("attention {event}: {} | {}", e.message, e.fix);
        }
        let line = self.cfg.host.on_attention.trim().to_string();
        // Also when nothing changed: what the pacer held back (a burst beyond the calls a minute may have) is said as soon as a call may
        // be made, and no further change is needed for that.
        if line.is_empty() {
            return;
        }
        let calls = attention::hook_calls(changes).into_iter().map(|(event, e)| (event, e.clone())).collect();
        let listed = self.cfg.host.attention_env.clone();
        self.attend.hook.tell(at, &line, &listed, calls);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn keys(w: &[Want]) -> Vec<&str> {
        w.iter().map(|w| w.key.as_str()).collect()
    }

    #[test]
    fn another_install_serving_the_distro_is_said_as_what_it_is_with_no_setup_as_the_fix() {
        let rival = json!({"state_dir": "D:/other-state", "pid": 4242, "since": "x", "words": "another install serves this distro (D:/other-state, pid 4242): this one serves no distro job", "fix": "stop the other one"});
        let v = json!({"guest_ok": false, "guest_msg": "another install serves this distro", "distro_rival": rival});
        assert!(wants(&v, Held { limited: 0, guest_down: GUEST_DOWN_ATTENTION_SECS - 1 }).is_empty(), "not at once: an install being replaced says it for a moment");
        let w = wants(&v, Held { limited: 0, guest_down: GUEST_DOWN_ATTENTION_SECS });
        assert_eq!(keys(&w), vec!["guest:rival"], "and not also the entry of a broken link");
        assert!(w[0].message.contains("another install serves this distro (D:/other-state, pid 4242): this one serves no distro job"), "{:?}", w[0]);
        assert!(!w[0].fix.contains("setup"), "{:?}", w[0]);
    }

    #[test]
    fn a_part_whose_items_panic_three_times_in_a_day_needs_a_person_though_no_item_does_three_times_in_a_row() {
        let day = |n: u64| json!({"faults_day": [{"part": "ends", "count": n, "item": "job 9", "last": "an exit nobody expected", "at": "x"}]});
        assert!(wants(&day(2), Held::default()).is_empty());
        let w = wants(&day(3), Held::default());
        assert_eq!(keys(&w), vec!["part:ends"]);
        assert!(w[0].message.contains("3 errors in the last day") && w[0].message.contains("job 9") && w[0].message.contains("an exit nobody expected"), "{:?}", w[0]);
        // Said once when the items table says it as well.
        let both = json!({"faults_day": [{"part": "launch", "count": 5, "item": "x", "last": "y", "at": "z"}], "items_aside": [{"part": "launch", "item": "x", "failures": 3, "streak": 3, "last": "y"}]});
        assert_eq!(keys(&wants(&both, Held::default())), vec!["part:launch"]);
    }

    #[test]
    fn a_distro_closed_to_jobs_for_longer_than_compacting_may_take_needs_a_person() {
        let on = |secs: u64| json!({"distro_closed": {"why": "the distro's disk image is being compacted", "for_secs": secs}});
        assert!(wants(&on(crate::upkeep::COMPACT_DEADLINE_SECS - 1), Held::default()).is_empty(), "compacting takes long and says so in the overview");
        // Before: the entry came at the deadline of the compacting, and the compacting counted its deadline from a later moment than
        // the closing, so a run within its limits (a last try given a minute at least, the stop, the sync) could raise it.
        let within = crate::upkeep::COMPACT_DEADLINE_SECS + 60 + 60;
        assert!(wants(&on(within), Held::default()).is_empty(), "a run that used its whole time and a little over is within its limits");
        let w = wants(&on(crate::upkeep::CLOSED_ATTENTION_SECS), Held::default());
        assert_eq!(keys(&w), vec!["distro:closed"]);
        assert!(w[0].message.contains("130 min") && w[0].message.contains("being compacted"), "{:?}", w[0]);
        assert!(wants(&json!({"distro_closed": null}), Held::default()).is_empty());
    }

    #[test]
    fn a_pool_with_nothing_wrong_wants_nobody() {
        let v = json!({"token_rejected": null, "reload": {"file": null, "look": null}, "parts": [], "guest_ok": true, "api_wait": null});
        assert!(wants(&v, Held::default()).is_empty());
        assert!(wants(&json!({}), Held::default()).is_empty(), "a status of an older pool says nothing wrong");
    }

    #[test]
    fn a_refused_token_a_reload_that_fails_and_a_part_that_keeps_failing_each_need_a_person_with_the_fix() {
        let v = json!({
            "token_rejected": {"since": "2026-01-01T00:00:00Z", "tries": 4, "last": "read again: the same token GitHub refused"},
            "reload": {"file": {"failures": 3, "since": "2026-01-01T00:00:00Z", "last": "ci-pool.toml: line 7: unknown key `ownres` (did you mean `owners`?)"}, "look": {"failures": 2, "since": "x", "last": "y"}},
            "parts": [{"part": "reruns", "failures": 5, "streak": 3, "last": "index out of bounds"}, {"part": "launch", "failures": 1, "streak": 0, "last": "old"}, {"part": "guest", "failures": 2, "streak": 2, "last": "x"}],
        });
        let w = wants(&v, Held::default());
        assert_eq!(keys(&w), vec!["github:token", "reload:file", "part:reruns"], "two failures of a look or a part are not yet a matter for a person; one that recovered never is");
        assert!(w[0].fix.contains("gh auth login") && w[0].message.contains("the same token GitHub refused"), "{:?}", w[0]);
        assert!(w[1].message.contains("line 7") && w[1].message.contains("previous config stays in force"), "the validator's words and line: {:?}", w[1]);
        assert_eq!(w[2].message, "the reruns part failed 5 times, last: index out of bounds");
    }

    #[test]
    fn items_a_part_set_aside_need_a_person_when_one_keeps_failing_or_many_fail_at_once() {
        let row = |part: &str, item: &str, streak: u64| json!({"part": part, "item": item, "failures": streak, "streak": streak, "last": "a job with no class"});
        // One item, once or twice: the part set it aside and tries it again; nobody needs to know yet.
        let v = json!({"items_aside": [row("launch", "job 1", 2), row("limits", "job 4", 1)]});
        assert!(wants(&v, Held::default()).is_empty());
        // The same item three times in a row.
        let w = wants(&json!({"items_aside": [row("launch", "job 1", 3)]}), Held::default());
        assert_eq!(keys(&w), vec!["part:launch"]);
        assert!(w[0].message.contains("job 1: a job with no class") && w[0].message.contains("3 times in a row"), "{:?}", w[0]);
        // Three different items of one part at once: a fault no one of them explains.
        let w = wants(&json!({"items_aside": [row("ends", "job 1", 1), row("ends", "job 2", 1), row("ends", "job 3", 1), row("limits", "job 9", 1)]}), Held::default());
        assert_eq!(keys(&w), vec!["part:ends"]);
        // A part that also failed as a whole has one entry, not two.
        let v = json!({"parts": [{"part": "launch", "failures": 5, "streak": 3, "last": "x"}], "items_aside": [row("launch", "job 1", 3)]});
        assert_eq!(keys(&wants(&v, Held::default())), vec!["part:launch"]);
    }

    #[test]
    fn github_held_back_and_the_distro_down_wait_before_they_are_one() {
        let v = json!({"api_wait": "core until 12:00", "guest_ok": false, "guest_msg": "wsl: distro not running"});
        assert!(wants(&v, Held { limited: 1799, guest_down: 299 }).is_empty());
        let w = wants(&v, Held { limited: 1800, guest_down: 300 });
        assert_eq!(keys(&w), vec!["github:limited", "guest:link"]);
        assert!(w[0].message.contains("30 min") && w[1].message.contains("distro not running"));
        assert!(wants(&json!({"guest_ok": true}), Held { limited: 0, guest_down: 9999 }).is_empty(), "a link that is up is not down for 9999 s");
    }

    #[test]
    fn the_file_is_written_when_it_changed_when_it_never_was_and_now_and_then() {
        assert!(write_due(true, 100, 101) && write_due(false, 0, 101) && !write_due(false, 100, 339) && write_due(false, 100, 340));
    }

    #[test]
    fn how_long_a_thing_has_lasted_starts_over_when_it_breaks() {
        let mut m = BTreeMap::new();
        assert_eq!(lasting(&mut m, "a", true, 100), 0);
        assert_eq!(lasting(&mut m, "a", true, 160), 60);
        assert_eq!(lasting(&mut m, "a", false, 170), 0);
        assert_eq!(lasting(&mut m, "a", true, 200), 0, "gone and back: counted from the new start");
    }

    fn pool_in(tag: &str, hook: &str) -> (Pool, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!("cipool-attend-{tag}-{}-{}", std::process::id(), crate::util::now_ms()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut cfg = crate::config::parse(crate::config::SAMPLE).unwrap();
        cfg.state_dir = dir.to_string_lossy().into_owned();
        cfg.host.on_attention = hook.to_string();
        (Pool::new(cfg, dir.join("ci-pool.toml").to_string_lossy().into_owned(), Arc::new(Gh::for_program("t".into(), "gh"))), dir)
    }

    #[test]
    fn the_file_holds_what_needs_a_person_and_is_empty_when_the_cause_is_gone() {
        let (mut pool, dir) = pool_in("file", "");
        let state = pool.cfg.state_dir.clone();
        let bad = json!({"token_rejected": {"last": ""}});
        pool.attention_pass(&bad);
        let (entries, _) = attention::load(&state);
        assert_eq!(entries.iter().map(|e| e.key.as_str()).collect::<Vec<_>>(), vec!["github:token"]);
        let since = entries[0].since;
        pool.attention_pass(&bad);
        assert_eq!(attention::load(&state).0[0].since, since, "it keeps its start while the cause lasts");
        pool.attention_pass(&json!({"token_rejected": null}));
        assert_eq!(attention::load(&state).0, vec![], "the file is emptied when the cause clears");
        assert!(std::path::Path::new(&attention::path(&state)).exists(), "emptied, not removed: a reader can tell a pool that is fine from one that never wrote");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn nobody_is_told_of_a_change_before_the_file_holds_it_and_each_is_told_once_when_it_does() {
        let (mut pool, dir) = pool_in("hook-after-save", "");
        let out = dir.join("hook.log");
        pool.cfg.host.on_attention = format!("echo %CI_POOL_ATTENTION% %CI_POOL_ATTENTION_KEY%>>\"{}\"", out.display());
        let good = pool.cfg.state_dir.clone();
        // The state folder cannot be written (a file is where it should be): before, the hook was told all the same and the
        // entry was kept in memory, so a restart found an entry the hook had been told of and the file did not hold.
        let blocked = dir.join("blocked");
        std::fs::write(&blocked, b"x").unwrap();
        pool.cfg.state_dir = blocked.join("state").to_string_lossy().into_owned();
        let bad = json!({"token_rejected": {"last": ""}});
        pool.attention_pass(&bad);
        pool.attention_pass(&bad);
        thread::sleep(Duration::from_millis(1500));
        assert!(!out.exists(), "the hook heard of a change nobody can read: {:?}", std::fs::read_to_string(&out));
        assert!(pool.attend.entries().is_empty(), "the change is not taken as told");
        // The folder is writable again: the next pass writes the file and then tells it, once.
        pool.cfg.state_dir = good.clone();
        pool.attention_pass(&bad);
        pool.attention_pass(&bad);
        let t0 = Instant::now();
        while !out.exists() && t0.elapsed() < Duration::from_secs(30) {
            thread::sleep(Duration::from_millis(50));
        }
        thread::sleep(Duration::from_millis(500));
        let lines: Vec<String> = std::fs::read_to_string(&out).unwrap_or_default().lines().map(|l| l.trim().to_string()).collect();
        assert_eq!(lines, vec!["appeared github:token"]);
        assert_eq!(attention::load(&good).0.iter().map(|e| e.key.as_str()).collect::<Vec<_>>(), vec!["github:token"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_hook_is_called_when_an_entry_appears_and_when_it_clears_and_not_in_between() {
        let (mut pool, dir) = pool_in("hook", "");
        let out = dir.join("hook.log");
        // `>>` appends one line per call; the environment carries the words.
        pool.cfg.host.on_attention = format!("echo %CI_POOL_ATTENTION% %CI_POOL_ATTENTION_KEY%>>\"{}\"", out.display());
        let bad = json!({"token_rejected": {"last": ""}});
        pool.attention_pass(&bad);
        pool.attention_pass(&bad);
        pool.attention_pass(&json!({}));
        let t0 = Instant::now();
        let lines = loop {
            let text = std::fs::read_to_string(&out).unwrap_or_default();
            let n = text.lines().count();
            if n >= 2 || t0.elapsed() > Duration::from_secs(30) {
                break text.lines().map(|l| l.trim().to_string()).collect::<Vec<_>>();
            }
            thread::sleep(Duration::from_millis(50));
        };
        assert_eq!(lines, vec!["appeared github:token", "cleared github:token"], "once each, in order");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
