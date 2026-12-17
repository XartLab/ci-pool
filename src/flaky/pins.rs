//! The names a repository's tracked branches gave their jobs in the history, learned from their
//! runs. A pull request's own checkout can say any name for its job; what it is called there is
//! what the default branch's runs of the same job (same workflow, same display name) called it.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Most names kept; one more drops the one learned longest ago.
pub const MAX_PINS: usize = 500;

#[derive(Serialize, Deserialize, Default, Clone, Debug, PartialEq)]
pub struct Pins(BTreeMap<String, (String, u64)>);

fn key(repo: &str, workflow: &str, job: &str) -> String {
    format!("{repo}\t{workflow}\t{job}")
}

impl Pins {
    /// A tracked run of `job` (as GitHub names it) in `workflow` pinned `name` in the history at `at`.
    pub fn learn(&mut self, repo: &str, workflow: &str, job: &str, name: &str, at: u64) {
        let k = key(repo, workflow, job);
        self.insert(k, name, at);
    }

    fn insert(&mut self, k: String, name: &str, at: u64) {
        if self.0.get(&k).is_some_and(|v| v.1 > at) {
            return;
        }
        if k.rsplit_once('\t').is_some_and(|(_, job)| job == name) || name.is_empty() {
            self.0.remove(&k);
            return;
        }
        if self.0.len() >= MAX_PINS && !self.0.contains_key(&k) {
            if let Some(oldest) = self.0.iter().min_by_key(|(_, v)| v.1).map(|(k, _)| k.clone()) {
                self.0.remove(&oldest);
            }
        }
        self.0.insert(k, (name.to_string(), at));
    }

    /// The name tracked runs gave `job` of `workflow`, when they gave it one.
    pub fn get(&self, repo: &str, workflow: &str, job: &str) -> Option<&str> {
        self.0.get(&key(repo, workflow, job)).map(|v| v.0.as_str())
    }

    pub fn absorb(&mut self, other: Self) {
        for (k, (name, at)) in other.0 {
            self.insert(k, &name, at);
        }
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.0.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_name_is_learned_per_workflow_and_job_forgotten_when_a_run_stops_pinning_and_bounded() {
        let mut p = Pins::default();
        p.learn("o/r", "ci.yml", "test (linux)", "unit-linux", 10);
        assert_eq!(p.get("o/r", "ci.yml", "test (linux)"), Some("unit-linux"));
        assert_eq!(p.get("o/r", "other.yml", "test (linux)"), None);
        assert_eq!(p.get("o/x", "ci.yml", "test (linux)"), None);
        p.learn("o/r", "ci.yml", "test (linux)", "", 11);
        assert_eq!(p.get("o/r", "ci.yml", "test (linux)"), None);
        for i in 0..(MAX_PINS as u64 + 20) {
            p.learn("o/r", "ci.yml", &format!("j{i}"), "x", i);
        }
        assert_eq!(p.len(), MAX_PINS);
        assert_eq!(p.get("o/r", "ci.yml", "j0"), None, "the one learned longest ago went");
        assert!(p.get("o/r", "ci.yml", &format!("j{}", MAX_PINS + 19)).is_some());
    }
}
