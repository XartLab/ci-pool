use super::*;

/// What a scale set's listener and the pool tell each other about the set's jobs.
#[derive(Default)]
pub(super) struct SetShared {
    /// Jobs taken from GitHub that no runner has started: request id -> (whose code, goes
    /// first, when taken).
    pub(super) pending: HashMap<i64, (Who, bool, u64)>,
    /// Which job each of those is, as its memory is kept (`peaks::job_key`).
    sizes: HashMap<i64, (String, Arc<refusal::Run>)>,
    /// The kind of job this set's runners without a job were started for (written by the pool).
    pub(super) idle: Option<Who>,
}

/// A job taken and never heard of again stops counting after this long.
pub(super) const PENDING_MAX_SECS: u64 = 3600;

impl SetShared {
    pub(super) fn held(&self) -> Option<Who> {
        self.pending.values().map(|p| p.0).next().or(self.idle)
    }
}

/// How long a job took the last times, keyed like this in the store of measurements.
pub(super) fn secs_key(repo: &str, job: &str) -> String {
    format!("secs|{repo}|{job}")
}

pub fn job_key(request_id: i64, job_id: &str) -> i64 {
    if request_id != 0 {
        return request_id;
    }
    let h = job_id.bytes().fold(0xcbf29ce484222325u64, |h, b| (h ^ u64::from(b)).wrapping_mul(0x100000001b3));
    -((h >> 1) as i64) - 1
}

/// Seconds to put a look for replaced runs off, when the last one was less than `gap` ago.
pub fn replaced_wait(last: Option<u64>, at: u64, gap: u64) -> Option<u64> {
    last.map(|t| (t + gap).saturating_sub(at)).filter(|w| *w > 0)
}

/// Scale sets nobody asks for are removed only once it is known who asks: with accounts to
/// look through, that is after the first look. (Measured: without this every start deleted
/// and recreated all sets, and jobs waited for the new ones.)
pub fn may_sweep(no_owners: bool, looked: bool) -> bool {
    no_owners || looked
}

/// One scale set and the listener thread's shared state.
pub(super) struct SetHandle {
    pub(super) def: SetDef,
    pub(super) client: Arc<scaleset::Client>,
    pub(super) id: Arc<AtomicU64>,
    pub(super) cap: Arc<AtomicUsize>,
    pub(super) session: Arc<Mutex<Option<scaleset::Session>>>,
    pub(super) shared: Arc<Mutex<SetShared>>,
    pub(super) stats: Stats,
    pub(super) since: u64,
    /// Its repository left the config: the listener ends and the scale set is deleted.
    pub(super) gone: Arc<AtomicBool>,
}

/// The look for replaced runs is not on a timer: GitHub's message that a pull request job
/// arrived sets it off. A push starts several jobs in the same second or two; this only folds
/// those into one look, and a look that falls inside it is put off, never dropped.
pub(super) const REPLACED_GAP_SECS: u64 = 2;
/// The second look after a job arrived, for the lag of GitHub's list of runs.
pub(super) const REPLACED_AGAIN_SECS: u64 = 15;

pub(super) const LISTEN_RETRY_SECS: u64 = 10;
pub(super) const LISTEN_RETRY_MAX_SECS: u64 = 120;

/// Which job a message is about, as its memory is kept. The workflow is asked of GitHub once
/// per run.
fn size_of(h: &ListenCtx, m: &scaleset::JobMsg) -> String {
    let repo = format!("{}/{}", m.owner_name, m.repository_name);
    let workflow = h.gh.run_workflow(&repo, m.workflow_run_id as u64).unwrap_or_default();
    peaks::job_key(&repo, &workflow, &m.job_display_name)
}

