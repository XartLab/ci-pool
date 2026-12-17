use crate::config::Config;
use crate::peaks::{self, Peaks};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QueuedJob {
    pub repo: String,
    pub job_id: u64,
    pub name: String,
    pub labels: Vec<String>,
    pub queued_at: u64,
    /// The job runs code from outside the repository, so its runner is an outside slot.
    pub outside: bool,
    /// A job of the merge queue or of a branch: it goes ahead of pull requests.
    pub urgent: bool,
    /// Which job this is, as its memory is kept (`peaks::job_key`); empty when not known.
    pub size_key: String,
}

#[derive(Clone, Debug)]
pub struct Live {
    pub repo: String,
    pub labels: Vec<String>,
    pub class: usize,
    pub mem_mb: u64,
    /// Cores it is expected to keep busy, in hundredths.
    pub cpu_c: u64,
    pub starting: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Spawn {
    pub repo: String,
    pub labels: Vec<String>,
    pub key: String,
    pub class: usize,
    pub mem_mb: u64,
    pub cpu_c: u64,
    pub job_id: u64,
    pub outside: bool,
    /// The job the size was taken for; the runner may be given another one of its label.
    pub size_key: String,
}

pub struct Ctx<'a> {
    pub cfg: &'a Config,
    pub peaks: &'a Peaks,
    pub now: u64,
    /// Logical CPUs jobs may keep busy together, in hundredths; 0 when not known.
    pub cpu_c: u64,
    pub disk_ok: bool,
    /// Why no job may start in the distro ([0]) or on Windows ([1]): the drive its jobs
    /// write to is short of space. Empty when it has room.
    pub short: [&'a str; 2],
    /// Why the distro ([0]) or Windows ([1]) takes no job because of what the pool itself does there (the distro's image is compacted,
    /// the distro restarted, what an earlier supervisor left is looked at): said as it is, and not a lack of space.
    pub closed: [&'a str; 2],
    pub hold: bool,
    pub blocked: &'a dyn Fn(&str, &str) -> bool,
}

/// What a job waits for when the memory beside the jobs that run is not enough for it.
pub fn memory_wait(est_mb: u64, free_mb: u64, budget_mb: u64) -> String {
    format!("memory: it starts with {est_mb} MB and {free_mb} of {budget_mb} MB are free beside the jobs that run")
}

/// The numbers of a `memory_wait`: (what it starts with, what is free, the budget).
pub fn parse_memory_wait(why: &str) -> Option<(u64, u64, u64)> {
    let rest = why.strip_prefix("memory: it starts with ")?;
    let (est, rest) = rest.split_once(" MB and ")?;
    let (free, rest) = rest.split_once(" of ")?;
    let (budget, _) = rest.split_once(" MB are free")?;
    Some((est.parse().ok()?, free.parse().ok()?, budget.parse().ok()?))
}

pub fn key_of(labels: &[String]) -> String {
    let mut v: Vec<String> = labels.iter().map(|l| l.to_ascii_lowercase()).collect();
    v.sort();
    v.dedup();
    v.join(",")
}

pub fn lower(v: &[String]) -> Vec<String> {
    let mut o: Vec<String> = v.iter().map(|l| l.to_ascii_lowercase()).collect();
    o.sort();
    o.dedup();
    o
}

pub fn covers(runner: &[String], need: &[String]) -> bool {
    need.iter().all(|n| runner.binary_search(n).is_ok())
}

pub fn servable(cfg: &Config, labels: &[String]) -> bool {
    !labels.is_empty() && labels.iter().all(|l| cfg.serve_labels.iter().any(|s| s.eq_ignore_ascii_case(l)))
}

/// One scale set: the name workflows put in `runs-on`, and the labels the planner sees for its jobs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SetDef {
    pub repo: String,
    pub name: String,
    pub labels: Vec<String>,
}

/// Every repository gets the default scale set, plus one per labelled class that applies to it.
pub fn scale_sets(cfg: &Config) -> Vec<SetDef> {
    let base = &cfg.wsl.scale_set;
    let mut out: Vec<SetDef> = Vec::new();
    for repo in cfg.repos.iter().chain(cfg.orgs.iter()) {
        out.push(SetDef { repo: repo.clone(), name: base.clone(), labels: vec![base.clone()] });
        // A Windows class this machine has no memory for gets no scale set: its jobs then wait
        // for another runner instead of for this pool.
        for c in cfg.class.iter().filter(|c| (c.repo == *repo || c.repo == "*") && (!c.windows || c.mem_mb <= cfg.win.mem_budget_mb)) {
            if let Some(l) = &c.label {
                let name = format!("{base}-{}", l.to_ascii_lowercase());
                if !out.iter().any(|s| s.repo == *repo && s.name == name) {
                    out.push(SetDef { repo: repo.clone(), name, labels: vec![l.clone()] });
                }
            }
        }
    }
    out
}

/// Jobs of a scale set that still need a runner. `assigned` counts waiting and running jobs; the
/// local busy count covers the moment between a runner taking a job and GitHub saying so.
pub fn waiting(assigned: u64, running: u64, busy_local: u64) -> u64 {
    assigned.saturating_sub(running.max(busy_local))
}

/// How many runners one scale set may have, as told to GitHub on each poll: what it runs, what
/// it is already owed, and the slots nobody has claimed yet. A set that sits idle next to a busy
/// one still sees every unclaimed slot, so the first job of a burst is not held back.
pub fn capacity(live: usize, waiting: usize, free: usize, waiting_all: usize) -> usize {
    live + waiting + free.saturating_sub(waiting_all)
}

/// A slot says its job is close to its memory limit. The answer is the new limit, when there
/// is room: half as much again and at least a GB above what the job uses, but never more than
/// the budget, and only as far as the job's share of the budget (limit / factor, as at
/// admission) fits beside what the other running jobs hold. None: the job stays where it is,
/// and if it needs more it is killed and run again alone, as before.
pub fn raise(limit_mb: u64, used_mb: u64, held_by_others_mb: u64, budget_mb: u64, factor: f64) -> Option<u64> {
    let room = budget_mb.saturating_sub(held_by_others_mb);
    let want = (limit_mb * 3 / 2).max(used_mb + 1024).min((room as f64 * factor.max(1.0)) as u64).min(budget_mb);
    (want >= limit_mb + NEED_STEP_MB).then_some(want)
}

/// A raise smaller than this is not worth a round trip.
pub const NEED_STEP_MB: u64 = 64;
/// A slot asks when its job uses this many percent of its limit.
pub const NEED_AT_PERCENT: u64 = 80;

/// Whether a slot should ask for more: the job is near its limit and has not asked at this
/// limit yet.
pub fn near_limit(used_mb: u64, limit_mb: u64, asked_at_mb: u64) -> bool {
    limit_mb > 0 && limit_mb != asked_at_mb && used_mb * 100 >= limit_mb * NEED_AT_PERCENT
}

/// The limit in a line the supervisor writes to a slot ("limit 4500").
pub fn limit_line(line: &str) -> Option<u64> {
    line.trim().strip_prefix("limit ")?.trim().parse().ok().filter(|mb| *mb > 0)
}

/// The note in a line the supervisor writes to a slot ("note <one line>"): what the job's log
/// should say the job was run again for. At most 400 characters, no control characters.
#[cfg_attr(windows, allow(dead_code))]
pub fn note_line(line: &str) -> Option<String> {
    let t = line.trim().strip_prefix("note ")?.trim();
    (!t.is_empty()).then(|| t.chars().filter(|c| !c.is_control()).take(400).collect())
}

/// What the slot reads from the supervisor in one go: a whole `note` line (at most 5 + 400 + 1
/// bytes, written in one piece) and the limit lines beside it.
#[cfg_attr(not(unix), allow(dead_code))]
pub const SUPERVISOR_READ: usize = 1024;

/// Sent for a job that has no note, so the hook of a later attempt does not wait for one.
pub const NO_NOTE: &str = "nonote\n";

/// The slot reports a marker failure on stdout for the supervisor's job ledger.
pub const SLOT_ERROR: &str = "CIPOOL_NOTE_ERROR ";

/// The line the supervisor sends for `words`.
pub fn note_for(words: &str) -> String {
    format!("note {}\n", words.chars().filter(|c| !c.is_control()).take(400).collect::<String>())
}

/// Whose caches a job may write.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Trust {
    /// The job's code is already on a branch of the repository.
    Main,
    /// Anything else. A pull request runs code nobody has accepted yet.
    Pr,
}

