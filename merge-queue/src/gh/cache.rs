//! A cache that cannot grow without bound: least recently used out first, by entries and by bytes.
//! The reader keeps the answers of conditional requests in it (an unchanged answer is 304 and costs
//! no rate limit), so what it holds must stay small however many pull requests a repository has.
use std::collections::{BTreeMap, HashMap};

struct Slot<V> {
    value: V,
    bytes: usize,
    /// When it was last put or read: the key of `Lru::order`.
    used: u64,
}

pub struct Lru<V> {
    max_entries: usize,
    max_bytes: usize,
    slots: HashMap<String, Slot<V>>,
    /// Least recently used first: `used` -> key.
    order: BTreeMap<u64, String>,
    clock: u64,
    bytes: usize,
}

impl<V> Lru<V> {
    pub fn new(max_entries: usize, max_bytes: usize) -> Lru<V> {
        Lru { max_entries, max_bytes, slots: HashMap::new(), order: BTreeMap::new(), clock: 0, bytes: 0 }
    }

    pub fn len(&self) -> usize {
        self.slots.len()
    }

    pub fn is_empty(&self) -> bool {
        self.slots.is_empty()
    }

    /// The bytes the entries say they take (what `put` was told, not what the process holds).
    pub fn bytes(&self) -> usize {
        self.bytes
    }

    /// Look without counting it as a use.
    pub fn peek(&self, key: &str) -> Option<&V> {
        self.slots.get(key).map(|s| &s.value)
    }

    /// Read an entry: it becomes the most recently used.
    pub fn get(&mut self, key: &str) -> Option<&V> {
        self.clock += 1;
        let now = self.clock;
        let slot = self.slots.get_mut(key)?;
        self.order.remove(&slot.used);
        slot.used = now;
        self.order.insert(now, key.to_string());
        Some(&slot.value)
    }

    /// Keep `value` (taking `bytes`) under `key`, in place of what was there, and push out the least
    /// recently used until both bounds hold. An entry bigger than the whole cache is not kept (and
    /// the old one under that key goes: it is out of date): false.
    pub fn put(&mut self, key: String, value: V, bytes: usize) -> bool {
        self.remove(&key);
        if bytes > self.max_bytes || self.max_entries == 0 {
            return false;
        }
        self.clock += 1;
        self.order.insert(self.clock, key.clone());
        self.bytes += bytes;
        self.slots.insert(key, Slot { value, bytes, used: self.clock });
        while self.slots.len() > self.max_entries || self.bytes > self.max_bytes {
            let Some((_, oldest)) = self.order.pop_first() else { break };
            if let Some(s) = self.slots.remove(&oldest) {
                self.bytes -= s.bytes;
            }
        }
        true
    }

    pub fn remove(&mut self, key: &str) -> Option<V> {
        let s = self.slots.remove(key)?;
        self.order.remove(&s.used);
        self.bytes -= s.bytes;
        Some(s.value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn max_size_entry_is_accepted() {
        let mut c: Lru<u8> = Lru::new(1, 100);
        assert!(c.put("a".into(), 1, 100));
        assert_eq!(c.peek("a"), Some(&1));
        assert_eq!(c.bytes(), 100);
    }

    #[test]
    fn the_least_recently_used_entry_goes_first() {
        let mut c: Lru<&str> = Lru::new(3, 1000);
        for (k, v) in [("a", "1"), ("b", "2"), ("c", "3")] {
            assert!(c.put(k.into(), v, 10));
        }
        // Reading `a` makes `b` the oldest.
        assert_eq!(c.get("a"), Some(&"1"));
        assert!(c.put("d".into(), "4", 10));
        assert_eq!((c.len(), c.peek("b"), c.peek("a"), c.peek("c"), c.peek("d")), (3, None, Some(&"1"), Some(&"3"), Some(&"4")));
        // The order is now c, a, d (oldest first): `c` goes next.
        assert!(c.put("e".into(), "5", 10));
        assert_eq!((c.peek("c"), c.peek("a")), (None, Some(&"1")));
    }

    #[test]
    fn peeking_does_not_keep_an_entry_alive() {
        let mut c: Lru<u8> = Lru::new(2, 1000);
        c.put("a".into(), 1, 1);
        c.put("b".into(), 2, 1);
        assert_eq!(c.peek("a"), Some(&1));
        c.put("c".into(), 3, 1);
        assert_eq!((c.peek("a"), c.peek("b"), c.peek("c")), (None, Some(&2), Some(&3)));
    }

    #[test]
    fn bytes_are_bounded_as_well_as_entries() {
        let mut c: Lru<u8> = Lru::new(100, 100);
        for i in 0..10u8 {
            c.put(format!("k{i}"), i, 30);
            assert!(c.bytes() <= 100 && c.len() <= 100, "after {i}: {} bytes, {} entries", c.bytes(), c.len());
        }
        // 100 bytes hold three of 30; the newest three are there.
        assert_eq!((c.len(), c.bytes()), (3, 90));
        assert_eq!((c.peek("k6"), c.peek("k7"), c.peek("k9")), (None, Some(&7), Some(&9)));
        // One big entry pushes out as many small ones as it takes.
        c.put("big".into(), 99, 80);
        assert_eq!((c.len(), c.bytes(), c.peek("k9")), (1, 80, None));
    }

    #[test]
    fn an_entry_bigger_than_the_cache_is_refused_and_the_old_answer_under_its_key_goes() {
        let mut c: Lru<u8> = Lru::new(10, 50);
        assert!(c.put("a".into(), 1, 40));
        assert!(!c.put("a".into(), 2, 51));
        assert_eq!((c.peek("a"), c.len(), c.bytes()), (None, 0, 0));
        assert!(!Lru::<u8>::new(0, 50).put("a".into(), 1, 1));
    }

    #[test]
    fn replacing_and_removing_keep_the_byte_count_exact() {
        let mut c: Lru<u8> = Lru::new(10, 1000);
        c.put("a".into(), 1, 10);
        c.put("a".into(), 2, 25);
        assert_eq!((c.len(), c.bytes(), c.peek("a")), (1, 25, Some(&2)));
        c.put("b".into(), 3, 5);
        assert_eq!(c.remove("a"), Some(2));
        assert_eq!((c.len(), c.bytes(), c.remove("a")), (1, 5, None));
        c.remove("b");
        assert!(c.is_empty() && c.bytes() == 0 && c.order.is_empty());
    }

    #[test]
    fn a_long_run_never_passes_its_bounds() {
        let mut c: Lru<usize> = Lru::new(50, 4000);
        let mut x = 12345u64;
        for i in 0..5000usize {
            x = x.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            let key = format!("k{}", (x >> 33) % 200);
            if x & 1 == 0 {
                c.get(&key);
            } else {
                c.put(key, i, ((x >> 20) % 300) as usize);
            }
            assert!(c.len() <= 50 && c.bytes() <= 4000, "step {i}: {} entries, {} bytes", c.len(), c.bytes());
            assert_eq!(c.order.len(), c.len());
        }
    }
}
