//! Jobs that run on Windows itself. One job is one runner inside one Windows job object: the
//! job object holds the memory limit and takes every process of the job with it when the slot
//! ends. There is no second user and no private view of the files here, so only a repository's
//! own code runs on Windows: a pull request from a fork is refused by the hook.
use crate::config::Config;
use crate::domain::{self, Domain};
use crate::util::now;
use serde_json::Value;
use std::ffi::c_void;
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Write};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Stdio};
mod input;
use input::Msg;
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE};
use windows_sys::Win32::System::IO::{CreateIoCompletionPort, GetQueuedCompletionStatus, OVERLAPPED};
use windows_sys::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JobObjectAssociateCompletionPortInformation, JobObjectBasicAccountingInformation, JobObjectExtendedLimitInformation, JOBOBJECT_ASSOCIATE_COMPLETION_PORT, OpenJobObjectW, QueryInformationJobObject, SetInformationJobObject,
    TerminateJobObject, JOBOBJECT_BASIC_ACCOUNTING_INFORMATION, JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JOB_OBJECT_LIMIT_JOB_MEMORY, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
};
use windows_sys::Win32::System::Threading::{GetCurrentProcess, GetProcessAffinityMask};

const NO_WINDOW: u32 = 0x0800_0000;
const JOB_ASSIGN: u32 = 0x0001;
const JOB_TERMINATE: u32 = 0x0008;
const TICK: Duration = Duration::from_millis(250);
const VERSION_MARKER: &str = ".cp-version";
const JOB_LIMIT_AFFINITY: u32 = 0x0010;
/// Messages a job object sends when an allocation was refused for its memory limit.
const MSG_PROCESS_MEMORY_LIMIT: u32 = 9;
const MSG_JOB_MEMORY_LIMIT: u32 = 10;
pub const LISTENER: &str = "bin/Runner.Listener.exe";

pub struct WinSpec {
    pub id: u64,
    pub repo: String,
    pub mem_max_mb: u64,
    pub max_secs: u64,
    pub public: bool,
    pub threads: u32,
    /// Logical CPUs the job may use, as a list ("0-3,8"); empty for all.
    pub cpus: String,
    /// More than 0: Rust builds go to a directory of the slot, outside the checkout, and stay.
    pub targets: u32,
}

/// The affinity mask for a CPU list, when every CPU of it exists here and fits one mask.
pub fn affinity(cpus: &str, host_cpus: usize) -> usize {
    let list = crate::topo::parse_list(cpus);
    if list.is_empty() || list.iter().any(|c| *c >= host_cpus || *c >= usize::BITS as usize) {
        return 0;
    }
    list.iter().fold(0usize, |m, c| m | (1usize << c))
}

fn wide(s: &str) -> Vec<u16> {
    std::ffi::OsStr::new(s).encode_wide().chain(Some(0)).collect()
}

pub fn job_name(id: u64) -> String {
    format!("ci-pool-slot-{id}")
}

/// A Windows job object. Closing it ends every process in it. The second handle is the port
/// its messages arrive on.
struct Job(HANDLE, HANDLE);

impl Job {
    fn create(name: &str, mem_mb: u64, mask: usize) -> Result<Job, String> {
        // SAFETY: the name is a NUL-terminated buffer that outlives the call; the info struct
        // is zeroed plain data of the size passed.
        unsafe {
            let h = CreateJobObjectW(std::ptr::null(), wide(name).as_ptr());
            if h.is_null() {
                return Err(format!("create job object {name}: {}", std::io::Error::last_os_error()));
            }
            let port = CreateIoCompletionPort(INVALID_HANDLE_VALUE, std::ptr::null_mut(), 0, 1);
            let job = Job(h, port);
            if !port.is_null() {
                let link = JOBOBJECT_ASSOCIATE_COMPLETION_PORT { CompletionKey: std::ptr::null_mut(), CompletionPort: port };
                SetInformationJobObject(h, JobObjectAssociateCompletionPortInformation, &link as *const _ as *const c_void, std::mem::size_of_val(&link) as u32);
            }
            let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
            info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE | if mem_mb > 0 { JOB_OBJECT_LIMIT_JOB_MEMORY } else { 0 } | if mask != 0 { JOB_LIMIT_AFFINITY } else { 0 };
            info.BasicLimitInformation.Affinity = mask;
            info.JobMemoryLimit = (mem_mb as usize).saturating_mul(1_048_576);
            if SetInformationJobObject(h, JobObjectExtendedLimitInformation, &info as *const _ as *const c_void, std::mem::size_of_val(&info) as u32) == 0 {
                return Err(format!("limit job object {name}: {}", std::io::Error::last_os_error()));
            }
            Ok(job)
        }
    }

    /// (peak committed memory in MB, CPU time in ms, processes alive)
    fn usage(&self) -> (u64, u64, u32) {
        // SAFETY: both structs are zeroed plain data of the sizes passed.
        unsafe {
            let mut ext: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
            QueryInformationJobObject(self.0, JobObjectExtendedLimitInformation, &mut ext as *mut _ as *mut c_void, std::mem::size_of_val(&ext) as u32, std::ptr::null_mut());
            let mut acc: JOBOBJECT_BASIC_ACCOUNTING_INFORMATION = std::mem::zeroed();
            QueryInformationJobObject(self.0, JobObjectBasicAccountingInformation, &mut acc as *mut _ as *mut c_void, std::mem::size_of_val(&acc) as u32, std::ptr::null_mut());
            (ext.PeakJobMemoryUsed as u64 / 1_048_576, ((acc.TotalUserTime + acc.TotalKernelTime) / 10_000) as u64, acc.ActiveProcesses)
        }
    }

    /// Change the memory limit and nothing else.
    fn set_limit(&self, mem_mb: u64) -> bool {
        // SAFETY: the struct is plain data of the size passed, filled by the query first.
        unsafe {
            let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
            if QueryInformationJobObject(self.0, JobObjectExtendedLimitInformation, &mut info as *mut _ as *mut c_void, std::mem::size_of_val(&info) as u32, std::ptr::null_mut()) == 0 {
                return false;
            }
            info.BasicLimitInformation.LimitFlags |= JOB_OBJECT_LIMIT_JOB_MEMORY;
            info.JobMemoryLimit = (mem_mb as usize).saturating_mul(1_048_576);
            SetInformationJobObject(self.0, JobObjectExtendedLimitInformation, &info as *const _ as *const c_void, std::mem::size_of_val(&info) as u32) != 0
        }
    }

    /// How many allocations the memory limit refused since the last call.
    fn refused(&self) -> u64 {
        let mut n = 0;
        if self.1.is_null() {
            return 0;
        }
        loop {
            let (mut msg, mut key, mut ov): (u32, usize, *mut OVERLAPPED) = (0, 0, std::ptr::null_mut());
            // SAFETY: the three out-pointers are valid locals; a wait of 0 returns at once.
            if unsafe { GetQueuedCompletionStatus(self.1, &mut msg, &mut key, &mut ov, 0) } == 0 {
                return n;
            }
            n += u64::from(msg == MSG_JOB_MEMORY_LIMIT || msg == MSG_PROCESS_MEMORY_LIMIT);
        }
    }

    fn end(&self) {
        // SAFETY: the handle is valid for the life of self.
        unsafe { TerminateJobObject(self.0, 1) };
    }
}

impl Drop for Job {
    fn drop(&mut self) {
        // SAFETY: the handles came from CreateJobObjectW and CreateIoCompletionPort and are
        // closed once.
        unsafe {
            CloseHandle(self.0);
            if !self.1.is_null() {
                CloseHandle(self.1);
            }
        }
    }
}

/// Put this process, and with it everything it starts, into the named job object.
fn join_job(name: &str) -> Result<(), String> {
    // SAFETY: the name is NUL-terminated; the handles are checked before use.
    unsafe {
        let h = OpenJobObjectW(JOB_ASSIGN, 0, wide(name).as_ptr());
        if h.is_null() {
            return Err(format!("open job object {name}: {}", std::io::Error::last_os_error()));
        }
        let ok = AssignProcessToJobObject(h, GetCurrentProcess()) != 0;
        let err = std::io::Error::last_os_error();
        CloseHandle(h);
        if ok { Ok(()) } else { Err(format!("join job object {name}: {err}")) }
    }
}

/// End every process of the named job object. False when there is no such job.
pub fn end_job(name: &str) -> bool {
    // SAFETY: as in join_job.
    unsafe {
        let h = OpenJobObjectW(JOB_TERMINATE, 0, wide(name).as_ptr());
        if h.is_null() {
            return false;
        }
        let ok = TerminateJobObject(h, 1) != 0;
        CloseHandle(h);
        ok
    }
}

/// A directory name for a repository: nothing but letters, digits, `-`, `_` and `.`.
pub fn dir_name(repo: &str) -> String {
    let s: String = repo.chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.' { c.to_ascii_lowercase() } else { '_' }).collect();
    s.trim_matches('.').to_string()
}

