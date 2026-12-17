//! A fault in one part of the supervisor stays in that part. Before, only the poll of the main loop
//! ran under `catch_unwind`: a panic in an event, in housekeeping or in the status ended the
//! program, and with it every running job (a slot reads end of input from the supervisor as "stop
//! now"). Now each concern (a module of `supervisor/`) runs its pass under `Pool::guard`: a panic
//! is logged with its message and place, counted, and the concern is left alone for 1, 2, 4 ...
//! minutes (at most 30) while the loop and the jobs go on. `status.json`, the overview and `doctor`
//! say which part failed, how often and with what.
//!
//! A part counts as well again only for a whole pass: success is a fact of the pass, never of one
//! call. Every `guard` and every panic caught anywhere (events, the runs of a round) is noted in
//! the `Pass`; `Pool::settle_pass`, once at the end of `cycle`, ends the streak of each part that
//! ran all its guarded pieces in the pass and had no panic in it, and of no other. A part that was
//! left alone, or whose only work was events, or that panicked in one of two pieces, keeps its
//! streak, so a lasting fault gets longer waits and reaches a person.
//!
//! One rule for every part (`settles`): a part settles by a whole clean pass of its guarded pieces. What
//! arrives as an event (the end of a job, a scale set's news) is never a piece of a pass and is never skipped:
//! its panic is counted for what it is about (`aside.rs`: `contained_item`) and not for the part, so the part
//! of the events that end a job (`Concern::Ends`) has no streak of its own, and what a person is told of it
//! comes from the items (`items_aside`, and the faults of the last day). A test keeps it whole: a part in
//! `CONCERNS` that nothing guards fails it unless it is `Concern::Ends`.

use super::*;
use std::any::Any;
use std::cell::RefCell;

/// The parts that are told apart: each is a module (or the work of one) of `supervisor/`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Concern {
    /// Runs to run again, notes on pull requests (`reruns.rs`), and what jobs ended with.
    Reruns,
    /// Free space on the drives jobs write to (`reclaim.rs`).
    Reclaim,
    /// How the pool learns of jobs: scale set listeners, polling (`listen.rs`, `poll.rs`).
    Listen,
    /// Reading what the scale sets want and setting how much each may take (`listen.rs`).
    Caps,
    /// Handing a changed token to the scale sets (`listen.rs`, `token.rs`).
    Token,
    /// Cancelling the runs a newer one replaced (`listen.rs`).
    Cancel,
    /// Planning and starting jobs (`launch.rs`).
    Launch,
    /// Closing jobs that went over their time or memory limit (`launch.rs`).
    Limits,
    /// What is done when a job ends, and when it asks for more memory (`launch.rs`).
    Ends,
    /// Job units an earlier supervisor left in the distro (`earlier.rs`).
    Leftovers,
    /// The link to the distro (`guest.rs`).
    Guest,
    /// The config file and discovery (`reload.rs`).
    Reload,
    /// The periodic chores (`housekeeping.rs`).
    Housekeeping,
    /// Writing `status.json` (`status.rs`).
    Status,
    /// Writing `attention.json` and calling the hook (`attend.rs`).
    Attention,
}

/// What fails on its own: a panic in one is not a reason for another to wait. The names say what each does.
pub(super) const CONCERNS: [Concern; 15] = [
    Concern::Reruns,
    Concern::Reclaim,
    Concern::Listen,
    Concern::Caps,
    Concern::Token,
    Concern::Cancel,
    Concern::Launch,
    Concern::Limits,
    Concern::Ends,
    Concern::Leftovers,
    Concern::Guest,
    Concern::Reload,
    Concern::Housekeeping,
    Concern::Status,
    Concern::Attention,
];

impl Concern {
    pub(super) fn name(self) -> &'static str {
        match self {
            Concern::Reruns => "reruns",
            Concern::Reclaim => "reclaim",
            Concern::Listen => "listen",
            Concern::Caps => "caps",
            Concern::Token => "token",
            Concern::Cancel => "cancel",
            Concern::Launch => "launch",
            Concern::Limits => "limits",
            Concern::Ends => "ends",
            Concern::Leftovers => "leftovers",
            Concern::Guest => "guest",
            Concern::Reload => "reload",
            Concern::Housekeeping => "housekeeping",
            Concern::Status => "status",
            Concern::Attention => "attention",
        }
    }

    fn index(self) -> usize {
        CONCERNS.iter().position(|c| *c == self).unwrap_or(0)
    }
}

const N: usize = CONCERNS.len();

