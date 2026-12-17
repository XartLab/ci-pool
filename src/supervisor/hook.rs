//! The command `[host] on_attention` names, run once for each change of what needs a person
//! (`attend.rs` decides what changed and writes `attention.json`; nothing is told before the file holds it).
//!
//! It is a command a person wrote and the pool must not be hurt by it: it gets no environment but the
//! allow-listed one (`attention::HOOK_INHERITS`, `[host] attention_env`), at most `HOOK_PER_MINUTE` calls are made in a
//! minute (what comes beyond is one call that says how many), the calls wait in a bounded queue for one worker thread,
//! each is limited in time and in what it may print, a panic while one is made ready or run is contained, and a worker
//! that is gone is started again.

use super::*;
use crate::attention::{self, Entry};
use crate::util::Ran;
use std::collections::VecDeque;
use std::os::windows::process::CommandExt;
use std::process::Command;
use std::sync::mpsc::{sync_channel, Receiver, SyncSender, TrySendError};

const NO_WINDOW: u32 = 0x0800_0000;

/// The most the hook may take for one call.
pub(super) const HOOK_LIMIT_SECS: u64 = 30;
/// At most this many calls start in `HOOK_WINDOW_SECS`; what comes beyond is one call that says how many.
pub(super) const HOOK_PER_MINUTE: usize = 6;
pub(super) const HOOK_WINDOW_SECS: u64 = 60;
/// Calls that wait for the worker (one runs for up to `HOOK_LIMIT_SECS`); one that finds it full is counted as one of the "more".
pub(super) const HOOK_QUEUE: usize = 16;
/// The event of the call that says how many changes the others left out (`CI_POOL_ATTENTION=more`).
pub(super) const MORE: &str = "more";

/// A change the hook is to hear.
pub(super) struct Call {
    pub(super) command: String,
    /// `[host] attention_env`: the names of the pool's variables it is given besides the allow-list.
    pub(super) listed: Vec<String>,
    pub(super) event: &'static str,
    pub(super) entry: Entry,
    /// How many changes the call stands for: 1, and N for the call that says "and N more".
    pub(super) stands_for: usize,
}

/// How many calls of a minute are made, and what is held back.
#[derive(Default, Debug)]
pub(super) struct Pacer {
    /// When the calls of the last `HOOK_WINDOW_SECS` were made.
    sent: VecDeque<u64>,
    /// Changes not told one by one so far, which the next call that is made says.
    held: usize,
}

/// What the pacer lets through for `n` changes.
#[derive(Debug, PartialEq)]
pub(super) struct Plan {
    /// The first this many changes are told one by one.
    pub(super) each: usize,
    /// One more call that says "and N more" (0: none).
    pub(super) more: usize,
}

impl Pacer {
    /// What may be made now at time `at` for `n` new changes. The rest is held and said as one call as soon as a
    /// call may be made again, so that nothing is lost and the hook is never called more than `HOOK_PER_MINUTE` times a minute.
    pub(super) fn admit(&mut self, at: u64, n: usize) -> Plan {
        while self.sent.front().is_some_and(|t| at >= t + HOOK_WINDOW_SECS) {
            self.sent.pop_front();
        }
        let budget = HOOK_PER_MINUTE.saturating_sub(self.sent.len());
        if self.held == 0 && n <= budget {
            self.sent.extend(std::iter::repeat_n(at, n));
            return Plan { each: n, more: 0 };
        }
        if budget == 0 {
            self.held += n;
            return Plan { each: 0, more: 0 };
        }
        // One of the calls left is the one that says how many were left out.
        let each = n.min(budget - 1);
        let more = n - each + self.held;
        self.held = 0;
        self.sent.extend(std::iter::repeat_n(at, each + usize::from(more > 0)));
        Plan { each, more }
    }

    /// Calls that were made ready and not taken by the worker (its queue was full): they are among the "more".
    pub(super) fn refused(&mut self, n: usize) {
        self.held += n;
    }

    #[cfg(test)]
    pub(super) fn held(&self) -> usize {
        self.held
    }
}

