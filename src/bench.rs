//! `ci-pool bench <owner/name>`: what the pool's shared caches are worth for one repository,
//! measured without GitHub. A slot runs a fresh checkout plus the repository's dependency
//! installs and builds twice: once with empty caches, once with what the first pass left.
use crate::config::Config;
use crate::setup::root;
use crate::wsl;
use std::io::Write;

const JOB: &str = include_str!("../deploy/bench-job.sh");
const DIR: &str = "/var/ci/bench";
const RUNNER: &str = "/var/ci/bench-runner/bench";
/// Removes the users the test made for its outside slots.
const USERS_GONE: &str = "for u in $(awk -F: '$1 ~ /^cp-bench[0-9]+$/ {print $1}' /etc/passwd); do /usr/sbin/userdel $u 2>/dev/null || true; done";

#[derive(Debug, PartialEq)]
pub struct Row {
    pub step: String,
    pub cold_ms: Option<u64>,
    pub warm_ms: Option<u64>,
    pub failed: bool,
    /// CPU time of the cold pass: divided by its wall time, how many cores the step kept busy.
    pub cold_cpu_ms: u64,
    /// Highest memory use of the slot up to the end of this step, either pass.
    pub peak_mb: u64,
}

/// Rows in first-seen order from `pass|step|ms|exit` lines.
pub fn rows(result: &str) -> Vec<Row> {
    let mut out: Vec<Row> = Vec::new();
    for l in result.lines() {
        let p: Vec<&str> = l.split('|').collect();
        let (Some(pass), Some(step), Some(ms), Some(rc)) = (p.first(), p.get(1), p.get(2).and_then(|v| v.parse::<u64>().ok()), p.get(3)) else { continue };
        let i = out.iter().position(|r| r.step == *step).unwrap_or_else(|| {
            out.push(Row { step: step.to_string(), cold_ms: None, warm_ms: None, failed: false, cold_cpu_ms: 0, peak_mb: 0 });
            out.len() - 1
        });
        let extra = |n: usize| p.get(n).and_then(|v| v.parse::<u64>().ok()).unwrap_or(0);
        out[i].peak_mb = out[i].peak_mb.max(extra(5));
        match *pass {
            "cold" => {
                out[i].cold_ms = Some(ms);
                out[i].cold_cpu_ms = extra(4);
            }
            "warm" => out[i].warm_ms = Some(ms),
            _ => {}
        }
        out[i].failed |= *rc != "0";
    }
    out
}

pub fn render(repo: &str, rows: &[Row]) -> String {
    let secs = |v: Option<u64>| v.map(|m| format!("{:.1}s", m as f64 / 1000.0)).unwrap_or_else(|| "-".into());
    let mut s = format!("{repo}\n  {:<44} {:>9} {:>9} {:>7} {:>11} {:>8}\n", "step", "cold", "warm", "faster", "cores busy", "peak MB");
    let (mut c, mut w) = (0u64, 0u64);
    for r in rows {
        if r.step.starts_with("disk used") {
            s.push_str(&format!("  {:<44} {:>9} {:>9}\n", r.step, r.cold_ms.map(|v| v.to_string()).unwrap_or_default(), r.warm_ms.map(|v| v.to_string()).unwrap_or_default()));
            continue;
        }
        let ratio = match (r.cold_ms, r.warm_ms) {
            (Some(a), Some(b)) if !r.failed => {
                c += a;
                w += b;
                format!("{:.1}x", a as f64 / b.max(1) as f64)
            }
            _ => "FAILED".into(),
        };
        let busy = r.cold_ms.filter(|m| *m > 0 && r.cold_cpu_ms > 0).map(|m| format!("{:.1}", r.cold_cpu_ms as f64 / m as f64)).unwrap_or_else(|| "-".into());
        s.push_str(&format!("  {:<44} {:>9} {:>9} {:>7} {:>11} {:>8}\n", r.step, secs(r.cold_ms), secs(r.warm_ms), ratio, busy, r.peak_mb));
    }
    if w > 0 {
        s.push_str(&format!("  {:<44} {:>9} {:>9} {:>6.1}x\n", "total (steps that passed)", secs(Some(c)), secs(Some(w)), c as f64 / w as f64));
    }
    s
}

/// (pass, wall ms of the steps that passed, CPU ms) per pass, in order.
pub fn passes(result: &str) -> Vec<(String, u64, u64)> {
    let mut out: Vec<(String, u64, u64)> = Vec::new();
    for l in result.lines() {
        let p: Vec<&str> = l.split('|').collect();
        let (Some(pass), Some(ms), Some("0")) = (p.first(), p.get(2).and_then(|v| v.parse::<u64>().ok()), p.get(3).copied()) else { continue };
        if p.get(1).is_some_and(|s| s.starts_with("disk used") || *s == "checkout") {
            continue;
        }
        let cpu = p.get(4).and_then(|v| v.parse::<u64>().ok()).unwrap_or(0);
        match out.iter_mut().find(|o| o.0 == *pass) {
            Some(o) => {
                o.1 += ms;
                o.2 += cpu;
            }
            None => out.push((pass.to_string(), ms, cpu)),
        }
    }
    out
}

