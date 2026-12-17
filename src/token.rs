//! The GitHub token the pool talks with, read again when GitHub refuses it. The token was read once
//! at start, so a rotation (a new `gh auth login`, a replaced personal token) left every call a 401
//! for ever. Now a 401 makes the pool read its source again, at most once a minute; while GitHub
//! keeps refusing, the refusal is said (`status.json`, the overview, `doctor`, `attention.json`)
//! with the fix. The token itself is never logged or shown, only whether it changed.

use crate::log;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, RwLock};

/// The least time between two reads of the source after a 401.
pub const REREAD_GAP_SECS: u64 = 60;

/// Whether the source is read again now: it never was since a 401, or the gap has passed.
pub fn reread_due(last_try: Option<u64>, at: u64) -> bool {
    last_try.is_none_or(|t| at >= t + REREAD_GAP_SECS)
}

/// What the pool says while GitHub refuses its token.
#[derive(Clone, Debug, PartialEq)]
pub struct Rejected {
    /// Since when (seconds since 1970): the first 401 with no good answer since.
    pub since: u64,
    /// How many times the source was read again meanwhile.
    pub tries: u32,
    /// What the last read of the source gave, in words (never the token).
    pub last: String,
}

#[derive(Default)]
struct Tries {
    last_try: Option<u64>,
    count: u32,
    last: String,
}

type Source = Box<dyn Fn() -> Result<String, String> + Send + Sync>;

pub struct Token {
    value: RwLock<String>,
    source: Source,
    /// Bumped when the token changed: holders of a copy (scale set clients) take the new one.
    generation: AtomicU64,
    /// Seconds since 1970 of the first 401 that no good answer has followed; 0: none.
    rejected_since: AtomicU64,
    tries: Mutex<Tries>,
}

impl Token {
    pub fn new(first: String, source: impl Fn() -> Result<String, String> + Send + Sync + 'static) -> Token {
        Token { value: RwLock::new(first), source: Box::new(source), generation: AtomicU64::new(0), rejected_since: AtomicU64::new(0), tries: Mutex::new(Tries::default()) }
    }

