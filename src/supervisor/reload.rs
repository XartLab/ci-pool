use super::*;
use crate::discover::{Found, Kept, Memo, MEMO_REPOS};
use std::sync::mpsc::TryRecvError;

pub(super) const DISCOVER_SECS: u64 = 600;
/// After a look that failed or was cut, and between two tries of a config file that did not load.
const RETRY_SECS: u64 = 60;
/// A reload (the file, or a look of the accounts) that failed this many times in a row is no more a
/// matter of a file saved half way: a person is told (`attention.json`), with the validator's words.
pub(super) const RELOAD_ATTENTION_FAILS: u32 = 3;

/// A reload that keeps failing while the previous config stays in force.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct Failing {
    /// Failures in a row.
    pub(super) count: u32,
    /// Since when (seconds since 1970).
    pub(super) since: u64,
    /// The last failure in words: for a config file, the validator's, with key and line.
    pub(super) last: String,
    /// A file that did not load is read again at this time (monotonic seconds), changed or not:
    /// it may have failed on a file another program held for the moment.
    pub(super) retry_at: u64,
}

impl Failing {
    /// One more failure. True when it is worth a line in the log: the first, a new message, and
    /// every tenth.
    pub(super) fn bump(slot: &mut Option<Failing>, last: String, wall: u64, retry_at: u64) -> bool {
        match slot {
            Some(f) => {
                f.count += 1;
                let new = f.last != last;
                f.last = last;
                f.retry_at = retry_at;
                new || f.count % 10 == 0
            }
            None => {
                *slot = Some(Failing { count: 1, since: wall, last, retry_at });
                true
            }
        }
    }
}

/// Whether the config file is read now: it changed, or it failed to load and its time to be tried
/// again has come.
pub(super) fn reread_due(changed: bool, failing: Option<&Failing>, at_mono: u64) -> bool {
    changed || failing.is_some_and(|f| at_mono >= f.retry_at)
}

/// The state lock, the distro claim and the inventory belong to the same supervisor run.
fn reload_config<'a>(path: &str, found: Option<&Found>, current: &Config, jobs: impl Iterator<Item = &'a Job>) -> Result<(Config, String), String> {
    let (next, text) = load_with(path, found)?;
    if next.wsl.distro != current.wsl.distro || next.state_dir != current.state_dir {
        return Err("restart the supervisor to change the distro or state directory".into());
    }
    for j in jobs {
        let class = sched::pick_class(&next, &j.repo, &j.job_labels);
        if current.class[j.class].windows != next.class[class].windows {
            return Err(format!("cannot change the platform of running job {} until it ends", j.name));
        }
    }
    Ok((next, text))
}

impl Pool {
    /// Pick up a changed config file at once (no network), and every DISCOVER_SECS look again
    /// for repositories that started (or stopped) naming the pool in their workflows. Nobody
    /// registers them, so looking is the only way to learn of one.
    ///
    /// The look runs on a thread of its own and hands over a finished answer: this loop never
    /// waits for GitHub here. Only a complete answer is applied; one that failed or did not reach
    /// the end of a list changes nothing (what was served stays served), and the next look is a
    /// whole one. Nothing is taken away on anything but such an answer: editing the accounts
    /// keeps serving what was found for those still named (see `reread`).
    pub(super) fn maybe_reload(&mut self) {
        self.finish_look();
        self.reread();
        if self.cfg.owners.is_empty() {
            self.conf.looked = true;
        } else if self.look_due() {
            self.start_look();
        }
    }

    /// A look is due: none is on its way, and none has been made yet or the last was a while ago.
    fn look_due(&self) -> bool {
        self.conf.look.is_none() && (self.conf.last_discover == 0 || mono() >= self.conf.last_discover + DISCOVER_SECS)
    }