/// Whose caches a job may share: every private repository shares one set, a public repository
/// has its own, as in the distro.
pub fn cache_dir(dir: &str, repo: &str, public: bool) -> PathBuf {
    let who = if public { format!("public-{}", dir_name(repo)) } else { "private".to_string() };
    Path::new(dir).join("cache").join(who)
}

/// What a job on Windows is given on top of the service's own environment: where tools keep
/// their downloads, how many threads to use, and where Rust builds go when they are kept.
pub fn job_env(caches: &Path, threads: u32, target: Option<&Path>) -> Vec<(String, String)> {
    let mut e: Vec<(String, String)> = crate::caches::CACHES.iter().map(|(k, d)| (k.to_string(), caches.join(d).to_string_lossy().into_owned())).collect();
    e.push(("MAVEN_OPTS".into(), format!("-Dmaven.repo.local={}", caches.join("maven").display())));
    if threads > 0 {
        let t = threads.to_string();
        for k in ["CARGO_BUILD_JOBS", "RAYON_NUM_THREADS", "CMAKE_BUILD_PARALLEL_LEVEL", "PYTEST_XDIST_AUTO_NUM_WORKERS", "GOMAXPROCS", "CI_POOL_THREADS"] {
            e.push((k.into(), t.clone()));
        }
    }
    if let Some(t) = target {
        e.push(("CARGO_TARGET_DIR".into(), t.to_string_lossy().into_owned()));
    }
    e
}

/// The directory of Git's bash, found from where git is. A step with `shell: bash` takes the
/// first bash on PATH, and on a machine with WSL that is the WSL launcher in System32
/// (measured: such a step failed in 16 s). GitHub's own Windows runners have Git's bash first.
pub fn git_bash_dir(path_var: &str, exists: &dyn Fn(&Path) -> bool) -> Option<PathBuf> {
    let roots = std::env::split_paths(path_var).filter(|d| exists(&d.join("git.exe"))).filter_map(|d| d.parent().map(Path::to_path_buf));
    let usual = ["ProgramFiles", "ProgramW6432", "LOCALAPPDATA"].into_iter().filter_map(|k| std::env::var(k).ok()).flat_map(|p| [Path::new(&p).join("Git"), Path::new(&p).join("Programs").join("Git")]);
    roots.chain(usual).map(|r| r.join("bin")).find(|b| exists(&b.join("bash.exe")))
}

/// PATH for a job: as the service has it, with Git's bash ahead of everything.
pub fn job_path(path_var: &str) -> String {
    match git_bash_dir(path_var, &|p| p.is_file()) {
        Some(d) => format!("{};{path_var}", d.display()),
        None => path_var.to_string(),
    }
}

fn dir_size_mb(p: &Path) -> u64 {
    fn bytes(p: &Path) -> u64 {
        fs::read_dir(p).into_iter().flatten().flatten().map(|e| match e.file_type() {
            Ok(t) if t.is_dir() => bytes(&e.path()),
            Ok(t) if t.is_file() => e.metadata().map(|m| m.len()).unwrap_or(0),
            _ => 0,
        }).sum()
    }
    bytes(p) / 1_048_576
}

pub fn slot_args(cfg: &Config, s: &WinSpec, config_path: &str) -> Vec<String> {
    let mut a: Vec<String> = vec!["win-slot".into()];
    for (k, v) in [
        ("--id", s.id.to_string()),
        ("--repo", s.repo.clone()),
        ("--dir", cfg.win.dir.clone()),
        ("--mem-mb", s.mem_max_mb.to_string()),
        ("--max-secs", s.max_secs.to_string()),
        ("--idle-kill", cfg.host.idle_kill_secs.to_string()),
        ("--max-slots", (cfg.host.max_jobs + 1).to_string()),
        ("--hook-config", config_path.to_string()),
        ("--threads", s.threads.to_string()),
        ("--targets", s.targets.to_string()),
        ("--target-cap-mb", cfg.host.target_cap_mb.to_string()),
        ("--cpus", s.cpus.clone()),
    ] {
        a.push(k.into());
        a.push(v);
    }
    if s.public {
        a.push("--public".into());
    }
    a
}

pub fn spawn_slot(cfg: &Config, s: &WinSpec) -> std::io::Result<Child> {
    let exe = std::env::current_exe()?;
    crate::prog::other(exe).args(slot_args(cfg, s, &hook_config(cfg))).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).creation_flags(NO_WINDOW).spawn()
}

pub fn hook_config(cfg: &Config) -> String {
    format!("{}/ci-pool.toml", cfg.win.dir)
}

pub fn hook_path(dir: &str) -> String {
    format!("{dir}/hook.ps1")
}

/// The hook the runner starts before a job's first step.
pub fn hook_script(exe: &str) -> String {
    format!("& '{}' win-hook\r\nexit $LASTEXITCODE\r\n", exe.replace('\'', "''"))
}

/// Write what jobs on Windows read: the hook and the config it decides with. Each file is tried;
/// the error names every one that failed (a running job's hook may hold its file), for a retry.
pub fn sync(cfg: &Config, config_text: &[u8]) -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    fs::create_dir_all(&cfg.win.dir).map_err(|e| format!("{}: {e}", cfg.win.dir))?;
    let files = [(hook_path(&cfg.win.dir), hook_script(&exe.to_string_lossy()).into_bytes()), (hook_config(cfg), config_text.to_vec())];
    let failed: Vec<String> = files.iter().filter(|(p, d)| !fs::read(p).is_ok_and(|old| old == *d)).filter_map(|(p, d)| crate::util::write_atomic(p, d).err().map(|e| format!("{p}: {e}"))).collect();
    if failed.is_empty() { Ok(()) } else { Err(failed.join("; ")) }
}

/// The version of the Windows runner package that is installed, if any.
pub fn installed(dir: &str) -> Option<String> {
    let v = fs::read_to_string(format!("{dir}/runner/current.txt")).ok()?.trim().to_string();
    Path::new(dir).join("runner").join(&v).join(LISTENER).is_file().then_some(v)
}

/// (version, sha256, url) of the Windows x64 package in a runner release.
pub fn latest_runner(release: &Value) -> Option<(String, String, String)> {
    let v = release["tag_name"].as_str()?.trim_start_matches('v').to_string();
    let name = format!("actions-runner-win-x64-{v}.zip");
    let asset = release["assets"].as_array()?.iter().find(|a| a["name"].as_str() == Some(&name))?;
    let sha = asset["digest"].as_str()?.strip_prefix("sha256:")?.to_string();
    let url = asset["browser_download_url"].as_str()?.to_string();
    let ok = !v.is_empty() && v.chars().all(|c| c.is_ascii_digit() || c == '.') && sha.len() == 64 && sha.chars().all(|c| c.is_ascii_hexdigit()) && url.starts_with("https://github.com/actions/runner/releases/download/");
    ok.then_some((v, sha, url))
}

/// Bring the Windows runner package to GitHub's latest. Returns what happened.
pub fn runner_update(cfg: &Config, gh: &crate::gh::Gh, apply: bool) -> Result<String, String> {
    let rel: Value = serde_json::from_slice(gh.get("/repos/actions/runner/releases/latest")?.body()).map_err(|e| e.to_string())?;
    let (v, sha, url) = latest_runner(&rel).ok_or("the latest runner release has no Windows x64 package with a sha256")?;
    let have = installed(&cfg.win.dir);
    if have.as_deref() == Some(&v) {
        return Ok(format!("Windows runner {v} is installed and is the latest"));
    }
    let had = have.unwrap_or_else(|| "none".into());
    if !apply {
        return Ok(format!("Windows runner {had} is installed, {v} is the latest"));
    }
    let base = Path::new(&cfg.win.dir).join("runner");
    fs::create_dir_all(&base).map_err(|e| format!("{}: {e}", base.display()))?;
    let zip = base.join(format!("{v}.zip.part"));
    let tmp = base.join(format!("{v}.new"));
    let step = (|| -> Result<(), String> {
        gh.download(&url, &zip)?;
        let got = crate::sha::sha256_hex(&fs::read(&zip).map_err(|e| e.to_string())?);
        if !got.eq_ignore_ascii_case(&sha) {
            return Err(format!("the downloaded package has sha256 {got}, GitHub says {sha}: not installed"));
        }
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).map_err(|e| e.to_string())?;
        unpack(&zip, &tmp).map_err(|e| format!("unpacking the package failed: {e}"))?;
        if !tmp.join(LISTENER).is_file() {
            return Err(format!("unpacking the package failed: it holds no {LISTENER}"));
        }
        let dst = base.join(&v);
        let _ = fs::remove_dir_all(&dst);
        fs::rename(&tmp, &dst).map_err(|e| format!("{}: {e}", dst.display()))?;
        crate::util::write_atomic(base.join("current.txt"), v.as_bytes()).map_err(|e| e.to_string())
    })();
    let _ = fs::remove_file(&zip);
    let _ = fs::remove_dir_all(&tmp);
    step?;
    // Older packages go; slots that still run one keep their own links to its files.
    for e in fs::read_dir(&base).into_iter().flatten().flatten() {
        if e.path().is_dir() && e.file_name().to_string_lossy() != v.as_str() {
            let _ = fs::remove_dir_all(e.path());
        }
    }
    Ok(format!("Windows runner updated {had} -> {v}"))
}