/// Takes what may be taken now of the jobs offered; returns a note for the log.
/// `offered`: request id -> which job it is.
fn take(h: &ListenCtx, set_id: u64, offers: &mut Vec<(sched::Offer, bool)>, offered: &HashMap<i64, (String, Arc<refusal::Run>)>, s: &scaleset::Session, cap: usize, assigned: usize) -> String {
    let held = {
        let mut sh = h.shared.lock().unwrap_or_else(|e| e.into_inner());
        sh.pending.retain(|_, p| now().saturating_sub(p.2) < PENDING_MAX_SECS);
        let SetShared { pending, sizes, .. } = &mut *sh;
        sizes.retain(|k, _| pending.contains_key(k));
        sh.held()
    };
    let plain: Vec<sched::Offer> = offers.iter().map(|o| o.0.clone()).collect();
    let ids = sched::pick_acquire(held, &plain, cap.saturating_sub(assigned), now(), h.starve_secs);
    if ids.is_empty() {
        return if offers.is_empty() { String::new() } else { format!(" waiting={}", offers.len()) };
    }
    match h.client.acquire(set_id, s, &ids) {
        Ok(got) => {
            let mut sh = h.shared.lock().unwrap_or_else(|e| e.into_inner());
            for (o, urgent) in offers.iter().filter(|o| got.contains(&o.0.request_id)) {
                sh.pending.insert(o.request_id, (o.who, *urgent, now()));
                if let Some(k) = offered.get(&o.request_id) {
                    sh.sizes.insert(o.request_id, k.clone());
                }
            }
            // One that was asked for and not given is gone (cancelled, or taken back).
            offers.retain(|o| !ids.contains(&o.0.request_id));
            format!(" acquired={}/{} waiting={}", got.len(), ids.len(), offers.len())
        }
        Err(e) => format!(" acquire failed: {e}"),
    }
}

/// Jobs GitHub offered: remember each as an offer (taken later by `take`).
fn note_offered(h: &ListenCtx, b: &scaleset::Batch, allow: bool, offers: &mut Vec<(sched::Offer, bool)>, offered: &mut HashMap<i64, (String, Arc<refusal::Run>)>) {
    for m in b.available.iter().filter(|m| m.runner_request_id != 0) {
        if offers.iter().any(|o| o.0.request_id == m.runner_request_id) {
            continue;
        }
        let repo = format!("{}/{}", m.owner_name, m.repository_name);
        // Only a pull request can be from a fork, and only then is GitHub asked.
        let head = if allow && m.event_name == "pull_request" { h.gh.run_head(&repo, m.workflow_run_id as u64).ok() } else { Some(repo.clone()) };
        let trust = sched::trust_of(&m.event_name);
        let secs = h.times.lock().unwrap_or_else(|e| e.into_inner()).estimate(&secs_key(&repo, &m.job_display_name), 0);
        offered.insert(m.runner_request_id, (size_of(h, m), refusal::Run::from_message(m, &repo)));
        offers.push((sched::Offer { request_id: m.runner_request_id, who: sched::who(allow, &m.event_name, &repo, head.as_deref()), trust, secs, queued_at: parse_iso(&m.queue_time).unwrap_or(0) }, trust == sched::Trust::Main));
        if m.event_name == "pull_request" {
            let _ = h.tx.send(Event::Offered { repo });
        }
    }
}

/// Measured on real jobs: GitHub hands a job to the scale set by itself, as JobAssigned,
/// without offering it first. Such a job was never chosen here, so what kind it is has to be
/// recorded now: it decides the runners started next.
fn note_assigned(h: &ListenCtx, def: &SetDef, b: &scaleset::Batch, allow: bool) {
    for m in b.assigned.iter() {
        let key = job_key(m.runner_request_id, &m.job_id);
        let known = h.shared.lock().unwrap_or_else(|e| e.into_inner()).pending.contains_key(&key);
        if known {
            continue;
        }
        let repo = format!("{}/{}", m.owner_name, m.repository_name);
        let head = if allow && m.event_name == "pull_request" { h.gh.run_head(&repo, m.workflow_run_id as u64).ok() } else { Some(repo.clone()) };
        let who = sched::who(allow, &m.event_name, &repo, head.as_deref());
        log!("{}/{}: assigned by GitHub: {repo} run={} event={} job={:?}", def.repo, def.name, m.workflow_run_id, m.event_name, m.job_display_name);
        let size = size_of(h, m);
        {
            let mut sh = h.shared.lock().unwrap_or_else(|e| e.into_inner());
            sh.pending.insert(key, (who, sched::trust_of(&m.event_name) == sched::Trust::Main, now()));
            sh.sizes.insert(key, (size, refusal::Run::from_message(m, &repo)));
        }
        if m.event_name == "pull_request" {
            let _ = h.tx.send(Event::Offered { repo });
        }
    }
}

