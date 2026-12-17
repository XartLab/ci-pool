use crate::config::{self, Config};
#[allow(unused_imports)]
pub use crate::admit::{decide, head_repo, outside};
use crate::sched;
use crate::util::PROTO;
use serde_json::Value;
use std::fs;
use std::io::{Read, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::Path;

const DEFAULT_CONFIG: &str = "/etc/ci-pool/ci-pool.toml";
const CONFIG_PREFIX: &str = "/etc/ci-pool/";
const HOOK_PREFIX: &str = "/opt/ci/bin/";
const MAX_CONFIG_BYTES: u64 = 1 << 20;

fn meminfo_mb(key: &str) -> u64 {
    let text = fs::read_to_string("/proc/meminfo").unwrap_or_default();
    text.lines().find_map(|l| l.strip_prefix(key)?.strip_prefix(':')?.split_whitespace().next()?.parse::<u64>().ok()).unwrap_or(0) / 1024
}

pub fn plain_slice(s: &str) -> bool {
    !s.is_empty() && s.ends_with(".slice") && s.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
}

/// Run by the supervisor when the last job has gone: give the page cache the jobs left behind
/// back to the host. WSL's own reclaim only starts after the VM has been idle for minutes.
pub fn reclaim(slice: String) -> i32 {
    let slice = slice.clone();
    if !plain_slice(&slice) {
        eprintln!("reclaim: --slice must be a plain slice name");
        return 2;
    }
    let (avail, cached) = (meminfo_mb("MemAvailable"), meminfo_mb("Cached"));
    let slice_mb = crate::slot::reclaim_cgroup(&Path::new("/sys/fs/cgroup").join(&slice)) / 1_048_576;
    let _ = fs::write("/proc/sys/vm/drop_caches", "1");
    let _ = fs::write("/proc/sys/vm/compact_memory", "1");
    println!("reclaim slice_freed_mb={slice_mb} cached_mb={cached}->{} avail_mb={avail}->{}", meminfo_mb("Cached"), meminfo_mb("MemAvailable"));
    0
}

/// The numeric user id of `name` in the text of a passwd file.
fn uid_of(passwd: &str, name: &str) -> Option<u32> {
    passwd.lines().map(|l| l.split(':').collect::<Vec<_>>()).find(|f| f.first() == Some(&name))?.get(2)?.parse().ok()
}

/// Printed for `ci-pool doctor`: one line per check, `PASS|WARN|FAIL <what>` and, when it is not
/// a pass, how to fix it.
pub fn check() -> i32 {
    let cfg = match config::load(DEFAULT_CONFIG) {
        Ok(c) => c,
        Err(e) => {
            println!("FAIL guest config: {e} | start the supervisor once, it writes this file");
            return 0;
        }
    };
    let w = &cfg.wsl;
    let line = |ok: bool, bad: &str, what: String, fix: &str| println!("{} {what}{}", if ok { "PASS" } else { bad }, if ok { String::new() } else { format!(" | {fix}") });
    let active = |unit: &str| crate::prog::systemctl().args(["is-active", "--quiet", unit]).status().map(|s| s.success()).unwrap_or(false);
    let listener = Path::new(&w.runner_dir).join("bin/Runner.Listener");
    line(listener.exists(), "FAIL", format!("runner package at {}", w.runner_dir), "unpack actions/runner there and point wsl.runner_dir at it");
    line(w.hook.is_empty() || Path::new(&w.hook).is_file(), "FAIL", format!("job-start hook {}", w.hook), "run: ci-pool guest-install");
    line(Path::new(crate::stamp::HOOK_DIR).join("post-checkout").is_file(), "WARN", "checkout hook that keeps unchanged files' build times".into(), "unchanged code is rebuilt on every job: run ci-pool guest-install");
    line(Path::new("/sys/fs/cgroup/cgroup.controllers").exists(), "FAIL", "cgroup v2".into(), "this pool needs the unified cgroup hierarchy");
    line(Path::new("/sys/fs/cgroup/system.slice/memory.reclaim").exists(), "WARN", "kernel supports memory.reclaim".into(), "page cache is only dropped when the pool empties");
    line(active("docker"), "WARN", "docker is running".into(), "jobs that use containers will fail: systemctl enable --now docker");
    line(fs::read_to_string("/etc/passwd").map(|p| p.lines().any(|l| l.split(':').next() == Some(w.user.as_str()))).unwrap_or(false), "FAIL", format!("user {}", w.user), "create it, see deploy/provision.sh");
    for d in [&w.slots_dir, &w.cache_dir] {
        line(Path::new(d).is_dir(), "WARN", format!("directory {d}"), "created on first job; if that fails check permissions");
    }
    let passwd = fs::read_to_string("/etc/passwd").unwrap_or_default();
    if let Some(uid) = uid_of(&passwd, &w.user) {
        let foreign = crate::gc::foreign_kept(Path::new(&w.slots_dir), uid);
        let what = match foreign.first() {
            None => format!("what idle slots keep of earlier jobs belongs to {}", w.user),
            Some((_, f)) => format!("{} idle slot(s) keep files {} does not own, first {}", foreign.len(), w.user, f.display()),
        };
        line(foreign.is_empty(), "WARN", what, "a job in that slot cannot change them (pnpm: ERR_PNPM_CMD_SHIM_CHMOD); a slot hands what it keeps to the job's user when its next job starts, so update the pool (ci-pool setup) and let a job run there, or remove them now, in the distro: /opt/ci/bin/ci-pool guest-forget <owner/name>");
    }
    let mut faults = crate::domain::faults(Path::new(&w.slots_dir));
    faults.extend(crate::domain::faults(Path::new(&w.outside_dir)));
    if faults.is_empty() {
        line(true, "FAIL", "no work directory fault or unfinished cleanup recorded in either slot pool".into(), "");
    }
    for (slot, note) in &faults {
        println!("FAIL slot {}: {note}", slot.display());
    }
    let fstype = fs_type(&w.cache_dir);
    line(matches!(fstype.as_str(), "xfs" | "btrfs"), "WARN", format!("{} is on {fstype}, which can clone files", w.cache_dir), "caches are copied into jobs instead of cloned: run deploy/volume.sh");
    let overlay = fs::read_to_string("/proc/filesystems").unwrap_or_default().lines().any(|l| l.ends_with("\toverlay"));
    line(overlay, "FAIL", "the kernel has overlayfs, so pull requests read the caches without writing them".into(), "modprobe overlay (Docker loads it; without it no job starts)");
    for l in isolation(&cfg, &Facts::read(&cfg)) {
        println!("{l}");
    }
    let same = fs::metadata(&w.cache_dir).ok().map(|m| std::os::unix::fs::MetadataExt::dev(&m)) == fs::metadata(&w.slots_dir).ok().map(|m| std::os::unix::fs::MetadataExt::dev(&m))
        && fs::metadata(&w.runner_dir).ok().map(|m| std::os::unix::fs::MetadataExt::dev(&m)) == fs::metadata(&w.slots_dir).ok().map(|m| std::os::unix::fs::MetadataExt::dev(&m));
    line(same, "WARN", "runner package, slots and caches share one filesystem".into(), "each slot copies the 400 MB runner package instead of linking it: run deploy/volume.sh");
    let mounted: Vec<String> = fs::read_to_string("/proc/mounts").unwrap_or_default().lines().filter_map(|l| l.split_whitespace().nth(1).map(str::to_string)).filter(|m| m.starts_with("/mnt/") && m.len() == 6).collect();
    line(mounted.is_empty(), "WARN", "jobs cannot reach the Windows drives".into(), &format!("jobs can read and write {mounted:?}: apply deploy/provision.sh and restart the distro"));
    0
}

/// What decides how far one job is kept from another, read from this distro.
pub struct Facts {
    /// The user of the repository's own jobs can become root without a password.
    pub sudo: bool,
    /// That user may talk to the Docker daemon, which runs as root.
    pub docker_group: bool,
    pub useradd: bool,
    pub overlay: bool,
}

impl Facts {
    fn read(cfg: &Config) -> Facts {
        let run = |cmd: &str, args: &[&str]| crate::prog::other(cmd).args(args).output().ok();
        let u = cfg.wsl.user.as_str();
        Facts {
            sudo: run("runuser", &["-u", u, "--", "sudo", "-n", "true"]).map(|o| o.status.success()).unwrap_or(false),
            docker_group: run("id", &["-nG", u]).map(|o| String::from_utf8_lossy(&o.stdout).split_whitespace().any(|g| g == "docker")).unwrap_or(false),
            useradd: Path::new("/usr/sbin/useradd").exists(),
            overlay: fs::read_to_string("/proc/filesystems").unwrap_or_default().lines().any(|l| l.ends_with("\toverlay")),
        }
    }
}

/// The doctor's lines about who is kept from whom: the state as it is, not as it should be.
pub fn isolation(cfg: &Config, f: &Facts) -> Vec<String> {
    let w = &cfg.wsl;
    let mut out = Vec::new();
    // People with write access are trusted with the machine's CI user; this line says how far.
    out.push(match (f.sudo, f.docker_group) {
        (false, false) => format!("PASS isolation, the repository's own jobs: user {} cannot become root; one job is kept from another by file permissions and its own view of the files", w.user),
        (sudo, _) => format!(
            "PASS isolation, the repository's own jobs: user {} is root in the distro ({}); a job of someone with write access can reach other jobs, the caches and the distro. That is as far as write access is trusted; what is kept apart among them (caches of pull requests, /tmp, the slot directory) holds against mistakes",
            w.user,
            if sudo { "sudo without a password" } else { "member of the docker group" }
        ),
    });
    if !cfg.allow_forks {
        out.push("PASS isolation, pull requests from forks: refused (allow_forks = false)".into());
        return out;
    }
    let missing: Vec<&str> = [(!f.useradd, "/usr/sbin/useradd (dnf install shadow-utils)"), (!f.overlay, "overlayfs (modprobe overlay)"), (w.job_root.is_empty(), "wsl.job_root")].iter().filter(|m| m.0).map(|m| m.1).collect();
    if missing.is_empty() {
        out.push(format!("PASS isolation, pull requests from forks: each runs as a user of its own ({}N, in no group, unable to gain rights), with a home that is new every time and work and caches under {} that only jobs of the same repository reuse", w.outside_user, w.outside_dir));
        out.push("WARN isolation, pull requests from forks: they share this machine's network | a fork's job can connect to ports other jobs open on localhost and to whatever the distro can reach; do not serve forks of a repository whose jobs start services with secrets, or keep allow_forks = false".into());
    } else {
        out.push(format!("FAIL isolation, pull requests from forks: allow_forks = true but this distro lacks {} | no fork job can start until it is there", missing.join(", ")));
    }
    out
}

/// Filesystem type of the mount that holds `path`.
fn fs_type(path: &str) -> String {
    let mounts = fs::read_to_string("/proc/mounts").unwrap_or_default();
    fs_type_in(&mounts, path)
}

fn fs_type_in(mounts: &str, path: &str) -> String {
    mounts
        .lines()
        .filter_map(|l| {
            let mut f = l.split_whitespace();
            let (_, at, ty) = (f.next()?, f.next()?, f.next()?);
            (path == at || at == "/" || path.starts_with(&format!("{at}/"))).then_some((at.len(), ty))
        })
        .max_by_key(|(n, _)| *n)
        .map(|(_, ty)| ty.to_string())
        .unwrap_or_else(|| "unknown".into())
}

pub fn info() -> i32 {
    println!("proto={PROTO} version={}", env!("CARGO_PKG_VERSION"));
    0
}

fn plain_path(p: &str, prefix: &str) -> bool {
    p.starts_with(prefix) && !p.contains("..") && !p.contains('\n')
}

fn write_atomic(path: &str, data: &[u8], mode: u32) -> std::io::Result<()> {
    if let Some(d) = Path::new(path).parent() {
        fs::create_dir_all(d)?;
    }
    let tmp = format!("{path}.tmp");
    {
        let mut f = fs::OpenOptions::new().write(true).create(true).truncate(true).mode(mode).open(&tmp)?;
        f.write_all(data)?;
        f.sync_all()?;
    }
    fs::set_permissions(&tmp, fs::Permissions::from_mode(mode))?;
    fs::rename(&tmp, path)
}

pub fn config() -> i32 {
    let mut text = String::new();
    if std::io::stdin().take(MAX_CONFIG_BYTES).read_to_string(&mut text).is_err() {
        eprintln!("guest-config: stdin is not utf-8 text");
        return 1;
    }
    let cfg = match config::parse(&text) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("guest-config: invalid config: {e}");
            return 2;
        }
    };
    if !plain_path(&cfg.wsl.guest_config, CONFIG_PREFIX) {
        eprintln!("guest-config: wsl.guest_config must be a plain path under {CONFIG_PREFIX}");
        return 3;
    }
    match write_atomic(&cfg.wsl.guest_config, text.as_bytes(), 0o644) {
        Ok(()) => {
            println!("guest-config: wrote {}", cfg.wsl.guest_config);
            0
        }
        Err(e) => {
            eprintln!("guest-config: {e}");
            4
        }
    }
}

