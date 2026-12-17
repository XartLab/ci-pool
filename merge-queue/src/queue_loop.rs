//! The queue loop: one pass after another over the queues of the owners, until it is told to stop.
//! What a pass does for one queue is `tick`; this file is what is around it: which queues are open,
//! what a reloaded config changes, GitHub's rate limit that holds a pass, and what the loop keeps on
//! this machine (all of it through `keep`, which is `Look` for a dry run).
use super::*;

/// Open every queue again with a new config, keeping what each holds in memory: its state, what
/// it shows on pull requests, what it last said. One that cannot be opened goes on as it was.
fn reopen(queues: &mut BTreeMap<String, Queue>, cfg: &Config, world: &mut dyn World, write: bool) {
    for (k, q) in queues.iter_mut() {
        match world.open(cfg, &q.repo, write) {
            Ok(mut fresh) => {
                fresh.state = q.state.clone();
                fresh.last = q.last.clone();
                fresh.tidy_err = q.tidy_err.clone();
                if let (Some(new), Some(old)) = (fresh.surf.as_mut(), q.surf.as_ref()) {
                    new.mem = old.mem.clone();
                    new.err = old.err.clone();
                    new.said = old.said.clone();
                    new.report = old.report.clone();
                }
                *q = fresh;
            }
            Err(e) => say(&format!("{k}: could not be opened again with the new config, it goes on with the old one: {e}")),
        }
    }
}

/// A queue whose repository could not be reached for hours (`labelled::MISSING_FOR`) is closed here
/// without a word to GitHub (no branch deleted, nothing shown on pull requests: there is no access),
/// and its saved state is kept aside so that nothing resumes from it; the file is named in the words.
/// A dry run moves nothing and says nothing.
fn close_lost(q: &Queue, write: bool) {
    let aside = format!("{}.lost", q.path);
    if !write || !std::path::Path::new(&q.path).exists() {
        return;
    }
    match keeper(write).open_aside(&q.path, &aside) {
        Ok(()) => say(&format!("{}: the repository could not be reached for hours: the queue is closed here, nothing is written to it, and its saved state is kept as {aside}", q.name)),
        Err(e) => say(&format!("{}: the repository could not be reached for hours: the queue is closed here and nothing is written to it; its saved state could not be moved aside ({e}) and stays where it was", q.name)),
    }
}

/// The queues this pass closes. First those of a repository that could not be reached for hours,
/// whatever they hold: there is nobody to tell and nothing to delete. Then those that have nothing
/// to do (`closable`): a queue is closed only when its repository was read without error in this
/// pass and has nothing for it (a read that failed or was cut says nothing about what is there), and
/// one with a batch in flight, a landing it has not finished, or pull requests still to be told what
/// became of them, is finished even after its label listing goes empty. What earlier runs left of a
/// closed queue's branches is removed (`sweep`).
fn close_queues(queues: &mut BTreeMap<String, Queue>, live: &[String], settled: &HashSet<String>, write: bool, world: &mut dyn World, cfg: &Config) {
    for k in queues.iter_mut().filter_map(|(k, q)| q.hub.repo_lost().then(|| k.clone())).collect::<Vec<_>>() {
        if let Some(q) = queues.remove(&k) {
            close_lost(&q, write);
        }
    }
    let done = closable(queues.iter().map(|(k, q)| (k.as_str(), q.repo.name.as_str(), busy(q))), live, settled);
    for k in done {
        // A queue whose branches could not be removed stays, and is tried again next pass.
        let Some(q) = queues.get_mut(&k) else { continue };
        match q.hub.tidy() {
            Ok(()) => {
                say(&format!("{}: nothing left to land, queue closed", q.name));
                if write {
                    world.sweep(cfg, queues, &k);
                }
                queues.remove(&k);
            }
            Err(e) if e != q.tidy_err => {
                say(&format!("{}: its branches are still there, trying again every pass: {e}", q.name));
                q.tidy_err = e;
            }
            Err(_) => {}
        }
    }
}

/// Look at one repository with no queue open for the branches an earlier run left in it, when its turn
/// has come (`[queue] sweep_secs`): what the queues and the listed repositories have shown is what is known.
fn sweep_idle(known: &mut crate::sweep::Known, queues: &BTreeMap<String, Queue>, cfg: &Config, world: &mut dyn World) {
    let open: Vec<String> = queues.values().map(|q| q.repo.name.clone()).collect();
    for name in open.iter().chain(cfg.repo.iter().map(|r| &r.name)) {
        known.see(name);
    }
    if let Some(repo) = known.due(&open, now(), cfg.queue.sweep_secs) {
        world.sweep_repo(cfg, &repo);
        known.done(&repo, now());
    }
}

/// What the loop records of the config it works with, once for each config: a command that cannot
/// read the file on disk (a mistake made in an edit) finds what it needs here, since a config the
/// loop works with passed the check.
fn record_last_good(cfg: &Config, keep: &dyn Keep, recorded: &mut Option<(String, Vec<String>, String)>) {
    let this = (settings_signature(&cfg.queue), cfg.owners.clone(), cfg.file.clone());
    if recorded.as_ref() == Some(&this) {
        return;
    }
    let rec = LastGood { at: now(), owners: this.1.clone(), signature: this.0.clone(), config: this.2.clone() };
    if let Err(e) = keep.last_good(&cfg.state_dir, &rec) {
        say(&format!("the record of the last good config could not be written: {e}"));
    }
    *recorded = Some(this);
}

/// What to say about GitHub's rate limit this pass: once when a wait begins, once when it is over,
/// nothing in between. `said` is the wait that was last said.
fn wait_line(waiting: Option<&gh::limit::Wait>, said: &mut Option<String>) -> Option<String> {
    match (waiting, said.as_deref()) {
        (Some(w), s) if s != Some(w.why.as_str()) => {
            *said = Some(w.why.clone());
            Some(w.why.clone())
        }
        (None, Some(_)) => {
            *said = None;
            Some("GitHub's rate limit wait is over: the queue goes on".to_string())
        }
        _ => None,
    }
}

/// The queue loop. `once` does a single pass. Without `write` nothing on GitHub is changed, and
/// nothing is written on this machine either.
pub fn run(cfg: &Config, token: &str, write: bool, once: bool) {
    run_held(&Live::new(cfg.clone()), token, write, once, None, None)
}

