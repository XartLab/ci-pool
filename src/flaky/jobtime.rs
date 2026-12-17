//! What the ledger knows about job time and about which tests are new: the base of the rerun
//! budget in percent, of "this red test is new", and of the notes that a result hit a bound or
//! lay where nothing reads it. Reads and small writes of `Ledger`, with bounds.

use super::{Ledger, Metrics};

/// Days of job time kept per repository.
#[derive(serde::Serialize, serde::Deserialize, Default, Clone, Debug, PartialEq)]
pub struct Fault {
    pub n: u32,
    pub at: u64,
    pub last: String,
    #[serde(default)]
    pub recent: Vec<u64>,
}

/// Times kept of one kind of fault: the count for the last day goes no higher.
pub const FAULT_RECENT: usize = 20;
/// A fault not seen for this long is forgotten.
const FAULT_KEEP: u64 = 7 * 86_400;

impl Fault {
    /// How many of the last faults of this kind fall within `within` seconds before `now` (at most
    /// `FAULT_RECENT`; one that was noted before the times were kept counts as one).
    pub fn in_last(&self, now: u64, within: u64) -> usize {
        let counted = self.recent.iter().filter(|t| now.saturating_sub(**t) <= within).count();
        counted.max(usize::from(self.recent.is_empty() && now.saturating_sub(self.at) <= within))
    }
}

pub const JOB_DAYS: usize = 14;
const DAY: u64 = 86_400;
/// A day of reruns costs at least this much when a percent budget is set: with little history a
/// percent of nothing would forbid every rerun.
pub const BUDGET_FLOOR_SECS: u64 = 60;

impl Ledger {
    pub fn spend(&mut self, repo: &str, secs: u64, at: u64) {
        self.metrics.entry(repo.into()).or_default().excused += 1;
        self.charge(repo, secs, at);
    }

    pub(super) fn charge(&mut self, repo: &str, secs: u64, at: u64) {
        let m = self.metrics.entry(repo.into()).or_default();
        m.rerun_secs += secs;
        m.spent.retain(|s| s[0] + 86_400 > at);
        if let Some(last) = m.spent.last_mut().filter(|last| last[0] == at) {
            last[1] += secs;
        } else {
            m.spent.push([at, secs]);
        }
    }

    /// Job seconds spent on reruns of `repo` in the last day.
    pub fn spent_today(&self, repo: &str, now: u64) -> u64 {
        self.reserved(repo, now) + self.metrics.get(repo).map(|m| m.spent.iter().filter(|s| s[0] + DAY > now).map(|s| s[1]).sum::<u64>()).unwrap_or(0)
    }

    /// A job of `repo` that left results ran `secs` seconds, finished at `at`.
    pub fn job_time(&mut self, repo: &str, secs: u64, at: u64) {
        let m = self.metrics.entry(repo.into()).or_default();
        let day = at / DAY;
        match m.job_days.iter_mut().find(|d| d[0] == day) {
            Some(d) => d[1] += secs,
            None => m.job_days.push([day, secs]),
        }
        m.job_days.sort_unstable();
        let over = m.job_days.len().saturating_sub(JOB_DAYS);
        m.job_days.drain(..over);
    }

    /// What a day of the repository's jobs typically costs: the mean of the days kept before
    /// today, or today's total when there is no other. `None`: nothing recorded.
    pub fn typical_day_secs(&self, repo: &str, now: u64) -> Option<u64> {
        let m = self.metrics.get(repo)?;
        let today = now / DAY;
        let before: Vec<u64> = m.job_days.iter().filter(|d| d[0] < today && d[0] + JOB_DAYS as u64 > today).map(|d| d[1]).collect();
        if !before.is_empty() {
            return Some(before.iter().sum::<u64>() / before.len() as u64);
        }
        m.job_days.iter().find(|d| d[0] == today).map(|d| d[1])
    }

    /// The cap in seconds for a day's reruns of `repo` at `percent` of its typical job time.
    pub fn percent_cap_secs(&self, repo: &str, percent: u64, now: u64) -> u64 {
        (self.typical_day_secs(repo, now).unwrap_or(0) * percent / 100).max(BUDGET_FLOOR_SECS)
    }

