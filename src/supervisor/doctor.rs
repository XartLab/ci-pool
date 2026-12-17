use super::*;

mod queue;
use queue::*;
use queue::queue_holds;
pub(super) use queue::queue_config_line;

/// The doctor's line for the drive the distro's image lives on: (level, what, fix). Below the
/// floor jobs in the distro are held, which is the same line the scheduler holds them at.
pub(super) fn distro_disk_line(dir: &str, image_mb: u64, free_mb: u64, floor_mb: u64, emergency_used_mb: u64) -> (&'static str, String, String) {
    let grow = emergency_used_mb.saturating_sub(image_mb);
    if free_mb < floor_mb {
        return ("FAIL", format!("disk: {dir} has {free_mb} MB free, below the {floor_mb} MB floor (the distro image is {image_mb} MB): jobs in the distro are held"), "the pool removes what idle slots keep and compacts the image only when it can safely stop the distro, including a check for earlier jobs and other commands. If space stays short, free space on that drive or move the distro's image to a bigger one".into());
    }
    if free_mb < grow + 10_000 {
        return ("WARN", format!("disk: {dir} has {free_mb} MB free; the distro image ({image_mb} MB) may grow by {grow} MB before cleanup is forced"), "free space on that drive or lower gc.max_used_mb / gc.emergency_used_mb".into());
    }
    ("PASS", format!("disk: {dir} has {free_mb} MB free, the distro image is {image_mb} MB"), String::new())
}

/// `ci-pool doctor [--config FILE]`: walk the whole chain and say how to fix what is broken.
pub fn doctor(a: &crate::cli::Conf, needs: crate::config::Needs) -> i32 {
    let path = a.path(needs);
    doctor_checks(&path, &mut |c| println!("{}", c.line()))
}

/// One finding of `doctor`: `level` is PASS, WARN or FAIL, and `fix` says what to do about it.
#[derive(serde::Serialize, Clone, Debug, PartialEq)]
pub struct Check {
    pub level: String,
    pub what: String,
    pub fix: String,
}

impl Check {
    pub fn line(&self) -> String {
        format!("{} {}{}", self.level, self.what, if self.level == "PASS" || self.fix.is_empty() { String::new() } else { format!(" | {}", self.fix) })
    }
}

/// What the checks read: the config as the pool would load it, and where it came from.
struct Env<'a> {
    cfg: &'a Config,
    path: &'a str,
}

/// Reports one finding: level (PASS, WARN or FAIL), what, and how to fix it.
type Say<'a> = dyn FnMut(&str, String, &str) + 'a;

/// The files of the state directory the start reads, other than the test history (that has its
/// own lines): one that cannot be read or does not parse is replaced by its default at start.
fn state_files(env: &Env, say: &mut Say) {
    let problems = statefiles::problems(&env.cfg.state_dir, now());
    if problems.is_empty() {
        say("PASS", "state files the start reads (peaks, times, day, quarantine, served, carry, found, attention) read, or are not there yet".into(), "");
    }
    for (level, what, fix) in problems {
        say(level, what, &fix);
    }
}

/// What a setup that was killed, or a rerun that started a second home, leaves behind: a
/// marker that asks the supervisor to leave, a kept or partial download, an import that never
/// finished, a home on another drive, a distro restart that is still pending. (level, what, fix)
/// per finding; nothing when there are none. A `drain` or `stop` marker beside a live supervisor is
/// a drain in progress and is not a leftover.
/// How old a marker may be, with no job held, before the supervisor beside it is called stuck.
pub(super) const DRAIN_LIMIT_SECS: u64 = 900;
/// A restart of the distro that has waited this long needs a person.
pub(super) const PENDING_ATTENTION_SECS: u64 = 24 * 3600;
/// A `.part` file younger than this is a download that is still running.
pub(super) const PART_FRESH_SECS: u64 = 600;

