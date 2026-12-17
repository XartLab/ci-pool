//! Fail First: when a batch fails, every part of its split starts knowing which checks failed, and
//! when one of those fails again in a part, the culprit is there: the rest of that part's runs are
//! stopped and its runners given back. No check is skipped to turn a part green: a part whose
//! suspects pass runs everything.
//!
//! What fails is a check (a job of a workflow run) here, not a single test: the queue reads what
//! GitHub reports, and does not choose the order a job runs its tests in.

/// The checks of a failed batch that a part of its split watches: those that failed, without the
/// ones listed to be left out, once each, in name order.
pub fn suspects(failed: &[String], skip: &[String]) -> Vec<String> {
    let mut v: Vec<String> = failed.iter().filter(|f| !skip.iter().any(|s| s == *f)).cloned().collect();
    v.sort();
    v.dedup();
    v
}

/// The suspects that have failed again in a part. Non-empty: the culprit is in this part.
pub fn again(suspects: &[String], failed_now: &[String]) -> Vec<String> {
    suspects.iter().filter(|s| failed_now.contains(s)).cloned().collect()
}

/// An estimate of the seconds a stop saved: a part that runs to the end takes about as long as
/// the batches that passed, so the saving is what was not run. 0 when nothing is known or the
/// part was already slower than that.
pub fn saved_secs(typical_run_secs: Option<f64>, stopped_after_secs: u64) -> f64 {
    typical_run_secs.map_or(0.0, |t| (t - stopped_after_secs as f64).max(0.0))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn the_suspects_are_the_failed_checks_once_each_without_the_ones_left_out() {
        assert_eq!(suspects(&names(&["test", "lint", "test", "e2e"]), &names(&["e2e"])), names(&["lint", "test"]));
        assert!(suspects(&[], &[]).is_empty());
    }

    #[test]
    fn a_part_holds_the_culprit_when_a_suspect_fails_again_and_not_when_only_others_do() {
        let s = names(&["test", "lint"]);
        assert_eq!(again(&s, &names(&["test", "build"])), names(&["test"]));
        assert!(again(&s, &names(&["build"])).is_empty());
        assert!(again(&[], &names(&["test"])).is_empty(), "no suspects: nothing to stop on");
    }

    #[test]
    fn the_time_saved_is_what_a_typical_run_has_left_when_it_is_stopped() {
        assert_eq!(saved_secs(Some(600.0), 100), 500.0);
        assert_eq!(saved_secs(Some(600.0), 900), 0.0);
        assert_eq!(saved_secs(None, 10), 0.0);
    }
}