pub fn hook_script(cfg: &Config) -> String {
    format!("#!/bin/bash\nexec {} hook-start\n", cfg.wsl.bin)
}

pub fn install() -> i32 {
    let cfg = match config::load(DEFAULT_CONFIG) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("guest-install: {e}");
            return 2;
        }
    };
    if !plain_path(&cfg.wsl.hook, HOOK_PREFIX) {
        eprintln!("guest-install: wsl.hook must be a plain path under {HOOK_PREFIX}");
        return 3;
    }
    let hooks = write_atomic(&format!("{}/post-checkout", crate::stamp::HOOK_DIR), crate::stamp::HOOK.as_bytes(), 0o755);
    match hooks.and_then(|_| write_atomic(&cfg.wsl.hook, hook_script(&cfg).as_bytes(), 0o755)) {
        Ok(()) => {
            println!("guest-install: wrote {}", cfg.wsl.hook);
            0
        }
        Err(e) => {
            eprintln!("guest-install: {e}");
            4
        }
    }
}

/// Ends the runner and never returns. A hook that only fails does not stop a job: the runner
/// still runs its `always()` steps and the pre-scripts of its actions. But the worker waits
/// for the hook, so nothing of the job runs while this process lives. Killing the listener
/// ends the slot, and the slot's cgroup takes this process with it.
/// (The reasoning is vmon's job gate: stencil-hq/vibemon driver/src/ci/gate.rs, MIT.)
fn stop_runner() -> ! {
    // Only this job's runner: other slots run the same program as the same user. It is the
    // nearest listener above this process; without one, the process that started the hook.
    let parent = |pid: i32| -> Option<i32> { fs::read_to_string(format!("/proc/{pid}/stat")).ok()?.rsplit_once(')')?.1.split_whitespace().nth(1)?.parse().ok() };
    let is_listener = |pid: i32| fs::read_to_string(format!("/proc/{pid}/comm")).map(|c| c.trim() == "Runner.Listener").unwrap_or(false);
    let first = parent(std::process::id() as i32).unwrap_or(0);
    let mut pid = first;
    while pid > 1 && !is_listener(pid) {
        pid = parent(pid).unwrap_or(0);
    }
    for p in [pid, first] {
        if p > 1 {
            // SAFETY: kill takes no pointers; a pid that is gone only returns an error.
            unsafe { libc::kill(p, libc::SIGKILL) };
        }
    }
    loop {
        std::thread::sleep(std::time::Duration::from_secs(3600));
    }
}

