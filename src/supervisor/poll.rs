use super::*;

impl Pool {
    pub(super) fn poll(&mut self) -> Vec<(String, Result<Vec<QueuedJob>, String>)> {
        self.poll_ended();
        let runners: HashMap<_, _> = self.jobs.iter().map(|(&id, j)| ((j.repo.as_str(), j.name.as_str(), j.runner_id), id)).collect();
        let assignments = Mutex::new(Vec::new());
        let (cfg, gh) = (&self.cfg, &*self.gh);
        let repos = &cfg.repos;
        let next = AtomicUsize::new(0);
        let results = Mutex::new(Vec::new());
        thread::scope(|s| {
            for _ in 0..cfg.host.poll_threads.min(repos.len()) {
                s.spawn(|| loop {
                    let i = next.fetch_add(1, Ordering::Relaxed);
                    if i >= repos.len() {
                        break;
                    }
                    let repo = repos[i].as_str();
                    let observe = |run: &gh::Run, job: gh::Job| {
                        let (Some(name), Some(runner_id)) = (job.runner_name.as_deref(), job.runner_id) else { return };
                        if let Some(&id) = runners.get(&(repo, name, runner_id)) {
                            assignments.lock().unwrap_or_else(|e| e.into_inner()).push((id, job.assignment(repo, run)));
                        }
                    };
                    let r = catch_unwind(AssertUnwindSafe(|| gh.demand(cfg, repo, &observe))).unwrap_or_else(|_| Err("poll panicked".to_string()));
                    results.lock().unwrap_or_else(|e| e.into_inner()).push((repos[i].clone(), r));
                });
            }
        });
        for (id, assignment) in assignments.into_inner().unwrap_or_else(|e| e.into_inner()) {
            self.assigned(id, assignment, false);
        }
        results.into_inner().unwrap_or_else(|e| e.into_inner())
    }

    fn assigned(&mut self, id: u64, assignment: gh::Assignment, exiting: bool) {
        let job = self.jobs.get_mut(&id).expect("runner from this poll");
        let gh::Assignment { job_id, run, mut size, result, event } = assignment;
        if let Some((_, _, bound, previous)) = self.reruns.runs.get(&job.name) {
            if *bound != run || result.is_empty() || !previous.is_empty() { return; }
        }
        if result.is_empty() {
            self.poll_jobs.insert(job.name.clone(), job_id);
        } else {
            self.poll_jobs.remove(&job.name);
        }
        // A completed runner can no longer take a note or a limit change on stdin.
        if exiting || !result.is_empty() {
            job.size_key = std::mem::take(&mut size);
        }
        if exiting && result.is_empty() {
            self.reruns.tests.note_event(&job.repo, run, &event, mono());
            self.reruns.runs.insert(job.name.clone(), (mono(), job.repo.clone(), run, result));
            self.sync_held();
            return;
        }
        let (runner, repo) = (job.name.clone(), job.repo.clone());
        self.on_event(Event::Job { runner, repo, run_id: run, result, size, event });
    }

    /// Called before the slot is removed and its results are handed to the ledger.
    pub(super) fn poll_exit(&mut self, id: u64) {
        let Some(job) = self.jobs.get(&id) else { return };
        if self.reruns.runs.contains_key(&job.name) { return; }
        match self.gh.assigned_run(&job.repo, &job.name, job.runner_id) {
            Ok(Some(a)) => self.assigned(id, a, true),
            Ok(None) => log!("poll {}: GitHub has no job for runner {}", job.repo, job.name),
            Err(e) => log!("poll {} runner {}: {e}", job.repo, job.name),
        }
    }

    /// The slot can exit before GitHub reports its conclusion. Only look at the
    /// run already bound to that slot, even after it leaves the active lists.
    fn poll_ended(&mut self) {
        self.poll_jobs.retain(|runner, _| self.reruns.runs.contains_key(runner));
        let mut completed = Vec::new();
        for (runner, &job_id) in &self.poll_jobs {
            if !self.reruns.ends.contains_key(runner) { continue; }
            let (_, repo, run, _) = &self.reruns.runs[runner];
            match self.gh.poll_result(repo, job_id) {
                Ok(result) if !result.is_empty() => completed.push(Event::Job { runner: runner.clone(), repo: repo.clone(), run_id: *run, result, size: String::new(), event: String::new() }),
                Ok(_) => {}
                Err(e) => log!("poll {repo} runner {runner}: {e}"),
            }
        }
        for event in completed { self.on_event(event); }
    }

    pub(super) fn collect(&mut self, results: Vec<(String, Result<Vec<QueuedJob>, String>)>) -> Vec<QueuedJob> {
        let mut queue = Vec::new();
        let mut errs = BTreeMap::new();
        for (repo, r) in results {
            match r {
                Ok(mut q) => queue.append(&mut q),
                Err(e) => {
                    errs.insert(repo, e);
                }
            }
        }
        for (repo, e) in &errs {
            if self.errors.get(repo) != Some(e) {
                log!("poll {repo}: {e}");
            }
        }
        for repo in self.errors.keys() {
            if !errs.contains_key(repo) {
                log!("poll {repo}: ok again");
            }
        }
        self.errors = errs;
        queue
    }
}

#[cfg(test)]
mod tests;