/// The call that says how many changes were not told one by one.
pub(super) fn more_call(command: &str, listed: &[String], n: usize, at: u64) -> Call {
    let message = format!("and {n} more change{} in what needs a person: see attention.json (or run `ci-pool`)", if n == 1 { "" } else { "s" });
    Call { command: command.into(), listed: listed.into(), event: MORE, entry: Entry { key: MORE.into(), since: at, message, fix: "run: ci-pool".into() }, stands_for: n }
}

/// The hook's side of `Pool`: the pacer, and the worker (started at the first call, again when it is gone).
#[derive(Default)]
pub(super) struct Hook {
    tx: Option<SyncSender<Call>>,
    pacer: Pacer,
    /// How many times a worker was found gone.
    pub(super) restarted: u32,
}

/// What `offer` found.
#[derive(Debug, PartialEq)]
pub(super) enum Offered {
    Taken,
    /// The queue is full.
    Full,
    /// The worker is gone.
    Gone,
}

/// `call` to the worker behind `tx`, without waiting.
pub(super) fn offer(tx: &SyncSender<Call>, call: Call) -> (Offered, Option<Call>) {
    match tx.try_send(call) {
        Ok(()) => (Offered::Taken, None),
        Err(TrySendError::Full(c)) => (Offered::Full, Some(c)),
        Err(TrySendError::Disconnected(c)) => (Offered::Gone, Some(c)),
    }
}

/// The worker: each call is made ready and run inside `caught`, so a panic in either loses that call and not the
/// worker. `run` is what a call is (a command, in life).
pub(super) fn serve(rx: Receiver<Call>, run: impl Fn(&Call) -> Result<Ran, String>) {
    for call in rx {
        match caught(|| run(&call)) {
            Ok(Ok(o)) if o.code == Some(0) => {}
            Ok(Ok(o)) => log!("on_attention: the hook for {} {} ended with {:?}", call.event, call.entry.key, o.code),
            Ok(Err(e)) => log!("on_attention: the hook for {} {}: {e} (stopped after {HOOK_LIMIT_SECS}s at most)", call.event, call.entry.key),
            Err(p) => log!("on_attention: the hook for {} {} panicked: {} ({})", call.event, call.entry.key, p.message, p.at),
        }
    }
}

/// The command line of the hook for one change: through the command interpreter, with the words
/// of the change in the environment. No part of the entry is part of the command line.
pub(super) fn hook_command(call: &Call) -> Command {
    hook_command_in(&call.command, call.event, &call.entry, &call.listed, std::env::vars_os().filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?))))
}

/// `hook_command` for an environment of these variables. The hook is a command a person wrote: it starts with an empty
/// environment and gets of the pool's only what `attention::hook_inherits` lets through (the pool's environment
/// holds the GitHub token when the service was given one) and then the words of the change.
pub(super) fn hook_command_in(line: &str, event: &str, e: &Entry, listed: &[String], env: impl IntoIterator<Item = (String, String)>) -> Command {
    let mut c = crate::prog::other("cmd.exe");
    c.arg("/C").raw_arg(line).creation_flags(NO_WINDOW).env_clear();
    for (k, v) in attention::hook_environment(env, listed) {
        c.env(k, v);
    }
    for (k, v) in attention::hook_env(event, e) {
        c.env(k, v);
    }
    c
}

fn run_call(call: &Call) -> Result<Ran, String> {
    wsl::run_with(hook_command(call), None, Duration::from_secs(HOOK_LIMIT_SECS))
}

fn start_worker() -> SyncSender<Call> {
    let (tx, rx) = sync_channel::<Call>(HOOK_QUEUE);
    thread::spawn(move || serve(rx, run_call));
    tx
}

