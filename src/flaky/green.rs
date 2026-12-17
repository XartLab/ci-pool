//! A successful job gets one series of extra attempts per commit, under its GitHub identity.
use super::{rerun, seen::Known, Ledger, RunCtx, Scope};
use crate::config::Tests;
use crate::quarantine::{Excuse, JobResult};
use serde::{Deserialize, Serialize};

#[derive(Debug, Serialize, Deserialize)]
pub(super) struct Series {
    run: u64,
    attempt: u64,
    count: u64,
}

impl Ledger {
    fn result(&self, repo: &str, ctx: &RunCtx, name: &str) -> Option<usize> {
        let scope = Scope::new(repo, "", &ctx.workflow, name);
        self.commits.iter().position(|c| c.sha == ctx.sha && scope.holds(&c.repo, &c.job, &c.workflow))
    }

    pub fn green_job(&self, cfg: &Tests, repo: &str, ctx: &RunCtx, run: u64, job: &JobResult, now: u64) -> Excuse {
        let name = job.name();
        let Some(i) = self.result(repo, ctx, name) else { return Excuse::No };
        let c = &self.commits[i];
        if c.run != run || ctx.attempt > cfg.rerun_new || c.green.as_ref().map_or(ctx.attempt != 1, |s| s.run != run || s.attempt + 1 != ctx.attempt || s.count >= cfg.rerun_new) {
            return Excuse::No;
        }
        let key = self.history_job(repo, &ctx.workflow, name);
        if !self.seen.get(repo).is_some_and(|t| t.complete(&ctx.workflow, &key))
            || rerun::listed(&cfg.no_rerun_jobs, repo, name) || super::repofile::names(&job.optout_jobs, name) {
            return Excuse::No;
        }
        let new = |hash: &str| cfg.rerun_new_tests && self.seen_state(repo, &ctx.workflow, &key, &ctx.sha, hash) == Known::New;
        let eligible = if job.green.is_empty() {
            job.optout_tests.is_empty() && cfg.no_rerun_tests.is_empty() && job.passed.iter().any(|h| new(h))
        } else {
            job.green.iter().any(|(id, file)| {
                !rerun::listed(&cfg.no_rerun_tests, repo, id) && !super::repofile::names(&job.optout_tests, id)
                    && (new(&super::short_hash(id)) || (cfg.rerun_changed_tests && rerun::changed_test(file, id, &ctx.changed)))
            })
        };
        if !eligible { return Excuse::No; }
        rerun::budget(cfg, self, repo, now, job.secs, name.into())
    }

    pub fn requested_green(&mut self, repo: &str, ctx: &RunCtx, run: u64, job: &JobResult, at: u64) {
        let i = self.result(repo, ctx, job.name()).expect("authorized against this commit");
        let s = self.commits[i].green.get_or_insert(Series { run, attempt: 0, count: 0 });
        s.attempt = ctx.attempt;
        s.count += 1;
        self.spend(repo, job.secs, at);
    }

    pub fn requested_jobs(&self, repo: &str, ctx: &RunCtx, run: u64) -> Vec<String> {
        self.commits.iter().filter(|c| c.repo == repo && c.sha == ctx.sha && c.workflow == ctx.workflow
            && c.green.as_ref().is_some_and(|s| s.run == run && s.attempt + 1 == ctx.attempt))
            .map(|c| c.job.clone()).collect()
    }
}
