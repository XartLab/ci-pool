//! What the client remembers, kept small. Two things, each with a bound:
//! - the answers it can ask GitHub about again with their ETag (`Lru`): bounded by bytes, the
//!   one used longest ago goes first. A 304 costs no allowance, so a remembered list is worth
//!   keeping; a run's whole record, read once, is not (see `Facts`).
//! - small values the code needs again (`Fifo`): the few facts of a run that never change (the
//!   repository its head commit is in, its workflow file: a few dozen bytes a run instead of a
//!   record of several kilobytes), and what the health report read of a run. Bounded by count,
//!   the one put first goes first.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::hash::Hash;
use std::sync::Arc;

/// What was answered, and the ETag to ask again with.
#[derive(Clone, Debug)]
pub struct Entry {
    pub etag: String,
    pub body: Arc<Vec<u8>>,
    /// Where the next page of the list is (`Link: rel="next"`), when it is a page of one.
    pub next: Option<String>,
}

struct Slot {
    entry: Entry,
    tick: u64,
    size: usize,
}

/// A map from request to answer that never holds more than `cap` bytes.
pub struct Lru {
    map: HashMap<String, Slot>,
    /// Use order: the smallest tick was used longest ago.
    order: BTreeMap<u64, String>,
    tick: u64,
    bytes: usize,
    cap: usize,
}

fn weight(key: &str, e: &Entry) -> usize {
    key.len() + e.etag.len() + e.body.len() + e.next.as_ref().map_or(0, String::len) + 96
}

impl Lru {
    pub fn new(cap: usize) -> Lru {
        Lru { map: HashMap::new(), order: BTreeMap::new(), tick: 0, bytes: 0, cap }
    }

    /// The remembered answer; it counts as used now.
    pub fn get(&mut self, key: &str) -> Option<Entry> {
        self.tick += 1;
        let tick = self.tick;
        let slot = self.map.get_mut(key)?;
        self.order.remove(&slot.tick);
        slot.tick = tick;
        self.order.insert(tick, key.to_string());
        Some(slot.entry.clone())
    }

    /// Remembers an answer, and forgets the ones used longest ago until the rest fit. An answer
    /// larger than the whole bound is not kept.
    pub fn put(&mut self, key: &str, entry: Entry) {
        self.remove(key);
        let size = weight(key, &entry);
        if size > self.cap {
            return;
        }
        self.tick += 1;
        self.order.insert(self.tick, key.to_string());
        self.map.insert(key.to_string(), Slot { entry, tick: self.tick, size });
        self.bytes += size;
        while self.bytes > self.cap {
            let Some((&oldest, _)) = self.order.iter().next() else { break };
            let Some(k) = self.order.remove(&oldest) else { break };
            if let Some(s) = self.map.remove(&k) {
                self.bytes -= s.size;
            }
        }
    }

    pub fn remove(&mut self, key: &str) {
        if let Some(s) = self.map.remove(key) {
            self.order.remove(&s.tick);
            self.bytes -= s.size;
        }
    }

    #[cfg(test)]
    pub fn contains(&self, key: &str) -> bool {
        self.map.contains_key(key)
    }

    pub fn len(&self) -> usize {
        self.map.len()
    }

    pub fn bytes(&self) -> usize {
        self.bytes
    }
}

/// What never changes about a run.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct RunFacts {
    /// `owner/name` of the repository its head commit is in (a fork's, for a pull request from
    /// one); `None`: that repository is gone.
    pub head: Option<String>,
    /// The workflow file (".github/workflows/ci.yml"); `None`: GitHub did not say.
    pub workflow: Option<String>,
}

/// A map that never holds more than `cap` entries; the one put first goes first.
pub struct Fifo<K, V> {
    map: HashMap<K, V>,
    order: VecDeque<K>,
    cap: usize,
}

impl<K: Hash + Eq + Clone, V> Fifo<K, V> {
    pub fn new(cap: usize) -> Fifo<K, V> {
        Fifo { map: HashMap::new(), order: VecDeque::new(), cap }
    }

    pub fn get(&self, key: &K) -> Option<&V> {
        self.map.get(key)
    }

    pub fn cap(&self) -> usize {
        self.cap
    }

    pub fn put(&mut self, key: K, value: V) {
        if self.map.insert(key.clone(), value).is_none() {
            self.order.push_back(key);
        }
        while self.map.len() > self.cap {
            let Some(old) = self.order.pop_front() else { break };
            self.map.remove(&old);
        }
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.map.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(n: usize) -> Entry {
        Entry { etag: "e".into(), body: Arc::new(vec![0; n]), next: None }
    }

    #[test]
    fn the_answers_it_holds_never_pass_the_bound_and_the_one_used_longest_ago_goes_first() {
        let mut c = Lru::new(10_000);
        for i in 0..100 {
            c.put(&format!("/runs/{i}"), entry(1000));
            assert!(c.bytes() <= 10_000, "{} bytes after {i}", c.bytes());
        }
        // 100 answers of a kilobyte do not fit a bound of ten: the newest few stay.
        assert!(c.len() < 10 && c.len() >= 5, "{}", c.len());
        assert!(c.contains("/runs/99") && !c.contains("/runs/0"));
        // A hit counts as a use: it outlives the ones that came after it.
        let mut c = Lru::new(4_000);
        for k in ["/a", "/b", "/c"] {
            c.put(k, entry(1000));
        }
        assert!(c.get("/a").is_some());
        c.put("/d", entry(1000));
        c.put("/e", entry(1000));
        assert!(c.contains("/a") && !c.contains("/b") && !c.contains("/c"), "b and c were used longest ago");
    }

    #[test]
    fn a_run_body_read_a_hundred_thousand_times_over_does_not_grow_the_cache() {
        // Before: every `/actions/runs/{id}` body stayed for the life of the process.
        let mut c = Lru::new(8 * 1024 * 1024);
        for id in 0..100_000u64 {
            c.put(&format!("/repos/o/a/actions/runs/{id}"), entry(6_000));
        }
        assert!(c.bytes() <= 8 * 1024 * 1024 && c.len() < 2000, "{} bytes in {} entries", c.bytes(), c.len());
    }

    #[test]
    fn replacing_an_answer_and_removing_one_keep_the_count_right() {
        let mut c = Lru::new(100_000);
        c.put("/a", entry(500));
        let one = c.bytes();
        c.put("/a", entry(500));
        assert_eq!((c.len(), c.bytes()), (1, one));
        c.put("/a", entry(900));
        assert_eq!(c.bytes(), one + 400);
        c.remove("/a");
        assert_eq!((c.len(), c.bytes()), (0, 0));
        c.remove("/nothing");
        c.put("/huge", entry(200_000));
        assert!(!c.contains("/huge"), "larger than the whole bound: not kept");
    }

    #[test]
    fn the_facts_of_a_run_are_kept_to_a_count_and_the_oldest_go_first() {
        let mut f: Fifo<(String, u64), RunFacts> = Fifo::new(3);
        let key = |run: u64| ("o/a".to_string(), run);
        for run in 1..=5u64 {
            f.put(key(run), RunFacts { head: Some("fork/a".into()), workflow: Some(".github/workflows/ci.yml".into()) });
        }
        assert_eq!(f.len(), 3);
        assert!(f.get(&key(1)).is_none() && f.get(&key(2)).is_none());
        assert_eq!(f.get(&key(5)).unwrap().head.as_deref(), Some("fork/a"));
        f.put(key(5), RunFacts::default());
        assert_eq!((f.len(), f.get(&key(5))), (3, Some(&RunFacts::default())), "the same run again replaces it, it does not take a second place");
    }
}
