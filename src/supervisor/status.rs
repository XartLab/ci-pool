use super::*;

/// The launcher needs two reports published by this supervisor. A failed replacement
/// contributes neither a write nor the time of the first write.
#[derive(Default)]
pub(super) struct Writes {
    first: Option<u64>,
    count: u64,
    failures: u64,
    streak: u32,
    last: String,
    when: u64,
}

impl Writes {
    /// A write failure is reported through the same parts as other faults, without putting
    /// the full report on the panic backoff. The next publish is tried on the next pass.
    fn problem(&self, streak: u32) -> serde_json::Value {
        serde_json::json!({"part": "status write", "failures": self.failures, "failing": streak > 0, "streak": streak,
            "last": self.last, "where": "status.json", "at": fmt_iso(self.when), "skipped_for_secs": 0})
    }
}

/// What the pool says of the faults it keeps in check, in the words every reader shares
/// (`status.json`, the overview, `doctor`, `attention.json`).
fn faults_json(p: &Pool, t: u64) -> (Vec<serde_json::Value>, serde_json::Value, serde_json::Value) {
    let token = p.gh.token.rejected().map(|r| serde_json::json!({"since": fmt_iso(r.since), "tries": r.tries, "last": r.last})).unwrap_or(serde_json::Value::Null);
    let reload = serde_json::json!({"file": failing_json(&p.conf.file_fail), "look": failing_json(&p.conf.look_fail)});
    // Only a successful publication can show the previous failures as recovered.
    let mut parts = p.contain.report(t);
    if p.status_writes.failures > 0 {
        parts.push(p.status_writes.problem(0));
    }
    (parts, token, reload)
}

impl Pool {
    fn publish_status(&mut self, mut v: serde_json::Value) -> serde_json::Value {
        let path = self.state_file("status.json");
        let writes = &mut self.status_writes;
        let first = writes.first.unwrap_or_else(now);
        v["version"] = env!("CARGO_PKG_VERSION").into();
        v["pid"] = std::process::id().into();
        v["started"] = first.into();
        v["writes"] = (writes.count + 1).into();
        match serde_json::to_vec_pretty(&v).map_err(std::io::Error::other).and_then(|data| crate::util::write_atomic(&path, &data)) {
            Ok(()) => {
                writes.first = Some(first);
                writes.count += 1;
                writes.streak = 0;
            }
            Err(e) => {
                writes.failures += 1;
                writes.streak += 1;
                writes.when = now();
                let message = format!("cannot write {path}: {e}");
                if message != writes.last || worth_a_line(writes.streak) {
                    log!("contain: {message} ({} in a row)", writes.streak);
                }
                writes.last = message;
                // Attention uses this value even when the status file could not be replaced.
                v["writes"] = writes.count.into();
                v["started"] = writes.first.into();
                let mut parts = self.contain.report(mono());
                parts.push(writes.problem(writes.streak));
                v["parts"] = parts.into();
            }
        }
        v
    }

    /// What `status.json` says; the value is also what the attention entries are made from.
    pub(super) fn write_status(&mut self) -> serde_json::Value {
        self.publish_status(self.status_value())
    }

    /// The short form, for when the status part cannot be written whole: that the pool runs, its jobs,
    /// what failed and what needs a person. Nothing in it can fail on a bad value: it reads fields only.
    pub(super) fn write_minimal_status(&mut self) -> serde_json::Value {
        let t = mono();
        let (parts, token_rejected, reload) = faults_json(self, t);
        let jobs: Vec<_> = self.jobs.iter().map(|(id, j)| serde_json::json!({"id": id, "runner": j.name, "repo": j.repo, "busy": j.busy.load(Ordering::Relaxed), "age": t.saturating_sub(j.started)})).collect();
        let mut v = serde_json::json!({
            "ts": fmt_iso(now()), "short": true, "paused": self.paused, "drain": self.drain, "guest_ok": self.guest.ok, "guest_msg": self.guest.msg,
            "runner_outdated": self.admit.outdated, "jobs": jobs, "queue": [], "blocked": [], "errors": self.errors,
            "parts": parts, "items_aside": self.contain.items.report(t), "token_rejected": token_rejected, "reload": reload, "attention": crate::attention::rows(self.attend.entries()),
        });
        self.distro_status(&mut v, t);
        self.publish_status(v)
    }