/// Link every file of `src` into `dst` (a copy where a link cannot be made).
fn link_tree(src: &Path, dst: &Path) -> std::io::Result<u64> {
    fs::create_dir_all(dst)?;
    let mut n = 0;
    for e in fs::read_dir(src)? {
        let e = e?;
        let to = dst.join(e.file_name());
        if e.file_type()?.is_dir() {
            n += link_tree(&e.path(), &to)?;
        } else {
            if fs::hard_link(e.path(), &to).is_err() {
                fs::copy(e.path(), &to)?;
            }
            n += 1;
        }
    }
    Ok(n)
}

/// Clean the slot before either a warm reuse or a package refresh.
fn ensure_runner(dir: &str, slot: &Path, repo: &str, public: bool) -> Result<domain::Clean, String> {
    let clean = domain::prepare(slot, domain::Job::Windows(repo, Domain::for_job(public)))?;
    let rdir = clean.runner();
    let v = installed(dir).ok_or_else(|| format!("no Windows runner package in {dir}/runner: run ci-pool setup (or ci-pool runner-update)"))?;
    if fs::read_to_string(rdir.join(VERSION_MARKER)).map(|m| m.trim() == v).unwrap_or(false) && rdir.join(LISTENER).is_file() {
        for f in [".runner", ".credentials", ".credentials_rsaparams", ".agent", ".path", ".env"] {
            let _ = fs::remove_file(rdir.join(f));
        }
        return Ok(clean);
    }
    for e in fs::read_dir(rdir).into_iter().flatten().flatten() {
        if e.file_name() != "_work" {
            let _ = if e.path().is_dir() { fs::remove_dir_all(e.path()) } else { fs::remove_file(e.path()) };
        }
    }
    link_tree(&Path::new(dir).join("runner").join(&v), rdir).map_err(|e| format!("{}: {e}", rdir.display()))?;
    fs::write(rdir.join(VERSION_MARKER), &v).map_err(|e| e.to_string())?;
    Ok(clean)
}

/// The first slot of the repository that no other job holds. The open file is the hold.
fn acquire_slot(dir: &str, repo: &str, max: usize) -> Result<(usize, PathBuf, File), String> {
    let base = Path::new(dir).join("slots").join(dir_name(repo));
    for idx in 0..max.max(1) {
        let d = base.join(idx.to_string());
        domain::slot_dir(&d)?;
        if let Ok(f) = fs::OpenOptions::new().write(true).create(true).truncate(false).share_mode(0).open(d.join("lock")) {
            // When the slot was last taken: what `reclaim` goes by.
            let _ = f.set_modified(std::time::SystemTime::now());
            return Ok((idx, d, f));
        }
    }
    Err(format!("all {max} slots of {repo} are held"))
}

fn exec(a: &crate::cmd::winslot::WinSlot) -> Result<i32, String> {
    let (id, repo, dir) = (a.id, a.repo.clone(), a.dir.clone());
    let (mem_mb, max_secs, idle_kill): (u64, u64, u64) = (a.mem_mb, a.max_secs, a.idle_kill);
    let started = Instant::now();
    let mut jit = String::new();
    std::io::stdin().lock().read_line(&mut jit).map_err(|e| format!("read stdin: {e}"))?;
    let jit = jit.trim().to_string();
    if jit.is_empty() {
        return Err("empty jit config".into());
    }
    let (idx, sdir, _hold) = acquire_slot(&dir, &repo, a.max_slots)?;
    let clean = ensure_runner(&dir, &sdir, &repo, a.public)?;
    let rdir = clean.runner();
    let caches = cache_dir(&dir, &repo, a.public);
    fs::create_dir_all(caches.join("tool")).map_err(|e| format!("{}: {e}", caches.display()))?;
    let target = (a.targets > 0).then(|| sdir.join("target"));
    let host_cpus = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1);
    let mask = affinity(&a.cpus, host_cpus);
    let name = job_name(id);
    let job = Job::create(&name, mem_mb, mask)?;
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let mut cmd = crate::prog::other(exe);
    cmd.arg("win-in").arg(&name).arg(rdir.join(LISTENER)).arg("run").stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::inherit()).creation_flags(NO_WINDOW);
    cmd.env("CI_POOL_SHARED", if a.public { "0" } else { "1" });
    cmd.env("PATH", job_path(&std::env::var("PATH").unwrap_or_default()));
    cmd.env("ACTIONS_RUNNER_INPUT_JITCONFIG", &jit).env("CI_POOL_JOB", &name).envs(job_env(&caches, a.threads, target.as_deref()));
    let hook = hook_path(&dir);
    if !Path::new(&hook).is_file() {
        return Err(format!("hook script {hook} is missing: start the supervisor once, it writes it"));
    }
    cmd.env("ACTIONS_RUNNER_HOOK_JOB_STARTED", hook.replace('/', "\\")).env("CI_POOL_CONFIG", &a.hook_config);
    let mut child = clean.spawn(&mut cmd)?;
    let rx = input::messages(child.stdout.take());
    let (mut busy_at, mut ended, mut terminated, mut refused) = (None::<Instant>, "exit", false, 0u64);
    let (mut limit_mb, mut asked_at) = (mem_mb, 0u64);
    let mut base_paths = None;
    let mut so = std::io::stdout();
    loop {
        match rx.recv_timeout(TICK) {
            Ok(Msg::Out(l)) => {
                if l.contains("Running job:") && busy_at.is_none() {
                    busy_at = Some(Instant::now());
                }
                let _ = writeln!(so, "{l}").and_then(|_| so.flush());
                continue;
            }
            Ok(Msg::TestPaths(paths)) => {
                base_paths = Some(paths);
                continue;
            }
            Ok(Msg::Limit(mb)) => {
                let done = job.set_limit(mb);
                eprintln!("win-slot: memory limit set to {mb} MB: {}", if done { "done" } else { "refused by Windows" });
                if done {
                    limit_mb = mb;
                }
                continue;
            }
            Ok(Msg::Closed) if !terminated => {
                (terminated, ended) = (true, "stdin");
                job.end();
            }
            _ => {}
        }
        refused += job.refused();
        // Close to the limit: ask for more. The peak is all Windows tells; it only grows, so
        // one request is made per limit.
        let peak = job.usage().0;
        if crate::sched::near_limit(peak, limit_mb, asked_at) {
            asked_at = limit_mb;
            let _ = writeln!(so, "CIPOOL_NEED used_mb={peak} limit_mb={limit_mb}").and_then(|_| so.flush());
        }
        if matches!(child.try_wait(), Ok(Some(_))) {
            break;
        }
        let elapsed = started.elapsed().as_secs();
        let why = if busy_at.is_none() && elapsed > idle_kill {
            Some("idle")
        } else if elapsed > max_secs {
            Some("max")
        } else {
            None
        };
        if let (Some(w), false) = (why, terminated) {
            (terminated, ended) = (true, w);
            eprintln!("win-slot: ending the runner why={w} elapsed={elapsed}s");
            job.end();
        }
    }
    let code = child.wait().ok().and_then(|s| s.code()).unwrap_or(-1);
    while let Ok(m) = rx.try_recv() {
        match m {
            Msg::TestPaths(paths) => base_paths = Some(paths),
            Msg::Out(l) => {
                if let Err(e) = writeln!(so, "{l}") {
                    eprintln!("win-slot: forward runner output: {e}");
                }
            }
            Msg::Closed | Msg::Limit(_) => {}
        }
    }
    let (peak_mb, cpu_ms, left) = job.usage();
    if left > 0 {
        eprintln!("win-slot: ending {left} processes the job left behind");
        job.end();
    }
    // Counted, not guessed: the job object says each time it refused memory for the limit.
    let oom = refused + job.refused();
    // What the job's test result files say about the commit it checked out, for the supervisor.
    // Read before the kept build directory is emptied below: a nextest report is kept in it (a
    // file an earlier job left is not counted).
    if busy_at.is_some() {
        let name = repo.rsplit('/').next().unwrap_or("");
        let checkout = rdir.join("_work").join(name).join(name);
        if !name.is_empty() && checkout.is_dir() {
            let build_dirs: Vec<&Path> = target.as_deref().into_iter().collect();
            let globs = crate::flaky::result_paths_of(&a.hook_config).with_base_paths(base_paths);
            if let Some(tests) = globs.and_then(|g| crate::flaky::batch_line(&checkout, &build_dirs, crate::flaky::began(started), &g)) {
                let _ = writeln!(so, "{}{tests}", crate::flaky::PREFIX);
            }
        }
    }
    if let Some(t) = &target {
        let cap: u64 = a.target_cap_mb;
        if cap > 0 && dir_size_mb(t) > cap {
            eprintln!("win-slot: the kept build directory is over {cap} MB and is emptied");
            let _ = fs::remove_dir_all(t);
        }
    }
    // The peak Windows reports counts the allocation it refused (measured: 322 MB under a
    // limit of 300 MB, of which the job got 256); what the job had is never above the limit.
    let peak_mb = if limit_mb > 0 { peak_mb.min(limit_mb) } else { peak_mb };
    let _ = writeln!(
        so,
        "CIPOOL_END exit={code} busy={} busy_secs={} ended={ended} ws_mb={peak_mb} peak_mb={peak_mb} freed_mb=0 cpu_ms={cpu_ms} oom={oom} high=0 secs={} slot={idx} at={}",
        u8::from(busy_at.is_some()),
        busy_at.map(|t| t.elapsed().as_secs()).unwrap_or(0),
        started.elapsed().as_secs(),
        now()
    );
    let _ = so.flush();
    Ok(code)
}

