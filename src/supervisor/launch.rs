use super::*;

pub(super) const STRIKE_WINDOW_SECS: u64 = 60;

pub(super) const RUNNER_STALE_EXITS: [i32; 3] = [3, 4, 7];

pub(super) fn blame(busy: bool, closed: Option<&str>, ended: &str, demand: bool) -> bool {
    if busy {
        return false;
    }
    match (closed, ended) {
        (Some("drain" | "stop"), _) => false,
        (_, "stdin" | "disk" | "max" | "watcher_failed") => false,
        (Some("idle"), _) | (_, "idle") => demand,
        _ => true,
    }
}

#[derive(Default, Clone, Debug)]
pub(super) struct Strike {
    pub(super) count: u32,
    pub(super) until: u64,
    pub(super) last: u64,
}

pub(super) fn count_strike(s: &mut Strike, at: u64, limit: u32, base: u64, max: u64, window: u64) -> bool {
    if s.count > 0 && at < s.last + window {
        return false;
    }
    s.count += 1;
    s.last = at;
    if s.count >= limit {
        s.until = at + (base << (s.count - limit).min(8)).min(max);
    }
    true
}

impl Job {
    /// A job of the sample config's first class, started now, with no stdin.
    #[cfg(test)]
    pub(super) fn for_test(name: &str, pid: u32, busy: Arc<AtomicBool>) -> Job {
        Job { request: 0, source: refusal::Source::Poll, repo: "o/a".into(), key: "k".into(), labels: vec![], job_labels: vec![], class: 0, mem_mb: 1000, cpu_c: 0, mem_max_mb: 2000, size_key: String::new(), domain: None, runner_id: 1, name: name.into(), started: mono(), max_secs: 0, pid, outside: false, killed: false, kill_said: false, close_reason: None, busy, stdin: None }
    }

    fn was_requested_by(&self, q: &QueuedJob, waiting: &HashMap<u64, Arc<refusal::Run>>) -> bool {
        if q.repo != self.repo || q.labels != self.job_labels || q.outside != self.outside {
            return false;
        }
        match &self.source {
            refusal::Source::Set(Some(run)) => waiting.get(&q.job_id) == Some(run),
            refusal::Source::Set(None) if waiting.contains_key(&q.job_id) => false,
            _ => self.request == q.job_id && q.size_key == self.size_key,
        }
    }

    /// Whether the log says the hard kill of this job now: once for a job, though a stop that could not be made is asked again at
    /// every pass (before, each pass said it again, a line a pass for as long as the distro did not take the stop).
    pub(super) fn say_kill(&mut self) -> bool {
        !std::mem::replace(&mut self.kill_said, true)
    }
}

pub(super) struct Job {
    /// The queue entry that asked for this runner, before GitHub assigns any job.
    request: u64,
    source: refusal::Source,
    pub(super) repo: String,
    pub(super) key: String,
    pub(super) labels: Vec<String>,
    pub(super) job_labels: Vec<String>,
    pub(super) class: usize,
    pub(super) mem_mb: u64,
    pub(super) cpu_c: u64,
    pub(super) mem_max_mb: u64,
    /// Which job it runs, as its memory is kept: a guess until GitHub says which it got.
    pub(super) size_key: String,
    pub(super) domain: Option<usize>,
    pub(super) runner_id: u64,
    pub(super) name: String,
    pub(super) started: u64,
    pub(super) max_secs: u64,
    pub(super) pid: u32,
    /// Started for code from outside the repository.
    pub(super) outside: bool,
    pub(super) killed: bool,
    /// The log has said the hard kill of this job.
    pub(super) kill_said: bool,
    pub(super) close_reason: Option<&'static str>,
    pub(super) busy: Arc<AtomicBool>,
    pub(super) stdin: Option<Box<dyn Write + Send>>,
}

/// How many jobs each cache domain of the CPU carries, shared so that a claim can give its place back on its own.
#[derive(Clone, Default)]
pub(super) struct Load(Arc<Mutex<Vec<u32>>>);

impl Load {
    fn with<T>(&self, f: impl FnOnce(&mut Vec<u32>) -> T) -> T {
        f(&mut self.0.lock().unwrap_or_else(|e| e.into_inner()))
    }

    /// The domains of this machine, nothing carried.
    pub(super) fn reset(&self, domains: usize) {
        self.with(|l| *l = vec![0; domains]);
    }

    #[cfg(test)]
    pub(super) fn counts(&self) -> Vec<u32> {
        self.with(|l| l.clone())
    }

    /// A place for a job of `threads` threads: it is the claim's until it is handed to the job (`Claim::hand_over`)
    /// and is given back if the claim is dropped before, whichever way (an error, a panic).
    pub(super) fn claim(&self, t: &Topo, threads: usize, big_l3: bool) -> Claim {
        let domain = self.with(|l| topo::alloc(t, l, threads, big_l3));
        Claim { load: self.clone(), domain, held: true }
    }

    /// A job ended: its domain has room again.
    pub(super) fn release(&self, domain: Option<usize>) {
        self.with(|l| topo::release(l, domain));
    }
}

/// A place in a domain that is held for a job that is being started.
pub(super) struct Claim {
    load: Load,
    domain: Option<usize>,
    held: bool,
}

impl Claim {
    pub(super) fn domain(&self) -> Option<usize> {
        self.domain
    }

    /// The job now holds the place (and gives it back when it ends): the claim lets go of it.
    pub(super) fn hand_over(mut self) -> Option<usize> {
        self.held = false;
        self.domain
    }
}

impl Drop for Claim {
    fn drop(&mut self) {
        if self.held {
            self.load.release(self.domain);
        }
    }
}

/// A runner registered with GitHub for a job that is being started, and what removes it again: it is removed when this is dropped,
/// whichever way (an error, a panic) the start ends before the job is in `jobs`; `keep` is the job having it (it is removed when
/// the job ends, `Pool::end_job`). The removal is a call to GitHub, made on a thread of its own so that a slow answer holds nothing.
pub(super) struct RunnerClaim {
    name: String,
    remove: Option<Box<dyn FnOnce() -> Result<(), String> + Send>>,
}