/// The concern an event belongs to, for the one that handles it to be named when it panics.
pub(super) fn concern_of(ev: &Event) -> Concern {
    match ev {
        Event::Exit { .. } | Event::Need { .. } => Concern::Ends,
        Event::Set { .. } => Concern::Listen,
        Event::Offered { .. } => Concern::Cancel,
        Event::Job { .. } => Concern::Reruns,
    }
}

/// What an event is about, as an item is named (`aside.rs`).
pub(super) fn item_of(ev: &Event) -> String {
    match ev {
        Event::Exit { id, .. } | Event::Need { id, .. } => format!("job {id}"),
        Event::Set { idx, .. } => format!("scale set {idx}"),
        Event::Offered { repo } => format!("repo {repo}"),
        Event::Job { runner, .. } => format!("runner {runner}"),
    }
}

const FIRST_SKIP_SECS: u64 = 60;
const MAX_SKIP_SECS: u64 = 1800;

/// How long a concern is left alone after its `streak`-th failing pass in a row: 1, 2, 4, 8, 16
/// minutes, then 30. None after a clean pass (`streak` 0).
pub(super) fn skip_secs(streak: u32) -> u64 {
    if streak == 0 {
        return 0;
    }
    (FIRST_SKIP_SECS << (streak - 1).min(5)).min(MAX_SKIP_SECS)
}

/// How long an item that panicked is remembered without another panic (`aside.rs`): longer than the longest wait of a part that
/// is guarded, and the same for every item.
pub(super) const EVENT_QUIET_SECS: u64 = 2 * MAX_SKIP_SECS;

/// A failing pass in a row from this many is something a person is told of (`attention.json`).
pub(super) const ATTENTION_STREAK: u32 = 3;

/// Whether the `same`-th identical panic in a row is said in the log: the first, the third, and then
/// every hundredth (with its count). A fault that lasts is told of once and counted, not repeated
/// into a log that rotates at 8 MB.
pub(super) fn worth_a_line(same: u32) -> bool {
    same == 1 || same == 3 || (same > 3 && same % 100 == 0)
}

/// What one concern has had go wrong since the program started.
#[derive(Clone, Debug, Default, PartialEq)]
pub(super) struct Fault {
    /// Passes that panicked, all told.
    pub(super) failures: u32,
    /// Passes that panicked since the last clean one; sets the length of the wait.
    pub(super) streak: u32,
    pub(super) last: String,
    /// Where the last panic was (`file:line`).
    pub(super) at: String,
    /// How many panics in a row said the same thing in the same place (the last one included).
    pub(super) same: u32,
    /// When the last panic was (seconds since 1970).
    pub(super) when: u64,
    /// The concern is not run before this (monotonic seconds).
    pub(super) until: u64,
    /// When the last panic was (monotonic seconds).
    pub(super) last_mono: u64,
}

impl Fault {
    pub(super) fn due(&self, at_mono: u64) -> bool {
        at_mono >= self.until
    }

    pub(super) fn failed(&mut self, p: Panic, wall: u64, at_mono: u64) {
        self.failures += 1;
        self.streak += 1;
        self.same = if self.failures > 1 && self.last == p.message && self.at == p.at { self.same + 1 } else { 1 };
        self.last = p.message;
        self.at = p.at;
        self.when = wall;
        self.last_mono = at_mono;
        self.until = at_mono + skip_secs(self.streak);
    }

    pub(super) fn clean(&mut self) {
        self.streak = 0;
    }
}

/// Whether a streak ends with this pass, the same rule for every part: a guarded piece of it ran, none was left out, and nothing
/// panicked in the pass.
pub(super) fn settles(ran: bool, left_out: bool, panicked: bool) -> bool {
    ran && !left_out && !panicked
}

/// What happened to each concern since the pass was last settled.
#[derive(Default)]
struct Pass {
    /// A guarded piece of it ran and came back.
    ran: [bool; N],
    /// A guarded piece of it was not run (its wait was not over): the pass was not whole for it.
    left_out: [bool; N],
    /// Something of it panicked, wherever that was caught.
    panicked: [bool; N],
}

/// What every concern has had go wrong: the sub-struct of `Pool` for this.
#[derive(Default)]
pub(super) struct Contain {
    faults: [Fault; N],
    pass: Pass,
    /// The items a part set aside on their own (`aside.rs`).
    pub(super) items: Items,
}

