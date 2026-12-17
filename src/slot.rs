use crate::cmd::slot::{SlotEnter, SlotOpts};
use crate::domain;
use crate::sched;
use crate::sha;
use crate::util::{now, run_timeout, slug, used_mb};
use std::collections::BTreeMap;
use std::ffi::{CStr, CString};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Stdio};
use std::time::{Duration, Instant};

const TERM_GRACE: Duration = Duration::from_secs(20);
const TICK_MS: i32 = 250;
const SAMPLE_EVERY: Duration = Duration::from_millis(250);
const SLOT_WAIT: Duration = Duration::from_secs(30);
const LINE_CAP: usize = 1 << 20;
const DISK_EVERY: Duration = Duration::from_secs(2);
const DOCKER: &str = "/usr/bin/docker";
const DOCKER_WAIT_SECS: u64 = 20;
const VERSION_MARKER: &str = ".cp-version";
const WS_FIELDS: [&str; 7] = ["anon", "shmem", "file_mapped", "kernel_stack", "slab_unreclaimable", "sock", "percpu"];

struct Opts {
    id: u64,
    repo: String,
    user: String,
    slots: PathBuf,
    cache: PathBuf,
    runner: PathBuf,
    hook: String,
    guest_config: String,
    threads: u32,
    targets: u32,
    target_cap_mb: u64,
    idle_kill: u64,
    max_secs: u64,
    max_slots: usize,
    kill_used_mb: u64,
    public: bool,
    job_root: Option<PathBuf>,
    /// The job is code from outside the repository (a fork's pull request). `user` is then a
    /// prefix: every slot has its own user, and `slots` is the directory of outside slots.
    outside: bool,
    /// Directories an outside job must not see, hidden once its caches are attached.
    hide: Vec<PathBuf>,
    /// Where the job sees the caches, when it has its own mount view (`door.rs`).
    door: Option<PathBuf>,
    env: Vec<(String, String)>,
}

fn opts(a: &SlotOpts) -> Result<Opts, String> {
    let env = a
        .env
        .iter()
        .filter_map(|kv| kv.split_once('=').map(|(k, v)| (k.to_string(), v.to_string())))
        .collect();
    Ok(Opts {
        id: a.id,
        repo: a.repo.clone(),
        user: a.user.clone(),
        slots: PathBuf::from(&a.slots),
        cache: PathBuf::from(&a.cache),
        runner: PathBuf::from(&a.runner),
        hook: a.hook.clone(),
        guest_config: a.guest_config.clone(),
        threads: a.threads,
        targets: a.targets,
        target_cap_mb: a.target_cap_mb,
        idle_kill: a.idle_kill,
        max_secs: a.max_secs,
        max_slots: a.max_slots,
        kill_used_mb: a.kill_used_mb,
        public: a.public,
        job_root: a.job_root.as_deref().filter(|v| !v.is_empty()).map(PathBuf::from),
        outside: a.outside,
        hide: a.hide.iter().map(PathBuf::from).collect(),
        door: None,
        env,
    })
}

struct User {
    uid: u32,
    gid: u32,
    home: String,
    groups: Vec<libc::gid_t>,
}

fn lookup_user(name: &str) -> Result<User, String> {
    let c = CString::new(name).map_err(|e| e.to_string())?;
    let pw = unsafe { libc::getpwnam(c.as_ptr()) };
    if pw.is_null() {
        return Err(format!("no such user {name}"));
    }
    let (uid, gid, home) = unsafe { ((*pw).pw_uid, (*pw).pw_gid, std::ffi::CStr::from_ptr((*pw).pw_dir).to_string_lossy().into_owned()) };
    let mut n: libc::c_int = 64;
    let mut groups = vec![0 as libc::gid_t; 64];
    if unsafe { libc::getgrouplist(c.as_ptr(), gid, groups.as_mut_ptr(), &mut n) } < 0 {
        groups.resize(n.max(0) as usize, 0);
        unsafe { libc::getgrouplist(c.as_ptr(), gid, groups.as_mut_ptr(), &mut n) };
    }
    groups.truncate(n.max(0) as usize);
    Ok(User { uid, gid, home, groups })
}

/// The user an outside job runs as: one per slot, so two outside jobs that run at the same
/// time cannot touch each other's processes or files. Created on first use. It is in no group
/// but its own, and the slot starts it so that no program can raise its rights
/// (`PR_SET_NO_NEW_PRIVS`), whatever /etc/sudoers and /etc/group say on this machine.
fn outside_user(name: &str, home: &Path) -> Result<User, String> {
    if !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_') {
        return Err(format!("{name} is not a plain user name"));
    }
    if lookup_user(name).is_err() {
        let out = crate::prog::other("/usr/sbin/useradd").args(["--no-create-home", "--user-group", "--shell", "/bin/bash", "--home-dir"]).arg(home).arg(name).output().map_err(|e| format!("useradd: {e}"))?;
        if !out.status.success() {
            return Err(format!("useradd {name}: {}", String::from_utf8_lossy(&out.stderr).trim()));
        }
    }
    let mut u = lookup_user(name)?;
    if u.uid == 0 || u.gid == 0 {
        return Err(format!("{name} is root: outside jobs need a user of their own"));
    }
    u.groups = vec![u.gid];
    Ok(u)
}

fn wipe(p: &Path) {
    let _ = if fs::symlink_metadata(p).map(|m| m.is_dir()).unwrap_or(false) { fs::remove_dir_all(p) } else { fs::remove_file(p) };
}

/// An empty directory at `p` that belongs to the job's user.
fn fresh_dir(p: &Path, uid: u32, gid: u32, mode: u32) -> Result<(), String> {
    domain::wipe(p)?;
    fs::create_dir(p).map_err(|e| format!("{}: {e}", p.display()))?;
    chown_one(p, uid, gid);
    fs::set_permissions(p, std::os::unix::fs::PermissionsExt::from_mode(mode)).map_err(|e| format!("{}: {e}", p.display()))
}

/// What a job dropped next to the runner package: everything in the runner directory that
/// neither the package nor the pool put there. The next job in the slot would find it.
fn scrub_strays(rdir: &Path) -> usize {
    let mut n = 0;
    for e in fs::read_dir(rdir).into_iter().flatten().flatten() {
        let name = e.file_name();
        let keep = ["_work", "_keep", "_diag"].iter().any(|k| name == *k) || name.to_string_lossy().starts_with("_work.trash.") || e.metadata().map(|m| m.uid() == 0).unwrap_or(false);
        if !keep {
            wipe(&e.path());
            n += 1;
        }
    }
    n
}

mod input;

fn try_lock(f: &File) -> bool {
    unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) == 0 }
}