/// The queue loop next to something that runs failed runs again by itself (see `Held`).
pub fn run_held(live: &Live, token: &str, write: bool, once: bool, held: Option<Held>, room: Option<Room>) {
    let shared = gh::labelled::Shared::default();
    let mut world = Github { token, held, commands: gh::commands_io::Commands::default().sharing(&shared), shared, scout: None, roots: gh::label_io::Roots::new(token) };
    run_loop(live, &mut world, write, room, &mut |_, nap| {
        if once {
            return false;
        }
        std::thread::sleep(Duration::from_secs(nap));
        true
    })
}

/// What the loop asks of the world around it: queues to open for a config, which repositories
/// have work, and whether GitHub's rate limit holds the pass. GitHub for a real loop, a stand-in in
/// a test of the loop itself.
trait World {
    fn open(&mut self, cfg: &Config, r: &Repo, write: bool) -> Result<Queue, String>;
    /// A pass begins: what it reads, it reads once.
    fn begin_pass(&mut self) {}
    /// A rate limit that holds the whole pass: nothing is asked, nothing is done, until it ends.
    fn waiting(&mut self) -> Option<gh::limit::Wait> {
        None
    }
    /// Which (repository, base) pairs have work, given the repositories that have a queue open.
    fn wanted(&mut self, cfg: &Config, open: &[String]) -> Wanted;
    /// What the readers have to say once, since the last pass.
    fn notes(&mut self) -> Vec<String> {
        Vec::new()
    }
    /// A repository that could not be reached for hours is asked about again every 5 minutes: until
    /// then its queue is not opened again.
    fn lost_and_waiting(&mut self, _repo: &str, _label: &str) -> bool {
        false
    }
    /// Whether the error of opening a queue is new: a repository that cannot be reached was said when it
    /// was found and when it was given up (`take_notes`), and the same words are not said again at every pass.
    fn unsaid(&mut self, _repo: &str, _label: &str, _error: &str) -> bool {
        true
    }
    /// A queue closed: remove what earlier runs left of the queue's branches in its repository.
    fn sweep(&mut self, _cfg: &Config, _queues: &BTreeMap<String, Queue>, _closing: &str) {}
    /// A repository with no queue open, looked at on schedule: remove the queue branches an earlier run left in it.
    fn sweep_repo(&mut self, _cfg: &Config, _repo: &str) {}
    /// The comment commands and switches of this pass (`gh::commands_io`): what they have to say.
    fn commands(&mut self, _cfg: &Config, _write: bool) -> Vec<String> {
        Vec::new()
    }
}

struct Github<'a> {
    token: &'a str,
    held: Option<Held>,
    /// What every queue of this process shares: the pass's one read per repository, and who waits
    /// for GitHub's rate limit.
    shared: gh::labelled::Shared,
    /// What the comment commands remember between two passes.
    commands: gh::commands_io::Commands,
    /// The reader that looks for work for all queues, for the label it was made for.
    scout: Option<(String, gh::Reader)>,
    /// What the queue of a repository's stacks asks of GitHub about the roots of a chain, kept from one
    /// pass to the next.
    roots: gh::label_io::Roots,
}

impl World for Github<'_> {
    fn open(&mut self, cfg: &Config, r: &Repo, write: bool) -> Result<Queue, String> {
        open(cfg, r, self.token, write, &self.held, &self.shared)
    }
    fn begin_pass(&mut self) {
        self.shared.begin_pass();
    }
    fn waiting(&mut self) -> Option<gh::limit::Wait> {
        self.shared.waiting(Mono::now())
    }
    fn wanted(&mut self, cfg: &Config, open: &[String]) -> Wanted {
        // A reloaded config may name another label: the reader is made again for it.
        if self.scout.as_ref().is_some_and(|(label, _)| *label != cfg.queue.label) {
            self.scout = None;
        }
        let (token, shared) = (self.token, &self.shared);
        let (_, net) = self.scout.get_or_insert_with(|| (cfg.queue.label.clone(), scout(cfg, token, shared)));
        wanted(cfg, shared, net, &mut self.roots, open, Mono::now())
    }
    fn notes(&mut self) -> Vec<String> {
        self.shared.take_notes()
    }
    fn lost_and_waiting(&mut self, repo: &str, label: &str) -> bool {
        self.shared.lost_and_waiting(repo, label, Mono::now())
    }
    fn unsaid(&mut self, repo: &str, label: &str, error: &str) -> bool {
        self.shared.unsaid(repo, label, error)
    }
    fn sweep(&mut self, cfg: &Config, queues: &BTreeMap<String, Queue>, closing: &str) {
        sweep(cfg, self.token, queues, closing);
    }
    fn sweep_repo(&mut self, cfg: &Config, repo: &str) {
        sweep_in(cfg, self.token, repo, &[], repo);
    }
    fn commands(&mut self, cfg: &Config, write: bool) -> Vec<String> {
        let listed: Vec<String> = cfg.repo.iter().map(|r| r.name.clone()).collect();
        let token = self.token;
        let commands = &mut self.commands;
        guard("comment commands", || commands.pass(&cfg.queue, &cfg.owners, &listed, token, &cfg.state_dir, write, &stamp(now()), &stamp(now().saturating_sub(86400))))
    }
}

/// A queue closed: remove what earlier runs left of the queue's branches in its repository (a
/// probe branch, a queue lost in a crash before `open.json` named it), keeping the branches of
/// every queue of that repository still open (`gh::land_io::leftovers`).
fn sweep(cfg: &Config, token: &str, queues: &BTreeMap<String, Queue>, closing: &str) {
    let Some(q) = queues.get(closing) else { return };
    let keep: Vec<String> = queues.iter().filter(|(k, o)| k.as_str() != closing && o.repo.name.eq_ignore_ascii_case(&q.repo.name)).filter_map(|(_, o)| o.repo.base.clone()).collect();
    sweep_in(cfg, token, &q.repo.name, &keep, &q.name);
}

/// Remove the queue branches in `repo` that belong to no queue of `keep`; `who` names the queue or repository in what is said.
fn sweep_in(cfg: &Config, token: &str, repo: &str, keep: &[String], who: &str) {
    match gh::land_io::sweep(repo, &cfg.queue.branch_prefix, keep, token) {
        Ok(gone) if !gone.is_empty() => say(&format!("{who}: removed branches an earlier run left: {}", gone.join(", "))),
        Ok(_) => {}
        Err(e) => say(&format!("{who}: leftover queue branches could not be listed or removed: {e}")),
    }
}