    /// What runs on a worker or in the background now (a look at the distro, compacting its image, emptying a Windows drive).
    fn running(&self, t: u64) -> Vec<serde_json::Value> {
        let mut r: Vec<serde_json::Value> = self.earlier.running(t).into_iter().collect();
        if let Some(w) = &self.reclaim.distro_run {
            r.push(w.running(t));
        }
        if self.reclaim.reclaiming.load(Ordering::SeqCst) {
            r.push(serde_json::json!({"what": "emptying what idle Windows slots keep", "for_secs": 0}));
        }
        r
    }

    pub(super) fn status_value(&self) -> serde_json::Value {
        let t = mono();
        let jobs: Vec<_> = self
            .jobs
            .iter()
            .map(|(id, j)| {
                serde_json::json!({"id": id, "runner": j.name, "repo": j.repo, "key": j.key, "class": j.class, "mem_mb": j.mem_mb, "mem_max_mb": j.mem_max_mb, "size_key": j.size_key,
                    "domain": j.domain, "busy": j.busy.load(Ordering::Relaxed), "age": t.saturating_sub(j.started)})
            })
            .collect();
        let queue: Vec<_> = self
            .last_queue
            .iter()
            .map(|q| {
                let mut why = self.admit.waits.get(&q.job_id).cloned().unwrap_or_default();
                let record = self.admit.refusals.iter().find(|r| r.matches(q, &self.listen.waiting, self.scale()));
                let refusal = record.map(|r| &r.reason);
                if let Some(reason) = refusal {
                    if !why.is_empty() {
                        why.push_str(". ");
                    }
                    why.push_str(reason);
                }
                serde_json::json!({"repo": q.repo, "job": q.job_id, "name": q.name, "labels": q.labels, "age": now().saturating_sub(q.queued_at), "why": why, "slot_refusal": refusal, "slot_notice_error": record.and_then(|r| r.error.get())})
            })
            .collect();
        let blocked: Vec<_> = self
            .admit
            .strikes
            .iter()
            .filter(|(_, s)| s.until > t)
            .map(|((repo, key), s)| serde_json::json!({"repo": repo, "key": key, "strikes": s.count, "retry_in": s.until - t}))
            .collect();
        let side_used = |win: bool| self.held_beside(None, win);
        let waiting_mb = |budget: u64| queue.iter().filter_map(|q| sched::parse_memory_wait(q["why"].as_str()?)).filter(|w| w.2 == budget).map(|w| w.0).max();
        let mut memory = vec![serde_json::json!({"side": "distro", "budget_mb": self.cfg.host.mem_budget_mb, "used_mb": side_used(false), "waiting_mb": waiting_mb(self.cfg.host.mem_budget_mb)})];
        if self.cfg.class.iter().any(|c| c.windows) {
            memory.push(serde_json::json!({"side": "windows", "budget_mb": self.cfg.win.mem_budget_mb, "used_mb": side_used(true), "waiting_mb": waiting_mb(self.cfg.win.mem_budget_mb)}));
        }
        let floor = self.cfg.host.free_floor_mb;
        let mut disks: Vec<serde_json::Value> = Vec::new();
        for (side, what) in [(0, "distro"), (1, "windows")] {
            if let Some(p) = self.reclaim.watch.as_ref().and_then(|w| w[side].as_deref()) {
                disks.push(serde_json::json!({"what": what, "path": p, "free_mb": winsys::free_disk_mb(p), "floor_mb": floor, "held": !self.reclaim.short[side].is_empty()}));
            }
        }
        for p in &self.cfg.disk_watch {
            let free = winsys::free_disk_mb(p);
            disks.push(serde_json::json!({"what": "watched", "path": p, "free_mb": free, "floor_mb": floor, "held": free.is_some_and(|f| f < floor)}));
        }
        // What the queue runs with, which is what its loop took at its last pass.
        let running = self.queue_running();
        let merge_queue = if running.enabled { crate::vitals::queue_rows(&format!("{}/queue", self.cfg.state_dir), now(), running.poll_secs) } else { Vec::new() };
        let queue_holds = if running.enabled { super::holds::summary(&running, &format!("{}/queue", self.cfg.state_dir), now()) } else { serde_json::Value::Null };
        let (queue_on, queue_config) = self.queue_status();
        let merge_queue_needs = if running.enabled { crate::vitals::queue_needs(&format!("{}/queue", self.cfg.state_dir)) } else { Vec::new() };
        let waits = self.gh.waits();
        let api_wait = if waits.is_empty() { serde_json::Value::Null } else { serde_json::Value::from(waits.join("; ")) };
        let held = crate::util::hold_counts();
        let state_files_held = serde_json::json!({"retries": held.retries, "given_up": held.given_up, "last": (held.last > 0).then(|| fmt_iso(held.last))});
        let (parts, token_rejected, reload) = faults_json(self, t);
        let mut v = serde_json::json!({
            "memory": memory, "disks": disks, "day": self.day.summary(now()),
            "ts": fmt_iso(now()), "paused": self.paused, "drain": self.drain, "runner_outdated": self.admit.outdated, "api_remaining": self.gh.remaining(),
            "api_calls": self.gh.calls.load(Ordering::Relaxed), "api_not_modified": self.gh.not_modified.load(Ordering::Relaxed),
            "api_wait": api_wait, "api_background_waited_secs": self.gh.starved(), "api_cuts": self.gh.cuts(),
            "tests_history_unread": self.ledger.unread().map(|u| serde_json::json!({"cause": u.cause, "since": fmt_iso(u.since), "retry_in_secs": u.retry_in})),
            "discovery_looked": self.conf.looked, "discovery_found_age_secs": (self.conf.found_at > 0).then(|| now().saturating_sub(self.conf.found_at)),
            "state_files_held": state_files_held,
            "conflict_settlings_over": merge_queue::conflict::guard::settlings_over(),
            "api_cache_bytes": self.gh.cache_bytes(), "api_cache_entries": self.gh.cache_entries(),
            "earlier_units": self.earlier.report(t), "running": self.running(t), "guest_ok": self.guest.ok, "guest_msg": self.guest.msg, "slot_files_msg": self.guest.win_msg, "proto": wsl::PROTO, "hold_secs": self.guest.infra_until.saturating_sub(t),
            "obsolete_runs": &*self.gh.stale.lock().unwrap_or_else(|e| e.into_inner()),
            "jobs": jobs, "queue": queue, "blocked": blocked, "errors": self.errors,
        });
        v["merge_queue_on"] = queue_on.into();
        v["merge_queue"] = merge_queue.into();
        v["merge_queue_needs"] = merge_queue_needs.into();
        v["queue_holds"] = queue_holds;
        v["queue_config"] = queue_config;
        v["sizes"] = self.admit.peaks.sizes().into_iter().map(|(key, samples, start_mb)| serde_json::json!({"key": key, "samples": samples, "start_mb": start_mb})).collect::<Vec<_>>().into();
        v["parts"] = parts.into();
        v["items_aside"] = self.contain.items.report(t).into();
        v["token_rejected"] = token_rejected;
        v["reload"] = reload;
        v["attention"] = crate::attention::rows(self.attend.entries()).into();
        // What the distro is held for and why it is not served, kept out of the macro above (its recursion limit).
        v["leftover_look"] = self.earlier.look_report(t);
        self.distro_status(&mut v, t);
        v["faults_day"] = serde_json::Value::from(self.contain.items.day_report(now()));
        v
    }