/// One table: the events whose code is on a branch. An event not listed here, known or new,
/// is treated as a pull request.
pub fn trust_of(event: &str) -> Trust {
    match event {
        "push" | "merge_group" | "schedule" | "workflow_dispatch" | "release" => Trust::Main,
        _ => Trust::Pr,
    }
}

/// Whose code a job runs, which decides the user and the slot it gets.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Who {
    /// Someone with write access to the repository put it there.
    Own,
    /// A pull request from a fork.
    Outside,
}

/// Decided from the run before a runner is started; the job-started hook decides the same from
/// the event payload (`guest::outside`) and stops a job that reached the wrong kind of runner.
/// `head_repo` is `None` when it could not be read: then a pull request counts as outside.
/// Without `allow_forks` every job is `Own`, and the hook refuses a fork's.
pub fn who(allow_forks: bool, event: &str, repo: &str, head_repo: Option<&str>) -> Who {
    let same = head_repo.map(|h| h.eq_ignore_ascii_case(repo)).unwrap_or(false);
    if allow_forks && event == "pull_request" && !same { Who::Outside } else { Who::Own }
}

/// A job GitHub offers to a scale set.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Offer {
    pub request_id: i64,
    pub who: Who,
    pub trust: Trust,
    /// How long this job took the last times, in seconds; 0 when never seen.
    pub secs: u64,
    pub queued_at: u64,
}

/// Which offered jobs a scale set takes now, in the order they should start.
///
/// GitHub gives a job a scale set has taken to any idle runner of that set (actions/scaleset
/// README, "Job assignment"), and a job that is not taken stays unassigned (listener.go,
/// `Scaler`). So the only way to have a fork's job land on an outside runner is to never hold
/// jobs of both kinds at once: `held` is the kind of the jobs already taken and not started
/// and of the runners still idle; while it is set only that kind is taken, the rest waits.
///
/// Within what is taken: jobs of branches and of the merge queue first, and when there is not
/// room for all, the longest first, so it is not the last thing a run waits for
/// (can1357/oh-my-pi ci.yml: the long job queued behind short ones finished 1.9 min later).
///
/// A job of the kind not held would wait as long as jobs of the other kind keep coming. Once
/// one has waited `starve_secs`, nothing more of the held kind is taken; when the last of it
/// has started, the kind that waited goes.
pub fn pick_acquire(held: Option<Who>, offered: &[Offer], room: usize, now: u64, starve_secs: u64) -> Vec<i64> {
    let mut order: Vec<&Offer> = offered.iter().collect();
    order.sort_by_key(|o| (o.trust != Trust::Main, std::cmp::Reverse(o.secs), o.queued_at, o.request_id));
    let starving = offered.iter().filter(|o| now.saturating_sub(o.queued_at) >= starve_secs).min_by_key(|o| o.queued_at).map(|o| o.who);
    let kind = match (held, starving) {
        (Some(h), Some(s)) if s != h => return Vec::new(),
        (Some(h), _) => h,
        (None, Some(s)) => s,
        (None, None) => match order.first() {
            Some(o) => o.who,
            None => return Vec::new(),
        },
    };
    order.into_iter().filter(|o| o.who == kind).take(room).map(|o| o.request_id).collect()
}

