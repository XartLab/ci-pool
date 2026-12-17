use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

const KEEP: usize = 16;
const WINDOW: usize = 8;

#[derive(Serialize, Deserialize, Default, Debug, Clone)]
pub struct Peaks {
    pub map: BTreeMap<String, Vec<u64>>,
}

/// Where the size is kept that the next job of a key starts with after one was killed at its
/// limit. It is used once: the first job of the key that ends without being killed clears it.
pub fn again_key(repo: &str, labels_key: &str) -> String {
    again_of(&key(repo, labels_key))
}

fn again_of(key: &str) -> String {
    format!("again|{key}")
}

/// One job of one workflow of one repository. GitHub names the job when it assigns it, before
/// a runner is started, so each job can be sized from its own history instead of its label's:
/// one label carries a build of 5 GB and a scan of 600 MB. `workflow` is the workflow file's
/// path, since two workflows may both have a job called "test".
pub fn job_key(repo: &str, workflow: &str, job: &str) -> String {
    format!("job|{repo}|{workflow}|{job}")
}

/// The job's name as GitHub shows it, from a key made by `job_key` (any other key is returned as it is).
pub fn display_name(key: &str) -> &str {
    match key.strip_prefix("job|") {
        Some(rest) => rest.splitn(3, '|').nth(2).unwrap_or(rest),
        None => key,
    }
}

pub fn key(repo: &str, labels_key: &str) -> String {
    format!("{repo}|{labels_key}")
}

impl Peaks {
    pub fn load(path: &str) -> Peaks {
        std::fs::read(path).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
    }

    pub fn save(&self, path: &str) {
        if let Ok(b) = serde_json::to_vec(self) {
            let _ = crate::util::write_atomic(path, &b);
        }
    }

    pub fn record(&mut self, key: &str, mb: u64) {
        let v = self.map.entry(key.to_string()).or_default();
        v.push(mb);
        if v.len() > KEEP {
            v.remove(0);
        }
    }

    /// What a job of this key starts with: the middle of what its recent jobs used, with a
    /// margin. One label carries jobs of very different sizes (measured: a build that peaks
    /// at 5455 MB and a scan of a few hundred MB under the same label), and a runner is
    /// started before GitHub says which of them it gets. Starting every one at the largest
    /// made the small ones queue for memory they never use; a job that needs more than the
    /// middle asks for it while it runs.
    pub fn typical(&self, key: &str, default_mb: u64) -> u64 {
        match self.map.get(key) {
            Some(v) if !v.is_empty() => {
                let mut w: Vec<u64> = v.iter().rev().take(WINDOW).copied().collect();
                w.sort_unstable();
                (w[w.len() / 2] * 115 / 100).max(128)
            }
            _ => default_mb,
        }
    }

    /// The size a job of this key starts with: the typical one, or more when the last one
    /// was killed at its limit.
    pub fn start(&self, repo: &str, labels_key: &str, default_mb: u64) -> u64 {
        let again = self.map.get(&again_key(repo, labels_key)).and_then(|v| v.last().copied()).unwrap_or(0);
        self.typical(&key(repo, labels_key), default_mb).max(again)
    }

    /// What a job starts with. `job`: its own key (`job_key`), empty when GitHub has not said
    /// which job it is. A job with a history of its own is sized from that; one never seen is
    /// sized like its label.
    pub fn start_for(&self, job: &str, repo: &str, labels_key: &str, default_mb: u64) -> u64 {
        if job.is_empty() {
            return self.start(repo, labels_key, default_mb);
        }
        let again = self.map.get(&again_of(job)).and_then(|v| v.last().copied()).unwrap_or(0);
        let base = if self.map.get(job).is_some_and(|v| !v.is_empty()) { self.typical(job, default_mb) } else { self.start(repo, labels_key, default_mb) };
        base.max(again)
    }

    /// A job of this key (a job's own or a label's) was killed at its limit having used
    /// `mb`: the next one starts with twice that.
    pub fn killed_at(&mut self, key: &str, mb: u64) {
        self.map.insert(again_of(key), vec![mb.saturating_mul(2)]);
    }

    /// A job of this key ended without being killed for memory. True when that changed
    /// what is kept.
    pub fn survived(&mut self, key: &str) -> bool {
        self.map.remove(&again_of(key)).is_some()
    }

