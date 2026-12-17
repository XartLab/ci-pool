use super::*;

/// What the queue loop is given of the config: `file` is the config file it came from, which the
/// loop records with the accounts it serves, so that a command can tell whose state directory it
/// found.
pub(super) fn queue_config(cfg: &Config, file: &str) -> merge_queue::Config {
    merge_queue::Config { file: merge_queue::keep::absolute(file), ..cfg.merge_queue() }
}

impl Pool {
    /// The `[queue]` settings the merge queue works with: what its loop took at its last pass, not
    /// what the config file says at this moment (a reload reaches the loop at its next pass).
    pub(super) fn queue_running(&self) -> queue_settings::Settings {
        self.queue_live.as_ref().map(|l| l.running().queue).unwrap_or_else(|| self.cfg.queue.clone())
    }

    /// Hand the config just reloaded to the queue loop: it works with it from its next pass, every
    /// `[queue]` key and the owners, not freezes and schedules alone. One that does not pass the
    /// queue's own check is refused and the loop goes on with the one it has.
    pub(super) fn hand_queue_config(&mut self) {
        let Some(live) = &self.queue_live else { return self.start_queue_now() };
        match live.offer(queue_config(&self.cfg, &self.conf.path)) {
            Ok(true) => log!("merge queue: the reloaded config reaches the queue at its next pass"),
            Ok(false) => {}
            Err(e) => log!("merge queue: the reloaded config is refused, the queue goes on with the one it has: {e}"),
        }
    }

    /// The queue loop was not started (the config could not be checked): try again with the config
    /// just reloaded, and start it when it is usable now. The reason it is not running is kept for
    /// status and `doctor` until it is.
    fn start_queue_now(&mut self) {
        let Some(start) = self.queue_start.as_mut() else { return };
        match start(&queue_config(&self.cfg, &self.conf.path)) {
            Ok(live) => {
                log!("merge queue: the reloaded config can be used: the queue loop is started");
                self.queue_live = Some(live);
                self.queue_not_started = None;
            }
            Err(e) => {
                if self.queue_not_started.as_deref() != Some(e.as_str()) {
                    log!("merge queue: not started, the reloaded config still cannot be used: {e}");
                }
                self.queue_not_started = Some(e);
            }
        }
    }

    /// What status says of the queue: whether its loop runs (not what the file asks for), and
    /// the facts of its config.
    pub(super) fn queue_status(&self) -> (bool, serde_json::Value) {
        let running = self.queue_running();
        let on = running.enabled && self.queue_live.is_some();
        (on, serde_json::json!({"enabled": running.enabled, "running": self.queue_live.is_some(), "not_started": self.queue_not_started, "signature": merge_queue::settings_signature(&running), "drift": self.queue_drift()}))
    }

    /// What differs between the queue and the file, in words: a config handed over that the loop
    /// has not taken yet, or one it refused.
    pub(super) fn queue_drift(&self) -> Option<String> {
        let live = self.queue_live.as_ref()?;
        live.refused().map(|e| format!("a reloaded config was refused and the queue runs with the previous one: {e}")).or_else(|| live.pending().then(|| "a reloaded config reaches the queue at its next pass".to_string()))
    }
}