/// How the build scales on this machine: one job at each thread count, then two jobs side by
/// side. `jobs/hour` is what the machine would finish running nothing but this build.
pub fn render_sweep(repo: &str, p: &[(String, u64, u64)], cpus: usize) -> String {
    let mut s = format!("{repo}: build time by threads on this machine ({cpus} logical CPUs)\n  {:<26} {:>8} {:>11} {:>22}\n", "run", "time", "cores busy", "builds/hour if filled");
    let solo = |n: usize| p.iter().find(|x| x.0 == format!("t{n}")).map(|x| x.1);
    for (name, ms, cpu) in p.iter().filter(|x| !x.0.ends_with('b')) {
        let n: usize = name.trim_start_matches('t').trim_end_matches('a').parse().unwrap_or(1);
        let pair = name.ends_with('a');
        let other = p.iter().find(|x| x.0 == format!("t{n}b")).map(|x| x.1).unwrap_or(*ms);
        let (label, wall, fill) = if pair {
            let w = (*ms).max(other);
            (format!("2 jobs x {n} threads"), w, 2.0 * 3_600_000.0 / w.max(1) as f64)
        } else {
            (format!("1 job  x {n} threads"), *ms, (cpus / n.max(1)).max(1) as f64 * 3_600_000.0 / (*ms).max(1) as f64)
        };
        let note = if pair { solo(n).map(|a| format!("  ({:+.0}% vs alone)", (wall as f64 / a.max(1) as f64 - 1.0) * 100.0)).unwrap_or_default() } else { "  (if they do not slow each other)".into() };
        s.push_str(&format!("  {:<26} {:>7.1}s {:>11.1} {:>10.1}{note}\n", label, wall as f64 / 1000.0, *cpu as f64 / (*ms).max(1) as f64, fill));
    }
    s
}

fn pass(cfg: &Config, repo: &str, name: &str, threads: u32, mem_mb: u64) -> Result<(), String> {
    start(cfg, repo, name, threads, mem_mb, String::new()).and_then(|c| finish(name, c))
}

type Running = (std::process::Child, Option<std::process::ChildStdin>);

fn start(cfg: &Config, repo: &str, name: &str, threads: u32, mem_mb: u64, cpus: String) -> Result<Running, String> {
    start_as(cfg, repo, name, threads, mem_mb, cpus, false)
}

fn start_as(cfg: &Config, repo: &str, name: &str, threads: u32, mem_mb: u64, cpus: String, outside: bool) -> Result<Running, String> {
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let id = crate::util::now_ms() * 100 + SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed) % 100;
    let spec = wsl::SlotSpec { id, repo: repo.to_string(), mem_max_mb: mem_mb, threads, targets: 2, max_secs: 3600, cpus, public: false, real_paths: false, outside };
    let mut child = wsl::spawn_slot(cfg, &spec).map_err(|e| format!("start slot: {e}"))?;
    // The slot ends its job when this pipe closes (that is how it learns the supervisor died),
    // so the pipe stays open until the job is done.
    let mut stdin = child.stdin.take();
    if let Some(w) = stdin.as_mut() {
        let _ = w.write_all(format!("{name}\n").as_bytes()).and_then(|_| w.flush());
    }
    Ok((child, stdin))
}

fn finish(name: &str, (child, stdin): Running) -> Result<(), String> {
    let out = child.wait_with_output().map_err(|e| e.to_string())?;
    drop(stdin);
    let err = wsl::decode(&out.stderr);
    if !out.status.success() && !err.contains("runner exited") {
        let tail: Vec<&str> = err.trim().lines().rev().take(3).collect();
        return Err(format!("{name} pass: slot exited {:?}: {}", out.status.code(), tail.into_iter().rev().collect::<Vec<_>>().join(" / ")));
    }
    Ok(())
}

/// A job that grows to 2000 MB under a 1000 MB limit, with the supervisor's part played here:
/// the slot's request is answered with a 3000 MB limit. Returns (the request, lived).
fn raise_round(cfg: &Config, d: &str) -> Result<(String, bool), String> {
    use std::io::{BufRead, BufReader, Write};
    let name = "grow-r-2000-5";
    let (mut child, mut stdin) = start(cfg, "bench/stress", name, 1, 1000, String::new())?;
    let mut asked = String::new();
    for l in BufReader::new(child.stdout.take().ok_or("no stdout")?).lines().map_while(Result::ok) {
        if l.starts_with("CIPOOL_NEED ") && asked.is_empty() {
            asked = l;
            if let Some(w) = stdin.as_mut() {
                let _ = w.write_all(b"limit 3000\n").and_then(|_| w.flush());
            }
        }
    }
    let _ = child.wait();
    drop(stdin);
    let result = root(d, &["/bin/sh", "-c", &format!("cat {DIR}/result 2>/dev/null")], None, 60).unwrap_or_default();
    Ok((asked, result.lines().any(|l| l.starts_with(&format!("{name}|hog|0|0|")))))
}

fn raise_line(asked: &str, lived: bool) -> String {
    format!("  a job that grows to 2000 MB under a 1000 MB limit: {}, {}\n", if asked.is_empty() { "did NOT ask for more".to_string() } else { format!("asked ({asked}) and was given 3000 MB") }, if lived { "finished" } else { "KILLED" })
}

fn passes_of(table: &str) -> Vec<(String, u64, u64)> {
    passes(table).into_iter().filter(|p| p.0.starts_with('t')).collect()
}

/// (asked MB, own limit MB, lived) per stress job, from result lines and the jobs started.
pub fn stress_rows(result: &str, started: &[(String, u64, u64)]) -> Vec<(u64, u64, bool)> {
    started.iter().map(|(name, mb, cap)| (*mb, *cap, result.lines().any(|l| l.starts_with(&format!("{name}|hog|0|0|"))))).collect()
}

/// Checks round 4 from the jobs' own lines and from what is on disk afterwards. `text` is the
/// result lines, the files in the caches, and the files pull requests wrote, separated by ---.
pub fn trust_rows(text: &str) -> Result<(), String> {
    let mut parts = text.split("---");
    let (lines, main, pr) = (parts.next().unwrap_or(""), parts.next().unwrap_or(""), parts.next().unwrap_or(""));
    let row = |ev: &str| lines.lines().find(|l| l.starts_with(&format!("trust-{ev}|"))).map(|l| l.split('|').map(str::to_string).collect::<Vec<_>>()).filter(|f| f.len() >= 6).ok_or(format!("the {ev} job left no line"));
    let has = |list: &str, name: &str| list.split_whitespace().any(|f| f == name);
    for ev in ["push", "pull_request", "merge_group"] {
        let f = row(ev)?;
        if f[2] != "0" || f[3] != "0" {
            return Err(format!("the {ev} job could not use the caches (hook {}, write {})", f[2], f[3]));
        }
        if f[4] == "0" {
            return Err(format!("the {ev} job wrote into the real cache directory"));
        }
    }
    if !has(&row("pull_request")?[5], "via-door-push") {
        return Err("the pull request did not see what the branch job wrote".into());
    }
    if has(&row("merge_group")?[5], "via-door-pull_request") || has(main, "via-door-pull_request") {
        return Err("what the pull request wrote is in the caches".into());
    }
    if !has(main, "via-door-push") || !has(main, "via-door-merge_group") || !has(pr, "via-door-pull_request") {
        return Err(format!("files are not where they belong: caches [{}], pull requests [{}]", main.trim(), pr.trim()));
    }
    Ok(())
}