    /// Picks up a changed config file at once (no network). When the accounts it names changed,
    /// what the last whole look found stays served for the accounts that are still named (the
    /// ones taken out of the file lose theirs at once), nothing is swept until a look of the
    /// accounts as they are now has ended whole (`looked` is false until then), and that look is
    /// due now.
    fn reread(&mut self) {
        let m = std::fs::metadata(&self.conf.path).and_then(|m| m.modified()).ok();
        if !reread_due(m != self.conf.mtime, self.conf.file_fail.as_ref(), mono()) {
            return;
        }
        self.conf.mtime = m;
        let asked = self.conf.accounts_in_file();
        let found = asked.as_ref().and_then(|a| self.conf.found_for(a));
        match reload_config(&self.conf.path, found.as_ref(), &self.cfg, self.jobs.values()) {
            Ok((c, text)) => {
                if self.conf.file_fail.take().is_some() {
                    log!("config reload: the file loads again");
                }
                let (before, after) = ((self.cfg.owners.clone(), self.cfg.wsl.scale_set.clone()), (c.owners.clone(), c.wsl.scale_set.clone()));
                self.apply(c, text, "reloaded");
                if before != after {
                    self.conf.rebase(after, found);
                    self.save_found();
                }
            }
            Err(e) => {
                if Failing::bump(&mut self.conf.file_fail, e.clone(), now(), mono() + RETRY_SECS) {
                    log!("config reload failed, keeping previous (read again every {RETRY_SECS}s): {e}");
                }
            }
        }
    }

    /// Keeps what was found in the state directory, for a restart.
    fn save_found(&self) {
        let Some((asked, found)) = &self.conf.found else { return };
        let kept = Kept { owners: asked.0.clone(), pool: asked.1.clone(), at: self.conf.found_at, found: found.clone() };
        if let Err(e) = kept.save(&self.cfg.state_dir) {
            log!("what discovery found is not kept for a restart: {e}");
        }
    }

    /// The answer of the look, if it has ended.
    fn finish_look(&mut self) {
        let Some(run) = &self.conf.look else { return };
        let r = match run.rx.try_recv() {
            Err(TryRecvError::Empty) => return,
            Err(TryRecvError::Disconnected) => Err("the look ended without an answer".to_string()),
            Ok(r) => r,
        };
        let Some(run) = self.conf.look.take() else { return };
        match judge(&r, &run.asked, &(self.cfg.owners.clone(), self.cfg.wsl.scale_set.clone())) {
            Verdict::Keep(why) => {
                log!("discovery failed, keeping previous (looking again in {RETRY_SECS}s): {why}");
                Failing::bump(&mut self.conf.look_fail, why, now(), 0);
                self.conf.last_discover = (mono() + RETRY_SECS).saturating_sub(DISCOVER_SECS).max(1);
            }
            Verdict::Drop => {
                log!("discovery: the accounts changed while it looked, its answer is dropped and it looks again");
                self.conf.last_discover = 0;
            }
            Verdict::Apply => {
                let Ok(found) = r else { return };
                match reload_config(&self.conf.path, Some(&found), &self.cfg, self.jobs.values()) {
                    Ok((c, text)) => {
                        self.conf.found = Some((run.asked, found));
                        self.conf.found_at = now();
                        self.conf.looked = true;
                        self.save_found();
                        self.conf.look_fail = None;
                        if text != self.conf.text {
                            self.apply(c, text, "refreshed by discovery");
                        }
                    }
                    Err(e) => {
                        log!("config discovery failed, keeping previous: {e}");
                        Failing::bump(&mut self.conf.look_fail, e, now(), 0);
                    }
                }
            }
        }
    }

    fn start_look(&mut self) {
        let (cfg, gh, memo) = (self.cfg.clone(), self.gh.clone(), self.conf.memo.clone());
        let asked = (cfg.owners.clone(), cfg.wsl.scale_set.clone());
        let (tx, rx) = mpsc::channel();
        self.conf.last_discover = mono().max(1);
        let spawned = thread::Builder::new().name("discovery".into()).spawn(move || {
            let _bg = gh::background();
            let mut memo = memo.lock().unwrap_or_else(|e| e.into_inner());
            let r = catch_unwind(AssertUnwindSafe(|| crate::discover::net::find(&cfg, &gh, &mut memo))).unwrap_or_else(|_| Err("the look panicked".to_string()));
            let _ = tx.send(r);
        });
        match spawned {
            Ok(_) => self.conf.look = Some(Look { rx, asked }),
            Err(e) => log!("discovery: no thread to look on, keeping previous: {e}"),
        }
    }