/// What the batch says started or ended: what is no longer pending, how long jobs took (for
/// the order jobs are taken in next time), and the events the pool acts on.
fn note_finished(h: &ListenCtx, b: &scaleset::Batch, offers: &mut Vec<(sched::Offer, bool)>) {
    {
        let mut sh = h.shared.lock().unwrap_or_else(|e| e.into_inner());
        for m in b.started.iter().chain(b.completed.iter()) {
            sh.pending.remove(&m.runner_request_id);
            sh.pending.remove(&job_key(0, &m.job_id));
            sh.sizes.remove(&m.runner_request_id);
            sh.sizes.remove(&job_key(0, &m.job_id));
            offers.retain(|o| o.0.request_id != m.runner_request_id);
        }
    }
}

/// How long the jobs that succeeded ran, and the events for jobs that started or ended.
fn report_jobs(h: &ListenCtx, b: &scaleset::Batch) {
    for m in b.completed.iter().filter(|m| m.result.eq_ignore_ascii_case("succeeded")) {
        // How long it ran, for the order jobs are taken in next time.
        if let (Some(a), Some(z)) = (parse_iso(&m.runner_assign_time), parse_iso(&m.finish_time)) {
            if z > a {
                h.times.lock().unwrap_or_else(|e| e.into_inner()).record(&secs_key(&format!("{}/{}", m.owner_name, m.repository_name), &m.job_display_name), z - a);
                h.times_dirty.store(true, Ordering::Relaxed);
            }
        }
    }
    for (m, done) in b.started.iter().map(|m| (m, false)).chain(b.completed.iter().map(|m| (m, true))) {
        if !m.runner_name.is_empty() && m.workflow_run_id > 0 {
            let result = if done { m.result.to_lowercase() } else { String::new() };
            let _ = h.tx.send(Event::Job { runner: m.runner_name.clone(), repo: format!("{}/{}", m.owner_name, m.repository_name), run_id: m.workflow_run_id as u64, result: if done && result.is_empty() { "failed".into() } else { result }, size: size_of(h, m), event: m.event_name.clone() });
        }
    }
}

