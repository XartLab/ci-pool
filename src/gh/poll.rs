use super::*;

/// The job GitHub assigned to a JIT runner. Any queued job with matching labels
/// can have prompted that runner's registration.
pub struct Assignment {
    pub job_id: u64,
    pub run: u64,
    pub event: String,
    pub size: String,
    pub result: String,
}

impl Job {
    fn result(&self) -> &str {
        match self.conclusion.as_deref() {
            Some("success") => "succeeded",
            Some("failure") => "failed",
            Some(s) => s,
            None => "",
        }
    }

    pub fn assignment(&self, repo: &str, run: &Run) -> Assignment {
        Assignment {
            job_id: self.id,
            run: run.id,
            event: run.event.clone(),
            size: crate::peaks::job_key(repo, &run.path, &self.name),
            result: self.result().into(),
        }
    }
}

impl Gh {
    /// Visit the latest attempt's jobs, stopping once the runner sought is found.
    fn visit_jobs(&self, repo: &str, run_id: u64, mut visit: impl FnMut(Job) -> bool) -> Result<Vec<String>, String> {
        let mut paths = Vec::new();
        let mut path = format!("/repos/{repo}/actions/runs/{run_id}/jobs?filter=latest&per_page=100");
        let cut = loop {
            let (got, next) = self.get_page(&path)?;
            let page: JobsPage = serde_json::from_slice(got.body()).map_err(|e| format!("{path}: {e}"))?;
            paths.push(path);
            if page.jobs.into_iter().any(&mut visit) {
                return Ok(paths);
            }
            match crate::paging::follow(&paths, next, PAGE_BOUND) {
                Ok(n) => path = n,
                Err(cut) => break cut,
            }
        };
        self.cut(&format!("jobs of run {run_id} of {repo}"), cut.as_ref());
        Ok(paths)
    }

    pub(super) fn fetch_jobs(&self, repo: &str, run: &Run, observe: &dyn Fn(&Run, Job)) -> Result<(Vec<QueuedJob>, Vec<String>), String> {
        let mut queue = Vec::new();
        let paths = self.visit_jobs(repo, run.id, |j| {
            match j.status.as_str() {
                "queued" => queue.push(QueuedJob { repo: repo.into(), job_id: j.id, name: j.name, labels: j.labels, queued_at: parse_iso(&j.created_at).unwrap_or(0), outside: false, urgent: false, size_key: String::new() }),
                "in_progress" | "completed" => observe(run, j),
                _ => {}
            }
            false
        })?;
        Ok((queue, paths))
    }

    /// A short job can already have left both active lists by the slot's exit.
    /// Search recent runs and the runs the pool saw waiting, including older reruns.
    pub fn assigned_run(&self, repo: &str, runner: &str, id: u64) -> Result<Option<Assignment>, String> {
        let path = format!("/repos/{repo}/actions/runs?per_page=100");
        let recent: RunsPage = serde_json::from_slice(self.fresh(&path)?.body()).map_err(|e| format!("{path}: {e}"))?;
        let mut waiting: HashSet<u64> = self.runs.lock().unwrap_or_else(|e| e.into_inner()).iter()
            .filter(|(_, e)| e.repo == repo && !e.queued.is_empty()).map(|(&run, _)| run).collect();
        for run in recent.workflow_runs {
            waiting.remove(&run.id);
            if run.status == "queued" { continue; }
            if let Some(job) = self.runner_job(repo, run.id, runner, id)? {
                return Ok(Some(job.assignment(repo, &run)));
            }
        }
        for run_id in waiting {
            if let Some(job) = self.runner_job(repo, run_id, runner, id)? {
                let path = format!("/repos/{repo}/actions/runs/{run_id}");
                let run = serde_json::from_slice(self.get(&path)?.body()).map_err(|e| format!("{path}: {e}"))?;
                return Ok(Some(job.assignment(repo, &run)));
            }
        }
        Ok(None)
    }

    fn runner_job(&self, repo: &str, run: u64, runner: &str, id: u64) -> Result<Option<Job>, String> {
        let mut found = None;
        self.visit_jobs(repo, run, |job| {
            if job.runner_name.as_deref() != Some(runner) || job.runner_id != Some(id) {
                return false;
            }
            found = Some(job);
            true
        })?;
        Ok(found)
    }

    pub fn poll_result(&self, repo: &str, job_id: u64) -> Result<String, String> {
        let path = format!("/repos/{repo}/actions/jobs/{job_id}");
        let job: Job = serde_json::from_slice(self.get(&path)?.body()).map_err(|e| format!("{path}: {e}"))?;
        Ok(job.result().into())
    }
}
