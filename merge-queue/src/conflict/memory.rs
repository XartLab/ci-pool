//! What the conflict passes remember between two ticks and across a restart: one file per queue,
//! `<state_dir>/queue/conflicts/<queue>.json` (the pool's state directory; written by
//! `gh::conflict_io::Store`, read when the queue starts). Everything here is keyed by pull request number and lives exactly as long as the pull
//! request carries the queue's label: it is dropped when a complete read of the labelled set says
//! the pull request left it, and never for any other reason. Nothing is evicted to make room,
//! because forgetting what was pushed into a pull request is how a second push happens.
use super::eligible::Tried;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

/// The merge commit last pushed into a pull request.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct Sent {
    pub commit: String,
    /// When (seconds).
    pub at: u64,
}

/// A step that failed for a reason that may pass (GitHub did not answer, a read failed): it is tried
/// again after a wait that grows, a bounded number of times, for this head and this base commit.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct Failure {
    pub head: String,
    pub onto: String,
    /// How many times it failed so far.
    pub tries: u32,
    /// Not tried again before this time (seconds).
    pub next: u64,
}

/// A check run written as in progress that nothing has finished yet: if the queue stops, the next
/// start closes it.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct Owed {
    pub sha: String,
    pub id: u64,
}

/// How many times a step that failed for a reason that may pass is tried, and how long the wait
/// before the next try is (seconds, doubling, at most an hour).
pub const MAX_TRIES: u32 = 5;
const FIRST_WAIT: u64 = 60;
const LAST_WAIT: u64 = 3600;

/// The wait after the `tries`-th failure.
pub fn backoff(tries: u32) -> u64 {
    FIRST_WAIT.saturating_mul(1u64 << tries.saturating_sub(1).min(20)).min(LAST_WAIT)
}

/// The version of what is written: a file of a newer version is not read by an older program (it
/// does not know what it would lose), and a file with none is the first version.
pub const VERSION: u32 = 1;

/// How long pushes into pull requests are held after what was remembered could not be read (seconds):
/// the hourly cap on pushes then bounds what a start from nothing can do, and the wait lets the
/// checks of what was pushed meanwhile show where they are.
pub const HOLD: u64 = 3600;

/// What the passes remember between two ticks (and a restart).
/// What GitHub said of one pull request's merge, at which head and base commit.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Looked {
    pub head: String,
    pub onto: String,
    /// It conflicted (and did not merge cleanly).
    pub conflicting: bool,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct Memory {
    #[serde(default)]
    pub version: u32,
    /// No push into a pull request before this time (seconds): what was remembered could not be read,
    /// so it is not known what was pushed last. Batches are still settled.
    #[serde(default)]
    pub hold_until: u64,
    /// Pull requests with a file that ran over its time when settled while a batch was built: the
    /// head and the batch it was settled in. Not settled again until either has a new commit.
    #[serde(default)]
    pub slow: BTreeMap<u64, Tried>,
    /// What was tried last for each labelled pull request, kept until it leaves the label.
    #[serde(default)]
    pub tried: BTreeMap<u64, Tried>,
    /// The kept comment of each pull request that has one.
    #[serde(default)]
    pub kept: BTreeMap<u64, u64>,
    /// What was last shown for each pull request met while a batch was built, so that a batch built
    /// again for the same state shows nothing twice.
    #[serde(default)]
    pub shown: BTreeMap<u64, String>,
    /// The merge commit last pushed into each pull request: it is tested before the next is pushed.
    #[serde(default)]
    pub sent: BTreeMap<u64, Sent>,
    /// When the merge commits of the last hour were pushed (seconds).
    #[serde(default)]
    pub hour: Vec<u64>,
    /// When the merge commits of the last day were pushed into the branch of each pull request (seconds).
    #[serde(default)]
    pub pushes: BTreeMap<u64, Vec<u64>>,
    /// When each pull request was last worked on (a push tried), the order the pull requests are taken in.
    #[serde(default)]
    pub last: BTreeMap<u64, u64>,
    /// The pull requests that wait for the bound on the pushes into one branch, and which (`hour` or `day`):
    /// each is told once, when it gets there.
    #[serde(default)]
    pub bounded: BTreeMap<u64, String>,
    /// What was last said of a pull request that waits for the checks of its last push.
    #[serde(default)]
    pub waiting: BTreeMap<u64, String>,
    /// What failed for a reason that may pass, and how often.
    #[serde(default)]
    pub failed: BTreeMap<u64, Failure>,
    /// Pull requests whose branch was seen to start no workflow run on a push: the commit of the
    /// last push (or the head) at which that was seen. It holds while that is the head; a commit
    /// from somebody else ends it.
    #[serde(default)]
    pub no_ci: BTreeMap<u64, String>,
    /// Checks the queue wrote as in progress and has not finished, by pull request.
    #[serde(default)]
    pub owed: BTreeMap<u64, Owed>,
    /// Pull requests whose head has not yet been looked at for checks of the queue's own that an earlier
    /// run left in progress (a start from nothing does not know of them). Looked at within the pass's
    /// requests, a few each pass; the rest wait.
    #[serde(default)]
    pub sweep: BTreeSet<u64>,
    /// What GitHub said of the merge of a pull request, and the head and base commit it said so at: not
    /// asked again while both stand (the answer for one pair does not change, and GitHub works
    /// `mergeable` out for each pull request, so the shared list of labelled pull requests leaves it
    /// out and the pass asks for it itself). Kept for this run only: after a restart each is asked once.
    #[serde(skip)]
    pub seen: BTreeMap<u64, Looked>,
    /// The account the queue writes its comments as, `(login, id)`, from the answer to the first one it wrote (`who`):
    /// kept so that a restart that cannot ask GitHub who it is (an App's token has no such account) still
    /// knows its own comment from another's.
    #[serde(default)]
    pub me: Option<(String, u64)>,
}