pub(super) struct Leftovers {
    /// (name, its age in seconds when it is there) of the `drain` and `stop` markers.
    pub markers: Vec<(&'static str, Option<u64>)>,
    pub supervisor_alive: bool,
    /// Jobs the supervisor holds now, from `status.json` (None: not readable).
    pub jobs: Option<usize>,
    /// Files in the folder of the kept download: (path, size in MB, age in seconds).
    pub downloads: Vec<(String, u64, u64)>,
    /// The folders that hold an unfinished import.
    pub imports: Vec<String>,
    /// Homes on other drives with their signs.
    pub others: Vec<(String, Vec<&'static str>)>,
    /// The restart of the distro that waits for it to be idle: how long it has waited and why.
    pub pending: Option<(u64, String)>,
    pub distro: String,
}

/// Discovery that got partial results: the organizations the token is not authorized for.
pub(super) fn partial_finding(left_out: &[String]) -> Option<(&'static str, String, String)> {
    (!left_out.is_empty()).then(|| ("WARN", format!("discovery: GitHub left out organization(s) {} (single sign-on): what they have is not seen, so their repositories are not served", left_out.join(", ")), "authorize the token for them (github.com/settings/tokens, Configure SSO), then `ci-pool discover` shows them".to_string()))
}

fn waited_text(secs: u64) -> String {
    match secs {
        0..=119 => format!("{secs} s"),
        120..=7199 => format!("{} min", secs / 60),
        _ => format!("{} h {} min", secs / 3600, secs % 3600 / 60),
    }
}

pub(super) fn leftover_lines(l: &Leftovers) -> Vec<(&'static str, String, String)> {
    let mut out = Vec::new();
    for (name, age) in l.markers.iter().filter_map(|(n, a)| a.map(|a| (n, a))) {
        if !l.supervisor_alive {
            out.push(("WARN", format!("setup: the marker `{name}` is in the state folder and no supervisor is running: one that starts now would leave again"), format!("delete the file {name} in the state folder")));
        } else if *name == "drain" && l.jobs.is_some_and(|n| n > 0) {
            // A drain lasts as long as the longest job, which can be hours: not a fault while jobs run.
            out.push(("PASS", format!("draining: {} jobs still run, the supervisor leaves when they end", l.jobs.unwrap_or(0)), String::new()));
        } else if age > DRAIN_LIMIT_SECS {
            // The supervisor holds no job (or says nothing about them) and the marker is old: it is stuck.
            out.push(("WARN", format!("setup: the marker `{name}` has asked the supervisor to leave for {} and it is still running", waited_text(age)), "the supervisor holds no job and has not left: read its log (`ci-pool` shows its state); stop the service from an elevated prompt, then delete the marker file in the state folder".to_string()));
        }
    }
    for (file, mb, age) in &l.downloads {
        // A partial download younger than ten minutes is a download in progress.
        if file.ends_with(".part") && *age < PART_FRESH_SECS {
            continue;
        }
        if file.ends_with(".part") {
            out.push(("WARN", format!("setup: a partial download is left ({file}, {mb} MB): a download that was killed"), "delete that file; the next setup downloads again".to_string()));
        } else {
            out.push(("WARN", format!("setup: a downloaded root filesystem is kept ({file}, {mb} MB): a failed import leaves it so the next setup does not download again"), "after the distro is imported delete that folder; `ci-pool clean` lists it".to_string()));
        }
    }
    for dir in &l.imports {
        out.push(("WARN", format!("setup: an import of the distro did not finish: {dir} holds the marker of it"), "run setup again: it redoes the import, or, when the distro is registered, removes the stale marker".to_string()));
    }
    for (home, signs) in &l.others {
        out.push(("WARN", format!("setup: another ci-pool home is on this machine: {home} ({}); a rerun that did not find the first home starts a second one", signs.join(", ")), format!("if it is not wanted, remove the folder {home} (and `wsl --unregister` its distro); setup continues the home named in the service")));
    }
    if let Some((waited, why)) = &l.pending {
        let both = "no job of the pool runs in it and no session of someone else (a shell, a command of their own) does";
        if *waited > PENDING_ATTENTION_SECS {
            out.push(("WARN", format!("setup: a restart of the distro {} has waited more than a day ({}): {why}; the pool does it only when {both}, so something keeps it from being idle", l.distro, waited_text(*waited)), format!("end what runs in the distro (`ci-pool enter` shells, `wsl -d {0}` sessions), or restart it by hand: `wsl --terminate {0}` when no job runs", l.distro)));
        } else {
            out.push(("WARN", format!("setup: a restart of the distro {} is pending and has waited {}: {why}", l.distro, waited_text(*waited)), format!("the supervisor restarts it when {both}; to do it yourself, `wsl --terminate {}` when you can", l.distro)));
        }
    }
    out
}

/// Why a restart of the distro is still pending: the marker's reason and what the supervisor says it waits for (`status.json`).
pub(super) fn pending_reason(why: &str, status: Option<&serde_json::Value>) -> String {
    match status.and_then(|v| v["distro_pending_restart_wait"].as_str()).filter(|w| !w.is_empty()) {
        Some(w) => format!("{why} | the supervisor has not done it yet: {w}"),
        None => why.to_string(),
    }
}

/// The leftovers of `setup`, read from this install's own folders and from the other drives.
fn setup_leftovers(env: &Env, say: &mut Say) {
    let cfg = env.cfg;
    let present = |p: String| std::path::Path::new(&p).exists();
    let age = |p: String| std::fs::metadata(p).and_then(|m| m.modified()).ok().map(|t| t.elapsed().map(|e| e.as_secs()).unwrap_or(0));
    let markers: Vec<(&'static str, Option<u64>)> = ["drain", "stop"].iter().map(|n| (*n, age(cfg.marker_path(n)))).collect();
    let home = std::path::Path::new(env.path).parent().map(|p| p.to_string_lossy().replace('\\', "/")).unwrap_or_default();
    let downloads = std::fs::read_dir(format!("{home}/rootfs")).map(|d| d.flatten().map(|e| (e.path().display().to_string().replace('\\', "/"), e.metadata().map(|m| m.len() / 1_048_576).unwrap_or(0), age(e.path().display().to_string()).unwrap_or(u64::MAX))).collect()).unwrap_or_default();
    // The image folder the distro is really in (--distro-dir puts it anywhere), else where setup would put it.
    let image = crate::winsys::wsl_distros().into_iter().find(|d| d.0.eq_ignore_ascii_case(&cfg.wsl.distro)).map(|d| d.1.replace('\\', "/")).unwrap_or_else(|| format!("{home}/distro/{}", cfg.wsl.distro));
    let imports = if present(format!("{image}/.ci-pool-import-in-progress")) { vec![image] } else { vec![] };
    let mine = home.chars().next().map(|c| c.to_ascii_uppercase());
    let mut silent: Vec<String> = Vec::new();
    let others: Vec<(String, Vec<&'static str>)> = crate::winsys::fixed_drives()
        .into_iter()
        .filter(|l| Some(*l) != mine)
        .filter_map(|l| match crate::winsys::home_signs(l) {
            Ok(s) if !s.is_empty() => Some((format!("{l}:/ci-pool"), s)),
            Ok(_) => None,
            Err(e) => {
                silent.push(e);
                None
            }
        })
        .collect();
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    let status = std::fs::read_to_string(format!("{}/status.json", cfg.state_dir)).ok().and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok());
    let pending = wsl::restart_pending(cfg).map(|(since, why)| (now.saturating_sub(since), pending_reason(&why, status.as_ref())));
    let jobs = status.as_ref().and_then(|v| v.get("jobs").and_then(|j| j.as_array().map(|a| a.len())));
    let lines = leftover_lines(&Leftovers { markers, jobs, supervisor_alive: crate::winsys::supervisor_alive(&cfg.state_dir), downloads, imports, others, pending, distro: cfg.wsl.distro.clone() });
    if lines.is_empty() {
        say("PASS", "setup leaves nothing behind (no stop marker, no kept or partial download, no unfinished import, no pending restart of the distro, no second home)".into(), "");
    }
    for (level, what, fix) in lines {
        say(level, what, &fix);
    }
    for e in silent {
        say("WARN", format!("setup leftovers: {e}, so it was not searched for a second home of ci-pool"), "check the drive, then run `ci-pool doctor` again");
    }
}

/// What the log of the supervisor is: how big it is, and whether it is kept to the cap (`log.rs` moves it
/// aside while the program runs). A log far over the cap means the move does not happen. None: there is no log.
fn log_findings(state_dir: &str, rotate_bytes: u64, keep: u32) -> Option<(&'static str, String, String)> {
    let size = |p: String| std::fs::metadata(p).map(|m| m.len()).ok();
    let path = format!("{state_dir}/ci-pool.log");
    let log = size(path.clone())?;
    let older: u64 = (1..=keep + 4).filter_map(|n| size(format!("{path}.{n}"))).sum();
    let mb = |b: u64| b / (1 << 20);
    let cap = (u64::from(keep) + 1) * rotate_bytes;
    Some(if log > 2 * rotate_bytes {
        ("WARN", format!("log: ci-pool.log is {} MB, over its cap of {} MB: it is not moved aside while the pool runs", mb(log), mb(rotate_bytes)), "something holds it open and does not allow it to be renamed (a viewer, an editor, a backup): close that; the pool then empties it at its next line".to_string())
    } else if log + older > cap + rotate_bytes {
        ("WARN", format!("log: ci-pool.log and its older files hold {} MB, more than the {} MB they are kept to", mb(log + older), mb(cap)), format!("delete ci-pool.log.{} and the ones after it in {state_dir}", keep + 1))
    } else {
        ("PASS", format!("log: ci-pool.log is {} MB; it is moved aside at {} MB and {keep} older ones are kept (at most {} MB in all)", mb(log), mb(rotate_bytes), mb(cap)), String::new())
    })
}

/// The supervisor's log is kept to its cap.
fn log_size(env: &Env, say: &mut Say) {
    if let Some((level, what, fix)) = log_findings(&env.cfg.state_dir, crate::log::ROTATE_BYTES, crate::log::KEEP_FILES) {
        say(level, what, &fix);
    }
}

/// Where `[host] gh` points, and what that means: the pool runs that file and does not update it.
pub(super) fn gh_pin_line(gh: &str) -> Option<String> {
    let g = gh.trim();
    (!g.is_empty() && g != "gh").then(|| format!("gh: [host] gh points at {g}; the pool runs that file and does not update it (to take a newer gh, install it and run `ci-pool setup --gh <its full path>`)"))
}

/// One check of the doctor: reads the machine or GitHub, changes nothing, says what it finds.
type Part = fn(&Env, &mut Say);

/// The checks, in the order their lines are printed. A part adds a check by adding an entry.
fn checks() -> Vec<Part> {
    vec![attention_first, config_line, deprecated_keys, serving, test_results, state_files, log_size, guest_protocol, guest_report, github, github_reads, memory, distro_disk, windows_disk, runner_versions, windows_jobs, setup_leftovers, explain_model, queue_unread, queue_owed, queue_state_unread, queue_red_base, conflict_memory, merge_queue, protection_writes, queue_notify, queue_holds, scope_patterns, branch_protection, supervisor_status, faults, earlier_units, service_trigger, update_line]
}

/// The checks of `doctor`, each handed to `emit` when it is known. Returns 1 when one failed.
/// Reads the machine and GitHub; changes nothing.
pub fn doctor_checks(path: &str, emit: &mut dyn FnMut(&Check)) -> i32 {
    let gh = crate::config::gh_of(path);
    doctor_checks_with(path, &crate::attention::record_dir(), move || gh::token(&gh), emit)
}

/// `doctor_checks` with the token it asks GitHub with, and where the supervisor's record is, given.
fn doctor_checks_with(path: &str, record_dir: &std::path::Path, read_token: impl FnOnce() -> Result<String, String>, emit: &mut dyn FnMut(&Check)) -> i32 {
    let mut bad = 0;
    let mut say = |level: &str, what: String, fix: &str| {
        if level == "FAIL" {
            bad += 1;
        }
        emit(&Check { level: level.into(), what, fix: fix.into() });
    };
    // With a token the config includes what discovery finds; without one, what the file says.
    let found = read_token().map_err(|_| ()).and_then(|t| {
        let g = Gh::for_program(t, &crate::config::gh_of(path));
        let r = load_full(path, &g).map(|x| x.0).map_err(|e| say("WARN", format!("discovery: {e}"), "checking the config file alone"));
        if let Some((level, what, fix)) = partial_finding(&g.sso_partial()) {
            say(level, what, &fix);
        }
        r
    });
    let cfg = match found.or_else(|_| load_cfg(path)) {
        Ok(c) => c,
        Err(e) => {
            // The pool runs with the last config that loaded: what it says needs a person is still said first.
            let r = status::reading(path, record_dir);
            start_failure_first(record_dir, r.state_dir.as_deref(), &mut say);
            if let Some(dir) = &r.state_dir {
                attention_of(dir, &mut say);
            }
            say("FAIL", r.config_line().unwrap_or_else(|| format!("config: {e}")), "fix the file as the message says (the supervisor reads it again every minute); `ci-pool add` never writes one that does not load");
            if let Some(why) = r.unmatched {
                say("WARN", why, "");
            }
            return 1;
        }
    };
    let env = Env { cfg: &cfg, path };
    start_failure_first(record_dir, Some(&cfg.state_dir), &mut say);
    for check in checks() {
        check(&env, &mut say);
    }
    i32::from(bad > 0)
}

/// The last start that failed, while no supervisor has written a status since (`fatal.rs`): the first
/// line of everything, since nothing below it is being looked after.
fn start_failure_first(record_dir: &std::path::Path, state_dir: Option<&str>, say: &mut Say) {
    if let Some(line) = super::fatal::say_for(record_dir, state_dir) {
        say("FAIL", line, "`ci-pool run` in a terminal says it on the screen; the cause is the message above (a config that does not validate: `ci-pool config validate`; no token: `gh auth login`)");
    }
}

/// What needs a person now (`attention.json`): printed before everything else, each as a FAIL with
/// what to do. The same causes are not said again by the checks below.
fn attention_first(env: &Env, say: &mut Say) {
    attention_of(&env.cfg.state_dir, say);
}

/// The entries of `attention.json` in `state_dir`, as `doctor` says them.
fn attention_of(state_dir: &str, say: &mut Say) {
    let (entries, written) = crate::attention::load(state_dir);
    for e in &entries {
        say("FAIL", format!("needs a person: {}", crate::attention::what_of(e, now())), &e.fix);
    }
    if let Some(n) = crate::attention::stale_note(written, now()).filter(|_| !entries.is_empty()) {
        say("WARN", n, "start the supervisor with `ci-pool run`");
    }
}

/// The config that was read.
fn config_line(env: &Env, say: &mut Say) {
    let cfg = env.cfg;
    let path = env.path;
    say("PASS", format!("config {path}: owners {:?}; max_jobs={}, jobs may use {} MB together", cfg.owners, cfg.host.max_jobs, cfg.host.mem_budget_mb), "");
}

/// Keys of the config file that are deprecated: they work now, and each says what to write instead
/// and the earliest day it stops working.
fn deprecated_keys(env: &Env, say: &mut Say) {
    let Ok(text) = std::fs::read_to_string(env.path) else { return };
    for (what, fix) in deprecated_findings(crate::confcheck::retired::TABLE, env.path, &text) {
        say("WARN", what, &fix);
    }
}

fn deprecated_findings(table: &[crate::confcheck::retired::Retired], path: &str, text: &str) -> Vec<(String, String)> {
    crate::confcheck::retired::deprecations(table, text).into_iter().map(|w| (format!("config {path}: {}: {}", w.key, w.message), w.fix)).collect()
}

/// What is served.
fn serving(env: &Env, say: &mut Say) {
    let cfg = env.cfg;
    if cfg.repos.is_empty() && cfg.orgs.is_empty() {
        say("WARN", "nothing is served yet".into(), &format!("list accounts in owners, and write `runs-on: {}` in a workflow of a repository to serve", cfg.wsl.scale_set));
    } else {
        say("PASS", format!("serving organizations {:?} and repositories {:?} (public: {:?})", cfg.orgs, cfg.repos, cfg.public_repos), "");
    }
}

/// The test results the pool keeps: what the history and the quarantine need a person to look at.
fn test_results(env: &Env, say: &mut Say) {
    for (level, what, fix) in crate::flaky::doctor(&env.cfg.state_dir, &env.cfg.tests, now()) {
        say(&level, what, &fix);
    }
}

/// The guest binary answers, and speaks the supervisor's protocol.
fn guest_protocol(env: &Env, say: &mut Say) {
    let cfg = env.cfg;
    match wsl::guest_info(&cfg) {
        Ok(p) if p == wsl::PROTO => say("PASS", format!("guest binary in {} speaks protocol {p}", cfg.wsl.distro), ""),
        Ok(p) => say("FAIL", format!("guest protocol {p}, supervisor {}", wsl::PROTO), "run deploy/install.ps1 to rebuild the guest binary"),
        Err(e) => say("FAIL", format!("guest binary in {}: {e}", cfg.wsl.distro), "run deploy/provision.sh in the distro, then deploy/install.ps1"),
    }
}

/// What the guest finds wrong with itself.
fn guest_report(env: &Env, say: &mut Say) {
    match wsl::guest_check(env.cfg) {
        Err(e) => say("FAIL", format!("guest-check failed: {e}"), "check that the distro answers and run doctor again"),
        Ok(text) if text.trim().is_empty() => say("FAIL", "guest-check returned no checks".into(), "check the guest binary and run doctor again"),
        Ok(text) => {
            for l in text.lines().filter(|l| !l.trim().is_empty()) {
                let (level, rest) = l.split_once(' ').unwrap_or(("FAIL", l));
                let (what, fix) = rest.split_once(" | ").unwrap_or((rest, ""));
                say(level, format!("guest: {what}"), fix);
            }
        }
    }
}

/// The token, and a scale set for everything served.
fn github(env: &Env, say: &mut Say) {
    let cfg = env.cfg;
    if let Some(l) = gh_pin_line(&cfg.host.gh) {
        say("PASS", l, "");
    }
    match gh::token(&cfg.host.gh) {
        Err(e) if !cfg.host.gh.is_empty() => say("FAIL", format!("GitHub token: {e} (gh is [host] gh = {})", cfg.host.gh), "run: gh auth login, or fix [host] gh (setup --gh <full path of gh.exe>)"),
        Err(e) => say("FAIL", format!("GitHub token: {e}"), "run: gh auth login"),
        Ok(token) => {
            if cfg.host.discovery == "scaleset" {
                let mut scopes: Vec<&String> = cfg.repos.iter().chain(cfg.orgs.iter()).collect();
                scopes.dedup();
                for scope in scopes {
                    let c = scaleset::Client::new(scope, &token);
                    match c.service_host() {
                        Err(e) if crate::health::refused_org_registration(&e).is_some() => say("FAIL", format!("{scope}: cannot register runners: {e}"), crate::health::admin_org_fix(crate::health::gh_token_in_env())),
                        Err(e) => say("FAIL", format!("{scope}: cannot register runners: {e}"), "the token needs admin rights on it (scope repo, or admin:org for an organization)"),
                        Ok(_) => {
                            for def in sched::scale_sets(&cfg).iter().filter(|d| d.repo == *scope) {
                                match c.find_scale_set(cfg.wsl.runner_group, &def.name) {
                                    Ok(Some(s)) => say("PASS", format!("{scope}: scale set {} exists (id {})", s.name, s.id), ""),
                                    Ok(None) => say("WARN", format!("{scope}: scale set {} not created yet", def.name), "it is created when the supervisor starts"),
                                    Err(e) => say("FAIL", format!("{scope}: scale set {}: {e}", def.name), ""),
                                }
                            }
                        }
                    }
                }
            } else {
                say("WARN", "discovery is \"poll\"".into(), "set host.discovery = \"scaleset\" to have GitHub push jobs instead of listing runs every few seconds");
            }
        }
    }
}

/// Jobs fit in the VM.
fn memory(env: &Env, say: &mut Say) {
    let cfg = env.cfg;
    if let Some(host) = winsys::total_mem_mb() {
        let vm = crate::settings::vm_mem_here(host);
        if cfg.host.mem_budget_mb > vm * 9 / 10 {
            say("FAIL", format!("jobs may use {} MB together but the VM is allowed {vm} MB", cfg.host.mem_budget_mb), "lower host.mem_budget_mb (or remove it: it is then derived), or raise memory= in %USERPROFILE%\\.wslconfig");
        } else {
            say("PASS", format!("memory: host {host} MB, VM {vm} MB, jobs {} MB", cfg.host.mem_budget_mb), "");
        }
    }
}

/// The drive the distro's image lives on.
fn distro_disk(env: &Env, say: &mut Say) {
    let cfg = env.cfg;
    match crate::upkeep::distro_disk(&cfg.wsl.distro) {
        Some((dir, size, free)) => {
            let (level, what, fix) = distro_disk_line(&dir, size, free, cfg.host.free_floor_mb, cfg.gc.emergency_used_mb);
            say(level, what, &fix);
        }
        None => say("WARN", format!("cannot find the disk image of distro {}", cfg.wsl.distro), "check `wsl -l -v`"),
    }
}

/// The drive Windows jobs build on.
fn windows_disk(env: &Env, say: &mut Say) {
    let cfg = env.cfg;
    if cfg.class.iter().any(|c| c.windows) {
        let dir = cfg.win.dir.replace('/', "\\");
        let why = short_of(Some(&dir), cfg.host.free_floor_mb, &|p| winsys::free_disk_mb(p));
        if why.is_empty() {
            say("PASS", format!("disk: {dir}, where Windows jobs build, has {} MB free", winsys::free_disk_mb(&dir).unwrap_or(0)), "");
        } else {
            say("FAIL", format!("no Windows job starts: {why}"), "free space on that drive; `ci-pool clean --win` lists what the pool keeps there and `ci-pool clean --win --apply --all` removes the slots and caches no job holds (their next builds start cold)");
        }
    }
}

/// The runner package of both halves is the latest.
fn runner_versions(env: &Env, say: &mut Say) {
    let cfg = env.cfg;
    for update in [crate::upkeep::runner_update, crate::winslot::runner_update] {
        match gh::token(&cfg.host.gh).and_then(|t| update(&cfg, &Gh::for_program(t, &cfg.host.gh), false)) {
            Ok(m) if m.contains("is the latest") => say("PASS", m, ""),
            Ok(m) => say("WARN", m, "`ci-pool runner-update` (the supervisor does it when GitHub starts refusing the old one)"),
            Err(e) => say("WARN", format!("runner version not checked: {e}"), ""),
        }
    }
}

/// A newer release exists, or the last update failed.
fn update_line(env: &Env, say: &mut Say) {
    // Only reports: the layout under `versions\`, a trial the service is judging, the last update.
    let home = Path::new(env.path).parent().map(Path::to_path_buf).unwrap_or_default();
    for (level, what, fix) in crate::update::doctor_lines(env.cfg, &home) {
        say(level, what, &fix);
    }
}

/// Windows jobs fit and have what they need.
fn windows_jobs(env: &Env, say: &mut Say) {
    let cfg = env.cfg;
    for (slot, note) in crate::domain::windows_faults(&Path::new(&cfg.win.dir).join("slots")) {
        let (what, fix) = note.split_once(" | ").unwrap_or((&note, "check the slot and retry"));
        say("FAIL", format!("Windows slot {}: {what}", slot.display()), fix);
    }
    match cfg.class.iter().filter(|c| c.windows).map(|c| c.mem_mb).min() {
        Some(least) if least > cfg.win.mem_budget_mb => say("WARN", format!("jobs on Windows may use {} MB together, the smallest Windows class wants {least} MB: no Windows jobs are served", cfg.win.mem_budget_mb), "lower memory= in %USERPROFILE%\\.wslconfig, or set [win] mem_budget_mb"),
        Some(_) if crate::winslot::git_bash_dir(&std::env::var("PATH").unwrap_or_default(), &|p| p.is_file()).is_none() => say("WARN", "Windows jobs: Git for Windows is not found, so a step with `shell: bash` gets the WSL launcher and fails".into(), "install Git for Windows (winget install Git.Git) and run setup again"),
        Some(_) => say("PASS", format!("Windows jobs: may use {} MB together, each inside a job object with its own limit; files in {}", cfg.win.mem_budget_mb, cfg.win.dir), ""),
        None => {}
    }
}

/// The model that writes a sentence for unknown failures, when configured.
fn explain_model(env: &Env, say: &mut Say) {
    let cfg = env.cfg;
    if !cfg.explain.url.is_empty() || !cfg.explain.repos.is_empty() {
        let e = &cfg.explain;
        match crate::explain::net::probe(e) {
            _ if e.repos.is_empty() => say("PASS", "a model's sentence for unknown failures: configured, and off because [explain] repos lists no repository".to_string(), ""),
            Ok(()) => say("PASS", format!("a model's sentence for unknown failures: {} answers and knows {}; on for {}", e.url, e.model, e.repos.join(", ")), ""),
            Err(err) => say("WARN", format!("a model's sentence for unknown failures: {err}; comments are written without it"), "start what serves [explain] url, or correct url and model"),
        }
    }
}

/// What the pool's reads of GitHub could not do, from the status the supervisor wrote: lists it
/// read only to a bound (so something may be missing from what it serves), requests held back for
/// a rate limit. Pure: `(level, what, fix)`.
pub(super) fn api_findings(status: &serde_json::Value) -> Vec<(&'static str, String, String)> {
    let mut out = Vec::new();
    if let Some(w) = status["api_wait"].as_str().filter(|w| !w.is_empty()) {
        out.push(("WARN", format!("github: {w}"), "nothing to do: it resumes alone; a wait that comes back every hour means too many requests for the token (see `ci-pool report`, or give the pool a GitHub App token)".to_string()));
    }
    if let Some(s) = status["api_background_waited_secs"].as_u64().filter(|s| *s as i64 >= crate::ratelimit::STARVED_SAID_SECS) {
        out.push(("WARN", format!("github: background work has waited {} minutes for quota (the health report, discovery, run-again rounds and comments are held while {}% of the allowance is kept for starting jobs)", s / 60, crate::ratelimit::RESERVE_PERCENT), "starting jobs and what they need use the rest of the allowance every hour: give the pool a GitHub App token (its own allowance, 5000 an hour per installation and more with the number of repositories), or poll less (`poll_idle_ms`, `poll_active_ms`)".to_string()));
    }
    let cuts: Vec<String> = status["api_cuts"].as_object().into_iter().flatten().filter_map(|(_, w)| w.as_str().map(str::to_string)).collect();
    if !cuts.is_empty() {
        let shown: Vec<&str> = cuts.iter().take(5).map(String::as_str).collect();
        let more = if cuts.len() > 5 { format!(" (and {} more)", cuts.len() - 5) } else { String::new() };
        out.push(("WARN", format!("github: {} list(s) were not read to their end, so what is past the end is not seen: {}{more}", cuts.len(), shown.join("; ")), "a list of runs that GitHub caps at 1000 cannot be read further: narrow what is asked (fewer branches or events) or close stale runs; for any other list, `ci-pool discover` shows what the pool serves".to_string()));
    }
    if out.is_empty() && status["api_cache_bytes"].is_u64() {
        out.push(("PASS", format!("github: every list was read to its end; the cache of answers holds {} KB in {} entries", status["api_cache_bytes"].as_u64().unwrap_or(0) / 1024, status["api_cache_entries"].as_u64().unwrap_or(0)), String::new()));
    }
    out
}

/// What the running pool says of its own state files, from the status it wrote: a test history
/// that it could not read, a look of the accounts that has not ended, state files something holds
/// open. Pure: `(level, what, fix)`.
pub(super) fn state_findings(status: &serde_json::Value) -> Vec<(&'static str, String, String)> {
    let mut out = Vec::new();
    for q in status["queue"].as_array().into_iter().flatten() {
        if let Some(reason) = q["slot_refusal"].as_str() {
            let (what, fix) = reason.split_once(" | ").unwrap_or((reason, ""));
            out.push(("FAIL", format!("queued job {}: {what}", q["job"]), fix.to_owned()));
        }
        if let Some(error) = q["slot_notice_error"].as_str() {
            out.push(("WARN", format!("queued job {}: could not report the slot refusal on GitHub: {error}", q["job"]), "check the job identity and permission to comment on the commit".into()));
        }
    }
    if let Some(cause) = status["tests_history_unread"]["cause"].as_str() {
        out.push(("FAIL", format!("test results: the running pool has kept the test history in memory only since {}: {cause}", status["tests_history_unread"]["since"].as_str().unwrap_or("?")), "close what holds tests.json open (a backup or virus scan, another program) or give the pool's user read access: it reads the file again every 5 minutes and merges what it gathered, and writes nothing over the file meanwhile".to_string()));
    }
    if let (Some(age), Some(false)) = (status["discovery_found_age_secs"].as_u64().filter(|a| *a >= crate::discover::FOUND_STALE_SECS), status["discovery_looked"].as_bool()) {
        out.push(("WARN", format!("discovery: no look of the accounts has ended since the pool started; it serves what a look found {} hours ago", age / 3600), "see `github:` above for why a look does not end (GitHub unreachable or limited, a token that cannot list the accounts); `ci-pool discover` shows what a look finds now".to_string()));
    }
    if let Some(n) = status["conflict_settlings_over"].as_u64().filter(|n| *n > 0) {
        out.push(("WARN", format!("merge queue: {n} conflict settling(s) are running over their time (a file ignored its time budget; the queue stopped waiting for it and left the file to its author)"), "nothing to do: each ends by itself and gives its place back; while 2 are running no file is settled and the conflicts wait for a later pass; if the number does not go down, restart `ci-pool run` and report the file's kind".to_string()));
    }
    let held = &status["state_files_held"];
    if let Some(last) = held["last"].as_str().and_then(crate::util::parse_iso).filter(|t| now().saturating_sub(*t) < 3600) {
        out.push(("WARN", format!("state files: something holds the state files open: the pool waited {} times for a file to be let go in this run ({} writes given up), the last at {}", held["retries"].as_u64().unwrap_or(0), held["given_up"].as_u64().unwrap_or(0), crate::util::fmt_iso(last)), "a backup or virus scan, or a program that watches the folder, has files of the state directory open: exclude it from them; a write that stays blocked is tried again with the next change".to_string()));
    }
    out
}

/// What the running pool keeps in check, from the status it wrote: a part of it that failed (and was
/// contained), a token GitHub refuses, a config that does not reload. `(key, level, what, fix)`; the
/// key is the one `attention.json` uses for the same cause. Pure.
pub(super) fn fault_findings(status: &serde_json::Value) -> Vec<(String, &'static str, String, String)> {
    let mut out = Vec::new();
    if let Some(why) = status["distro_compact_wait"].as_str() {
        out.push(("distro:compact".into(), "WARN", format!("compacting the distro's image waits: {why}"), "the pool tries again while space is short. Free space on the drive or move the image if it cannot wait".into()));
    }
    let text = |x: &serde_json::Value, k: &str| x[k].as_str().unwrap_or("").to_string();
    let t = &status["token_rejected"];
    if t.is_object() {
        let last = text(t, "last");
        out.push(("github:token".to_string(), "FAIL", format!("github: the token is refused (401) since {}; the pool read it again {} times{}", text(t, "since"), t["tries"].as_u64().unwrap_or(0), if last.is_empty() { String::new() } else { format!(" ({last})") }), "run: gh auth login (a token set in the GH_TOKEN environment of the service is read once: change it there and restart the pool); until then nothing it asks of GitHub is answered".to_string()));
    }
    for (what, key, label, fix) in [
        ("file", "reload:file", "the config file does not load", "edit the file as the message says: it is read again every minute; `ci-pool config validate` says the same"),
        ("look", "reload:look", "the look of the accounts fails", "`ci-pool discover` shows the failure; check `gh auth status` and the owners in the config"),
    ] {
        let f = &status["reload"][what];
        if let Some(n) = f["failures"].as_u64() {
            let level = if n >= super::reload::RELOAD_ATTENTION_FAILS as u64 { "FAIL" } else { "WARN" };
            out.push((key.to_string(), level, format!("config: {label} ({n} times in a row since {}); what was in force before stays in force: {}", text(f, "since"), text(f, "last")), fix.to_string()));
        }
    }
    let parts = status["parts"].as_array().map(Vec::as_slice).unwrap_or(&[]);
    for p in parts {
        let (part, n) = (text(p, "part"), p["failures"].as_u64().unwrap_or(0));
        let failing = p["failing"].as_bool().unwrap_or(false);
        let level = if failing && p["streak"].as_u64().unwrap_or(0) >= contain::ATTENTION_STREAK as u64 { "FAIL" } else { "WARN" };
        let when = if failing { format!("; left alone for another {} s, last at {} in {}", p["skipped_for_secs"].as_u64().unwrap_or(0), text(p, "at"), text(p, "where")) } else { format!("; it works again (last at {} in {})", text(p, "at"), text(p, "where")) };
        out.push((format!("part:{part}"), level, format!("supervisor: the {part} part failed {n} times, last: {}{when}", text(p, "last")), "the rest of the pool goes on and the part is tried again by itself (the wait grows to 30 minutes); the log has a `contain:` line for each failure. Report it; restart the pool only when no job runs, since a restart ends the running jobs".to_string()));
    }
    if parts.is_empty() && status["parts"].is_array() {
        out.push((String::new(), "PASS", "supervisor: no part of it has failed since it started".to_string(), String::new()));
    }
    out
}

/// `fault_findings` of the status file the supervisor last wrote, less what `attention.json` said above.
fn faults(env: &Env, say: &mut Say) {
    let Some(status) = std::fs::read(format!("{}/status.json", env.cfg.state_dir)).ok().and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok()) else { return };
    let said: Vec<String> = crate::attention::load(&env.cfg.state_dir).0.into_iter().map(|e| e.key).collect();
    for (key, level, what, fix) in fault_findings(&status) {
        if level == "FAIL" && said.contains(&key) {
            continue;
        }
        say(level, what, &fix);
    }
}

/// Job units an earlier supervisor left, from the status the supervisor wrote (`earlier.rs`).
fn earlier_findings(status: &serde_json::Value) -> Option<(&'static str, String, String)> {
    let e = &status["earlier_units"];
    let n = e["count"].as_u64().filter(|n| *n > 0)?;
    Some((
        "WARN",
        format!(
            "{n} job unit(s) from an earlier supervisor are still ending ({} with a runner process in it, which is never stopped by its age): they hold {} MB, counted against the budget until they are gone (seen for {} s)",
            e["with_runner"].as_u64().unwrap_or(0),
            e["mem_mb"].as_u64().unwrap_or(0),
            e["seen_for_secs"].as_u64().unwrap_or(0)
        ),
        "the pool stops only its own units without a runner. `wsl -d <distro> systemctl list-units 'cp-*'` lists them. After 6 hours the attention entry names the unit to check before stopping it".to_string(),
    ))
}

/// The look for those units that could not be made (`earlier.rs`): what they hold is then not counted against the budget.
fn earlier_look_findings(status: &serde_json::Value) -> Option<(&'static str, String, String)> {
    let l = &status["leftover_look"];
    let tries = l["tries"].as_u64()?;
    Some((
        "WARN",
        format!("the look at the job units an earlier supervisor left failed {tries} times, last: {}: what they hold is not counted against the budget", l["last"].as_str().unwrap_or("")),
        format!("the pool tries again in {} min (every 30 min). `wsl -d <distro> systemctl list-units 'cp-*'` lists the units. While earlier jobs are unknown the pool cannot restart the distro. If it does not answer, use `wsl --terminate <distro>` only when no job runs in it", l["retry_in_secs"].as_u64().unwrap_or(0) / 60),
    ))
}

/// `earlier_findings` of the status file the supervisor last wrote.
fn earlier_units(env: &Env, say: &mut Say) {
    let Some(status) = std::fs::read(format!("{}/status.json", env.cfg.state_dir)).ok().and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok()) else { return };
    for found in [earlier_findings(&status), earlier_look_findings(&status)] {
        if let Some((level, what, fix)) = found {
            say(level, what, &fix);
        }
    }
}

/// The task that starts the supervisor starts it again when it is not running.
fn service_trigger(_env: &Env, say: &mut Say) {
    match crate::setup::registered_xml() {
        Err(e) => say("FAIL", format!("service: {e}"), "check Task Scheduler access and retry the query"),
        Ok(None) => say("WARN", "service: no scheduled task `ci-pool` is registered here: a supervisor that ends is not started again".into(), "run `ci-pool setup` (or start `ci-pool run` from your own service manager)"),
        Ok(Some(xml)) => match crate::setup::restart_problem(&xml) {
            None => say("PASS", format!("service: the task starts the supervisor with the machine and every {} minutes while it is not running", crate::setup::RESTART_EVERY_MIN), ""),
            Some(p) => say("FAIL", format!("service: {p}"), "run `ci-pool setup`: it writes the task again, in place"),
        },
    }
}

/// `api_findings` of the status file the supervisor last wrote (nothing when it has written none).
fn github_reads(env: &Env, say: &mut Say) {
    let Some(status) = std::fs::read(format!("{}/status.json", env.cfg.state_dir)).ok().and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok()) else { return };
    for (level, what, fix) in api_findings(&status).into_iter().chain(state_findings(&status)) {
        say(level, what, &fix);
    }
}