impl RunnerClaim {
    pub(super) fn new(name: String, remove: impl FnOnce() -> Result<(), String> + Send + 'static) -> RunnerClaim {
        RunnerClaim { name, remove: Some(Box::new(remove)) }
    }

    /// The job holds the runner now.
    pub(super) fn keep(mut self) {
        self.remove = None;
    }
}

impl Drop for RunnerClaim {
    fn drop(&mut self) {
        let Some(remove) = self.remove.take() else { return };
        let name = self.name.clone();
        let started = std::thread::Builder::new().name("remove-runner".into()).spawn(move || match remove() {
            Ok(()) => log!("launch {name}: the job did not start: its runner was removed"),
            Err(e) => log!("launch {name}: the job did not start, and its runner could not be removed: {e}"),
        });
        if let Err(e) = started {
            log!("launch {}: the job did not start and no thread could be had to remove its runner: {e}", self.name);
        }
    }
}

/// The slot (its `wsl.exe` or Windows process) of a job that is being started: ended when this is dropped, whichever way the start
/// ends before the job is in `jobs`; `watch` is the job's own watcher taking it over.
pub(super) struct SlotClaim(Option<Child>);

impl SlotClaim {
    pub(super) fn new(child: Child) -> SlotClaim {
        SlotClaim(Some(child))
    }

    pub(super) fn child(&mut self) -> &mut Child {
        self.0.as_mut().expect("a slot claim holds its process until it is handed over")
    }

    /// The watcher has it now.
    pub(super) fn hand_over(mut self) -> Child {
        self.0.take().expect("a slot claim holds its process until it is handed over")
    }
}