fn secs_of(t: std::time::SystemTime) -> u64 {
    t.duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

struct Slot {
    idx: usize,
    dir: PathBuf,
    _lock: File,
}

fn acquire_slot_wait(slots: &Path, repo: &str, max: usize, public: bool, wait: Duration) -> io::Result<Slot> {
    let t0 = Instant::now();
    loop {
        match acquire_slot(slots, repo, max, public) {
            Ok(s) => return Ok(s),
            Err(e) if t0.elapsed() >= wait => return Err(e),
            Err(_) => std::thread::sleep(Duration::from_millis(200)),
        }
    }
}

fn acquire_slot(slots: &Path, repo: &str, max: usize, public: bool) -> io::Result<Slot> {
    fs::create_dir_all(slots)?;
    let mut cands: Vec<(bool, bool, u64, usize)> = Vec::new();
    for i in 0..max.max(1) {
        let dir = slots.join(i.to_string());
        domain::slot_dir(&dir).map_err(io::Error::other)?;
        let marker = dir.join("repo");
        let same = fs::read_to_string(&marker).map(|s| s.trim() == repo).unwrap_or(false);
        let used = fs::metadata(&marker).and_then(|m| m.modified()).map(secs_of).unwrap_or(0);
        let want = domain::Domain::for_job(public);
        let same_domain = domain::read(&dir, domain::Job::Shared(repo, want)).matches(want);
        cands.push((!same, !same_domain, used, i));
    }
    cands.sort();
    for (_, _, _, i) in cands {
        let dir = slots.join(i.to_string());
        let lock = OpenOptions::new().create(true).truncate(false).write(true).open(dir.join("lock"))?;
        if try_lock(&lock) {
            return Ok(Slot { idx: i, dir, _lock: lock });
        }
    }
    Err(io::Error::other("no free slot"))
}

fn chown_one(p: &Path, uid: u32, gid: u32) {
    if let Ok(c) = CString::new(p.as_os_str().as_bytes()) {
        unsafe { libc::lchown(c.as_ptr(), uid, gid) };
    }
}

fn touch(p: &Path) {
    if let Ok(c) = CString::new(p.as_os_str().as_bytes()) {
        unsafe { libc::utimensat(libc::AT_FDCWD, c.as_ptr(), std::ptr::null(), 0) };
    }
}

fn chown_tree(p: &Path, uid: u32, gid: u32) {
    let Ok(md) = fs::symlink_metadata(p) else { return };
    if md.uid() != uid || md.gid() != gid {
        chown_one(p, uid, gid);
    }
    if md.is_dir() {
        if let Ok(rd) = fs::read_dir(p) {
            for e in rd.flatten() {
                chown_tree(&e.path(), uid, gid);
            }
        }
    }
}

/// Takes the state directories of the last job out of `_work` into `_keep`, and gives all of
/// `_keep` to the job's user. A parked tree comes back into the checkout after it, and keeps
/// the owner its last job gave it (root, when that job ran its steps in a container), so
/// without this the job cannot change a file in it: `park` only hands over the directories on
/// the way, and the `_work` hand-over comes after the move and never reaches `_keep`.
fn park_state(rdir: &Path, uid: u32, gid: u32) -> usize {
    let n = crate::stamp::park(&rdir.join("_work"), &rdir.join("_keep"), &|d| chown_one(d, uid, gid));
    chown_tree(&rdir.join("_keep"), uid, gid);
    n
}

/// Give a slot the runner package as hard links to the one installed copy: no disk per slot, and
/// every runner maps the same files, so the page cache holds the binaries once instead of once
/// per slot. Only files owned by `owner` (root) are linked: jobs cannot write to those, so one job
/// cannot change what the next one, or another slot, executes. Anything else is copied.
/// Returns (linked, copied).
fn link_tree(src: &Path, dst: &Path, skip: &[&str], owner: u32) -> io::Result<(u64, u64)> {
    fs::create_dir_all(dst)?;
    let (mut linked, mut copied) = (0, 0);
    for e in fs::read_dir(src)? {
        let e = e?;
        let name = e.file_name();
        if skip.iter().any(|s| name == *s) {
            continue;
        }
        let (from, to) = (e.path(), dst.join(&name));
        let md = fs::symlink_metadata(&from)?;
        if md.is_dir() {
            let (l, c) = link_tree(&from, &to, &[], owner)?;
            linked += l;
            copied += c;
            continue;
        }
        let _ = fs::remove_file(&to);
        if md.file_type().is_symlink() {
            std::os::unix::fs::symlink(fs::read_link(&from)?, &to)?;
        } else if md.uid() == owner && fs::hard_link(&from, &to).is_ok() {
            linked += 1;
        } else {
            fs::copy(&from, &to)?;
            copied += 1;
        }
    }
    Ok((linked, copied))
}

fn runner_version(src: &Path) -> String {
    fs::read_to_string(src.join(".version"))
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .or_else(|| fs::canonicalize(src).ok().and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned())))
        .unwrap_or_default()
}

fn scrub_identity(rdir: &Path) {
    let Ok(rd) = fs::read_dir(rdir) else { return };
    for e in rd.flatten() {
        let name = e.file_name();
        let n = name.to_string_lossy();
        if !n.starts_with('.') || n == VERSION_MARKER {
            continue;
        }
        let p = e.path();
        let _ = if e.file_type().map(|t| t.is_dir()).unwrap_or(false) { fs::remove_dir_all(&p) } else { fs::remove_file(&p) };
    }
}

fn docker_label(rdir: &Path) -> Option<String> {
    let raw = fs::read(rdir.join(".runner")).ok()?;
    let body = raw.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(&raw);
    let text = String::from_utf8_lossy(body).to_lowercase();
    Some(sha::sha256_hex(text.as_bytes())[..6].to_string())
}

fn docker_sweep(label: &str) -> usize {
    let filter = format!("label={label}");
    let Some((0, ids)) = run_timeout(DOCKER, &["ps", "-aq", "--no-trunc", "--filter", &filter], DOCKER_WAIT_SECS) else { return 0 };
    let mut removed = 0;
    for id in ids.split_whitespace() {
        if run_timeout(DOCKER, &["rm", "-f", "-v", id], DOCKER_WAIT_SECS).map(|r| r.0 == 0).unwrap_or(false) {
            removed += 1;
        }
    }
    let _ = run_timeout(DOCKER, &["network", "prune", "-f", "--filter", &filter], DOCKER_WAIT_SECS);
    removed
}

fn ws_bytes(stat: &str) -> u64 {
    stat.lines()
        .filter_map(|l| l.split_once(' '))
        .filter(|(k, _)| WS_FIELDS.contains(k))
        .filter_map(|(_, v)| v.trim().parse::<u64>().ok())
        .sum()
}

fn event_count(events: &str, key: &str) -> u64 {
    events.lines().filter_map(|l| l.split_once(' ')).find(|(k, _)| *k == key).and_then(|(_, v)| v.trim().parse().ok()).unwrap_or(0)
}

fn ensure_runner(dst: &Path, src: &Path) -> io::Result<()> {
    let want = format!("{}+linked", runner_version(src));
    if fs::read_to_string(dst.join(VERSION_MARKER)).map(|s| s.trim() == want).unwrap_or(false) {
        return Ok(());
    }
    for d in ["bin", "externals"] {
        let _ = fs::remove_dir_all(dst.join(d));
    }
    let (linked, copied) = link_tree(src, dst, &["_work", "_diag"], 0)?;
    eprintln!("slot-exec: runner package in {}: {linked} files linked, {copied} copied", dst.display());
    fs::write(dst.join(VERSION_MARKER), &want)?;
    Ok(())
}

struct Target {
    dir: PathBuf,
    _lock: File,
}

fn acquire_target(cache: &Path, repo: &str, k: u32, u: &User) -> io::Result<Option<Target>> {
    if k == 0 {
        return Ok(None);
    }
    let base = cache.join("target").join(slug(repo));
    fs::create_dir_all(&base)?;
    chown_one(&base, u.uid, u.gid);
    for i in 0..k {
        let lock = OpenOptions::new().create(true).truncate(false).write(true).open(base.join(format!("{i}.lock")))?;
        if try_lock(&lock) {
            let dir = base.join(i.to_string());
            fs::create_dir_all(&dir)?;
            touch(&dir);
            chown_one(&dir, u.uid, u.gid);
            return Ok(Some(Target { dir, _lock: lock }));
        }
    }
    Ok(None)
}

fn dir_size_mb(p: &Path) -> u64 {
    fn walk(p: &Path) -> u64 {
        let Ok(md) = fs::symlink_metadata(p) else { return 0 };
        if md.is_dir() {
            fs::read_dir(p).map(|rd| rd.flatten().map(|e| walk(&e.path())).sum()).unwrap_or(0)
        } else {
            md.blocks() * 512
        }
    }
    walk(p) / 1_048_576
}

fn clear_dir(p: &Path) {
    if let Ok(rd) = fs::read_dir(p) {
        for e in rd.flatten() {
            let q = e.path();
            let _ = if e.file_type().map(|t| t.is_dir()).unwrap_or(false) { fs::remove_dir_all(&q) } else { fs::remove_file(&q) };
        }
    }
}

/// Where each tool keeps what it downloads or builds, as (environment variable, directory under
/// the shared cache). One table for every ecosystem: a job that uses a tool listed here finds
/// its packages on disk whichever slot it lands in, and a tool that is not used costs nothing.
/// A tool missing from this table still works; it just downloads again every job.
pub use crate::caches::CACHES;