/// One probe round: a job of the repository holds a secret and a local port in one slot while
/// another job, in a second slot, writes a mark everywhere it can; then later jobs say which
/// marks they find. With `outside` the writer is a pull request from a fork, and so are the
/// two jobs after it in its slot: one of the same repository, one of another. Returns the
/// jobs' lines.
fn probe(cfg: &Config, d: &str, tag: &str, outside: bool) -> Result<String, String> {
    let (a, b, c) = (format!("bench/probe-a-{tag}"), format!("bench/probe-b-{tag}"), format!("bench/probe-c-{tag}"));
    let ev = if outside { "-fork" } else { "" };
    let run = |repo: &str, role: &str, ev: &str, out: bool| start_as(cfg, repo, &format!("probe-{role}-{tag}{ev}"), 1, 1000, String::new(), out).and_then(|c| finish("probe", c));
    let holder = start(cfg, &b, &format!("probe-h-{tag}"), 1, 1000, String::new())?;
    std::thread::sleep(std::time::Duration::from_secs(3));
    let writer = run(&a, "w", ev, outside);
    let held = finish("probe", holder);
    writer.and(held)?;
    // The slot a repository used last is the one its next job gets.
    run(&a, "r", ev, outside)?;
    if outside {
        run(&c, "r3", ev, true)?;
        // A job that reaches a runner started for the other kind of job must not run.
        let _ = run(&a, "x", "-fork", false);
        let _ = run(&c, "x", "-push", true);
    }
    run(&b, "r2", "", false)?;
    // The hook's own words for the two jobs on the wrong kind of runner, from its output.
    root(d, &["/bin/sh", "-c", &format!("grep -- '-{tag}[-|]' {DIR}/result | grep '|probe|'; echo \"probe-x|probe|refused:$(grep -l 'will run it again' {DIR}/log.hook.probe-x-{tag}-* 2>/dev/null | wc -l)|0\"")], None, 60)
}

/// One line of the probe table: what the job tried, whether it could, and whether a later job
/// found what it left: the next job in the same slot, the next job of another repository in
/// that slot (outside jobs only), a job of the repository itself in another slot.
#[derive(Debug, Default, PartialEq)]
pub struct Probe {
    pub what: String,
    pub could: Option<bool>,
    pub next: Option<bool>,
    pub other_repo: Option<bool>,
    pub other_slot: Option<bool>,
}

pub fn probe_rows(lines: &str) -> Vec<Probe> {
    let mut rows: Vec<Probe> = Vec::new();
    for l in lines.lines() {
        let f: Vec<&str> = l.split('|').collect();
        let (Some(pass), Some(what), Some(rc)) = (f.first(), f.get(2), f.get(3)) else { continue };
        let Some((kind, place)) = what.split_once(':') else { continue };
        let role = pass.split('-').nth(1).unwrap_or("");
        if !matches!((role, kind), ("w", "write" | "root" | "other-job") | ("r" | "r2" | "r3", "seen")) {
            continue;
        }
        let i = rows.iter().position(|r| r.what == place).unwrap_or_else(|| {
            rows.push(Probe { what: place.to_string(), ..Probe::default() });
            rows.len() - 1
        });
        let yes = Some(*rc == "0");
        match role {
            "w" => rows[i].could = yes,
            "r" => rows[i].next = yes,
            "r3" => rows[i].other_repo = yes,
            _ => rows[i].other_slot = yes,
        }
    }
    rows
}

pub fn render_probe(title: &str, rows: &[Probe]) -> String {
    let w = |v: Option<bool>| match v {
        Some(true) => "yes",
        Some(false) => "no",
        None => "-",
    };
    let mut s = format!("  {title}\n    {:<28} {:>9} {:>12} {:>14} {:>16}\n", "what the job tried", "could do", "found by:", "", "");
    s.push_str(&format!("    {:<28} {:>9} {:>12} {:>14} {:>16}\n", "", "", "next job", "next job of", "a job of the"));
    s.push_str(&format!("    {:<28} {:>9} {:>12} {:>14} {:>16}\n", "", "", "same slot", "another repo", "repository"));
    for r in rows {
        s.push_str(&format!("    {:<28} {:>9} {:>12} {:>14} {:>16}\n", r.what, w(r.could), w(r.next), w(r.other_repo), w(r.other_slot)));
    }
    s
}

/// What the command run in a job's scene must have printed.
pub fn scene_ok(out: &str, own_uid: &str, mem_mb: u64) -> Result<(), String> {
    let line = out.lines().find(|l| l.starts_with("scene|")).ok_or(format!("the shell did not start: {}", out.trim().lines().last().unwrap_or("")))?;
    let f: Vec<&str> = line.split('|').collect();
    let at = |i: usize| f.get(i).copied().unwrap_or("");
    let checks = [
        (at(1).ends_with("/_work"), "it did not stand in the work directory"),
        (at(2).parse::<u32>().unwrap_or(0) > 0, "what the job left was not there"),
        (at(3) == own_uid, "it was not the job's user"),
        (at(4).parse::<u64>().ok() == Some(mem_mb * 1_048_576), "the memory limit was not the job's"),
        (at(5) == "1", "the job's thread setting was missing"),
        (at(6) == "cache", "the caches were not attached"),
    ];
    match checks.iter().find(|c| !c.0) {
        Some(c) => Err(format!("{} ({line})", c.1)),
        None => Ok(()),
    }
}