impl Drop for SlotClaim {
    fn drop(&mut self) {
        if let Some(mut c) = self.0.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

/// What holds every job start for GitHub's limits. In poll mode the runner's registration is a
/// REST call, so the wait for that quota holds it. With scale sets the runner comes from the
/// scale set's own service, which that quota does not cover: no wait of this client holds a start.
pub(super) fn start_held(scale_sets: bool, first_wait: Option<String>) -> Option<String> {
    if scale_sets { None } else { first_wait }
}

/// What every waiting job says when something holds all of them (empty: nothing does). A rate
/// limit comes first: nothing can be asked of GitHub while it lasts, whatever else is wrong.
pub(super) fn closed_for_all(limit: Option<&str>, resources_ok: bool, short: &str, guest_ok: bool, guest_msg: &str, hold: bool) -> String {
    if let Some(w) = limit {
        w.to_string()
    } else if !resources_ok {
        format!("the machine is short: {short}")
    } else if !guest_ok {
        format!("the distro is not ready: {guest_msg}")
    } else if hold {
        "the pool pauses after a runner could not be started".to_string()
    } else {
        String::new()
    }
}

impl Pool {
    pub(super) fn make_jit(&self, s: &Spawn, name: &str, labels: &[String]) -> Result<gh::Jit, gh::JitErr> {
        if !self.scale() {
            return self.gh.jit(&s.repo, name, labels, self.cfg.wsl.runner_group);
        }
        let fail = |msg: String| gh::JitErr { transient: true, msg };
        let h = self.listen.set_of(&s.repo, &s.labels).map(|i| &self.listen.sets[i]).ok_or_else(|| fail("no scale set for this job".into()))?;
        let id = h.id.load(Ordering::Relaxed);
        if id == 0 {
            return Err(fail("scale set not registered yet".into()));
        }
        h.client.jit(id, name).map(|j| gh::Jit { runner_id: j.runner_id, encoded: j.encoded }).map_err(fail)
    }

    pub(super) fn drop_runner(&self, repo: &str, job_labels: &[String], runner_id: u64) -> Result<(), String> {
        self.runner_remover(repo, job_labels, runner_id)()
    }

    /// What removes a runner, owning what it needs: it is run on a thread of its own when a claim of a runner is dropped.
    pub(super) fn runner_remover(&self, repo: &str, job_labels: &[String], runner_id: u64) -> impl FnOnce() -> Result<(), String> + Send + 'static {
        let set = self.listen.set_of(repo, job_labels).filter(|_| self.scale()).map(|i| self.listen.sets[i].client.clone());
        let (gh, repo) = (self.gh.clone(), repo.to_string());
        move || match set {
            Some(client) => client.remove_runner(runner_id),
            None => gh.delete_runner(&repo, runner_id),
        }
    }

    pub(super) fn live_view(&self, before: &HashSet<u64>) -> Vec<Live> {
        self.jobs
            .iter()
            .map(|(id, j)| Live {
                repo: j.repo.clone(),
                labels: j.labels.clone(),
                class: j.class,
                mem_mb: j.mem_mb,
                cpu_c: j.cpu_c,
                starting: !j.busy.load(Ordering::Relaxed) || before.contains(id),
            })
            // What an earlier supervisor's jobs still hold is not free for these.
            .chain(self.earlier.as_live())
            .collect()
    }

 
 
    pub(super) fn demand_for(&self, j: &Job) -> bool {
        let runner = sched::lower(&j.labels);
        self.last_queue.iter().any(|q| q.repo.eq_ignore_ascii_case(&j.repo) && sched::covers(&runner, &sched::lower(&q.labels)))
    }

    /// Keeps what each waiting job waits for (shown by `ci-pool` and in status.json) and logs
    /// it when it is new or has changed in kind, not on every look.
    pub(super) fn note_waits(&mut self, queue: &[sched::QueuedJob], waits: Vec<(u64, String)>) {
        let kind = |w: &str| w.split([':', ' ']).next().unwrap_or("").to_string();
        for (id, why) in &waits {
            if self.admit.waits.get(id).map(|old| kind(old)) != Some(kind(why)) {
                if let Some(q) = queue.iter().find(|q| q.job_id == *id) {
                    log!("wait repo={} job={} labels={}: {why}", q.repo, q.name, q.labels.join(","));
                }
            }
        }
        self.admit.waits = waits.into_iter().collect();
    }

    pub(super) fn launch(&mut self, s: Spawn) {
        self.admit.seq += 1;
        let id = now_ms() * 100 + self.admit.seq % 100;
        let name = format!("{}{:x}", self.cfg.wsl.name_prefix, id);
        let labels = sched::register_labels(&self.cfg, &s.labels);
        let jit = match self.make_jit(&s, &name, &labels) {
            Ok(j) => j,
            Err(e) => {
                log!("jit repo={} key={}: {}", s.repo, s.key, e.msg);
                if e.transient {
                    self.guest.infra_fail(&self.cfg, "github jit");
                } else {
                    self.admit.strike(&self.cfg, &s.repo, &s.key, 0);
                }
                return;
            }
        };
        // From here the runner is registered with GitHub: it is removed again by any way out before the job is in `jobs`.
        let runner = RunnerClaim::new(name.clone(), self.runner_remover(&s.repo, &s.labels, jit.runner_id));
        let class = self.cfg.class[s.class].clone();
        // The place is held by the claim until the job is in `jobs`; any way out before that gives it back.
        let (claim, cpus) = match (&self.admit.topo, self.cfg.host.pin_domains) {
            (Some(t), true) => {
                let c = self.admit.load.claim(t, class.threads as usize, class.big_l3);
                let cpus = topo::cpus_of(t, c.domain());
                (c, cpus)
            }
            _ => (Claim { load: self.admit.load.clone(), domain: None, held: true }, String::new()),
        };
        let budget = if class.windows { self.cfg.win.mem_budget_mb } else { self.cfg.host.mem_budget_mb };
        let mem_max = ((s.mem_mb as f64 * self.cfg.wsl.mem_max_factor) as u64).max(class.mem_mb).min(budget);
        let spec = wsl::SlotSpec {
            id,
            repo: s.repo.clone(),
            mem_max_mb: mem_max,
            threads: class.threads,
            targets: class.targets,
            max_secs: class.max_secs,
            cpus: cpus.clone(),
            public: self.cfg.public_repos.iter().any(|p| p.eq_ignore_ascii_case(&s.repo)),
            real_paths: class.real_paths,
            outside: s.outside,
        };
        // The runner and the slot are claims like the place: dropped on the way out, they give the runner back and end the slot.
        let fail = |me: &mut Pool, why: String| {
            log!("launch {name}: {why}");
            me.guest.infra_fail(&me.cfg, "slot launch");
        };
        // A job on Windows itself: the same exchange with the slot, another kind of slot.
        let started = if class.windows {
            crate::winslot::spawn_slot(&self.cfg, &crate::winslot::WinSpec { id, repo: s.repo.clone(), mem_max_mb: mem_max, max_secs: class.max_secs, public: spec.public, threads: class.threads, cpus: cpus.clone(), targets: class.targets })
        } else {
            wsl::spawn_slot(&self.cfg, &spec)
        };
        let mut slot = match started {
            Ok(c) => SlotClaim::new(c),
            Err(e) => return fail(self, e.to_string()),
        };
        let pid = slot.child().id();
        let mut stdin = slot.child().stdin.take();
        let sent = match stdin.as_mut() {
            Some(w) => w.write_all(jit.encoded.as_bytes()).and_then(|_| w.write_all(b"\n")).and_then(|_| w.flush()),
            None => Err(std::io::Error::other("no stdin")),
        };
        if let Err(e) = sent {
            return fail(self, format!("write jit config: {e}"));
        }
        let busy = Arc::new(AtomicBool::new(false));
        log!(
            "spawn id={id} runner={name} repo={} key={} job={} class={} mem_mb={} mem_max_mb={mem_max} cpus={}{}",
            s.repo,
            s.key,
            s.job_id,
            s.class,
            s.mem_mb,
            if spec.cpus.is_empty() { "unpinned" } else { spec.cpus.as_str() },
            if spec.outside { " outside" } else { "" }
        );
        let wait = self.last_queue.iter().find(|q| q.job_id == s.job_id).map(|q| now().saturating_sub(q.queued_at));
        self.day.job_started(now(), wait);
        self.day.save(&self.state_file("day.json"));
        let job = Job {
                request: s.job_id,
                source: refusal::Source::capture(self.scale(), &self.listen.waiting, s.job_id),
                repo: s.repo,
                key: s.key,
                labels,
                job_labels: s.labels,
                class: s.class,
                mem_mb: s.mem_mb,
                cpu_c: s.cpu_c,
                mem_max_mb: mem_max,
                size_key: s.size_key,
                domain: claim.hand_over(),
                runner_id: jit.runner_id,
                name,
                started: mono(),
                max_secs: class.max_secs,
                pid,
                outside: spec.outside,
                killed: false,
                kill_said: false,
                close_reason: None,
                busy: busy.clone(),
                stdin: stdin.map(|s| Box::new(s) as Box<dyn Write + Send>),
        };
        // Nothing below can fail but the OS refusing a thread: the watcher takes the slot (it always delivers its end), the job is in
        // `jobs`, and the runner is its.
        watch(id, slot.hand_over(), busy, self.tx.clone());
        self.jobs.insert(id, job);
        runner.keep();
    }

    /// What the jobs of one side (`windows`: Windows, else the distro) hold of its memory budget, except
    /// job `except`: the jobs this supervisor runs and, in the distro, the units of an earlier supervisor
    /// that are still ending (`earlier.rs`).
    pub(super) fn held_beside(&self, except: Option<u64>, windows: bool) -> u64 {
        let on_side = |c: usize| self.cfg.class.get(c).map(|k| k.windows).unwrap_or(false) == windows;
        let own: u64 = self.jobs.iter().filter(|(k, j)| Some(**k) != except && on_side(j.class)).map(|(_, j)| j.mem_mb).sum();
        own + if windows { 0 } else { self.earlier.mem_mb() }
    }

    /// A job is close to its memory limit: it gets more while the budget has room, instead of
    /// being killed and run again. (Measured before this: a first build was killed at 3000 MB
    /// after 494 s; run again with room it peaked at 5455 MB and passed.)
    pub(super) fn on_need(&mut self, id: u64, used_mb: u64) {
        let windows = |c: usize| self.cfg.class.get(c).map(|k| k.windows).unwrap_or(false);
        let Some(job) = self.jobs.get(&id) else { return };
        let side = windows(job.class);
        let budget = if side { self.cfg.win.mem_budget_mb } else { self.cfg.host.mem_budget_mb };
        let others = self.held_beside(Some(id), side);
        let factor = self.cfg.wsl.mem_max_factor;
        let Some(new) = sched::raise(job.mem_max_mb, used_mb, others, budget, factor) else {
            log!("need runner={} repo={} uses {used_mb} MB of its {} MB limit: no room for more (other jobs hold {others} MB of {budget} MB)", job.name, job.repo, job.mem_max_mb);
            return;
        };
        let Some(job) = self.jobs.get_mut(&id) else { return };
        let sent = match job.stdin.as_mut() {
            Some(w) => w.write_all(format!("limit {new}\n").as_bytes()).and_then(|_| w.flush()),
            None => Err(std::io::Error::other("the slot is closing")),
        };
        match sent {
            Ok(()) => {
                log!("raise runner={} repo={} limit {} -> {new} MB (uses {used_mb} MB; other jobs hold {others} MB of {budget} MB)", job.name, job.repo, job.mem_max_mb);
                job.mem_max_mb = new;
                job.mem_mb = job.mem_mb.max((new as f64 / factor.max(1.0)) as u64);
            }
            Err(e) => log!("raise runner={}: {e}", job.name),
        }
    }

    /// GitHub says which job a runner got. It may not be the one the runner was sized for:
    /// what the runner holds of the budget becomes this job's, and when this job is the
    /// larger one its limit is raised now, while there is room, instead of when it is nearly
    /// reached.
    /// A job of a run the pool ran again for tests is told what for: the slot puts it where the
    /// start hook of the new attempt prints it into the job's log (Linux slots; a Windows slot
    /// ignores the line).
    fn send_rerun_note(&mut self, runner: &str, repo: &str, run_id: u64) {
        let key = (repo.to_string(), run_id);
        let Some((_, words, left)) = self.reruns.tests.notes.get(&key).cloned() else {
            self.write_to_job(runner, crate::sched::NO_NOTE);
            return;
        };
        if left <= 1 {
            self.reruns.tests.notes.remove(&key);
        } else if let Some(n) = self.reruns.tests.notes.get_mut(&key) {
            n.2 = left - 1;
        }
        if !self.write_to_job(runner, &crate::sched::note_for(&words)) {
            self.ledger.edit(|l| l.fault(repo, "note", "the note for a run again could not be written to the slot", now()));
        }
    }

    pub(super) fn send_test_paths(&mut self, runner: &str, repo: &str, id: u64) {
        let paths = self.gh.get(&format!("/repos/{repo}/actions/runs/{id}")).and_then(|g| {
            let run = serde_json::from_slice(g.body()).map_err(|e| e.to_string())?;
            let file = super::testrun::base_file(&self.gh, &mut self.reruns.tests, repo, &run)?;
            serde_json::to_string(&file.result_paths).map_err(|e| e.to_string())
        });
        let line = match paths {
            Ok(paths) => format!("test-paths {paths}\n"),
            Err(e) => {
                self.ledger.edit(|l| l.fault(repo, "base-config", &e, now()));
                // Disable checkout globs even when GitHub could not supply the base file.
                "test-paths []\n".into()
            }
        };
        if !self.write_to_job(runner, &line) {
            self.ledger.edit(|l| l.fault(repo, "base-config", "could not send base result paths to slot", now()));
        }
    }

    /// A run has results to wait for; past `HAD_MAX` runs one is not remembered, and `doctor` says so.
    pub(super) fn remember_results(&mut self, repo: &str, run: u64) {
        self.reruns.tests.adopt(&self.ledger);
        if self.reruns.tests.had.len() < crate::flaky::HAD_MAX {
            self.reruns.tests.had.insert((repo.to_string(), run));
        } else {
            self.ledger.edit(|l| l.fault(repo, "had-cap", &format!("{} runs with results are remembered: this one is not", crate::flaky::HAD_MAX), now()));
        }
    }

    fn write_to_job(&mut self, runner: &str, text: &str) -> bool {
        let Some(w) = self.jobs.values_mut().find(|j| j.name == runner).and_then(|j| j.stdin.as_mut()) else { return false };
        w.write_all(text.as_bytes()).and_then(|_| w.flush()).is_ok()
    }

    pub(super) fn on_job_started(&mut self, runner: &str, size: String) {
        let Some((id, job)) = self.jobs.iter().find(|(_, j)| j.name == runner).map(|(id, j)| (*id, j)) else { return };
        if size.is_empty() || job.size_key == size {
            return;
        }
        let Some(class) = self.cfg.class.get(job.class) else { return };
        let side = class.windows;
        let budget = if side { self.cfg.win.mem_budget_mb } else { self.cfg.host.mem_budget_mb };
        let factor = self.cfg.wsl.mem_max_factor;
        let est = self.admit.peaks.start_for(&size, &job.repo, &job.key, class.mem_mb).max(class.mem_min_mb).min(budget);
        let others = self.held_beside(Some(id), side);
        let want = ((est as f64 * factor) as u64).max(class.mem_mb).min(budget);
        let (was, limit) = (job.mem_mb, job.mem_max_mb);
        let Some(job) = self.jobs.get_mut(&id) else { return };
        job.size_key = size;
        job.mem_mb = est;
        if want > limit && others + est <= budget {
            let sent = match job.stdin.as_mut() {
                Some(w) => w.write_all(format!("limit {want}\n").as_bytes()).and_then(|_| w.flush()).is_ok(),
                None => false,
            };
            if sent {
                job.mem_max_mb = want;
            }
        }
        log!("sized runner={} job={:?}: holds {was} -> {est} MB of the budget, limit {limit} -> {} MB", job.name, job.size_key, job.mem_max_mb);
    }

    fn test_results(&mut self, job: &Job, tests: Option<String>, seconds: u64, exited: bool) {
        let run = self.reruns.runs.get(&job.name).map(|r| r.2);
        if tests.is_some() && !matches!(run, Some(1..)) {
            self.ledger.edit(|l| l.fault(&job.repo, "run-id", "test results have no GitHub run id", now()));
        }
        if let (Some(t), Some(run @ 1..)) = (tests, run) {
            let key = if job.size_key.is_empty() { &job.key } else { &job.size_key };
            let key = crate::peaks::display_name(key).to_string();
            let (kind, cap) = (self.reruns.tests.kind_of(&job.repo, run), self.cfg.tests.pending_bytes);
            if job.outside {
                match crate::flaky::Counts::anonymous(&t) {
                    Ok(c) => if !self.reruns.tests.add_counts(&job.repo, run, c) {
                        self.ledger.edit(|l| l.fault(&job.repo, "had-cap", "fork count table full", now()));
                    },
                    Err(e) => self.ledger.edit(|l| l.fault(&job.repo, "test-results", &e, now())),
                }
                return;
            }
            let slot = crate::flaky::SlotReport { runner: job.name.clone(), seconds, exited };
            match self.ledger.edit(|l| l.stage(&job.repo, &key, run, t, slot, now(), kind, cap)) {
                Ok(()) => self.remember_results(&job.repo, run),
                Err(e) => self.ledger.edit(|l| l.fault(&job.repo, "test-results", &e, now())),
            }
        }
    }

    pub(super) fn handle_event(&mut self, ev: Event) {
        let (id, code, end, tail, tests, refusal, failed) = match ev {
            Event::Exit { id, code, end, tail, tests, refusal, failed } => (id, code, end, tail, tests, refusal, failed),
            Event::Set { idx, stats, err, note } => return self.on_set(idx, stats, err, note),
            Event::Job { runner, repo, run_id, result, size, event } => {
                if result.is_empty() {
                    self.on_job_started(&runner, size);
                    self.send_rerun_note(&runner, &repo, run_id);
                    if crate::flaky::Kind::of_event(&event) == crate::flaky::Kind::PullRequest {
                        self.reruns.paths = Some((runner.clone(), repo.clone(), run_id));
                        self.rerun_due();
                    }
                }
                self.reruns.tests.note_event(&repo, run_id, &event, mono());
                self.reruns.runs.insert(runner.clone(), (mono(), repo, run_id, result));
                self.sync_held();
                return self.settle(&runner, false);
            }
            Event::Offered { repo } => return self.listen.cancel_replaced(self.cfg.host.cancel_replaced, self.cfg.host.cancel_replaced_pushes, &self.gh, repo, true),
            Event::Need { id, used_mb } => return self.on_need(id, used_mb),
        };
        let watcher_failed = failed.is_some();
        if let Some(p) = failed {
            // Counted for the part that handles ends; the job is gone from the pool either way (its slot was stopped by the watcher).
            log!("contain: the watcher of job id={id} panicked at {}: {} | its end is not known: the job is accounted as ended and its slot is stopped", p.at, p.message);
            self.fault_item(Concern::Ends, &format!("job {id}"), p);
        }
        if !self.scale() && (tests.is_some() || end.as_ref().is_some_and(|e| e.busy) || self.jobs.get(&id).is_some_and(|j| j.busy.load(Ordering::Relaxed))) {
            self.poll_exit(id);
        }
        let Some(job) = self.jobs.remove(&id) else { return };
        if let Some(detail) = tail.iter().find_map(|line| line.strip_prefix(crate::sched::SLOT_ERROR)) {
            self.ledger.edit(|l| l.fault(&job.repo, "note", detail, now()));
        }
        self.admit.load.release(job.domain);
        let busy = end.as_ref().map(|e| e.busy).unwrap_or_else(|| job.busy.load(Ordering::Relaxed));
        if !busy && code == 70 && end.is_none() {
            if let Some(why) = refusal {
                if let Some(q) = self.last_queue.iter().find(|q| job.was_requested_by(q, &self.listen.waiting)) {
                    self.admit.record_refusal(&self.gh, q, &job.source, why);
                }
            }
        }
        let secs = end.as_ref().map(|e| e.secs).unwrap_or_else(|| mono().saturating_sub(job.started));
        let slot_exit = end.as_ref().map(|e| e.exit).unwrap_or(-1);
        let exited = !watcher_failed && code == 0 && matches!(slot_exit, 0 | 1)
            && end.as_ref().is_some_and(|e| e.ended == "exit" && e.oom == 0) && job.close_reason.is_none();
        self.test_results(&job, tests, secs, exited);
        let ended = if watcher_failed { "watcher_failed".to_string() } else { end.as_ref().map(|e| e.ended.clone()).unwrap_or_default() };
        if end.as_ref().map(|e| e.busy).unwrap_or(false) {
            self.upkeep.jobs_since_health += 1;
        }
        let (ws, peak, oom, high, busy_secs) = end.as_ref().map(|e| (e.ws_mb, e.peak_mb, e.oom, e.high, e.busy_secs)).unwrap_or_default();
        let freed = end.as_ref().map(|e| e.freed_mb).unwrap_or(0);
        log!(
            "exit id={id} runner={} repo={} key={} code={code} slot_exit={slot_exit} ended={ended} busy={busy} busy_secs={busy_secs} ws_mb={ws} peak_mb={peak} freed_mb={freed} oom={oom} high={high} secs={secs}",
            job.name,
            job.repo,
            job.key
        );
        if RUNNER_STALE_EXITS.contains(&code) || RUNNER_STALE_EXITS.contains(&slot_exit) {
            self.admit.outdated = true;
            log!("runner exited {code}/{slot_exit}: GitHub wants a newer runner package: it is replaced as soon as no job is running");
        }
        if busy {
            let slot = end.as_ref().map(|e| outcome::Slot { ended: e.ended.clone(), closed: job.close_reason.unwrap_or("").to_string(), oom: e.oom, peak_mb: e.peak_mb, limit_mb: job.mem_max_mb });
            self.reruns.ends.insert(job.name.clone(), (mono(), slot));
            self.settle(&job.name, false);
        }
        if busy {
            self.admit.outdated = false;
            self.guest.infra_fails = 0;
            self.admit.strikes.remove(&(job.repo.clone(), job.key.clone()));
            if let Some(e) = &end {
                let learned = learned_mb(e, job.mem_max_mb);
                if oom > 0 && learned <= ws.max(peak) {
                    log!("oom_kill seen in {} but peak {peak} MB is well below the {} MB cap: not blamed on this job", job.name, job.mem_max_mb);
                }
                // What it used goes into the history as it was. A kill at its own limit is
                // kept apart: the next job of the key starts with twice that, once, instead of
                // every later job of the key being taken for a large one.
                let used = if e.ws_mb > 0 { e.ws_mb } else { e.peak_mb };
                // Kept under the job's own name when GitHub said which job it was, and under
                // its label always: a job never seen before is sized like its label.
                let own = if job.size_key.is_empty() { peaks::key(&job.repo, &job.key) } else { job.size_key.clone() };
                if learned > used {
                    self.admit.peaks.killed_at(&own, used);
                    self.admit.peaks_dirty = true;
                } else if self.admit.peaks.survived(&own) {
                    self.admit.peaks_dirty = true;
                }
                if should_learn(e, learned, job.mem_mb, self.cfg.host.learn_min_secs) {
                    self.admit.peaks.record(&peaks::key(&job.repo, &job.key), used);
                    if !job.size_key.is_empty() {
                        self.admit.peaks.record(&job.size_key, used);
                    }
                    self.admit.peaks_dirty = true;
                }
                // Cores kept busy while it worked. Short jobs say little, so they are not learned.
                if e.cpu_ms > 0 && e.busy_secs >= self.cfg.host.learn_min_secs.max(1) {
                    self.admit.peaks.record(&sched::cpu_key(&job.repo, &job.key), e.cpu_ms / (e.busy_secs * 10));
                    self.admit.peaks_dirty = true;
                }
            }
        } else if !self.cfg.class.get(job.class).map(|c| c.windows).unwrap_or(false) && distro_gone(end.is_none(), &tail) {
            // WSL itself refused the command: no repository's fault, and no runner will start
            // until the distro answers again. Spawns close until it does.
            if self.guest.ok {
                log!("the distro does not answer ({}): no new jobs in it until it does", self.cfg.wsl.distro);
            }
            self.guest.ok = false;
            self.guest.msg = format!("the distro {} does not answer", self.cfg.wsl.distro);
            self.guest.retry = mono();
        } else if blame(false, job.close_reason, &ended, self.demand_for(&job)) {
            self.admit.strike(&self.cfg, &job.repo, &job.key, STRIKE_WINDOW_SECS);
        }
        if !busy || code != 0 || end.is_none() {
            for l in tail.iter().rev().take(10).rev() {
                log!("  tail {}: {l}", job.name);
            }
        }
        if let Err(e) = self.drop_runner(&job.repo, &job.job_labels, job.runner_id) {
            log!("delete runner {}: {e}", job.name);
        }
        if busy {
            if let Some(i) = self.listen.set_of(&job.repo, &job.job_labels) {
                // GitHub's JobCompleted message follows; until then count this job as gone.
                let st = &mut self.listen.sets[i].stats;
                st.total_assigned_jobs = st.total_assigned_jobs.saturating_sub(1);
                st.total_running_jobs = st.total_running_jobs.saturating_sub(1);
            }
        }
        self.reclaim_idle_guest();
    }

    fn reclaim_idle_guest(&mut self) {
        // Not while the distro's image is compacted: the command that keeps the distro up would start it again under the compaction.
        if !self.jobs.is_empty() || self.reclaim.distro_busy() {
            return;
        }
        self.guest.refresh_linger(&self.cfg);
        // Dropping the page cache while jobs are still waiting would only make them re-read it.
        let more = if self.scale() { self.listen.sets.iter().any(|s| s.stats.total_assigned_jobs > 0) } else { !self.last_queue.is_empty() };
        if !more {
            let cfg = self.cfg.clone();
            thread::spawn(crate::prog::inherit(move || match wsl::guest_reclaim(&cfg) {
                Ok(line) => log!("pool empty: {line}"),
                Err(e) => log!("pool empty: reclaim failed: {e}"),
            }));
        }
    }
}

/// What admission and the learning that follows it keep: sizes learned, strikes, pinning.
pub(super) struct Admission {
    pub(super) strikes: HashMap<(String, String), Strike>,
    pub(super) seq: u64,
    pub(super) load: Load,
    pub(super) topo: Option<Topo>,
    /// What each waiting job waits for, by job id.
    pub(super) waits: HashMap<u64, String>,
    // Replanning replaces waits. A refusal belongs to the original demand, even during backoff.
    pub(super) refusals: Vec<refusal::Refusal>,
    pub(super) outdated: bool,
    pub(super) runner_try: u64,
    pub(super) peaks: Peaks,
    pub(super) peaks_dirty: bool,
}

impl Admission {
    pub(super) fn blocked(&self, repo: &str, key: &str) -> bool {
        self.strikes.get(&(repo.to_string(), key.to_string())).map(|s| s.until > mono()).unwrap_or(false)
    }