fn build_env(o: &Opts, home: &str, slot_idx: usize, target: Option<&Path>) -> BTreeMap<String, String> {
    let c = o.door.as_ref().unwrap_or(&o.cache).display();
    let t = o.threads.to_string();
    let mut e: BTreeMap<String, String> = BTreeMap::new();
    let mut set = |k: &str, v: String| {
        e.insert(k.to_string(), v);
    };
    set("HOME", home.to_string());
    set("USER", o.user.clone());
    set("LOGNAME", o.user.clone());
    set("SHELL", "/bin/bash".into());
    set("LANG", "C.UTF-8".into());
    set(
        "PATH",
        format!("{home}/.cargo/bin:{home}/.local/bin:{home}/.local/share/pnpm:{home}/.bun/bin:/usr/local/bin:/usr/local/sbin:/usr/bin:/usr/sbin:/bin:/sbin"),
    );
    set("ACTIONS_RUNNER_RETURN_VERSION_DEPRECATED_EXIT_CODE", "1".into());
    set("DOTNET_SYSTEM_GLOBALIZATION_INVARIANT", "1".into());
    set("DOTNET_gcServer", "0".into());
    set("DOTNET_CLI_TELEMETRY_OPTOUT", "1".into());
    set("DOTNET_NOLOGO", "1".into());
    set("CI_POOL_ID", o.id.to_string());
    set("CI_POOL_SLOT", slot_idx.to_string());
    set("CI_POOL_THREADS", t.clone());
    if !o.hook.is_empty() {
        set("ACTIONS_RUNNER_HOOK_JOB_STARTED", o.hook.clone());
    }
    if !o.guest_config.is_empty() {
        set("CI_POOL_CONFIG", o.guest_config.clone());
    }
    if let (Some(_), Some(root)) = (&o.door, &o.job_root) {
        set("CI_POOL_ASK", root.join(".trust-ask").display().to_string());
    }
    if o.outside {
        // Rust toolchains an outside job installs stay with the caches of its repository.
        set("RUSTUP_HOME", format!("{c}/rustup"));
        set("CARGO_HOME", format!("{c}/cargo-home"));
    }
    // Everything a job installs lands in one place shared by all slots, so the next job, in
    // whichever slot, finds it on disk instead of downloading it again.
    for (key, dir) in CACHES {
        set(key, format!("{c}/{dir}"));
    }
    // Maven takes its repository location only as a JVM property.
    set("MAVEN_OPTS", format!("-Dmaven.repo.local={c}/maven"));
    set("CARGO_BUILD_JOBS", t.clone());
    set("RAYON_NUM_THREADS", t.clone());
    set("MAKEFLAGS", format!("-j{t}"));
    set("CMAKE_BUILD_PARALLEL_LEVEL", t.clone());
    set("PYTEST_XDIST_AUTO_NUM_WORKERS", t.clone());
    set("GOMAXPROCS", t);
    if let Some(d) = target {
        set("CARGO_TARGET_DIR", d.display().to_string());
    }
    // git calls `ci-pool stamp` after each checkout: it puts back what the last job installed
    // and built in the tree, and keeps unchanged files from looking new to the build.
    set("GIT_CONFIG_COUNT", "1".into());
    set("GIT_CONFIG_KEY_0", "core.hooksPath".into());
    set("GIT_CONFIG_VALUE_0", crate::stamp::HOOK_DIR.into());
    for (k, v) in &o.env {
        set(k, v.clone());
    }
    e
}

fn cgroup_dir() -> Option<PathBuf> {
    let s = fs::read_to_string("/proc/self/cgroup").ok()?;
    let line = s.lines().find(|l| l.starts_with("0::"))?;
    Some(PathBuf::from("/sys/fs/cgroup").join(line[3..].trim_start_matches('/')))
}

fn read_u64(p: &Path) -> Option<u64> {
    fs::read_to_string(p).ok()?.trim().parse().ok()
}

/// Page cache is charged to the cgroup that first touched it and moves to the parent when the
/// cgroup goes away, where nothing gives it back while other jobs run. Ask the kernel to drop
/// what this job left before its unit ends. Returns bytes freed.
pub fn reclaim_cgroup(dir: &Path) -> u64 {
    let Some(before) = read_u64(&dir.join("memory.current")) else { return 0 };
    let _ = fs::write(dir.join("memory.reclaim"), before.to_string());
    before.saturating_sub(read_u64(&dir.join("memory.current")).unwrap_or(before))
}

fn set_nonblock(fd: i32) {
    unsafe {
        let fl = libc::fcntl(fd, libc::F_GETFL);
        libc::fcntl(fd, libc::F_SETFL, fl | libc::O_NONBLOCK);
    }
}

struct LineBuf {
    buf: Vec<u8>,
}

impl LineBuf {
    fn feed(&mut self, data: &[u8], mut f: impl FnMut(&[u8])) {
        self.buf.extend_from_slice(data);
        while let Some(p) = self.buf.iter().position(|&b| b == b'\n') {
            f(&self.buf[..p]);
            self.buf.drain(..=p);
        }
        if self.buf.len() > LINE_CAP {
            f(&self.buf);
            self.buf.clear();
        }
    }

    fn supervisor(&mut self, rdir: &Path, bytes: &[u8], paths: &mut Option<serde_json::Result<Vec<String>>>, mut limit: impl FnMut(u64)) {
        self.feed(bytes, |line| {
            if let Some(json) = line.strip_prefix(b"test-paths ") {
                *paths = Some(serde_json::from_slice(json));
            } else {
                let (limits, note) = crate::door::from_supervisor(rdir, line);
                if let Err(e) = note { println!("{}{e}", crate::sched::SLOT_ERROR); }
                limits.into_iter().for_each(&mut limit);
            }
        });
    }
}

fn read_fd(fd: i32, buf: &mut [u8]) -> isize {
    unsafe { libc::read(fd, buf.as_mut_ptr() as *mut libc::c_void, buf.len()) }
}