    /// Both report forms must explain why the guest is unavailable to the launcher.
    fn distro_status(&self, v: &mut serde_json::Value, t: u64) {
        v["distro"] = serde_json::Value::from(self.cfg.wsl.distro.as_str());
        v["distro_closed"] = self.reclaim.closed_json(t);
        v["distro_rival"] = self.guest.rival_json(&self.cfg.wsl.distro);
        v["distro_stop_wait"] = if self.guest.stop_wait.is_empty() { serde_json::Value::Null } else { serde_json::Value::from(self.guest.stop_wait.clone()) };
        v["distro_compact_wait"] = serde_json::Value::from(self.reclaim.compact_wait.as_deref());
        v["distro_pending_restart_wait"] = if self.guest.pending_wait.is_empty() { serde_json::Value::Null } else { serde_json::Value::from(self.guest.pending_wait.clone()) };
        v["distro_marker_stuck"] = self.guest.marker_stuck.clone().map_or(serde_json::Value::Null, serde_json::Value::from);
    }
}

/// What a reader makes of a config path: the config when it loads, and where the pool keeps its
/// files either way. The supervisor goes on with the last config that loaded when the file is edited
/// into one that does not, so a reader that needs the file to find the state says the pool is gone
/// at the very time it is telling a person to look.
pub(super) struct Reading {
    /// Why the config does not load.
    pub(super) config_error: Option<String>,
    /// The state directory: the config's, or the one the supervisor's record names for this file.
    pub(super) state_dir: Option<String>,
    /// Why the state directory is not known (the config does not load and the record does not match).
    pub(super) unmatched: Option<String>,
}