/// `ci-pool queue [--once] [--write] [--config FILE]`: the merge queue on its own. Without
/// --write it changes nothing on GitHub and says what it would do.
pub fn queue(a: &crate::cmd::supervisor::Queue, needs: crate::config::Needs) -> i32 {
    if let Some(crate::cmd::supervisor::QueueSub::Hold(h)) = &a.sub {
        return crate::cmd::holds::run(h);
    }
    let path = a.conf.path(needs);
    if let Some(v) = &a.advise {
        let i = merge_queue::core::sizing::Inputs { ci_minutes: v[0], pass_rate: v[1], merges_per_hour: v[2], usage_pct: v[3] };
        println!("{}", merge_queue::core::sizing::describe(&i, &merge_queue::core::sizing::advise(&i)));
        return 0;
    }
    if a.stats {
        return match queue_stats(&path, a.days) {
            Ok((s, bad)) => {
                if a.json {
                    println!("{}", serde_json::to_string_pretty(&s).unwrap_or_default());
                } else {
                    print!("{}", merge_queue::stats::render(&s));
                }
                if bad > 0 {
                    eprintln!("queue: {bad} line(s) of the event log could not be read and were left out");
                }
                if s.commands.unreadable_lines > 0 {
                    eprintln!("queue: {} line(s) of the command log could not be read and were left out", s.commands.unreadable_lines);
                }
                0
            }
            Err(e) => {
                eprintln!("queue: {e}");
                2
            }
        };
    }
    let program = crate::config::gh_of(&path);
    let step = gh::token(&program).and_then(|t| load_full(&path, &Gh::for_program(t.clone(), &program)).map(|(c, _)| (c, t))).and_then(|(c, t)| merge_queue::check(queue_config(&c, &path)).map(|q| (c.state_dir.clone(), q, t)));
    match step {
        Ok((state, q, token)) => {
            // The queue keeps its memory in files that one writer owns: the supervisor holds this
            // lock for as long as it runs, so a second writer on the same state directory is refused.
            // A dry run writes nothing, not even the directory.
            let _lock = if a.write {
                let _ = std::fs::create_dir_all(&q.state_dir);
                match super::run::take_lock(&state) {
                    super::run::Lock::Taken(f) => Some(f),
                    held => {
                        let e = match held { super::run::Lock::Failed(m) => m, _ => "the lock is held".to_string() };
                        eprintln!("queue: not started, {e}: the supervisor (or another `queue --write`) already writes with the state directory {state}. Stop it first, or run without --write to see what the queue would do.");
                        return 4;
                    }
                }
            } else {
                None
            };
            merge_queue::run(&q, &token, a.write, a.once);
            0
        }
        Err(e) => {
            eprintln!("queue: {e}");
            2
        }
    }
}

/// The queue's numbers of the last `days` days from its event logs: reads files on this machine,
/// asks GitHub nothing.
pub fn queue_stats(path: &str, days: u64) -> Result<(merge_queue::stats::Stats, usize), String> {
    let cfg = load_cfg(path)?;
    merge_queue::stats(&format!("{}/queue", cfg.state_dir), days, crate::util::now())
}