/// `ci-pool win-slot ...`: one job on Windows. The supervisor starts it and writes the runner's
/// one-job credential to its stdin.
pub fn run(a: &crate::cmd::winslot::WinSlot) -> i32 {
    match exec(a) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("win-slot: {e}");
            70
        }
    }
}

/// `ci-pool win-in JOB PROGRAM ARGS...`: join the job object, then run the program. Everything
/// the program starts is then in the job object too.
pub fn inner(argv: &[String]) -> i32 {
    let (Some(name), Some(program)) = (argv.first(), argv.get(1)) else {
        eprintln!("win-in: usage: win-in JOB PROGRAM ARGS...");
        return 64;
    };
    if let Err(e) = join_job(name) {
        eprintln!("win-in: {e}");
        return 70;
    }
    match crate::prog::other(program).args(&argv[2..]).status() {
        Ok(s) => s.code().unwrap_or(-1),
        Err(e) => {
            eprintln!("win-in: {program}: {e}");
            70
        }
    }
}

/// Whether a job may run on Windows. On top of what holds in the distro: nothing from a fork,
/// because jobs on Windows share a user and the files.
pub fn decide(cfg: &Config, repo: &str, event: &str, payload: Option<&Value>, shared: bool) -> Result<(), String> {
    // The slot and its caches were chosen before the job was known. One that private
    // repositories use is not given to a public one.
    if shared && payload.and_then(|p| p["repository"]["private"].as_bool()) == Some(false) {
        return Err(format!("{repo} is public and this Windows slot is shared with private repositories. List it under `repos` (and `public_repos`) to give it slots of its own, or use the Linux pool"));
    }
    if crate::admit::outside(repo, event, payload) {
        return Err("a pull request from a fork is not run on Windows: jobs there are not kept apart from each other. Use the Linux pool for it".into());
    }
    crate::admit::decide(cfg, repo, event, payload)
}

/// `ci-pool win-hook`: the runner's job-started hook. A job the pool does not run is ended
/// together with its runner, before its first step.
pub fn hook() -> i32 {
    let refuse = |why: String| -> i32 {
        println!("::error::ci-pool refused this run: {why}");
        let _ = std::io::stdout().flush();
        // Nothing of the job runs while the hook lives; ending the job object ends the runner
        // and this process with it.
        if !std::env::var("CI_POOL_JOB").map(|j| end_job(&j)).unwrap_or(false) {
            return 1;
        }
        loop {
            std::thread::sleep(Duration::from_secs(3600));
        }
    };
    let repo = match std::env::var("GITHUB_REPOSITORY") {
        Ok(r) if !r.is_empty() => r,
        _ => return refuse("the runner did not say which repository it is for".into()),
    };
    let event = std::env::var("GITHUB_EVENT_NAME").unwrap_or_default();
    let path = std::env::var("CI_POOL_CONFIG").unwrap_or_default();
    let cfg = match crate::config::load(&path) {
        Ok(c) => c,
        Err(e) => return refuse(format!("it cannot read {path}: {e}")),
    };
    let payload = std::env::var("GITHUB_EVENT_PATH").ok().and_then(|p| fs::read(p).ok()).and_then(|b| serde_json::from_slice::<Value>(&b).ok());
    match decide(&cfg, &repo, &event, payload.as_ref(), std::env::var("CI_POOL_SHARED").map(|v| v != "0").unwrap_or(true)) {
        Ok(()) => {
            println!("ci-pool: {event} on {repo} allowed on Windows");
            0
        }
        Err(why) => refuse(why),
    }
}

/// The slot of `repo` a job used last (or slot `want`), with its lock held.
fn last_slot(dir: &str, repo: &str, want: Option<usize>) -> Result<(usize, PathBuf, File), String> {
    // Slots belong to what the pool serves: the repository, or its whole account. In an
    // account's slot the repository is there once a job checked it out.
    let (owner, name) = repo.split_once('/').unwrap_or((repo, repo));
    let mut found: Vec<(std::time::SystemTime, usize, PathBuf)> = Vec::new();
    for (base, shared) in [(dir_name(repo), false), (dir_name(owner), true)] {
        let base = Path::new(dir).join("slots").join(base);
        for e in fs::read_dir(&base).into_iter().flatten().flatten() {
            let Some(idx) = e.file_name().to_string_lossy().parse::<usize>().ok() else { continue };
            let work = e.path().join("runner").join("_work");
            let at = if shared { work.join(name).metadata() } else { e.path().join("runner").join(VERSION_MARKER).metadata() };
            if let Ok(t) = at.and_then(|m| m.modified()) {
                found.push((t, idx, e.path()));
            }
        }
    }
    found.sort();
    let (idx, d) = found.iter().rev().find(|f| want.is_none_or(|w| w == f.1)).map(|f| (f.1, f.2.clone())).ok_or_else(|| format!("no job of {repo} has run on Windows here"))?;
    let hold = fs::OpenOptions::new().write(true).share_mode(0).open(d.join("lock")).map_err(|_| format!("slot {idx} of {repo} is held by a running job (or does not exist)"))?;
    Ok((idx, d, hold))
}

/// Where the checkout of `repo` is inside a slot's runner directory, if a job made one.
fn checkout_dir(rdir: &Path, repo: &str) -> PathBuf {
    let name = repo.rsplit('/').next().unwrap_or(repo);
    let d = rdir.join("_work").join(name).join(name);
    if d.is_dir() { d } else { rdir.to_path_buf() }
}

/// `ci-pool enter owner/name --win`: a shell where the repository's last Windows job ran, with
/// the job's memory limit, caches and environment. The slot is held meanwhile.
pub fn enter(cfg: &Config, repo: &str, class: &crate::config::Class, slot: Option<usize>, mem_mb: u64, command: Option<&str>) -> Result<i32, String> {
    let (idx, sdir, _hold) = last_slot(&cfg.win.dir, repo, slot)?;
    let public = cfg.public_repos.iter().any(|p| p.eq_ignore_ascii_case(repo));
    let name = job_name(crate::util::now_ms());
    let _job = Job::create(&name, mem_mb, 0)?;
    let target = (class.targets > 0).then(|| sdir.join("target"));
    let cwd = checkout_dir(&sdir.join("runner"), repo);
    eprintln!("ci-pool: slot {idx} of {repo} on Windows, in {} (memory limit {mem_mb} MB); the slot is held until this shell ends", cwd.display());
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let mut cmd = crate::prog::other(exe);
    cmd.arg("win-in").arg(&name).arg("powershell.exe").arg("-NoLogo");
    if let Some(c) = command {
        cmd.args(["-NoProfile", "-Command", c]);
    }
    cmd.env("PATH", job_path(&std::env::var("PATH").unwrap_or_default()));
    let status = cmd.current_dir(&cwd).envs(job_env(&cache_dir(&cfg.win.dir, repo, public), class.threads, target.as_deref())).status().map_err(|e| e.to_string())?;
    Ok(status.code().unwrap_or(-1))
}

/// Directories of a runner's `_work` that are not a job's workspace.
const WORK_RESERVED: [&str; 4] = ["_tool", "_actions", "_temp", "_PipelineMapping"];

/// What a slot no job holds still keeps from its last job.
pub struct Idle {
    pub slot: PathBuf,
    /// When a job last took the slot, in seconds since 1970.
    pub last_used: u64,
    /// The workspaces (checkouts and what was built in them) and the slot's kept Rust builds.
    pub work: Vec<PathBuf>,
    /// The slot's lock, held: while this is open no job starts in the slot.
    _hold: Option<File>,
}

