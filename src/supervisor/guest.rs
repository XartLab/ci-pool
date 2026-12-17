use super::*;

pub(super) const GUEST_RETRY_SECS: u64 = 30;
pub(super) const INFRA_HOLD_CAP_SECS: u64 = 600;
/// How often the marker of a restart that setup left pending is looked at (a refusal is said once, and the question is asked again).
pub(super) const PENDING_CHECK_SECS: u64 = 30;

/// A slot that ended without its end line and with an error of WSL itself in its output: the
/// distro did not take the command. (Measured: `Wsl/Service/E_UNEXPECTED` on every command
/// for 11 minutes while `wsl -l -v` still said Running; `wsl --terminate` brought it back.)
pub fn distro_gone(no_end_line: bool, tail: &[String]) -> bool {
    no_end_line && tail.iter().any(|l| l.contains("Wsl/"))
}

/// The pool asks to restart the distro itself when it did not answer twice in a row (`Fail::NoAnswer`: a refusal or an answer that
/// does not read is not a distro to restart). Whether it may is `wsl::may_stop_distro`'s to say: no job runs in it, nothing an earlier
/// supervisor left does, and the last stop is not recent (a distro that stays broken is not restarted in a loop; it then shows as
/// something a person has to look at).
pub fn restart_due(no_answer_in_a_row: u32) -> bool {
    no_answer_in_a_row >= 2
}

impl Pool {
    /// The link to the distro is looked at again when it is down and its time has come, and the
    /// files Windows jobs read are written again when they could not be.
    pub(super) fn guest_due(&mut self) {
        if self.distro_reachable().is_err() {
            return;
        }
        if !self.guest.ok && mono() >= self.guest.retry {
            self.guest.retry = mono() + GUEST_RETRY_SECS;
            self.sync_guest();
        } else if self.guest.ok && !self.guest.win_msg.is_empty() && mono() >= self.guest.win_retry {
            self.sync_slot_files();
        }
    }

    /// Whether the supervisor may start a command in the distro now. The one rule every path that calls into it goes through (the look
    /// at the link, the count of someone else's commands, a restart): a command in a distro that is stopped starts it again, and while
    /// its image is being compacted (a `diskpart` on a worker) that boots the VM under the tool.
    pub(super) fn distro_reachable(&self) -> Result<(), String> {
        if self.reclaim.distro_busy() {
            return Err("the distro's disk image is being compacted: nothing is asked of it meanwhile".into());
        }
        Ok(())
    }

    /// The reclaim worker ended: if it stopped the distro, what is claimed in it is gone and the guest is synced again first.
    pub(super) fn poll_distro(&mut self) {
        self.reclaim.poll_distro(&self.cfg.state_dir);
        if self.reclaim.take_ended() {
            self.guest.stopped();
            self.after_stop();
        }
    }