    /// What is known per job and per label, for a person to read: (key, samples, what the
    /// next one starts with).
    pub fn sizes(&self) -> Vec<(String, usize, u64)> {
        self.map.iter().filter(|(k, v)| !k.starts_with("cpu|") && !k.starts_with("again|") && !k.starts_with("secs|") && !v.is_empty()).map(|(k, v)| (k.clone(), v.len(), self.typical(k, 0).max(self.map.get(&again_of(k)).and_then(|a| a.last().copied()).unwrap_or(0)))).collect()
    }

    pub fn estimate(&self, key: &str, default_mb: u64) -> u64 {
        match self.map.get(key) {
            Some(v) if !v.is_empty() => {
                let m = v.iter().rev().take(WINDOW).copied().max().unwrap_or(0);
                (m * 115 / 100).max(128)
            }
            _ => default_mb,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_without_history() {
        assert_eq!(Peaks::default().estimate("x", 900), 900);
    }

    #[test]
    fn uses_recent_max_with_margin() {
        let mut p = Peaks::default();
        for v in [100, 2000, 700, 800] {
            p.record("k", v);
        }
        assert_eq!(p.estimate("k", 1), 2300);
    }

    #[test]
    fn a_label_with_big_and_small_jobs_starts_in_the_middle_until_one_is_killed() {
        let mut p = Peaks::default();
        for v in [3272, 300, 3300, 280, 310] {
            p.record(&key("o/a", "cp"), v);
        }
        // Not the largest (3795 with margin): the small jobs would queue for it.
        assert_eq!(p.start("o/a", "cp", 1500), 310 * 115 / 100);
        assert_eq!(p.start("o/b", "cp", 1500), 1500);
        // One killed at 3000 MB: the next starts with 6000, whichever job it is.
        p.killed_at(&key("o/a", "cp"), 3000);
        assert_eq!(p.start("o/a", "cp", 1500), 6000);
        // Until one ends alive.
        assert!(p.survived(&key("o/a", "cp")) && !p.survived(&key("o/a", "cp")));
        assert_eq!(p.start("o/a", "cp", 1500), 356);
        // All of one size: the start is that size.
        for _ in 0..8 {
            p.record(&key("o/c", "cp"), 5000);
        }
        assert_eq!(p.start("o/c", "cp", 1500), 5750);
    }

    #[test]
    fn a_job_is_sized_from_its_own_history_and_like_its_label_until_it_has_one() {
        let mut p = Peaks::default();
        for v in [6004, 3272, 4967, 588, 4993] {
            p.record(&key("o/a", "cp"), v);
        }
        let (build, scan) = (job_key("o/a", ".github/workflows/ci.yml", "linux / rust stable"), job_key("o/a", ".github/workflows/quality.yml", "Static analysis / SAST"));
        // Never seen as itself: the label's middle (measured: 5712 MB for a 588 MB scan).
        assert_eq!(p.start_for(&scan, "o/a", "cp", 1500), 5712);
        assert_eq!(p.start_for("", "o/a", "cp", 1500), 5712);
        // Seen once: its own size, whatever the label's other jobs use.
        p.record(&scan, 588);
        p.record(&build, 4993);
        assert_eq!((p.start_for(&scan, "o/a", "cp", 1500), p.start_for(&build, "o/a", "cp", 1500)), (676, 5741));
        // The same job name in another workflow is another job.
        assert_eq!(p.start_for(&job_key("o/a", ".github/workflows/other.yml", "Static analysis / SAST"), "o/a", "cp", 1500), 5712);
        // A kill is the job's own too: the build's does not enlarge the scan.
        p.killed_at(&build, 5000);
        assert_eq!((p.start_for(&build, "o/a", "cp", 1500), p.start_for(&scan, "o/a", "cp", 1500)), (10000, 676));
        // A person can read all of it.
        let s = p.sizes();
        assert!(s.contains(&(scan.clone(), 1, 676)) && s.contains(&(build.clone(), 1, 10000)) && s.iter().all(|x| !x.0.starts_with("again|")), "{s:?}");
    }

    #[test]
    fn old_spike_ages_out() {
        let mut p = Peaks::default();
        p.record("k", 9000);
        for _ in 0..8 {
            p.record("k", 500);
        }
        assert_eq!(p.estimate("k", 1), 575);
    }

    #[test]
    fn floor_applies() {
        let mut p = Peaks::default();
        p.record("k", 10);
        assert_eq!(p.estimate("k", 1), 128);
    }

    #[test]
    fn history_is_bounded() {
        let mut p = Peaks::default();
        for i in 0..100 {
            p.record("k", i);
        }
        assert_eq!(p.map["k"].len(), KEEP);
    }
}