/// The supervisor wrote its status lately.
fn supervisor_status(env: &Env, say: &mut Say) {
    let cfg = env.cfg;
    let status = format!("{}/status.json", cfg.state_dir);
    let age = std::fs::metadata(&status).and_then(|m| m.modified()).ok().and_then(|t| t.elapsed().ok()).map(|d| d.as_secs());
    match age {
        Some(s) if s < 120 => say("PASS", format!("supervisor wrote its status {s}s ago"), ""),
        Some(s) => say("WARN", format!("supervisor status is {s}s old"), "the supervisor is not running: start it with `ci-pool run`"),
        None => say("WARN", "supervisor has never run here".into(), "start it with `ci-pool run`"),
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn doctor_warns_of_a_deprecated_key_with_its_replacement_and_says_nothing_of_a_file_without_one() {
        use crate::confcheck::retired::{Retired, Stage};
        let table = [Retired { key: "host.max_job", stage: Stage::Deprecated { since: "2026-01-01", removed_from: "2026-06-01" }, instead: "write `host.max_jobs`" }];
        let found = super::deprecated_findings(&table, "c.toml", "[host]\nmax_job = 2\n");
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(found[0].0.contains("c.toml") && found[0].0.contains("host.max_job") && found[0].0.contains("2026-06-01") && found[0].1.contains("host.max_jobs"), "{found:?}");
        assert!(super::deprecated_findings(&table, "c.toml", "[host]\nmax_jobs = 2\n").is_empty());
    }

    #[test]
    fn a_failed_guest_check_is_a_doctor_failure() {
        use crate::prog::{fake, Prog};
        let _wsl = fake::always(Prog::Wsl, fake::Answer::fail(1, "guest timed out"));
        let cfg = crate::config::parse(crate::config::SAMPLE).unwrap();
        let mut lines = Vec::new();
        super::guest_report(&super::Env { cfg: &cfg, path: "sample" }, &mut |level, what, fix| lines.push((level.to_owned(), what, fix.to_owned())));
        assert!(lines.iter().any(|(level, what, fix)| level == "FAIL" && what.contains("guest timed out") && !fix.is_empty()), "{lines:?}");
    }

    #[test]
    fn organizations_left_out_of_discovery_are_named() {
        assert!(super::partial_finding(&[]).is_none());
        let (level, what, fix) = super::partial_finding(&["12".into(), "34".into()]).unwrap();
        assert!(level == "WARN" && what.contains("12, 34") && fix.contains("Configure SSO"));
    }

    #[test]
    fn doctor_says_where_a_pinned_gh_points_and_that_nobody_updates_it() {
        assert!(super::gh_pin_line("//h/tools/gh/gh.exe").is_some_and(|l| l.contains("//h/tools/gh/gh.exe") && l.contains("does not update it")));
        assert!(super::gh_pin_line("").is_none() && super::gh_pin_line("gh").is_none());
    }

    #[test]
    fn a_pending_restart_is_shown_with_what_the_supervisor_waits_for() {
        let v = serde_json::json!({"distro_pending_restart_wait": "the distro is not stopped (the distro is being restarted): 2 command(s) of someone else run in the distro"});
        assert!(super::pending_reason("wsl.conf changed", Some(&v)).ends_with("2 command(s) of someone else run in the distro"));
        assert_eq!(super::pending_reason("wsl.conf changed", Some(&serde_json::json!({"distro_pending_restart_wait": null}))), "wsl.conf changed");
        assert_eq!(super::pending_reason("wsl.conf changed", None), "wsl.conf changed");
    }

    #[test]
    fn what_setup_leaves_behind_is_said_with_its_fix() {
        use super::{leftover_lines as left, Leftovers};
        let none = || Leftovers { markers: vec![("drain", None), ("stop", None)], supervisor_alive: false, jobs: None, downloads: vec![], imports: vec![], others: vec![], pending: None, distro: "ci-pool".into() };
        assert!(left(&none()).is_empty());
        let all = left(&Leftovers {
            markers: vec![("drain", Some(5)), ("stop", Some(5))],
            downloads: vec![("/h/rootfs/r.wsl".into(), 150, 9999), ("/h/rootfs/r.wsl.part".into(), 3, 9999)],
            imports: vec!["/img/ci-pool".into()],
            others: vec![("E:/ci-pool".into(), vec!["program", "state"])],
            pending: Some((3700, "wsl.conf changed".into())),
            ..none()
        });
        assert_eq!(all.len(), 7);
        assert!(all.iter().all(|(level, what, fix)| *level == "WARN" && !what.is_empty() && !fix.is_empty()));
        assert!(all[0].1.contains("`drain`") && all[1].1.contains("`stop`"));
        assert!(all[2].1.contains("150 MB") && all[3].1.contains("partial download") && all[3].1.contains(".part"));
        assert!(all[4].1.contains("/img/ci-pool") && all[5].1.contains("E:/ci-pool (program, state)"), "{all:?}");
        let long = left(&Leftovers { pending: Some((super::PENDING_ATTENTION_SECS + 1, "wsl.conf changed".into())), ..none() });
        assert!(long.len() == 1 && long[0].1.contains("more than a day") && long[0].1.contains("no session of someone else") && long[0].2.contains("wsl --terminate ci-pool"), "{long:?}");
        assert!(all[6].2.contains("no job of the pool runs in it and no session of someone else"), "{:?}", all[6]);
        assert!(all[6].1.contains("pending") && all[6].1.contains("waited") && all[6].1.contains("wsl.conf changed") && all[6].2.contains("wsl --terminate ci-pool"), "{:?}", all[6]);
        // A drain in progress (a live supervisor beside the marker) is not a leftover.
        assert!(left(&Leftovers { markers: vec![("drain", Some(30)), ("stop", None)], supervisor_alive: true, ..none() }).is_empty());
        // One that has gone on past the drain limit beside a supervisor that is still there is stuck.
        let old = Some(super::DRAIN_LIMIT_SECS + 60);
        // With jobs held it is a drain in progress, said as such (INFO) at any age; with none held it is stuck.
        let busy = left(&Leftovers { markers: vec![("drain", Some(86_400)), ("stop", None)], supervisor_alive: true, jobs: Some(3), ..none() });
        assert!(busy.len() == 1 && busy[0].0 == "PASS" && busy[0].1.contains("draining: 3 jobs still run"), "{busy:?}");
        let young = left(&Leftovers { markers: vec![("drain", Some(60)), ("stop", None)], supervisor_alive: true, jobs: Some(0), ..none() });
        assert!(young.is_empty(), "{young:?}");
        let stuck = left(&Leftovers { markers: vec![("drain", old), ("stop", None)], supervisor_alive: true, jobs: Some(0), ..none() });
        assert!(stuck.len() == 1 && stuck[0].1.contains("asked the supervisor to leave") && stuck[0].1.contains("still running"), "{stuck:?}");
        // A partial download younger than ten minutes is a download in progress; an older one is a leftover.
        let fresh = |age| left(&Leftovers { downloads: vec![("/h/rootfs/r.wsl.part".into(), 9, age)], ..none() });
        assert!(fresh(super::PART_FRESH_SECS - 1).is_empty());
        assert_eq!(fresh(super::PART_FRESH_SECS).len(), 1);
    }

    use super::*;

    #[test]
    fn a_compaction_refusal_reaches_status_doctor_and_the_overview_until_the_drive_recovers() {
        let (mut pool, dir) = crate::supervisor::test_pool("compact-wait");
        pool.reclaim.watch = Some([Some(pool.cfg.state_dir.clone()), None]);
        pool.cfg.host.free_floor_mb = u64::MAX / 4;
        pool.earlier.mark_first_look_done_with(1);
        pool.guest.owned = Some(wsl::Owner::this(&pool.cfg));
        pool.disk_ok();
        let v = pool.write_status();
        let reason = v["distro_compact_wait"].as_str().unwrap();
        assert!(reason.contains("units of an earlier supervisor"));
        assert!(v["distro_stop_wait"].is_null());
        assert!(fault_findings(&v).iter().any(|(_, level, what, _)| *level == "WARN" && what.contains(reason)));
        assert!(crate::health::glance(Some(&v), now()).contains(reason));
        pool.cfg.host.free_floor_mb = 0;
        pool.disk_ok();
        assert!(pool.write_status()["distro_compact_wait"].is_null());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn the_doctor_says_how_many_units_of_an_earlier_supervisor_are_still_ending_and_what_they_hold() {
        assert_eq!(earlier_findings(&serde_json::json!({"earlier_units": null})), None);
        assert_eq!(earlier_findings(&serde_json::json!({})), None, "a status of an older pool");
        // A look that could not be made says so with what to do (before, this status read as nothing wrong).
        assert_eq!(earlier_look_findings(&serde_json::json!({"leftover_look": null})), None);
        let (level, what, fix) = earlier_look_findings(&serde_json::json!({"leftover_look": {"tries": 6, "last": "Wsl/Service/E_UNEXPECTED", "retry_in_secs": 1500}})).unwrap();
        assert!(level == "WARN" && what.contains("failed 6 times") && what.contains("E_UNEXPECTED") && what.contains("not counted against the budget"), "{what}");
        assert!(fix.contains("25 min") && fix.contains("wsl --terminate <distro>") && fix.contains("only when no job runs") && !fix.contains("ci-pool setup"), "{fix}");
        let (level, what, _) = earlier_findings(&serde_json::json!({"earlier_units": {"count": 2, "with_runner": 1, "mem_mb": 4024, "seen_for_secs": 90}})).unwrap();
        assert!(level == "WARN" && what.starts_with("2 job unit(s) from an earlier supervisor are still ending (1 with a runner process") && what.contains("4024 MB") && what.contains("90 s") && !what.contains("is stopped"), "{what}");
    }

    #[test]
    fn the_doctor_says_when_the_log_is_not_kept_to_its_cap() {
        let dir = std::env::temp_dir().join(format!("cipool-doclog-{}-{}", std::process::id(), crate::util::now_ms()));
        std::fs::create_dir_all(&dir).unwrap();
        let s = dir.to_str().unwrap();
        let mb = |n: usize| vec![b'x'; n << 20];
        assert_eq!(log_findings(s, 8 << 20, 3), None, "no log, nothing to say");
        std::fs::write(dir.join("ci-pool.log"), mb(3)).unwrap();
        std::fs::write(dir.join("ci-pool.log.1"), mb(8)).unwrap();
        let (level, what, _) = log_findings(s, 8 << 20, 3).unwrap();
        assert!(level == "PASS" && what.contains("3 MB") && what.contains("at most 32 MB"), "{what}");
        // Before: a log that grew for a month was not said anywhere.
        std::fs::write(dir.join("ci-pool.log"), mb(40)).unwrap();
        let (level, what, fix) = log_findings(s, 8 << 20, 3).unwrap();
        assert!(level == "WARN" && what.contains("40 MB") && what.contains("not moved aside") && fix.contains("holds it open"), "{what} | {fix}");
        // Older files that were never removed.
        std::fs::write(dir.join("ci-pool.log"), mb(1)).unwrap();
        for n in 1..=7 {
            std::fs::write(dir.join(format!("ci-pool.log.{n}")), mb(8)).unwrap();
        }
        let (level, what, fix) = log_findings(s, 8 << 20, 3).unwrap();
        assert!(level == "WARN" && what.contains("more than the 32 MB") && fix.contains("ci-pool.log.4"), "{what} | {fix}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn run_doctor(config: &str, program: &std::path::Path) -> (i32, Vec<Check>) {
        let mut seen = Vec::new();
        let code = doctor_checks_with(config, program, || Err("no token".to_string()), &mut |c| seen.push(c.clone()));
        (code, seen)
    }

    #[test]
    fn the_doctor_of_a_running_pool_whose_config_does_not_load_says_what_needs_a_person_first_and_why_the_config_fails() {
        let (program, config, _) = status::install_with_a_broken_config("doctor");
        let (code, seen) = run_doctor(&config, &program);
        // Before: the config did not load, so it was the only line, and nothing that needed a person was said.
        assert_eq!(code, 1);
        assert!(seen[0].level == "FAIL" && seen[0].what.starts_with("needs a person: GitHub refuses the token"), "{seen:?}");
        assert!(seen[1].level == "FAIL" && seen[1].what.starts_with("the config file does not load: the pool runs with the last one that did: ") && seen[1].what.contains("`ownres`: unknown key"), "{seen:?}");
        assert_eq!(seen.len(), 2);
        // A record of another config file: the config's error as it was, and what did not match.
        let other = program.join("other.toml").to_string_lossy().replace('\\', "/");
        std::fs::write(&other, "ownres = 1\n").unwrap();
        let (_, seen) = run_doctor(&other, &program);
        assert!(seen[0].what.starts_with("config: ") && seen[1].level == "WARN" && seen[1].what.contains("--config "), "{seen:?}");
        let _ = std::fs::remove_dir_all(&program);
    }

    #[test]
    fn the_doctor_says_a_start_that_fails_before_anything_else() {
        let (program, config, _) = status::install_with_a_broken_config("doctor-fatal");
        super::fatal::append(&program, "no token", now() + 30).unwrap();
        let (_, seen) = run_doctor(&config, &program);
        assert!(seen[0].level == "FAIL" && seen[0].what.starts_with("the supervisor does not start: no token"), "{seen:?}");
        let _ = std::fs::remove_dir_all(&program);
    }

    #[test]
    fn the_doctor_says_what_is_wrong_with_a_queue_and_what_to_do_for_each_kind_of_error() {
        let q = |name: &str, e: &str, secs: u64| serde_json::json!({"name": name, "error": e, "error_since": 1000, "error_secs": secs});
        let label = "the label `ready-to-merge` does not exist in o/a: the queue holds what it has and does nothing on it";
        let gone = "GitHub answers 404 for o/b: it does not exist, or this token cannot see it";
        let status = serde_json::json!({"queues": [q("o/a@main", label, 600), q("o/b@main", gone, 600), q("o/c@main", "GET /rate: 401 bad credentials", 600), q("o/d@main", "GitHub did not answer", 599), q("o/e@main", "x", 0)]});
        let got = queue_findings(Some(&status));
        let by: Vec<(&str, &str)> = got.iter().map(|(l, w, _)| (*l, w.split(':').next().unwrap())).collect();
        assert_eq!(by, [("WARN", "merge queue o/a@main"), ("FAIL", "merge queue o/b@main"), ("FAIL", "merge queue o/c@main")], "ten minutes of tried failing: a label that is gone is a warning, the rest fail; nine minutes: not yet");
        assert!(got[0].2.contains("gh label create ready-to-merge --repo o/a") && got[0].2.contains("[queue] label"), "{}", got[0].2);
        assert!(got[1].2.contains("o/b") && got[1].2.contains("repository access"), "{}", got[1].2);
        assert!(got[2].2.contains("token, the network"), "{}", got[2].2);
        assert!(queue_findings(None).is_empty());
        // A wait is not a failure.
        let mut held = status.clone();
        held["waiting"] = serde_json::json!({"until": 5, "why": "GitHub's rate limit"});
        assert!(queue_findings(Some(&held)).is_empty());
    }
    #[test]
    fn the_doctor_says_once_per_queue_that_it_cannot_write_statuses_with_the_status_it_got() {
        let status = serde_json::json!({"queues": [{"name": "o/a@main", "error": null, "cannot_write": "403 status on #1: 403 \"Resource not accessible\" (the token needs commit statuses: write)", "tells_given_up": 2}, {"name": "o/b@main", "error": null, "cannot_write": null}]});
        let got = queue_findings(Some(&status));
        assert_eq!(got.len(), 1);
        assert!(got[0].0 == "WARN" && got[0].1.contains("o/a@main") && got[0].1.contains("403") && got[0].1.contains("2 tellings given up") && got[0].2.contains("commit statuses"), "{got:?}");
    }
    #[test]
    fn the_doctor_words_a_suspected_hold_as_pull_requests_refused_and_not_as_a_repository_that_cannot_be_written_to() {
        let status = serde_json::json!({"queues": [{"name": "o/a@main", "error": null, "cannot_write": "403 Resource not accessible", "cannot_write_suspected": true, "refused_for_repository": 3, "tells_given_up": 0}]});
        let got = queue_findings(Some(&status));
        assert_eq!(got.len(), 1);
        assert!(got[0].1.contains("3 pull requests are refused (403): if it is the token") && !got[0].1.contains("cannot write statuses on this repository:"), "{got:?}");
    }
    #[test]
    fn the_doctor_fails_a_queue_that_panicked_three_passes_in_a_row_with_the_message_and_place() {
        let q = |n: u64| serde_json::json!({"name": "o/a@main", "error": null, "panics": n, "panic": "index out of bounds at merge-queue/src/x.rs:9"});
        assert!(queue_findings(Some(&serde_json::json!({"queues": [q(2)]}))).is_empty(), "two are a blip");
        let got = queue_findings(Some(&serde_json::json!({"queues": [q(3)]})));
        assert_eq!(got.len(), 1);
        assert!(got[0].0 == "FAIL" && got[0].1.contains("3 passes in a row") && got[0].1.contains("index out of bounds at merge-queue/src/x.rs:9"), "{got:?}");
        assert!(queue_findings(Some(&serde_json::json!({"queues": [q(0)]}))).is_empty(), "one good pass clears it");
    }
    #[test]
    fn the_doctor_names_each_scope_pattern_that_matches_no_file() {
        assert_eq!(scope_line("o/r", Ok(vec![])).0, "PASS");
        let (level, what, fix) = listing_warning("403 rate limit");
        assert!(level == "WARN" && what.contains("could not be listed: 403 rate limit") && fix.contains("search pull requests"));
        let used = [("acme/web".to_string(), "main".to_string()), ("acme/web".to_string(), "release".to_string()), ("O/R".to_string(), "main".to_string())];
        assert_eq!(scope_repos(&["o/r".to_string()], &used), ["o/r", "acme/web"], "every repository with a queue, once, besides the listed ones");
        let (level, what, fix) = scope_line("o/r", Ok(vec!["queue.scopes.files.web: `webb/**`".into(), "queue.scopes.barrier_files: `Gemfile.lock`".into()]));
        assert!(level == "WARN" && what.contains("o/r") && what.contains("`webb/**`") && what.contains("`Gemfile.lock`"), "{what}");
        assert!(fix.contains("case-sensitive"), "{fix}");
        assert_eq!(scope_line("o/r", Err("403".into())).0, "WARN");
    }

    #[test]
    fn the_doctor_holds_the_distros_drive_to_the_floor_the_scheduler_uses() {
        let (level, what, fix) = distro_disk_line("D:/wsl/acme", 56_013, 14_431, 15_000, 60_000);
        assert!(level == "FAIL" && what.contains("14431 MB free") && what.contains("jobs in the distro are held"), "{what}");
        assert!(fix.contains("only when it can safely stop") && fix.contains("earlier jobs and other commands") && fix.contains("free space on that drive") && fix.contains("move the distro's image"), "{fix}");
        assert_eq!(distro_disk_line("D:/wsl/acme", 20_000, 80_000, 15_000, 60_000).0, "PASS");
        assert_eq!(distro_disk_line("D:/wsl/acme", 20_000, 20_000, 15_000, 60_000).0, "WARN");
    }

    #[test]
    fn the_doctor_says_where_a_queue_could_not_read_what_it_remembered_and_that_nobody_has_to_act() {
        let dir = std::env::temp_dir().join(format!("ci-pool-doctor-memory-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("conflicts")).unwrap();
        let d = dir.to_string_lossy().to_string();
        assert!(conflict_memory_lines(&merge_queue::gh::conflict_io::memory_notes(&d, 1000)).is_empty(), "nothing to say while nothing is wrong");
        std::fs::write(dir.join("conflicts").join("o_a@main.json"), "{ cut").unwrap();
        let lines = conflict_memory_lines(&merge_queue::gh::conflict_io::memory_notes(&d, 1000));
        assert_eq!(lines.len(), 1);
        let (level, what, fix) = &lines[0];
        assert!(*level == "WARN" && what.contains("o_a@main") && what.contains("cannot be read"), "{what}");
        assert!(fix.contains("nothing to do") && fix.contains("holds its pushes"), "{fix}");
        // After the start that set it aside, the hold is what is said, and later only the file kept.
        std::fs::rename(dir.join("conflicts").join("o_a@main.json"), dir.join("conflicts").join("o_a@main.json.unread.900")).unwrap();
        std::fs::write(dir.join("conflicts").join("o_a@main.json"), r#"{"version": 1, "hold_until": 4600}"#).unwrap();
        let held = conflict_memory_lines(&merge_queue::gh::conflict_io::memory_notes(&d, 1000));
        assert!(held[0].0 == "WARN" && held[0].1.contains("held for another 60 min") && held[0].1.contains("o_a@main.json.unread.900"), "{held:?}");
        let after = conflict_memory_lines(&merge_queue::gh::conflict_io::memory_notes(&d, 4600));
        assert!(after[0].0 == "PASS" && after[0].1.contains("kept beside it as o_a@main.json.unread.900"), "{after:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_queue_that_runs_with_another_config_than_the_file_says_is_a_warning_unless_the_file_was_just_edited() {
        let queue = serde_json::json!({"ts": 1, "config": {"signature": "aaaa", "freezes": 1, "schedules": 0}});
        let line = queue_config_line("bbbb", Some(&queue), None, 20, Some(3600)).unwrap();
        assert_eq!(line.0, "WARN");
        assert!(line.1.contains("runs with a [queue] config that differs from the file (1 freeze(s) and 0 schedule(s)") && line.2.contains("ci-pool run"), "{line:?}");
        assert!(queue_config_line("aaaa", Some(&queue), None, 20, Some(3600)).is_none(), "the same");
        assert!(queue_config_line("bbbb", Some(&queue), None, 20, Some(30)).is_none(), "edited a moment ago: the supervisor has not handed it over yet");
        assert!(queue_config_line("bbbb", None, None, 20, None).is_none(), "no status file: another line says it has never run");
        let down = serde_json::json!({"queue_config": {"enabled": true, "running": false, "not_started": "batch_max and poll_secs must be > 0"}});
        let line = queue_config_line("bbbb", None, Some(&down), 20, None).unwrap();
        assert!(line.0 == "FAIL" && line.1.contains("loop is not running") && line.1.contains("batch_max") && line.2.contains("by itself"), "{line:?}");
        assert!(queue_config_line("bbbb", None, Some(&serde_json::json!({"queue_config": {"enabled": true, "running": true, "not_started": null}})), 20, None).is_none());
        assert!(queue_config_line("bbbb", None, Some(&serde_json::json!({"queue_config": {"enabled": false, "running": false, "not_started": "x"}})), 20, None).is_none(), "switched off: nothing is expected to run");
        let pool = serde_json::json!({"queue_config": {"drift": "a reloaded config was refused and the queue runs with the previous one: batch_max must be > 0"}});
        let refused = queue_config_line("aaaa", Some(&queue), Some(&pool), 20, Some(3600)).unwrap();
        assert!(refused.0 == "WARN" && refused.1.contains("was refused") && refused.2.contains("config validate"), "{refused:?}");
        let waiting = serde_json::json!({"queue_config": {"drift": "a reloaded config reaches the queue at its next pass"}});
        assert!(queue_config_line("aaaa", Some(&queue), Some(&waiting), 20, Some(3600)).is_none());
    }

    #[test]
    fn the_doctor_says_what_the_pool_could_not_read_through_and_when_it_is_held_for_a_rate_limit() {
        let ok = serde_json::json!({"api_cache_bytes": 4096, "api_cache_entries": 3, "api_cuts": {}, "api_wait": null});
        let f = api_findings(&ok);
        assert_eq!((f.len(), f[0].0), (1, "PASS"));
        assert!(f[0].1.contains("every list was read to its end"), "{:?}", f[0]);
        let cut = serde_json::json!({"api_cuts": {"repositories of big": "repositories of big: stopped after 2000 pages, the rest of the list is not read", "runs queued of o/r": "runs queued of o/r: GitHub lists 1000 of its 4200, the rest cannot be read through this list"}, "api_wait": "GitHub's hourly allowance of requests is used up: nothing is requested until 2026-12-15T10:00:00Z (in 12 min); the pool goes on by itself"});
        let f = api_findings(&cut);
        assert_eq!(f.iter().map(|c| c.0).collect::<Vec<_>>(), vec!["WARN", "WARN"]);
        assert!(f[0].1.contains("nothing is requested until 2026-12-15T10:00:00Z") && f[0].2.contains("resumes alone"), "{:?}", f[0]);
        assert!(f[1].1.contains("2 list(s)") && f[1].1.contains("stopped after 2000 pages") && f[1].1.contains("1000 of its 4200"), "{:?}", f[1]);
        assert!(api_findings(&serde_json::json!({"ts": "x"})).is_empty(), "a status written before these fields said nothing");
        assert!(state_findings(&serde_json::json!({"ts": "x"})).is_empty());
        // Background work that the reserve has turned away for a while is said, in minutes; a short wait is not.
        let f = api_findings(&serde_json::json!({"api_background_waited_secs": 2700}));
        assert!(f.len() == 1 && f[0].0 == "WARN" && f[0].1.contains("background work has waited 45 minutes for quota") && f[0].2.contains("GitHub App token"), "{f:?}");
        assert!(api_findings(&serde_json::json!({"api_background_waited_secs": 30})).is_empty());
    }

    #[test]
    fn the_doctor_says_when_a_queue_is_behind_a_red_base_or_a_base_whose_tests_say_nothing() {
        assert!(red_base_findings(&[]).is_empty());
        let f = red_base_findings(&[("o_r@main".to_string(), "the base branch is red since the merge of #3, #5 that nothing tested together".to_string())]);
        assert_eq!(f.len(), 1);
        assert!(f[0].0 == "WARN" && f[0].1.contains("o_r@main") && f[0].1.contains("#3, #5") && f[0].2.contains("revert what was merged together") && f[0].2.contains("[queue.scopes.files]") && f[0].2.contains("one at a time") && f[0].2.contains("why CI does not answer"), "{:?}", f[0]);
    }

    #[test]
    fn the_doctor_says_once_why_a_queue_lands_batch_by_batch_and_how_to_change_it() {
        assert!(merge_refused_findings(&[]).is_empty());
        let no = merge_queue::NoMerge::new("fast-forward main: 422 Required status check \"test\" is expected".into(), 5);
        let f = merge_refused_findings(&[("o_r@main".to_string(), no.words())]);
        assert_eq!(f.len(), 1);
        assert!(f[0].0 == "WARN" && f[0].1.contains("o_r@main") && f[0].1.contains("Required status check") && f[0].1.contains("landing several batches by one merge is refused") && f[0].2.contains("bypass") && f[0].2.contains("one batch at a time"), "{:?}", f[0]);
    }

    #[test]
    fn the_doctor_says_that_a_queue_cannot_land_at_all_when_even_the_fast_forward_is_refused() {
        assert!(cannot_land_findings(&[]).is_empty());
        let no = merge_queue::NoMerge::new("fast-forward main: 403 GH006: Protected branch update failed: Changes must be made through a pull request".into(), 5);
        let f = cannot_land_findings(&[("o_r@main".to_string(), no.words_land())]);
        assert_eq!(f.len(), 1);
        assert!(f[0].0 == "FAIL" && f[0].1.contains("o_r@main") && f[0].1.contains("nothing can land on this base branch") && f[0].1.contains("GH006") && f[0].2.contains("bypass"), "{:?}", f[0]);
    }

    #[test]
    fn the_doctor_says_which_part_failed_how_often_and_with_what_and_that_the_token_is_refused() {
        let s = serde_json::json!({
            "token_rejected": {"since": "2026-12-15T10:00:00Z", "tries": 3, "last": "read again: the same token GitHub refused"},
            "reload": {"file": {"failures": 4, "since": "2026-12-15T10:00:00Z", "last": "ci-pool.toml: line 7: unknown key `ownres`"}, "look": {"failures": 1, "since": "2026-12-15T10:05:00Z", "last": "503"}},
            "parts": [
                {"part": "reruns", "failures": 5, "failing": true, "streak": 3, "last": "index out of bounds", "where": "src/supervisor/reruns.rs:301", "at": "2026-12-15T10:10:00Z", "skipped_for_secs": 240},
                {"part": "guest", "failures": 1, "failing": false, "streak": 0, "last": "oops", "where": "src/supervisor/guest.rs:9", "at": "2026-12-15T09:00:00Z", "skipped_for_secs": 0},
            ],
        });
        let f = fault_findings(&s);
        assert_eq!(f.iter().map(|c| (c.0.as_str(), c.1)).collect::<Vec<_>>(), vec![("github:token", "FAIL"), ("reload:file", "FAIL"), ("reload:look", "WARN"), ("part:reruns", "FAIL"), ("part:guest", "WARN")]);
        assert!(f[0].2.contains("refused (401)") && f[0].3.contains("gh auth login"), "{:?}", f[0]);
        assert!(f[1].2.contains("line 7") && f[1].2.contains("stays in force"), "{:?}", f[1]);
        assert!(f[3].2.contains("the reruns part failed 5 times, last: index out of bounds") && f[3].2.contains("reruns.rs:301"), "{:?}", f[3]);
        assert!(f[4].2.contains("the guest part failed 1 times") && f[4].2.contains("works again"), "{:?}", f[4]);
        // A pool that has had no fault says so (only when the status knows the field); an older status says nothing.
        let calm = fault_findings(&serde_json::json!({"parts": [], "token_rejected": null, "reload": {"file": null, "look": null}}));
        assert_eq!(calm.iter().map(|c| c.1).collect::<Vec<_>>(), vec!["PASS"]);
        assert!(fault_findings(&serde_json::json!({"ts": "x"})).is_empty());
    }

    #[test]
    fn the_doctor_says_what_the_running_pool_does_without_its_files() {
        let recent = crate::util::fmt_iso(now() - 60);
        let s = serde_json::json!({
            "tests_history_unread": {"cause": "tests.json cannot be read: Access is denied.", "since": "2026-12-15T10:00:00Z", "retry_in_secs": 120},
            "discovery_looked": false, "discovery_found_age_secs": 200_000,
            "state_files_held": {"retries": 14, "given_up": 2, "last": recent},
        });
        let f = state_findings(&s);
        assert_eq!(f.iter().map(|c| c.0).collect::<Vec<_>>(), vec!["FAIL", "WARN", "WARN"], "{f:?}");
        assert!(f[0].1.contains("in memory only since 2026-12-15T10:00:00Z") && f[0].1.contains("Access is denied") && f[0].2.contains("merges what it gathered") && f[0].2.contains("writes nothing over the file"), "{:?}", f[0]);
        assert!(f[1].1.contains("55 hours ago"), "{:?}", f[1]);
        assert!(f[2].1.contains("something holds the state files open") && f[2].1.contains("2 writes given up") && f[2].2.contains("exclude"), "{:?}", f[2]);
        // Settlings that ran over their time are said, and a status without the field or with none says nothing.
        let f = state_findings(&serde_json::json!({"conflict_settlings_over": 2}));
        assert!(f.len() == 1 && f[0].0 == "WARN" && f[0].1.contains("2 conflict settling(s) are running over their time") && f[0].2.contains("gives its place back"), "{f:?}");
        assert!(state_findings(&serde_json::json!({"conflict_settlings_over": 0})).is_empty());
        // All well, an old hold, and a set that is old but whose look has ended since: nothing to say.
        let calm = serde_json::json!({"tests_history_unread": null, "discovery_looked": true, "discovery_found_age_secs": 200_000, "state_files_held": {"retries": 3, "given_up": 0, "last": crate::util::fmt_iso(now() - 7200)}});
        assert!(state_findings(&calm).is_empty(), "{:?}", state_findings(&calm));
    }
}