    /// A stop of the distro went through, by whichever path: the restart that setup left pending has happened, so its marker goes. A
    /// marker that cannot be removed is a fault of its own (an entry that needs a person), and no stop is made for it again.
    fn after_stop(&mut self) {
        if !self.reclaim.closed.took_stop() {
            return;
        }
        let path = wsl::restart_marker(&self.cfg);
        match std::fs::remove_file(&path) {
            Ok(()) => log!("the distro {} was stopped: the restart that was pending is done and its marker removed", self.cfg.wsl.distro),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                let said = format!("the restart that was pending is done, but its marker {path} cannot be removed: {e}");
                log!("{said}");
                self.guest.marker_stuck = Some(said);
            }
        }
    }

    pub(super) fn sync_guest(&mut self) {
        let mut rival_owner = None;
        let in_distro = self.jobs.values().filter(|j| !self.cfg.class.get(j.class).map(|c| c.windows).unwrap_or(false)).count();
        let held = std::cell::Cell::new(false);
        let step = (|| -> Result<Option<String>, wsl::Fail> {
            // The distro is served by one supervisor: it says who, and another one finds that out before it touches anything in it.
            if self.guest.owned.is_none() {
                let image = match &mut self.reclaim.image {
                    Some(image) => image,
                    slot @ None => match ImageLock::acquire(&self.cfg).map_err(wsl::Fail::Other)? {
                        Ok(lock) => slot.insert(Arc::new(lock)),
                        Err(o) => {
                            let words = rival_words(&self.cfg.wsl.distro, &o);
                            rival_owner = Some(o);
                            return Ok(Some(words));
                        }
                    },
                };
                let me = wsl::Owner::this(&self.cfg);
                match wsl::claim_distro(image, &self.cfg, &me)? {
                    wsl::Claim::Taken => {
                        if self.guest.rival.take().is_some() {
                            self.earlier = Earlier::new();
                            self.earlier.require_inventory();
                        }
                        self.guest.owned = Some(me);
                    }
                    wsl::Claim::Rival(o) => {
                        let words = rival_words(&self.cfg.wsl.distro, &o);
                        rival_owner = Some(o);
                        return Ok(Some(words));
                    }
                }
            }
            let text = wsl::guest_info_text(&self.cfg)?;
            let proto = wsl::parse_proto(&text).ok_or_else(|| wsl::Fail::Other(format!("guest-info unreadable: {}", text.trim())))?;
            let have = crate::update::guest_version(&text);
            // The Linux half follows the program that runs: a guest of another version is replaced
            // once no job runs in the distro, so an update, a rollback and a revert need nothing more.
            match crate::update::guest_action(proto, wsl::PROTO, have.as_deref(), env!("CARGO_PKG_VERSION"), in_distro, crate::update::guest_can_install()) {
                crate::update::GuestAction::Fine => {}
                crate::update::GuestAction::Stale(m) => return Err(wsl::Fail::Other(m)),
                crate::update::GuestAction::Hold(n) => {
                    held.set(true);
                    return Err(wsl::Fail::Other(format!("the guest in the distro is {} and this program is {}: it is replaced when the {n} job(s) in the distro have ended", have.as_deref().unwrap_or("of an older version"), env!("CARGO_PKG_VERSION"))));
                }
                crate::update::GuestAction::Install => {
                    crate::update::guest_install(&self.cfg).map_err(|e| wsl::Fail::Other(format!("the guest in the distro could not be replaced by this program's ({e}): run `ci-pool setup`")))?;
                    log!("guest binary replaced: {} -> {}", have.as_deref().unwrap_or("older"), env!("CARGO_PKG_VERSION"));
                }
            }
            wsl::guest_sync(&self.cfg, self.conf.text.as_bytes())?;
            Ok(None)
        })();
        // Only a refused restart on this attempt has a reason to show.
        self.guest.stop_wait.clear();
        match step {
            // Not a failure of the distro: nothing is restarted, nothing is written in it, and no job of the distro starts. It is asked
            // again every `GUEST_RETRY_SECS`, so the second supervisor takes over when the first one is gone.
            Ok(Some(rival)) => {
                if self.guest.msg != rival {
                    log!("{rival}");
                }
                self.guest.ok = false;
                self.guest.msg = rival;
                self.guest.rival = rival_owner;
                self.guest.fails = 0;
            }
            Ok(None) => {
                if !self.guest.ok {
                    log!("guest synced: config and hook installed");
                }
                self.guest.ok = true;
                self.guest.distro_only = false;
                self.guest.rival = None;
                self.guest.fails = 0;
                self.guest.msg.clear();
                // What closed the distro (its image compacted, a restart) is over and the guest answers: jobs may start in it.
                if let Some(why) = self.reclaim.lift(&self.cfg.state_dir) {
                    log!("the distro is open to jobs again: {}", why.words());
                }
                self.sync_slot_files();
            }
            Err(e) => {
                let no_answer = matches!(e, wsl::Fail::NoAnswer(_));
                let e = e.text().to_string();
                if self.guest.msg != e {
                    log!("guest sync failed: {e}");
                }
                self.guest.ok = false;
                self.guest.distro_only = held.get();
                self.guest.msg = e;
                if held.get() {
                    // Windows jobs do not wait for the distro's guest: what they read is written now.
                    self.sync_slot_files();
                }
                // Only a distro that does not answer counts towards a restart: a protocol that differs, or an owner file nobody can
                // read, is what a restart does not mend (and the answer after it would be the same).
                self.guest.fails = if no_answer { self.guest.fails + 1 } else { 0 };
                if restart_due(self.guest.fails) {
                    self.restart_distro();
                }
            }
        }
        if self.guest.stop_wait.is_empty() && self.guest.pending_wait.is_empty() {
            self.reclaim.restart_refusal = None;
        }
    }

    /// The distro did not answer twice in a row: it is restarted when `wsl::may_stop_distro` allows (no job runs in it, nothing an earlier
    /// supervisor left does, the last stop is not recent); otherwise the reason is kept (`status.json`, the entry that needs a person).
    fn restart_distro(&mut self) {
        match self.stop_to_restart() {
            Err(why) => self.guest.stop_wait = why,
            Ok(stopped) => {
                self.guest.stop_wait.clear();
                match stopped {
                    Ok(()) => log!("the distro {} did not answer {} times in a row and no job runs in it: restarted it", self.cfg.wsl.distro, self.guest.fails),
                    Err(e) => log!("the distro {} does not answer and could not be restarted: {e} | run `wsl --shutdown`, then `ci-pool doctor`", self.cfg.wsl.distro),
                }
                self.guest.retry = mono();
            }
        }
    }

    /// What `may_stop_distro(Restarting)` goes by now, with what is known of commands of someone else in the distro.
    fn restart_facts(&self, sessions: wsl::Sessions) -> wsl::Facts {
        let in_distro = self.jobs.values().filter(|j| !self.cfg.class.get(j.class).map(|c| c.windows).unwrap_or(false)).count();
        self.stop_facts(in_distro).with_sessions(sessions)
    }

    /// The one way the pool restarts the distro: `wsl::may_stop_distro(Restarting, facts)` is asked through `close_distro`, and only a yes
    /// gets the permit that `wsl::terminate_distro` takes; then the guest is claimed and synced again (`GuestLink::stopped`) and what the
    /// stop makes true is followed (`after_stop`). `Err(why)`: it was not allowed and nothing was stopped; `Ok(r)`: it was stopped, and `r`
    /// says how the stop ended. The cheap checks run before the count for both kinds of restart.
    fn stop_to_restart(&mut self) -> Result<Result<(), String>, String> {
        let why = wsl::DistroClosed::Restarting;
        let facts = self.restart_facts(wsl::Sessions::Unknown);
        let count = (|| {
            self.distro_reachable()?;
            wsl::check_before_count(why, &facts)?;
            if let Some(mut linger) = self.guest.linger.take() {
                linger.kill().and_then(|()| linger.wait()).map_err(|e| format!("cannot end the keep-up command: {e}"))?;
            }
            wsl::guest_sessions(&self.cfg).map_err(|e| {
                if e == wsl::GUEST_TOO_OLD { e } else { format!("the distro is not stopped ({}): commands of someone else in it cannot be counted: {e}", why.words()) }
            })
        })().inspect_err(|e| self.reclaim.said_no(why, e))?;
        let sessions = wsl::Sessions::Count(count);
        let facts = facts.with_sessions(sessions);
        // The distro takes no job from before it is stopped until it is synced again.
        let closed = self.reclaim.close_distro(&self.cfg.state_dir, wsl::DistroClosed::Restarting, facts)?;
        let stopped = closed.stop(sessions).and_then(|stop| wsl::terminate_distro(&self.cfg, &stop));
        self.guest.stopped();
        self.after_stop();
        Ok(stopped)
    }

    /// The restart that `ci-pool setup` could not do under running jobs (its marker, `wsl::restart_marker`): done through `stop_to_restart`,
    /// so by the same question as every other stop of the distro, and only when the distro may be asked at all (`distro_reachable`). The
    /// refusals that cost nothing come first (jobs of this supervisor, what an earlier supervisor left, other work, the gap after a stop);
    /// the count of commands of someone else is asked last. An unreadable count keeps the marker.
    /// A no keeps the marker, is said in `status.json` and once in the log, and is asked again at a later look.
    pub(super) fn restart_if_pending(&mut self) {
        if mono() < self.guest.pending_check {
            return;
        }
        self.guest.pending_check = mono() + PENDING_CHECK_SECS;
        let Some((_, why)) = wsl::restart_pending(&self.cfg) else {
            self.guest.pending_wait.clear();
            self.guest.marker_stuck = None;
            return;
        };
        // A stop went through and its marker cannot be removed: stopping again every few minutes would not mend it.
        if self.guest.marker_stuck.is_some() {
            return;
        }
        match self.stop_to_restart() {
            Err(no) => self.guest.pending_wait = no,
            Ok(stopped) => {
                self.guest.pending_wait.clear();
                match stopped {
                    Ok(()) => log!("restarted the distro {} (it was pending: {why})", self.cfg.wsl.distro),
                    Err(e) => log!("the distro {} has a restart pending ({why}) and the stop failed: {e}", self.cfg.wsl.distro),
                }
            }
        }
    }

    /// What Windows jobs read (the hook and its config). Apart from the distro: a file a running
    /// job holds open is no sign that the distro does not answer, so it neither closes the pool to
    /// jobs nor counts towards restarting the distro; it is written again every `GUEST_RETRY_SECS`.
    pub(super) fn sync_slot_files(&mut self) {
        self.guest.win_retry = mono() + GUEST_RETRY_SECS;
        match crate::winslot::sync(&self.cfg, self.conf.text.as_bytes()) {
            Ok(()) => {
                if !self.guest.win_msg.is_empty() {
                    log!("the files Windows jobs read are written");
                }
                self.guest.win_msg.clear();
            }
            Err(e) => {
                if self.guest.win_msg != e {
                    log!("the files Windows jobs read could not be written, trying again in {GUEST_RETRY_SECS}s: {e}");
                }
                self.guest.win_msg = e;
            }
        }
    }

 }