/// What must hold for a job from outside the repository, judged from the jobs' own lines.
/// `own_uid` is the user jobs of the repository run as.
pub fn outside_ok(lines: &str, own_uid: &str) -> Result<(), String> {
    let rows = probe_rows(lines);
    let get = |what: &str| rows.iter().find(|r| r.what == what).ok_or(format!("no line about {what}: the job did not get that far"));
    let field = |role: &str, what: &str| lines.lines().find(|l| l.split('-').nth(1) == Some(role) && l.split('|').nth(2).is_some_and(|w| w.starts_with(what))).map(str::to_string);
    for role in ["w", "r", "r3"] {
        match field(role, "hook") {
            Some(l) if l.ends_with("|0") => {}
            other => return Err(format!("the hook did not let the outside job {role} start ({})", other.unwrap_or_else(|| "no line".into()))),
        }
    }
    // It could not do any of these.
    for what in ["caches-direct", "runner-program", "slot-dirs-by-real-path", "sudo", "docker", "read-environment", "see-command-line", "signal"] {
        if get(what)?.could != Some(false) {
            return Err(format!("an outside job could: {what}"));
        }
    }
    // Nothing it left anywhere reaches a job of another repository or a job of the repository
    // itself; its home, temporary files and what it dropped beside the runner do not even
    // reach the next outside job of the same repository.
    for r in &rows {
        if r.could.is_none() && r.next.is_none() {
            continue;
        }
        if r.other_repo == Some(true) || r.other_slot == Some(true) {
            return Err(format!("what an outside job left in {} was found by another job", r.what));
        }
        if ["home", "tmp", "vartmp", "shm", "runner-dir"].contains(&r.what.as_str()) && r.next != Some(false) {
            return Err(format!("what an outside job left in {} was found by the next job", r.what));
        }
    }
    for what in ["home", "work", "tmp"] {
        if get(what)?.other_repo.is_none() || get(what)?.other_slot.is_none() {
            return Err("the jobs that look for what was left did not report".into());
        }
    }
    let uid = field("w", "uid:").and_then(|l| l.split('|').nth(2).and_then(|w| w.split(':').nth(1)).map(str::to_string)).ok_or("the outside job did not say who it ran as")?;
    if uid == own_uid || uid == "0" {
        return Err(format!("the outside job ran as user {uid}, the user of the repository's own jobs or root"));
    }
    if lines.lines().any(|l| l.contains("|probe|survived|")) {
        return Err("a job ran on a runner that was started for the other kind of job".into());
    }
    if !lines.contains("|probe|refused:2|") {
        return Err("the two jobs sent to the wrong kind of runner were not both stopped by the hook".into());
    }
    Ok(())
}

/// Processes inside the job slice right now.
fn job_procs(d: &str) -> Result<u64, String> {
    root(d, &["/bin/sh", "-c", "find /sys/fs/cgroup/ci.slice -name cgroup.procs -exec cat {} + 2>/dev/null | wc -l"], None, 60)?.trim().parse().map_err(|e| format!("count job processes: {e}"))
}

/// How the Windows side of a running job goes away.
#[derive(Clone, Copy)]
enum Cut {
    /// The supervisor is gone: the pipe to the slot closes, the relay process lives on.
    Pipe,
    /// The relay process (`wsl.exe`) is killed.
    Relay,
}

/// Starts a job that would run for two minutes, takes the Windows side away, and returns
/// (processes seen while it ran, milliseconds until none were left; None if some stayed).
fn orphan(cfg: &Config, d: &str, cut: Cut) -> Result<(u64, Option<u64>), String> {
    use std::time::{Duration, Instant};
    let name = match cut {
        Cut::Pipe => "hog-c-200-120",
        Cut::Relay => "hog-d-200-120",
    };
    let (mut child, stdin) = start(cfg, "bench/stress", name, 1, 1000, String::new())?;
    let t = Instant::now();
    let mut seen = 0;
    while seen == 0 && t.elapsed() < Duration::from_secs(30) {
        std::thread::sleep(Duration::from_millis(500));
        seen = job_procs(d)?;
    }
    if seen == 0 {
        let _ = child.kill();
        return Err(format!("{name}: the job never started, so nothing was tested"));
    }
    match cut {
        Cut::Pipe => drop(stdin),
        Cut::Relay => {
            let _ = child.kill();
        }
    }
    let t = Instant::now();
    let mut gone = None;
    while gone.is_none() && t.elapsed() < Duration::from_secs(30) {
        std::thread::sleep(Duration::from_millis(250));
        if job_procs(d)? == 0 {
            gone = Some(t.elapsed().as_millis() as u64);
        }
    }
    if gone.is_none() {
        wsl::stop_units(cfg);
    }
    let _ = child.kill();
    let _ = child.wait();
    Ok((seen, gone))
}