impl Hook {
    /// Tells the hook of `changes` (`(event, entry)`, in order) at time `at`: as many one by one as the pacer lets
    /// through, and one call that says how many were left out.
    pub(super) fn tell(&mut self, at: u64, command: &str, listed: &[String], changes: Vec<(&'static str, Entry)>) {
        let plan = self.pacer.admit(at, changes.len());
        let mut calls: Vec<Call> = changes.into_iter().take(plan.each).map(|(event, entry)| Call { command: command.into(), listed: listed.into(), event, entry, stands_for: 1 }).collect();
        if plan.more > 0 {
            calls.push(more_call(command, listed, plan.more, at));
        }
        for call in calls {
            if let Some(refused) = self.send(call) {
                // A call that is not made is one of the "more" of a later one.
                self.pacer.refused(refused.stands_for);
            }
        }
    }

    /// `call` to the worker; the call when it could not be made (the queue is full), and a worker found gone is started again.
    fn send(&mut self, call: Call) -> Option<Call> {
        let tx = self.tx.get_or_insert_with(start_worker);
        match offer(tx, call) {
            (Offered::Taken, _) => None,
            (Offered::Full, c) => c,
            (Offered::Gone, c) => {
                self.restarted += 1;
                log!("on_attention: the hook's worker was gone: started again ({} time{})", self.restarted, if self.restarted == 1 { "" } else { "s" });
                let tx = start_worker();
                let (o, c) = c.map(|c| offer(&tx, c)).unwrap_or((Offered::Taken, None));
                self.tx = Some(tx);
                if o == Offered::Taken { None } else { c }
            }
        }
    }

    #[cfg(test)]
    pub(super) fn with_worker(tx: SyncSender<Call>) -> Hook {
        Hook { tx: Some(tx), pacer: Pacer::default(), restarted: 0 }
    }

    #[cfg(test)]
    pub(super) fn held(&self) -> usize {
        self.pacer.held()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    fn entry(key: &str) -> Entry {
        Entry { key: key.into(), since: 1_800_000_000, message: format!("{key} is wrong"), fix: "fix it".into() }
    }

    fn changes(n: usize) -> Vec<(&'static str, Entry)> {
        (0..n).map(|i| ("appeared", entry(&format!("k{i}")))).collect()
    }

    #[test]
    fn at_most_six_calls_are_made_in_a_minute_and_the_rest_is_one_call_that_says_how_many() {
        let mut p = Pacer::default();
        // Ten changes at once: five told, one that says "and 5 more": six calls.
        assert_eq!(p.admit(100, 10), Plan { each: 5, more: 5 });
        // Another three in the same minute: no call may be made, and they are held.
        assert_eq!(p.admit(110, 3), Plan { each: 0, more: 0 });
        assert_eq!(p.admit(159, 2), Plan { each: 0, more: 0 });
        assert_eq!(p.held(), 5);
        // The minute is over: what was held is said first, as one call, and a new change is told as it is.
        assert_eq!(p.admit(160, 1), Plan { each: 1, more: 5 });
        assert_eq!(p.held(), 0);
        // Few changes are all told one by one.
        let mut q = Pacer::default();
        assert_eq!(q.admit(0, 2), Plan { each: 2, more: 0 });
        assert_eq!(q.admit(30, 4), Plan { each: 4, more: 0 });
        assert_eq!(q.admit(31, 1), Plan { each: 0, more: 0 }, "the seventh call of the minute is held");
        // Nothing new, only what was held: one call that says so.
        assert_eq!(q.admit(61, 0), Plan { each: 0, more: 1 });
        assert_eq!(q.held(), 0);
    }

    #[test]
    fn a_burst_makes_no_more_than_six_calls_however_many_passes_it_takes_and_loses_none_of_the_count() {
        let mut q = Pacer::default();
        let (mut calls, mut said) = (Vec::new(), 0usize);
        let mut happened = 0;
        // Whatever was held is said as soon as a call may be made: what was told, what was said in a count and what is
        // held still add up to what happened, and no minute holds more than six calls.
        for (i, n) in [4usize, 4, 4, 0, 0, 7, 0, 0, 0, 0].iter().enumerate() {
            let at = i as u64 * 20;
            happened += n;
            let plan = q.admit(at, *n);
            said += plan.each + plan.more;
            for _ in 0..(plan.each + usize::from(plan.more > 0)) {
                calls.push(at);
            }
        }
        for t in calls.iter() {
            assert!(calls.iter().filter(|u| **u >= *t && **u < *t + HOOK_WINDOW_SECS).count() <= HOOK_PER_MINUTE, "more than {HOOK_PER_MINUTE} calls in the minute from {t}: {calls:?}");
        }
        assert_eq!(said + q.held(), happened, "every change was told, said in a count, or is still held: {calls:?}");
    }

    #[test]
    fn a_full_queue_does_not_hold_the_pool_and_what_it_refuses_is_counted_as_more() {
        let (tx, rx) = sync_channel::<Call>(1);
        let mut hook = Hook::with_worker(tx);
        // Nobody takes calls from `rx`: one waits, the rest are refused at once.
        let t0 = Instant::now();
        hook.tell(100, "echo", &[], changes(3));
        assert!(t0.elapsed() < Duration::from_secs(1));
        assert_eq!(rx.try_iter().map(|c| c.entry.key).collect::<Vec<_>>(), vec!["k0"]);
        assert_eq!(hook.held(), 2, "two were refused: they are said by the next call that is made");
        assert_eq!(offer(&sync_channel::<Call>(0).0, more_call("c", &[], 2, 1)).0, Offered::Full);
        drop(rx);
    }

    #[test]
    fn a_worker_that_is_gone_is_started_again_and_the_call_that_found_it_gone_is_made() {
        let (mut pool, dir) = crate::supervisor::test_pool("hook-gone");
        let out = dir.join("hook.log");
        pool.cfg.host.on_attention = format!("echo %CI_POOL_ATTENTION% %CI_POOL_ATTENTION_KEY%>>\"{}\"", out.display());
        // A worker whose thread ended (a panic outside the part that is caught, in life): nobody reads its queue.
        let (tx, rx) = sync_channel::<Call>(HOOK_QUEUE);
        drop(rx);
        pool.attend.hook = Hook::with_worker(tx);
        pool.attention_pass(&serde_json::json!({"token_rejected": {"last": ""}}));
        let lines = wait_for_lines(&out, 1);
        assert_eq!(lines, vec!["appeared github:token"], "before, a dead worker took every later call without a word");
        assert_eq!(pool.attend.hook.restarted, 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn what_the_pacer_held_back_is_told_in_the_next_pass_though_nothing_changed() {
        let (mut pool, dir) = crate::supervisor::test_pool("hook-flush");
        pool.cfg.host.on_attention = "echo x".into();
        let (tx, rx) = sync_channel::<Call>(HOOK_QUEUE);
        pool.attend.hook = Hook::with_worker(tx);
        // A burst of changes uses the minute's calls up; the seventh is held back.
        pool.attend.hook.tell(100, "echo x", &[], changes(HOOK_PER_MINUTE));
        pool.attend.hook.tell(101, "echo x", &[], changes(1));
        assert_eq!(pool.attend.hook.held(), 1);
        assert_eq!(rx.try_iter().count(), HOOK_PER_MINUTE);
        // Before: `tell` returned at once when nothing had changed, so the held change was said only when another one happened.
        pool.tell(100 + HOOK_WINDOW_SECS + 1, &crate::attention::Changes::default());
        let said: Vec<(&str, usize)> = rx.try_iter().map(|c| (c.event, c.stands_for)).collect();
        assert_eq!(said, vec![(MORE, 1)], "one call says what was left out");
        assert_eq!(pool.attend.hook.held(), 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn wait_for_lines(path: &std::path::Path, n: usize) -> Vec<String> {
        let t0 = Instant::now();
        loop {
            let text = std::fs::read_to_string(path).unwrap_or_default();
            if text.lines().count() >= n || t0.elapsed() > Duration::from_secs(30) {
                return text.lines().map(|l| l.trim().to_string()).collect();
            }
            thread::sleep(Duration::from_millis(50));
        }
    }

    #[test]
    fn a_panic_in_making_a_call_ready_or_running_it_loses_that_call_and_not_the_worker() {
        crate::supervisor::contain::install_hook();
        let seen = Arc::new(Mutex::new(Vec::<String>::new()));
        let (tx, rx) = sync_channel::<Call>(HOOK_QUEUE);
        let record = seen.clone();
        // The first call is the one that makes the command ready and panics (`hook_command` is inside what is caught).
        let worker = thread::spawn(move || {
            serve(rx, |c| {
                if c.entry.key == "k0" {
                    panic!("the command could not be made ready");
                }
                record.lock().unwrap().push(c.entry.key.clone());
                Ok(Ran { code: Some(0), stdout: vec![], stderr: vec![], dropped: 0 })
            })
        });
        for (event, entry) in changes(3) {
            tx.send(Call { command: "x".into(), listed: vec![], event, entry, stands_for: 1 }).unwrap();
        }
        drop(tx);
        worker.join().expect("the worker thread survived the panic");
        assert_eq!(*seen.lock().unwrap(), vec!["k1", "k2"], "the calls after the one that panicked were run by the same worker");
    }

    #[test]
    fn the_hook_runs_with_the_allow_listed_environment_and_nothing_else() {
        let (_, dir) = crate::supervisor::test_pool("hook-env");
        let out = dir.join("env.txt");
        let call = |listed: &[&str]| Call { command: format!("set>\"{}\"", out.display()), listed: listed.iter().map(|s| s.to_string()).collect(), event: "appeared", entry: entry("github:token"), stands_for: 1 };
        let names = |text: &str| text.lines().filter_map(|l| l.split_once('=').map(|(k, _)| k.to_ascii_uppercase())).filter(|k| !k.is_empty()).collect::<std::collections::BTreeSet<_>>();
        // The environment of this process is not small (cargo's, the machine's): none of it but the allow-list reaches the command.
        let o = run_call(&call(&[])).unwrap();
        assert_eq!(o.code, Some(0));
        let got = names(&std::fs::read_to_string(&out).unwrap_or_default());
        for must in ["PATH", "SYSTEMROOT", "CI_POOL_ATTENTION", "CI_POOL_ATTENTION_KEY", "CI_POOL_ATTENTION_MESSAGE"] {
            assert!(got.contains(must), "{must} is in what the hook sees: {got:?}");
        }
        let allowed = |k: &str| attention::hook_inherits(k, &[]) || k == "CI_POOL_ATTENTION" || k == "PROMPT";
        let extra: Vec<&String> = got.iter().filter(|k| !allowed(k)).collect();
        assert!(extra.is_empty(), "variables the hook got that nothing allowed: {extra:?}");
        assert!(!got.contains("COMPUTERNAME"));
        // A name a person lists is inherited, and only that one.
        let _ = std::fs::remove_file(&out);
        run_call(&call(&["computername"])).unwrap();
        let got = names(&std::fs::read_to_string(&out).unwrap_or_default());
        assert!(got.contains("COMPUTERNAME"), "{got:?}");
        let extra: Vec<&String> = got.iter().filter(|k| !allowed(k) && *k != "COMPUTERNAME").collect();
        assert!(extra.is_empty(), "{extra:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn hook_command_in_gives_the_words_of_the_change_after_the_allow_list() {
        let e = Entry { key: "github:token".into(), since: 1_800_000_000, message: "m".into(), fix: "f".into() };
        let env = ["PATH", "GH_TOKEN", "GITHUB_TOKEN", "NPM_AUTH", "USERPROFILE"].map(|k| (k.to_string(), format!("v-{k}")));
        let c = hook_command_in("echo", "appeared", &e, &[], env);
        let envs: std::collections::BTreeMap<String, Option<String>> = c.get_envs().map(|(k, v)| (k.to_string_lossy().into_owned(), v.map(|v| v.to_string_lossy().into_owned()))).collect();
        assert_eq!(envs.keys().map(|k| k.as_str()).filter(|k| !k.starts_with("CI_POOL_")).collect::<Vec<_>>(), vec!["PATH", "USERPROFILE"]);
        assert_eq!(envs.get("CI_POOL_ATTENTION_KEY"), Some(&Some("github:token".to_string())));
    }
}
