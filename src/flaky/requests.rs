//! A claim and its charge are written together before the HTTP request. A crash between
//! the write and transmission may forgo a retry, but cannot issue a second one.
use super::Ledger;
use serde::{Deserialize, Serialize};

const MAX_CLAIMS: usize = 4096;
const DAY: u64 = 86_400;

#[derive(Serialize, Deserialize, Debug)]
pub(super) struct Claim {
    repo: String,
    run: u64,
    attempt: u64,
    job: Option<u64>,
    at: u64,
    reserved: u64,
}

impl Ledger {
    pub fn requested_attempt(&self, repo: &str, run: u64) -> Option<(u64, u64)> {
        self.claims.iter().rev().find(|c| c.repo == repo && c.run == run && c.job.is_none()).map(|c| (c.attempt, c.at))
    }

    pub fn claimed(&self, repo: &str, run: u64, attempt: u64, job: Option<u64>) -> bool {
        self.claims.iter().any(|c| c.repo == repo && c.run == run && c.attempt == attempt && c.job == job)
    }

    pub fn claim(&mut self, repo: &str, run: u64, attempt: u64, job: Option<u64>, secs: u64, at: u64) -> Result<(), String> {
        if self.claimed(repo, run, attempt, job) { return Err(format!("run {run} attempt {attempt} already requested")); }
        self.claims.retain(|c| c.at + DAY > at);
        if self.claims.len() >= MAX_CLAIMS { return Err(format!("{MAX_CLAIMS} rerun requests in one day")); }
        self.claims.push(Claim { repo: repo.into(), run, attempt, job, at, reserved: secs });
        Ok(())
    }

    pub fn finish_claim(&mut self, sent: bool) {
        if sent {
            self.claims.last_mut().expect("request in progress").reserved = 0;
        } else {
            self.claims.pop().expect("request in progress");
        }
    }

    pub(super) fn reserved(&self, repo: &str, at: u64) -> u64 {
        self.claims.iter().filter(|c| c.repo == repo && c.at + DAY > at).map(|c| c.reserved).sum()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn claims_survive_restart_and_cannot_evict_an_unsettled_charge_at_capacity() {
        let mut l = Ledger::default();
        for run in 1..=MAX_CLAIMS as u64 { l.claim("o/r", run, 1, None, 1, 1).unwrap(); }
        let mut restored: Ledger = serde_json::from_slice(&serde_json::to_vec(&l).unwrap()).unwrap();
        assert!(restored.claim("o/r", 1, 1, None, 1, DAY).is_err());
        assert!(restored.claim("o/r", 99999, 1, None, 1, DAY).is_err());
        assert_eq!(restored.spent_today("o/r", DAY), MAX_CLAIMS as u64);
        restored.claim("o/r", 99999, 1, None, 1, DAY + 1).unwrap();
        assert_eq!(restored.spent_today("o/r", DAY + 1), 1);
    }
}