pub(super) fn listen_once(idx: usize, def: &SetDef, group: u64, h: &ListenCtx) -> Result<(), String> {
    let send = |stats: Option<Stats>, err: Option<String>, note: String| {
        let _ = h.tx.send(Event::Set { idx, stats, err, note });
    };
    let set = h.client.ensure_scale_set(group, &def.name, &[])?;
    h.id.store(set.id, Ordering::Relaxed);
    let mut s = h.client.open_session(set.id, "ci-pool")?;
    *h.session.lock().unwrap_or_else(|e| e.into_inner()) = Some(s.clone());
    send(s.statistics, None, format!("listening scale_set={} id={}", set.name, set.id));
    let (mut last, mut fails) = (0u64, 0u32);
    // Jobs GitHub offered that are not taken yet: there was no room, or the set holds jobs
    // of the other kind (`sched::pick_acquire`).
    let mut offers: Vec<(sched::Offer, bool)> = Vec::new();
    {
        let mut sh = h.shared.lock().unwrap_or_else(|e| e.into_inner());
        sh.pending.clear();
        sh.sizes.clear();
    }
    // Jobs offered and not yet taken: request id -> which job it is.
    let mut offered = HashMap::new();
    let out = loop {
        if h.stop.load(Ordering::Relaxed) {
            break Ok(());
        }
        let cap = h.cap.load(Ordering::Relaxed);
        match h.client.poll(&s, last, cap) {
            Ok(None) => {
                fails = 0;
                // Nothing new from GitHub; jobs held back earlier may be due now.
                let assigned = h.shared.lock().unwrap_or_else(|e| e.into_inner()).pending.len();
                let note = if offers.is_empty() { String::new() } else { take(h, set.id, &mut offers, &offered, &s, cap, assigned) };
                send(None, None, if note.contains("acquired") { format!("held-back jobs:{note}") } else { String::new() });
            }
            Ok(Some(b)) => {
                fails = 0;
                let assigned = b.stats.map(|x| x.total_assigned_jobs as usize).unwrap_or(0);
                let allow = h.allow_forks.load(Ordering::Relaxed);
                note_offered(h, &b, allow, &mut offers, &mut offered);
                note_assigned(h, def, &b, allow);
                note_finished(h, &b, &mut offers);
                let mut note = format!("batch available={} assigned={} started={} completed={}", b.available.len(), b.assigned.len(), b.started.len(), b.completed.len());
                note.push_str(&take(h, set.id, &mut offers, &offered, &s, cap, assigned));
                offered.retain(|k, _| offers.iter().any(|o| o.0.request_id == *k));
                if let Err(e) = h.client.ack(&s, b.id) {
                    note.push_str(&format!(" ack failed: {e}"));
                }
                last = b.id;
                report_jobs(h, &b);
                send(b.stats, None, note);
            }
            Err(e) if e.starts_with("401") => match h.client.refresh_session(set.id, &s) {
                Ok(n) => {
                    s = n;
                    *h.session.lock().unwrap_or_else(|e| e.into_inner()) = Some(s.clone());
                }
                Err(e) => break Err(e),
            },
            Err(e) => {
                fails += 1;
                if fails >= 3 {
                    break Err(e);
                }
                thread::sleep(Duration::from_secs(5));
            }
        }
    };
    let _ = h.client.close_session(set.id, &s);
    *h.session.lock().unwrap_or_else(|e| e.into_inner()) = None;
    out
}

pub(super) struct ListenCtx {
    pub(super) client: Arc<scaleset::Client>,
    pub(super) id: Arc<AtomicU64>,
    pub(super) cap: Arc<AtomicUsize>,
    pub(super) session: Arc<Mutex<Option<scaleset::Session>>>,
    pub(super) shared: Arc<Mutex<SetShared>>,
    pub(super) gh: Arc<Gh>,
    pub(super) allow_forks: Arc<AtomicBool>,
    pub(super) starve_secs: u64,
    /// How long each job took (`secs_key`), shared by all listeners.
    pub(super) times: Arc<Mutex<Peaks>>,
    pub(super) times_dirty: Arc<AtomicBool>,
    pub(super) stop: Arc<AtomicBool>,
    pub(super) gone: Arc<AtomicBool>,
    pub(super) tx: Sender<Event>,
}

pub(super) fn listen(idx: usize, def: SetDef, group: u64, h: ListenCtx) {
    thread::spawn(move || {
        let mut wait = LISTEN_RETRY_SECS;
        while !h.stop.load(Ordering::Relaxed) && !h.gone.load(Ordering::Relaxed) {
            match catch_unwind(AssertUnwindSafe(|| listen_once(idx, &def, group, &h))).unwrap_or_else(|_| Err("listener panicked".into())) {
                Ok(()) => wait = LISTEN_RETRY_SECS,
                Err(e) => {
                    let _ = h.tx.send(Event::Set { idx, stats: None, err: Some(e), note: String::new() });
                    thread::sleep(Duration::from_secs(wait));
                    wait = (wait * 2).min(LISTEN_RETRY_MAX_SECS);
                }
            }
        }
        if h.gone.load(Ordering::Relaxed) {
            let r = h.client.find_scale_set(group, &def.name).and_then(|s| s.map(|s| h.client.delete_scale_set(s.id)).transpose());
            log!("{}/{} left the config: listener ended, scale set {}", def.repo, def.name, match r {
                Ok(Some(())) => "deleted".to_string(),
                Ok(None) => "was already gone".to_string(),
                Err(e) => format!("not deleted ({e}); `ci-pool clean --apply` retries"),
            });
        }
    });
}