pub fn run_allowed(cfg: &Config, repo: &str, event: &str, head_repo: Option<&str>, base_repo: &str) -> bool {
    let same = head_repo.map(|h| h.eq_ignore_ascii_case(base_repo)).unwrap_or(false);
    if !same && !cfg.allow_forks {
        return false;
    }
    if cfg.public_repos.iter().any(|p| p.eq_ignore_ascii_case(repo)) {
        return cfg.public_events.iter().any(|e| e.eq_ignore_ascii_case(event));
    }
    true
}

pub fn register_labels(cfg: &Config, labels: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for l in labels.iter().chain(cfg.implicit_labels.iter()) {
        if !out.iter().any(|x| x.eq_ignore_ascii_case(l)) {
            out.push(l.clone());
        }
    }
    out
}

pub fn pick_class(cfg: &Config, repo: &str, labels: &[String]) -> usize {
    let mut best: Option<(usize, u8)> = None;
    for (i, c) in cfg.class.iter().enumerate() {
        let repo_hit = c.repo == repo;
        if !repo_hit && c.repo != "*" {
            continue;
        }
        if let Some(l) = &c.label {
            if !labels.iter().any(|x| x.eq_ignore_ascii_case(l)) {
                continue;
            }
        }
        let score = if c.label.is_some() { 2 } else { 0 } + if repo_hit { 1 } else { 0 };
        if best.map(|b| score > b.1).unwrap_or(true) {
            best = Some((i, score));
        }
    }
    best.map(|b| b.0).unwrap_or(0)
}

pub fn cpu_key(repo: &str, key: &str) -> String {
    format!("cpu|{}", peaks::key(repo, key))
}

pub fn cpu_estimate(ctx: &Ctx, repo: &str, key: &str, threads: u32) -> u64 {
    let est = ctx.peaks.estimate(&cpu_key(repo, key), threads as u64 * 100).max(100);
    if ctx.cpu_c > 0 { est.min(ctx.cpu_c) } else { est }
}

pub fn plan(ctx: &Ctx, queue: &[QueuedJob], live: &[Live]) -> Vec<Spawn> {
    plan_why(ctx, queue, live).0
}