impl Contain {
    /// Ends the pass at `at_mono`: the streak of each concern that `settles`, and of no other.
    /// Returns those. The next pass starts empty.
    pub(super) fn settle(&mut self, at_mono: u64) -> Vec<Concern> {
        let pass = std::mem::take(&mut self.pass);
        let well: Vec<Concern> = CONCERNS
            .iter()
            .copied()
            .filter(|c| {
                let i = c.index();
                settles(pass.ran[i], pass.left_out[i], pass.panicked[i])
            })
            .collect();
        for c in &well {
            self.faults[c.index()].clean();
        }
        self.items.forget_quiet(at_mono);
        well
    }

    /// The pass is dropped: it did not end the way a pass does, so nothing of it says a part is well.
    pub(super) fn abandon(&mut self) {
        self.pass = Pass::default();
    }

    pub(super) fn fault(&mut self, c: Concern) -> &mut Fault {
        &mut self.faults[c.index()]
    }

    pub(super) fn of(&self, c: Concern) -> &Fault {
        &self.faults[c.index()]
    }

    /// What `status.json` says: the concerns that failed at least once.
    pub(super) fn report(&self, at_mono: u64) -> Vec<serde_json::Value> {
        CONCERNS
            .iter()
            .filter(|c| self.of(**c).failures > 0)
            .map(|c| {
                let f = self.of(*c);
                serde_json::json!({"part": c.name(), "failures": f.failures, "failing": f.streak > 0, "streak": f.streak, "last": f.last, "where": f.at, "at": fmt_iso(f.when), "skipped_for_secs": f.until.saturating_sub(at_mono)})
            })
            .collect()
    }
}

/// A panic that was caught: what it said and where it was.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct Panic {
    pub(super) message: String,
    pub(super) at: String,
}

thread_local! {
    /// Where the last panic of this thread was, from the hook (the payload does not say).
    static WHERE: RefCell<String> = const { RefCell::new(String::new()) };
    /// How many `caught` calls this thread is inside: a panic then is turned into a value that is logged
    /// (by `Pool::fault`, with its count), so the hook says nothing of it.
    static INSIDE: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
    /// Tests: how many times the hook that was there before ours was run for a panic of this thread.
    #[cfg(test)]
    static PREVIOUS_HOOK_RAN: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

/// Whether a panic now would be caught by `caught`.
pub(super) fn contained_now() -> bool {
    INSIDE.with(|n| n.get() > 0)
}

/// Counts a `caught` call in, and out again whichever way it ends.
struct Inside;

impl Inside {
    fn enter() -> Inside {
        INSIDE.with(|n| n.set(n.get() + 1));
        Inside
    }
}

impl Drop for Inside {
    fn drop(&mut self) {
        INSIDE.with(|n| n.set(n.get().saturating_sub(1)));
    }
}

/// Notes where a panic happens, then lets the hook that was there go on (the log line, the ledger's
/// last write): not for a panic that is caught, which is said by `Pool::fault` once, with its count,
/// and needs no last write: the process goes on. Once.
pub(super) fn install_hook() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let before = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            let at = info.location().map(|l| format!("{}:{}", l.file(), l.line())).unwrap_or_default();
            WHERE.with(|w| *w.borrow_mut() = at);
            if !contained_now() {
                #[cfg(test)]
                PREVIOUS_HOOK_RAN.with(|n| n.set(n.get() + 1));
                before(info);
            }
        }));
    });
}

/// The words of a panic payload, on one line and not too long.
pub(super) fn message_of(payload: &(dyn Any + Send)) -> String {
    let text = payload.downcast_ref::<&str>().map(|s| s.to_string()).or_else(|| payload.downcast_ref::<String>().cloned()).unwrap_or_else(|| "a panic with no text".to_string());
    text.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(240).collect()
}

/// `f`, with a panic in it turned into a value.
pub(super) fn caught<T>(f: impl FnOnce() -> T) -> Result<T, Panic> {
    WHERE.with(|w| w.borrow_mut().clear());
    let inside = Inside::enter();
    let result = catch_unwind(AssertUnwindSafe(f)).map_err(|p| Panic { message: message_of(p.as_ref()), at: WHERE.with(|w| w.borrow().clone()) });
    // A test that reached a program nobody gave it a fake for (`prog.rs`) is not a part that failed: it is a
    // test that would have run on the real machine. It must not pass because the panic was contained.
    drop(inside);
    #[cfg(test)]
    if let Some(what) = crate::prog::reached() {
        drop(result);
        panic!("{what}");
    }
    result
}