/// Open the queue of every repository found in this pass that has none yet, and return the keys of those found
/// (the queues that stay open: `close_queues` closes the rest).
fn open_found(repos: &[Repo], queues: &mut BTreeMap<String, Queue>, twins: &mut BTreeMap<String, String>, world: &mut dyn World, cfg: &Config, write: bool) -> Vec<String> {
            let mut live: Vec<String> = Vec::new();
            for r in repos {
                let key = key(r);
                if !queues.contains_key(&key) {
                    // A repository that could not be reached for hours is asked about again every
                    // 5 minutes, not opened at every pass.
                    if world.lost_and_waiting(&r.name, &cfg.queue.label) {
                        continue;
                    }
                    // One that was refused as a twin is not opened again until the queue it is a twin of is gone.
                    if twins.get(&key).is_some_and(|other| queues.contains_key(other)) {
                        continue;
                    }
                    match world.open(&cfg, r, write) {
                        Ok(q) => match twin(&queues, &key, &q) {
                            Some(why) => {
                                say(&why);
                                twins.insert(key.clone(), queues.iter().find(|(_, o)| o.name.to_lowercase() == q.name.to_lowercase()).map(|(k, _)| k.clone()).unwrap_or_default());
                                continue;
                            }
                            None => {
                                queues.insert(key.clone(), q);
                            }
                        },
                        Err(e) => {
                            if world.unsaid(&r.name, &cfg.queue.label, &e) {
                                say(&format!("{}: {e}", r.name));
                            }
                        }
                    }
                }
                live.push(key);
            }
    live
}

/// Write the list of open queues when it is not what was written last (`open.json`): what a restart
/// opens again, and so closes and clears of branches. It is written as soon as a queue has been opened,
/// before the queue builds anything, so a crash cannot leave branches no list names.
fn save_open(queues: &BTreeMap<String, Queue>, listed: &mut Vec<Repo>, listed_err: &mut String, keep: &dyn Keep, state_dir: &str, write: bool) {
    // A repository listed without a base is opened on every start anyway, under its own key.
    let open: Vec<Repo> = queues.iter().filter(|(k, _)| !k.ends_with('@')).map(|(_, q)| q.repo.clone()).collect();
    if write && open != *listed {
        match keep.open_list(state_dir, &open) {
            Ok(()) => {
                *listed = open;
                listed_err.clear();
            }
            Err(e) if e != *listed_err => {
                say(&format!("the list of open queues could not be written; after a restart their branches may stay: {e}"));
                *listed_err = e;
            }
            Err(_) => {}
        }
    }
}