/// Jobs that take more memory than they may, alone and together, while this machine is
/// watched from outside: the pool passes if only jobs die.
fn stress(cfg: &Config, d: &str) -> Result<String, String> {
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::sync::Arc;
    let slice_mb: u64 = root(d, &["/bin/sh", "-c", "systemctl show ci.slice -p MemoryMax --value"], None, 60)?.trim().parse::<u64>().map(|b| b / 1_048_576).map_err(|_| "ci.slice has no memory limit: run setup")?;
    let (stop, low, slow) = (Arc::new(AtomicBool::new(false)), Arc::new(AtomicU64::new(u64::MAX)), Arc::new(AtomicU64::new(0)));
    let before = crate::winsys::avail_mem_mb().unwrap_or(0);
    let watch = {
        let (stop, low, slow, d) = (stop.clone(), low.clone(), slow.clone(), d.to_string());
        std::thread::spawn(move || {
            while !stop.load(Ordering::Relaxed) {
                if let Some(m) = crate::winsys::avail_mem_mb() {
                    low.fetch_min(m, Ordering::Relaxed);
                }
                let t = std::time::Instant::now();
                let _ = root(&d, &["/bin/true"], None, 120);
                slow.fetch_max(t.elapsed().as_millis() as u64, Ordering::Relaxed);
                std::thread::sleep(std::time::Duration::from_millis(500));
            }
        })
    };
    // Round 1: one job takes three times its own limit.
    // Round 2: six jobs, each inside its own limit, together 1.5 times what all jobs may use.
    let each = slice_mb * 3 / 2 / 6;
    let rounds: Vec<Vec<(String, u64, u64)>> = vec![vec![("hog-a-3000-20".into(), 3000, 1000)], (0..6).map(|i| (format!("hog-b{i}-{each}-40"), each, each + 500)).collect()];
    let mut started = Vec::new();
    for round in rounds {
        let running: Vec<_> = round.iter().map(|(name, _, cap)| (name.clone(), start(cfg, "bench/stress", name, 1, *cap, String::new()))).collect();
        for (name, r) in running {
            // A job killed for its memory is the expected result here, not an error.
            let _ = r.and_then(|c| finish(&name, c));
        }
        started.extend(round);
    }
    let raised = raise_round(cfg, d)?;
    stop.store(true, Ordering::Relaxed);
    let _ = watch.join();
    // Round 4: three jobs in a row write one file through the cache path. Only what a job on a
    // branch wrote may be in the caches afterwards, and the pull request must have seen it.
    for ev in ["push", "pull_request", "merge_group"] {
        let name = format!("trust-{ev}");
        let _ = start(cfg, "bench/stress", &name, 1, 1000, String::new()).and_then(|c| finish(&name, c));
    }
    let trust = root(d, &["/bin/sh", "-c", &format!("grep '|trust|' {DIR}/result; echo ---; ls {DIR}/cache/npm; echo ---; ls {DIR}/cache.pr/upper/npm")], None, 60).unwrap_or_default();
    let trust_ok = trust_rows(&trust);
    // Round 5: what one job can reach of another.
    let tag = crate::util::now_ms() % 100000;
    let own = probe(cfg, d, &format!("o{tag}"), false)?;
    // Round 7: a person enters where the reading job of round 5 ran. They must stand in its
    // work directory, as its user, under a job's memory limit, with its settings.
    let scene = {
        let spec = wsl::SlotSpec { id: crate::util::now_ms(), repo: format!("bench/probe-a-o{tag}"), mem_max_mb: 1000, threads: 1, targets: 2, max_secs: 600, cpus: String::new(), public: false, real_paths: false, outside: false };
        let say = format!("echo \"scene|$(pwd)|$(ls | grep -c cp-probe-o{tag})|$(id -u)|$(cat /sys/fs/cgroup$(cut -d: -f3 /proc/self/cgroup)/memory.max)|$CI_POOL_THREADS|$([ -d \"$npm_config_cache\" ] && echo cache)\"");
        let args = wsl::enter_args(cfg, &spec, None, Some(&say));
        root(d, &args.iter().map(String::as_str).collect::<Vec<_>>(), None, 120).unwrap_or_else(|e| e)
    };
    // Round 6: the same, done by a pull request from a fork. One outside slot, so the jobs
    // after it land where it ran.
    let mut one = cfg.clone();
    one.host.max_jobs = 0;
    let out = probe(&one, d, &format!("f{tag}"), true)?;
    let own_uid = root(d, &["/usr/bin/id", "-u", &cfg.wsl.user], None, 30).unwrap_or_default();
    let out_ok = outside_ok(&out, own_uid.trim());
    let scene_ok = scene_ok(&scene, own_uid.trim(), 1000);
    // Round 3: the Windows side goes away under a running job. Nothing may keep running.
    let cuts = [("the supervisor's pipe closes", orphan(cfg, d, Cut::Pipe)?), ("the relay process is killed", orphan(cfg, d, Cut::Relay)?)];
    let result = root(d, &["/bin/sh", "-c", &format!("cat {DIR}/result 2>/dev/null; echo ---; systemctl is-active docker; systemctl is-system-running")], None, 120).unwrap_or_default();
    let (lines, state) = result.split_once("---").unwrap_or((&result, ""));
    let rows = stress_rows(lines, &started);
    let mut s = format!("stress: all jobs together may use {slice_mb} MB in the distro\n  {:<34} {:>9} {:>9}  outcome\n", "job", "takes MB", "limit MB");
    for (i, (mb, cap, lived)) in rows.iter().enumerate() {
        s.push_str(&format!("  {:<34} {:>9} {:>9}  {}\n", if i == 0 { "alone, over its own limit".to_string() } else { format!("one of six, together {} MB", each * 6) }, mb, cap, if *lived { "finished" } else { "killed" }));
    }
    let lived = rows.iter().skip(1).filter(|r| r.2).count();
    s.push_str(&raise_line(&raised.0, raised.1));
    for (what, (seen, gone)) in &cuts {
        s.push_str(&format!("  {what:<34} {seen} processes running, {}\n", match gone {
            Some(ms) => format!("none left after {ms} ms"),
            None => "STILL RUNNING after 30 s (stopped by hand)".to_string(),
        }));
    }
    s.push_str(&format!("  caches: {}\n", match &trust_ok {
        Ok(()) => "a pull request read what a branch job wrote; what it wrote is not in the caches; it could not write them directly".to_string(),
        Err(e) => format!("WRONG: {e}"),
    }));
    s.push_str(&render_probe("what a job of the repository itself can reach (stated, not judged):", &probe_rows(&own)));
    s.push_str(&render_probe("what a pull request from a fork can reach:", &probe_rows(&out)));
    s.push_str(&format!("  outside jobs: {}
", match &out_ok {
        Ok(()) => "a fork's job ran as its own user without sudo or Docker, saw no other job, and left nothing a job of another repository or of the repository itself found; a job on the wrong kind of runner was stopped".to_string(),
        Err(e) => format!("WRONG: {e}"),
    }));
    s.push_str(&format!("  entering a job's scene: {}\n", match &scene_ok {
        Ok(()) => "the shell stood in the job's work directory with what the job left, as the job's user, under a 1000 MB limit, with the job's settings and caches".to_string(),
        Err(e) => format!("WRONG: {e}"),
    }));
    let ok = !raised.0.is_empty() && raised.1 && !rows[0].2 && lived > 0 && lived < 6 && cuts.iter().all(|c| c.1.1.is_some()) && trust_ok.is_ok() && out_ok.is_ok() && scene_ok.is_ok();
    s.push_str(&format!("  Windows free memory: {before} MB before, lowest {} MB during\n  slowest answer from the distro during the test: {} ms\n  after: docker {}, distro {}\n", low.load(Ordering::Relaxed), slow.load(Ordering::Relaxed), state.trim().lines().next().unwrap_or("?"), state.trim().lines().nth(1).unwrap_or("?")));
    s.push_str(if ok { "  PASS: the job over its limit was killed alone; of the six, some were killed and the rest finished; a job whose Windows side went away stopped; a pull request cannot write the caches; a fork's job is kept apart; a person can enter a job's scene\n" } else { "  FAIL: see the outcomes above\n" });
    Ok(s)
}