impl Pool {
    /// Start a listener for every scale set the config asks for that does not have one yet.
    /// Called at startup and after a config reload, so adding a repository needs no restart.
    pub(super) fn start_listeners(&mut self) {
        let mut added = Vec::new();
        for def in sched::scale_sets(&self.cfg) {
            if self.listen.sets.iter().any(|s| s.def == def && !s.gone.load(Ordering::Relaxed)) {
                continue;
            }
            let client = match self.listen.sets.iter().find(|s| s.def.repo == def.repo) {
                Some(s) => s.client.clone(),
                None => Arc::new(scaleset::Client::new(&def.repo, &self.gh.token.get())),
            };
            let h = SetHandle {
                def: def.clone(),
                client: client.clone(),
                id: Arc::new(AtomicU64::new(0)),
                cap: Arc::new(AtomicUsize::new(0)),
                session: Arc::new(Mutex::new(None)),
                shared: Arc::new(Mutex::new(SetShared::default())),
                stats: Stats::default(),
                since: 0,
                gone: Arc::new(AtomicBool::new(false)),
            };
            let ctx = ListenCtx { client, id: h.id.clone(), cap: h.cap.clone(), session: h.session.clone(), shared: h.shared.clone(), gh: self.gh.clone(), allow_forks: self.listen.allow_forks.clone(), starve_secs: self.cfg.host.starve_secs, times: self.listen.times.clone(), times_dirty: self.listen.times_dirty.clone(), stop: self.stop.clone(), gone: h.gone.clone(), tx: self.tx.clone() };
            added.push(format!("{}/{}", def.repo, def.name));
            listen(self.listen.sets.len(), def, self.cfg.wsl.runner_group, ctx);
            self.listen.sets.push(h);
        }
        if !added.is_empty() {
            log!("scale set discovery: {} listeners, added {added:?}", self.listen.sets.len());
        }
        let wanted = sched::scale_sets(&self.cfg);
        for s in self.listen.sets.iter().filter(|s| !wanted.contains(&s.def)) {
            s.gone.store(true, Ordering::Relaxed);
        }
        // Scale sets recorded by an earlier run whose repository left while the pool was down.
        let now: Vec<(String, String)> = wanted.iter().map(|d| (d.repo.clone(), d.name.clone())).collect();
        let old = crate::upkeep::leftovers(&crate::upkeep::read_served(&self.cfg), &now);
        let live: Vec<(String, String)> = self.listen.sets.iter().map(|s| (s.def.repo.clone(), s.def.name.clone())).collect();
        if !may_sweep(self.cfg.owners.is_empty(), self.conf.looked) {
            // Which sets are wanted is not known yet: nothing is removed, nothing recorded.
        } else if old.iter().any(|o| !live.contains(o)) {
            let (cfg, token) = (self.cfg.clone(), self.gh.token.get());
            thread::spawn(move || crate::upkeep::sweep(&cfg, &token, false, true).iter().for_each(|l| log!("{l}")));
        } else {
            crate::upkeep::write_served(&self.cfg, &now);
        }
    }

 
    /// A token read again after GitHub refused the old one (`token.rs`) goes to the clients of the
    /// scale sets too: they trade it for the Actions service's own token about once an hour.
    pub(super) fn token_follows(&mut self) {
        let seen = self.gh.token.generation();
        if seen == self.listen.token_gen {
            return;
        }
        self.listen.token_gen = seen;
        let token = self.gh.token.get();
        for s in &self.listen.sets {
            s.client.set_pat(&token);
        }
        log!("token: {} scale set client(s) use the token that was read again", self.listen.sets.len());
    }