fn terminate(child: &mut Child, pgid: i32) {
    unsafe { libc::kill(-pgid, libc::SIGTERM) };
    let t0 = Instant::now();
    while t0.elapsed() < TERM_GRACE {
        if matches!(child.try_wait(), Ok(Some(_))) {
            return;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    unsafe { libc::kill(-pgid, libc::SIGKILL) };
    let _ = child.wait();
}

/// A job's own mount view: the slot's runner directory appears at the job root, and the Docker
/// socket is replaced by /dev/null. Strings are prepared up front because `enter` runs between
/// fork and exec, where allocating is not allowed.
struct View {
    from: CString,
    root: CString,
    slash: CString,
    null: CString,
    socks: Vec<CString>,
    /// More directories of the slot, each shown at a fixed path: the job's own /tmp and
    /// /var/tmp, and an outside job's home.
    binds: Vec<(CString, CString)>,
    /// Outside jobs get a /proc that shows only their own processes.
    own_procs: bool,
}

const SHM: &CStr = c"/dev/shm";
const TMPFS: &CStr = c"tmpfs";
const SHM_OPTS: &CStr = c"mode=1777";
const PROC: &CStr = c"/proc";
const PROC_FS: &CStr = c"proc";
const PROC_OPTS: &CStr = c"hidepid=2";

impl View {
    fn new(from: &Path, root: &Path, binds: &[(PathBuf, PathBuf)], own_procs: bool) -> Result<View, String> {
        let c = |p: &Path| CString::new(p.as_os_str().as_bytes()).map_err(|e| e.to_string());
        let socks = ["/run/docker.sock", "/run/podman/podman.sock"].iter().filter(|p| Path::new(p).exists()).map(|p| c(Path::new(p))).collect::<Result<_, _>>()?;
        let binds = binds.iter().map(|(a, b)| Ok((c(a)?, c(b)?))).collect::<Result<_, String>>()?;
        Ok(View { from: c(from)?, root: c(root)?, slash: c(Path::new("/"))?, null: c(Path::new("/dev/null"))?, socks, binds, own_procs })
    }

    /// Runs in the child as root, before it drops to the job user.
    unsafe fn enter(&self) -> io::Result<()> {
        let ok = |r: libc::c_int| if r == 0 { Ok(()) } else { Err(io::Error::last_os_error()) };
        let none = std::ptr::null();
        // SAFETY: every pointer is a NUL-terminated path owned by `self` for the whole call.
        unsafe {
            ok(libc::unshare(libc::CLONE_NEWNS))?;
            // Nothing mounted from here on is seen outside this job.
            ok(libc::mount(none, self.slash.as_ptr(), none, libc::MS_REC | libc::MS_PRIVATE, none as *const libc::c_void))?;
            ok(libc::mount(self.from.as_ptr(), self.root.as_ptr(), none, libc::MS_BIND | libc::MS_REC, none as *const libc::c_void))?;
            for s in &self.socks {
                ok(libc::mount(self.null.as_ptr(), s.as_ptr(), none, libc::MS_BIND, none as *const libc::c_void))?;
            }
            for (from, to) in &self.binds {
                ok(libc::mount(from.as_ptr(), to.as_ptr(), none, libc::MS_BIND, none as *const libc::c_void))?;
            }
            // Shared memory files of this job only; what it puts there counts as its memory.
            ok(libc::mount(TMPFS.as_ptr(), SHM.as_ptr(), TMPFS.as_ptr(), libc::MS_NOSUID | libc::MS_NODEV, SHM_OPTS.as_ptr() as *const libc::c_void))?;
            if self.own_procs {
                ok(libc::mount(PROC_FS.as_ptr(), PROC.as_ptr(), PROC_FS.as_ptr(), libc::MS_NOSUID | libc::MS_NODEV | libc::MS_NOEXEC, PROC_OPTS.as_ptr() as *const libc::c_void))?;
            }
            ok(libc::chdir(self.root.as_ptr()))
        }
    }
}

fn check_slot(o: &mut Opts) -> Result<(), String> {
    if !o.hook.is_empty() && !Path::new(&o.hook).is_file() {
        return Err(format!("hook script {} is missing, run guest-install", o.hook));
    }
    if o.outside && o.job_root.is_none() {
        return Err("an outside job needs its own mount view: set wsl.job_root".into());
    }
    if o.public && !o.outside {
        o.cache = o.cache.join("public");
    }
    Ok(())
}

fn exec(a: &SlotOpts) -> Result<i32, String> {
    let mut o = opts(a)?;
    let started = Instant::now();
    let (jit, mut commands) = input::read_jit()?;
    let cache_base = o.cache.clone();
    check_slot(&mut o)?;
    let slot = acquire_slot_wait(&o.slots, &o.repo, o.max_slots, o.public && !o.outside, SLOT_WAIT).map_err(|e| format!("slot: {e}"))?;
    let home_dir = slot.dir.join("home");
    let u = if o.outside {
        o.user = format!("{}{}", o.user, slot.idx);
        let mut u = outside_user(&o.user, &home_dir)?;
        // An outside job keeps nothing but the caches and checkout of its own repository:
        // its home is new every time, and a slot that changes repository starts empty.
        o.cache = slot.dir.join("cache");
        fresh_dir(&home_dir, u.uid, u.gid, 0o700).map_err(|e| domain::refuse(&slot.dir, &e))?;
        u.home = o.job_root.as_ref().map(|r| r.with_file_name("h").display().to_string()).unwrap_or_default();
        u
    } else {
        lookup_user(&o.user)?
    };
    let cache_base = if o.outside { o.cache.clone() } else { cache_base };
    let tmp = slot.dir.join("tmp");
    if o.job_root.is_some() {
        fresh_dir(&tmp, 0, 0, 0o1777).map_err(|e| domain::refuse(&slot.dir, &e))?;
    }
    let job = if o.outside { domain::Job::Outside(&o.repo, u.uid) } else { domain::Job::Shared(&o.repo, domain::Domain::for_job(o.public)) };
    let clean = domain::prepare(&slot.dir, job)?;
    let rdir = clean.runner();
    ensure_runner(rdir, &o.runner).map_err(|e| format!("runner package: {e}"))?;
    chown_one(rdir, u.uid, u.gid);
    let parked = park_state(rdir, u.uid, u.gid);
    if parked > 0 {
        eprintln!("slot-exec: kept {parked} dependency and build-state directories of the last job for this one");
    }
    let listener = rdir.join("bin/Runner.Listener");
    if !listener.exists() {
        return Err(format!("missing {}", listener.display()));
    }
    scrub_identity(rdir);
    scrub_strays(rdir);
    chown_tree(&rdir.join("_work"), u.uid, u.gid);
    for (_, d) in CACHES {
        let p = o.cache.join(d);
        if fs::create_dir_all(&p).is_ok() {
            chown_one(&p, u.uid, u.gid);
        }
    }
    chown_one(&o.cache, u.uid, u.gid);
    let target = acquire_target(&o.cache, &o.repo, o.targets, &u).map_err(|e| format!("target: {e}"))?;
    // With its own mount view a job reaches the caches through one door; what is behind it is
    // decided when the job's event is known.
    let door = match &o.job_root {
        Some(root) => Some(crate::door::open(&cache_base, &o.cache, root, &|d| chown_one(d, u.uid, u.gid), if o.outside { &o.hide } else { &[] }).map_err(|e| format!("caches: {e}"))?),
        None => None,
    };
    o.door = door.as_ref().map(|d| d.path.clone());
    // The same build directory under either set of caches, as the job will see it.
    let target_rel = target.as_ref().and_then(|t| t.dir.strip_prefix(&o.cache).ok().map(Path::to_path_buf));
    let pr_target = match (&door, &target_rel) {
        (Some(d), Some(rel)) => rel.strip_prefix("target").ok().map(|r| d.pr_target.join(r)),
        _ => None,
    };
    if let Some(p) = &pr_target {
        fs::create_dir_all(p).map_err(|e| format!("target: {e}"))?;
        let mut up = Some(p.as_path());
        while let Some(d) = up.filter(|d| door.as_ref().is_some_and(|x| d.starts_with(&x.pr_target))) {
            chown_one(d, u.uid, u.gid);
            up = d.parent();
        }
    }
    let seen_target = match (&o.door, &target_rel) {
        (Some(d), Some(rel)) => Some(d.join(rel)),
        _ => target.as_ref().map(|t| t.dir.clone()),
    };
    crate::door::reset(rdir);
    let mut answered = door.is_none();
    let mut env = build_env(&o, &u.home, slot.idx, seen_target.as_deref());
    if o.job_root.is_some() {
        // The job root is its own mount, and a hard link cannot cross mounts even on one
        // filesystem (measured: EXDEV), so uv would silently copy every package out of its
        // cache. A clone can cross them and costs no disk either.
        env.insert("UV_LINK_MODE".into(), "clone".into());
    }
    let (uid, gid, groups) = (u.uid, u.gid, u.groups.clone());
    // With a job root the runner starts from the fixed path, which only exists in its own mount
    // view (set up in the child below).
    let view = match &o.job_root {
        Some(root) => {
            fs::create_dir_all(root).map_err(|e| format!("job root {}: {e}", root.display()))?;
            let mut binds = vec![(tmp.clone(), PathBuf::from("/tmp")), (tmp, PathBuf::from("/var/tmp"))];
            if o.outside {
                let h = PathBuf::from(&u.home);
                fs::create_dir_all(&h).map_err(|e| format!("{}: {e}", h.display()))?;
                binds.push((home_dir.clone(), h));
            }
            Some(View::new(rdir, root, &binds, o.outside)?)
        }
        None => None,
    };
    let outside = o.outside;
    let seen = o.job_root.as_deref().unwrap_or(rdir);
    let mut cmd = crate::prog::other(seen.join("bin/Runner.Listener"));
    cmd.arg("run")
        .env_clear()
        .envs(&env)
        .env("ACTIONS_RUNNER_INPUT_JITCONFIG", &jit)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    unsafe {
        cmd.pre_exec(move || {
            if libc::setsid() < 0 {
                return Err(io::Error::last_os_error());
            }
            if let Some(v) = &view {
                v.enter()?;
            }
            if libc::setgroups(groups.len(), groups.as_ptr()) != 0 || libc::setgid(gid) != 0 || libc::setuid(uid) != 0 {
                return Err(io::Error::last_os_error());
            }
            // From here on no program this job starts can gain rights: setuid programs (sudo,
            // su) and file capabilities run as the job's own user.
            if outside && libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1 as libc::c_ulong, 0, 0, 0) != 0 {
                return Err(io::Error::last_os_error());
            }
            libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL as libc::c_ulong, 0, 0, 0);
            Ok(())
        });
    }
    let mut child = clean.spawn(&mut cmd)?;
    let pgid = child.id() as i32;
    let out_fd = child.stdout.as_ref().map(|s| s.as_raw_fd()).unwrap_or(-1);
    let err_fd = child.stderr.as_ref().map(|s| s.as_raw_fd()).unwrap_or(-1);
    set_nonblock(out_fd);
    set_nonblock(err_fd);
    let mut fds = [
        libc::pollfd { fd: 0, events: libc::POLLIN, revents: 0 },
        libc::pollfd { fd: out_fd, events: libc::POLLIN, revents: 0 },
        libc::pollfd { fd: err_fd, events: libc::POLLIN, revents: 0 },
    ];
    let mut bufs = [LineBuf { buf: Vec::new() }, LineBuf { buf: Vec::new() }];
    let cg = cgroup_dir();
    let mut base_paths = None;
    let set_limit = |mb: u64| {
        let done = cg.as_ref().map(|d| fs::write(d.join("memory.max"), (mb * 1_048_576).to_string()));
        eprintln!("slot-exec: memory limit set to {mb} MB: {}", match done { Some(Ok(())) => "done".to_string(), Some(Err(e)) => e.to_string(), None => "no cgroup".to_string() });
    };
    // The read that took the JIT config may already have taken part or all of the next command.
    commands.supervisor(&rdir, &[], &mut base_paths, set_limit);
    let slots_path = o.slots.to_string_lossy().into_owned();
    let mut ws_peak: u64 = 0;
    let mut sampled: Option<Instant> = None;
    let mut disk_checked = Instant::now();
    let mut busy = false;
    let mut busy_at: Option<Instant> = None;
    let mut ended = "exit";
    let mut terminated = false;
    let mut wrong_slot = false;
    let mut asked_at = 0u64;
    let mut chunk = [0u8; 16384];
    let stdout = io::stdout();
    let forward = |line: &[u8], busy: &mut bool| {
        if line.windows(12).any(|w| w == b"Running job:") {
            *busy = true;
        }
        let mut so = stdout.lock();
        let _ = so.write_all(line);
        let _ = so.write_all(b"\n");
        let _ = so.flush();
    };
    loop {
        for f in fds.iter_mut() {
            f.revents = 0;
        }
        let r = unsafe { libc::poll(fds.as_mut_ptr(), 3, TICK_MS) };
        if r < 0 && io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
            break;
        }
        if let (false, Some(d)) = (answered, &door) {
            match crate::door::answer(d, rdir, child.id(), o.outside) {
                None => {}
                Some(true) => answered = true,
                Some(false) => {
                    answered = true;
                    wrong_slot = true;
                }
            }
        }
        if fds[0].fd >= 0 && fds[0].revents != 0 {
            let n = read_fd(0, &mut chunk[..crate::sched::SUPERVISOR_READ]);
            if n > 0 {
                commands.supervisor(&rdir, &chunk[..n as usize], &mut base_paths, set_limit);
            }
            if n == 0 || (n < 0 && io::Error::last_os_error().kind() != io::ErrorKind::WouldBlock) {
                fds[0].fd = -1;
                if !terminated {
                    terminated = true;
                    ended = "stdin";
                    terminate(&mut child, pgid);
                }
            }
        }
        for (i, which) in [(1usize, 0usize), (2, 1)] {
            if fds[i].fd >= 0 && fds[i].revents != 0 {
                loop {
                    let n = read_fd(fds[i].fd, &mut chunk);
                    if n > 0 {
                        bufs[which].feed(&chunk[..n as usize], |l| forward(l, &mut busy));
                    } else {
                        if n == 0 {
                            fds[i].fd = -1;
                        }
                        break;
                    }
                }
            }
        }
        if busy && busy_at.is_none() {
            busy_at = Some(Instant::now());
        }
        if sampled.map(|t| t.elapsed() >= SAMPLE_EVERY).unwrap_or(true) {
            sampled = Some(Instant::now());
            if let Some(s) = cg.as_ref().and_then(|d| fs::read_to_string(d.join("memory.stat")).ok()) {
                let ws = ws_bytes(&s);
                ws_peak = ws_peak.max(ws);
                // Close to the limit with memory that cannot be given back: ask for more.
                let limit = cg.as_ref().and_then(|d| read_u64(&d.join("memory.max"))).unwrap_or(0) / 1_048_576;
                if sched::near_limit(ws / 1_048_576, limit, asked_at) {
                    asked_at = limit;
                    let mut so = stdout.lock();
                    let _ = writeln!(so, "CIPOOL_NEED used_mb={} limit_mb={limit}", ws / 1_048_576);
                    let _ = so.flush();
                }
            }
        }
        // A final supervisor command may span several reads even after the runner exits.
        if fds[0].revents == 0 && matches!(child.try_wait(), Ok(Some(_))) {
            break;
        }
        if !terminated {
            let elapsed = started.elapsed().as_secs();
            let disk_hit = o.kill_used_mb > 0 && disk_checked.elapsed() >= DISK_EVERY && {
                disk_checked = Instant::now();
                used_mb(&slots_path) >= o.kill_used_mb
            };
            let why = if !busy && elapsed > o.idle_kill {
                Some("idle")
            } else if elapsed > o.max_secs {
                Some("max")
            } else if disk_hit {
                Some("disk")
            } else {
                None
            };
            if let Some(w) = why {
                terminated = true;
                ended = w;
                eprintln!("slot-exec: terminating runner why={w} busy={busy} elapsed={elapsed}s");
                terminate(&mut child, pgid);
            }
        }
    }
    for (i, which) in [(1usize, 0usize), (2, 1)] {
        while fds[i].fd >= 0 {
            let n = read_fd(fds[i].fd, &mut chunk);
            if n <= 0 {
                break;
            }
            bufs[which].feed(&chunk[..n as usize], |l| forward(l, &mut busy));
        }
    }
    if busy && busy_at.is_none() {
        busy_at = Some(Instant::now());
    }
    let status = child.wait().map_err(|e| e.to_string())?;
    let code = status.code().unwrap_or_else(|| 128 + std::os::unix::process::ExitStatusExt::signal(&status).unwrap_or(0));
    let peak_mb = cg.as_ref().and_then(|d| read_u64(&d.join("memory.peak"))).map(|b| b / 1_048_576).unwrap_or(0);
    let events = cg.as_ref().and_then(|d| fs::read_to_string(d.join("memory.events")).ok()).unwrap_or_default();
    let cpu_ms = cg.as_ref().and_then(|d| fs::read_to_string(d.join("cpu.stat")).ok()).and_then(|t| t.lines().find_map(|l| l.strip_prefix("usage_usec ").and_then(|v| v.trim().parse::<u64>().ok()))).unwrap_or(0) / 1000;
    // What the job's test result files say about the commit it checked out, for the supervisor.
    // Read before the build directories are emptied below: a nextest report is kept in one of
    // them (the job used the one of its trust level; a file an earlier job left is not counted).
    if busy {
        let name = o.repo.rsplit('/').next().unwrap_or("");
        let checkout = rdir.join("_work").join(name).join(name);
        if !name.is_empty() && checkout.is_dir() {
            let build_dirs: Vec<&Path> = [target.as_ref().map(|t| t.dir.as_path()), pr_target.as_deref()].into_iter().flatten().collect();
            let globs = crate::flaky::result_paths_of(&o.guest_config).with_base_paths(base_paths);
            if let Some(tests) = globs.and_then(|g| crate::flaky::batch_line(&checkout, &build_dirs, crate::flaky::began(started), &g)) {
                let mut so = io::stdout().lock();
                let _ = writeln!(so, "{}{tests}", crate::flaky::PREFIX);
                let _ = so.flush();
            }
        }
    }
    if let Some(t) = &target {
        for dir in [Some(&t.dir), pr_target.as_ref()].into_iter().flatten() {
            if o.target_cap_mb > 0 && dir_size_mb(dir) > o.target_cap_mb {
                clear_dir(dir);
            }
        }
    }
    if let Some(label) = docker_label(rdir) {
        let n = docker_sweep(&label);
        if n > 0 {
            eprintln!("slot-exec: removed {n} leftover containers label={label}");
        }
    }
    let freed_mb = cg.as_deref().map(reclaim_cgroup).unwrap_or(0) / 1_048_576;
    // The job was not of the kind this slot was started for, and the hook stopped it.
    if wrong_slot && ended == "exit" {
        ended = "wrong";
    }
    let line = format!(
        "CIPOOL_END exit={code} busy={} busy_secs={} ended={ended} ws_mb={} peak_mb={peak_mb} freed_mb={freed_mb} cpu_ms={cpu_ms} oom={} high={} secs={} slot={} at={}",
        u8::from(busy),
        busy_at.map(|t| t.elapsed().as_secs()).unwrap_or(0),
        ws_peak / 1_048_576,
        event_count(&events, "oom_kill"),
        event_count(&events, "high"),
        started.elapsed().as_secs(),
        slot.idx,
        now()
    );
    let mut so = io::stdout().lock();
    let _ = writeln!(so, "{line}");
    let _ = so.flush();
    Ok(code)
}