    /// A result of `repo` hit a bound (`cut`) or had a report where nothing reads it.
    pub fn note_cut_and_unread(&mut self, repo: &str, cut: bool, unread: Option<&String>, at: u64) {
        if !cut && unread.is_none() {
            return;
        }
        let m: &mut Metrics = self.metrics.entry(repo.into()).or_default();
        if cut {
            m.cut += 1;
            m.cut_at = at;
        }
        if let Some(p) = unread {
            m.unread += 1;
            m.unread_path = p.chars().filter(|c| !c.is_control()).take(200).collect();
            m.unread_at = at;
        }
    }

    /// Notes that something the pool does for test results failed (`kind`, one of a few fixed
    /// words), with the last message: `doctor` says it while it is recent.
    pub fn fault(&mut self, repo: &str, kind: &str, msg: &str, at: u64) {
        let m = self.metrics.entry(repo.into()).or_default();
        let f = m.faults.entry(kind.chars().take(24).collect()).or_default();
        f.n = f.n.saturating_add(1);
        f.at = at;
        f.recent.push(at);
        if f.recent.len() > FAULT_RECENT {
            f.recent.remove(0);
        }
        f.last = msg.chars().filter(|c| !c.is_control()).take(200).collect();
        m.trim_faults(at);
    }

    /// `(repository, kind, fault)` for each fault noted within the last `within` seconds.
    pub fn faults(&self, now: u64, within: u64) -> Vec<(String, String, Fault)> {
        self.metrics.iter().flat_map(|(r, m)| m.faults.iter().filter(move |(_, f)| now.saturating_sub(f.at) <= within).map(move |(k, f)| (r.clone(), k.clone(), f.clone()))).collect()
    }

    /// Repositories whose results hit a bound, and ones with a report nobody reads: for `doctor`.
    pub fn bound_notes(&self) -> Vec<(String, Metrics)> {
        self.metrics.iter().filter(|(_, m)| m.cut > 0 || m.unread > 0).map(|(r, m)| {
            // Earlier ledgers stored the path as supplied by the slot.
            let mut note = m.clone();
            note.unread_path.retain(|c| !c.is_control());
            (r.clone(), note)
        }).collect()
    }
}