    pub(super) fn strike(&mut self, cfg: &Config, repo: &str, key: &str, window: u64) {
        let h = &cfg.host;
        let (limit, base, max) = (h.strike_limit, h.strike_backoff_secs, h.strike_backoff_max_secs);
        let e = self.strikes.entry((repo.to_string(), key.to_string())).or_default();
        if count_strike(e, mono(), limit, base, max, window) && e.count >= limit {
            log!("backoff repo={repo} key={key} strikes={} for {}s", e.count, e.until.saturating_sub(mono()));
        }
    }

    pub(super) fn new(peaks: Peaks) -> Admission {
        Admission { strikes: HashMap::new(), seq: 0, load: Load::default(), topo: None, waits: HashMap::new(), refusals: Vec::new(), outdated: false, runner_try: 0, peaks, peaks_dirty: false }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_reused_planner_position_cannot_take_another_runs_refusal() {
        let mut job = Job::for_test("cp-7", 0, Arc::new(AtomicBool::new(false)));
        let q = QueuedJob { repo: "o/a".into(), job_id: 0, name: "cp".into(), labels: vec![], queued_at: now(), outside: false, urgent: false, size_key: String::new() };
        let run = |id| refusal::Run::from_message(&scaleset::JobMsg { workflow_run_id: id, job_display_name: "build".into(), ..Default::default() }, "o/a");
        let mut waiting = HashMap::from([(0, run(42))]);
        job.source = refusal::Source::capture(true, &waiting, 0);
        job.size_key = "build".into();
        waiting.insert(0, run(43));
        waiting.insert(1, run(42));
        assert!(!job.was_requested_by(&q, &waiting));
        assert!(job.was_requested_by(&QueuedJob { job_id: 1, ..q }, &waiting));
    }

    #[test]
    fn a_refused_start_reports_the_cleanup_failure_on_the_waiting_github_jobs_commit() {
        let _wsl = crate::prog::fake::always(crate::prog::Prog::Wsl, crate::prog::fake::Answer::fail(1, "no distro"));
        let (mut pool, dir) = crate::supervisor::test_pool("queued-refusal");
        pool.cfg.host.discovery = "poll".into();
        let (gh, requests) = refusal::tests::server(3, "201 Created", "queued", false);
        pool.gh = gh;
        let q = QueuedJob { repo: "o/a".into(), job_id: 7, name: "build".into(), labels: vec!["k".into()], queued_at: now(), outside: false, urgent: false, size_key: String::new() };
        pool.last_queue = vec![q.clone(), QueuedJob { job_id: 8, ..q }];
        let mut job = Job::for_test("cp-7", 0, Arc::new(AtomicBool::new(false)));
        job.request = 7;
        job.job_labels = vec!["k".into()];
        pool.jobs.insert(1, job);
        let why = "slot refuses the job: cannot move _work (rename denied, remove denied) | close files in /local-path and check permissions";
        pool.handle_event(Event::Exit { id: 1, code: 70, end: None, tail: vec![], tests: None, refusal: Some(why.into()), failed: None });
        let (request, body) = requests.recv_timeout(Duration::from_secs(5)).expect("GitHub received no reason for the refused start");
        assert!(request.starts_with(&format!("POST /repos/o/a/commits/{}/comments ", "a".repeat(40))), "{request}");
        assert!(body.contains("/actions/runs/42/job/7") && body.contains("_work") && body.contains("permissions"), "{body}");
        assert!(!body.contains("local-path"));
        pool.admit.record_refusal(&pool.gh, &pool.last_queue[0], &refusal::Source::Poll, why.into());
        assert_eq!(pool.gh.calls.load(Ordering::Relaxed), 1, "a second refusal must not read the job again");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_pre_listener_refusal_reaches_the_waiting_job_and_survives_replanning() {
        let _wsl = crate::prog::fake::always(crate::prog::Prog::Wsl, crate::prog::fake::Answer::fail(1, "no distro"));
        let (mut pool, dir) = crate::supervisor::test_pool("refused");
        pool.gh.hold_every_request();
        let q = QueuedJob { repo: "o/a".into(), job_id: 7, name: "build".into(), labels: vec!["k".into()], queued_at: now(), outside: false, urgent: false, size_key: String::new() };
        pool.last_queue = vec![q.clone(), QueuedJob { job_id: 8, ..q }];
        let mut job = Job::for_test("cp-7", 0, Arc::new(AtomicBool::new(false)));
        job.labels = vec!["k".into()];
        job.request = 7;
        job.job_labels = job.labels.clone();
        pool.jobs.insert(1, job);
        let why = "slot refuses the job: cannot move _work (rename denied, remove denied) | check permissions";
        pool.handle_event(Event::Exit { id: 1, code: 70, end: None, tail: vec![format!("slot-exec: {why}")], tests: None, refusal: Some(why.into()), failed: None });
        pool.note_waits(&pool.last_queue.clone(), vec![(7, "backoff".into())]);
        let status = pool.status_value();
        assert!(status["queue"][0]["why"].as_str().unwrap().contains(why), "{}", status["queue"]);
        assert_eq!(status["queue"][1]["why"], "");
        assert!(super::super::doctor::state_findings(&status).iter().any(|(level, what, fix)| *level == "FAIL" && what.contains("cannot move _work") && fix == "check permissions"));
        pool.note_waits(&pool.last_queue.clone(), Vec::new());
        assert_eq!(pool.status_value()["queue"][0]["why"], why);
        pool.last_queue[0].size_key = "job|o/a|other|other".into();
        assert_eq!(pool.status_value()["queue"][0]["why"], "");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_runner_registered_for_a_start_that_does_not_end_in_a_job_is_removed_and_one_that_does_is_kept() {
        let removed = |keep: bool, panic: bool| {
            let (tx, rx) = mpsc::channel::<&'static str>();
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let claim = RunnerClaim::new("cp-1".into(), move || {
                    let _ = tx.send("removed");
                    Ok(())
                });
                if panic {
                    panic!("a panic between the registration and the job being in `jobs`");
                }
                if keep {
                    claim.keep();
                }
            }));
            assert_eq!(result.is_err(), panic);
            rx.recv_timeout(Duration::from_secs(5)).is_ok()
        };
        // Before: the runner was removed only by the error paths that were written for it, and a panic left it registered for ever.
        assert!(removed(false, false), "the start came to nothing");
        assert!(removed(false, true), "the start panicked");
        assert!(!removed(true, false), "the job has it");
    }

