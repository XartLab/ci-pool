//! The repositories the queue has looked after, kept so that the branches an earlier run left in
//! one that has no queue open are cleared on a schedule, not only when its queue closes. Pure.
use std::collections::BTreeMap;

/// The repositories seen (listed in the config, or with a queue open) and when each was last swept.
#[derive(Default, Debug)]
pub struct Known {
    /// Lower-case name -> (name as written, when it was last swept; 0: never).
    seen: BTreeMap<String, (String, u64)>,
}

impl Known {
    pub fn see(&mut self, repo: &str) {
        self.seen.entry(repo.to_lowercase()).or_insert_with(|| (repo.to_string(), 0));
    }

    pub fn done(&mut self, repo: &str, now: u64) {
        self.seen.insert(repo.to_lowercase(), (repo.to_string(), now));
    }

    /// The one repository to sweep in this pass: of those with no queue in `open`, the one swept
    /// longest ago, if that was `every` seconds ago or more. One a pass, so a thousand repositories
    /// are a thousand passes apart and never a burst of listings. `every` = 0: never.
    pub fn due(&self, open: &[String], now: u64, every: u64) -> Option<String> {
        if every == 0 {
            return None;
        }
        self.seen
            .iter()
            .filter(|(k, _)| !open.iter().any(|o| o.to_lowercase() == **k))
            .filter(|(_, (_, last))| *last == 0 || now.saturating_sub(*last) >= every)
            .min_by_key(|(_, (_, last))| *last)
            .map(|(_, (name, _))| name.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_repository_swept_longest_ago_with_no_queue_open_is_next_and_only_after_the_interval() {
        let mut k = Known::default();
        for r in ["o/a", "o/b", "o/c"] {
            k.see(r);
        }
        let open = ["O/A".to_string()];
        assert_eq!(k.due(&open, 1000, 3600).as_deref(), Some("o/b"), "never swept goes first; one with a queue open is left alone");
        k.done("o/b", 1000);
        assert_eq!(k.due(&open, 1001, 3600).as_deref(), Some("o/c"));
        k.done("o/c", 1001);
        assert_eq!(k.due(&open, 2000, 3600), None, "swept less than the interval ago");
        assert_eq!(k.due(&open, 4600, 3600).as_deref(), Some("o/b"), "the one swept first is due first");
        assert_eq!(k.due(&[], 4600, 0), None, "0 switches it off");
        k.see("o/b");
        assert_eq!(k.due(&open, 4600, 3600).as_deref(), Some("o/b"), "seeing a repository again does not forget when it was swept");
    }
}