    fn apply(&mut self, c: Config, text: String, why: &str) {
        let (was, now) = (self.cfg.repos.len() + self.cfg.orgs.len(), c.repos.len() + c.orgs.len());
        log!("config {why}: serving {} repositories and {} organizations (was {was} entries, now {now})", c.repos.len(), c.orgs.len());
        self.listen.allow_forks.store(c.allow_forks, Ordering::Relaxed);
        let at = crate::util::now();
        if let Some(e) = crate::flaky::events::settings_event(&self.cfg.tests, &c.tests, at) {
            if let Err(err) = crate::flaky::events::record(&c.tests, &c.state_dir, &[e], at) {
                log!("tests: could not record the settings change: {err}");
                self.ledger.edit(|l| l.fault("(pool)", "event-log", &err, at));
            }
        }
        self.cfg = c;
        self.conf.text = text;
        // The merge queue works with what was reloaded from its next pass (and starts, when its
        // config could not be used until now).
        self.hand_queue_config();
        for j in self.jobs.values_mut() {
            j.class = sched::pick_class(&self.cfg, &j.repo, &j.job_labels);
        }
        self.guest.ok = false;
        self.guest.retry = 0;
        if self.scale() {
            self.start_listeners();
        }
    }
}

/// What to do with the answer of a look that ended: `asked` is what it looked at, `now` what the
/// config names now.
#[derive(Debug, PartialEq)]
pub(super) enum Verdict {
    Apply,
    /// The accounts or the pool's name changed since it began: its answer is about something else.
    Drop,
    /// It failed, or did not reach the end of a list: nothing in it is used, nothing is removed.
    Keep(String),
}

pub(super) type Asked = (Vec<String>, String);

pub(super) fn judge(r: &Result<Found, String>, asked: &Asked, now: &Asked) -> Verdict {
    match r {
        Err(e) => Verdict::Keep(e.clone()),
        Ok(_) if asked != now => Verdict::Drop,
        Ok(_) => Verdict::Apply,
    }
}

/// A look in progress on its thread.
pub(super) struct Look {
    rx: Receiver<Result<Found, String>>,
    asked: Asked,
}

/// The config file on disk and what the pool last read of it.
pub(super) struct ConfWatch {
    pub(super) path: String,
    /// The config text with discovered repositories written in: what the guest receives.
    pub(super) text: String,
    pub(super) mtime: Option<SystemTime>,
    /// When the last look began (monotonic seconds; 0: none yet).
    last_discover: u64,
    /// A look of the accounts ended whole, once: only then is it known who asks for what.
    pub(super) looked: bool,
    /// What the last whole look found and what it looked at, or what of that still holds for the
    /// accounts as they are now (see `rebase`).
    found: Option<(Asked, Found)>,
    /// When the whole look that found it ended (seconds since 1970; 0: not known).
    pub(super) found_at: u64,
    look: Option<Look>,
    /// Which repositories were pushed to since they were read: kept between looks.
    memo: Arc<Mutex<Memo>>,
    /// The config file does not load: the previous config stays in force.
    pub(super) file_fail: Option<Failing>,
    /// The look of the accounts keeps failing, or its answer cannot be loaded.
    pub(super) look_fail: Option<Failing>,
}

impl ConfWatch {
    pub(super) fn new(path: String) -> ConfWatch {
        let text = std::fs::read_to_string(&path).unwrap_or_default();
        let mtime = std::fs::metadata(&path).and_then(|m| m.modified()).ok();
        ConfWatch { path, text, mtime, last_discover: 0, looked: false, found: None, found_at: 0, look: None, memo: Arc::new(Mutex::new(Memo::new(MEMO_REPOS))), file_fail: None, look_fail: None }
    }

    /// The accounts and pool name the config file names now (`None`: it does not read or parse).
    fn accounts_in_file(&self) -> Option<Asked> {
        let cfg = crate::config::parse(&std::fs::read_to_string(&self.path).ok()?).ok()?;
        Some((cfg.owners, cfg.wsl.scale_set))
    }