impl Pool {
    /// Runs one pass of a concern: not at all while it is being left alone, and a panic in it is
    /// counted and logged and ends only this pass. `None`: it did not run or it panicked.
    pub(super) fn guard<T>(&mut self, c: Concern, f: impl FnOnce(&mut Pool) -> T) -> Option<T> {
        if !self.contain.of(c).due(mono()) {
            self.contain.pass.left_out[c.index()] = true;
            return None;
        }
        super::watchdog::part(c.name());
        match caught(|| f(&mut *self)) {
            Ok(v) => {
                self.contain.pass.ran[c.index()] = true;
                Some(v)
            }
            Err(p) => {
                self.fault(c, p);
                None
            }
        }
    }

    /// An event is handled by the concern it belongs to; a panic in it loses that event, not the loop, and is counted
    /// for what the event is about (`item_of`), not for the part: the next event of the part is handled as if nothing happened.
    pub(super) fn on_event(&mut self, ev: Event) {
        let (c, item) = (concern_of(&ev), item_of(&ev));
        self.contained_item(c, &item, |p| p.handle_event(ev));
    }

    /// The end of a pass of `cycle`: see the top of this file. No piece ends a streak by itself.
    pub(super) fn settle_pass(&mut self) {
        self.contain.settle(mono());
    }