/// Every slot no job holds that keeps a workspace. Each comes back held.
pub fn idle_slots(dir: &str) -> Vec<Idle> {
    let mut out = Vec::new();
    for repo in fs::read_dir(Path::new(dir).join("slots")).into_iter().flatten().flatten() {
        for slot in fs::read_dir(repo.path()).into_iter().flatten().flatten().filter(|e| e.path().is_dir()) {
            let Ok(hold) = fs::OpenOptions::new().write(true).share_mode(0).open(slot.path().join("lock")) else { continue };
            let last_used = hold.metadata().and_then(|m| m.modified()).ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map(|d| d.as_secs()).unwrap_or(0);
            let mut work: Vec<PathBuf> = fs::read_dir(slot.path().join("runner").join("_work"))
                .into_iter()
                .flatten()
                .flatten()
                .filter(|e| e.path().is_dir() && !WORK_RESERVED.contains(&e.file_name().to_string_lossy().as_ref()))
                .map(|e| e.path())
                .collect();
            // Where a class that keeps Rust builds has them written: beside the runner, not in
            // its workspace (`CARGO_TARGET_DIR` in `exec`).
            let target = slot.path().join("target");
            if fs::read_dir(&target).map(|mut d| d.next().is_some()).unwrap_or(false) {
                work.push(target);
            }
            if !work.is_empty() {
                out.push(Idle { slot: slot.path(), last_used, work, _hold: Some(hold) });
            }
        }
    }
    out
}

/// Make room on the drive jobs build on: remove what idle slots keep, the slot used longest
/// ago first, until `goal_mb` are free. The next job of such a slot checks out and builds from
/// nothing, so no more is removed than it takes: free space is measured again after each slot.
/// One line per slot touched. A drive that cannot be measured is left alone.
pub fn reclaim(mut idle: Vec<Idle>, goal_mb: u64, free: &dyn Fn() -> Option<u64>, remove: &dyn Fn(&Path) -> std::io::Result<()>) -> Vec<String> {
    idle.sort_by_key(|i| i.last_used);
    let mut out = Vec::new();
    for i in idle {
        let Some(before) = free() else { break };
        if before >= goal_mb {
            break;
        }
        let failed: Vec<String> = i.work.iter().filter_map(|w| remove(w).err().map(|e| format!("{}: {e}", w.display()))).collect();
        let after = free().unwrap_or(before);
        let slot = i.slot.to_string_lossy().replace('\\', "/");
        out.push(match failed.is_empty() {
            true => format!("reclaim slot={slot} freed_mb={} free_mb={after} goal_mb={goal_mb}", after.saturating_sub(before)),
            false => format!("reclaim slot={slot} freed_mb={} free_mb={after} goal_mb={goal_mb} could not remove {}", after.saturating_sub(before), failed.join("; ")),
        });
    }
    out
}

/// What jobs on Windows keep on this machine, one line each. With `apply`, what is left over
/// goes (stand-in directories of `win-check`, runner packages that are not the current one);
/// with `all` too, every slot and cache no job holds.
pub fn clean(cfg: &Config, apply: bool, all: bool) -> Vec<String> {
    let dir = Path::new(&cfg.win.dir);
    let mut out = Vec::new();
    let current = installed(&cfg.win.dir);
    let gone = |p: &Path, why: &str, out: &mut Vec<String>, rm: bool| {
        let size = dir_size_mb(p);
        let done = rm && fs::remove_dir_all(p).is_ok();
        out.push(format!("{} ({size} MB){}", p.to_string_lossy().replace('\\', "/"), if done { format!("  <- {why}: removed") } else if rm { format!("  <- {why}: could not be removed") } else if why.is_empty() { String::new() } else { format!("  <- {why}") }));
    };
    for e in fs::read_dir(dir.join("runner")).into_iter().flatten().flatten().filter(|e| e.path().is_dir()) {
        let old = current.as_deref() != Some(e.file_name().to_string_lossy().as_ref());
        gone(&e.path(), if old { "not the current runner package" } else { "" }, &mut out, apply && old);
    }
    for e in fs::read_dir(dir).into_iter().flatten().flatten().filter(|e| e.path().is_dir() && e.file_name().to_string_lossy().starts_with("check-")) {
        gone(&e.path(), "left by win-check", &mut out, apply);
    }
    for repo in fs::read_dir(dir.join("slots")).into_iter().flatten().flatten() {
        for slot in fs::read_dir(repo.path()).into_iter().flatten().flatten().filter(|e| e.path().is_dir()) {
            // A slot whose lock cannot be taken is running a job.
            let free = fs::OpenOptions::new().write(true).share_mode(0).open(slot.path().join("lock")).is_ok() || !slot.path().join("lock").exists();
            if free {
                gone(&slot.path(), if all { "a slot no job holds" } else { "" }, &mut out, apply && all);
            } else {
                out.push(format!("{}  <- a job is running in it", slot.path().to_string_lossy().replace('\\', "/")));
            }
        }
    }
    for e in fs::read_dir(dir.join("cache")).into_iter().flatten().flatten().filter(|e| e.path().is_dir()) {
        gone(&e.path(), if all { "caches" } else { "" }, &mut out, apply && all);
    }
    if out.is_empty() {
        out.push("nothing: no job has run on Windows here".into());
    }
    out
}

/// What stands in for the runner in `ci-pool win-check`: this program under the runner's name.
/// It does what `CI_POOL_STANDIN` says, the way a job would.
pub fn standin() -> Option<i32> {
    let what = std::env::var("CI_POOL_STANDIN").ok()?;
    let exe = std::env::current_exe().ok()?;
    if exe.file_name()?.to_string_lossy() != "Runner.Listener.exe" {
        return None;
    }
    let say = |l: &str| {
        println!("{l}");
        let _ = std::io::stdout().flush();
    };
    if what != "idle" {
        say("Running job: stand-in");
    }
    Some(match what.as_str() {
        "idle" => {
            std::thread::sleep(Duration::from_secs(600));
            0
        }
        "hog" => {
            // Take memory until Windows says no; a job that gets past its limit shows as GOT.
            let mut held: Vec<Vec<u8>> = Vec::new();
            for i in 1..=64u64 {
                let mut v: Vec<u8> = Vec::new();
                if v.try_reserve_exact(64 << 20).is_err() {
                    say(&format!("REFUSED at_mb={}", i * 64));
                    return Some(3);
                }
                v.resize(64 << 20, 1);
                held.push(v);
                say(&format!("GOT mb={}", i * 64));
            }
            0
        }
        "grow" => {
            // Needs 640 MB in the end and takes it a piece at a time, as a build does.
            let mut held: Vec<Vec<u8>> = Vec::new();
            for i in 1..=10u64 {
                let mut v: Vec<u8> = Vec::new();
                if v.try_reserve_exact(64 << 20).is_err() {
                    say(&format!("REFUSED at_mb={}", i * 64));
                    return Some(3);
                }
                v.resize(64 << 20, 1);
                held.push(v);
                std::thread::sleep(Duration::from_millis(400));
            }
            say("GREW mb=640");
            0
        }
        "kids" => {
            // As a build does: the memory is taken two processes down (a shell, then a tool).
            let ps = "$b = New-Object byte[] 419430400; for ($i = 0; $i -lt $b.Length; $i += 4096) { $b[$i] = 1 }; Start-Sleep -Milliseconds 1500";
            let st = crate::prog::other("cmd.exe").args(["/c", "powershell.exe", "-NoProfile", "-Command", ps]).stdin(Stdio::null()).status();
            say(&format!("KIDS code={}", st.ok().and_then(|s| s.code()).unwrap_or(-1)));
            0
        }
        "tree" => {
            let child = crate::prog::other("cmd.exe").args(["/c", "ping -n 120 127.0.0.1 >nul"]).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn();
            say(&format!("LEFT pid={}", child.map(|c| c.id()).unwrap_or(0)));
            0
        }
        "hook" => {
            // What the runner does before the first step: the hook, with the job's event.
            let hook = std::env::var("ACTIONS_RUNNER_HOOK_JOB_STARTED").unwrap_or_default();
            let st = crate::prog::other("powershell.exe").args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-File", &hook]).status();
            say(&format!("AFTER_HOOK code={}", st.ok().and_then(|s| s.code()).unwrap_or(-1)));
            0
        }
        "show" => {
            let (mut mine, mut all) = (0usize, 0usize);
            // SAFETY: both out-pointers are valid locals.
            unsafe { GetProcessAffinityMask(GetCurrentProcess(), &mut mine, &mut all) };
            say(&format!("MASK={mine}"));
            // As the runner finds a shell: the first bash.exe along PATH, nothing else.
            let first = std::env::split_paths(&std::env::var("PATH").unwrap_or_default()).map(|d| d.join("bash.exe")).find(|p| p.is_file()).unwrap_or_default();
            let bash = crate::prog::other(first).args(["-c", "echo $MSYSTEM"]).output().map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string()).unwrap_or_default();
            say(&format!("BASH={}", if bash.is_empty() { "not Git's" } else { "git" }));
            for k in ["RUNNER_TOOL_CACHE", "CARGO_TARGET_DIR", "CARGO_BUILD_JOBS"] {
                say(&format!("{k}={}", std::env::var(k).unwrap_or_default().replace('\\', "/")));
            }
            0
        }
        "wait" => {
            std::thread::sleep(Duration::from_secs(600));
            0
        }
        _ => 0,
    })
}