impl Reading {
    /// What is said of a config that does not load: the validator's words and what is still in force.
    pub(super) fn config_line(&self) -> Option<String> {
        let e = self.config_error.as_ref()?;
        Some(if self.state_dir.is_some() { format!("{}: {e}", crate::attention::CONFIG_UNLOADED) } else { format!("config: {e}") })
    }
}

/// Reads the config at `path`; when it does not load, finds the state through the record in `record_dir`.
pub(super) fn reading(path: &str, record_dir: &std::path::Path) -> Reading {
    match load_cfg(path) {
        Ok(c) => Reading { state_dir: Some(c.state_dir), config_error: None, unmatched: None },
        Err(e) => match crate::attention::find_state(crate::attention::read_record(record_dir), path) {
            Ok(dir) => Reading { config_error: Some(e), state_dir: Some(dir), unmatched: None },
            Err(why) => Reading { config_error: Some(e), state_dir: None, unmatched: Some(why) },
        },
    }
}

/// The text of `status.json` the supervisor last wrote.
pub fn status_text(config: &str) -> Result<String, String> {
    load_cfg(config).and_then(|c| std::fs::read_to_string(format!("{}/status.json", c.state_dir)).map_err(|e| e.to_string()))
}

/// `status.json` as a value, with `attention` read from `attention.json` as it is now (what needs a
/// person), and when that file was written: for the MCP `status` tool.
pub fn status_value(config: &str) -> Result<serde_json::Value, String> {
    status_value_in(config, &crate::attention::record_dir())
}

/// `status_value` that finds the supervisor's record in `record_dir`. A config that does not load is
/// part of the answer (`config_error`), not the end of it, when the state can be found without it.
fn status_value_in(config: &str, record_dir: &std::path::Path) -> Result<serde_json::Value, String> {
    let r = reading(config, record_dir);
    let Some(dir) = &r.state_dir else { return Err(format!("{}: {}", r.config_error.unwrap_or_default(), r.unmatched.unwrap_or_default())) };
    let start_failure = super::fatal::say_for(record_dir, Some(dir));
    let text = std::fs::read_to_string(format!("{dir}/status.json")).map_err(|e| format!("{e}{}", start_failure.as_ref().map(|s| format!(": {s}")).unwrap_or_default()))?;
    let mut v: serde_json::Value = serde_json::from_str(&text).map_err(|e| format!("status.json: {e}"))?;
    if let Some(s) = start_failure {
        v["start_failure"] = serde_json::Value::from(s);
    }
    let (entries, written) = crate::attention::load(dir);
    v["attention"] = serde_json::Value::Array(crate::attention::rows(&entries));
    v["attention_written"] = if written > 0 { serde_json::Value::from(fmt_iso(written)) } else { serde_json::Value::Null };
    if let Some(line) = r.config_line() {
        v["config_error"] = serde_json::Value::from(line);
    }
    Ok(v)
}