/// The link to the distro (and the Windows slots): whether it answers, and the pause after an
/// infrastructure failure.
pub(super) struct GuestLink {
    pub(super) ok: bool,
    /// The guest is of another version and jobs run in the distro: only the distro waits for its replacement, Windows jobs are admitted.
    pub(super) distro_only: bool,
    pub(super) fails: u32,
    pub(super) msg: String,
    pub(super) retry: u64,
    /// Why the files Windows jobs read could not be written, empty when they are; and when it is tried again.
    pub(super) win_msg: String,
    pub(super) win_retry: u64,
    /// Why the pool does not restart the distro though it does not answer (`wsl::may_stop_distro`), empty when it was not asked or may.
    pub(super) stop_wait: String,
    /// When the marker of a restart that setup left pending is looked at next, and why the pool does not do it yet (empty: no marker, or done).
    pub(super) pending_check: u64,
    pub(super) pending_wait: String,
    /// A stop went through but the marker of the restart cannot be removed (what is wrong, for the entry that needs a person).
    pub(super) marker_stuck: Option<String>,
    pub(super) infra_until: u64,
    pub(super) infra_fails: u32,
    /// A command that keeps the distro up between jobs.
    pub(super) linger: Option<Child>,
    /// The distro says this supervisor serves it (`wsl::claim_distro`).
    pub(super) owned: Option<wsl::Owner>,
    /// Another install that serves the distro (it was found so at the last look): this one serves no job of it.
    pub(super) rival: Option<wsl::Owner>,
}

/// What a supervisor that finds the distro served by another says (it serves no job of the distro then).
pub(super) fn rival_words(_distro: &str, o: &wsl::Owner) -> String {
    format!("another install serves this distro ({}, pid {}): this one serves no distro job", o.state_dir, o.pid)
}

/// What to do about it, for the entry that needs a person: not a repair of this install (`ci-pool setup` would not help).
pub(super) fn rival_fix(distro: &str, o: &wsl::Owner) -> String {
    format!(
        "two installs on one distro stop each other's jobs: stop the other one (its program is pid {}, since {}) or give one of the two its own distro (`[wsl] distro` in its config). The file {} says who serves it; once that program is gone this install takes over by itself",
        o.pid,
        fmt_iso(o.since),
        wsl::owner_file(distro)
    )
}

/// What the pool says while the guest in the distro is of another version and jobs run in it: the
/// words of every waiting distro job.
pub(super) fn distro_wait_text(msg: &str) -> String {
    format!("the Linux half is of another version; it is replaced when the distro's running jobs end ({msg})")
}

impl GuestLink {
    /// The other install that serves the distro, when it was found so and its program still runs (looked at again whenever it is asked:
    /// a distro that does not answer cannot say it is gone).
    pub(super) fn live_rival(&self) -> Option<&wsl::Owner> {
        self.rival.as_ref().filter(|o| wsl::owner_alive(winsys::pid_alive(o.pid), winsys::process_started(o.pid), o.since))
    }

    /// What `status.json` says of another install serving the distro (null: none does).
    pub(super) fn rival_json(&self, distro: &str) -> serde_json::Value {
        match self.live_rival() {
            Some(o) => serde_json::json!({"state_dir": o.state_dir, "pid": o.pid, "since": fmt_iso(o.since), "words": rival_words(distro, o), "fix": rival_fix(distro, o)}),
            None => serde_json::Value::Null,
        }
    }
}

impl GuestLink {
    /// The distro was stopped (restarted, or stopped to compact its image): `/run` there is emptied, so the owner file is gone and is
    /// claimed again, and nothing it held is known to be in place until the guest is synced again.
    pub(super) fn stopped(&mut self) {
        self.owned = None;
        self.stop_wait.clear();
        self.ok = false;
        self.retry = 0;
        self.msg = "the distro was stopped: its guest is synced again".into();
    }