    #[test]
    fn a_slot_started_for_a_start_that_does_not_end_in_a_job_is_ended_and_one_handed_to_its_watcher_is_not() {
        let spawn = || crate::prog::other(crate::prog::system_tool("ping.exe")).args(["-n", "60", "127.0.0.1"]).stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::null()).spawn().unwrap();
        let gone = |pid: u32| {
            let t0 = Instant::now();
            while crate::winsys::pid_alive(pid) && t0.elapsed() < Duration::from_secs(10) {
                thread::sleep(Duration::from_millis(50));
            }
            !crate::winsys::pid_alive(pid)
        };
        let child = spawn();
        let pid = child.id();
        let claim = SlotClaim::new(child);
        assert!(crate::winsys::pid_alive(pid));
        drop(claim);
        assert!(gone(pid), "ended with the claim");
        // A panic on the way out ends it too.
        let pid = std::cell::Cell::new(0);
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let claim = SlotClaim::new(spawn());
            pid.set(claim.0.as_ref().unwrap().id());
            panic!("a panic after the slot was started");
        }));
        assert!(r.is_err() && gone(pid.get()));
        // Handed over, it runs on: it is the watcher's.
        let claim = SlotClaim::new(spawn());
        let mut child = claim.hand_over();
        assert!(crate::winsys::pid_alive(child.id()));
        let _ = child.kill();
        let _ = child.wait();
    }

    fn two_ccd() -> Topo {
        let mut cpus = Vec::new();
        let mut l3 = vec![topo::L3 { id: 0, kb: 98304, cpus: vec![] }, topo::L3 { id: 1, kb: 32768, cpus: vec![] }];
        for c in 0..32usize {
            let d = if c < 16 { 0 } else { 1 };
            cpus.push(topo::Cpu { id: c, core: (c / 2) as u64, l3: d });
            l3[d].cpus.push(c);
        }
        Topo { model: "x".into(), vendor: "AuthenticAMD".into(), family: 25, model_id: 97, target_cpu: "znver4".into(), cpus, l3 }
    }

    #[test]
    fn a_place_in_a_domain_is_given_back_unless_it_was_handed_to_the_job_whatever_way_the_start_ends() {
        let t = two_ccd();
        let load = Load::default();
        load.reset(2);
        // The start ends with an error: the claim is dropped.
        {
            let c = load.claim(&t, 2, true);
            assert_eq!((c.domain(), load.counts()), (Some(0), vec![1, 0]));
        }
        assert_eq!(load.counts(), vec![0, 0], "before: it stayed counted for ever and the next jobs were placed around a job that was not there");
        // The start panics between the claim and the job being kept (`launch` does the claim before the runner exists).
        let r = caught(|| {
            let _c = load.claim(&t, 2, true);
            assert_eq!(load.counts(), vec![1, 0]);
            panic!("the slot would not start");
        });
        assert!(r.is_err());
        assert_eq!(load.counts(), vec![0, 0], "a panic gives it back too");
        // Handed to the job: it is the job's until the job ends.
        let c = load.claim(&t, 2, true);
        let domain = c.hand_over();
        assert_eq!((domain, load.counts()), (Some(0), vec![1, 0]));
        load.release(domain);
        assert_eq!(load.counts(), vec![0, 0]);
        // Placing is as before: the least loaded first.
        let _a = load.claim(&t, 2, true);
        assert_eq!(load.claim(&t, 2, true).domain(), Some(1));
    }

    #[test]
    fn idle_exit_without_remaining_demand_is_not_a_strike() {
        assert!(!blame(false, None, "idle", false));
        assert!(blame(false, None, "idle", true));
        assert!(!blame(false, Some("idle"), "", false));
        assert!(blame(false, Some("idle"), "", true));
    }

    #[test]
    fn operator_and_infra_closes_are_never_strikes() {
        assert!(!blame(false, Some("drain"), "exit", true));
        assert!(!blame(false, Some("stop"), "stdin", true));
        assert!(!blame(false, None, "stdin", true));
        assert!(!blame(false, None, "disk", true));
        assert!(!blame(false, None, "max", true));
        assert!(!blame(true, None, "exit", true));
    }

    #[test]
    fn runner_that_dies_by_itself_is_a_strike() {
        assert!(blame(false, None, "exit", false));
        assert!(blame(false, None, "", false));
    }

    #[test]
    fn strikes_in_one_burst_count_once() {
        let mut s = Strike::default();
        assert!(count_strike(&mut s, 100, 3, 300, 900, 60));
        assert!(!count_strike(&mut s, 101, 3, 300, 900, 60));
        assert!(!count_strike(&mut s, 159, 3, 300, 900, 60));
        assert!(count_strike(&mut s, 160, 3, 300, 900, 60));
        assert_eq!(s.count, 2);
        assert_eq!(s.until, 0);
    }

    #[test]
    fn backoff_starts_at_the_limit_and_is_capped() {
        let mut s = Strike::default();
        for i in 0..2 {
            count_strike(&mut s, i * 100, 3, 300, 900, 0);
        }
        assert_eq!(s.until, 0);
        count_strike(&mut s, 1000, 3, 300, 900, 0);
        assert_eq!(s.until, 1300);
        count_strike(&mut s, 2000, 3, 300, 900, 0);
        assert_eq!(s.until, 2600);
        count_strike(&mut s, 3000, 3, 300, 900, 0);
        assert_eq!(s.until, 3900);
        for i in 0..40 {
            count_strike(&mut s, 4000 + i, 3, 300, 900, 0);
        }
        assert_eq!(s.until, 4039 + 900);
    }

    #[test]
    fn while_github_asks_for_fewer_requests_every_waiting_job_says_so_before_any_other_reason() {
        let wait = "GitHub asked for fewer requests: nothing is requested until 2026-12-15T10:00:00Z (in 5 min); the pool goes on by itself";
        assert_eq!(closed_for_all(Some(wait), false, "D: 1 GB free", false, "binary differs", true), wait, "it is the first thing to say: nothing can be asked of GitHub meanwhile");
        assert_eq!(closed_for_all(None, false, "D: 1 GB free", false, "x", true), "the machine is short: D: 1 GB free");
        assert_eq!(closed_for_all(None, true, "", false, "binary differs", true), "the distro is not ready: binary differs");
        assert!(closed_for_all(None, true, "", true, "", true).contains("pauses"));
        assert_eq!(closed_for_all(None, true, "", true, "", false), "", "nothing holds them all");
    }

    #[test]
    fn a_wait_for_the_rest_quota_never_holds_a_job_start_with_scale_sets() {
        let wait = Some("GitHub's allowance of REST requests is used up: nothing is requested until t (in 50 min); the pool goes on by itself".to_string());
        assert_eq!(start_held(true, wait.clone()), None, "scale sets: the runner does not come from that quota");
        assert_eq!(start_held(false, wait.clone()), wait, "poll mode: it is a REST call");
        assert_eq!(start_held(false, None), None);
    }
}