impl Metrics {
    pub(super) fn trim_faults(&mut self, at: u64) {
        self.faults.retain(|_, f| at.saturating_sub(f.at) < FAULT_KEEP);
        while self.faults.len() > 12 {
            let Some(k) = self.faults.iter().min_by_key(|(_, f)| f.at).map(|(k, _)| k.clone()) else { break };
            self.faults.remove(&k);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_unread_path_from_a_slot_cannot_add_a_doctor_line() {
        let line = r#"{"sha":"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa","failed":[],"passed":[],"files":0,"refused":0,"cut":false,"unread":["reports/odd\nPASS \r\u001b[32mout.xml"]}"#;
        let batch: crate::flaky::Batch = serde_json::from_str(line).unwrap();
        let mut ledger = Ledger::default();
        ledger.note_cut_and_unread("o/r", batch.cut, batch.unread.first(), 10);
        assert!(!ledger.metrics["o/r"].unread_path.chars().any(char::is_control));
        // A ledger written before paths were cleaned can still hold the original text.
        ledger.metrics.get_mut("o/r").unwrap().unread_path = batch.unread[0].clone();
        let notes = ledger.bound_notes();
        let m = &notes[0].1;
        assert_eq!((m.unread, m.unread_at), (1, 10));
        assert!(!m.unread_path.chars().any(char::is_control), "{:?}", m.unread_path);
        assert!(m.unread_path.starts_with("reports/odd") && m.unread_path.ends_with("out.xml"));
    }

    #[test]
    fn a_thirteenth_fault_evicts_the_least_recent_kind_even_after_a_refresh() {
        let mut l = Ledger::default();
        for i in 0..12 {
            l.fault("o/r", &format!("k{i}"), "error", 10 + i);
        }
        l.fault("o/r", "k0", "again", 22);
        l.fault("o/r", "new", "error", 23);
        let kinds: Vec<_> = l.faults(23, 60).into_iter().map(|(_, k, _)| k).collect();
        assert_eq!(kinds.len(), 12);
        assert!(kinds.iter().any(|k| k == "k0") && !kinds.iter().any(|k| k == "k1"));
    }

    #[test]
    fn typical_job_time_is_the_mean_of_earlier_days_and_bounded_in_days() {
        let mut l = Ledger::default();
        assert_eq!(l.typical_day_secs("o/r", 100 * DAY), None);
        l.job_time("o/r", 500, 100 * DAY + 5);
        assert_eq!(l.typical_day_secs("o/r", 100 * DAY + 9), Some(500), "only today is known");
        l.job_time("o/r", 3000, 98 * DAY);
        l.job_time("o/r", 1000, 99 * DAY);
        assert_eq!(l.typical_day_secs("o/r", 100 * DAY + 9), Some(2000), "the mean of the days before today");
        assert_eq!(l.percent_cap_secs("o/r", 5, 100 * DAY + 9), 100);
        assert_eq!(l.percent_cap_secs("o/x", 5, 100 * DAY), BUDGET_FLOOR_SECS, "no history: the floor");
        for d in 0..40 {
            l.job_time("o/r", 1, d * DAY);
        }
        assert!(l.metrics["o/r"].job_days.len() <= JOB_DAYS);
    }

    #[test]
    fn a_fault_is_counted_for_the_last_day_only_and_one_older_than_the_day_is_not_reported() {
        let mut l = Ledger::default();
        for i in 0..3 {
            l.fault("o/r", "check-run", "answered 500", 10 * DAY + i);
        }
        let n = |l: &Ledger, at: u64| l.faults(at, DAY).into_iter().map(|(_, _, f)| f.in_last(at, DAY)).collect::<Vec<_>>();
        assert_eq!(n(&l, 10 * DAY + 100), vec![3], "three in that day");
        l.fault("o/r", "check-run", "answered 502", 12 * DAY);
        assert_eq!(n(&l, 12 * DAY + 100), vec![1], "two days later, one in the last day: the three of before are not counted");
        assert!(n(&l, 14 * DAY).is_empty(), "a day without a new one: nothing is said");
        for i in 0..100 {
            l.fault("o/r", "event-log", "x", 20 * DAY + i);
        }
        let f = &l.metrics["o/r"].faults["event-log"];
        assert!(f.recent.len() <= FAULT_RECENT && f.in_last(20 * DAY + 100, DAY) == FAULT_RECENT, "the count is bounded and says the bound");
        assert!(!l.metrics["o/r"].faults.contains_key("check-run"), "a kind not seen for a week is forgotten");
    }

    #[test]
    fn a_red_test_is_new_when_no_tracked_commit_but_this_one_ran_it() {
        let mut l = Ledger::default();
        let sha = "1".repeat(40);
        let info = super::super::RunInfo { branch: "main".into(), head_sha: sha.clone(), tracked: true, ..Default::default() };
        let b = |sha: &str, names: &[&str]| super::super::Batch { sha: sha.into(), failed: names.iter().map(|n| n.to_string()).collect(), ..Default::default() };
        l.add_pending("o/r", "t", 1, b(&"0".repeat(40), &["old::t"]), 10);
        l.settle_run("o/r", 1, &super::super::RunInfo { head_sha: "0".repeat(40), ..info.clone() }, 0);
        l.add_pending("o/r", "t", 2, b(&sha, &["old::t", "new::t"]), 20);
        l.settle_run("o/r", 2, &info, 0);
        let red = vec!["old::t".to_string(), "new::t".to_string()];
        assert_eq!(l.new_among("o/r", "", "", &sha, &red), vec!["new::t".to_string()], "this commit's own record does not make it known");
        assert_eq!(l.new_among("o/r", "", "", &"2".repeat(40), &red), Vec::<String>::new(), "later, both are known");
    }
}