    pub(super) fn new() -> GuestLink {
        GuestLink { ok: false, distro_only: false, fails: 0, msg: "not synced yet".into(), retry: 0, win_msg: String::new(), win_retry: 0, stop_wait: String::new(), pending_check: 0, pending_wait: String::new(), marker_stuck: None, infra_until: 0, infra_fails: 0, linger: None, owned: None, rival: None }
    }

    pub(super) fn infra_fail(&mut self, cfg: &Config, why: &str) {
        self.infra_fails = (self.infra_fails + 1).min(8);
        let hold = (cfg.host.infra_hold_secs << (self.infra_fails - 1).min(4)).min(INFRA_HOLD_CAP_SECS);
        self.infra_until = mono() + hold;
        log!("infrastructure failure ({why}): holding all spawns for {hold}s");
    }

    pub(super) fn refresh_linger(&mut self, cfg: &Config) {
        if cfg.host.linger_secs == 0 {
            return;
        }
        if let Some(mut old) = self.linger.take() {
            let _ = old.kill();
            let _ = old.wait();
        }
        self.linger = wsl::linger(cfg).ok();
    }

    /// Spawns are held (the distro is not ready, or a slot failed to start a moment ago).
    pub(super) fn held(&self) -> bool {
        (!self.ok && !self.distro_only) || mono() < self.infra_until
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn review_two_installs_cannot_both_replace_one_dead_claim() {
        use crate::prog::{Prog, fake::{queue, started, Answer}};
        let (mut a, dir) = crate::supervisor::test_pool("claim-shared");
        crate::prog::fake::register_image(&a.cfg.state_dir);
        let second = dir.join("second");
        std::fs::create_dir(&second).unwrap();
        let mut b = crate::supervisor::test_pool_in(&second);
        let stale = wsl::Owner { state_dir: "old".into(), pid: 4_000_000_000, since: 1 };
        let takeover = [Answer::fail(1, "exists"), Answer::ok(&serde_json::to_string(&stale).unwrap()), Answer::ok(""), Answer::ok("proto=999")];
        let _w = queue(Prog::Wsl, [takeover.clone(), takeover].concat());
        a.sync_guest();
        b.sync_guest();
        assert!(a.guest.owned.is_some() && b.guest.owned.is_none());
        assert_eq!(started(Prog::Wsl), 4, "the second install must not enter the image");
        // A job that started while the second install was waiting belongs to the old owner.
        let id = now_ms() * 100;
        drop(a);
        b.sync_guest();
        assert!(b.guest.owned.is_some());
        assert_eq!(b.earlier.leftovers(), wsl::Leftovers::Unknown);
        let unit = format!("cp-{id}.service");
        let _listing = queue(Prog::Wsl, vec![Answer::ok(&format!("up 100\n{unit} 1 1024\n---\n{unit} Runner.Worker"))]);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while b.earlier.leftovers() == wsl::Leftovers::Unknown {
            b.earlier_units_due();
            assert!(std::time::Instant::now() < deadline, "inventory never returned");
            std::thread::yield_now();
        }
        assert_eq!(b.earlier.leftovers(), wsl::Leftovers::Units(1));
        assert!(wsl::may_stop_distro(wsl::DistroClosed::Restarting, &b.restart_facts(wsl::Sessions::Count(0))).unwrap_err().contains("still run"));
        drop(b);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_second_supervisor_on_a_distro_that_another_serves_says_so_serves_no_job_of_it_and_does_not_restart_it() {
        crate::supervisor::contain::install_hook();
        let (mut pool, dir) = crate::supervisor::test_pool("guest-rival");
        pool.guest.stop_wait = "earlier jobs unknown".into();
        pool.guest.fails = 2;
        // The other supervisor's program: a process that runs (and is not this one).
        let mut other = crate::prog::other(crate::prog::system_tool("ping.exe")).args(["-n", "60", "127.0.0.1"]).stdout(std::process::Stdio::null()).spawn().unwrap();
        let rival = wsl::Owner { state_dir: "D:/other-state".into(), pid: other.id(), since: 1_800_000_000 };
        // The file is there already (the one that makes it fails), and it is read: another state folder, its program runs (this test).
        let _w = crate::prog::fake::queue(crate::prog::Prog::Wsl, vec![crate::prog::fake::Answer::fail(1, "File exists"), crate::prog::fake::Answer::ok(&serde_json::to_string(&rival).unwrap())]);
        pool.sync_guest();
        assert!(!pool.guest.ok && pool.guest.held(), "no job of the distro starts");
        assert_eq!(pool.guest.msg, format!("another install serves this distro (D:/other-state, pid {}): this one serves no distro job", other.id()));
        assert_eq!(pool.write_status()["distro_rival"]["pid"], other.id(), "the status says who, for the overview and the entry that needs a person");
        assert!(pool.write_status()["distro_stop_wait"].is_null());
        assert!(pool.guest.rival_json("d")["fix"].as_str().unwrap().contains("/run/ci-pool/"));
        assert_eq!((pool.guest.fails, pool.guest.owned.is_none()), (0, true), "not a failure of the distro: it is not counted towards restarting it");
        assert_eq!(crate::prog::fake::started(crate::prog::Prog::Wsl), 2, "the claim and the read of who owns it; nothing was written in the distro, and its link was not asked");
        // When that program is gone the file is stale: it is taken over.
        let _ = other.kill();
        let _ = other.wait();
        let _w = crate::prog::fake::queue(crate::prog::Prog::Wsl, vec![crate::prog::fake::Answer::fail(1, "File exists"), crate::prog::fake::Answer::ok(&serde_json::to_string(&rival).unwrap()), crate::prog::fake::Answer::ok("")]);
        assert_eq!(wsl::claim_distro(pool.reclaim.image.as_ref().unwrap(), &pool.cfg, &wsl::Owner::this(&pool.cfg)), Ok(wsl::Claim::Taken));
        drop(pool);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `sync_guest` is made to fail the same way `n` times.
    fn sync_failing(pool: &mut Pool, n: usize) {
        for _ in 0..n {
            pool.sync_guest();
        }
    }

    #[test]
    fn a_supervisor_that_starts_again_and_again_stops_the_distro_once_and_not_once_per_start() {
        use crate::prog::fake::{always, started, Answer};
        crate::supervisor::contain::install_hook();
        let (mut first, dir) = crate::supervisor::test_pool("guest-loop");
        let down = Answer::fail(1, "Wsl/Service/E_UNEXPECTED");
        let _first = crate::prog::fake::queue(crate::prog::Prog::Wsl, vec![Answer::ok(""), down.clone(), down.clone(), Answer::ok("guest-sessions sessions=0"), Answer::ok("")]);
        // A claim, two missing replies, a count and the stop.
        sync_failing(&mut first, 2);
        assert_eq!(started(crate::prog::Prog::Wsl), 5, "the stop was made");
        assert_eq!(first.reclaim.closed.why(), Some(wsl::DistroClosed::Restarting));
        assert!(dir.join(wsl::STOPPED_FILE).exists(), "and its time was written down");
        // Before: the time of the last stop lived in the process, so a supervisor that crashed and started again stopped it again at once.
        drop(first);
        let mut second = crate::supervisor::test_pool_in(&dir);
        assert!(second.reclaim.last_stop.get().is_some(), "read at start");
        let _w = always(crate::prog::Prog::Wsl, down);
        sync_failing(&mut second, 3);
        assert_eq!(started(crate::prog::Prog::Wsl), 5 + 6, "no stop again: only the syncs");
        assert_eq!(second.reclaim.closed.why(), None);
        assert!(second.guest.stop_wait.contains("less than 10 minutes ago"), "{}", second.guest.stop_wait);
        assert!(second.write_status()["distro_stop_wait"].as_str().unwrap().contains("less than 10 minutes ago"), "and the status says why it does not");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_sync_that_fails_for_another_reason_than_the_distro_not_answering_never_leads_to_a_restart() {
        use crate::prog::fake::{always, queue, started, Answer};
        crate::supervisor::contain::install_hook();
        let (mut pool, dir) = crate::supervisor::test_pool("guest-other");
        // A protocol that differs: the distro answered, and a restart would not change what it says.
        let _w = always(crate::prog::Prog::Wsl, Answer::ok("proto=999"));
        sync_failing(&mut pool, 5);
        assert_eq!((pool.guest.fails, pool.reclaim.closed.why(), pool.guest.msg.contains("guest proto 999")), (0, None, true));
        assert_eq!(started(crate::prog::Prog::Wsl), 2 + 4, "the claim and the answer, then the answer only: no stop");
        // An owner file nobody can read: the same.
        let (mut pool2, dir2) = crate::supervisor::test_pool("guest-other-2");
        let unread: Vec<Answer> = (0..4).flat_map(|_| [Answer::fail(1, "File exists"), Answer::ok("{garbage")]).collect();
        let _w = queue(crate::prog::Prog::Wsl, unread);
        let before = started(crate::prog::Prog::Wsl);
        sync_failing(&mut pool2, 4);
        assert_eq!((pool2.guest.fails, pool2.reclaim.closed.why(), started(crate::prog::Prog::Wsl) - before), (0, None, 8), "{}", pool2.guest.msg);
        assert!(pool2.guest.msg.contains("cannot be read"));
        // One that does not answer counts, and one that does answer in between starts the count again.
        let (mut pool3, dir3) = crate::supervisor::test_pool("guest-other-3");
        let _w = always(crate::prog::Prog::Wsl, Answer::fail(1, "Wsl/Service/E_UNEXPECTED"));
        pool3.sync_guest();
        assert_eq!(pool3.guest.fails, 1);
        let _w = always(crate::prog::Prog::Wsl, Answer::ok("proto=999"));
        pool3.sync_guest();
        assert_eq!((pool3.guest.fails, pool3.reclaim.closed.why()), (0, None));
        for d in [dir, dir2, dir3] {
            let _ = std::fs::remove_dir_all(&d);
        }
    }

    #[test]
    fn a_protocol_reply_clears_the_restart_wait_from_a_previous_silence() {
        use crate::prog::fake::{always, Answer};
        let (mut pool, dir) = crate::supervisor::test_pool("guest-wait-clears");
        pool.earlier.mark_first_look_pending();
        let _down = always(crate::prog::Prog::Wsl, Answer::fail(1, "Wsl/Service/E_UNEXPECTED"));
        sync_failing(&mut pool, 2);
        assert!(pool.write_status()["distro_stop_wait"].as_str().unwrap().contains("not known yet"));
        let _reply = always(crate::prog::Prog::Wsl, Answer::ok("proto=999"));
        pool.sync_guest();
        let v = pool.write_status();
        assert!(v["guest_msg"].as_str().unwrap().contains("guest proto 999"));
        assert!(v["distro_stop_wait"].is_null());
        drop(pool);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_distro_that_does_not_answer_is_not_restarted_while_what_an_earlier_supervisor_left_in_it_is_not_known_or_still_runs() {
        use crate::prog::fake::{always, started, Answer};
        crate::supervisor::contain::install_hook();
        let (mut pool, dir) = crate::supervisor::test_pool("guest-earlier");
        let _w = always(crate::prog::Prog::Wsl, Answer::fail(1, "Wsl/Service/E_UNEXPECTED"));
        // The first look at what an earlier supervisor left is not back (it cannot be: the distro does not answer).
        pool.earlier.mark_first_look_pending();
        sync_failing(&mut pool, 3);
        assert_eq!((started(crate::prog::Prog::Wsl), pool.reclaim.closed.why()), (6, None), "no stop");
        assert!(pool.guest.stop_wait.contains("not known yet"), "{}", pool.guest.stop_wait);
        // A unit of it runs: the same.
        pool.earlier.mark_first_look_done_with(1);
        sync_failing(&mut pool, 1);
        assert_eq!((started(crate::prog::Prog::Wsl), pool.reclaim.closed.why()), (8, None));
        assert!(pool.guest.stop_wait.contains("units of an earlier supervisor still run"), "{}", pool.guest.stop_wait);
        // It is gone: the distro is restarted.
        pool.earlier.mark_first_look_done_with(0);
        pool.guest.owned = Some(wsl::Owner::this(&pool.cfg));
        let _zero = crate::prog::fake::queue(crate::prog::Prog::Wsl, vec![Answer::fail(1, "Wsl/Service/E_UNEXPECTED"), Answer::ok("guest-sessions sessions=0"), Answer::ok("")]);
        sync_failing(&mut pool, 1);
        assert_eq!((started(crate::prog::Prog::Wsl), pool.reclaim.closed.why()), (11, Some(wsl::DistroClosed::Restarting)));
        assert!(pool.guest.stop_wait.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The marker `ci-pool setup` leaves when jobs ran: written as it writes it.
    fn pending_marker(pool: &Pool) -> String {
        let path = wsl::restart_marker(&pool.cfg);
        std::fs::write(&path, wsl::pending_text(1, "wsl.conf changed")).unwrap();
        path
    }

    #[test]
    fn review_unreadable_owner_prevents_a_pending_restart() {
        use crate::prog::{Prog, fake::{queue, started, Answer}};
        let (mut pool, dir) = crate::supervisor::test_pool("owner-pending");
        let marker = pending_marker(&pool);
        let _w = queue(Prog::Wsl, vec![Answer::fail(1, "exists"), Answer::ok("{broken"), Answer::ok("guest-sessions sessions=0"), Answer::ok("")]);
        pool.sync_guest();
        assert!(pool.guest.msg.contains("cannot be read"));
        pool.restart_if_pending();
        assert_eq!(started(Prog::Wsl), 2);
        assert!(std::path::Path::new(&marker).exists() && pool.guest.pending_wait.contains("claimed"));
        drop(pool);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn review_two_missing_replies_do_not_bypass_the_session_count() {
        use crate::prog::{Prog, fake::{queue, started, Answer}};
        let (mut pool, dir) = crate::supervisor::test_pool("unanswered-sessions");
        pool.guest.owned = Some(wsl::Owner::this(&pool.cfg));
        let marker = pending_marker(&pool);
        let down = Answer::fail(1, "Wsl/Service/E_UNEXPECTED");
        let _w = queue(Prog::Wsl, vec![down.clone(), down.clone(), Answer::ok("guest-sessions sessions=1"), down]);
        sync_failing(&mut pool, 2);
        pool.restart_if_pending();
        assert!(pool.guest.stop_wait.contains("1 command") && pool.guest.pending_wait.contains("cannot be counted"));
        assert_eq!(started(Prog::Wsl), 4);
        assert!(std::path::Path::new(&marker).exists() && pool.reclaim.last_stop.get().is_none());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn review_pending_refusals_track_one_failed_one() {
        use crate::prog::{Prog, fake::{queue, Answer}};
        let (mut pool, dir) = crate::supervisor::test_pool("pending-transitions");
        pool.guest.owned = Some(wsl::Owner::this(&pool.cfg));
        pending_marker(&pool);
        let one = Answer::ok("guest-sessions sessions=1");
        let _w = queue(Prog::Wsl, vec![one.clone(), Answer::fail(1, "no /proc"), one]);
        for reason in ["1 command", "cannot be counted", "1 command"] {
            pool.guest.pending_check = 0;
            pool.restart_if_pending();
            assert!(pool.guest.pending_wait.contains(reason));
            assert_eq!(pool.reclaim.restart_refusal.as_ref(), Some(&pool.guest.pending_wait));
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_restart_setup_left_pending_waits_while_a_job_runs_and_says_why_in_the_status_and_once_in_the_log() {
        use crate::prog::fake::{always, started, Answer};
        use crate::prog::Prog;
        crate::supervisor::contain::install_hook();
        let (mut pool, dir) = crate::supervisor::test_pool("guest-pending-job");
        let _w = always(Prog::Wsl, Answer::ok(""));
        let marker = pending_marker(&pool);
        pool.earlier.mark_first_look_done_with(0);
        // A job of the pool runs in the distro: no stop, the marker stays, the reason is kept for the status.
        pool.jobs.insert(1, Job::for_test("cp-1", 4_000_001, std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true))));
        pool.restart_if_pending();
        assert_eq!((started(Prog::Wsl), std::path::Path::new(&marker).exists(), pool.reclaim.closed.why()), (0, true, None));
        assert!(pool.guest.pending_wait.contains("jobs of this supervisor run in it"), "{}", pool.guest.pending_wait);
        assert!(pool.write_status()["distro_pending_restart_wait"].as_str().unwrap().contains("jobs of this supervisor"), "the status says why");
        // Asked again at a later look: the same no is not said again (`close_distro` says a refusal once).
        let said = pool.reclaim.restart_refusal.clone();
        assert_eq!(said.as_deref(), Some(pool.guest.pending_wait.as_str()));
        pool.guest.pending_check = 0;
        pool.restart_if_pending();
        assert_eq!((pool.reclaim.restart_refusal.clone(), started(Prog::Wsl)), (said, 0));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_restart_setup_left_pending_waits_while_what_an_earlier_supervisor_left_is_not_known_or_runs() {
        use crate::prog::fake::{always, started, Answer};
        use crate::prog::Prog;
        crate::supervisor::contain::install_hook();
        let (mut pool, dir) = crate::supervisor::test_pool("guest-pending-earlier");
        let _w = always(Prog::Wsl, Answer::ok(""));
        let marker = pending_marker(&pool);
        pool.earlier.mark_first_look_pending();
        pool.restart_if_pending();
        assert!(pool.guest.pending_wait.contains("not known yet"), "{}", pool.guest.pending_wait);
        pool.earlier.mark_first_look_done_with(1);
        pool.guest.pending_check = 0;
        pool.restart_if_pending();
        assert!(pool.guest.pending_wait.contains("units of an earlier supervisor still run"), "{}", pool.guest.pending_wait);
        assert_eq!((started(Prog::Wsl), std::path::Path::new(&marker).exists()), (0, true), "no stop, the marker stays");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_pending_restart_waits_for_jobs_and_for_someone_elses_session_and_after_a_failure_for_the_gap() {
        use crate::prog::fake::{always, queue, started, Answer};
        use crate::prog::Prog;
        crate::supervisor::contain::install_hook();
        let (mut pool, dir) = crate::supervisor::test_pool("guest-pending-sessions");
        pool.guest.owned = Some(wsl::Owner::this(&pool.cfg));
        let marker = pending_marker(&pool);
        pool.earlier.mark_first_look_done_with(0);
        pool.guest.ok = true;
        let exists = || std::path::Path::new(&marker).exists();
        // Someone else works in the distro: no stop, the marker stays, the status says how many.
        {
            let _w = always(Prog::Wsl, Answer::ok("guest-sessions sessions=2"));
            pool.restart_if_pending();
            assert_eq!((started(Prog::Wsl), exists(), pool.reclaim.closed.why()), (1, true, None), "only the count was asked");
            assert!(pool.guest.pending_wait.contains("2 command(s) of someone else run in the distro"), "{}", pool.guest.pending_wait);
            assert!(pool.write_status()["distro_pending_restart_wait"].as_str().unwrap().contains("someone else"));
        }
        // A count that cannot be read while the link is up is a no as well, not an unknown that passes.
        {
            let _w = always(Prog::Wsl, Answer::fail(1, "no /proc"));
            pool.guest.pending_check = 0;
            pool.restart_if_pending();
            assert_eq!((started(Prog::Wsl), exists()), (1, true));
            assert!(pool.guest.pending_wait.contains("cannot be counted"), "{}", pool.guest.pending_wait);
        }
        // Nobody there, but the stop itself fails: the marker stays, and the next look waits for the gap after a stop.
        {
            let _w = queue(Prog::Wsl, vec![Answer::ok("guest-sessions sessions=0"), Answer::fail(1, "boom")]);
            pool.guest.pending_check = 0;
            pool.restart_if_pending();
            assert_eq!((started(Prog::Wsl), exists()), (2, true), "a stop that failed keeps the marker");
            pool.guest.ok = true;
            pool.reclaim.closed.open();
            let _w = always(Prog::Wsl, Answer::ok("guest-sessions sessions=0"));
            pool.guest.pending_check = 0;
            pool.restart_if_pending();
            assert!(pool.guest.pending_wait.contains("less than 10 minutes ago"), "{}", pool.guest.pending_wait);
            assert_eq!((started(Prog::Wsl), exists()), (2, true), "the gap after a stop is a free refusal: it comes before the count, which is not asked again");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_restart_setup_left_pending_with_nothing_running_is_one_stop_the_marker_goes_and_the_guest_is_claimed_again() {
        use crate::prog::fake::{started, Answer};
        use crate::prog::Prog;
        crate::supervisor::contain::install_hook();
        let (mut pool, dir) = crate::supervisor::test_pool("guest-pending-go");
        pool.guest.owned = Some(wsl::Owner::this(&pool.cfg));
        let _w = crate::prog::fake::queue(Prog::Wsl, vec![Answer::ok("guest-sessions sessions=0"), Answer::ok("")]);
        let marker = pending_marker(&pool);
        pool.earlier.mark_first_look_done_with(0);
        pool.guest.ok = true;
        pool.restart_if_pending();
        assert_eq!(started(Prog::Wsl), 2, "the count of sessions, and one stop");
        assert!(!std::path::Path::new(&marker).exists(), "the marker is gone");
        assert!(!pool.guest.ok && pool.guest.owned.is_none() && pool.guest.pending_wait.is_empty(), "the guest is claimed again before it takes a job");
        assert_eq!(pool.reclaim.closed.why(), Some(wsl::DistroClosed::Restarting));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_pending_restart_asks_nothing_of_a_distro_whose_image_is_being_compacted_and_nothing_while_a_job_runs() {
        use crate::prog::fake::{queue, started, Answer};
        use crate::prog::Prog;
        crate::supervisor::contain::install_hook();
        let (mut pool, dir) = crate::supervisor::test_pool("guest-pending-busy");
        let _w = queue(Prog::Wsl, vec![Answer::ok("guest-sessions sessions=0")]);
        let marker = pending_marker(&pool);
        pool.earlier.mark_first_look_done_with(0);
        pool.guest.ok = true;
        // The image is being compacted on a worker: a command in the distro would boot the VM under diskpart.
        let (go, hold) = std::sync::mpsc::channel::<()>();
        pool.reclaim.distro_run = Some(Worker::start("compacting", move || {
            let _ = hold.recv();
            Ok(String::new())
        }));
        pool.restart_if_pending();
        pool.guest_due();
        assert_eq!(started(Prog::Wsl), 0, "no wsl start at all: the queue of answers is untouched");
        assert!(pool.guest.pending_wait.contains("compacted") && std::path::Path::new(&marker).exists());
        drop(go);
        pool.reclaim.distro_run = None;
        // A job of the pool runs: the free refusal comes before the count, which is not asked.
        pool.jobs.insert(1, Job::for_test("cp-1", 4_000_001, std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true))));
        pool.guest.pending_check = 0;
        pool.restart_if_pending();
        assert_eq!(started(Prog::Wsl), 0, "no wsl start while a job runs");
        assert!(pool.guest.pending_wait.contains("jobs of this supervisor"), "{}", pool.guest.pending_wait);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_pending_restart_requires_zero_sessions_even_after_two_missing_replies() {
        use crate::prog::fake::{always, queue, started, Answer};
        use crate::prog::Prog;
        crate::supervisor::contain::install_hook();
        let (mut pool, dir) = crate::supervisor::test_pool("guest-pending-proto");
        pool.guest.owned = Some(wsl::Owner::this(&pool.cfg));
        let marker = pending_marker(&pool);
        pool.earlier.mark_first_look_done_with(0);
        // The link is down for another reason than no answer (the protocol differs): the distro answers, so it is asked.
        pool.guest.ok = false;
        pool.guest.fails = 0;
        pool.guest.msg = "guest proto 1 != supervisor proto 2".into();
        pool.guest.linger = Some(crate::prog::other(crate::prog::system_tool("ping.exe")).args(["-n", "60", "127.0.0.1"]).stdout(std::process::Stdio::null()).spawn().unwrap());
        {
            let _w = always(Prog::Wsl, Answer::ok("guest-sessions sessions=1"));
            pool.restart_if_pending();
            assert_eq!((started(Prog::Wsl), std::path::Path::new(&marker).exists()), (1, true), "the count was asked, nothing was stopped");
            assert!(pool.guest.pending_wait.contains("1 command(s) of someone else run in the distro"), "{}", pool.guest.pending_wait);
            assert!(pool.guest.linger.is_none(), "the pool's own command that keeps the distro up is ended before it counts");
        }
        // A count that cannot be read is a no, said, and asked again.
        {
            let _w = always(Prog::Wsl, Answer::fail(1, "boom"));
            pool.guest.pending_check = 0;
            pool.restart_if_pending();
            assert!(pool.guest.pending_wait.contains("cannot be counted") && std::path::Path::new(&marker).exists(), "{}", pool.guest.pending_wait);
        }
        // A guest that is older than this program has no such command.
        {
            let _w = always(Prog::Wsl, Answer::fail(2, "error: unrecognized subcommand 'guest-sessions'"));
            pool.guest.pending_check = 0;
            pool.restart_if_pending();
            assert_eq!(pool.guest.pending_wait, wsl::GUEST_TOO_OLD);
        }
        // Missing sync replies do not excuse a missing count. Only a subsequent zero permits the restart.
        {
            let _w = queue(Prog::Wsl, vec![Answer::ok(""), Answer::ok("guest-sessions sessions=0"), Answer::ok("")]);
            pool.guest.fails = 2;
            pool.guest.pending_check = 0;
            pool.restart_if_pending();
            assert_eq!(started(Prog::Wsl), 1);
            assert!(std::path::Path::new(&marker).exists() && pool.guest.pending_wait.contains("cannot be counted"));
            pool.guest.pending_check = 0;
            pool.restart_if_pending();
            assert_eq!(started(Prog::Wsl), 3, "two counts and one stop");
            assert!(!std::path::Path::new(&marker).exists());
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_stop_by_any_path_clears_the_marker_of_the_restart_and_a_marker_that_stays_is_a_fault_not_a_stop_every_ten_minutes() {
        use crate::prog::fake::{always, started, Answer};
        use crate::prog::Prog;
        crate::supervisor::contain::install_hook();
        // A restart of a distro that does not answer.
        let (mut pool, dir) = crate::supervisor::test_pool("guest-marker-noanswer");
        pool.guest.owned = Some(wsl::Owner::this(&pool.cfg));
        let _w = always(Prog::Wsl, Answer::ok("guest-sessions sessions=0"));
        let marker = pending_marker(&pool);
        pool.earlier.mark_first_look_done_with(0);
        pool.guest.fails = 2;
        pool.restart_distro();
        assert!(!std::path::Path::new(&marker).exists(), "the restart it asked for has happened");
        // Compacting stopped it: the permit is taken from the closed hold, as the worker does.
        let marker = pending_marker(&pool);
        pool.reclaim.lift(&pool.cfg.state_dir);
        pool.reclaim.last_stop.set(0);
        pool.guest.owned = Some(wsl::Owner::this(&pool.cfg));
        let facts = pool.stop_facts(0);
        let closed = pool.reclaim.close_distro(&pool.cfg.state_dir, wsl::DistroClosed::Compacting, facts).unwrap();
        wsl::terminate_distro(&pool.cfg, &closed.stop(wsl::Sessions::Count(0)).unwrap()).unwrap();
        pool.reclaim.ended = true;
        pool.poll_distro();
        assert!(!std::path::Path::new(&marker).exists(), "a stop for compacting is a restart too");
        // A marker that cannot be removed (a folder stands where the file should be): said as a fault, and not stopped for again.
        let _ = std::fs::remove_dir_all(&dir);
        let (mut pool, dir) = crate::supervisor::test_pool("guest-marker-stuck");
        pool.guest.owned = Some(wsl::Owner::this(&pool.cfg));
        let marker = wsl::restart_marker(&pool.cfg);
        std::fs::create_dir_all(format!("{marker}/inside")).unwrap();
        pool.earlier.mark_first_look_done_with(0);
        pool.guest.fails = 2;
        let before = started(Prog::Wsl);
        pool.guest.pending_check = 0;
        pool.restart_if_pending();
        assert_eq!(started(Prog::Wsl) - before, 2, "one count and one stop");
        assert!(pool.guest.marker_stuck.as_deref().is_some_and(|s| s.contains("cannot be removed")));
        let w = crate::supervisor::attend::wants(&pool.write_status(), crate::supervisor::attend::Held::default());
        assert!(w.iter().any(|w| w.key == "distro:marker"), "an entry that needs a person");
        pool.reclaim.last_stop.set(0);
        pool.reclaim.lift(&pool.cfg.state_dir);
        pool.guest.pending_check = 0;
        pool.restart_if_pending();
        assert_eq!(started(Prog::Wsl) - before, 2, "no second stop for a marker that stays");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_distro_that_stops_answering_closes_spawns_and_is_restarted_once_nothing_runs_in_it() {
        assert!(distro_gone(true, &["x".into(), "Error code: Wsl/Service/E_UNEXPECTED".into()]));
        assert!(!distro_gone(false, &["Wsl/Service/E_UNEXPECTED".into()]) && !distro_gone(true, &["cargo: not found".into()]));
        assert_eq!((restart_due(2), restart_due(1), restart_due(5), restart_due(0)), (true, false, true, false));
    }
}