pub fn status(a: &crate::cli::Conf, needs: crate::config::Needs) -> i32 {
    match status_text(&a.path(needs)) {
        Ok(s) => {
            println!("{s}");
            0
        }
        Err(e) => {
            eprintln!("{e}");
            1
        }
    }
}

/// `ci-pool` with no arguments.
pub fn glance(a: &crate::cli::Conf, needs: crate::config::Needs) -> i32 {
    print!("{}", glance_text(&a.path(needs), &crate::attention::record_dir(), now()));
    0
}

/// What `glance` prints. What needs a person comes first, before what the pool reports of itself; a
/// config that does not load is said right after it (unless the pool says it itself by now), and
/// the pool is still read from the files the supervisor's record names.
pub(super) fn glance_text(path: &str, record_dir: &std::path::Path, at: u64) -> String {
    let r = reading(path, record_dir);
    let status = r.state_dir.as_ref().and_then(|d| std::fs::read(format!("{d}/status.json")).ok()).and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok());
    let mut out = String::new();
    // A start that fails, again and again, leaves no status to read: its last words come first.
    if let Some(line) = super::fatal::say_for(record_dir, r.state_dir.as_deref()) {
        out.push_str(&format!("{line}\n  see: ci-pool doctor\n"));
    }
    let mut says_it = false;
    if let Some(d) = &r.state_dir {
        let (entries, written) = crate::attention::load(d);
        says_it = entries.iter().any(|e| e.key == "reload:file");
        for line in crate::attention::lines(&entries, written, at) {
            out.push_str(&format!("{line}\n"));
        }
    }
    if let Some(line) = r.config_line().filter(|_| !says_it) {
        out.push_str(&format!("{line}\n"));
        if let Some(why) = &r.unmatched {
            out.push_str(&format!("  {why}\n"));
        }
    }
    out.push_str(&crate::health::glance_with(status.as_ref(), at, super::fatal::reason_for(record_dir, r.state_dir.as_deref()).as_deref()));
    // What the launcher waits for or cannot do is not in the supervisor's status: it is said beside it.
    if let Some(d) = &r.state_dir {
        if let Some((v, jobs)) = crate::update::handover(d) {
            out.push_str(&format!("{}\n", crate::update::layout::handover_text(&v, jobs)));
        }
        if let Some(why) = crate::update::blocked(d) {
            out.push_str(&format!("the supervisor cannot start: {why}\n"));
        }
    }
    out
}

pub fn health_verdict(v: &serde_json::Value, at: u64, max_age: u64, max_queue: u64) -> Result<String, String> {
    let ts = v["ts"].as_str().and_then(parse_iso).ok_or_else(|| "status.json has no readable ts".to_string())?;
    let age = at.saturating_sub(ts);
    if age > max_age {
        return Err(format!("status is {age}s old, supervisor not running"));
    }
    let mut bad: Vec<String> = Vec::new();
    if !v["guest_ok"].as_bool().unwrap_or(true) {
        bad.push(format!("guest not synced: {}", v["guest_msg"].as_str().unwrap_or("")));
    }
    if v["runner_outdated"].as_bool().unwrap_or(false) {
        bad.push("runner package outdated".into());
    }
    let blocked = v["blocked"].as_array().map(|a| a.len()).unwrap_or(0);
    if blocked > 0 {
        bad.push(format!("{blocked} blocked keys"));
    }
    if let Some(e) = v["errors"].as_object().filter(|e| !e.is_empty()) {
        bad.push(format!("poll errors: {}", e.keys().cloned().collect::<Vec<_>>().join(",")));
    }
    let queue = v["queue"].as_array().map(|q| q.len()).unwrap_or(0);
    let oldest = v["queue"].as_array().into_iter().flatten().filter_map(|q| q["age"].as_u64()).max().unwrap_or(0) + age;
    if queue > 0 && oldest > max_queue {
        bad.push(format!("oldest queued job has waited {oldest}s"));
    }
    if !bad.is_empty() {
        return Err(bad.join("; "));
    }
    let jobs = v["jobs"].as_array().map(|j| j.len()).unwrap_or(0);
    let note = if v["paused"].as_bool().unwrap_or(false) { " paused" } else if v["drain"].as_bool().unwrap_or(false) { " draining" } else { "" };
    Ok(format!("jobs={jobs} queue={queue} oldest_queue={oldest}s status_age={age}s{note}"))
}