/// What `queue --once` would do right now, per queue, without doing it and without printing.
pub fn queue_plan(path: &str) -> Result<Vec<merge_queue::Planned>, String> {
    let program = crate::config::gh_of(path);
    let token = gh::token(&program)?;
    let (cfg, _) = load_full(path, &Gh::for_program(token.clone(), &program))?;
    merge_queue::plan(&merge_queue::check(queue_config(&cfg, path))?, &token)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pool_in(dir: &std::path::Path) -> Pool {
        let text = crate::config::SAMPLE.replace("[env]", "[queue]\nenabled = true\nbatch_max = 4\n[env]");
        let mut cfg = crate::config::parse(&text).unwrap();
        cfg.state_dir = dir.to_string_lossy().replace('\\', "/");
        Pool::new(cfg, dir.join("ci-pool.toml").to_string_lossy().into_owned(), Arc::new(Gh::for_program("t".into(), "")))
    }

    #[test]
    fn a_reloaded_config_reaches_the_queue_at_its_next_pass_and_status_says_what_it_runs_with() {
        let dir = std::env::temp_dir().join(format!("cp-queue-live-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut pool = pool_in(&dir);
        let live = merge_queue::Live::supervised(queue_config(&pool.cfg, &pool.conf.path));
        pool.queue_live = Some(live.clone());
        live.take_for_tests();
        assert_eq!((pool.queue_running().batch_max, pool.queue_drift()), (4, None));
        // The reload swaps the pool's config; the queue loop takes it at its next pass, not before.
        pool.cfg.queue.batch_max = 9;
        pool.cfg.queue.freeze.push(queue_settings::Freeze { reason: Some("audit".into()), ..Default::default() });
        pool.hand_queue_config();
        assert_eq!(pool.queue_running().batch_max, 4, "status and doctor say what the queue runs with, not what the file says");
        assert!(pool.queue_drift().unwrap().contains("next pass"));
        let at = crate::util::now();
        let q = format!("{}/queue", pool.cfg.state_dir);
        assert_eq!(super::holds::summary(&pool.queue_running(), &q, at)["freezes"].as_array().map(Vec::len), Some(0));
        live.take_for_tests();
        assert_eq!(pool.queue_running().batch_max, 9);
        assert!(pool.queue_drift().is_none());
        assert_eq!(super::holds::summary(&pool.queue_running(), &q, at)["freezes"].as_array().map(Vec::len), Some(1), "the freeze of the reloaded file is in force");
        // A config the queue's own check refuses is not handed over: it goes on with the one it has, and says so.
        pool.cfg.queue.batch_max = 0;
        pool.hand_queue_config();
        assert_eq!(pool.queue_running().batch_max, 9);
        assert!(pool.queue_drift().unwrap().contains("refused") && pool.queue_drift().unwrap().contains("batch_max"), "{:?}", pool.queue_drift());
        pool.cfg.queue.batch_max = 5;
        pool.hand_queue_config();
        assert!(pool.queue_drift().unwrap().contains("next pass"), "a good config after a refused one is taken again");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_start_that_failed_is_made_again_when_a_reload_makes_the_config_usable_and_status_tells_the_truth() {
        let dir = std::env::temp_dir().join(format!("cp-queue-restart-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut pool = pool_in(&dir);
        // The config had a mistake when the supervisor started: the loop was not started, and it is enabled.
        pool.cfg.queue.batch_max = 0;
        let starts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = starts.clone();
        pool.queue_start = Some(Box::new(move |qc| {
            let q = merge_queue::check(qc.clone())?;
            counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(merge_queue::Live::supervised(q))
        }));
        pool.hand_queue_config();
        assert!(pool.queue_live.is_none() && starts.load(std::sync::atomic::Ordering::SeqCst) == 0);
        let (on, c) = pool.queue_status();
        assert!(!on, "the file says enabled, the loop is not running: status must not say it is on");
        assert_eq!((c["enabled"].as_bool(), c["running"].as_bool()), (Some(true), Some(false)));
        assert!(c["not_started"].as_str().unwrap().contains("batch_max"), "{c}");
        // Still bad on the next reload: still not running, the reason kept.
        pool.hand_queue_config();
        assert!(pool.queue_live.is_none());
        // A reload that is usable starts it, once.
        pool.cfg.queue.batch_max = 4;
        pool.hand_queue_config();
        assert!(pool.queue_live.is_some() && starts.load(std::sync::atomic::Ordering::SeqCst) == 1);
        pool.queue_live.as_ref().unwrap().take_for_tests();
        let (on, c) = pool.queue_status();
        assert!(on && c["running"] == true && c["not_started"].is_null(), "{c}");
        // Once running it is handed configs as before and not started again.
        pool.cfg.queue.batch_max = 6;
        pool.hand_queue_config();
        assert_eq!(starts.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert!(pool.queue_drift().unwrap().contains("next pass"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_second_writer_on_the_same_state_directory_is_refused_while_the_first_lives() {
        let d = format!("{}/queue-lock-test-{}", std::env::temp_dir().display(), std::process::id());
        std::fs::create_dir_all(&d).unwrap();
        let first = super::super::run::take_lock(&d);
        assert!(matches!(first, super::super::run::Lock::Taken(_)));
        assert!(matches!(super::super::run::take_lock(&d), super::super::run::Lock::Held), "the lock the supervisor holds is the one `queue --write` takes");
        drop(first);
        assert!(matches!(super::super::run::take_lock(&d), super::super::run::Lock::Taken(_)), "free again when the holder ends");
        let _ = std::fs::remove_dir_all(&d);
    }
}
