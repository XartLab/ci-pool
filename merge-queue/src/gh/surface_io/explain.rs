//! The GitHub reads behind the lines that explain why a batch left (`surface::evidence`): the
//! runs of the tested commit, the jobs of those that explain it, and, for a timeout or no CI, the
//! base branch's required checks that never reported on that commit.
use super::Io;
use crate::gh::wire::Path;
use crate::protect;
use crate::surface::{evidence, Reason};
use serde_json::Value;
use std::collections::BTreeMap;

impl Io {
    /// The lines for `reason` on tested commit `sha`. What cannot be read is left out and handed
    /// over once by `note`: a run whose jobs were not read is named as itself.
    pub(super) fn explain(&mut self, sha: &str, reason: Reason) -> Vec<String> {
        let runs = match self.w.0.run_list(sha) {
            Ok(r) => r,
            Err(e) => {
                self.w.0.note = Some(e);
                return Vec::new();
            }
        };
        let mut jobs: BTreeMap<u64, Vec<Value>> = BTreeMap::new();
        for id in evidence::worth_reading(reason, &runs) {
            match self.jobs(id) {
                Ok(j) => {
                    jobs.insert(id, j);
                }
                Err(e) => self.w.0.note = Some(e),
            }
        }
        let never = if matches!(reason, Reason::ChecksTimeout | Reason::NoCi) { self.never_reported(sha) } else { Vec::new() };
        evidence::lines(reason, &runs, &jobs, &never)
    }

    /// The jobs of the latest attempt of a run.
    fn jobs(&mut self, run: u64) -> Result<Vec<Value>, String> {
        let path = Path::repo(&self.w.0.names.repo).then("/actions/runs").num(run).then("/jobs").query("filter", "latest");
        crate::gh::facts::list_all(&mut self.w.0, &path, "jobs", crate::gh::PAGE_LIMIT)
    }

    /// The base branch's required checks that did not report on `sha`.
    fn never_reported(&mut self, sha: &str) -> Vec<String> {
        let required = self.w.0.base_demands().checks;
        if required.is_empty() {
            return Vec::new();
        }
        match self.w.0.checks_of(sha) {
            Ok(seen) => protect::never_reported(&required, &seen.into_keys().collect::<Vec<_>>()),
            Err(e) => {
                self.w.0.note = Some(e);
                Vec::new()
            }
        }
    }
}