/// The slot whose last job was of `repo`: the one named, or the one used most recently.
fn slot_of(slots: &Path, repo: &str, want: Option<usize>) -> Result<(usize, PathBuf), String> {
    let mut found: Vec<(u64, usize)> = Vec::new();
    for e in fs::read_dir(slots).map_err(|e| format!("{}: {e}", slots.display()))?.flatten() {
        let Some(i) = e.file_name().to_str().and_then(|n| n.parse::<usize>().ok()) else { continue };
        let marker = e.path().join("repo");
        if fs::read_to_string(&marker).map(|s| s.trim() == repo).unwrap_or(false) {
            found.push((fs::metadata(&marker).and_then(|m| m.modified()).map(secs_of).unwrap_or(0), i));
        }
    }
    found.sort();
    let i = match want {
        Some(w) => found.iter().map(|f| f.1).find(|i| *i == w).ok_or(format!("slot {w} did not run {repo} last"))?,
        None => found.last().map(|f| f.1).ok_or(format!("no slot holds a job of {repo}: its work directory is gone once another repository used the slot"))?,
    };
    Ok((i, slots.join(i.to_string())))
}

/// `slot-enter`: a shell (or `--cmd`) where the last job of a repository ran, as that job's
/// user, with its environment, its view of the files and caches, and the limits of the unit
/// this was started in. Nothing of the job is cleaned first. The slot is held meanwhile, so no
/// job starts in it.
fn enter(a: &SlotEnter) -> Result<i32, String> {
    let mut o = opts(&a.opts)?;
    let cache_base = o.cache.clone();
    if o.public && !o.outside {
        o.cache = o.cache.join("public");
    }
    let (idx, dir) = slot_of(&o.slots, &o.repo, a.slot)?;
    let lock = OpenOptions::new().write(true).open(dir.join("lock")).map_err(|e| format!("slot {idx}: {e}"))?;
    if !try_lock(&lock) {
        return Err(format!("a job is running in slot {idx}; enter when it has ended"));
    }
    let (rdir, home_dir) = (dir.join("runner"), dir.join("home"));
    let u = if o.outside {
        o.user = format!("{}{idx}", o.user);
        o.cache = dir.join("cache");
        let mut u = lookup_user(&o.user)?;
        u.home = o.job_root.as_ref().map(|r| r.with_file_name("h").display().to_string()).unwrap_or_default();
        u
    } else {
        lookup_user(&o.user)?
    };
    let cache_base = if o.outside { o.cache.clone() } else { cache_base };
    let target = acquire_target(&o.cache, &o.repo, o.targets, &u).map_err(|e| format!("target: {e}"))?;
    let door = match &o.job_root {
        Some(root) => Some(crate::door::open(&cache_base, &o.cache, root, &|d| chown_one(d, u.uid, u.gid), if o.outside { &o.hide } else { &[] }).map_err(|e| format!("caches: {e}"))?),
        None => None,
    };
    o.door = door.as_ref().map(|d| d.path.clone());
    let target_rel = target.as_ref().and_then(|t| t.dir.strip_prefix(&o.cache).ok().map(Path::to_path_buf));
    let seen_target = match (&o.door, &target_rel) {
        (Some(d), Some(rel)) => Some(d.join(rel)),
        _ => target.as_ref().map(|t| t.dir.clone()),
    };
    let mut env = build_env(&o, &u.home, idx, seen_target.as_deref());
    env.remove("ACTIONS_RUNNER_HOOK_JOB_STARTED");
    env.insert("TERM".into(), std::env::var("TERM").unwrap_or_else(|_| "xterm-256color".into()));
    let tmp = dir.join("tmp");
    let ready = tmp.join(".cp-enter");
    let view = match &o.job_root {
        Some(root) => {
            env.insert("UV_LINK_MODE".into(), "clone".into());
            let _ = fs::create_dir_all(&tmp);
            let _ = fs::remove_file(&ready);
            let mut binds = vec![(tmp.clone(), PathBuf::from("/tmp")), (tmp.clone(), PathBuf::from("/var/tmp"))];
            if o.outside {
                binds.push((home_dir.clone(), PathBuf::from(&u.home)));
            }
            Some(View::new(&rdir, root, &binds, o.outside)?)
        }
        None => None,
    };
    let seen = o.job_root.clone().unwrap_or_else(|| rdir.clone());
    // Where the checkout is: _work/<name>/<name>, as the runner lays it out.
    let name = o.repo.rsplit('/').next().unwrap_or("");
    let work = [PathBuf::from("_work").join(name).join(name), PathBuf::from("_work")].into_iter().find(|w| rdir.join(w).is_dir()).ok_or(format!("slot {idx} has no work directory left"))?;
    let run = a.cmd.as_deref().map(|c| format!("exec /bin/bash -c {}", crate::util::sh_quote(c))).unwrap_or_else(|| "exec /bin/bash".into());
    // With a view of its own the caches are attached from outside once the shell exists; it
    // waits for that before it does anything.
    let script = format!("cd {} || exit 70
{}{run}", crate::util::sh_quote(&seen.join(&work).display().to_string()), if view.is_some() { "i=0; while [ ! -e /tmp/.cp-enter ] && [ $i -lt 200 ]; do sleep 0.1; i=$((i+1)); done; rm -f /tmp/.cp-enter\n" } else { "" });
    let (uid, gid, groups, outside, has_view) = (u.uid, u.gid, u.groups.clone(), o.outside, view.is_some());
    let mut cmd = crate::prog::other("/bin/bash");
    cmd.args(["-c", &script]).current_dir(&rdir).env_clear().envs(&env);
    unsafe {
        cmd.pre_exec(move || {
            if let Some(v) = &view {
                v.enter()?;
            }
            if libc::setgroups(groups.len(), groups.as_ptr()) != 0 || libc::setgid(gid) != 0 || libc::setuid(uid) != 0 {
                return Err(io::Error::last_os_error());
            }
            if outside && libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1 as libc::c_ulong, 0, 0, 0) != 0 {
                return Err(io::Error::last_os_error());
            }
            libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL as libc::c_ulong, 0, 0, 0);
            Ok(())
        });
    }
    let mut child = cmd.spawn().map_err(|e| format!("shell: {e}"))?;
    if let (true, Some(d)) = (has_view, &door) {
        if let Err(e) = crate::door::attach(d, child.id(), crate::door::last_trust(&rdir)) {
            eprintln!("slot-enter: caches not attached: {e}");
        }
        let _ = fs::write(&ready, "");
    }
    let status = child.wait().map_err(|e| e.to_string())?;
    drop(lock);
    Ok(status.code().unwrap_or(1))
}