    pub(super) fn live_of(&self, idx: usize, busy_only: bool) -> usize {
        let d = &self.listen.sets[idx].def;
        self.jobs.values().filter(|j| j.repo == d.repo && j.job_labels == d.labels && (!busy_only || j.busy.load(Ordering::Relaxed))).count()
    }

    /// The queue the planner sees in scale set mode: one entry per assigned job without a runner.
    pub(super) fn set_queue(&mut self) -> Vec<QueuedJob> {
        let mut queue = Vec::new();
        self.listen.waiting.clear();
        for idx in 0..self.listen.sets.len() {
            let busy = self.live_of(idx, true) as u64;
            let s = &mut self.listen.sets[idx];
            let w = sched::waiting(s.stats.total_assigned_jobs, s.stats.total_running_jobs, busy);
            s.since = if w == 0 { 0 } else if s.since == 0 { now() } else { s.since };
            // A set holds jobs of one kind at a time, so what it holds says what its next
            // runners are for. Nothing on record (the pool restarted): the repository's own.
            // Which jobs wait, oldest first, so each runner is started at the size of a job
            // that is really there. GitHub hands a waiting job to whichever runner of the set
            // comes up; the sizes still add up to what the waiting jobs need together.
            let (outside, urgent, mut sizes) = {
                let sh = s.shared.lock().unwrap_or_else(|e| e.into_inner());
                let mut known: Vec<_> = sh.sizes.iter().filter_map(|(k, (size, run))| sh.pending.get(k).map(|p| (p.2, size.clone(), *k, run.clone()))).collect();
                known.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)).then_with(|| a.2.cmp(&b.2)));
                (sh.pending.values().any(|p| p.0 == Who::Outside), sh.pending.values().any(|p| p.1), VecDeque::from(known))
            };
            // Already-starting runners account for the oldest sizes. Keep those
            // runs at the back until assignment: a slot can still refuse to start.
            let starting = self.jobs.values().filter(|j| j.repo == s.def.repo && j.job_labels == s.def.labels && !j.busy.load(Ordering::Relaxed)).count();
            let reserved = starting.min(sizes.len());
            for (_, size, _, _) in sizes.iter_mut().take(reserved) {
                size.clear();
            }
            sizes.rotate_left(reserved);
            for i in 0..w {
                let job_id = idx as u64 * 1000 + i;
                let size_key = if let Some((_, size, _, run)) = sizes.pop_front() {
                    self.listen.waiting.insert(job_id, run);
                    size
                } else {
                    String::new()
                };
                queue.push(QueuedJob { repo: s.def.repo.clone(), job_id, name: s.def.name.clone(), labels: s.def.labels.clone(), queued_at: s.since, outside, urgent, size_key });
            }
        }
        queue
    }

    /// Whether the scale sets' caps are zero now: paused, draining, the guest not in place, the
    /// infrastructure held, or this version on trial.
    pub(super) fn caps_closed_now(&self) -> bool {
        super::caps_closed(self.paused, self.drain, !self.guest.ok && !self.guest.distro_only, mono() < self.guest.infra_until, self.trial_closed())
    }

    /// Tell each listener how many runners its scale set may have, so GitHub assigns no more.
    pub(super) fn update_caps(&self) {
        let closed = self.caps_closed_now();
        let free = if closed { 0 } else { self.cfg.host.max_jobs.saturating_sub(self.jobs.len() + self.earlier.count()) };
        self.listen.room.store(free, Ordering::Relaxed);
        let waiting: Vec<usize> = (0..self.listen.sets.len())
            .map(|i| sched::waiting(self.listen.sets[i].stats.total_assigned_jobs, self.listen.sets[i].stats.total_running_jobs, self.live_of(i, true) as u64) as usize)
            .collect();
        let all: usize = waiting.iter().sum();
        for (idx, w) in waiting.iter().enumerate() {
            let live = self.live_of(idx, false);
            // A runner that is still starting will take one of the waiting jobs.
            let owed = w.saturating_sub(live - self.live_of(idx, true));
            let d = &self.listen.sets[idx].def;
            let idle = self.jobs.values().find(|j| j.repo == d.repo && j.job_labels == d.labels && !j.busy.load(Ordering::Relaxed)).map(|j| if j.outside { Who::Outside } else { Who::Own });
            self.listen.sets[idx].shared.lock().unwrap_or_else(|e| e.into_inner()).idle = idle;
            // A guest of another version closes the distro's sets only; Windows sets go on.
            let distro_shut = self.guest.distro_only && !self.guest.ok && !self.cfg.class.get(sched::pick_class(&self.cfg, &d.repo, &d.labels)).map(|c| c.windows).unwrap_or(false);
            let cap = if distro_shut { 0 } else { sched::capacity(live, owed, free, all) };
            self.listen.sets[idx].cap.store(cap, Ordering::Relaxed);
        }
    }

    pub(super) fn on_set(&mut self, idx: usize, stats: Option<Stats>, err: Option<String>, note: String) {
        let Some(s) = self.listen.sets.get_mut(idx) else { return };
        let name = format!("{}/{}", s.def.repo, s.def.name);
        if !note.is_empty() {
            log!("{name}: {note}{}", stats.map(|x| format!(" stats available={} assigned={} running={}", x.total_available_jobs, x.total_assigned_jobs, x.total_running_jobs)).unwrap_or_default());
        }
        if let Some(st) = stats {
            s.stats = st;
            self.kick = true;
        }
        match err {
            Some(e) => {
                if self.errors.get(&name) != Some(&e) {
                    log!("listen {name}: {e}");
                }
                self.errors.insert(name, e);
            }
            None => {
                if self.errors.remove(&name).is_some() {
                    log!("listen {name}: ok again");
                }
            }
        }
    }
}