/// Unpack a zip file into a directory. An entry whose path would leave the directory is an
/// error, not a file somewhere else.
fn unpack(zip: &Path, into: &Path) -> Result<(), String> {
    let file = File::open(zip).map_err(|e| format!("{}: {e}", zip.display()))?;
    zip::ZipArchive::new(file).and_then(|mut a| a.extract(into)).map_err(|e| e.to_string())
}

fn alive(pid: u32) -> bool {
    crate::winsys::pid_alive(pid)
}

/// `ci-pool win-check`: run stand-in jobs through the real Windows slot and say what held.
/// Needs no GitHub and no runner package; everything it makes is in a directory it removes.
pub fn check(a: &crate::cli::Conf, needs: crate::config::Needs) -> i32 {
    let step = (|| -> Result<bool, String> {
        let exe = std::env::current_exe().map_err(|e| e.to_string())?;
        let cfg = crate::settings::load_cfg(&a.path(needs))?;
        let dir = format!("{}/check-{}", cfg.win.dir, std::process::id());
        let pkg = Path::new(&dir).join("runner").join("0.0.0");
        fs::create_dir_all(pkg.join("bin")).map_err(|e| e.to_string())?;
        fs::copy(&exe, pkg.join(LISTENER)).map_err(|e| e.to_string())?;
        fs::write(Path::new(&dir).join("runner").join("current.txt"), "0.0.0").map_err(|e| e.to_string())?;
        fs::write(hook_path(&dir), hook_script(&exe.to_string_lossy())).map_err(|e| e.to_string())?;
        let conf = format!("{dir}/ci-pool.toml");
        fs::write(&conf, fs::read(a.path(needs)).map_err(|e| e.to_string())?).map_err(|e| e.to_string())?;
        let event = format!("{dir}/event.json");
        fs::write(&event, r#"{"repository":{"private":true},"pull_request":{"head":{"repo":{"full_name":"stranger/check"}}}}"#).map_err(|e| e.to_string())?;
        // (what the stand-in does, memory limit, idle limit, close stdin after ms)
        let run = |what: &str, mem: u64, idle: u64, close_ms: u64| -> Result<(String, Vec<String>, u128), String> {
            let t0 = Instant::now();
            let mut c = crate::prog::other(&exe);
            c.args(["win-slot", "--id", &(now() % 100_000 * 10 + what.len() as u64).to_string(), "--repo", "check/standin", "--dir", &dir, "--mem-mb", &mem.to_string(), "--max-secs", "120", "--idle-kill", &idle.to_string(), "--hook-config", &conf, "--cpus", "0-1", "--threads", "2", "--targets", "1"]);
            c.env("CI_POOL_STANDIN", what).env("GITHUB_REPOSITORY", "check/standin").env("GITHUB_EVENT_NAME", "pull_request").env("GITHUB_EVENT_PATH", &event);
            let mut child = c.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null()).creation_flags(NO_WINDOW).spawn().map_err(|e| e.to_string())?;
            let mut stdin = child.stdin.take();
            if let Some(w) = stdin.as_mut() {
                let _ = w.write_all(b"stand-in\n").and_then(|_| w.flush());
            }
            if close_ms > 0 {
                std::thread::sleep(Duration::from_millis(close_ms));
                drop(stdin.take());
            }
            // As the supervisor does: a slot that asks for memory is given 1000 MB.
            let mut lines: Vec<String> = Vec::new();
            for l in BufReader::new(child.stdout.take().ok_or("no stdout")?).lines().map_while(Result::ok) {
                if l.starts_with("CIPOOL_NEED ") && what == "grow" {
                    if let Some(w) = stdin.as_mut() {
                        let _ = w.write_all(b"limit 1000\n").and_then(|_| w.flush());
                    }
                }
                lines.push(l);
            }
            let _ = child.wait();
            drop(stdin);
            let end = lines.iter().find_map(|l| l.strip_prefix("CIPOOL_END ")).unwrap_or("").to_string();
            Ok((end, lines, t0.elapsed().as_millis()))
        };
        let field = |end: &str, k: &str| end.split_whitespace().find_map(|kv| kv.strip_prefix(&format!("{k}=")).map(str::to_string)).unwrap_or_default();
        let num = |end: &str, k: &str| field(end, k).parse::<u64>().unwrap_or(u64::MAX);
        let mut all = true;
        let mut say = |ok: bool, what: String| {
            all &= ok;
            println!("{} {what}", if ok { "PASS" } else { "FAIL" });
        };
        let free0 = crate::winsys::avail_mem_mb().unwrap_or(0);
        let (end, _, ms) = run("ok", 500, 30, 0)?;
        say(field(&end, "exit") == "0" && field(&end, "busy") == "1" && field(&end, "ended") == "exit", format!("a job that passes: {ms} ms from start to end line ({end})"));
        let (end, lines, ms) = run("hog", 300, 30, 0)?;
        let got = lines.iter().filter(|l| l.starts_with("GOT")).count() as u64 * 64;
        say(got < 300 && num(&end, "peak_mb") <= 300 && (1..1000).contains(&num(&end, "oom")) && field(&end, "exit") != "0", format!("a job that takes memory without end, limit 300 MB: got {got} MB, then Windows refused it {} time(s), each one counted; {ms} ms", field(&end, "oom")));
        let (end, lines, _) = run("grow", 300, 30, 0)?;
        let asked = lines.iter().find(|l| l.starts_with("CIPOOL_NEED ")).cloned().unwrap_or_default();
        say(!asked.is_empty() && lines.iter().any(|l| l == "GREW mb=640") && field(&end, "exit") == "0" && field(&end, "oom") == "0", format!("a job that needs 640 MB under a 300 MB limit asks before it is refused ({asked}), is given 1000 MB and passes; peak {} MB", field(&end, "peak_mb")));
        let (end, lines, _) = run("show", 500, 30, 0)?;
        let has = |l: &str| lines.iter().any(|x| x == l);
        say(has("BASH=git"), "`shell: bash` reaches Git's bash, not the WSL launcher".into());
        say(has("MASK=3") && has("CARGO_BUILD_JOBS=2") && has(&format!("CARGO_TARGET_DIR={dir}/slots/check_standin/0/target")) && has(&format!("RUNNER_TOOL_CACHE={dir}/cache/private/tool")) && field(&end, "oom") == "0", "a job is held to the CPUs it was given (0-1), told its thread count, and pointed at the shared caches and its kept build directory".into());
        let (end, _, ms) = run("idle", 500, 2, 0)?;
        say(field(&end, "ended") == "idle" && ms < 10_000, format!("a runner that takes no job is ended after its idle limit of 2 s: {ms} ms"));
        let (end, lines, _) = run("kids", 2000, 60, 0)?;
        let peak = field(&end, "peak_mb").parse::<u64>().unwrap_or(0);
        say(lines.iter().any(|l| l == "KIDS code=0") && peak >= 400, format!("memory taken by a process two levels below the runner (400 MB) is counted against the job: peak {peak} MB"));
        let (end, lines, _) = run("tree", 500, 30, 0)?;
        let pid = lines.iter().find_map(|l| l.strip_prefix("LEFT pid=")).and_then(|p| p.parse::<u32>().ok()).unwrap_or(0);
        say(pid > 0 && !alive(pid) && field(&end, "exit") == "0", format!("a process the job left behind (pid {pid}) is gone when the slot ends"));
        let (end, _, ms) = run("wait", 500, 30, 1500)?;
        say(field(&end, "ended") == "stdin" && ms < 8_000, format!("the supervisor closing the slot ends the job: {ms} ms"));
        let (end, lines, _) = run("hook", 500, 30, 0)?;
        say(!lines.iter().any(|l| l.starts_with("AFTER_HOOK")) && field(&end, "exit") != "0", format!("a pull request from a fork is refused before its first step ({})", lines.iter().find(|l| l.contains("refused")).map(|l| l.trim_start_matches("::error::")).unwrap_or("no message")));
        fs::write(&event, r#"{"repository":{"private":true},"pull_request":{"head":{"repo":{"full_name":"check/standin"}}}}"#).map_err(|e| e.to_string())?;
        let (_, lines, _) = run("hook", 500, 30, 0)?;
        say(lines.iter().any(|l| l == "AFTER_HOOK code=0"), "a pull request of the repository itself gets past the hook".into());
        let free1 = crate::winsys::avail_mem_mb().unwrap_or(0);
        println!("     Windows free memory before {free0} MB, after {free1} MB");
        fs::remove_dir_all(&dir).map_err(|e| format!("{dir}: {e}"))?;
        Ok(all)
    })();
    match step {
        Ok(true) => 0,
        Ok(false) => 1,
        Err(e) => {
            println!("FAIL win-check: {e}");
            70
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_windows_push_after_a_visibility_change_gets_no_private_checkout_or_target() {
        let root = std::env::temp_dir().join(format!("cipool-visibility-{}", std::process::id()));
        let dir = root.to_str().unwrap();
        fs::create_dir_all(root.join("runner/v/bin")).unwrap();
        fs::write(root.join("runner/current.txt"), "v").unwrap();
        fs::write(root.join("runner/v").join(LISTENER), "listener").unwrap();
        for public in [false, true] {
            let (idx, slot, _hold) = acquire_slot(dir, "o/r", 1).unwrap();
            assert_eq!(idx, 0);
            let clean = ensure_runner(dir, &slot, "o/r", public).unwrap();
            let runner = clean.runner();
            for p in [runner.join("_work/private"), slot.join("target/private")] {
                if public {
                    assert!(!p.exists(), "{}", p.display());
                } else {
                    fs::create_dir_all(p).unwrap();
                }
            }
            if public {
                let warm = runner.join("_work/public");
                fs::create_dir_all(&warm).unwrap();
                ensure_runner(dir, &slot, "o/r", true).unwrap();
                assert!(warm.is_dir());
            }
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_file_a_running_job_holds_open_does_not_keep_the_other_from_being_written() {
        use std::os::windows::fs::OpenOptionsExt;
        // The wait for a held file is counted per pass of the process: not while another test holds files (see `util::HOLDING`).
        let _one = crate::util::HOLDING.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("cipool-wsync-{}-{}", std::process::id(), crate::util::now_ms()));
        let mut cfg = crate::config::parse(crate::config::SAMPLE).unwrap();
        cfg.win.dir = dir.to_string_lossy().into_owned();
        sync(&cfg, b"one = 1\n").unwrap();
        let (hook, conf) = (hook_path(&cfg.win.dir), hook_config(&cfg));
        std::fs::write(&hook, b"an old hook").unwrap();
        // The job's hook is running: its script is open for reading and shares nothing else.
        let held = std::fs::OpenOptions::new().read(true).share_mode(1).open(&hook).unwrap();
        let e = sync(&cfg, b"two = 2\n").unwrap_err();
        assert!(e.contains("hook.ps1"), "the error names the file that failed: {e}");
        assert_eq!(std::fs::read(&conf).unwrap(), b"two = 2\n", "before: the loop stopped at the hook and the config was never written");
        drop(held);
        sync(&cfg, b"two = 2\n").unwrap();
        assert!(std::fs::read_to_string(&hook).unwrap().contains("win-hook"), "the next pass writes it");
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn idle(name: &str, last_used: u64) -> Idle {
        Idle { slot: PathBuf::from(name), last_used, work: vec![PathBuf::from(name).join("w")], _hold: None }
    }

    #[test]
    fn reclaim_removes_the_slot_used_longest_ago_first_and_stops_at_the_goal() {
        let free = std::cell::Cell::new(1000u64);
        let gone = std::cell::RefCell::new(Vec::new());
        let remove = |p: &Path| {
            gone.borrow_mut().push(p.to_string_lossy().replace('\\', "/"));
            free.set(free.get() + 3000);
            Ok(())
        };
        let lines = reclaim(vec![idle("new", 300), idle("old", 100), idle("mid", 200)], 6000, &|| Some(free.get()), &remove);
        assert_eq!(*gone.borrow(), vec!["old/w", "mid/w"]);
        assert_eq!(lines.len(), 2);
        assert!(lines[0].contains("slot=old freed_mb=3000 free_mb=4000 goal_mb=6000"), "{}", lines[0]);
    }

    #[test]
    fn reclaim_touches_nothing_with_room_or_without_a_measurement() {
        let never = |_: &Path| -> std::io::Result<()> { panic!("nothing is to be removed") };
        assert!(reclaim(vec![idle("a", 1)], 500, &|| Some(500), &never).is_empty());
        assert!(reclaim(vec![idle("a", 1)], 500, &|| None, &never).is_empty());
        assert!(reclaim(Vec::new(), 500, &|| Some(0), &never).is_empty());
    }

    #[test]
    fn reclaim_says_what_could_not_be_removed_and_goes_on() {
        let refuse = |_: &Path| Err(std::io::Error::new(std::io::ErrorKind::PermissionDenied, "in use"));
        let lines = reclaim(vec![idle("a", 1), idle("b", 2)], 500, &|| Some(0), &refuse);
        assert_eq!(lines.len(), 2);
        assert!(lines[0].contains("freed_mb=0") && lines[0].contains("could not remove") && lines[0].contains("in use"), "{}", lines[0]);
    }

    #[test]
    fn idle_slots_are_the_unheld_ones_with_a_workspace_and_come_back_held() {
        let dir = std::env::temp_dir().join(format!("ci-pool-idle-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let d = dir.to_str().unwrap();
        // Slot 0 is held by a job, slot 1 is idle with a workspace, slot 2 is idle and empty.
        let (_, s0, held) = acquire_slot(d, "o/r", 3).unwrap();
        let (_, s1, f1) = acquire_slot(d, "o/r", 3).unwrap();
        let (_, s2, f2) = acquire_slot(d, "o/r", 3).unwrap();
        for s in [&s0, &s1] {
            fs::create_dir_all(s.join("runner/_work/r/r/target")).unwrap();
            fs::create_dir_all(s.join("runner/_work/_tool")).unwrap();
            let f = s.join("runner/_work/r/r/target/x.o");
            fs::write(&f, "x").unwrap();
            let mut p = fs::metadata(&f).unwrap().permissions();
            p.set_readonly(true);
            fs::set_permissions(&f, p).unwrap();
        }
        fs::create_dir_all(s2.join("runner/_work/_tool")).unwrap();
        // A kept Rust build is beside the runner; an empty one is nothing to remove.
        fs::create_dir_all(s1.join("target/debug")).unwrap();
        fs::create_dir_all(s2.join("target")).unwrap();
        drop((f1, f2));
        let found = idle_slots(d);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].slot, s1);
        assert_eq!(found[0].work, vec![s1.join("runner").join("_work").join("r"), s1.join("target")]);
        assert!(found[0].last_used > 0);
        // While it is held, a job takes another slot instead of this one.
        let (idx, _, f) = acquire_slot(d, "o/r", 4).unwrap();
        assert_eq!(idx, 2);
        drop(f);
        drop(found);
        // A slot whose checkout is gone but whose build is kept is still found.
        fs::remove_dir_all(s1.join("runner/_work/r")).unwrap();
        let found = idle_slots(d);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].work, vec![s1.join("target")]);
        fs::create_dir_all(s1.join("runner/_work/r/r")).unwrap();
        drop(found);
        let found = idle_slots(d);
        // The real removal takes read-only files too, and leaves the runner's own directories.
        let lines = reclaim(found, u64::MAX, &|| Some(0), &|p| fs::remove_dir_all(p));
        assert!(lines.len() == 1 && !lines[0].contains("could not"), "{lines:?}");
        assert!(!s1.join("runner/_work/r").exists() && !s1.join("target").exists() && s1.join("runner/_work/_tool").exists());
        assert!(s0.join("runner/_work/r/r/target/x.o").exists());
        drop(held);
        let _ = fs::remove_dir_all(&dir);
    }

    fn zip_with(dir: &Path, entries: &[(&str, &str)]) -> PathBuf {
        let path = dir.join("p.zip");
        let mut w = zip::ZipWriter::new(File::create(&path).unwrap());
        for (name, text) in entries {
            w.start_file(*name, zip::write::SimpleFileOptions::default()).unwrap();
            w.write_all(text.as_bytes()).unwrap();
        }
        w.finish().unwrap();
        path
    }

    #[test]
    fn a_package_is_unpacked_with_its_directories() {
        let dir = std::env::temp_dir().join(format!("ci-pool-unpack-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("out")).unwrap();
        let zip = zip_with(&dir, &[("run.cmd", "one"), ("bin/Runner.Listener.exe", "two")]);
        unpack(&zip, &dir.join("out")).unwrap();
        assert_eq!(fs::read_to_string(dir.join("out/run.cmd")).unwrap(), "one");
        assert_eq!(fs::read_to_string(dir.join("out/bin/Runner.Listener.exe")).unwrap(), "two");
        assert!(unpack(&dir.join("missing.zip"), &dir.join("out")).is_err());
        fs::write(dir.join("bad.zip"), "not a zip").unwrap();
        assert!(unpack(&dir.join("bad.zip"), &dir.join("out")).is_err());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn an_entry_that_points_outside_is_not_written_there() {
        let dir = std::env::temp_dir().join(format!("ci-pool-unpack-out-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("out")).unwrap();
        let zip = zip_with(&dir, &[("../escaped.txt", "no")]);
        let _ = unpack(&zip, &dir.join("out"));
        assert!(!dir.join("escaped.txt").exists());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_windows_job_is_named_limited_and_told_apart() {
        let cfg = crate::config::parse(crate::config::SAMPLE).unwrap();
        let s = WinSpec { id: 7, repo: "O/R x".into(), mem_max_mb: 3000, max_secs: 600, public: true, threads: 2, cpus: "0-1".into(), targets: 1 };
        let a = slot_args(&cfg, &s, "C:/x/ci-pool.toml");
        let has = |k: &str, v: &str| a.windows(2).any(|w| w[0] == k && w[1] == v);
        assert!(a[0] == "win-slot" && has("--mem-mb", "3000") && has("--max-secs", "600") && has("--hook-config", "C:/x/ci-pool.toml") && a.contains(&"--public".to_string()));
        assert_eq!((job_name(7), dir_name("O/R x"), dir_name("../..")), ("ci-pool-slot-7".to_string(), "o_r_x".to_string(), "_".to_string()));
        assert!(has("--cpus", "0-1") && has("--threads", "2") && has("--targets", "1"));
        // Private repositories share caches; a public one has its own.
        assert_eq!(cache_dir("D:/w", "o/a", false), cache_dir("D:/w", "o/b", false));
        assert_ne!(cache_dir("D:/w", "o/a", true), cache_dir("D:/w", "o/b", true));
        assert_ne!(cache_dir("D:/w", "o/a", true), cache_dir("D:/w", "o/a", false));
        // Git's bash is found beside git, and goes ahead of the WSL launcher in System32.
        let there = |p: &Path| ["C:/G/cmd/git.exe", "C:/G/bin/bash.exe", "C:/Windows/System32/bash.exe"].contains(&p.to_string_lossy().replace('\\', "/").as_str());
        assert_eq!(git_bash_dir("C:/Windows/System32;C:/G/cmd", &there).map(|d| d.to_string_lossy().replace('\\', "/")), Some("C:/G/bin".into()));
        assert_eq!(git_bash_dir("C:/Windows/System32", &|_| false), None);
        // A CPU list becomes a mask only when this machine has every CPU of it.
        assert_eq!((affinity("0-1,3", 8), affinity("0-9", 8), affinity("", 8), affinity("70", 128)), (0b1011, 0, 0, 0));
        let env = job_env(Path::new("D:/w/cache/private"), 2, Some(Path::new("D:/w/slots/r/0/target")));
        let get = |k: &str| env.iter().find(|e| e.0 == k).map(|e| e.1.replace('\\', "/"));
        assert_eq!(get("RUNNER_TOOL_CACHE").as_deref(), Some("D:/w/cache/private/tool"));
        assert_eq!((get("CARGO_BUILD_JOBS").as_deref(), get("CARGO_TARGET_DIR").as_deref()), (Some("2"), Some("D:/w/slots/r/0/target")));
        assert!(!job_env(Path::new("x"), 0, None).iter().any(|e| e.0 == "CARGO_TARGET_DIR" || e.0 == "CARGO_BUILD_JOBS"));
        assert!(hook_script("C:\\it's\\ci-pool.exe").starts_with("& 'C:\\it''s\\ci-pool.exe' win-hook"));
    }

    #[test]
    fn a_process_is_alive_until_it_exits() {
        assert!(crate::winsys::pid_alive(std::process::id()));
        let mut c = crate::prog::other("cmd.exe").args(["/c", "exit 0"]).creation_flags(NO_WINDOW).spawn().unwrap();
        let pid = c.id();
        c.wait().unwrap();
        // `c` still holds a handle, so the process object exists but has exited.
        assert!(!crate::winsys::pid_alive(pid));
    }

    #[test]
    fn the_windows_runner_needs_a_package_a_checksum_and_githubs_address() {
        let sha = "a".repeat(64);
        let rel = |url: &str| serde_json::json!({"tag_name": "v2.339.0", "assets": [{"name": "actions-runner-win-x64-2.339.0.zip", "digest": format!("sha256:{sha}"), "browser_download_url": url}]});
        let good = "https://github.com/actions/runner/releases/download/v2.339.0/actions-runner-win-x64-2.339.0.zip";
        assert_eq!(latest_runner(&rel(good)), Some(("2.339.0".into(), sha.clone(), good.into())));
        assert_eq!(latest_runner(&rel("https://example.com/actions-runner-win-x64-2.339.0.zip")), None);
        assert_eq!(latest_runner(&serde_json::json!({"tag_name": "v2.339.0", "assets": [{"name": "actions-runner-win-x64-2.339.0.zip", "browser_download_url": good}]})), None);
    }

    #[test]
    fn nothing_from_a_fork_runs_on_windows() {
        let mut cfg = crate::config::parse(crate::config::SAMPLE).unwrap();
        cfg.allow_forks = true;
        let fork = serde_json::json!({"repository": {"private": true}, "pull_request": {"head": {"repo": {"full_name": "stranger/r"}}}});
        let own = serde_json::json!({"repository": {"private": true}, "pull_request": {"head": {"repo": {"full_name": "o/r"}}}});
        assert!(decide(&cfg, "o/r", "pull_request", Some(&fork), true).unwrap_err().contains("not run on Windows"));
        assert!(decide(&cfg, "o/r", "pull_request", Some(&own), true).is_ok());
        assert!(decide(&cfg, "o/r", "push", Some(&own), true).is_ok());
        // A public repository never gets a slot that private ones use.
        let public = serde_json::json!({"repository": {"private": false}});
        assert!(decide(&cfg, "o/r", "push", Some(&public), true).unwrap_err().contains("shared with private"));
    }

    #[test]
    fn a_job_object_holds_the_limit_and_takes_every_process_with_it() {
        let name = format!("ci-pool-test-{}", std::process::id());
        let job = Job::create(&name, 256, 0).unwrap();
        let exe = std::env::current_exe().unwrap();
        // A child that joins the job and waits: it must die when the job ends.
        let mut child = crate::prog::other("cmd.exe").args(["/c", "ping -n 30 127.0.0.1 >nul"]).stdout(Stdio::null()).spawn().unwrap();
        // SAFETY: the child's handle is valid while `child` lives.
        let joined = unsafe { AssignProcessToJobObject(job.0, std::os::windows::io::AsRawHandle::as_raw_handle(&child) as HANDLE) } != 0;
        assert!(joined, "{exe:?}");
        assert!(job.usage().2 >= 1);
        assert!(end_job(&name));
        let t0 = Instant::now();
        let status = child.wait().unwrap();
        assert!(t0.elapsed() < Duration::from_secs(5) && !status.success());
        assert_eq!(job.usage().2, 0);
        assert!(!end_job("ci-pool-test-no-such-job"));
    }

    #[test]
    fn what_windows_jobs_keep_is_listed_and_only_leftovers_go() {
        let mut cfg = crate::config::parse(crate::config::SAMPLE).unwrap();
        let base = std::env::temp_dir().join(format!("ci-pool-winclean-{}", std::process::id()));
        cfg.win.dir = base.to_string_lossy().replace('\\', "/");
        let mk = |p: &str| {
            fs::create_dir_all(base.join(p)).unwrap();
            fs::write(base.join(p).join("f"), b"x").unwrap();
        };
        for p in ["runner/2.0.0/bin", "runner/1.0.0/bin", "check-9", "slots/o_r/0/runner", "slots/o_r/1/runner", "cache/private/npm"] {
            mk(p);
        }
        fs::write(base.join("runner/2.0.0").join(LISTENER), b"x").unwrap();
        fs::write(base.join("runner/current.txt"), "2.0.0").unwrap();
        fs::write(base.join("slots/o_r/0/runner").join(VERSION_MARKER), "2.0.0").unwrap();
        fs::write(base.join("slots/o_r/0/lock"), b"").unwrap();
        // Listing changes nothing.
        let listed = clean(&cfg, false, false);
        assert!(listed.iter().any(|l| l.contains("runner/1.0.0") && l.contains("not the current")) && base.join("check-9").exists());
        // The slot a job used last is found; while it is held, it is neither entered nor removed.
        let (idx, _, hold) = last_slot(&cfg.win.dir, "o/r", None).unwrap();
        assert_eq!(idx, 0);
        // In a slot of the whole account, the repository is found by its checkout.
        mk("slots/acct/3/runner/_work/web");
        fs::write(base.join("slots/acct/3/lock"), b"").unwrap();
        assert_eq!(last_slot(&cfg.win.dir, "acct/web", None).map(|s| s.0), Ok(3));
        assert!(last_slot(&cfg.win.dir, "acct/other", None).is_err());
        assert!(last_slot(&cfg.win.dir, "o/r", None).is_err() && last_slot(&cfg.win.dir, "o/none", None).is_err());
        let out = clean(&cfg, true, true);
        assert!(out.iter().any(|l| l.contains("slots/o_r/0") && l.contains("a job is running")));
        assert!(base.join("slots/o_r/0").exists() && !base.join("slots/o_r/1").exists() && !base.join("cache/private").exists());
        assert!(!base.join("runner/1.0.0").exists() && !base.join("check-9").exists() && base.join("runner/2.0.0").exists());
        drop(hold);
        fs::remove_dir_all(&base).unwrap();
    }
}