/// One pass after another until `rest` (what is done between two passes: wait for the seconds it is
/// given, then say whether to go on) says to stop. Everything it keeps on this machine goes through
/// `keep`, which is `Look` for a dry run.
fn run_loop(live: &Live, world: &mut dyn World, write: bool, room: Option<Room>, rest: &mut dyn FnMut(&Config, u64) -> bool) {
    let keep = keeper(write);
    let (mut cfg, mut generation, honours_enabled) = live.take();
    let mut queues: BTreeMap<String, Queue> = BTreeMap::new();
    // The entries refused as the twin of a queue that is open, and which.
    let mut twins: BTreeMap<String, String> = BTreeMap::new();
    let mut turn = 0usize;
    let (mut last_err, mut said_wait) = (String::new(), None::<String>);
    let mut listed: Vec<Repo> = Vec::new();
    let mut listed_err = String::new();
    let mut known = crate::sweep::Known::default();
    // Nothing is opened, and nothing said, until the queue is switched on (inside the supervisor
    // it may be switched off when it starts, and on by a reloaded config).
    let (mut started, mut off_said) = (false, false);
    // The config the record of the last good one was written for.
    let mut recorded: Option<(String, Vec<String>, String)> = None;
    loop {
        // What the supervisor handed over since the last pass is what this pass works with.
        let (now_cfg, now_generation, _) = live.take();
        if now_generation != generation {
            say(&format!("config reloaded: the queue works with it from this pass (batch_max={} poll_secs={} freezes={} schedules={})", now_cfg.queue.batch_max, now_cfg.queue.poll_secs, now_cfg.queue.freeze.len(), now_cfg.queue.schedule.len()));
            reopen(&mut queues, &now_cfg, world, write);
            cfg = now_cfg;
            generation = now_generation;
        }
        let mut lim = limits(&cfg);
        if honours_enabled && !cfg.queue.enabled {
            if started && !off_said {
                say("the merge queue is switched off in the config (`[queue] enabled = false`): nothing is tested or landed until it is switched on");
            }
            off_said = true;
            if !rest(&cfg, cfg.queue.poll_secs) {
                break;
            }
            continue;
        }
        if off_said && started {
            say("the merge queue is switched on in the config: going on");
        }
        off_said = false;
        if !started {
            started = true;
            say(&format!("merge-queue {} owners={:?} repos={} label={} batch_max={} mode={}", env!("CARGO_PKG_VERSION"), cfg.owners, cfg.repo.len(), cfg.queue.label, cfg.queue.batch_max, if write { "write" } else { "dry-run" }));
            // Only a queue that writes has events to send (a dry run writes no log).
            if write {
                notify::start(&cfg.queue, say);
                metrics::start(&cfg.queue.dogstatsd, &cfg.state_dir, say);
            }
            // A dry run creates nothing, so it has nothing to find again and writes no list.
            if write {
                listed = load_open(&cfg.state_dir, keep).unwrap_or_else(|e| {
                    say(&e);
                    Vec::new()
                });
            }
            for r in &listed {
                match world.open(&cfg, r, write) {
                    Ok(q) => match twin(&queues, &key(r), &q) {
                        Some(why) => say(&why),
                        None => {
                            queues.insert(key(r), q);
                        }
                    },
                    Err(e) => {
                        if world.unsaid(&r.name, &cfg.queue.label, &e) {
                            say(&format!("{}: {e}", r.name));
                        }
                    }
                }
            }
        }
        record_last_good(&cfg, keep, &mut recorded);
        world.begin_pass();
        pass::begin_pass(&mut queues);
        // Commands first: a push that voids a queue command takes the label off there, and the queues
        // then step without that pull request (a step before it would test or land on a void command).
        for l in world.commands(&cfg, write) {
            say(&format!("commands: {l}"));
        }
        // A rate limit holds the whole pass: nothing is asked, nothing is done, until it ends.
        let mut waiting = world.waiting();
        if waiting.is_none() {
            let open_repos: Vec<String> = queues.values().map(|q| q.repo.name.clone()).collect();
            let found = world.wanted(&cfg, &open_repos);
            for note in world.notes() {
                say(&note);
            }
            let problem = found.problems.join("; ");
            if problem != last_err && !problem.is_empty() {
                say(&format!("looking for labelled pull requests: {problem}"));
            }
            last_err = problem;
            // The limit may have been hit by the search or a listing itself.
            waiting = world.waiting();
            if waiting.is_none() {
                let live = open_found(&found.repos, &mut queues, &mut twins, world, &cfg, write);
                // Before any queue builds a branch: the list a restart finds the leftovers by.
                save_open(&queues, &mut listed, &mut listed_err, keep, &cfg.state_dir, write);
                // A queue is closed only when its repository was read without error in this pass and
                // has nothing for it: a read that failed or was cut says nothing about what is there.
                close_queues(&mut queues, &live, &found.settled, write, world, &cfg);
                if write {
                    sweep_idle(&mut known, &queues, &cfg, world);
                }
                // The runners the pool has free are read once and handed out in turn, so two queues do not
                // both count the same free runner; the queue that goes first changes from pass to pass.
                let mut free = room.as_ref().map(|r| r());
                for k in rotated(queues.keys().cloned().collect(), turn) {
                    let Some(q) = queues.get_mut(&k) else { continue };
                    lim.plan.pool_free = free;
                    let before = q.state.in_flight();
                    // One queue failing must not stop the others (a panic is counted and shown in status.json).
                    run_tick(q, &lim, keep);
                    free = runners_left(free, before, q.state.in_flight());
                }
            }
        }
        if let Some(line) = wait_line(waiting.as_ref(), &mut said_wait) {
            say(&line);
        }
        turn = turn.wrapping_add(1);
        save_open(&queues, &mut listed, &mut listed_err, keep, &cfg.state_dir, write);
        let error = waiting.as_ref().map(|w| w.why.clone()).unwrap_or_else(|| last_err.clone());
        let report = serde_json::json!({"ts": now(), "write": write, "error": error, "waiting": waiting.as_ref().map(|w| serde_json::json!({"until": now() + w.secs_left(Mono::now()), "why": w.why})), "config": {"signature": settings_signature(&cfg.queue), "freezes": cfg.queue.freeze.len(), "schedules": cfg.queue.schedule.len()}, "queues": queues.values().map(queue_report).collect::<Vec<_>>()});
        keep.status(&cfg.state_dir, &report);
        // While it waits it still looks up every minute at most, so `doctor` sees a queue that is alive.
        let poll = cfg.queue.poll_secs;
        let nap = waiting.map(|w| w.secs_left(Mono::now()).clamp(poll, poll.max(60))).unwrap_or(poll);
        if !rest(&cfg, nap) {
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::Mutex;

    #[test]
    fn a_wait_is_said_once_when_it_begins_and_once_when_it_is_over() {
        use gh::limit::Wait;
        let (mut said, w) = (None, |why: &str| Wait { until: Mono(10), why: why.into() });
        assert_eq!(wait_line(None, &mut said), None);
        assert_eq!(wait_line(Some(&w("limited")), &mut said).as_deref(), Some("limited"));
        for _ in 0..5 {
            assert_eq!(wait_line(Some(&w("limited")), &mut said), None, "said once, not every pass");
        }
        assert_eq!(wait_line(Some(&w("limited more")), &mut said).as_deref(), Some("limited more"));
        assert!(wait_line(None, &mut said).unwrap().contains("over"));
        assert_eq!(wait_line(None, &mut said), None);
    }

    fn config(dir: &str, queue: &str) -> Config {
        parse(&format!("state_dir = {dir:?}\nowners = [\"o\"]\n[queue]\n{queue}")).unwrap()
    }

    #[test]
    fn a_config_handed_over_is_taken_at_the_next_pass_and_a_refused_one_keeps_the_old() {
        let live = Live::supervised(config("s", ""));
        let (c, g, honours) = live.take();
        assert_eq!((c.queue.batch_max, g, honours), (4, 0, true));
        assert!(!live.pending());
        // A reload that changes a key and adds a freeze: the loop has not taken it yet.
        let new = config("s", "batch_max = 9\npoll_secs = 5\n[[queue.freeze]]\nreason = \"audit\"\n");
        assert_eq!(live.offer(new.clone()), Ok(true));
        assert!(live.pending() && live.running().queue.batch_max == 4, "the loop still runs with what it took");
        let (c, g, _) = live.take();
        assert_eq!((c.queue.batch_max, c.queue.freeze.len(), g), (9, 1, 1));
        assert!(!live.pending() && live.running().queue.poll_secs == 5, "what runs is what was taken");
        // The same config again is no news; a config that does not pass the check, or moves the state, is refused.
        assert_eq!(live.offer(new.clone()), Ok(false));
        let mut bad = new.clone();
        bad.queue.batch_max = 0;
        assert!(live.offer(bad).is_err() && live.refused().unwrap().contains("batch_max"));
        assert_eq!(live.running().queue.batch_max, 9);
        let mut worse = new.clone();
        worse.queue.freeze[0].starts = Some("whenever".into());
        assert!(live.offer(worse).unwrap_err().contains("queue.freeze #1.starts"));
        let mut moved = new.clone();
        moved.state_dir = "elsewhere".into();
        assert!(live.offer(moved).unwrap_err().contains("state_dir"));
        assert!(live.take().1 == 1, "none of them reached the loop");
        let mut ok = new;
        ok.queue.enabled = true;
        assert_eq!(live.offer(ok), Ok(true));
        assert!(live.refused().is_none(), "a good config clears the refusal");
        assert!(!Live::new(config("s", "")).take().2, "a loop that is not supervised ignores `enabled`");
    }

    #[test]
    fn a_reloaded_config_reaches_every_open_queue_and_each_keeps_its_state() {
        let dir = std::env::temp_dir().join(format!("mq-live-{}", std::process::id())).to_string_lossy().into_owned();
        let _ = std::fs::remove_dir_all(&dir);
        let repo = Repo { name: "o/r".into(), base: Some("main".into()) };
        let mut queues = BTreeMap::new();
        let mut q = open(&config(&dir, ""), &repo, "token", false, &None, &gh::labelled::Shared::default()).unwrap();
        q.state.yielded.insert(7);
        q.last = "idle".into();
        assert!(q.hub.rules().unwrap().freezes.is_empty());
        queues.insert(key(&repo), q);
        reopen(&mut queues, &config(&dir, "[[queue.freeze]]\nreason = \"audit\"\n[[queue.schedule]]\ndays = \"Mon-Fri\"\n"), &mut Github { token: "token", held: None, shared: gh::labelled::Shared::default(), commands: Default::default(), scout: None, roots: gh::label_io::Roots::new("token") }, false);
        let q = queues.get_mut(&key(&repo)).unwrap();
        assert!(q.state.yielded.contains(&7) && q.last == "idle", "its state carried over");
        let rules = q.hub.rules().unwrap();
        assert_eq!((rules.freezes.len(), rules.schedules.len()), (1, 1), "it reads the reloaded freezes and schedules at its next step");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A hub with a script of its own, for tests of the loop: what it is asked to do is recorded
    /// where the test can read it after the loop has gone out of reach.
    struct Wired {
        prs: Vec<crate::core::Pr>,
        source: holds::Source,
        trace: Arc<Mutex<Vec<String>>>,
        write: bool,
        going: bool,
        /// Whether the repository counts as lost, and every list the queue told as in flight.
        lost: Arc<AtomicBool>,
        told: Arc<Mutex<Vec<Vec<u64>>>>,
        /// Where `open.json` is, and whether it was there at each `build`.
        open_list: String,
        listed_at_build: Arc<Mutex<Vec<bool>>>,
    }
    impl Wired {
        fn record(&self, what: &str) {
            self.trace.lock().unwrap().push(what.to_string());
        }
    }
    impl Hub for Wired {
        fn ready(&mut self) -> Result<Vec<crate::core::Pr>, String> {
            Ok(self.prs.clone())
        }
        fn checks(&mut self, _: &str) -> Result<crate::core::Verdict, String> {
            Ok(crate::core::Verdict::Green)
        }
        fn runs(&mut self, _: &str) -> Result<crate::core::Verdict, String> {
            Ok(crate::core::Verdict::Green)
        }
        fn going(&mut self, _: &str) -> Result<bool, String> {
            Ok(self.going)
        }
        fn base_sha(&mut self) -> Result<String, String> {
            Ok("b".into())
        }
        fn tree(&mut self, sha: &str) -> Result<String, String> {
            Ok(format!("tree-{sha}"))
        }
        fn build(&mut self, _: &str, prs: &[crate::core::Pr]) -> Result<(String, Vec<u64>), String> {
            self.record("build");
            self.listed_at_build.lock().unwrap().push(std::path::Path::new(&self.open_list).exists());
            Ok(("tip".into(), prs.iter().map(|p| p.number).collect()))
        }
        fn start_test(&mut self, _: &str, _: usize) -> Result<(), String> {
            self.record("test");
            Ok(())
        }
        fn fast_forward(&mut self, _: &str, _: crate::core::MoveToken) -> Result<bool, String> {
            self.record("land");
            Ok(true)
        }
        fn writes(&self) -> bool {
            self.write
        }
        fn eject(&mut self, _: u64, _: &str) -> Result<(), String> {
            self.record("eject");
            Ok(())
        }
        fn retry(&mut self, _: &str) -> Result<bool, String> {
            Ok(false)
        }
        fn call_off(&mut self, _: &str) -> Result<(), String> {
            self.record("call_off");
            Ok(())
        }
        fn rules(&mut self) -> Result<crate::core::Rules, String> {
            self.source.rules()
        }
        fn base_branch(&self) -> String {
            "main".into()
        }
        fn queue_label(&self) -> String {
            "ready-to-merge".into()
        }
        fn fresh(&mut self, numbers: &[u64]) -> Result<Vec<crate::core::Labelled>, String> {
            Ok(numbers.iter().map(|n| crate::core::Labelled { number: *n, head: format!("h{n}"), base: "main".into(), labels: vec!["ready-to-merge".into()], ..Default::default() }).collect())
        }
        fn repo_lost(&mut self) -> bool {
            self.lost.load(Ordering::SeqCst)
        }
        fn in_flight(&mut self, numbers: &[u64]) {
            self.told.lock().unwrap().push(numbers.to_vec());
        }
    }

    /// A world of one repository and no GitHub: what its queues are asked is in `trace`.
    #[derive(Default)]
    struct Stand {
        trace: Arc<Mutex<Vec<String>>>,
        prs: Vec<u64>,
        going: bool,
        /// Gives each queue an event log it would write if it were let to, though a dry run is not.
        log: bool,
        /// Whether the repository counts as lost; whether a lost one is not due to be asked about
        /// again; how many queues were opened; what the queues told as in flight.
        lost: Arc<AtomicBool>,
        waiting: Arc<AtomicBool>,
        opened: Arc<AtomicUsize>,
        told: Arc<Mutex<Vec<Vec<u64>>>>,
        /// Whether the list of open queues was on disk each time a queue built.
        listed_at_build: Arc<Mutex<Vec<bool>>>,
        /// How many things the queues had been asked when the commands were served, per pass.
        asked_at_commands: Arc<Mutex<Vec<usize>>>,
        /// No pull request carries the label anywhere: no queue is opened. The repositories swept on schedule.
        idle: bool,
        swept: Arc<Mutex<Vec<String>>>,
    }
    impl World for Stand {
        fn sweep_repo(&mut self, _: &Config, repo: &str) {
            self.swept.lock().unwrap().push(repo.to_string());
        }
        fn commands(&mut self, _: &Config, _: bool) -> Vec<String> {
            let asked = self.trace.lock().unwrap().len();
            self.asked_at_commands.lock().unwrap().push(asked);
            Vec::new()
        }
        fn open(&mut self, cfg: &Config, r: &Repo, write: bool) -> Result<Queue, String> {
            let base = r.base.clone().unwrap_or_default();
            let source = holds::Source::new(&cfg.queue, &cfg.state_dir, &r.name, &base);
            self.opened.fetch_add(1, Ordering::SeqCst);
            let hub = Wired { prs: self.prs.iter().map(|n| crate::core::Pr { number: *n, head_sha: format!("h{n}") }).collect(), source, trace: self.trace.clone(), write, going: self.going, lost: self.lost.clone(), told: self.told.clone(), open_list: format!("{}/open.json", cfg.state_dir), listed_at_build: self.listed_at_build.clone() };
            let path = state_path(&cfg.state_dir, &r.name, &base);
            let log = self.log.then(|| (format!("{}/events-o_r.jsonl", cfg.state_dir), events::Track::default()));
            Ok(Queue { name: format!("{}@{base}", r.name), repo: r.clone(), hub: Box::new(hub), state: load_state(&path, write, &mut |_| {})?, path, last: String::new(), tidy_err: String::new(), log, log_err: String::new(), surf: None, conflicts: None, lands: None, auto: None, panics: Default::default(), saved_at: 0 })
        }
        fn wanted(&mut self, cfg: &Config, _open: &[String]) -> Wanted {
            if self.idle {
                return Wanted { repos: Vec::new(), settled: HashSet::new(), problems: Vec::new() };
            }
            Wanted { repos: cfg.repo.clone(), settled: cfg.repo.iter().map(|r| r.name.to_lowercase()).collect(), problems: Vec::new() }
        }
        fn lost_and_waiting(&mut self, _: &str, _: &str) -> bool {
            self.waiting.load(Ordering::SeqCst)
        }
    }

    fn one_repo(dir: &str, queue: &str) -> Config {
        parse(&format!("state_dir = {dir:?}\n[[repo]]\nname = \"o/r\"\nbase = \"main\"\n[queue]\n{queue}")).unwrap()
    }

    #[test]
    fn a_config_handed_over_between_two_passes_changes_what_the_second_pass_does() {
        let trace = Arc::new(Mutex::new(Vec::new()));
        // A directory nobody has made: a loop that does not write finds nothing there and makes nothing.
        let dir = std::env::temp_dir().join(format!("mq-reload-{}", std::process::id())).to_string_lossy().replace('\\', "/");
        let live = Live::new(one_repo(&dir, ""));
        let mut world = Stand { trace: trace.clone(), prs: vec![1], going: false, log: false, ..Default::default() };
        let mut passes = 0;
        let seen = Arc::new(Mutex::new(Vec::new()));
        let (t2, s2, l2, d2) = (trace.clone(), seen.clone(), live.clone(), dir.clone());
        run_loop(&live, &mut world, false, None, &mut |_, _| {
            passes += 1;
            s2.lock().unwrap().push(t2.lock().unwrap().clone());
            match passes {
                // After the first pass (the test started): a freeze comes in with a reload.
                1 => assert_eq!(l2.offer(one_repo(&d2, "[[queue.freeze]]\nreason = \"release\"\n")), Ok(true)),
                // After the second: the freeze is taken out again.
                2 => assert_eq!(l2.offer(one_repo(&d2, "")), Ok(true)),
                _ => {}
            }
            passes < 3
        });
        assert!(!std::path::Path::new(&dir).exists(), "a dry run made the directory");
        let seen = seen.lock().unwrap();
        assert_eq!(seen[0], vec!["build", "test"], "the first pass starts the test");
        assert_eq!(seen[1], vec!["build", "test"], "the second pass works with the freeze that was handed over: the green batch is not landed");
        assert_eq!(seen[2], vec!["build", "test", "land"], "and with the freeze gone it lands");
    }

    #[test]
    fn the_commands_of_a_pass_are_served_before_the_queues_step() {
        // A push after a queue command voids it in the commands' part: a queue that stepped first
        // would test or land the pull request on the strength of a command that is already void.
        let trace = Arc::new(Mutex::new(Vec::new()));
        let asked = Arc::new(Mutex::new(Vec::new()));
        let dir = std::env::temp_dir().join(format!("mq-order-{}", std::process::id())).to_string_lossy().replace('\\', "/");
        let mut world = Stand { trace: trace.clone(), prs: vec![1], asked_at_commands: asked.clone(), ..Default::default() };
        run_loop(&Live::new(one_repo(&dir, "")), &mut world, false, None, &mut |_, _| false);
        assert!(!trace.lock().unwrap().is_empty(), "the queue stepped");
        assert_eq!(*asked.lock().unwrap(), vec![0], "the commands came first, before anything was built or tested");
    }

    /// Every file under `dir` with its bytes and its time of last change.
    fn snapshot(dir: &str) -> BTreeMap<String, (Vec<u8>, std::time::SystemTime)> {
        fn walk(d: &std::path::Path, root: &std::path::Path, out: &mut BTreeMap<String, (Vec<u8>, std::time::SystemTime)>) {
            for e in std::fs::read_dir(d).unwrap().flatten() {
                let p = e.path();
                if p.is_dir() {
                    walk(&p, root, out);
                } else {
                    let m = std::fs::metadata(&p).unwrap().modified().unwrap();
                    out.insert(p.strip_prefix(root).unwrap().to_string_lossy().replace('\\', "/"), (std::fs::read(&p).unwrap(), m));
                }
            }
        }
        let mut out = BTreeMap::new();
        walk(std::path::Path::new(dir), std::path::Path::new(dir), &mut out);
        out
    }

    /// A state directory as a running queue leaves it, every file dated long ago.
    fn lived_in(name: &str) -> String {
        let dir = std::env::temp_dir().join(format!("mq-{name}-{}", std::process::id())).to_string_lossy().replace('\\', "/");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(format!("{dir}/surface")).unwrap();
        let build = core::Build { base_sha: "b".into(), tip: "tip".into(), prs: vec![1], heads: vec!["h1".into()], started: 100, tree: "t".into(), tries: 0, ..Default::default() };
        let state = State { cur: Some(build), ..State::default() };
        let book = r#"{"pauses":[{"scope":{"repo":null,"base":null},"reason":"CI incident","since":100}],"freezes":[],"history":[]}"#;
        let files: Vec<(&str, String)> = vec![
            ("o_r@main.json", serde_json::to_string_pretty(&state).unwrap()),
            ("open.json", r#"[{"name":"o/r","base":"main"}]"#.into()),
            ("status.json", r#"{"ts":1,"queues":[]}"#.into()),
            ("surface/o_r@main.json", "{}".into()),
            ("events-o_r.jsonl", "".into()),
            // Damaged, with its copy intact: a queue that writes would restore it.
            ("holds.json", "{ not json".into()),
            ("holds.json.prev", book.replace("\"scope\":{\"repo\":null,\"base\":null},", "\"repo\":null,\"base\":null,")),
            ("last-good.json", r#"{"at":1,"owners":["o"],"signature":"x"}"#.into()),
        ];
        let old = SystemTime::now() - Duration::from_secs(7200);
        for (n, text) in files {
            std::fs::write(format!("{dir}/{n}"), text).unwrap();
            std::fs::File::options().write(true).open(format!("{dir}/{n}")).unwrap().set_modified(old).unwrap();
        }
        dir
    }

    #[test]
    fn a_listed_repository_with_no_queue_open_is_swept_on_schedule_and_not_at_every_pass() {
        let dir = std::env::temp_dir().join(format!("mq-sweeps-{}", std::process::id())).to_string_lossy().replace('\\', "/");
        let swept = Arc::new(Mutex::new(Vec::new()));
        let mut world = Stand { idle: true, swept: swept.clone(), ..Default::default() };
        let mut passes = 0;
        run_loop(&Live::new(one_repo(&dir, "")), &mut world, true, None, &mut |_, _| {
            passes += 1;
            passes < 4
        });
        assert_eq!(*swept.lock().unwrap(), vec!["o/r".to_string()], "once in four passes: the interval is an hour");
        let off = Arc::new(Mutex::new(Vec::new()));
        let mut world = Stand { idle: true, swept: off.clone(), ..Default::default() };
        run_loop(&Live::new(one_repo(&dir, "sweep_secs = 0\n")), &mut world, true, None, &mut |_, _| false);
        assert!(off.lock().unwrap().is_empty(), "0 switches it off");
        let dry = Arc::new(Mutex::new(Vec::new()));
        let mut world = Stand { idle: true, swept: dry.clone(), ..Default::default() };
        run_loop(&Live::new(one_repo(&dir, "")), &mut world, false, None, &mut |_, _| false);
        assert!(dry.lock().unwrap().is_empty(), "a dry run deletes nothing");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_dry_run_leaves_every_file_of_the_state_directory_as_it_was() {
        let dir = lived_in("dry");
        let before = snapshot(&dir);
        assert!(before.len() >= 8);
        let trace = Arc::new(Mutex::new(Vec::new()));
        let mut world = Stand { trace: trace.clone(), prs: vec![1, 2], going: true, log: true, ..Default::default() };
        let live = Live::new(one_repo(&dir, ""));
        let mut passes = 0;
        run_loop(&live, &mut world, false, None, &mut |_, _| {
            passes += 1;
            passes < 3
        });
        assert_eq!(snapshot(&dir), before, "a dry run changed a file, made one or removed one");
        assert!(!trace.lock().unwrap().iter().any(|t| t == "call_off" || t == "land" || t == "test"), "{:?}", trace.lock().unwrap());
        // The same run that writes changes them: the check can see a write.
        let mut world = Stand { trace, prs: vec![1, 2], going: true, log: true, ..Default::default() };
        run_loop(&Live::new(one_repo(&dir, "")), &mut world, true, None, &mut |_, _| false);
        let after = snapshot(&dir);
        assert_ne!(after, before);
        for f in ["status.json", "last-good.json"] {
            assert_ne!(after[f], before[f], "{f}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_dry_run_makes_no_file_in_a_directory_that_has_none() {
        let dir = std::env::temp_dir().join(format!("mq-empty-{}", std::process::id())).to_string_lossy().replace('\\', "/");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut world = Stand { trace: Arc::new(Mutex::new(Vec::new())), prs: vec![1], going: false, log: true, ..Default::default() };
        run_loop(&Live::new(one_repo(&dir, "")), &mut world, false, None, &mut |_, _| false);
        assert!(snapshot(&dir).is_empty(), "{:?}", snapshot(&dir).keys().collect::<Vec<_>>());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_loop_records_the_config_file_and_the_accounts_it_runs_with_where_a_command_finds_them() {
        let dir = std::env::temp_dir().join(format!("mq-record-{}", std::process::id())).to_string_lossy().replace('\\', "/");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut cfg = one_repo(&dir, "");
        cfg.owners = vec!["acme".into()];
        cfg.file = keep::absolute(&format!("{dir}/pool/ci-pool.toml"));
        let mut world = Stand { trace: Arc::new(Mutex::new(Vec::new())), prs: vec![1], going: false, log: false, ..Default::default() };
        run_loop(&Live::new(cfg.clone()), &mut world, true, None, &mut |_, _| false);
        let rec = keep::read_last_good(&dir).expect("the record is there");
        assert_eq!((rec.config.as_str(), rec.owners.clone()), (cfg.file.as_str(), vec!["acme".to_string()]));
        assert!(keep::same_file(&rec.config, &format!("{dir}/pool/../pool/ci-pool.toml")) && !keep::same_file(&rec.config, &format!("{dir}/other/ci-pool.toml")), "the same file by another way of writing it, and not another");
        assert!(!keep::same_file("", ""), "a name that is blank is no file");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_queue_of_a_lost_repository_is_closed_with_its_saved_state_kept_aside_and_a_dry_run_moves_nothing() {
        let dir = std::env::temp_dir().join(format!("merge-queue-lost-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("o_r@main.json").to_str().unwrap().replace('\\', "/");
        let mut q = Stand::default().open(&one_repo(dir.to_str().unwrap(), ""), &Repo { name: "o/r".into(), base: Some("main".into()) }, false).unwrap();
        q.path = path.clone();
        std::fs::write(&path, "{}").unwrap();
        close_lost(&q, false);
        assert!(std::path::Path::new(&path).exists(), "a dry run moves nothing");
        close_lost(&q, true);
        assert!(!std::path::Path::new(&path).exists() && std::path::Path::new(&format!("{path}.lost")).exists());
        // Nothing to move is not an error.
        close_lost(&q, true);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_loop_closes_the_queue_of_a_lost_repository_before_it_steps_and_opens_it_again_only_when_it_is_asked_about() {
        let dir = std::env::temp_dir().join(format!("mq-lostloop-{}", std::process::id())).to_string_lossy().replace('\\', "/");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let build = core::Build { base_sha: "b".into(), tip: "tip".into(), prs: vec![1], heads: vec!["h1".into()], started: 100, tree: "t".into(), tries: 0, ..Default::default() };
        std::fs::write(format!("{dir}/o_r@main.json"), serde_json::to_string_pretty(&State { cur: Some(build), ..State::default() }).unwrap()).unwrap();
        std::fs::write(format!("{dir}/open.json"), r#"[{"name":"o/r","base":"main"}]"#).unwrap();
        let (lost, waiting, opened) = (Arc::new(AtomicBool::new(true)), Arc::new(AtomicBool::new(false)), Arc::new(AtomicUsize::new(0)));
        let trace = Arc::new(Mutex::new(Vec::new()));
        let mut world = Stand { trace: trace.clone(), prs: vec![1, 2], going: true, lost: lost.clone(), waiting: waiting.clone(), opened: opened.clone(), ..Default::default() };
        let mut passes = 0;
        let at = |f: &str| std::path::Path::new(&format!("{dir}/{f}")).exists();
        run_loop(&Live::new(one_repo(&dir, "")), &mut world, true, None, &mut |_, _| {
            passes += 1;
            match passes {
                1 => {
                    // The queue opened from its saved state, found its repository lost and was closed
                    // before it stepped: nothing was done on GitHub, its state is kept aside, and the list
                    // of open queues no longer has it.
                    assert_eq!(opened.load(Ordering::SeqCst), 1);
                    assert!(!at("o_r@main.json") && at("o_r@main.json.lost"), "the saved state is kept aside");
                    assert!(trace.lock().unwrap().is_empty(), "no step: {:?}", trace.lock().unwrap());
                    assert_eq!(std::fs::read_to_string(format!("{dir}/open.json")).unwrap(), "[]");
                    // Not due to be asked about again: the next pass does not open it.
                    waiting.store(true, Ordering::SeqCst);
                }
                2 => {
                    assert_eq!(opened.load(Ordering::SeqCst), 1, "not opened again at every pass");
                    // Due, and the repository is there again: it opens from nothing and works.
                    waiting.store(false, Ordering::SeqCst);
                    lost.store(false, Ordering::SeqCst);
                }
                _ => {}
            }
            passes < 3
        });
        assert_eq!(opened.load(Ordering::SeqCst), 2);
        assert_eq!(*trace.lock().unwrap(), vec!["build", "test"], "what the closed queue held is not resumed: the pull requests are tested as new");
        assert!(std::path::Path::new(&format!("{dir}/o_r@main.json.lost")).exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_list_of_open_queues_is_on_disk_before_a_new_queue_builds_a_branch() {
        // A crash between the first branch and the list would leave branches no restart looks for.
        let dir = std::env::temp_dir().join(format!("mq-listed-{}", std::process::id())).to_string_lossy().replace('\\', "/");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut world = Stand { trace: Arc::new(Mutex::new(Vec::new())), prs: vec![1], ..Default::default() };
        let listed = world.listed_at_build.clone();
        run_loop(&Live::new(one_repo(&dir, "")), &mut world, true, None, &mut |_, _| false);
        assert_eq!(*listed.lock().unwrap(), vec![true], "the queue built, and the list already named it");
        assert_eq!(std::fs::read_to_string(format!("{dir}/open.json")).unwrap(), r#"[{"name":"o/r","base":"main"}]"#);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A world whose repository cannot be opened: what it is asked about saying so is in `asked`.
    struct Refuses {
        asked: Arc<Mutex<Vec<String>>>,
        new: bool,
    }
    impl World for Refuses {
        fn open(&mut self, _: &Config, _: &Repo, _: bool) -> Result<Queue, String> {
            Err("asking for its default branch: 502".into())
        }
        fn wanted(&mut self, cfg: &Config, _: &[String]) -> Wanted {
            Wanted { repos: cfg.repo.clone(), settled: HashSet::new(), problems: Vec::new() }
        }
        fn unsaid(&mut self, repo: &str, label: &str, error: &str) -> bool {
            self.asked.lock().unwrap().push(format!("{repo}|{label}|{error}"));
            std::mem::replace(&mut self.new, false)
        }
    }

    #[test]
    fn a_repository_that_cannot_be_opened_is_tried_at_every_pass_and_said_only_when_the_world_says_it_is_new() {
        let asked = Arc::new(Mutex::new(Vec::new()));
        let mut world = Refuses { asked: asked.clone(), new: true };
        let dir = std::env::temp_dir().join(format!("mq-refuses-{}", std::process::id())).to_string_lossy().replace('\\', "/");
        let mut passes = 0;
        run_loop(&Live::new(one_repo(&dir, "")), &mut world, false, None, &mut |_, _| {
            passes += 1;
            passes < 3
        });
        // Asked before each saying, with the repository, the queue's label and the error as they are; the
        // world answers true once (the first time), so the words are said once and not at every pass.
        assert_eq!(*asked.lock().unwrap(), vec!["o/r|ready-to-merge|asking for its default branch: 502".to_string(); 3]);
        assert!(!world.new);
    }

    #[test]
    fn a_batch_held_back_by_a_freeze_or_a_pause_is_still_in_flight_for_the_reader() {
        // A freeze: the batch is tested and green, and the landing is held back; it stays in the queue's
        // state, and the reader is told it is there at the end of every pass.
        let dir = std::env::temp_dir().join(format!("mq-flight-{}", std::process::id())).to_string_lossy().replace('\\', "/");
        let (told, trace) = (Arc::new(Mutex::new(Vec::new())), Arc::new(Mutex::new(Vec::new())));
        let mut world = Stand { trace: trace.clone(), prs: vec![1], going: false, told: told.clone(), ..Default::default() };
        let live = Live::new(one_repo(&dir, "[[queue.freeze]]\nreason = \"release\"\n"));
        let mut passes = 0;
        run_loop(&live, &mut world, false, None, &mut |_, _| {
            passes += 1;
            passes < 3
        });
        assert_eq!(*trace.lock().unwrap(), vec!["build", "test"], "tested, never landed");
        assert_eq!(*told.lock().unwrap(), vec![vec![1u64]; 3], "the held batch is in flight in each pass");
        // A pause, from the book the queue keeps: the batch it had is held and still told.
        let dir = lived_in("flight");
        let (told, trace) = (Arc::new(Mutex::new(Vec::new())), Arc::new(Mutex::new(Vec::new())));
        let mut world = Stand { trace: trace.clone(), prs: vec![1, 2], going: true, told: told.clone(), ..Default::default() };
        let mut passes = 0;
        run_loop(&Live::new(one_repo(&dir, "")), &mut world, false, None, &mut |_, _| {
            passes += 1;
            passes < 2
        });
        assert!(!trace.lock().unwrap().iter().any(|t| t == "land"), "{:?}", trace.lock().unwrap());
        assert_eq!(told.lock().unwrap().last(), Some(&vec![1u64]), "{:?}", told.lock().unwrap());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_loop_writes_no_file_except_through_keep() {
        for (name, src) in [("lib.rs", include_str!("lib.rs")), ("queue_loop.rs", include_str!("queue_loop.rs"))] {
            let src = src.replace("\r\n", "\n");
            let code = src.split("#[cfg(test)]\nmod tests {").next().unwrap();
            for needle in ["fs::write", "fs::rename", "create_dir", "remove_file", "remove_dir", "OpenOptions", "File::create", "fs::copy", "set_modified"] {
                assert!(!code.contains(needle), "{name} writes a file itself ({needle}): what the loop keeps goes through `keep::Keep`, whose `Look` is what a dry run is given");
            }
        }
    }
}