/// Per repository: when its replaced pull request runs were looked for, and the looks put off.
#[derive(Default)]
pub(super) struct Replaced {
    /// When they were last looked for.
    pub(super) at: HashMap<String, u64>,
    /// Repositories whose next look was put off, and until when.
    pub(super) due: HashMap<String, u64>,
    pub(super) again: HashMap<String, u64>,
}

/// The scale sets, their listener threads' shared state, and what the listeners share with the pool.
pub(super) struct Listeners {
    pub(super) sets: Vec<SetHandle>,
    /// A planner position is not a GitHub job ID. Rebuilt with each scale-set queue.
    pub(super) waiting: HashMap<u64, Arc<refusal::Run>>,
    pub(super) allow_forks: Arc<AtomicBool>,
    /// How long each job took (`secs_key`), shared by all listeners.
    pub(super) times: Arc<Mutex<Peaks>>,
    pub(super) times_dirty: Arc<AtomicBool>,
    pub(super) replaced: Replaced,
    /// How many runners the pool has free, as the merge queue reads it to size how many batches it tests at once.
    pub(super) room: Arc<AtomicUsize>,
    /// The generation of the token the scale set clients were given last (`token_follows`).
    pub(super) token_gen: u64,
}

impl Listeners {
    pub(super) fn set_of(&self, repo: &str, labels: &[String]) -> Option<usize> {
        self.sets.iter().position(|s| s.def.repo == repo && s.def.labels == labels && !s.gone.load(Ordering::Relaxed))
    }