    /// A panic of concern `c`: said in the log (the first time, the third and every hundredth of the same
    /// words in the same place), counted, and the concern left alone for a while. True when it was said.
    pub(super) fn fault(&mut self, c: Concern, p: Panic) -> bool {
        self.contain.pass.panicked[c.index()] = true;
        let f = self.contain.fault(c);
        f.failed(p, now(), mono());
        let said = worth_a_line(f.same);
        if said {
            log!("contain: the {} part panicked at {}: {} | failure {} ({} in a row, the same {} times); it is left alone for {}s and the pool goes on", c.name(), if f.at.is_empty() { "?" } else { &f.at }, f.last, f.failures, f.streak, f.same, f.until.saturating_sub(mono()));
        }
        said
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_wait_grows_from_a_minute_to_half_an_hour_and_ends_with_a_clean_pass() {
        assert_eq!((0..9).map(skip_secs).collect::<Vec<_>>(), vec![0, 60, 120, 240, 480, 960, 1800, 1800, 1800]);
        let mut f = Fault::default();
        let p = |m: &str| Panic { message: m.into(), at: "a.rs:1".into() };
        f.failed(p("one"), 1_800_000_000, 100);
        assert_eq!((f.failures, f.streak, f.until, f.due(159), f.due(160)), (1, 1, 160, false, true));
        f.failed(p("two"), 1_800_000_200, 200);
        assert_eq!((f.failures, f.streak, f.until, f.last.as_str()), (2, 2, 320, "two"));
        f.clean();
        f.failed(p("three"), 1_800_000_400, 400);
        assert_eq!((f.failures, f.streak, f.until), (3, 1, 460), "a clean pass in between: the wait starts again at a minute, the count of failures goes on");
    }

    #[test]
    fn a_fault_that_lasts_is_said_in_the_log_the_first_time_the_third_and_every_hundredth() {
        let said: Vec<u32> = (1..=305).filter(|n| worth_a_line(*n)).collect();
        assert_eq!(said, vec![1, 3, 100, 200, 300]);
        install_hook();
        let (mut pool, dir) = pool_of("lasting");
        let mut lines = 0;
        for _ in 0..305 {
            // The same words in the same place, as a persistent fault says them.
            let p = caught(|| -> () { panic!("the poll of the queue") }).unwrap_err();
            let p = Panic { message: p.message, at: "src/supervisor/listen.rs:1".into() };
            lines += usize::from(pool.fault(Concern::Listen, p));
        }
        // Before: a line a pass, and the hook's line, and a write of the test ledger, every time.
        assert_eq!((lines, pool.contain.of(Concern::Listen).failures, pool.contain.of(Concern::Listen).same), (5, 305, 305));
        // Other words, or another place, start the count again.
        assert!(pool.fault(Concern::Listen, Panic { message: "another".into(), at: "src/supervisor/listen.rs:1".into() }));
        assert_eq!(pool.contain.of(Concern::Listen).same, 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_panic_that_is_caught_is_known_to_the_hook_and_only_while_it_is() {
        install_hook();
        assert!(!contained_now());
        assert!(caught(|| contained_now()).unwrap(), "inside: the hook says nothing, `fault` does");
        assert!(caught(|| -> () { panic!("x") }).is_err());
        assert!(!contained_now(), "left again, whichever way the call ended");
        assert!(caught(|| caught(|| contained_now()).unwrap() && contained_now()).unwrap());
        // The hook that was there (the log's last words, the ledger's last write) is run for a panic that is
        // not caught and not for one that is: before, every contained panic wrote "panic: ..." and flushed.
        let ran = || PREVIOUS_HOOK_RAN.with(|n| n.get());
        let before = ran();
        assert!(caught(|| -> () { panic!("contained") }).is_err());
        assert_eq!(ran(), before, "a caught panic leaves the previous hook alone");
        assert!(std::panic::catch_unwind(|| -> () { panic!("not contained") }).is_err());
        assert_eq!(ran(), before + 1, "one that nothing catches goes to it");
    }

    #[test]
    fn a_payload_is_read_as_one_short_line_of_text() {
        install_hook();
        let e = caught(|| panic!("index out of bounds:\n  the len is {} but the index is {}", 3, 7)).unwrap_err();
        assert_eq!(e.message, "index out of bounds: the len is 3 but the index is 7");
        assert!(e.at.contains("contain.rs:"), "where it happened: {:?}", e.at);
        assert_eq!(caught(|| std::panic::panic_any(7u32)).unwrap_err().message, "a panic with no text");
        assert_eq!(caught(|| 5).unwrap(), 5);
        assert!(caught(|| panic!("{}", "x".repeat(1000))).unwrap_err().message.len() <= 240);
    }

    #[test]
    fn an_event_belongs_to_the_concern_that_handles_it() {
        let (id, tail) = (1, Vec::new());
        assert_eq!(concern_of(&Event::Exit { id, code: 0, end: None, tail, tests: None, refusal: None, failed: None }), Concern::Ends);
        assert_eq!(concern_of(&Event::Need { id, used_mb: 1 }), Concern::Ends);
        assert_eq!(concern_of(&Event::Offered { repo: "o/a".into() }), Concern::Cancel);
        assert_eq!(concern_of(&Event::Set { idx: 0, stats: None, err: None, note: String::new() }), Concern::Listen);
        assert_eq!(concern_of(&Event::Job { runner: "r".into(), repo: "o/a".into(), run_id: 1, result: String::new(), size: String::new(), event: String::new() }), Concern::Reruns);
        assert_eq!(CONCERNS.iter().map(|c| c.index()).collect::<Vec<_>>(), (0..CONCERNS.len()).collect::<Vec<_>>());
    }

    fn pool_of(tag: &str) -> (Pool, std::path::PathBuf) {
        test_pool(&format!("contain-{tag}"))
    }

    #[test]
    fn a_panic_in_one_part_is_counted_and_that_part_is_left_alone_while_the_others_go_on() {
        install_hook();
        let (mut pool, dir) = pool_of("guard");
        // Before: a panic here went up to the main loop and out of the program, and every job with it.
        assert_eq!(pool.guard(Concern::Reruns, |_| -> u32 { panic!("a run with no number") }), None);
        let f = pool.contain.of(Concern::Reruns).clone();
        assert_eq!((f.failures, f.streak, f.last.as_str()), (1, 1, "a run with no number"));
        assert!(f.at.contains("contain.rs:"), "{f:?}");
        // While it is left alone it does not run; the other parts do.
        let mut ran = false;
        assert_eq!(pool.guard(Concern::Reruns, |_| ran = true), None);
        assert!(!ran);
        assert_eq!(pool.guard(Concern::Status, |_| 7), Some(7));
        assert_eq!(pool.contain.of(Concern::Status).failures, 0);
        // After the wait it runs again; a clean whole pass ends the streak but not the count.
        pool.settle_pass();
        assert_eq!(pool.contain.of(Concern::Reruns).streak, 1, "the pass it panicked in does not end it");
        pool.contain.fault(Concern::Reruns).until = 0;
        assert_eq!(pool.guard(Concern::Reruns, |_| 1), Some(1));
        pool.settle_pass();
        let f = pool.contain.of(Concern::Reruns);
        assert_eq!((f.failures, f.streak), (1, 0));
        // What status.json says of it.
        let rows = pool.contain.report(mono());
        assert_eq!(rows.len(), 1);
        assert_eq!((rows[0]["part"].as_str(), rows[0]["failures"].as_u64(), rows[0]["failing"].as_bool()), (Some("reruns"), Some(1), Some(false)));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// One pass of a part with two guarded pieces, as `cycle` runs the listening one (the token
    /// follows, then the queue is read), and its end. `until = 0` is the wait having passed.
    fn two_pieces(pool: &mut Pool, second_panics: bool) {
        pool.guard(Concern::Listen, |_| ());
        pool.guard(Concern::Listen, |_| {
            if second_panics {
                panic!("the poll of the queue")
            }
        });
        pool.settle_pass();
    }

    /// What the failing part has: its streak, the wait it was given in seconds, and what needs a person.
    fn state_of(pool: &Pool, c: Concern) -> (u32, u64, Vec<String>) {
        let f = pool.contain.of(c);
        let wants = attend::wants(&serde_json::json!({"parts": pool.contain.report(mono())}), Held::default());
        (f.streak, f.until.saturating_sub(mono()), wants.into_iter().map(|w| w.key).collect())
    }

    /// The wait is within two seconds of `secs` (the clock moves while the test runs).
    fn about(wait: u64, secs: u64) -> bool {
        wait <= secs && wait + 2 >= secs
    }

    #[test]
    fn a_part_with_two_pieces_of_which_one_always_panics_waits_longer_each_time_and_is_told_of_at_the_third() {
        install_hook();
        let (mut pool, dir) = pool_of("two");
        for n in 1..=4u32 {
            pool.contain.fault(Concern::Listen).until = 0;
            two_pieces(&mut pool, true);
            let (streak, wait, wants) = state_of(&pool, Concern::Listen);
            // Before: the piece that does nothing wrong ran first, was clean, and ended the streak under the one that panicked.
            assert_eq!(streak, n, "pass {n}: the streak counts the failing passes in a row");
            assert!(about(wait, skip_secs(n)), "pass {n}: the wait is {wait}s, it should be {}s", skip_secs(n));
            assert_eq!(wants.contains(&"part:listen".to_string()), n >= ATTENTION_STREAK, "pass {n}: a person is told from the third failure in a row: {wants:?}");
        }
        // While it is left alone nothing of it runs, and nothing is cleared by that.
        two_pieces(&mut pool, true);
        assert_eq!(pool.contain.of(Concern::Listen).streak, 4);
        // A pass in which both pieces ran clean ends the streak, and only then.
        pool.contain.fault(Concern::Listen).until = 0;
        two_pieces(&mut pool, false);
        let (streak, wait, wants) = state_of(&pool, Concern::Listen);
        assert_eq!((streak, wait, wants.is_empty(), pool.contain.of(Concern::Listen).failures), (0, 0, true, 4));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_round_of_reruns_with_one_run_that_panics_every_round_is_a_failing_pass_each_time() {
        install_hook();
        let (mut pool, dir) = pool_of("rounds");
        pool.reruns.list = vec![Rerun::new("o/a".into(), 7, crate::outcome::Next::Back(crate::outcome::Why::Failed), 1), Rerun::new("o/a".into(), 8, crate::outcome::Next::Back(crate::outcome::Why::Failed), 1)];
        let mut went_on = 0;
        for n in 1..=3u32 {
            pool.contain.fault(Concern::Reruns).until = 0;
            // The round returns by itself (the panic of a run is caught inside it): the pass is still a failing one.
            let ran = pool.guard(Concern::Reruns, |p| {
                p.act_all(|_, r, _| {
                    if r.run_id == 7 {
                        panic!("run 7 has no jobs")
                    }
                    went_on += 1;
                    true
                })
            });
            assert_eq!(ran, Some(()), "the round itself returned");
            pool.settle_pass();
            let (streak, wait, wants) = state_of(&pool, Concern::Reruns);
            assert_eq!(streak, n, "round {n}: the streak counts the rounds in a row");
            assert!(about(wait, skip_secs(n)), "round {n}: the wait is {wait}s, it should be {}s", skip_secs(n));
            assert_eq!(wants.contains(&"part:reruns".to_string()), n >= ATTENTION_STREAK, "round {n}: {wants:?}");
        }
        assert_eq!((went_on, pool.reruns.list.iter().map(|r| (r.run_id, r.tries)).collect::<Vec<_>>()), (3, vec![(7, 3), (8, 0)]), "the other run was acted on in every round and both stay");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_pass_that_left_a_part_alone_or_only_handled_what_arrived_clears_nothing_of_it() {
        install_hook();
        let (mut pool, dir) = pool_of("skipped");
        pool.guard(Concern::Listen, |_| panic!("the poll of the queue"));
        pool.settle_pass();
        // A pass in which no piece of the part was reached and only an event of it came is no clean pass of it.
        pool.contained_item(Concern::Listen, "scale set 0", |_| ());
        pool.settle_pass();
        assert_eq!(pool.contain.of(Concern::Listen).streak, 1, "nothing of the part ran, so nothing says it is well");
        // An event handled while the part waits is not a pass of the part.
        pool.contained_item(Concern::Listen, "scale set 0", |_| ());
        pool.guard(Concern::Listen, |_| ());
        pool.settle_pass();
        assert_eq!(pool.contain.of(Concern::Listen).streak, 1, "the wait was not over and no piece ran");
        // The wait ends between two pieces of one pass: the second runs and the first did not, so the pass was not whole.
        pool.guard(Concern::Listen, |_| ());
        pool.contain.fault(Concern::Listen).until = 0;
        pool.guard(Concern::Listen, |_| ());
        pool.settle_pass();
        assert_eq!(pool.contain.of(Concern::Listen).streak, 1);
        // A panic in an event is counted for what the event is about (`aside.rs`), not for the part: a whole clean pass of the part
        // clears the part all the same, and the item keeps its own record.
        pool.contain.fault(Concern::Listen).until = 0;
        pool.guard(Concern::Listen, |_| ());
        pool.contained_item(Concern::Listen, "scale set 0", |_| panic!("an offer with no repository"));
        pool.settle_pass();
        assert_eq!(pool.contain.of(Concern::Listen).streak, 0);
        assert_eq!(pool.contain.items.get(Concern::Listen, "scale set 0").map(|a| a.failures), Some(1));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn one_rule_settles_every_part_a_whole_clean_pass_of_its_guarded_pieces() {
        assert!(settles(true, false, false));
        // Not when nothing of it ran, when a piece was left out, or when something panicked, however long ago the last panic was.
        assert!(!settles(false, false, false) && !settles(true, true, false) && !settles(true, false, true));
        assert!(EVENT_QUIET_SECS > MAX_SKIP_SECS, "an item is remembered for longer than the longest wait of a part that is guarded");
    }

    #[test]
    fn every_part_is_guarded_in_the_loop_except_the_one_that_only_handles_events_and_that_one_has_no_fault_of_its_own() {
        // Read from the files that run the loop: a part added to `CONCERNS` that nothing guards would never settle, and its fault
        // would stay in `attention.json` for ever. `Ends` is the one whose work arrives as events: they go through `contained_item`.
        let loop_code = [include_str!("mod.rs"), include_str!("housekeeping.rs")].concat();
        for c in CONCERNS {
            let guarded = loop_code.contains(&format!("guard(Concern::{c:?},"));
            assert!(guarded != (c == Concern::Ends), "{}: guarded in the loop = {guarded}: every part is, but the one that works on events only", c.name());
        }
        // Nothing of production counts a fault for it (a test-only path used to, which no event ever reached).
        let all_code = [include_str!("mod.rs"), include_str!("housekeeping.rs"), include_str!("launch.rs"), include_str!("listen.rs"), include_str!("reruns.rs"), include_str!("contain.rs")].concat();
        let production = all_code.split("#[cfg(test)]").next().unwrap_or("");
        assert!(!production.contains(".fault(Concern::Ends"), "a part-level fault of `Ends` is a path no event takes");
    }

    #[test]
    fn what_a_part_that_only_handles_events_gets_wrong_over_a_day_is_told_to_a_person_and_cleared_when_the_day_is_over() {
        install_hook();
        let (mut pool, dir) = pool_of("ends");
        let out = dir.join("hook.log");
        pool.cfg.host.on_attention = format!("echo %CI_POOL_ATTENTION% %CI_POOL_ATTENTION_KEY%>>\"{}\"", out.display());
        let attend_to = |pool: &mut Pool, at: u64| {
            let v = serde_json::json!({"items_aside": pool.contain.items.report(mono()), "faults_day": pool.contain.items.day_report(at)});
            pool.attention_pass(&v);
        };
        let kept = |pool: &Pool| crate::attention::load(&pool.cfg.state_dir).0.into_iter().map(|e| e.key).collect::<Vec<_>>();
        // Three ends of three jobs whose handler panics, hours apart (more than an item is remembered: the table forgets each
        // before the next). Before: only the log said it, and nothing a person reads did, however often it happened.
        let day = now();
        for (n, hours) in [(1u64, 0u64), (2, 3), (3, 6)] {
            let at = day + hours * 3600;
            pool.contain.items.failed(Concern::Ends, &format!("job {n}"), Panic { message: "an exit nobody expected".into(), at: "x.rs:1".into() }, at, mono());
            pool.contain.items.forget_quiet(mono() + EVENT_QUIET_SECS + 1);
            attend_to(&mut pool, at);
            assert_eq!(kept(&pool).contains(&"part:ends".to_string()), n >= 3, "after the {n}th, in {hours} h");
        }
        assert!(pool.contain.items.report(mono()).is_empty(), "the items themselves were forgotten");
        // A day after the first the count is two again and the entry is gone.
        attend_to(&mut pool, day + 25 * 3600);
        assert_eq!(kept(&pool), Vec::<String>::new(), "cleared");
        let t0 = Instant::now();
        let lines = loop {
            let text = std::fs::read_to_string(&out).unwrap_or_default();
            if text.lines().count() >= 2 || t0.elapsed() > Duration::from_secs(30) {
                thread::sleep(Duration::from_millis(400));
                break std::fs::read_to_string(&out).unwrap_or_default().lines().map(|l| l.trim().to_string()).collect::<Vec<_>>();
            }
            thread::sleep(Duration::from_millis(50));
        };
        assert_eq!(lines, vec!["appeared part:ends", "cleared part:ends"], "the hook heard each way once");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn parts_that_fail_on_their_own_do_not_hold_the_others_back() {
        install_hook();
        // The distro answers that there is none: nothing here starts anything of the machine (and one start of it that was not
        // told about would be a panic, not a pass: `prog.rs`).
        let _distro = crate::prog::fake::always(crate::prog::Prog::Wsl, crate::prog::fake::Answer::fail(1, "There is no distribution with the supplied name."));
        let (mut pool, dir) = pool_of("alone");
        pool.cfg.host.discovery = "scaleset".into();
        // Before: the token, the cancelling of replaced runs and the queue were one part, so a panic in either of
        // the first two put the queue away for up to half an hour and nothing was planned; closing the jobs over
        // their limits shared a part with starting them.
        assert_eq!(pool.guard(Concern::Token, |_| -> u8 { panic!("the token file") }), None);
        assert_eq!(pool.guard(Concern::Cancel, |_| -> u8 { panic!("the replaced run") }), None);
        assert_eq!(pool.guard(Concern::Limits, |_| -> u8 { panic!("a job with no start") }), None);
        for c in [Concern::Listen, Concern::Caps, Concern::Launch, Concern::Ends, Concern::Status, Concern::Attention] {
            assert!(pool.contain.of(c).due(mono()), "{} is not left alone for what another part did", c.name());
        }
        pool.settle_pass();
        pool.schedule();
        assert!(pool.contain.pass.ran[Concern::Listen.index()], "the queue was read");
        assert!(pool.contain.pass.ran[Concern::Caps.index()] && !pool.contain.pass.left_out[Concern::Caps.index()]);
        // And what a scale set may take is set when the queue could not be read.
        pool.settle_pass();
        pool.contain.fault(Concern::Listen).until = mono() + 600;
        pool.schedule();
        assert!(pool.contain.pass.left_out[Concern::Listen.index()] && pool.contain.pass.ran[Concern::Caps.index()], "the caps do not wait for the queue's wait");
        assert_eq!(crate::prog::fake::started(crate::prog::Prog::Wsl), 0, "a pool whose distro is not there does not start the distro's programs");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn what_needs_a_person_is_left_alone_while_it_keeps_failing_like_any_part_and_not_asked_for_at_every_pass() {
        install_hook();
        let (mut pool, dir) = pool_of("attention");
        // Before: it ran as an event, which is never skipped, so a part that kept failing logged and flushed in every pass.
        pool.contain.fault(Concern::Attention).until = mono() + 600;
        pool.report();
        assert!(pool.contain.pass.left_out[Concern::Attention.index()] && !pool.contain.pass.ran[Concern::Attention.index()]);
        pool.settle_pass();
        pool.contain.fault(Concern::Attention).until = 0;
        pool.report();
        assert!(pool.contain.pass.ran[Concern::Attention.index()] && !pool.contain.pass.left_out[Concern::Attention.index()]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn what_is_handled_as_it_arrives_is_handled_even_while_its_part_is_left_alone() {
        install_hook();
        let (mut pool, dir) = pool_of("event");
        // A job ends that the pool does not know: nothing to do, nothing wrong.
        pool.on_event(Event::Exit { id: 9, code: 0, end: None, tail: Vec::new(), tests: None, refusal: None, failed: None });
        assert_eq!(pool.contain.of(Concern::Ends).failures, 0);
        // The handler of an event panics: counted for its part, and the next event is handled all the same.
        pool.contained_item(Concern::Listen, "scale set 0", |_| panic!("listener gone"));
        assert_eq!(pool.contain.of(Concern::Listen).failures, 0, "counted for what it is about and not for the part");
        assert_eq!(pool.contain.items.get(Concern::Listen, "scale set 0").map(|a| a.last.as_str()), Some("listener gone"));
        let mut handled = false;
        pool.contained_item(Concern::Listen, "scale set 0", |_| handled = true);
        assert!(handled, "an event is not asked for again, so it is not skipped");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