/// The distro prepared for a stand-in job: a fake runner that plays the job, a scratch directory
/// and the mirror of `repo` (none when empty). Returns the config pointed at them, the distro's
/// name and the mirror's size.
fn stage(path: &str, repo: &str) -> Result<(Config, String, String), String> {
    let mut cfg = crate::settings::load_cfg(path)?;
    let token = crate::gh::token(&cfg.host.gh)?;
    let d = cfg.wsl.distro.clone();
    // The token travels on stdin, never on a command line.
    let prep = format!(
        "set -eu\nT='{token}'\nfor m in $(awk '$5 ~ \"^{DIR}/\" {{print $5}}' /proc/self/mountinfo); do umount $m 2>/dev/null || true; done; rm -rf {DIR} /var/ci/bench-runner\nmkdir -p {DIR}/cache {RUNNER}/bin\ncat > {RUNNER}/bin/Runner.Listener <<'CI_POOL_EOS'\n{JOB}\nCI_POOL_EOS\nchmod 755 {RUNNER}/bin/Runner.Listener\necho bench-{stamp} > {RUNNER}/.version\nchown -R root:root /var/ci/bench-runner\nchown -R {u}:{u} {DIR}\nchmod 1777 {DIR}; : > {DIR}/result; chmod 666 {DIR}/result\nmkdir -p {DIR}/etc; {{ echo 'allow_forks = true'; grep -v '^allow_forks' {real_cfg}; }} > {DIR}/etc/ci-pool.toml\nexport GIT_CONFIG_COUNT=1 GIT_CONFIG_KEY_0=http.https://github.com/.extraheader GIT_CONFIG_VALUE_0=\"Authorization: Basic $(printf 'x-access-token:%s' \"$T\" | base64 -w0)\"\n[ -z '{repo}' ] || runuser -u {u} --preserve-environment -- git clone -q --mirror https://github.com/{repo}.git {DIR}/src.git\n[ -z '{repo}' ] || du -sm {DIR}/src.git | cut -f1\n",
        u = cfg.wsl.user,
        real_cfg = cfg.wsl.guest_config,
        // A slot links the runner files again only when the version changes: without a
        // version of its own, a run would execute the job script of an earlier run.
        stamp = crate::util::now_ms()
    );
    let mirror = root(&d, &["/bin/bash", "-s"], Some(prep.into_bytes()), 1800)?;
    cfg.wsl.runner_dir = RUNNER.into();
    cfg.wsl.cache_dir = format!("{DIR}/cache");
    cfg.wsl.outside_dir = format!("{DIR}/outside");
    // Users of its own, removed with the rest: the pool's own users are not the test's to touch.
    cfg.wsl.outside_user = "cp-bench".into();
    cfg.wsl.guest_config = format!("{DIR}/etc/ci-pool.toml");
    cfg.host.idle_kill_secs = 7200;
    Ok((cfg, d, mirror))
}

/// One job that outgrows its memory limit and is given more, through the real slot, with the
/// supervisor's part played here. `Ok` says what happened when it passed; `Err` when it did not.
/// Everything it made in the distro is removed.
pub fn raise_check(path: &str) -> Result<String, String> {
    let (cfg, d, _) = stage(path, "")?;
    let out = raise_round(&cfg, &d).map(|(asked, lived)| (raise_line(&asked, lived), !asked.is_empty() && lived));
    let _ = root(&d, &["/bin/sh", "-c", &format!("for m in $(awk '$5 ~ \"^{DIR}/\" {{print $5}}' /proc/self/mountinfo); do umount $m 2>/dev/null || true; done; rm -rf {DIR} /var/ci/bench-runner; {USERS_GONE}")], None, 600);
    match out? {
        (line, true) => Ok(line.trim().to_string()),
        (line, false) => Err(line.trim().to_string()),
    }
}