    /// A pull request got a new run: cancel the runs of its older commits that are still
    /// waiting or running, the waiting runs of merged or closed pull requests, and (`pushes`) the
    /// waiting push runs of the default branch a newer push replaced, with GitHub's own cancel call. What they would have used goes to
    /// runs someone still waits for. Looked up at most once every `REPLACED_GAP_SECS` per
    /// repository, off the main loop.
    /// `arrived`: a job's arrival set this off (not a look that was put off). GitHub's list of
    /// runs lags behind the message that a job arrived (measured: 7 s after a commit's job
    /// came, the list still lacked its run), so every arrival is followed by one more look.
    pub(super) fn cancel_replaced(&mut self, enabled: bool, pushes: bool, gh: &Arc<Gh>, repo: String, arrived: bool) {
        if !enabled {
            return;
        }
        if arrived {
            self.replaced.again.insert(repo.clone(), mono() + REPLACED_AGAIN_SECS);
        }
        // A look too soon after the last one is put off, not dropped. (Measured: a second
        // commit 19 s after the first fell inside the gap and its predecessor ran to the end.)
        if let Some(wait) = replaced_wait(self.replaced.at.get(&repo).copied(), mono(), REPLACED_GAP_SECS) {
            self.replaced.due.insert(repo, mono() + wait);
            return;
        }
        self.replaced.due.remove(&repo);
        self.replaced.at.insert(repo.clone(), mono());
        let gh = gh.clone();
        thread::spawn(move || match gh.cancel_replaced(&repo, pushes) {
            Ok(c) => log!("{}", c.line(&repo)),
            Err(e) => log!("{repo}: replaced runs not cancelled: {e}"),
        });
    }

    pub(super) fn new(cfg: &Config) -> Listeners {
        Listeners {
            sets: Vec::new(),
            waiting: HashMap::new(),
            allow_forks: Arc::new(AtomicBool::new(cfg.allow_forks)),
            times: Arc::new(Mutex::new(Peaks::load(&format!("{}/times.json", cfg.state_dir)))),
            times_dirty: Arc::new(AtomicBool::new(false)),
            replaced: Replaced::default(),
            room: Arc::new(AtomicUsize::new(0)),
            token_gen: 0,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_runner_still_starting_does_not_erase_the_waiting_run() {
        let (mut pool, dir) = test_pool("starting-run");
        let mut sh = SetShared::default();
        let run = refusal::Run::from_message(&scaleset::JobMsg { workflow_run_id: 42, job_display_name: "build".into(), ..Default::default() }, "o/a");
        sh.pending.insert(7, (Who::Own, false, now()));
        sh.sizes.insert(7, ("build".into(), run.clone()));
        pool.listen.sets.push(SetHandle {
            def: SetDef { repo: "o/a".into(), name: "cp".into(), labels: vec![] },
            client: Arc::new(scaleset::Client::new("o/a", "t")),
            id: Arc::default(), cap: Arc::default(), session: Arc::default(), gone: Arc::default(),
            shared: Arc::new(Mutex::new(sh)), stats: Stats { total_assigned_jobs: 1, ..Default::default() }, since: 0,
        });
        let before = pool.set_queue();
        assert_eq!(before[0].size_key, "build");
        pool.jobs.insert(1, Job::for_test("cp-7", 0, Arc::default()));
        let starting = pool.set_queue();
        assert!(starting[0].size_key.is_empty(), "the planner already counted this size");
        assert_eq!(pool.listen.waiting.get(&starting[0].job_id), Some(&run));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_set_holds_the_kind_of_its_taken_jobs_or_else_of_its_idle_runners() {
        let mut sh = SetShared::default();
        assert_eq!(sh.held(), None);
        sh.idle = Some(Who::Own);
        assert_eq!(sh.held(), Some(Who::Own));
        sh.pending.insert(7, (Who::Outside, false, 0));
        assert_eq!(sh.held(), Some(Who::Outside));
        assert_eq!(secs_key("o/a", "test / unit"), "secs|o/a|test / unit");
    }
}