    /// What the last whole look found that holds for `asked`, the accounts the file names: all of
    /// it for the accounts it looked at, what belongs to those still named for others, and
    /// nothing when the pool's name changed (the answer is about another name).
    fn found_for(&self, asked: &Asked) -> Option<Found> {
        let (was, f) = self.found.as_ref()?;
        if was.1 != asked.1 {
            return None;
        }
        Some(if was == asked { f.clone() } else { f.for_owners(&asked.0) })
    }

    /// The accounts are now `asked`: what was found stays as what is known of them, though no
    /// look has seen them whole, so nothing may be swept before the next one, which is due now.
    fn rebase(&mut self, asked: Asked, found: Option<Found>) {
        self.found = found.map(|f| (asked, f));
        self.looked = false;
        self.last_discover = 0;
    }

    /// At start: what a whole look found before (`found.json`) holds for the accounts named now
    /// (what belongs to those still named, whatever was named when it was found), and is served
    /// at once. The first look then confirms or corrects it. Returns the config with it in.
    pub(super) fn restore(&mut self, cfg: Config) -> Config {
        if cfg.owners.is_empty() {
            return cfg;
        }
        let kept = match Kept::load(&cfg.state_dir) {
            Ok(Some(k)) => k,
            Ok(None) => return cfg,
            Err(e) => {
                log!("{e}: the first look of the accounts starts from nothing");
                return cfg;
            }
        };
        let asked: Asked = (cfg.owners.clone(), cfg.wsl.scale_set.clone());
        let Some(found) = kept.for_accounts(&asked.0, &asked.1) else { return cfg };
        match reload_config(&self.path, Some(&found), &cfg, std::iter::empty()) {
            Ok((c, text)) => {
                log!("discovery: serving the {} repositories found at {} until the first look ends", found.repos.len(), fmt_iso(kept.at));
                self.text = text;
                self.found = Some((asked, found));
                self.found_at = kept.at;
                c
            }
            Err(e) => {
                log!("what discovery found before is not used: {e}");
                cfg
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_whole_answer_about_the_accounts_now_asked_for_is_applied() {
        let asked: Asked = (vec!["me".into()], "cp".into());
        let found = Found { repos: vec!["me/a".into()], orgs: vec![], public: vec![] };
        assert_eq!(judge(&Ok(found.clone()), &asked, &asked), Verdict::Apply);
        // A list that was cut, or any failure: it is kept as it was (the repositories not in a partial answer are not "gone").
        let cut = Err("the list of repositories: stopped after 2000 pages, the rest of the list is not read: nothing is taken from a list that was not read to its end".to_string());
        assert_eq!(judge(&cut, &asked, &asked), Verdict::Keep(cut.clone().unwrap_err()));
        // The accounts or the pool name changed while it looked.
        assert_eq!(judge(&Ok(found.clone()), &asked, &(vec!["me".into(), "acme".into()], "cp".into())), Verdict::Drop);
        assert_eq!(judge(&Ok(found), &asked, &(vec!["me".into()], "other".into())), Verdict::Drop);
    }

    /// A pool in a state directory of its own, serving the accounts `owners`.
    fn pool_of(tag: &str, owners: &[&str]) -> (Pool, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!("cipool-reload-{tag}-{}-{}", std::process::id(), crate::util::now_ms()));
        std::fs::create_dir_all(&dir).unwrap();
        write_config(&dir, owners);
        let path = dir.join("ci-pool.toml").to_string_lossy().into_owned();
        (Pool::new(load_cfg(&path).unwrap(), path, Arc::new(Gh::for_program("t".into(), "gh"))), dir)
    }

    fn write_config(dir: &std::path::Path, owners: &[&str]) {
        let owners: Vec<String> = owners.iter().map(|o| format!("\"{o}\"")).collect();
        let text = format!("owners = [{}]\n{}", owners.join(", "), crate::config::SAMPLE.replace("state_dir = \"state\"", &format!("state_dir = '{}'", dir.display())));
        std::fs::write(dir.join("ci-pool.toml"), text).unwrap();
    }

    /// The config file was edited (its time is not looked at here).
    fn edited(pool: &mut Pool) {
        pool.conf.mtime = None;
        pool.reread();
    }

    fn accounts(pool: &Pool) -> Asked {
        (pool.cfg.owners.clone(), pool.cfg.wsl.scale_set.clone())
    }

    /// A look on its way that ends with `r`, as one that asked about `asked`.
    fn look_ends(pool: &mut Pool, asked: Asked, r: Result<Found, String>) {
        let (tx, rx) = mpsc::channel();
        tx.send(r).unwrap();
        pool.conf.look = Some(Look { rx, asked });
        pool.finish_look();
    }

    fn found(repos: &[&str], orgs: &[&str]) -> Found {
        Found { repos: repos.iter().map(|r| r.to_string()).collect(), orgs: orgs.iter().map(|o| o.to_string()).collect(), public: vec![] }
    }

    #[test]
    fn review_reload_cannot_lend_a_claim_to_another_distro() {
        let (mut pool, dir) = pool_of("claim", &["me"]);
        pool.guest.owned = Some(wsl::Owner::this(&pool.cfg));
        pool.earlier.mark_first_look_done_with(0);
        let original = pool.cfg.wsl.distro.clone();
        let path = dir.join("ci-pool.toml");
        let text = std::fs::read_to_string(&path).unwrap().replace(&original, "other-distro");
        std::fs::write(path, text).unwrap();
        edited(&mut pool);
        assert_eq!(pool.cfg.wsl.distro, original);
        assert!(pool.conf.file_fail.as_ref().unwrap().last.contains("restart"));
        let asked = accounts(&pool);
        look_ends(&mut pool, asked, Ok(found(&["me/a"], &[])));
        assert_eq!(pool.cfg.wsl.distro, original);
        assert!(pool.conf.look_fail.is_some());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn review_reload_keeps_a_running_distro_job_in_the_restart_count() {
        use crate::prog::{Prog, fake::{Answer, queue, started}};
        let (mut pool, dir) = pool_of("running-side", &[]);
        pool.guest.owned = Some(wsl::Owner::this(&pool.cfg));
        pool.jobs.insert(1, Job::for_test("cp-1", 4_000_001, Arc::new(AtomicBool::new(true))));
        let path = dir.join("ci-pool.toml");
        let text = std::fs::read_to_string(&path).unwrap().replace("mem_mb = 4000", "mem_mb = 4000\nwindows = true");
        std::fs::write(path, text).unwrap();
        edited(&mut pool);
        let marker = wsl::restart_marker(&pool.cfg);
        std::fs::write(&marker, wsl::pending_text(1, "changed")).unwrap();
        let _w = queue(Prog::Wsl, vec![Answer::ok("guest-sessions sessions=0"), Answer::ok("")]);
        pool.restart_if_pending();
        assert_eq!(started(Prog::Wsl), 0);
        assert!(pool.guest.pending_wait.contains("jobs of this supervisor") && std::path::Path::new(&marker).exists());
        pool.jobs.clear();
        edited(&mut pool);
        assert!(pool.cfg.class[1].windows);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn editing_the_owners_keeps_serving_what_was_found_for_those_still_named_and_sweeps_nothing_until_a_look_ends() {
        let (mut pool, dir) = pool_of("owners", &["me", "acme"]);
        let asked = accounts(&pool);
        look_ends(&mut pool, asked, Ok(found(&["me/a", "acme/b", "acme/c"], &[])));
        assert!(pool.conf.looked && pool.cfg.repos.contains(&"me/a".to_string()) && pool.cfg.repos.contains(&"acme/b".to_string()));
        // The owners are edited: `acme` goes, `other` comes.
        write_config(&dir, &["me", "other"]);
        edited(&mut pool);
        // Before: the config was applied with no discovered repository at all, `looked` stayed true, and every scale set of
        // them could be deleted by the next sweep, jobs of `me/a` waiting for the next whole look.
        assert!(pool.cfg.repos.contains(&"me/a".to_string()), "still served: {:?}", pool.cfg.repos);
        assert!(!pool.cfg.repos.iter().any(|r| r.starts_with("acme/")) , "the owner that was taken out loses its repositories at once: {:?}", pool.cfg.repos);
        assert!(!pool.conf.looked && !super::super::listen::may_sweep(pool.cfg.owners.is_empty(), pool.conf.looked), "nothing is swept until a look of the accounts as they are ends");
        assert!(pool.look_due(), "and that look is due now");
        let kept = Kept::load(&pool.cfg.state_dir).unwrap().unwrap();
        assert_eq!((kept.owners, kept.found.repos), (vec!["me".to_string(), "other".to_string()], vec!["me/a".to_string()]), "what is kept for a restart is what still holds");
        // An answer of the look that was on its way when the file was edited is about other accounts: it is not used.
        let name = pool.cfg.wsl.scale_set.clone();
        look_ends(&mut pool, (vec!["me".into(), "acme".into()], name), Ok(found(&["acme/z"], &[])));
        assert!(!pool.cfg.repos.contains(&"acme/z".to_string()) && !pool.conf.looked);
        // The look of the accounts as they are ends whole: that is the set, and sweeping may go on.
        let asked = accounts(&pool);
        look_ends(&mut pool, asked, Ok(found(&["me/a", "other/x"], &[])));
        assert!(pool.conf.looked && pool.cfg.repos.contains(&"other/x".to_string()));
        assert_eq!(Kept::load(&pool.cfg.state_dir).unwrap().unwrap().found.repos, vec!["me/a".to_string(), "other/x".to_string()]);
        // An edit that does not touch the accounts keeps everything, and does not ask for a look.
        pool.conf.last_discover = 5;
        let text = std::fs::read_to_string(dir.join("ci-pool.toml")).unwrap();
        std::fs::write(dir.join("ci-pool.toml"), text.replace("max_jobs = 4", "max_jobs = 3")).unwrap();
        edited(&mut pool);
        assert!(pool.cfg.repos.contains(&"other/x".to_string()) && pool.conf.looked && pool.conf.last_discover == 5);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn event_delivery_posts_settings_and_excuses_in_log_order() {
        use crate::flaky::events;
        let hook = crate::supervisor::wiring::listen(|_, _, _| (200, "{}".into()));
        let (mut pool, dir) = pool_of("notify", &["me"]);
        let path = dir.join("ci-pool.toml");
        let text = std::fs::read_to_string(&path).unwrap();
        std::fs::write(path, format!("{text}\n[tests]\nnotify_url = '{}/hook'\n", hook.url)).unwrap();
        edited(&mut pool);
        pool.record_excuse("o/r", &serde_json::json!({"id": 23}), "flaky", true);
        let (history, bad) = events::read(&pool.cfg.state_dir).unwrap();
        assert_eq!(bad, 0);
        assert_eq!(history.iter().map(|e| e.kind.as_str()).collect::<Vec<_>>(), ["settings", "excuse"]);
        events::pump(&pool.cfg.tests, &pool.cfg.state_dir, now()).unwrap();
        let posted: Vec<serde_json::Value> = hook.bodies("POST", "/hook").iter().map(|b| serde_json::from_str(b).unwrap()).collect();
        assert_eq!(posted, history.iter().map(events::payload).collect::<Vec<_>>());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_reload_that_changes_the_tests_settings_is_one_line_in_the_event_log_and_a_log_that_cannot_be_written_is_a_fault() {
        let (mut pool, dir) = pool_of("settings", &["me"]);
        let text = std::fs::read_to_string(dir.join("ci-pool.toml")).unwrap();
        std::fs::write(dir.join("ci-pool.toml"), format!("{text}\n[tests]\nrerun_attempts = 3\n")).unwrap();
        edited(&mut pool);
        let (events, _) = crate::flaky::events::read(&pool.cfg.state_dir).unwrap();
        assert!(events.iter().any(|e| e.kind == "settings" && e.note.contains("rerun_attempts")), "{events:?}");
        assert!(pool.ledger.read(|l| l.faults(now(), 60).is_empty()));
        assert_eq!(events.len(), 1);
        // Moving the state directory requires a restart, so this edit must not emit an event.
        let blocker = dir.join("blocker");
        std::fs::write(&blocker, b"a file, not a folder").unwrap();
        let moved = text.replace(&format!("state_dir = '{}'", dir.display()), &format!("state_dir = '{}'", blocker.join("sub").display()));
        assert_ne!(moved, text, "the sample names the state directory as written");
        std::fs::write(dir.join("ci-pool.toml"), format!("{moved}\n[tests]\nrerun_attempts = 5\n")).unwrap();
        edited(&mut pool);
        assert!(pool.conf.file_fail.as_ref().unwrap().last.contains("restart"));
        assert_eq!(pool.cfg.state_dir, dir.to_string_lossy());
        assert_eq!(pool.cfg.tests.rerun_attempts, 3);
        assert_eq!(crate::flaky::events::read(&pool.cfg.state_dir).unwrap(), (events, 0));
        assert!(pool.ledger.read(|l| l.faults(now(), 60).is_empty()));

        // A valid edit still takes effect when a directory blocks the log file.
        let log = dir.join(crate::flaky::events::FILE);
        std::fs::rename(&log, dir.join("previous.log")).unwrap();
        std::fs::create_dir(log).unwrap();
        std::fs::write(dir.join("ci-pool.toml"), format!("{text}\n[tests]\nrerun_attempts = 5\n")).unwrap();
        edited(&mut pool);
        assert_eq!(pool.cfg.tests.rerun_attempts, 5);
        let faults = pool.ledger.read(|l| l.faults(now(), 60));
        assert!(faults.iter().any(|(repo, kind, _)| repo == "(pool)" && kind == "event-log"), "{faults:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_restart_serves_what_the_last_look_found_at_once_and_a_look_that_fails_changes_nothing() {
        let dir = std::env::temp_dir().join(format!("cipool-reload-restart-{}-{}", std::process::id(), crate::util::now_ms()));
        std::fs::create_dir_all(&dir).unwrap();
        write_config(&dir, &["me"]);
        let at = now() - 3 * 86_400;
        let path = dir.join("ci-pool.toml").to_string_lossy().into_owned();
        let name = load_cfg(&path).unwrap().wsl.scale_set;
        // The last look, three days ago, was of `me` and `acme`.
        Kept { owners: vec!["me".into(), "acme".into()], pool: name, at, found: found(&["me/a", "acme/b"], &[]) }.save(&dir.to_string_lossy()).unwrap();
        let mut pool = Pool::new(load_cfg(&path).unwrap(), path, Arc::new(Gh::for_program("t".into(), "gh")));
        // Before: nothing was served until the first look ended, which waits for GitHub and may not.
        assert!(pool.cfg.repos.contains(&"me/a".to_string()), "served at once: {:?}", pool.cfg.repos);
        assert!(!pool.cfg.repos.contains(&"acme/b".to_string()), "`acme` is not named now");
        assert!(!pool.conf.looked, "it has not been confirmed");
        assert_eq!(pool.conf.found_at, at);
        // GitHub cannot be reached: the look fails, the set stays, and nothing is swept.
        let asked = accounts(&pool);
        look_ends(&mut pool, asked, Err("GET /graphql: connection refused".into()));
        assert!(pool.cfg.repos.contains(&"me/a".to_string()) && !pool.conf.looked);
        assert!(!super::super::listen::may_sweep(false, pool.conf.looked));
        // `doctor` says how old what is served is.
        let p = super::super::statefiles::problems(&pool.cfg.state_dir, now());
        assert!(p.iter().any(|x| x.1.contains("72 hours ago")), "{p:?}");
        // Found under another pool name, it is no answer about this one.
        Kept { owners: vec!["me".into()], pool: "other".into(), at: now(), found: found(&["me/zz"], &[]) }.save(&dir.to_string_lossy()).unwrap();
        let path = dir.join("ci-pool.toml").to_string_lossy().into_owned();
        let other = Pool::new(load_cfg(&path).unwrap(), path, Arc::new(Gh::for_program("t".into(), "gh")));
        assert!(!other.cfg.repos.contains(&"me/zz".to_string()));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn failures_are_counted_in_a_row_and_a_message_is_logged_when_new_and_every_tenth_time() {
        let mut slot = None;
        assert!(Failing::bump(&mut slot, "a".into(), 100, 160), "the first is said");
        assert!(!Failing::bump(&mut slot, "a".into(), 101, 220), "the same words again are not");
        assert!(Failing::bump(&mut slot, "b".into(), 102, 280), "new words are");
        let f = slot.clone().unwrap();
        assert_eq!((f.count, f.since, f.last.as_str(), f.retry_at), (3, 100, "b", 280), "counted since the first, the retry moves on");
        for _ in 0..6 {
            Failing::bump(&mut slot, "b".into(), 103, 340);
        }
        assert!(Failing::bump(&mut slot, "b".into(), 104, 400), "the tenth");
        // A file that did not load is read again when its time comes, changed or not.
        let f = Failing { count: 2, since: 1, last: "x".into(), retry_at: 500 };
        assert!(!reread_due(false, None, 1000) && reread_due(true, None, 1000));
        assert!(!reread_due(false, Some(&f), 499) && reread_due(false, Some(&f), 500) && reread_due(true, Some(&f), 0));
    }

    #[test]
    fn a_config_file_that_does_not_load_keeps_the_old_one_is_read_again_and_tells_a_person_what_and_where() {
        let (mut pool, dir) = pool_of("badfile", &["me"]);
        let file = dir.join("ci-pool.toml");
        let good = std::fs::read_to_string(&file).unwrap();
        let before = pool.cfg.host.max_jobs;
        std::fs::write(&file, good.replace("max_jobs = 4", "max_jobz = 3")).unwrap();
        edited(&mut pool);
        assert_eq!(pool.cfg.host.max_jobs, before, "the previous config stays in force");
        let f = pool.conf.file_fail.clone().expect("the failure is kept");
        assert_eq!(f.count, 1);
        assert!(f.last.contains("max_jobz") && f.last.contains("line"), "the validator's words, with the key and the line: {}", f.last);
        // Not read again before its time, though a pass comes round.
        pool.reread();
        assert_eq!(pool.conf.file_fail.as_ref().unwrap().count, 1);
        // Before: the file was read again only when its time changed, so one that failed for a moment
        // (held open by a backup) was never loaded after that. Now it is, once its time comes.
        for n in 2..=3 {
            pool.conf.file_fail.as_mut().unwrap().retry_at = 0;
            pool.reread();
            assert_eq!(pool.conf.file_fail.as_ref().unwrap().count, n, "read again with the file unchanged");
        }
        // The third failure in a row is a matter for a person, with the same words and line.
        let v = pool.status_value();
        assert_eq!(v["reload"]["file"]["failures"].as_u64(), Some(3));
        let w = attend::wants(&v, attend::Held::default());
        assert_eq!(w.iter().map(|w| w.key.as_str()).collect::<Vec<_>>(), vec!["reload:file"]);
        assert!(w[0].message.contains("max_jobz") && w[0].message.contains("previous config stays in force"), "{:?}", w[0]);
        // The file is fixed (its time changes too): loaded at once, the failure and the entry are gone.
        std::fs::write(&file, good.replace("max_jobs = 4", "max_jobs = 3")).unwrap();
        edited(&mut pool);
        assert_eq!((pool.cfg.host.max_jobs, pool.conf.file_fail.is_none()), (3, true));
        assert!(attend::wants(&pool.status_value(), attend::Held::default()).is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_look_of_the_accounts_that_keeps_failing_is_counted_and_a_whole_one_clears_it() {
        let (mut pool, dir) = pool_of("badlook", &["me"]);
        for n in 1..=3u32 {
            let asked = accounts(&pool);
            look_ends(&mut pool, asked, Err("GET /graphql: connection refused".into()));
            assert_eq!(pool.conf.look_fail.as_ref().map(|f| f.count), Some(n));
        }
        let w = attend::wants(&pool.status_value(), attend::Held::default());
        assert_eq!(w.iter().map(|w| w.key.as_str()).collect::<Vec<_>>(), vec!["reload:look"]);
        assert!(w[0].message.contains("connection refused") && w[0].fix.contains("ci-pool discover"), "{:?}", w[0]);
        let asked = accounts(&pool);
        look_ends(&mut pool, asked, Ok(found(&["me/a"], &[])));
        assert!(pool.conf.look_fail.is_none(), "a whole look ends it");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