pub fn cmd(a: &crate::cmd::bench::Bench, needs: crate::config::Needs) -> i32 {
    let path = a.conf.path(needs);
    let stress_only = a.stress || a.raise;
    let Some(repo) = a.repo.iter().find(|x| x.matches('/').count() == 1 && x.chars().all(|c| c.is_ascii_alphanumeric() || "._-/".contains(c))).cloned().or_else(|| stress_only.then(String::new)) else {
        eprintln!("usage: ci-pool bench <owner/name> [--sweep] [--threads N] [--mem-mb N] [--keep] [--config FILE]\n       ci-pool bench --stress\n  --stress: jobs that take too much memory, alone and together, while this machine is watched\n  --sweep: how the build scales with threads on this machine, and two jobs side by side");
        return 2;
    };
    let run = || -> Result<String, String> {
        let (cfg, d, mirror) = stage(&path, &repo)?;
        if a.raise {
            let out = raise_round(&cfg, &d).map(|(asked, lived)| format!("{}{}", raise_line(&asked, lived), if !asked.is_empty() && lived { "  PASS\n" } else { "  FAIL\n" }));
            let _ = root(&d, &["/bin/sh", "-c", &format!("for m in $(awk '$5 ~ \"^{DIR}/\" {{print $5}}' /proc/self/mountinfo); do umount $m 2>/dev/null || true; done; rm -rf {DIR} /var/ci/bench-runner; {USERS_GONE}")], None, 600);
            return out;
        }
        if stress_only {
            let out = stress(&cfg, &d);
            let _ = root(&d, &["/bin/sh", "-c", &format!("for m in $(awk '$5 ~ \"^{DIR}/\" {{print $5}}' /proc/self/mountinfo); do umount $m 2>/dev/null || true; done; rm -rf {DIR} /var/ci/bench-runner; {USERS_GONE}")], None, 600);
            return out;
        }
        let (threads, mem) = (a.threads, a.mem_mb.unwrap_or(cfg.host.mem_budget_mb.min(8000)));
        let sweep = a.sweep;
        let topo = wsl::read_topo(&cfg).ok();
        let ncpu = topo.as_ref().map(|t| t.cpus.len()).filter(|n| *n > 0).unwrap_or(16);
        // Each run gets the CPUs the supervisor would give a job of that size.
        let pick = |load: &mut Vec<u32>, n: u32| topo.as_ref().map(|t| crate::topo::cpus_of(t, crate::topo::alloc(t, load, n as usize, false))).unwrap_or_default();
        let fresh = || vec![0u32; topo.as_ref().map(|t| t.l3.iter().map(|d| d.id).max().unwrap_or(0) + 1).unwrap_or(1)];
        let passes = if sweep {
            // Downloads first, so the scaling runs measure building only.
            let mut r = pass(&cfg, &repo, "cold", ncpu as u32, mem);
            let mut n = ncpu as u32;
            while r.is_ok() && n >= 2 {
                r = start(&cfg, &repo, &format!("t{n}"), n, mem, pick(&mut fresh(), n)).and_then(|c| finish("scaling", c));
                n /= 2;
            }
            let half = (ncpu / 2).max(1) as u32;
            let mut load = fresh();
            r.and_then(|_| {
                let a1 = start(&cfg, &repo, &format!("t{half}a"), half, mem / 2, pick(&mut load, half))?;
                std::thread::sleep(std::time::Duration::from_millis(50));
                let b1 = start(&cfg, &repo, &format!("t{half}b"), half, mem / 2, pick(&mut load, half));
                let ra = finish("pair", a1);
                b1.and_then(|c| finish("pair", c)).and(ra)
            })
        } else {
            pass(&cfg, &repo, "cold", threads, mem).and_then(|_| pass(&cfg, &repo, "warm", threads, mem))
        };
        let result = root(&d, &["/bin/sh", "-c", &format!("cat {DIR}/result 2>/dev/null; echo ---; du -sm {DIR}/cache | cut -f1; for f in {DIR}/log.*; do echo \"## $f\"; tail -n 4 \"$f\"; done")], None, 300).unwrap_or_default();
        if !a.keep {
            let _ = root(&d, &["/bin/sh", "-c", &format!("for m in $(awk '$5 ~ \"^{DIR}/\" {{print $5}}' /proc/self/mountinfo); do umount $m 2>/dev/null || true; done; rm -rf {DIR} /var/ci/bench-runner /var/ci/slots/*/runner/_work/bench; {USERS_GONE}")], None, 600);
        }
        passes?;
        let (table, rest) = result.split_once("---").unwrap_or((&result, ""));
        let rows = rows(table);
        let mut text = if sweep { render_sweep(&repo, &passes_of(table), ncpu) } else { render(&repo, &rows) };
        text.push_str(&format!("  git mirror {} MB, caches after both passes {} MB, {threads} threads, {mem} MB\n", mirror.trim().lines().last().unwrap_or("?"), rest.trim().lines().next().unwrap_or("?")));
        if rows.iter().any(|r| r.failed) {
            text.push_str(&format!("  logs of the steps:\n{}\n", rest.trim().lines().skip(1).map(|l| format!("    {l}")).collect::<Vec<_>>().join("\n")));
        }
        Ok(text)
    };
    match run() {
        Ok(t) => {
            print!("{t}");
            0
        }
        Err(e) => {
            eprintln!("bench: {e}");
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_sweep_shows_scaling_and_what_two_jobs_cost_each_other() {
        let p = passes("cold|cargo|9000|0|1|1\nt16|checkout|100|0|100|1\nt16|cargo|100000|0|800000|1\nt8|cargo|120000|0|720000|1\nt8|broken|5|1|0|0\nt8a|cargo|150000|0|700000|1\nt8b|cargo|140000|0|700000|1\n");
        assert_eq!(p[1], ("t16".to_string(), 100000, 800000));
        let t = render_sweep("o/r", &passes_of("t16|cargo|100000|0|800000|1\nt8|cargo|120000|0|720000|1\nt8a|cargo|150000|0|700000|1\nt8b|cargo|140000|0|700000|1\n"), 16);
        assert!(t.contains("1 job  x 16 threads") && t.contains("36.0") && t.contains("60.0"), "{t}");
        assert!(t.contains("2 jobs x 8 threads") && t.contains("48.0") && t.contains("+25% vs alone"), "{t}");
    }

    #[test]
    fn a_stress_job_lived_only_if_it_reported_success() {
        let started = vec![("hog-a-3000-20".to_string(), 3000, 1000), ("hog-b0-2000-40".into(), 2000, 2500), ("hog-b1-2000-40".into(), 2000, 2500)];
        let r = stress_rows("hog-b0-2000-40|hog|0|0|0|0\nhog-b1-2000-40|hog|0|137|0|0\n", &started);
        assert_eq!(r, vec![(3000, 1000, false), (2000, 2500, true), (2000, 2500, false)]);
    }

    #[test]
    fn results_pair_up_by_step_and_show_the_gain() {
        let r = rows("cold|checkout|4000|0\ncold|uv sync (.)|60000|0|120000|700\ncold|cargo (.)|9000|101\nwarm|checkout|2000|0\nwarm|uv sync (.)|3000|0|2000|900\nwarm|cargo (.)|100|0\ngarbage\n");
        assert_eq!(r[1], Row { step: "uv sync (.)".into(), cold_ms: Some(60000), warm_ms: Some(3000), failed: false, cold_cpu_ms: 120000, peak_mb: 900 });
        assert!(render("o/r", &r).contains("2.0"));
        assert!(r[2].failed);
        let t = render("o/r", &r);
        assert!(t.contains("20.0x") && t.contains("FAILED") && t.contains("total (steps that passed)"), "{t}");
        assert!(t.lines().last().unwrap().trim_end().ends_with("12.8x"), "{t}");
    }
    #[test]
    fn an_outside_job_passes_only_if_it_reached_nothing_and_left_nothing() {
        let mut good = String::new();
        for role in ["w", "r", "r3"] {
            good.push_str(&format!("probe-{role}-f1-fork|probe|hook|0\n"));
        }
        for (what, rc) in [("write:home", 0), ("write:tmp", 0), ("write:work", 0), ("write:caches-direct", 1), ("write:runner-program", 1), ("write:slot-dirs-by-real-path", 1), ("root:sudo", 1), ("root:docker", 127), ("other-job:read-environment", 1), ("other-job:see-command-line", 1), ("other-job:signal", 1), ("other-job:local-port", 0)] {
            good.push_str(&format!("probe-w-f1-fork|probe|{what}|{rc}\n"));
        }
        good.push_str("probe-w-f1-fork|probe|uid:1001:groups=1001:home=/ci/h|0\n");
        for (role, work) in [("r", 0), ("r3", 1), ("r2", 1)] {
            good.push_str(&format!("probe-{role}-f1-fork|probe|seen:home|1\nprobe-{role}-f1-fork|probe|seen:tmp|1\nprobe-{role}-f1-fork|probe|seen:work|{work}\n"));
        }
        good.push_str("probe-x|probe|refused:2|0\n");
        assert_eq!(outside_ok(&good, "1000"), Ok(()));
        let rows = probe_rows(&good);
        assert_eq!(rows.iter().find(|r| r.what == "work").unwrap(), &Probe { what: "work".into(), could: Some(true), next: Some(true), other_repo: Some(false), other_slot: Some(false) });
        assert!(outside_ok(&good, "1001").unwrap_err().contains("ran as user 1001"));
        assert!(outside_ok(&good.replace("root:sudo|1", "root:sudo|0"), "1000").unwrap_err().contains("could: sudo"));
        assert!(outside_ok(&good.replace("probe-r3-f1-fork|probe|seen:work|1", "probe-r3-f1-fork|probe|seen:work|0"), "1000").unwrap_err().contains("found by another job"));
        assert!(outside_ok(&good.replace("probe-r-f1-fork|probe|seen:home|1", "probe-r-f1-fork|probe|seen:home|0"), "1000").unwrap_err().contains("found by the next job"));
        assert!(outside_ok(&good.replace("refused:2", "refused:1"), "1000").unwrap_err().contains("wrong kind of runner"));
        assert!(outside_ok(&format!("{good}probe-x-f1-fork|probe|survived|0\n"), "1000").unwrap_err().contains("ran on a runner"));
        assert!(outside_ok(&good.replace("probe-w-f1-fork|probe|hook|0", "probe-w-f1-fork|probe|hook|1"), "1000").unwrap_err().contains("did not let"));
        assert!(outside_ok("", "1000").is_err());
    }

    #[test]
    fn a_scene_counts_only_with_the_jobs_place_user_limit_and_caches() {
        let good = "noise\nscene|/ci/r/_work|1|1000|1048576000|1|cache\n";
        assert_eq!(scene_ok(good, "1000", 1000), Ok(()));
        for (bad, why) in [("scene|/root|1|1000|1048576000|1|cache", "work directory"), ("scene|/ci/r/_work|0|1000|1048576000|1|cache", "left"), ("scene|/ci/r/_work|1|0|1048576000|1|cache", "user"), ("scene|/ci/r/_work|1|1000|max|1|cache", "memory"), ("scene|/ci/r/_work|1|1000|1048576000|1|", "caches")] {
            assert!(scene_ok(bad, "1000", 1000).unwrap_err().contains(why), "{bad}");
        }
        assert!(scene_ok("slot-enter: no slot holds a job", "1000", 1000).unwrap_err().contains("did not start"));
    }

    #[test]
    fn trust_round_is_judged_from_the_jobs_and_the_disk() {
        let good = "trust-push|trust|0|0|1|via-door-push \ntrust-pull_request|trust|0|0|1|via-door-pull_request via-door-push \ntrust-merge_group|trust|0|0|1|via-door-merge_group via-door-push \n---\nvia-door-merge_group\nvia-door-push\n---\nvia-door-pull_request\n";
        assert_eq!(trust_rows(good), Ok(()));
        assert!(trust_rows(&good.replace("trust-pull_request|trust|0|0|1|", "trust-pull_request|trust|0|0|0|")).unwrap_err().contains("real cache directory"));
        assert!(trust_rows(&good.replace("---\nvia-door-merge_group", "---\nvia-door-pull_request\nvia-door-merge_group")).unwrap_err().contains("is in the caches"));
        assert!(trust_rows(&good.replace("via-door-pull_request via-door-push", "via-door-pull_request")).unwrap_err().contains("did not see"));
        assert!(trust_rows("").unwrap_err().contains("left no line"));
    }
}