pub fn hook_start() -> i32 {
    let repo = match std::env::var("GITHUB_REPOSITORY") {
        Ok(r) if !r.is_empty() => r,
        _ => {
            println!("::error::ci-pool refused this run: the runner did not say which repository it is for");
            stop_runner();
        }
    };
    let event = std::env::var("GITHUB_EVENT_NAME").unwrap_or_default();
    let path = std::env::var("CI_POOL_CONFIG").unwrap_or_else(|_| DEFAULT_CONFIG.to_string());
    let cfg = match config::load(&path) {
        Ok(c) => c,
        Err(e) => {
            println!("::error::ci-pool refused this run: it cannot read {path}: {e}");
            stop_runner();
        }
    };
    let payload = std::env::var("GITHUB_EVENT_PATH").ok().and_then(|p| fs::read(p).ok()).and_then(|b| serde_json::from_slice::<Value>(&b).ok());
    match decide(&cfg, &repo, &event, payload.as_ref()) {
        Ok(()) => {
            // The slot attaches the caches now that the event is known (door.rs). Without an
            // answer nothing is behind the cache path, so the job does not start.
            if let Ok(ask) = std::env::var("CI_POOL_ASK") {
                match crate::door::ask(Path::new(&ask), &event, outside(&repo, &event, payload.as_ref())) {
                    Ok(sched::Trust::Main) => println!("ci-pool: {event} on {repo} allowed; it reads and writes the caches"),
                    Ok(sched::Trust::Pr) => println!("ci-pool: {event} on {repo} allowed; it reads the caches, and what it writes is kept apart from builds of branches"),
                    Err(why) if why == crate::door::WRONG => {
                        println!("::error::ci-pool stopped this run and will run it again: the runner it reached was started for {} the repository", if outside(&repo, &event, payload.as_ref()) { "code of" } else { "code from outside" });
                        stop_runner();
                    }
                    Err(why) => {
                        println!("::error::ci-pool refused this run: {why}");
                        stop_runner();
                    }
                }
                if std::env::var("GITHUB_RUN_ATTEMPT").ok().and_then(|a| a.parse::<u64>().ok()).unwrap_or(1) > 1 {
                    match crate::door::wait_note(Path::new(&ask), std::time::Duration::from_secs(5)) {
                        Ok(Some(note)) => println!("ci-pool: this is another attempt of the run, run again by the pool for tests: {note}"),
                        Ok(None) => {}
                        Err(e) => println!("::warning::ci-pool could not read the retry explanation: {e}"),
                    }
                }
            } else {
                println!("ci-pool: {event} on {repo} allowed");
            }
            0
        }
        Err(why) => {
            println!("::error::ci-pool refused this run: {why}");
            stop_runner();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{parse, SAMPLE};
    use serde_json::json;

    #[test]
    fn the_job_users_id_is_read_from_the_passwd_text() {
        let passwd = "root:x:0:0::/root:/bin/bash\nrunner:x:1000:1000::/home/runner:/bin/bash\nrunner2:x:1001:1001::/h:/bin/bash\n";
        assert_eq!((uid_of(passwd, "runner"), uid_of(passwd, "runner2"), uid_of(passwd, "nobody")), (Some(1000), Some(1001), None));
    }

    fn pr(head: Option<&str>) -> Value {
        json!({"pull_request": {"head": {"repo": head.map(|h| json!({"full_name": h})).unwrap_or(Value::Null)}}})
    }

    #[test]
    fn fs_type_picks_the_deepest_mount() {
        let m = "/dev/sdd / ext4 rw 0 0\n/dev/loop0 /var/ci xfs rw 0 0\ntmpfs /var/cix tmpfs rw 0 0\n";
        assert_eq!(fs_type_in(m, "/var/ci/cache"), "xfs");
        assert_eq!(fs_type_in(m, "/var/ci"), "xfs");
        assert_eq!(fs_type_in(m, "/var/cache"), "ext4");
        assert_eq!(fs_type_in("", "/x"), "unknown");
    }

    #[test]
    fn the_doctor_says_how_far_jobs_are_kept_apart_as_it_is() {
        let mut cfg = parse(SAMPLE).unwrap();
        let facts = |sudo, docker_group| Facts { sudo, docker_group, useradd: true, overlay: true };
        let l = isolation(&cfg, &facts(true, true));
        assert!(l[0].starts_with("PASS") && l[0].contains("root in the distro (sudo without a password)"), "{}", l[0]);
        assert!(l[1].contains("refused (allow_forks = false)"));
        assert!(isolation(&cfg, &facts(false, true))[0].contains("member of the docker group"));
        assert!(isolation(&cfg, &facts(false, false))[0].contains("cannot become root"));
        cfg.allow_forks = true;
        let l = isolation(&cfg, &facts(true, false));
        assert!(l[1].starts_with("PASS") && l[1].contains("cp-outN") && l[1].contains("/var/ci/outside"), "{}", l[1]);
        assert!(l[2].starts_with("WARN") && l[2].contains("network") && l[2].contains(" | "));
        let l = isolation(&cfg, &Facts { sudo: false, docker_group: false, useradd: false, overlay: true });
        assert!(l[1].starts_with("FAIL") && l[1].contains("useradd"), "{}", l[1]);
    }

    #[test]
    fn an_undeclared_public_repository_is_refused() {
        let cfg = parse(SAMPLE).unwrap();
        let payload = |private: bool| json!({"repository": {"private": private}});
        assert!(decide(&cfg, "o/a", "push", Some(&payload(true))).is_ok());
        assert!(decide(&cfg, "o/a", "push", Some(&payload(false))).unwrap_err().contains("public_repos"));
        assert!(decide(&cfg, "o/b", "push", Some(&payload(false))).is_ok());
        assert!(decide(&cfg, "acme/new", "push", Some(&payload(false))).is_err());
    }

    #[test]
    fn same_repo_pull_request_is_allowed() {
        let cfg = parse(SAMPLE).unwrap();
        assert!(decide(&cfg, "o/a", "pull_request", Some(&pr(Some("o/a")))).is_ok());
        assert!(decide(&cfg, "O/A", "pull_request", Some(&pr(Some("o/a")))).is_ok());
    }

    #[test]
    fn fork_pull_request_is_refused_with_a_reason() {
        let cfg = parse(SAMPLE).unwrap();
        let e = decide(&cfg, "o/a", "pull_request", Some(&pr(Some("evil/a")))).unwrap_err();
        assert!(e.contains("evil/a"), "{e}");
        assert!(decide(&cfg, "o/b", "pull_request_target", Some(&pr(Some("evil/b")))).is_err());
    }

    #[test]
    fn deleted_fork_or_missing_payload_is_treated_as_a_fork() {
        let cfg = parse(SAMPLE).unwrap();
        assert!(decide(&cfg, "o/a", "pull_request", Some(&pr(None))).is_err());
        assert!(decide(&cfg, "o/a", "pull_request", None).is_err());
        assert!(decide(&cfg, "o/a", "pull_request", Some(&json!({}))).is_err());
    }

    #[test]
    fn a_job_is_from_outside_when_its_head_is_another_repository_or_unknown() {
        assert!(!outside("o/a", "pull_request", Some(&pr(Some("O/A")))));
        assert!(outside("o/a", "pull_request", Some(&pr(Some("evil/a")))));
        assert!(outside("o/a", "pull_request", Some(&pr(None))));
        assert!(!outside("o/a", "push", None));
    }

    #[test]
    fn with_forks_allowed_only_their_pull_requests_run_and_nothing_that_carries_secrets() {
        let mut cfg = parse(SAMPLE).unwrap();
        cfg.allow_forks = true;
        assert!(decide(&cfg, "o/a", "pull_request", Some(&pr(Some("evil/a")))).is_ok());
        let e = decide(&cfg, "o/a", "pull_request_target", Some(&pr(Some("evil/a")))).unwrap_err();
        assert!(e.contains("secrets"), "{e}");
        assert!(decide(&cfg, "o/a", "workflow_run", Some(&json!({"workflow_run": {"head_repository": {"full_name": "evil/a"}}}))).is_err());
        assert!(decide(&cfg, "o/a", "pull_request_target", Some(&pr(Some("o/a")))).is_ok());
    }

    #[test]
    fn push_and_schedule_need_no_payload() {
        let cfg = parse(SAMPLE).unwrap();
        assert!(decide(&cfg, "o/a", "push", None).is_ok());
        assert!(decide(&cfg, "o/a", "schedule", None).is_ok());
    }

    #[test]
    fn public_repo_only_runs_allowlisted_events() {
        let cfg = parse(SAMPLE).unwrap();
        assert!(decide(&cfg, "o/b", "push", None).is_ok());
        let e = decide(&cfg, "o/b", "issue_comment", None).unwrap_err();
        assert!(e.contains("not allowed on public repository"), "{e}");
        assert!(decide(&cfg, "o/b", "workflow_run", Some(&json!({"workflow_run": {"head_repository": {"full_name": "o/b"}}}))).is_err());
    }

    #[test]
    fn workflow_run_from_a_fork_is_refused_on_private_repos_too() {
        let cfg = parse(SAMPLE).unwrap();
        let p = json!({"workflow_run": {"head_repository": {"full_name": "evil/a"}}});
        assert!(decide(&cfg, "o/a", "workflow_run", Some(&p)).is_err());
        let own = json!({"workflow_run": {"head_repository": {"full_name": "o/a"}}});
        assert!(decide(&cfg, "o/a", "workflow_run", Some(&own)).is_ok());
    }

    #[test]
    fn config_paths_are_confined() {
        assert!(plain_path("/etc/ci-pool/ci-pool.toml", CONFIG_PREFIX));
        assert!(!plain_path("/etc/passwd", CONFIG_PREFIX));
        assert!(!plain_path("/etc/ci-pool/../shadow", CONFIG_PREFIX));
        assert!(plain_path("/opt/ci/bin/hook-start.sh", HOOK_PREFIX));
        assert!(!plain_path("/opt/ci/bin/../../etc/cron.d/x", HOOK_PREFIX));
        assert!(plain_slice("ci.slice"));
        assert!(!plain_slice("../ci.slice") && !plain_slice("ci.slice/x") && !plain_slice("ci") && !plain_slice(""));
    }

    #[test]
    fn hook_script_execs_the_binary() {
        let cfg = parse(SAMPLE).unwrap();
        assert_eq!(hook_script(&cfg), "#!/bin/bash\nexec /opt/ci/bin/ci-pool hook-start\n");
    }

    #[test]
    fn atomic_write_sets_mode_and_replaces() {
        let d = std::env::temp_dir().join(format!("cipool-guest-{}-{}", std::process::id(), crate::util::now_ms()));
        let p = d.join("x/ci.toml");
        let ps = p.to_string_lossy().to_string();
        write_atomic(&ps, b"one", 0o644).unwrap();
        write_atomic(&ps, b"two", 0o755).unwrap();
        assert_eq!(fs::read(&p).unwrap(), b"two");
        assert_eq!(fs::metadata(&p).unwrap().permissions().mode() & 0o777, 0o755);
        assert!(!d.join("x/ci.toml.tmp").exists());
        let _ = fs::remove_dir_all(&d);
    }
}