pub fn enter_cmd(a: &SlotEnter) -> i32 {
    match enter(a) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("slot-enter: {e}");
            70
        }
    }
}

pub fn run(a: &SlotOpts) -> i32 {
    match exec(a) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("slot-exec: {e}");
            70
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!("cipool-{name}-{}-{}", std::process::id(), crate::util::now_ms()));
        fs::create_dir_all(&p).unwrap();
        p
    }

    fn sample_opts() -> Opts {
        Opts {
            id: 5,
            repo: "o/a".into(),
            user: "runner".into(),
            slots: "/s".into(),
            cache: "/c".into(),
            runner: "/r".into(),
            hook: String::new(),
            guest_config: String::new(),
            threads: 6,
            targets: 1,
            target_cap_mb: 0,
            idle_kill: 90,
            max_secs: 10,
            max_slots: 2,
            kill_used_mb: 0,
            public: false,
            job_root: None,
            outside: false,
            hide: Vec::new(),
            door: None,
            env: vec![("CARGO_BUILD_JOBS".into(), "99".into()), ("X".into(), "1".into())],
        }
    }

    #[test]
    fn the_scene_of_a_repository_is_the_slot_it_used_last() {
        let d = std::env::temp_dir().join(format!("cp-scene-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        for (i, repo) in [(0, "o/a"), (1, "o/b"), (2, "o/a")] {
            fs::create_dir_all(d.join(i.to_string())).unwrap();
            fs::write(d.join(i.to_string()).join("repo"), repo).unwrap();
        }
        fs::create_dir_all(d.join("not-a-slot")).unwrap();
        let old = std::time::SystemTime::now() - Duration::from_secs(3600);
        File::options().write(true).open(d.join("2/repo")).unwrap().set_modified(old).unwrap();
        assert_eq!(slot_of(&d, "o/a", None).unwrap().0, 0);
        assert_eq!(slot_of(&d, "o/a", Some(2)).unwrap().0, 2);
        assert!(slot_of(&d, "o/a", Some(1)).unwrap_err().contains("did not run"));
        assert!(slot_of(&d, "o/c", None).unwrap_err().contains("no slot holds"));
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn env_sets_parallelism_and_caches() {
        let e = build_env(&sample_opts(), "/home/runner", 3, Some(Path::new("/c/target/o_a/0")));
        assert_eq!(e["RAYON_NUM_THREADS"], "6");
        assert_eq!(e["MAKEFLAGS"], "-j6");
        assert_eq!(e["UV_CACHE_DIR"], "/c/uv");
        assert_eq!((e["RUNNER_TOOL_CACHE"].as_str(), e["AGENT_TOOLSDIRECTORY"].as_str()), ("/c/tool", "/c/tool"));
        for (k, _) in CACHES {
            assert!(e[*k].starts_with("/c/"), "{k} must live in the shared cache");
        }
        assert_eq!(e["MAVEN_OPTS"], "-Dmaven.repo.local=/c/maven");
        let mut names: Vec<&str> = CACHES.iter().map(|c| c.0).collect();
        names.sort();
        names.dedup();
        assert_eq!(names.len(), CACHES.len(), "one line per variable");
        assert_eq!(e["CARGO_TARGET_DIR"], "/c/target/o_a/0");
        assert_eq!(e["CI_POOL_SLOT"], "3");
        assert!(e["PATH"].starts_with("/home/runner/.cargo/bin:"));
    }

    #[test]
    fn user_env_overrides_computed() {
        let e = build_env(&sample_opts(), "/h", 0, None);
        assert_eq!(e["CARGO_BUILD_JOBS"], "99");
        assert_eq!(e["X"], "1");
        assert!(!e.contains_key("CARGO_TARGET_DIR"));
    }

    #[test]
    fn a_crash_after_locking_an_outside_slot_does_not_commit_the_next_repo() {
        let slots = tmp("outside-crash");
        let dir = slots.join("0");
        fs::create_dir_all(dir.join("runner/_work/from-a")).unwrap();
        fs::write(dir.join("repo"), "o/a").unwrap();
        fs::write(dir.join("uid"), "1001").unwrap();
        drop(acquire_slot(&slots, "o/b", 1, false).unwrap());
        let retry = acquire_slot(&slots, "o/b", 1, false).unwrap();
        let next = domain::Job::Outside("o/b", 1001);
        assert!(matches!(domain::read(&retry.dir, next), domain::State::Unknown(_)), "B must still clean A's files");
        assert!(slot_of(&slots, "o/b", None).is_err());
        domain::prepare(&retry.dir, next).unwrap();
        assert!(!dir.join("runner/_work/from-a").exists());
        assert_eq!(slot_of(&slots, "o/b", None).unwrap().0, 0);
        drop(retry);
        fs::remove_dir_all(slots).unwrap();
    }

    #[test]
    fn slot_affinity_prefers_same_repo() {
        let root = tmp("slots");
        let a = acquire_slot(&root, "o/a", 3, false).unwrap();
        let b = acquire_slot(&root, "o/b", 3, false).unwrap();
        assert_ne!(a.idx, b.idx);
        domain::prepare(&a.dir, domain::Job::Shared("o/a", domain::Domain::Private)).unwrap();
        domain::prepare(&b.dir, domain::Job::Shared("o/b", domain::Domain::Private)).unwrap();
        let (ai, bi) = (a.idx, b.idx);
        drop(a);
        drop(b);
        let again = acquire_slot(&root, "o/b", 3, false).unwrap();
        assert_eq!(again.idx, bi);
        drop(again);
        let again_a = acquire_slot(&root, "o/a", 3, false).unwrap();
        assert_eq!(again_a.idx, ai);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn public_jobs_prefer_slots_that_already_hold_public_work() {
        let root = tmp("domains");
        let a = acquire_slot(&root, "o/priv", 3, false).unwrap();
        let b = acquire_slot(&root, "o/pub", 3, true).unwrap();
        domain::prepare(&a.dir, domain::Job::Shared("o/priv", domain::Domain::Private)).unwrap();
        domain::prepare(&b.dir, domain::Job::Shared("o/pub", domain::Domain::Fork)).unwrap();
        let (ai, bi) = (a.idx, b.idx);
        drop(a);
        drop(b);
        let again = acquire_slot(&root, "o/other-public", 3, true).unwrap();
        assert_eq!(again.idx, bi);
        drop(again);
        let again = acquire_slot(&root, "o/other-private", 3, false).unwrap();
        assert_ne!(again.idx, bi);
        assert_ne!(again.idx, ai);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_slot_knows_when_its_last_job_was_of_another_repository() {
        let root = tmp("newrepo");
        let first = acquire_slot(&root, "o/a", 1, false).unwrap();
        let job = domain::Job::Outside("o/a", 1001);
        assert!(!domain::read(&first.dir, job).matches(domain::Domain::Fork), "a slot never used holds nothing of this repository");
        domain::prepare(&first.dir, job).unwrap();
        drop(first);
        let again = acquire_slot(&root, "o/a", 1, false).unwrap();
        assert!(domain::read(&again.dir, job).matches(domain::Domain::Fork));
        drop(again);
        let other = acquire_slot(&root, "o/b", 1, false).unwrap();
        assert!(!domain::read(&other.dir, domain::Job::Outside("o/b", 1001)).matches(domain::Domain::Fork));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn what_a_job_dropped_beside_the_runner_is_removed_and_its_work_is_kept() {
        let d = tmp("strays");
        for keep in ["_work/repo", "_keep/x", "_diag", "_work.trash.17/old"] {
            fs::create_dir_all(d.join(keep)).unwrap();
        }
        fs::write(d.join("left-by-a-job"), b"x").unwrap();
        fs::create_dir_all(d.join("dir-left-by-a-job/deep")).unwrap();
        std::os::unix::fs::symlink("/etc/passwd", d.join("link-left-by-a-job")).unwrap();
        // Run as root every file here would count as the package's; as anyone else none does.
        if unsafe { libc::getuid() } != 0 {
            assert_eq!(scrub_strays(&d), 3);
            let mut left: Vec<String> = fs::read_dir(&d).unwrap().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
            left.sort();
            assert_eq!(left, ["_diag", "_keep", "_work", "_work.trash.17"]);
            assert!(d.join("_work/repo").exists() && Path::new("/etc/passwd").exists());
        }
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn parked_state_belongs_to_the_job_that_gets_it_back_whoever_made_it() {
        let d = tmp("parked");
        let state = d.join("_work/repo/repo/packages/a/node_modules/.bin");
        fs::create_dir_all(&state).unwrap();
        fs::create_dir_all(d.join("_work/repo/repo/.git")).unwrap();
        fs::write(state.join("tool"), b"x").unwrap();
        // A tree an earlier job left in `_keep`, and one that is still in the checkout.
        let old = d.join("_keep/repo/repo/node_modules");
        fs::create_dir_all(&old).unwrap();
        fs::write(old.join("left"), b"x").unwrap();
        std::os::unix::fs::symlink("/nowhere", old.join("link")).unwrap();
        let (uid, gid) = (4242, 4243);
        // Root hands files to anyone; for another user the owner cannot be set, so only the
        // part that does not need it is checked.
        let root = unsafe { libc::getuid() } == 0;
        if root {
            chown_tree(&d.join("_work"), 0, 0);
            chown_tree(&d.join("_keep"), 0, 0);
        }
        assert_eq!(park_state(&d, uid, gid), 1);
        let kept = d.join("_keep/repo/repo/packages/a/node_modules/.bin/tool");
        assert!(kept.exists() && !d.join("_work/repo/repo/packages/a/node_modules").exists());
        if root {
            for p in [kept, d.join("_keep"), d.join("_keep/repo/repo/packages/a/node_modules"), old.join("left"), old.join("link"), old.clone()] {
                let md = fs::symlink_metadata(&p).unwrap();
                assert_eq!((md.uid(), md.gid()), (uid, gid), "{}", p.display());
            }
        }
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn a_fresh_directory_holds_nothing_of_before() {
        let d = tmp("fresh");
        let p = d.join("home");
        fs::create_dir_all(p.join(".config")).unwrap();
        fs::write(p.join(".bashrc"), b"evil").unwrap();
        let (uid, gid) = unsafe { (libc::getuid(), libc::getgid()) };
        fresh_dir(&p, uid, gid, 0o700).unwrap();
        assert_eq!(fs::read_dir(&p).unwrap().count(), 0);
        assert_eq!(fs::metadata(&p).unwrap().mode() & 0o7777, 0o700);
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn an_outside_user_must_have_a_plain_name() {
        assert!(outside_user("cp-out0; rm -rf /", Path::new("/nonexistent")).is_err());
        assert!(outside_user("../x", Path::new("/nonexistent")).is_err());
    }

    #[test]
    fn slots_are_exclusive_and_exhaust() {
        let root = tmp("excl");
        let _a = acquire_slot(&root, "o/a", 2, false).unwrap();
        let _b = acquire_slot(&root, "o/a", 2, false).unwrap();
        assert!(acquire_slot(&root, "o/a", 2, false).is_err());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn target_pool_hands_out_distinct_dirs() {
        let root = tmp("targets");
        let u = User { uid: unsafe { libc::getuid() }, gid: unsafe { libc::getgid() }, home: "/h".into(), groups: vec![] };
        let t0 = acquire_target(&root, "o/a", 2, &u).unwrap().unwrap();
        let t1 = acquire_target(&root, "o/a", 2, &u).unwrap().unwrap();
        assert_ne!(t0.dir, t1.dir);
        assert!(acquire_target(&root, "o/a", 2, &u).unwrap().is_none());
        assert!(acquire_target(&root, "o/a", 0, &u).unwrap().is_none());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn acquiring_a_target_refreshes_its_age() {
        let root = tmp("touch");
        let u = User { uid: unsafe { libc::getuid() }, gid: unsafe { libc::getgid() }, home: "/h".into(), groups: vec![] };
        let dir = root.join("target/o_a/0");
        fs::create_dir_all(&dir).unwrap();
        File::open(&dir).unwrap().set_modified(std::time::SystemTime::now() - Duration::from_secs(86400 * 5)).unwrap();
        let before = secs_of(fs::metadata(&dir).unwrap().modified().unwrap());
        let t = acquire_target(&root, "o/a", 1, &u).unwrap().unwrap();
        let after = secs_of(fs::metadata(&t.dir).unwrap().modified().unwrap());
        assert!(after >= before + 86400 * 4, "{before} {after}");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn link_tree_shares_files_skips_and_preserves_symlinks() {
        let src = tmp("src");
        let dst = tmp("dst");
        fs::create_dir_all(src.join("bin")).unwrap();
        fs::create_dir_all(src.join("_work")).unwrap();
        fs::write(src.join("bin/x"), b"hi").unwrap();
        fs::write(src.join("_work/skip"), b"no").unwrap();
        std::os::unix::fs::symlink("x", src.join("bin/link")).unwrap();
        let me = fs::metadata(&src).unwrap().uid();
        assert_eq!(link_tree(&src, &dst, &["_work"], me).unwrap(), (1, 0));
        assert_eq!(fs::read(dst.join("bin/x")).unwrap(), b"hi");
        assert_eq!(fs::metadata(dst.join("bin/x")).unwrap().ino(), fs::metadata(src.join("bin/x")).unwrap().ino());
        assert!(!dst.join("_work").exists());
        assert_eq!(fs::read_link(dst.join("bin/link")).unwrap(), PathBuf::from("x"));
        // A second slot links the same file again; a rerun over an existing slot replaces in place.
        assert_eq!(link_tree(&src, &dst, &["_work"], me).unwrap(), (1, 0));
        assert_eq!(fs::metadata(src.join("bin/x")).unwrap().nlink(), 2);
        let _ = fs::remove_dir_all(&src);
        let _ = fs::remove_dir_all(&dst);
    }

    #[test]
    fn link_tree_copies_files_the_trusted_owner_does_not_own() {
        let src = tmp("src2");
        let dst = tmp("dst2");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("y"), b"data").unwrap();
        let other = fs::metadata(&src).unwrap().uid() + 1;
        assert_eq!(link_tree(&src, &dst, &[], other).unwrap(), (0, 1));
        assert_ne!(fs::metadata(dst.join("y")).unwrap().ino(), fs::metadata(src.join("y")).unwrap().ino());
        assert_eq!(fs::read(dst.join("y")).unwrap(), b"data");
        let _ = fs::remove_dir_all(&src);
        let _ = fs::remove_dir_all(&dst);
    }

    #[test]
    fn lines_split_across_chunks() {
        let mut lb = LineBuf { buf: Vec::new() };
        let mut got: Vec<String> = Vec::new();
        lb.feed(b"ab", |l| got.push(String::from_utf8_lossy(l).into()));
        lb.feed(b"c\nde\nf", |l| got.push(String::from_utf8_lossy(l).into()));
        assert_eq!(got, vec!["abc", "de"]);
        assert_eq!(lb.buf, b"f");
    }

    #[test]
    fn fragmented_supervisor_lines_keep_the_paths_note_and_limit_separate() {
        let d = tmp("commands");
        let mut commands = LineBuf { buf: b"test-pa".to_vec() };
        let mut paths = None;
        let mut limits = Vec::new();
        let mut feed = |chunk: &[u8]| commands.supervisor(&d, chunk, &mut paths, |mb| limits.push(mb));
        feed(b"ths [\"base/");
        feed(b"**\"]\nnote retry");
        feed(b" now\nlimit 40");
        feed(b"96\n");
        assert_eq!(paths.unwrap().unwrap(), ["base/**"]);
        assert_eq!(fs::read_to_string(d.join(crate::door::NOTE)).unwrap(), "retry now");
        assert_eq!(limits, [4096]);
        fs::remove_dir_all(d).unwrap();
    }

    #[test]
    fn dir_size_and_clear() {
        let d = tmp("size");
        fs::write(d.join("a"), vec![1u8; 3 * 1024 * 1024]).unwrap();
        assert!(dir_size_mb(&d) >= 3);
        clear_dir(&d);
        assert_eq!(fs::read_dir(&d).unwrap().count(), 0);
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn hook_env_is_exported_only_when_configured() {
        let mut o = sample_opts();
        assert!(!build_env(&o, "/h", 0, None).contains_key("ACTIONS_RUNNER_HOOK_JOB_STARTED"));
        o.hook = "/opt/ci/bin/hook-start.sh".into();
        o.guest_config = "/etc/ci-pool/ci-pool.toml".into();
        let e = build_env(&o, "/h", 0, None);
        assert_eq!(e["ACTIONS_RUNNER_HOOK_JOB_STARTED"], "/opt/ci/bin/hook-start.sh");
        assert_eq!(e["CI_POOL_CONFIG"], "/etc/ci-pool/ci-pool.toml");
    }

    #[test]
    fn the_markers_of_a_slot_are_written_whole_and_leave_no_temp_file() {
        let slots = tmp("atomic-markers");
        let s = acquire_slot(&slots, "o/a", 1, false).unwrap();
        domain::prepare(&s.dir, domain::Job::Shared("o/a", domain::Domain::Fork)).unwrap();
        assert_eq!(fs::read_to_string(s.dir.join("repo")).unwrap(), "o/a");
        let mut names: Vec<String> = fs::read_dir(&s.dir).unwrap().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
        names.sort();
        assert!(names.iter().all(|n| !n.ends_with(".tmp")), "{names:?}");
        assert_eq!(fs::read_to_string(s.dir.join("domain")).unwrap(), "public");
        drop(s);
        let _ = fs::remove_dir_all(&slots);
    }

    #[test]
    fn docker_label_matches_the_runner_formula() {
        let d = tmp("label");
        assert!(docker_label(&d).is_none());
        let json = "{\"AgentName\":\"CP-1\",\"PoolId\":1}";
        let mut bytes = vec![0xEF, 0xBB, 0xBF];
        bytes.extend_from_slice(json.as_bytes());
        fs::write(d.join(".runner"), &bytes).unwrap();
        let want = &sha::sha256_hex(json.to_lowercase().as_bytes())[..6];
        assert_eq!(docker_label(&d).unwrap(), want);
        fs::write(d.join(".runner"), json).unwrap();
        assert_eq!(docker_label(&d).unwrap(), want);
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn every_root_dotfile_but_the_version_marker_is_scrubbed() {
        let d = tmp("ident");
        let gone = [".runner", ".credentials", ".credentials_rsaparams", ".runner_migrated", ".credentials_migrated", ".path", ".env", ".service", ".unknown"];
        for f in gone {
            fs::write(d.join(f), b"x").unwrap();
        }
        fs::create_dir_all(d.join(".hiddendir/x")).unwrap();
        fs::write(d.join(VERSION_MARKER), b"v").unwrap();
        fs::write(d.join("keep"), b"y").unwrap();
        fs::create_dir_all(d.join("bin")).unwrap();
        scrub_identity(&d);
        for f in gone {
            assert!(!d.join(f).exists(), "{f}");
        }
        assert!(!d.join(".hiddendir").exists());
        assert!(d.join(VERSION_MARKER).exists() && d.join("keep").exists() && d.join("bin").exists());
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn working_set_ignores_reclaimable_cache() {
        let stat = "anon 100\nfile 9000\nkernel_stack 10\nshmem 5\nfile_mapped 20\nslab_unreclaimable 3\nsock 1\npercpu 2\nslab_reclaimable 700\n";
        assert_eq!(ws_bytes(stat), 100 + 10 + 5 + 20 + 3 + 1 + 2);
    }

    #[test]
    fn event_counters_parse() {
        let ev = "low 0\nhigh 4\nmax 2\noom 1\noom_kill 1\n";
        assert_eq!((event_count(ev, "oom_kill"), event_count(ev, "high"), event_count(ev, "nope")), (1, 4, 0));
    }

    #[test]
    fn runner_version_from_marker_file() {
        let d = tmp("ver");
        assert_eq!(runner_version(&d), d.file_name().unwrap().to_string_lossy());
        fs::write(d.join(".version"), "2.339.0\n").unwrap();
        assert_eq!(runner_version(&d), "2.339.0");
        let _ = fs::remove_dir_all(&d);
    }
}