impl Default for Memory {
    fn default() -> Memory {
        Memory { version: VERSION, hold_until: 0, slow: BTreeMap::new(), tried: BTreeMap::new(), kept: BTreeMap::new(), shown: BTreeMap::new(), sent: BTreeMap::new(), hour: Vec::new(), pushes: BTreeMap::new(), last: BTreeMap::new(), bounded: BTreeMap::new(), waiting: BTreeMap::new(), failed: BTreeMap::new(), no_ci: BTreeMap::new(), owed: BTreeMap::new(), sweep: BTreeSet::new(), seen: BTreeMap::new(), me: None }
    }
}

impl Memory {
    /// Pushes are held at `now`.
    pub fn held(&self, now: u64) -> bool {
        now < self.hold_until
    }

    /// Drop what is kept for pull requests that are not in `on` (the labelled set, read to its
    /// end). `owed` stays: a check left open is closed whatever became of its pull request.
    pub fn keep_only(&mut self, on: &BTreeSet<u64>) {
        self.tried.retain(|n, _| on.contains(n));
        self.sweep.retain(|n| on.contains(n));
        self.seen.retain(|n, _| on.contains(n));
        self.kept.retain(|n, _| on.contains(n));
        self.shown.retain(|n, _| on.contains(n));
        self.sent.retain(|n, _| on.contains(n));
        self.waiting.retain(|n, _| on.contains(n));
        self.failed.retain(|n, _| on.contains(n));
        self.no_ci.retain(|n, _| on.contains(n));
        self.slow.retain(|n, _| on.contains(n));
        self.pushes.retain(|n, _| on.contains(n));
        self.last.retain(|n, _| on.contains(n));
        self.bounded.retain(|n, _| on.contains(n));
    }

    /// Nothing is kept about any pull request (a hold on pushes is not about one).
    pub fn is_empty(&self) -> bool {
        Memory { hold_until: 0, me: None, ..self.clone() } == Memory::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_hold_ends_at_its_time_and_a_pull_request_that_left_takes_its_slow_head_with_it() {
        let mut m = Memory { hold_until: 5_000, ..Memory::default() };
        assert!(m.held(0) && m.held(4_999) && !m.held(5_000) && !Memory::default().held(0));
        assert!(m.is_empty(), "a hold alone is not something kept for a pull request");
        m.slow.insert(7, Tried { head: "h".into(), onto: "o".into() });
        m.slow.insert(8, Tried { head: "h".into(), onto: "o".into() });
        assert!(!m.is_empty());
        m.keep_only(&[7].into_iter().collect());
        assert_eq!(m.slow.keys().copied().collect::<Vec<_>>(), [7]);
        assert_eq!(m.hold_until, 5_000, "a hold is not forgotten with a pull request");
    }

    #[test]
    fn a_memory_is_written_with_the_version_that_wrote_it_and_one_from_before_versions_is_the_first() {
        assert_eq!(Memory::default().version, VERSION);
        let json = serde_json::to_string(&Memory::default()).unwrap();
        assert!(json.contains(&format!("\"version\":{VERSION}")), "{json}");
        let old: Memory = serde_json::from_str("{}").unwrap();
        assert_eq!(old.version, 0, "a file with no version says so, and is read");
    }

    #[test]
    fn the_wait_after_a_failure_doubles_and_stops_at_an_hour() {
        assert_eq!((1..=7).map(backoff).collect::<Vec<_>>(), [60, 120, 240, 480, 960, 1920, 3600]);
        assert_eq!(backoff(0), 60);
        assert_eq!(backoff(u32::MAX), 3600);
    }

    #[test]
    fn what_is_kept_follows_the_labelled_set_and_an_open_check_outlives_it() {
        let mut m = Memory::default();
        for n in [1, 2, 3] {
            m.tried.insert(n, Tried::default());
            m.kept.insert(n, n);
            m.shown.insert(n, String::new());
            m.sent.insert(n, Sent { commit: "c".into(), at: 1 });
            m.waiting.insert(n, String::new());
            m.failed.insert(n, Failure { head: "h".into(), onto: "o".into(), tries: 1, next: 5 });
            m.no_ci.insert(n, "c".into());
            m.owed.insert(n, Owed { sha: "s".into(), id: 9 });
        }
        m.keep_only(&BTreeSet::from([2]));
        for map_len in [m.tried.len(), m.kept.len(), m.shown.len(), m.sent.len(), m.waiting.len(), m.failed.len(), m.no_ci.len()] {
            assert_eq!(map_len, 1);
        }
        assert!(m.tried.contains_key(&2));
        assert_eq!(m.owed.len(), 3, "a check left in progress is closed whatever became of its pull request");
        assert!(!m.is_empty() && Memory::default().is_empty());
    }

    #[test]
    fn a_memory_written_by_an_older_build_is_read_with_the_new_parts_empty() {
        let old = r#"{"tried":{"7":{"head":"h","onto":"b"}},"sent":{"7":{"commit":"c","at":3}},"hour":[1]}"#;
        let m: Memory = serde_json::from_str(old).unwrap();
        assert_eq!((m.tried.len(), m.sent.len(), m.hour.len(), m.failed.len(), m.no_ci.len(), m.owed.len()), (1, 1, 1, 0, 0, 0));
        assert_eq!(serde_json::from_str::<Memory>(&serde_json::to_string(&m).unwrap()).unwrap(), m);
    }
}