pub fn health(a: &crate::cmd::supervisor::Health, needs: crate::config::Needs) -> i32 {
    let path = &a.conf.path(needs);
    let verdict = load_cfg(path)
        .and_then(|c| std::fs::read_to_string(format!("{}/status.json", c.state_dir)).map_err(|e| e.to_string()))
        .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).map_err(|e| e.to_string()))
        .and_then(|v| health_verdict(&v, now(), a.max_age, a.max_queue_secs));
    match verdict {
        Ok(s) => {
            println!("OK {s}");
            0
        }
        Err(e) => {
            println!("FAIL {e}");
            1
        }
    }
}

/// A pool that runs while its config file was edited into one that does not load: the program's
/// directory with the supervisor's record, a config with a misspelled key, and the state directory
/// with a status, and one entry that needs a person. `(program dir, config path, state dir)`.
#[cfg(test)]
pub(super) fn install_with_a_broken_config(tag: &str) -> (std::path::PathBuf, String, String) {
    let program = std::env::temp_dir().join(format!("cipool-broken-{tag}-{}-{}", std::process::id(), crate::util::now_ms()));
    let state = program.join("elsewhere").join("state");
    std::fs::create_dir_all(&state).unwrap();
    let config = program.join("ci-pool.toml").to_string_lossy().replace('\\', "/");
    crate::util::write_atomic(&config, b"owners = [\"me\"]\nownres = 1\n").unwrap();
    let state_dir = state.to_string_lossy().replace('\\', "/");
    crate::attention::write_record(&program, &config, &state_dir, 7, now()).unwrap();
    crate::util::write_atomic(state.join("status.json"), serde_json::json!({"ts": fmt_iso(now()), "paused": false, "drain": false, "guest_ok": true, "jobs": [], "queue": [], "blocked": [], "errors": {}}).to_string().as_bytes()).unwrap();
    let e = crate::attention::Entry { key: "github:token".into(), since: now() - 120, message: "GitHub refuses the token the pool uses (401)".into(), fix: "run: gh auth login".into() };
    crate::attention::save(&state_dir, &[e], now()).unwrap();
    (program, config, state_dir)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn the_overview_of_a_running_pool_whose_config_does_not_load_says_what_needs_a_person_first_and_that_the_config_does_not_load() {
        let (program, config, _) = install_with_a_broken_config("glance");
        let text = glance_text(&config, &program, now());
        // Before: the config did not load, so no state directory was known: "not running here", and nothing needing a person was said.
        let at = |what: &str| text.find(what).unwrap_or_else(|| panic!("{what:?} is not in:\n{text}"));
        assert!(at("needs a person: GitHub refuses the token") < at("the config file does not load: the pool runs with the last one that did"), "{text}");
        assert!(at("`ownres`: unknown key") < at("ci-pool: running"), "the validator's words, then the pool as it is: {text}");
        assert!(!text.contains("not running here"), "{text}");
        // The record names another file: what could not be matched, and how to name it.
        let other = program.join("other.toml").to_string_lossy().replace('\\', "/");
        std::fs::write(&other, "ownres = 1\n").unwrap();
        let text = glance_text(&other, &program, now());
        assert!(text.contains("config: ") && text.contains("started with the config") && text.contains("--config ") && text.contains("not running here"), "{text}");
        assert!(!text.contains("needs a person"), "another file's pool is not read: {text}");
        let _ = std::fs::remove_dir_all(&program);
    }

    #[test]
    fn the_status_tool_of_a_running_pool_whose_config_does_not_load_answers_with_what_needs_a_person_and_why_the_config_fails() {
        let (program, config, _) = install_with_a_broken_config("mcp");
        let v = status_value_in(&config, &program).unwrap();
        assert_eq!(v["attention"][0]["key"].as_str(), Some("github:token"));
        let e = v["config_error"].as_str().unwrap();
        assert!(e.starts_with("the config file does not load: the pool runs with the last one that did: ") && e.contains("`ownres`: unknown key"), "{e}");
        assert_eq!(v["guest_ok"].as_bool(), Some(true), "and the status as before");
        let other = program.join("other.toml").to_string_lossy().replace('\\', "/");
        std::fs::write(&other, "ownres = 1\n").unwrap();
        let why = status_value_in(&other, &program).unwrap_err();
        assert!(why.contains("`ownres`: unknown key") && why.contains("--config "), "{why}");
        let _ = std::fs::remove_dir_all(&program);
    }

    #[test]
    fn the_last_start_that_failed_comes_first_in_the_overview_until_a_status_is_written_after_it() {
        let (program, config, state) = install_with_a_broken_config("fatal");
        super::super::fatal::append(&program, "ci-pool.toml: line 2: unknown key `ownres`", now() + 30).unwrap();
        let text = glance_text(&config, &program, now());
        assert!(text.starts_with("the supervisor does not start: ci-pool.toml: line 2: unknown key `ownres` (since "), "{text}");
        std::fs::write(format!("{state}/status.json"), json!({"ts": fmt_iso(now() + 60), "jobs": [], "queue": []}).to_string()).unwrap();
        assert!(!glance_text(&config, &program, now()).contains("does not start"), "a supervisor that wrote a status since started");
        let _ = std::fs::remove_dir_all(&program);
    }

    fn status(ts: u64) -> serde_json::Value {
        json!({"ts": fmt_iso(ts), "guest_ok": true, "paused": false, "drain": false, "runner_outdated": false, "blocked": [], "errors": {}, "jobs": [1, 2], "queue": [{"age": 30}, {"age": 90}]})
    }

    #[test]
    fn the_short_status_still_says_the_pool_runs_what_it_has_and_what_failed() {
        let dir = std::env::temp_dir().join(format!("cipool-status-short-{}-{}", std::process::id(), crate::util::now_ms()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut cfg = crate::config::parse(crate::config::SAMPLE).unwrap();
        cfg.state_dir = dir.to_string_lossy().into_owned();
        let mut pool = Pool::new(cfg, dir.join("ci-pool.toml").to_string_lossy().into_owned(), Arc::new(Gh::for_program("t".into(), "gh")));
        install_hook();
        pool.guest.ok = true;
        pool.guard(Concern::Status, |_| panic!("a field nobody expected"));
        // Before: when the status could not be written nothing was, and `status.json` grew old: the pool read as gone.
        let v = pool.write_minimal_status();
        let on_disk: serde_json::Value = serde_json::from_slice(&std::fs::read(dir.join("status.json")).unwrap()).unwrap();
        assert_eq!(v, on_disk);
        assert_eq!((on_disk["short"].as_bool(), on_disk["parts"][0]["part"].as_str(), on_disk["parts"][0]["last"].as_str()), (Some(true), Some("status"), Some("a field nobody expected")));
        let ok = health_verdict(&on_disk, now(), 120, 7200).unwrap();
        assert!(ok.contains("jobs=0"), "the health check reads it: {ok}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn healthy_status_passes() {
        let r = health_verdict(&status(1_800_000_000), 1_800_000_010, 120, 7200).unwrap();
        assert!(r.contains("jobs=2") && r.contains("queue=2") && r.contains("oldest_queue=100s"), "{r}");
    }

    #[test]
    fn stale_status_fails() {
        let e = health_verdict(&status(1_800_000_000), 1_800_000_500, 120, 7200).unwrap_err();
        assert!(e.contains("500s old"), "{e}");
    }

    #[test]
    fn every_bad_signal_is_reported() {
        let mut v = status(1_800_000_000);
        v["guest_ok"] = json!(false);
        v["guest_msg"] = json!("proto mismatch");
        v["runner_outdated"] = json!(true);
        v["blocked"] = json!([{"repo": "o/a"}]);
        v["errors"] = json!({"o/b": "boom"});
        v["queue"] = json!([{"age": 9000}]);
        let e = health_verdict(&v, 1_800_000_000, 120, 7200).unwrap_err();
        for needle in ["proto mismatch", "runner package outdated", "1 blocked keys", "poll errors: o/b", "waited 9000s"] {
            assert!(e.contains(needle), "{needle} missing in {e}");
        }
    }

    #[test]
    fn missing_timestamp_fails_and_paused_is_only_a_note() {
        assert!(health_verdict(&json!({}), 1, 120, 7200).is_err());
        let mut v = status(1_800_000_000);
        v["paused"] = json!(true);
        assert!(health_verdict(&v, 1_800_000_000, 120, 7200).unwrap().ends_with("paused"));
    }

    #[test]
    fn failed_full_and_short_writes_do_not_count_towards_promotion() {
        let (mut pool, dir) = test_pool("status-unwritable");
        let path = dir.join("status.json");
        std::fs::create_dir(&path).unwrap();
        pool.write_status();
        pool.write_minimal_status();
        std::fs::remove_dir(&path).unwrap();
        pool.write_minimal_status();
        let first: serde_json::Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        pool.write_status();
        let second: serde_json::Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        std::fs::remove_dir_all(dir).unwrap();
        assert_eq!((first["writes"].as_u64(), second["writes"].as_u64()), (Some(1), Some(2)));
        assert_eq!(first["started"], second["started"]);
        assert!(doctor::fault_findings(&first).iter().any(|(_, _, what, _)| what.contains("status.json")), "{}", first["parts"]);
    }

    #[test]
    fn short_status_keeps_the_compaction_closure_when_full_reporting_fails() {
        contain::install_hook();
        let (mut pool, dir) = test_pool("status-compact");
        pool.guest.ok = false;
        pool.reclaim.closed = wsl::DistroHold::restored(wsl::DistroClosed::Compacting, 3600, mono());
        pool.guard(Concern::Status, |_| panic!("full report failed"));
        pool.report();
        let short: serde_json::Value = serde_json::from_slice(&std::fs::read(dir.join("status.json")).unwrap()).unwrap();
        std::fs::remove_dir_all(dir).unwrap();
        assert_eq!((short["short"].as_bool(), short["guest_ok"].as_bool()), (Some(true), Some(false)));
        assert_eq!(short["distro_closed"]["why"], wsl::DistroClosed::Compacting.words());
        assert!(short["distro_closed"]["for_secs"].as_u64().unwrap() >= 3600);
    }

    #[test]
    fn status_write_failures_reach_attention_even_while_status_is_unwritable() {
        let (mut pool, dir) = test_pool("status-attention");
        std::fs::create_dir(dir.join("status.json")).unwrap();
        for _ in 0..contain::ATTENTION_STREAK {
            pool.report();
        }
        let entries = crate::attention::load(&pool.cfg.state_dir).0;
        assert!(entries.iter().any(|e| e.message.contains("status.json")));
        std::fs::remove_dir(dir.join("status.json")).unwrap();
        pool.report();
        let recovered = crate::attention::load(&pool.cfg.state_dir).0;
        assert!(!recovered.iter().any(|e| e.message.contains("status.json")));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn every_status_writer_gets_its_identity_from_one_function_and_writes_count_up() {
        let (mut pool, dir) = test_pool("status-writes");
        let (a, b) = (pool.write_status(), pool.write_minimal_status());
        std::fs::remove_dir_all(dir).unwrap();
        for k in ["version", "pid", "started", "writes"] {
            assert!(a.get(k).is_some(), "{k}");
        }
        assert_eq!(a["pid"].as_u64(), Some(u64::from(std::process::id())));
        assert!(b["writes"].as_u64() > a["writes"].as_u64());
    }

    #[test]
    fn the_minimal_status_carries_the_identity_too() {
        let (mut p, dir) = crate::supervisor::test_pool("status-identity");
        let v = p.write_minimal_status();
        for k in ["version", "pid", "started", "writes"] {
            assert!(v.get(k).is_some(), "{k}");
        }
        let full = p.write_status();
        assert!(full.get("version").is_some() || std::fs::read_to_string(p.state_file("status.json")).unwrap().contains("\"writes\""));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