    pub fn get(&self) -> String {
        self.value.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub fn generation(&self) -> u64 {
        self.generation.load(Ordering::Relaxed)
    }

    /// An answer came back with `status` at time `at`. Any answer but a 401 shows the token is
    /// taken; a 401 makes the pool read the source again, if the gap since the last read has
    /// passed, and use what it finds when that differs.
    pub fn saw(&self, status: u16, at: u64) {
        if status != 401 {
            if self.rejected_since.load(Ordering::Relaxed) != 0 {
                self.rejected_since.store(0, Ordering::Relaxed);
                *self.tries.lock().unwrap_or_else(|e| e.into_inner()) = Tries::default();
                log!("token: GitHub takes it again");
            }
            return;
        }
        let _ = self.rejected_since.compare_exchange(0, at.max(1), Ordering::Relaxed, Ordering::Relaxed);
        // This read is claimed under the lock, and made without it: the source is a program that can
        // hang, and `rejected()` (read by the main loop for every status) needs the same lock. Another
        // thread's read under way is reason enough not to read it too.
        {
            let Ok(mut t) = self.tries.try_lock() else { return };
            if !reread_due(t.last_try, at) {
                return;
            }
            t.last_try = Some(at);
            t.count += 1;
        }
        let last = match (self.source)() {
            Ok(new) if new != self.get() => {
                *self.value.write().unwrap_or_else(|e| e.into_inner()) = new;
                self.generation.fetch_add(1, Ordering::Relaxed);
                log!("token: GitHub refused it (401); the source was read again and gave a different one, which is used from now");
                "read again: a different token, used from now".to_string()
            }
            Ok(_) => {
                log!("token: GitHub refused it (401); the source was read again and gave the same token");
                "read again: the same token GitHub refused (a token set in the service's GH_TOKEN does not change while the pool runs)".to_string()
            }
            Err(e) => {
                let last = format!("read again: {e}");
                log!("token: GitHub refused it (401); {last}");
                last
            }
        };
        self.tries.lock().unwrap_or_else(|e| e.into_inner()).last = last;
    }

    /// Set while GitHub refuses the token.
    pub fn rejected(&self) -> Option<Rejected> {
        let since = self.rejected_since.load(Ordering::Relaxed);
        if since == 0 {
            return None;
        }
        let t = self.tries.lock().unwrap_or_else(|e| e.into_inner());
        Some(Rejected { since, tries: t.count, last: t.last.clone() })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;
    use std::sync::Arc;

    /// A token whose source answers from a list, one per read, and counts its reads.
    fn token_of(first: &str, answers: Vec<Result<String, String>>) -> (Token, Arc<AtomicUsize>) {
        let reads = Arc::new(AtomicUsize::new(0));
        let (n, list) = (reads.clone(), Mutex::new(answers.into_iter()));
        let t = Token::new(first.into(), move || {
            n.fetch_add(1, Ordering::Relaxed);
            list.lock().unwrap().next().unwrap_or(Err("no more answers".into()))
        });
        (t, reads)
    }

    #[test]
    fn a_source_that_hangs_holds_nothing_the_main_loop_needs() {
        let (started, stuck) = (std::sync::mpsc::channel::<()>(), std::sync::mpsc::channel::<()>());
        let (started_tx, stuck_rx) = (started.0, Mutex::new(stuck.1));
        let t = Arc::new(Token::new("old".into(), move || {
            let _ = started_tx.send(());
            // A `gh` that does not answer: the read ends only when the test lets it.
            let _ = stuck_rx.lock().unwrap().recv_timeout(std::time::Duration::from_secs(30));
            Ok("new".into())
        }));
        let reader = { let t = t.clone(); std::thread::spawn(move || t.saw(401, 1_000)) };
        started.1.recv_timeout(std::time::Duration::from_secs(10)).expect("the source is being read");
        // Before: the read held the lock `rejected()` takes, so the main loop's status hung with it.
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        { let t = t.clone(); std::thread::spawn(move || { let _ = done_tx.send(t.rejected()); }); }
        let r = done_rx.recv_timeout(std::time::Duration::from_secs(5)).expect("rejected() answers while the source is read").expect("it is rejected");
        assert_eq!((r.since, r.tries), (1_000, 1));
        // A second 401 meanwhile reads nothing: one read is under way.
        t.saw(401, 1_001);
        stuck.0.send(()).unwrap();
        reader.join().unwrap();
        assert_eq!((t.get().as_str(), t.generation(), t.rejected().unwrap().last.as_str()), ("new", 1, "read again: a different token, used from now"));
    }

    #[test]
    fn the_source_is_read_again_at_most_once_a_minute() {
        assert!(reread_due(None, 100) && !reread_due(Some(100), 159) && reread_due(Some(100), 160));
    }

    #[test]
    fn a_401_makes_the_pool_read_the_token_again_and_use_a_new_one() {
        let (t, reads) = token_of("old", vec![Ok("new".into())]);
        assert_eq!((t.get().as_str(), t.generation()), ("old", 0));
        // Before: nothing read the source again, and every call stayed a 401 for ever.
        t.saw(401, 1000);
        assert_eq!((t.get().as_str(), t.generation(), reads.load(Ordering::Relaxed)), ("new", 1, 1));
        assert_eq!(t.rejected().map(|r| (r.since, r.tries)), Some((1000, 1)), "still refused until an answer says otherwise");
        t.saw(200, 1001);
        assert_eq!(t.rejected(), None, "GitHub takes the new token");
    }

    #[test]
    fn while_github_keeps_refusing_the_source_is_read_once_a_minute_and_the_refusal_is_said() {
        let (t, reads) = token_of("ghp_old", vec![Ok("ghp_old".into()), Err("gh auth token returned nothing".into()), Ok("ghp_old".into())]);
        for at in [1000, 1001, 1030, 1059] {
            t.saw(401, at);
        }
        assert_eq!(reads.load(Ordering::Relaxed), 1, "four refusals inside a minute: one read");
        t.saw(401, 1060);
        t.saw(401, 1130);
        assert_eq!(reads.load(Ordering::Relaxed), 3);
        let r = t.rejected().unwrap();
        assert_eq!((r.since, r.tries), (1000, 3), "since the first refusal");
        assert!(r.last.contains("the same token GitHub refused"), "{r:?}");
        assert_eq!((t.get().as_str(), t.generation()), ("ghp_old", 0), "the same token is not a change");
        // The words never hold the token.
        assert!(!format!("{r:?}").contains("ghp_"));
        let (t, _) = token_of("tok", vec![Err("gh auth token returned nothing".into())]);
        t.saw(401, 5);
        assert!(t.rejected().unwrap().last.contains("returned nothing"));
    }

    #[test]
    fn answers_that_are_not_a_401_never_read_the_source() {
        let (t, reads) = token_of("old", vec![]);
        for s in [200, 304, 403, 404, 500] {
            t.saw(s, 10);
        }
        assert_eq!((reads.load(Ordering::Relaxed), t.rejected()), (0, None));
    }
}