/// The runners to start, and for every job that gets none now, what it waits for (by job id).
/// A job that waits without a stated reason looks like a stuck pool. (Measured: an assigned
/// job stood 20 minutes while smaller ones started, and nothing said why.)
pub fn plan_why(ctx: &Ctx, queue: &[QueuedJob], live: &[Live]) -> (Vec<Spawn>, Vec<(u64, String)>) {
    let cfg = ctx.cfg;
    let mut waits: Vec<(u64, String)> = Vec::new();
    if !ctx.disk_ok || ctx.hold {
        return (Vec::new(), waits);
    }
    let mut open: Vec<(&str, Vec<String>)> = live.iter().filter(|l| l.starting).map(|l| (l.repo.as_str(), lower(&l.labels))).collect();
    // Jobs in the distro and jobs on Windows draw on different memory: each side has its budget.
    let windows = |ci: usize| cfg.class.get(ci).map(|c| c.windows).unwrap_or(false);
    let budget = |ci: usize| if windows(ci) { cfg.win.mem_budget_mb } else { cfg.host.mem_budget_mb };
    let mut used = [0u64; 2];
    for l in live {
        used[windows(l.class) as usize] += l.mem_mb;
    }
    let mut used_cpu: u64 = live.iter().map(|l| l.cpu_c).sum();
    let mut per_class = vec![0usize; cfg.class.len()];
    for l in live {
        if let Some(c) = per_class.get_mut(l.class) {
            *c += 1;
        }
    }
    let mut total = live.len();
    let scale = cfg.host.discovery == "scaleset";
    let mut jobs: Vec<&QueuedJob> = queue.iter().filter(|j| scale || servable(cfg, &j.labels)).collect();
    // What lands on a branch or decides a merge goes first; a pull request can wait for it.
    jobs.sort_by_key(|j| (!j.urgent, j.queued_at, j.job_id));
    let mut out = Vec::new();
    for j in jobs {
        let key = key_of(&j.labels);
        let need = lower(&j.labels);
        let taker = open.iter().enumerate().filter(|(_, r)| r.0.eq_ignore_ascii_case(&j.repo) && covers(&r.1, &need)).min_by_key(|(_, r)| r.1.len()).map(|(i, _)| i);
        if let Some(i) = taker {
            open.swap_remove(i);
            continue;
        }
        if (ctx.blocked)(&j.repo, &key) {
            waits.push((j.job_id, "its runners failed to start; the pool tries again after a pause".into()));
            continue;
        }
        if total >= cfg.host.max_jobs {
            waits.push((j.job_id, format!("the pool runs {} jobs, its most", cfg.host.max_jobs)));
            break;
        }
        let ci = pick_class(cfg, &j.repo, &j.labels);
        let class = &cfg.class[ci];
        // A job started on a full drive fails in the middle of its build with an error of
        // the tool it ran; jobs of the other side build elsewhere and go on.
        if !ctx.closed[class.windows as usize].is_empty() {
            waits.push((j.job_id, ctx.closed[class.windows as usize].to_string()));
            continue;
        }
        if !ctx.short[class.windows as usize].is_empty() {
            waits.push((j.job_id, format!("the machine is short: {}", ctx.short[class.windows as usize])));
            continue;
        }
        if class.mem_mb.max(1) > budget(ci) {
            waits.push((j.job_id, format!("its kind of job wants {} MB and jobs here may use {} MB together: it is not served", class.mem_mb, budget(ci))));
            continue;
        }
        if per_class[ci] >= class.max_running {
            waits.push((j.job_id, format!("{} jobs of its kind run, the most at once", class.max_running)));
            continue;
        }
        let est = ctx.peaks.start_for(&j.size_key, &j.repo, &key, class.mem_mb).max(class.mem_min_mb).min(budget(ci));
        // What it keeps busy is learned like memory; a job never seen is taken at its word
        // (its class's thread count). One job always fits, however much it asks for.
        let cpu = cpu_estimate(ctx, &j.repo, &key, class.threads);
        let no_cpu = ctx.cpu_c > 0 && total > 0 && used_cpu + cpu > ctx.cpu_c;
        if used[class.windows as usize] + est > budget(ci) || no_cpu {
            let free = budget(ci).saturating_sub(used[class.windows as usize]);
            waits.push((j.job_id, if no_cpu && used[class.windows as usize] + est <= budget(ci) { "every core is kept busy by the jobs that run".to_string() } else { memory_wait(est, free, budget(ci)) }));
            if ctx.now.saturating_sub(j.queued_at) >= cfg.host.starve_secs {
                break;
            }
            continue;
        }
        used[class.windows as usize] += est;
        used_cpu += cpu;
        per_class[ci] += 1;
        total += 1;
        out.push(Spawn { repo: j.repo.clone(), labels: j.labels.clone(), key, class: ci, mem_mb: est, cpu_c: cpu, job_id: j.job_id, outside: j.outside, size_key: j.size_key.clone() });
    }
    (out, waits)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{parse, SAMPLE};

    fn labels(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    fn job(repo: &str, id: u64, at: u64, l: &[&str]) -> QueuedJob {
        QueuedJob { repo: repo.into(), job_id: id, name: format!("j{id}"), labels: labels(l), queued_at: at, outside: false, urgent: false, size_key: String::new() }
    }

    fn live(repo: &str, l: &[&str], class: usize, mem: u64, starting: bool) -> Live {
        Live { repo: repo.into(), labels: labels(l), class, mem_mb: mem, cpu_c: 0, starting }
    }

    fn run(queue: &[QueuedJob], lv: &[Live], now: u64, disk_ok: bool, p: &Peaks) -> Vec<Spawn> {
        let cfg = parse(SAMPLE).unwrap();
        let none = |_: &str, _: &str| false;
        plan(&Ctx { cfg: &cfg, peaks: p, now, cpu_c: 0, short: ["", ""], closed: ["", ""], disk_ok, hold: false, blocked: &none }, queue, lv)
    }

    const A: &[&str] = &["self-hosted", "alpha"];

    #[test]
    fn global_hold_blocks_all_spawns() {
        let cfg = parse(SAMPLE).unwrap();
        let none = |_: &str, _: &str| false;
        let q = [job("o/a", 1, 10, A)];
        let held = plan(&Ctx { cfg: &cfg, peaks: &Peaks::default(), now: 100, cpu_c: 0, short: ["", ""], closed: ["", ""], disk_ok: true, hold: true, blocked: &none }, &q, &[]);
        assert!(held.is_empty());
    }

    #[test]
    fn class_cap_limits_admission() {
        let q = [job("o/a", 1, 10, A), job("o/a", 2, 11, A), job("o/a", 3, 12, A)];
        let s = run(&q, &[], 100, true, &Peaks::default());
        assert_eq!(s.iter().map(|x| x.job_id).collect::<Vec<_>>(), vec![1, 2]);
    }

    #[test]
    fn learned_estimate_never_drops_below_class_floor() {
        let mut p = Peaks::default();
        p.record(&peaks::key("o/a", "beta,self-hosted"), 100);
        let q = [job("o/a", 1, 10, &["self-hosted", "beta"])];
        let s = run(&q, &[], 100, true, &p);
        assert_eq!(s[0].mem_mb, 600);
    }

    #[test]
    fn oldest_first_across_repos() {
        let q = [job("o/b", 7, 50, A), job("o/a", 5, 10, A)];
        let s = run(&q, &[], 100, true, &Peaks::default());
        assert_eq!(s[0].job_id, 5);
    }

    #[test]
    fn starting_runner_credits_one_job() {
        let q = [job("o/a", 1, 10, A), job("o/a", 2, 11, A)];
        let lv = [live("o/a", A, 1, 4000, true)];
        let s = run(&q, &lv, 100, true, &Peaks::default());
        assert_eq!(s.iter().map(|x| x.job_id).collect::<Vec<_>>(), vec![2]);
    }

    #[test]
    fn superset_runner_credits_smaller_label_job() {
        let q = [job("o/a", 1, 10, A)];
        let lv = [live("o/a", &["self-hosted", "alpha", "beta"], 1, 4000, true)];
        assert!(run(&q, &lv, 100, true, &Peaks::default()).is_empty());
    }

    #[test]
    fn subset_runner_does_not_credit_larger_label_job() {
        let q = [job("o/a", 1, 10, &["self-hosted", "alpha", "beta"])];
        let lv = [live("o/a", A, 1, 4000, true)];
        assert_eq!(run(&q, &lv, 100, true, &Peaks::default()).len(), 1);
    }

    #[test]
    fn tightest_runner_is_matched_first() {
        let q = [job("o/a", 1, 10, A), job("o/a", 2, 11, &["self-hosted", "alpha", "beta"])];
        let lv = [live("o/a", &["self-hosted", "alpha", "beta"], 1, 1500, true), live("o/a", A, 1, 1500, true)];
        assert!(run(&q, &lv, 100, true, &Peaks::default()).is_empty());
    }

    #[test]
    fn runner_of_another_repo_gives_no_credit() {
        let q = [job("o/a", 1, 10, A)];
        let lv = [live("o/b", A, 1, 1500, true)];
        assert_eq!(run(&q, &lv, 100, true, &Peaks::default()).len(), 1);
    }

    #[test]
    fn busy_runner_gives_no_credit() {
        let q = [job("o/a", 1, 10, A)];
        let lv = [live("o/a", A, 1, 4000, false)];
        let s = run(&q, &lv, 100, true, &Peaks::default());
        assert_eq!(s.len(), 1);
    }

    #[test]
    fn foreign_labels_ignored() {
        let q = [job("o/a", 1, 10, &["ubuntu-latest"]), job("o/a", 2, 10, &["self-hosted", "gpu"])];
        assert!(run(&q, &[], 100, true, &Peaks::default()).is_empty());
    }

    #[test]
    fn memory_skip_lets_small_job_pass() {
        let q = [job("o/a", 1, 10, A), job("o/b", 2, 90, A)];
        let lv = [live("o/b", A, 0, 4000, false), live("o/b", A, 0, 2000, false)];
        let s = run(&q, &lv, 100, true, &Peaks::default());
        assert_eq!(s.iter().map(|x| x.job_id).collect::<Vec<_>>(), vec![2]);
    }

    #[test]
    fn starving_head_reserves_memory() {
        let q = [job("o/a", 1, 10, A), job("o/b", 2, 90, A)];
        let lv = [live("o/b", A, 0, 4000, false), live("o/b", A, 0, 2000, false)];
        let s = run(&q, &lv, 10 + 600, true, &Peaks::default());
        assert!(s.is_empty());
    }

    #[test]
    fn jobs_are_packed_by_the_cores_they_were_seen_to_use() {
        // o/b jobs fall in the `*` class: 2 threads, 1500 MB, at most 4 at once.
        let cfg = parse(SAMPLE).unwrap();
        let none = |_: &str, _: &str| false;
        let q: Vec<_> = (0..4).map(|i| job("o/b", i, i, A)).collect();
        let key = key_of(&q[0].labels);
        let run = |p: &Peaks, cpu_c: u64| plan(&Ctx { cfg: &cfg, peaks: p, now: 100, cpu_c, short: ["", ""], closed: ["", ""], disk_ok: true, hold: false, blocked: &none }, &q, &[]).len();
        // Never seen: each is taken at its class's 2 threads, and one always fits.
        assert_eq!(run(&Peaks::default(), 200), 1);
        assert_eq!(run(&Peaks::default(), 400), 2);
        assert_eq!(run(&Peaks::default(), 50), 1);
        // Seen to keep one core busy (115 with the margin): three fit where two did.
        let mut p = Peaks::default();
        p.record(&cpu_key("o/b", &key), 100);
        assert_eq!(run(&p, 400), 3);
    }

    #[test]
    fn max_jobs_is_hard() {
        let q: Vec<_> = (0..10).map(|i| job("o/b", i, i, A)).collect();
        let s = run(&q, &[], 100, true, &Peaks::default());
        assert_eq!(s.len(), 4);
    }

    #[test]
    fn disk_floor_blocks_everything() {
        let q = [job("o/a", 1, 10, A)];
        assert!(run(&q, &[], 100, false, &Peaks::default()).is_empty());
    }

    #[test]
    fn learned_peak_packs_tighter() {
        let q = [job("o/a", 1, 10, A), job("o/a", 2, 11, A), job("o/a", 3, 12, A)];
        let mut p = Peaks::default();
        p.record(&peaks::key("o/a", &key_of(&labels(A))), 700);
        let cfg = parse(SAMPLE).unwrap();
        let none = |_: &str, _: &str| false;
        let s = plan(&Ctx { cfg: &cfg, peaks: &p, now: 100, cpu_c: 0, short: ["", ""], closed: ["", ""], disk_ok: true, hold: false, blocked: &none }, &q, &[]);
        assert_eq!(s.len(), 2);
        assert!(s.iter().all(|x| x.mem_mb == 805));
    }

    #[test]
    fn estimate_never_exceeds_budget() {
        let mut p = Peaks::default();
        p.record(&peaks::key("o/a", &key_of(&labels(A))), 50_000);
        let q = [job("o/a", 1, 10, A)];
        let s = run(&q, &[], 100, true, &p);
        assert_eq!(s[0].mem_mb, 8000);
    }

    #[test]
    fn windows_jobs_draw_on_their_own_budget() {
        let mut cfg = parse(SAMPLE).unwrap();
        cfg.host.max_jobs = 8;
        let mut win = cfg.class[0].clone();
        (win.repo, win.label, win.windows, win.mem_mb, win.mem_min_mb, win.max_running) = ("*".into(), Some("win".into()), true, 3000, 0, 4);
        cfg.class.push(win);
        let wi = cfg.class.len() - 1;
        let none = |_: &str, _: &str| false;
        cfg.host.discovery = "scaleset".into();
        let w: &[&str] = &["win"];
        let q = [job("o/a", 1, 10, w), job("o/a", 2, 11, w), job("o/a", 3, 12, w), job("o/a", 4, 13, A)];
        let go = |cfg: &Config, lv: &[Live]| plan(&Ctx { cfg, peaks: &Peaks::default(), now: 100, cpu_c: 0, short: ["", ""], closed: ["", ""], disk_ok: true, hold: false, blocked: &none }, &q, lv).iter().map(|x| (x.job_id, x.class == wi)).collect::<Vec<_>>();
        // Room for two Windows jobs; the distro's budget is not touched by them.
        cfg.win.mem_budget_mb = 6500;
        assert_eq!(go(&cfg, &[]), vec![(1, true), (2, true), (4, false)]);
        // A full distro does not hold Windows jobs back, and the other way round.
        assert_eq!(go(&cfg, &[live("o/b", A, 0, 8000, false)]), vec![(1, true), (2, true)]);
        assert_eq!(go(&cfg, &[live("o/b", w, wi, 6000, false)]), vec![(4, false)]);
        // No memory for the class: no Windows job starts, and it gets no scale set.
        cfg.win.mem_budget_mb = 2000;
        assert_eq!(go(&cfg, &[]), vec![(4, false)]);
        cfg.orgs = vec!["o".into()];
        assert!(!scale_sets(&cfg).iter().any(|s| s.name.ends_with("-win")));
        cfg.win.mem_budget_mb = 3000;
        assert!(scale_sets(&cfg).iter().any(|s| s.name.ends_with("-win")));
    }

    #[test]
    fn a_job_near_its_limit_gets_more_while_the_budget_has_room() {
        // Alone on a 9742 MB budget at a 3000 MB limit: half as much again.
        assert_eq!(raise(3000, 2400, 0, 9742, 2.0), Some(4500));
        // What it uses decides when that is more.
        assert_eq!(raise(3000, 2900, 0, 9742, 1.0), Some(4500));
        assert_eq!(raise(1000, 900, 0, 9742, 2.0), Some(1924));
        // Never above the budget, and not when the others hold what is left.
        assert_eq!(raise(8000, 7000, 0, 9742, 2.0), Some(9742));
        assert_eq!(raise(9742, 9000, 0, 9742, 2.0), None);
        assert_eq!(raise(3000, 2400, 8500, 9742, 2.0), None);
        assert_eq!(raise(3000, 2400, 7742, 9742, 2.0), Some(4000));
        // A slot asks once per limit, at 80% of it.
        assert!(near_limit(2400, 3000, 0) && !near_limit(2399, 3000, 0) && !near_limit(2900, 3000, 3000) && near_limit(3700, 4500, 3000) && !near_limit(10, 0, 0));
        assert_eq!(note_line(&note_for("known flaky:\n a::t")).as_deref(), Some("known flaky: a::t"));
        assert_eq!((limit_line("limit 4500\n"), limit_line("limit x"), limit_line("limit 0"), limit_line("stop")), (Some(4500), None, None, None));
    }

    #[test]
    fn two_jobs_of_one_label_are_each_started_at_their_own_size() {
        let mut p = Peaks::default();
        let (build, scan) = (peaks::job_key("o/a", "ci.yml", "build"), peaks::job_key("o/a", "q.yml", "scan"));
        for _ in 0..3 {
            p.record(&peaks::key("o/a", &key_of(&labels(A))), 5000);
            p.record(&build, 5000);
        }
        p.record(&scan, 400);
        let q = [QueuedJob { size_key: build.clone(), ..job("o/a", 1, 10, A) }, QueuedJob { size_key: scan.clone(), ..job("o/a", 2, 11, A) }, job("o/a", 3, 12, A)];
        let cfg = { let mut c = parse(SAMPLE).unwrap(); c.host.mem_budget_mb = 20000; c.class.iter_mut().for_each(|k| k.max_running = 8); c.host.max_jobs = 8; c };
        let none = |_: &str, _: &str| false;
        let s = plan(&Ctx { cfg: &cfg, peaks: &p, now: 100, cpu_c: 0, short: ["", ""], closed: ["", ""], disk_ok: true, hold: false, blocked: &none }, &q, &[]);
        let floor = cfg.class[s[1].class].mem_min_mb;
        // The build at the build's size, the scan at the scan's, the unnamed one like the label.
        assert_eq!(s.iter().map(|x| (x.job_id, x.mem_mb, x.size_key.as_str())).collect::<Vec<_>>(), vec![(1, 5750, build.as_str()), (2, 460u64.max(floor), scan.as_str()), (3, 5750, "")]);
    }

    #[test]
    fn a_full_drive_holds_the_jobs_that_build_on_it_and_no_others() {
        let mut cfg = parse(SAMPLE).unwrap();
        let mut win = cfg.class[0].clone();
        (win.repo, win.label, win.windows, win.mem_mb, win.mem_min_mb, win.max_running) = ("*".into(), Some("win".into()), true, 3000, 0, 4);
        cfg.class.push(win);
        cfg.host.discovery = "scaleset".into();
        cfg.win.mem_budget_mb = 8000;
        let q = [job("o/a", 1, 10, A), job("o/a", 2, 11, &["win"])];
        let none = |_: &str, _: &str| false;
        let go = |short: [&str; 2]| plan_why(&Ctx { cfg: &cfg, peaks: &Peaks::default(), now: 100, cpu_c: 0, short, closed: ["", ""], disk_ok: true, hold: false, blocked: &none }, &q, &[]);
        let (s, w) = go(["", "disk D:\\w free 3620 MB < 15000"]);
        assert_eq!(s.iter().map(|x| x.job_id).collect::<Vec<_>>(), vec![1]);
        assert_eq!(w, vec![(2, "the machine is short: disk D:\\w free 3620 MB < 15000".to_string())]);
        let (s, w) = go(["disk E:\\d free 1 MB < 15000", ""]);
        assert_eq!((s.iter().map(|x| x.job_id).collect::<Vec<_>>(), w.len()), (vec![2], 1));
        assert_eq!(go(["", ""]).0.len(), 2);
    }

    #[test]
    fn a_job_that_gets_no_runner_says_what_it_waits_for() {
        let cfg = parse(SAMPLE).unwrap();
        let none = |_: &str, _: &str| false;
        let ctx = Ctx { cfg: &cfg, peaks: &Peaks::default(), now: 100, cpu_c: 0, short: ["", ""], closed: ["", ""], disk_ok: true, hold: false, blocked: &none };
        // The budget is held by a running job: the waiting one names memory and the numbers.
        let held = live("o/z", A, 0, cfg.host.mem_budget_mb, false);
        let (spawns, waits) = plan_why(&ctx, &[job("o/a", 7, 90, A)], &[held]);
        assert!(spawns.is_empty());
        assert_eq!(waits.len(), 1);
        assert!(waits[0].0 == 7 && waits[0].1.starts_with("memory: it starts with ") && waits[0].1.contains("0 of "), "{:?}", waits);
        // The overview reads the numbers back out of the words.
        let (est, free, budget) = parse_memory_wait(&waits[0].1).unwrap();
        assert!(est > 0 && free == 0 && budget == cfg.host.mem_budget_mb, "{:?}", waits);
        assert_eq!(parse_memory_wait(&memory_wait(3000, 1200, 20000)), Some((3000, 1200, 20000)));
        assert_eq!(parse_memory_wait("the pool runs 4 jobs, its most"), None);
        // A repository whose runners keep failing says that instead.
        let all = |_: &str, _: &str| true;
        let (_, waits) = plan_why(&Ctx { blocked: &all, ..ctx }, &[job("o/a", 8, 90, A)], &[]);
        assert!(waits[0].1.contains("failed to start"));
        // A job that gets a runner waits for nothing.
        let (spawns, waits) = plan_why(&Ctx { blocked: &none, cfg: &cfg, peaks: &Peaks::default(), now: 100, cpu_c: 0, short: ["", ""], closed: ["", ""], disk_ok: true, hold: false }, &[job("o/a", 9, 90, A)], &[]);
        assert!(spawns.len() == 1 && waits.is_empty());
    }

    #[test]
    fn backoff_hides_job() {
        let cfg = parse(SAMPLE).unwrap();
        let p = Peaks::default();
        let blocked = |r: &str, _: &str| r == "o/a";
        let q = [job("o/a", 1, 10, A), job("o/b", 2, 11, A)];
        let s = plan(&Ctx { cfg: &cfg, peaks: &p, now: 100, cpu_c: 0, short: ["", ""], closed: ["", ""], disk_ok: true, hold: false, blocked: &blocked }, &q, &[]);
        assert_eq!(s.iter().map(|x| x.job_id).collect::<Vec<_>>(), vec![2]);
    }

    #[test]
    fn class_selection_prefers_specific() {
        let cfg = parse(SAMPLE).unwrap();
        assert_eq!(pick_class(&cfg, "o/b", &labels(A)), 0);
        assert_eq!(pick_class(&cfg, "o/a", &labels(A)), 1);
        assert_eq!(pick_class(&cfg, "o/a", &labels(&["self-hosted", "beta"])), 2);
    }

    #[test]
    fn label_class_beats_repo_only_class_but_not_repo_label_class() {
        let cfg = parse(SAMPLE).unwrap();
        assert_eq!(pick_class(&cfg, "o/a", &labels(&["self-hosted", "gamma"])), 3);
        assert_eq!(pick_class(&cfg, "o/a", &labels(&["self-hosted", "beta", "gamma"])), 2);
        assert_eq!(pick_class(&cfg, "o/b", &labels(&["self-hosted", "gamma"])), 3);
    }

    #[test]
    fn register_labels_union_without_duplicates() {
        let cfg = parse(SAMPLE).unwrap();
        let r = register_labels(&cfg, &labels(&["linux", "alpha", "self-hosted"]));
        assert_eq!(r, labels(&["linux", "alpha", "self-hosted", "X64"]));
    }

    #[test]
    fn forks_and_missing_head_repo_denied() {
        let cfg = parse(SAMPLE).unwrap();
        assert!(run_allowed(&cfg, "o/a", "pull_request", Some("o/a"), "o/a"));
        assert!(run_allowed(&cfg, "o/a", "pull_request", Some("O/A"), "o/a"));
        assert!(!run_allowed(&cfg, "o/a", "pull_request", Some("x/a"), "o/a"));
        assert!(!run_allowed(&cfg, "o/a", "pull_request", None, "o/a"));
    }

    #[test]
    fn fork_denial_can_be_lifted() {
        let mut cfg = parse(SAMPLE).unwrap();
        cfg.allow_forks = true;
        assert!(run_allowed(&cfg, "o/a", "pull_request", Some("x/a"), "o/a"));
        assert!(run_allowed(&cfg, "o/a", "pull_request", None, "o/a"));
    }

    #[test]
    fn public_repo_serves_only_listed_events() {
        let cfg = parse(SAMPLE).unwrap();
        assert!(run_allowed(&cfg, "o/b", "push", Some("o/b"), "o/b"));
        assert!(run_allowed(&cfg, "o/b", "PULL_REQUEST", Some("o/b"), "o/b"));
        assert!(!run_allowed(&cfg, "o/b", "pull_request_target", Some("o/b"), "o/b"));
        assert!(!run_allowed(&cfg, "o/b", "workflow_run", Some("o/b"), "o/b"));
        assert!(!run_allowed(&cfg, "o/b", "issue_comment", Some("o/b"), "o/b"));
        assert!(run_allowed(&cfg, "o/a", "pull_request_target", Some("o/a"), "o/a"));
    }

    #[test]
    fn scale_sets_cover_every_repo_and_labelled_class() {
        let cfg = parse(SAMPLE).unwrap();
        let sets = scale_sets(&cfg);
        assert!(cfg.repos.iter().all(|r| sets.iter().any(|s| s.repo == *r && s.name == "cp" && s.labels == labels(&["cp"]))));
        for s in sets.iter().filter(|s| s.name != "cp") {
            assert_eq!(s.name, format!("cp-{}", s.labels[0].to_ascii_lowercase()));
            assert_eq!(cfg.class[pick_class(&cfg, &s.repo, &s.labels)].label.as_deref(), Some(s.labels[0].as_str()));
        }
        let mut names: Vec<(String, String)> = sets.iter().map(|s| (s.repo.clone(), s.name.clone())).collect();
        let n = names.len();
        names.sort();
        names.dedup();
        assert_eq!(names.len(), n);
    }

    #[test]
    fn an_org_gets_one_scale_set_for_all_its_repositories() {
        let mut cfg = parse(SAMPLE).unwrap();
        cfg.orgs = vec!["acme".into()];
        let sets = scale_sets(&cfg);
        assert_eq!(sets.iter().filter(|s| s.repo == "acme" && s.name == "cp").count(), 1);
        assert!(sets.iter().filter(|s| s.repo == "acme").all(|s| s.name == "cp" || cfg.class.iter().any(|c| c.repo == "*" && c.label.as_deref() == Some(s.labels[0].as_str()))));
    }

    #[test]
    fn waiting_never_counts_a_job_that_already_has_a_runner() {
        assert_eq!(waiting(3, 1, 0), 2);
        assert_eq!(waiting(3, 1, 2), 1);
        assert_eq!(waiting(1, 1, 1), 0);
        assert_eq!(waiting(0, 0, 1), 0);
    }

    #[test]
    fn capacity_offers_unclaimed_slots_to_every_set() {
        assert_eq!(capacity(0, 0, 6, 0), 6);
        assert_eq!(capacity(2, 0, 4, 0), 6);
        assert_eq!(capacity(0, 3, 6, 3), 6);
        assert_eq!(capacity(0, 0, 6, 3), 3);
        assert_eq!(capacity(1, 4, 1, 4), 5);
        assert_eq!(capacity(0, 0, 0, 0), 0);
    }

    #[test]
    fn scale_set_jobs_skip_the_serve_label_filter() {
        let mut cfg = parse(SAMPLE).unwrap();
        let none = |_: &str, _: &str| false;
        let q = vec![job("o/a", 1, 100, &["cp"])];
        let p = Peaks::default();
        assert!(plan(&Ctx { cfg: &cfg, peaks: &p, now: 200, cpu_c: 0, short: ["", ""], closed: ["", ""], disk_ok: true, hold: false, blocked: &none }, &q, &[]).is_empty());
        cfg.host.discovery = "scaleset".into();
        assert_eq!(plan(&Ctx { cfg: &cfg, peaks: &p, now: 200, cpu_c: 0, short: ["", ""], closed: ["", ""], disk_ok: true, hold: false, blocked: &none }, &q, &[]).len(), 1);
    }

    fn offer(id: i64, who: Who, event: &str, secs: u64, at: u64) -> Offer {
        Offer { request_id: id, who, trust: trust_of(event), secs, queued_at: at }
    }

    #[test]
    fn only_a_forks_pull_request_is_outside_and_only_when_forks_are_served() {
        assert_eq!(who(true, "pull_request", "o/a", Some("x/a")), Who::Outside);
        assert_eq!(who(true, "pull_request", "o/a", None), Who::Outside);
        assert_eq!(who(true, "pull_request", "o/a", Some("O/A")), Who::Own);
        assert_eq!(who(true, "push", "o/a", None), Who::Own);
        assert_eq!(who(true, "pull_request_target", "o/a", Some("x/a")), Who::Own);
        assert_eq!(who(false, "pull_request", "o/a", Some("x/a")), Who::Own);
    }

    #[test]
    fn a_scale_set_never_holds_jobs_of_both_kinds() {
        let offered = [offer(1, Who::Own, "pull_request", 0, 10), offer(2, Who::Outside, "pull_request", 0, 11), offer(3, Who::Own, "pull_request", 0, 12)];
        // Nothing held: the kind of the first job in line, and only that kind.
        assert_eq!(pick_acquire(None, &offered, 9, 100, 600), vec![1, 3]);
        assert_eq!(pick_acquire(None, &offered[1..], 9, 100, 600), vec![2]);
        // Something held: only its kind, however long the others have waited.
        assert_eq!(pick_acquire(Some(Who::Outside), &offered, 9, 100, 600), vec![2]);
        assert_eq!(pick_acquire(Some(Who::Own), &offered[1..2], 9, 100, 600), Vec::<i64>::new());
        assert_eq!(pick_acquire(Some(Who::Own), &[], 9, 100, 600), Vec::<i64>::new());
    }

    #[test]
    fn a_job_of_the_kind_not_held_does_not_wait_forever() {
        let offered = [offer(1, Who::Own, "push", 0, 900), offer(2, Who::Outside, "pull_request", 0, 100)];
        // The fork's job has waited 10 minutes: no more of the held kind is taken...
        assert_eq!(pick_acquire(Some(Who::Own), &offered, 9, 700, 600), Vec::<i64>::new());
        // ...and when nothing is held any more, it goes, ahead of a branch job.
        assert_eq!(pick_acquire(None, &offered, 9, 700, 600), vec![2]);
        // Before that the branch job is first and the fork's job waits.
        assert_eq!(pick_acquire(None, &offered, 9, 650, 600), vec![1]);
    }

    #[test]
    fn branch_and_queue_jobs_are_taken_first_and_the_longest_first_when_room_is_short() {
        let offered = [offer(1, Who::Own, "pull_request", 900, 10), offer(2, Who::Own, "merge_group", 30, 20), offer(3, Who::Own, "pull_request", 60, 5), offer(4, Who::Own, "push", 300, 30)];
        assert_eq!(pick_acquire(None, &offered, 9, 100, 600), vec![4, 2, 1, 3]);
        assert_eq!(pick_acquire(None, &offered, 3, 100, 600), vec![4, 2, 1]);
        // Never seen (0 s) goes after the ones known to be long; among equals the oldest.
        let unknown = [offer(1, Who::Own, "pull_request", 0, 10), offer(2, Who::Own, "pull_request", 0, 5), offer(3, Who::Own, "pull_request", 40, 50)];
        assert_eq!(pick_acquire(None, &unknown, 2, 100, 600), vec![3, 2]);
    }

    #[test]
    fn urgent_jobs_get_runners_before_older_pull_requests() {
        let mut q = [job("o/b", 1, 10, A), job("o/b", 2, 50, A)];
        q[1].urgent = true;
        let s = run(&q, &[], 100, true, &Peaks::default());
        assert_eq!(s.iter().map(|x| x.job_id).collect::<Vec<_>>(), vec![2, 1]);
    }

    #[test]
    fn key_is_order_and_case_insensitive() {
        assert_eq!(key_of(&labels(&["B", "a", "b"])), "a,b");
    }
    #[test]
    fn only_code_on_a_branch_writes_the_caches() {
        for e in ["push", "merge_group", "schedule", "workflow_dispatch", "release"] {
            assert_eq!(trust_of(e), Trust::Main, "{e}");
        }
        for e in ["pull_request", "pull_request_target", "issue_comment", "", "an_event_added_later"] {
            assert_eq!(trust_of(e), Trust::Pr, "{e}");
        }
    }
}
