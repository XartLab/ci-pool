//! The real machine under the launcher: starting a program in a job object that ends with it,
//! the supervisor's lock, and the one call that may replace a program file (the launcher itself,
//! `upgrade_launcher`). Tests build none of the real machines: `RealHost::new` exists only outside
//! tests, and the entry points that call it answer `None` or panic in a test build.
use std::ffi::{c_void, OsString};
use std::io::{Read, Write};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::time::{Duration, Instant, UNIX_EPOCH};

use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{CreateToolhelp32Snapshot, Thread32First, Thread32Next, TH32CS_SNAPTHREAD, THREADENTRY32};
use windows_sys::Win32::System::Threading::{OpenThread, ResumeThread, THREAD_SUSPEND_RESUME};
use windows_sys::Win32::System::Console::SetConsoleCtrlHandler;
use windows_sys::Win32::System::JobObjects::{AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation, SetInformationJobObject, TerminateJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JOB_OBJECT_LIMIT_BREAKAWAY_OK, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE};

use super::launcher::{resolve_state_dir, status_seen, Host, LauncherState, Seen, StatusSeen};
use super::layout::{self, Current, Id, Loaded, HOME, LAUNCHER_PROTOCOL};
use crate::config::Config;
use super::trust::run_limited;

const NO_WINDOW: u32 = 0x0800_0000;
const CREATE_SUSPENDED: u32 = 0x4;
/// Set for the child the launcher starts as a trial: it admits no job until `current.json` names it.
pub const TRIAL_ENV: &str = "CI_POOL_TRIAL";
/// Set for the program that sits beside the launcher when the launcher starts it: it runs itself.
pub const RAW_ENV: &str = "CI_POOL_RAW";

/// A job object that ends every process in it when the last handle to it closes, and `terminate`
/// ends them now. Processes of the job may break away (the supervisor's detached `update --auto`).
pub struct Job(HANDLE);

// SAFETY: a job handle is a plain kernel handle; it is used from one thread at a time here.
unsafe impl Send for Job {}

impl Job {
    pub fn new() -> Result<Job, String> {
        // SAFETY: no name and no security attributes; the info struct is zeroed plain data of the size passed.
        unsafe {
            let h = CreateJobObjectW(std::ptr::null(), std::ptr::null());
            if h.is_null() {
                return Err(format!("create job object: {}", std::io::Error::last_os_error()));
            }
            let job = Job(h);
            let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
            info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE | JOB_OBJECT_LIMIT_BREAKAWAY_OK;
            if SetInformationJobObject(h, JobObjectExtendedLimitInformation, &info as *const _ as *const c_void, std::mem::size_of_val(&info) as u32) == 0 {
                return Err(format!("limit job object: {}", std::io::Error::last_os_error()));
            }
            Ok(job)
        }
    }

    pub fn assign(&self, child: &Child) -> Result<(), String> {
        use std::os::windows::io::AsRawHandle;
        // SAFETY: both handles are open for the duration of the call.
        let ok = unsafe { AssignProcessToJobObject(self.0, child.as_raw_handle() as HANDLE) } != 0;
        if ok { Ok(()) } else { Err(format!("assign to job object: {}", std::io::Error::last_os_error())) }
    }

    /// Puts this very process in the job: whatever it starts is born inside it, so a child that is
    /// created suspended and not yet assigned to a job of its own still ends with this process.
    pub fn assign_self(&self) -> Result<(), String> {
        // SAFETY: the pseudo handle of the current process is always valid; the job handle is open.
        let ok = unsafe { AssignProcessToJobObject(self.0, windows_sys::Win32::System::Threading::GetCurrentProcess()) } != 0;
        if ok { Ok(()) } else { Err(format!("assign this process to its job object: {}", std::io::Error::last_os_error())) }
    }

    pub fn terminate(&self) {
        // SAFETY: the handle is ours and open.
        unsafe { TerminateJobObject(self.0, 1) };
    }
}

impl Drop for Job {
    fn drop(&mut self) {
        // SAFETY: closing our own handle; with KILL_ON_JOB_CLOSE this ends what is left in the job.
        unsafe { CloseHandle(self.0) };
    }
}

/// Ctrl-C and Ctrl-Break reach every process of the console. The launcher takes both while its child
/// runs (a handler that says it handled them: a null handler would ignore only Ctrl-C), so the child,
/// which gets them too, decides what to do and the launcher returns its exit code.
unsafe extern "system" fn take_break(event: u32) -> i32 {
    // CTRL_C_EVENT is 0 and CTRL_BREAK_EVENT is 1; close, logoff and shutdown are left to their default.
    i32::from(event <= 1)
}

fn ignore_ctrl_c() {
    // SAFETY: the handler is a plain function that touches nothing.
    unsafe { SetConsoleCtrlHandler(Some(take_break), 1) };
}

/// Resumes the one thread of a process that was created suspended.
fn resume_main_thread(pid: u32) -> Result<(), String> {
    // SAFETY: a snapshot handle that is closed on every path; the entry struct is plain data with its size set.
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0);
        if snap == INVALID_HANDLE_VALUE {
            return Err(format!("list threads: {}", std::io::Error::last_os_error()));
        }
        let mut e: THREADENTRY32 = std::mem::zeroed();
        e.dwSize = std::mem::size_of::<THREADENTRY32>() as u32;
        let mut resumed = false;
        let mut more = Thread32First(snap, &mut e) != 0;
        while more {
            if e.th32OwnerProcessID == pid {
                let t = OpenThread(THREAD_SUSPEND_RESUME, 0, e.th32ThreadID);
                if !t.is_null() {
                    resumed |= ResumeThread(t) != u32::MAX;
                    CloseHandle(t);
                }
            }
            more = Thread32Next(snap, &mut e) != 0;
        }
        CloseHandle(snap);
        if resumed { Ok(()) } else { Err("the new process has no thread to resume".into()) }
    }
}

/// Starts `cmd` suspended, puts it in a job object that ends with the handle, and only then lets it
/// run: nothing it starts can be outside the job. A failed assignment ends the child (a failed start).
pub fn spawn_in_job(cmd: &mut Command) -> Result<(Child, Job), String> {
    cmd.creation_flags(NO_WINDOW | CREATE_SUSPENDED);
    let mut child = cmd.spawn().map_err(|e| e.to_string())?;
    let job = Job::new().and_then(|j| j.assign(&child).map(|_| j)).and_then(|j| resume_main_thread(child.id()).map(|_| j));
    match job {
        Ok(j) => Ok((child, j)),
        Err(e) => {
            let _ = child.kill();
            let _ = child.wait();
            Err(format!("the child could not be put in a job object of its own ({e}); it was ended"))
        }
    }
}

/// Starts `program` with `args`, in a job object, with this process's stdin, stdout and stderr, and
/// returns its exit code once it ends. `started` is told the child's process id.
pub fn run_program(program: &Path, args: &[OsString], raw: bool, started: &dyn Fn(u32)) -> Result<i32, String> {
    let mut cmd = crate::prog::other(program);
    cmd.args(args);
    if raw {
        cmd.env(RAW_ENV, "1");
    }
    let mut child = cmd.spawn().map_err(|e| format!("start {}: {e}", program.display()))?;
    started(child.id());
    let job = Job::new().and_then(|j| j.assign(&child).map(|_| j));
    ignore_ctrl_c();
    let status = child.wait().map_err(|e| format!("wait for {}: {e}", program.display()))?;
    drop(job);
    Ok(status.code().unwrap_or(1))
}

/// Keep a second name for the live image so Windows can replace its original directory entry.
/// Unlike ReplaceFileW with a backup, no step renames the scheduled executable away.
pub fn replace_launcher(exe: &Path, new: &Path, backup: &Path) -> std::io::Result<()> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{DELETE, FILE_RENAME_INFO, FileRenameInfoEx, SetFileInformationByHandle};
    const REPLACE_IF_EXISTS: u32 = 1;
    const POSIX_SEMANTICS: u32 = 2;
    if backup.try_exists()? { std::fs::remove_file(backup)?; }
    std::fs::hard_link(exe, backup)?;
    let file = std::fs::OpenOptions::new().access_mode(DELETE).open(new)?;
    let target: Vec<u16> = std::path::absolute(exe)?.as_os_str().encode_wide().collect();
    let bytes = size_of_val(target.as_slice());
    let size = size_of::<FILE_RENAME_INFO>() + bytes;
    let mut storage = vec![0usize; size.div_ceil(size_of::<usize>())];
    let info = storage.as_mut_ptr().cast::<FILE_RENAME_INFO>();
    // SAFETY: pointer-aligned zeroed header (null root), followed by space for the full UTF-16 name.
    // Both the open handle and the buffer live through the synchronous call.
    let ok = unsafe {
        (*info).Anonymous.Flags = REPLACE_IF_EXISTS | POSIX_SEMANTICS;
        (*info).FileNameLength = bytes as u32;
        std::ptr::copy_nonoverlapping(target.as_ptr(), std::ptr::addr_of_mut!((*info).FileName).cast(), target.len());
        SetFileInformationByHandle(file.as_raw_handle(), FileRenameInfoEx, info.cast(), size as u32)
    };
    if ok != 0 { Ok(()) } else { Err(std::io::Error::last_os_error()) }
}

/// The version a program says (`ci-pool X.Y.Z`).
pub fn exe_version(path: &Path) -> Option<String> {
    let mut c = crate::prog::other(path);
    c.arg("--version").creation_flags(NO_WINDOW);
    let (ok, text) = run_limited(c, Duration::from_secs(STAGED_CHECK_SECS)).ok()?;
    let v = text.split_whitespace().last()?.to_string();
    (ok && super::Version::parse(&v).is_some()).then_some(v)
}

/// A program of the staging folder answers within this long, or it is ended and the install stops.
pub const STAGED_CHECK_SECS: u64 = 60;

/// The identity of a program file: its whole SHA-256, size and time.
pub fn file_id(path: &Path) -> Result<Id, String> {
    let bytes = std::fs::read(path).map_err(|e| format!("read {}: {e}", path.display()))?;
    let meta = std::fs::metadata(path).map_err(|e| format!("{}: {e}", path.display()))?;
    Ok(Id { sha: crate::sha::sha256_hex(&bytes), size: meta.len(), mtime: meta.modified().ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map_or(0, |d| d.as_secs()) })
}

/// What a command checks before it runs a version: the file still has the size and time `current.json`
/// recorded (the whole hash is checked once when the service starts). No record: nothing to compare.
pub fn check_recorded(home: &Path, name: &str, loaded: &Loaded) -> Result<(), String> {
    let Loaded::Ok(c) = loaded else { return Ok(()) };
    let Some(want) = c.ids.get(name) else { return Ok(()) };
    let meta = std::fs::metadata(layout::program(home, name)).map_err(|e| format!("{name}: {e}"))?;
    let mtime = meta.modified().ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map_or(0, |d| d.as_secs());
    if meta.len() != want.size || mtime != want.mtime {
        return Err(format!("{name} is not the file that was installed (size or time differ from what current.json recorded)"));
    }
    Ok(())
}

/// Puts this process in a job object that ends with it (the launcher's first act once it is the one
/// launcher of its home): what it starts is born inside, so a child created suspended and not yet
/// assigned to a job of its own still ends when the launcher dies.
pub fn guard_self() -> Option<Job> {
    Job::new().and_then(|j| j.assign_self().map(|_| j)).map_err(|e| eprintln!("ci-pool: {e}")).ok()
}

#[derive(Debug)]
pub enum LockError {
    Busy(String),
    Failed(String),
}

impl std::fmt::Display for LockError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self { Self::Busy(s) | Self::Failed(s) => f.write_str(s) }
    }
}

fn busy(e: &std::io::Error) -> bool { matches!(e.raw_os_error(), Some(32 | 33)) }

fn acquire(lock_path: &str) -> Result<std::fs::File, LockError> {
    let failed = |e| LockError::Failed(format!("{lock_path}: {e}"));
    let mut f = std::fs::OpenOptions::new().write(true).create(true).share_mode(1).open(lock_path).map_err(|e| {
        if busy(&e) { LockError::Busy(holder(lock_path).unwrap_or_else(|| "holder unknown".into())) } else { failed(e) }
    })?;
    f.set_len(0).map_err(failed)?;
    write!(f, "process {} since {}", std::process::id(), crate::util::now()).map_err(failed)?;
    Ok(f)
}

pub fn take_launcher_lock(state_dir: &str) -> Result<std::fs::File, LockError> {
    acquire(&format!("{state_dir}/launcher.lock"))
}

/// `take_launcher_lock`, and once more after `wait` when it failed: a probe (`launcher_alive`) holds the
/// file for an instant, and a launcher that starts at that instant must not take it for another launcher.
pub fn take_launcher_lock_retry(state_dir: &str, wait: Duration) -> Result<std::fs::File, LockError> {
    take_launcher_lock(state_dir).or_else(|e| {
        if !matches!(e, LockError::Busy(_)) { return Err(e); }
        std::thread::sleep(wait);
        take_launcher_lock(state_dir)
    })
}

/// Whether a launcher lives in this home: its lock cannot be taken. The pid in `launcher.json` is for display.
pub fn launcher_alive(state_dir: &str) -> bool {
    let lock_file = format!("{state_dir}/launcher.lock");
    std::fs::OpenOptions::new().write(true).share_mode(0).open(&lock_file).is_err_and(|e| busy(&e))
}

/// Where the launcher says it is alive.
pub fn launcher_file(state_dir: &str) -> PathBuf {
    PathBuf::from(format!("{state_dir}/launcher.json"))
}

pub(super) fn read_launcher(state_dir: &str) -> Result<LauncherState, String> {
    let path = launcher_file(state_dir);
    let t = std::fs::read_to_string(&path).map_err(|e| format!("{}: {e}", path.display()))?;
    serde_json::from_str(&t).map_err(|e| format!("{}: {e}", path.display()))
}

/// What the live launcher of `state_dir` says about itself (`launcher.json`), believed only while its
/// lock is held: with no launcher the file, whatever it says, is not shown. A file that cannot be read
/// while the launcher runs gives the empty state (pid 0).
pub fn launcher_view(state_dir: &str) -> Option<LauncherState> {
    if !launcher_alive(state_dir) {
        return None;
    }
    Some(read_launcher(state_dir).unwrap_or_default())
}

/// The pid of the live launcher (0 when its file cannot say), if there is one.
pub fn live_launcher(state_dir: &str) -> Option<u32> {
    launcher_view(state_dir).map(|v| v.pid)
}

/// What is at the launcher's place after `ReplaceFileW` failed with `code`, and what was done about it.
/// The documented codes: 1175 (nothing was changed), 1176 (the replacement could not be moved; with a
/// backup name given both keep their names), 1177 (the old launcher was moved to the backup name and
/// the replacement was not moved in: the home has no `ci-pool.exe`). Whatever the code, the state is
/// read from the files and the launcher is put back from the backup name before `launcher-next` goes.
pub trait LauncherFiles {
    fn exe_exists(&self) -> bool;
    fn backup_exists(&self) -> bool;
    /// Renames the backup name back to the launcher's.
    fn restore_backup(&mut self) -> Result<(), String>;
    fn remove_next(&mut self) -> Result<(), String>;
}

pub fn after_failed_replace(code: i32, fs: &mut dyn LauncherFiles) -> String {
    let what = match code {
        1175 => "nothing was changed",
        1176 => "the old launcher and the new one kept their names",
        1177 => "the old launcher was moved to its backup name and the new one was not moved in",
        _ => "the state is read from the files",
    };
    let mut said = format!("the launcher could not be replaced (error {code}: {what})");
    if !fs.exe_exists() && fs.backup_exists() {
        match fs.restore_backup() {
            Ok(()) => said.push_str("; the old launcher was put back from its backup name"),
            Err(e) => {
                said.push_str(&format!("; the old launcher could NOT be put back ({e}): copy ci-pool.exe.launcher-p{LAUNCHER_PROTOCOL} to ci-pool.exe, and ci-pool.exe.launcher-next is kept for that"));
                return said;
            }
        }
    }
    if fs.exe_exists() {
        if let Err(e) = fs.remove_next() { said.push_str(&format!("; {e}")); }
        said.push_str("; ci-pool.exe is the launcher that was there");
    } else {
        said.push_str("; there is NO ci-pool.exe in the home: copy ci-pool.exe.launcher-next to ci-pool.exe");
    }
    said
}

struct RealLauncherFiles<'a> {
    exe: &'a Path,
    next: &'a Path,
    backup: &'a Path,
}

impl LauncherFiles for RealLauncherFiles<'_> {
    fn exe_exists(&self) -> bool {
        self.exe.is_file()
    }
    fn backup_exists(&self) -> bool {
        self.backup.is_file()
    }
    fn restore_backup(&mut self) -> Result<(), String> {
        std::fs::rename(self.backup, self.exe).map_err(|e| e.to_string())
    }
    fn remove_next(&mut self) -> Result<(), String> {
        std::fs::remove_file(self.next).map_err(|e| format!("remove {}: {e}", self.next.display()))
    }
}

/// Copies the program beside the launcher into `versions\<its version>-<sha8>\` (written once, under a
/// staging folder renamed whole) and returns the folder and its identity: `@home` names a file that
/// changes, so what it holds is kept under a name of its own before it can be replaced.
pub fn adopt_home_program(home: &Path) -> Result<(String, Id), String> {
    let exe = layout::program(home, HOME);
    let version = exe_version(&exe).ok_or_else(|| format!("{} does not say its version", exe.display()))?;
    let id = file_id(&exe)?;
    let name = layout::folder_name(&version, &id.sha);
    let to = home.join(layout::VERSIONS).join(&name);
    if to.join("ci-pool.exe").is_file() {
        if file_id(&to.join("ci-pool.exe"))?.sha == id.sha {
            return Ok((name, file_id(&to.join("ci-pool.exe"))?));
        }
        return Err(format!("{} holds another program", to.display()));
    }
    let staging = layout::staging_dir(home, std::process::id());
    let _ = std::fs::remove_dir_all(&staging);
    std::fs::create_dir_all(&staging).map_err(|e| format!("{}: {e}", staging.display()))?;
    std::fs::copy(&exe, staging.join("ci-pool.exe")).map_err(|e| format!("copy {}: {e}", exe.display()))?;
    std::fs::rename(&staging, &to).map_err(|e| format!("rename {} to {}: {e}", staging.display(), to.display()))?;
    Ok((name, file_id(&to.join("ci-pool.exe"))?))
}

pub fn supervisor_running(cfg: &Config) -> bool {
    lock_held(&cfg.lock_path())
}

/// Whether a process holds the lock file `lock` (it is open with no sharing for as long as it lives).
pub fn lock_held(lock: &str) -> bool {
    Path::new(lock).exists() && std::fs::OpenOptions::new().write(true).share_mode(0).open(lock).is_err()
}

/// The lock for updates, held while the returned file lives. When another update holds it the
/// error says who (process and time), read from the file the holder wrote.
pub fn take_lock(lock_path: &str) -> Result<std::fs::File, String> {
    try_update_lock(lock_path).map_err(|e| e.to_string())
}

pub fn try_update_lock(lock_path: &str) -> Result<std::fs::File, LockError> {
    match acquire(lock_path) {
        Err(LockError::Busy(who)) => Err(LockError::Busy(format!("another ci-pool update is running ({who}): wait for it"))),
        other => other,
    }
}

fn holder(path: &str) -> Option<String> {
    let mut who = String::new();
    std::fs::OpenOptions::new().read(true).share_mode(3).open(path).ok()?.read_to_string(&mut who).ok()?;
    Some(who.trim().to_string()).filter(|w| !w.is_empty())
}

/// The launcher on the real machine. Not constructible in a test build. It never loads the config
/// with its schema: the state folder comes from `current.json` (written by `setup` and `update`), or
/// from one loose read of the config file, so a release that adds a config key cannot blind it.
pub struct RealHost {
    home: PathBuf,
    state_dir: String,
    args: Vec<OsString>,
    live: Option<Live>,
    /// The hash of a program file, remembered by (size, time) for as long as the launcher runs.
    seen: std::collections::BTreeMap<PathBuf, (u64, u64, String)>,
    announced: bool,
    /// The launcher lock, held for the life of the launcher.
    lock: Option<std::fs::File>,
    write_said: bool,
    /// The job object this launcher is in: every child is born in it, so none outlives the launcher.
    own_job: Option<Job>,
}

struct Live {
    child: Child,
    job: Job,
    started: Instant,
    started_wall: u64,
}

impl RealHost {
    #[cfg(not(test))]
    pub fn new(home: &Path, config: &str, args: Vec<OsString>) -> RealHost {
        let state_dir = resolve_state_dir(&Current::load(home), config, &|p| std::fs::read_to_string(p).unwrap_or_default());
        RealHost { home: home.to_path_buf(), state_dir, args, live: None, seen: Default::default(), announced: false, lock: None, write_said: false, own_job: None }
    }

    fn marker(&self, name: &str) -> String {
        format!("{}/{}", self.state_dir, name)
    }

    fn log_line(&self, line: &str) {
        let _ = std::fs::create_dir_all(&self.state_dir);
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(self.marker("ci-pool.log")) {
            let _ = writeln!(f, "{} launcher: {line}", crate::util::fmt_iso(crate::util::now()));
        }
    }
}

impl Drop for RealHost {
    fn drop(&mut self) {
        if self.announced {
            let _ = std::fs::remove_file(launcher_file(&self.state_dir));
        }
    }
}

impl Host for RealHost {
    fn load(&mut self) -> Loaded {
        Current::load(&self.home)
    }

    fn save(&mut self, c: &Current) -> Result<(), String> {
        c.save(&self.home)
    }

    fn take_lock(&mut self) -> Result<(), LockError> {
        std::fs::create_dir_all(&self.state_dir).map_err(|e| LockError::Failed(format!("{}: {e}", self.state_dir)))?;
        match take_launcher_lock_retry(&self.state_dir, Duration::from_millis(300)) {
            Ok(f) => {
                self.lock = Some(f);
                // Between a child's start (suspended) and its assignment to its own job nothing of this
                // launcher's death may leave it behind: this process is in a job that ends with it.
                self.own_job = guard_self();
                Ok(())
            }
            Err(who) => Err(who),
        }
    }

    fn stop_asked(&mut self) -> bool {
        Path::new(&self.marker("drain")).exists() || Path::new(&self.marker("stop")).exists()
    }

    fn publish(&mut self, st: &LauncherState) {
        let one = LauncherState { pid: std::process::id(), protocol: LAUNCHER_PROTOCOL, ..st.clone() };
        let text = serde_json::to_vec_pretty(&one).unwrap_or_default();
        match crate::util::write_atomic_keeping(launcher_file(&self.state_dir), &text) {
            Ok(()) => self.announced = true,
            Err(e) if !self.write_said => {
                self.write_said = true;
                self.log_line(&format!("launcher.json could not be written ({e}): `ci-pool update` will not hand anything over until it can"));
            }
            Err(_) => {}
        }
    }

    fn already(&mut self, who: &str) {
        // Nothing is written: no log line (a 5-minute trigger would add one for ever), no state folder.
        eprintln!("ci-pool: a launcher already runs in this home ({who}); this one ends and changes nothing");
    }

    fn verify(&mut self, folder: &str, cur: &Current) -> Result<(), String> {
        let Some(want) = cur.ids.get(folder) else { return Ok(()) };
        let path = layout::program(&self.home, folder);
        let meta = std::fs::metadata(&path).map_err(|e| format!("{}: {e}", path.display()))?;
        let mtime = meta.modified().ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map_or(0, |d| d.as_secs());
        let sha = match self.seen.get(&path) {
            Some((size, time, sha)) if *size == meta.len() && *time == mtime => sha.clone(),
            _ => {
                let id = file_id(&path)?;
                self.seen.insert(path.clone(), (id.size, id.mtime, id.sha.clone()));
                id.sha
            }
        };
        if sha == want.sha { Ok(()) } else { Err(format!("{} is not the program that was installed (its SHA-256 differs from the one current.json recorded)", path.display())) }
    }

    fn start(&mut self, folder: &str, trial: bool) -> Result<(), String> {
        super::install::remove_markers(&[self.marker("drain"), self.marker("stop")])?;
        let program = layout::program(&self.home, folder);
        if !program.is_file() {
            return Err(format!("{} is not there", program.display()));
        }
        let mut cmd = crate::prog::other(&program);
        cmd.args(&self.args[1..]);
        if folder == HOME {
            cmd.env(RAW_ENV, "1");
        }
        if trial {
            cmd.env(TRIAL_ENV, folder);
        } else {
            cmd.env_remove(TRIAL_ENV);
        }
        let (child, job) = spawn_in_job(&mut cmd).map_err(|e| format!("start {}: {e}", program.display()))?;
        self.live = Some(Live { child, job, started: Instant::now(), started_wall: crate::util::now() });
        Ok(())
    }

    fn poll(&mut self) -> Seen {
        let Some(l) = &mut self.live else { return Seen { running: false, exit: None, up_secs: 0, status: StatusSeen::None } };
        let up_secs = l.started.elapsed().as_secs();
        let (running, exit) = match l.child.try_wait() {
            Ok(None) => (true, None),
            Ok(Some(st)) => (false, st.code()),
            Err(_) => (false, None),
        };
        let pid = l.child.id();
        let wall = l.started_wall;
        let p = self.marker("status.json");
        let text = std::fs::read_to_string(&p).unwrap_or_default();
        let mtime = std::fs::metadata(&p).and_then(|m| m.modified()).ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map_or(0, |d| d.as_secs());
        Seen { running, exit, up_secs, status: status_seen(&text, mtime, crate::util::now(), pid, wall) }
    }

    fn drain_child(&mut self) -> Result<(), String> {
        let marker = self.marker("drain");
        crate::util::write_atomic(&marker, b"").map_err(|e| format!("{marker}: {e}"))
    }

    fn end_child(&mut self) {
        if let Some(l) = &mut self.live {
            l.job.terminate();
            let _ = l.child.wait();
        }
    }

    fn sleep(&mut self, secs: u64) {
        std::thread::sleep(Duration::from_secs(secs));
    }

    fn now(&self) -> u64 {
        crate::util::now()
    }

    fn say(&mut self, line: &str) {
        if line.starts_with("blocked:") { eprintln!("{line}"); } else { println!("ci-pool launcher: {line}"); }
        self.log_line(line);
    }

    fn attention(&mut self, line: &str) {
        self.log_line(&format!("NEEDS A PERSON: {line}"));
    }

    fn record(&mut self, folder: &str, ok: bool, why: &str) {
        let version = layout::version_of(folder).unwrap_or(folder);
        let result = super::State::read(&self.state_dir).and_then(|st| {
            let next = if ok { st.success(crate::util::now(), "", version) } else { st.failure(crate::util::now(), version, why) };
            next.save(&self.state_dir)
        });
        if let Err(e) = result { self.attention(&e); }
    }

    fn upgrade_launcher(&mut self, folder: &str) -> Result<(), String> {
        let exe = layout::program(&self.home, HOME);
        let next = self.home.join("ci-pool.exe.launcher-next");
        let backup = self.home.join(format!("ci-pool.exe.launcher-p{LAUNCHER_PROTOCOL}"));
        // The update already adopted the original home before publishing the trial.
        // Do not overwrite a newer selection with a second copy of current.json.
        let Loaded::Ok(c) = Current::load(&self.home) else { return Err("cannot confirm current.json".into()) };
        if c.running() != folder || c.previous == HOME || !c.trying.is_empty() {
            return Err("the launcher or selection is still in use".into());
        }
        std::fs::copy(layout::program(&self.home, folder), &next).map_err(|e| format!("copy to {}: {e}", next.display()))?;
        match replace_launcher(&exe, &next, &backup) {
            Ok(()) => Ok(()),
            Err(e) => {
                let code = e.raw_os_error().unwrap_or(0);
                Err(after_failed_replace(code, &mut RealLauncherFiles { exe: &exe, next: &next, backup: &backup }))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("ci-pool-update-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }


    #[test]
    fn inaccessible_lock_files_are_not_competing_processes() {
        let d = dir("lock-denied");
        for name in ["launcher.lock", "update.lock"] { std::fs::create_dir(d.join(name)).unwrap(); }
        let sd = d.to_str().unwrap();
        let a = take_launcher_lock(sd).unwrap_err().to_string();
        let b = take_lock(&format!("{sd}/update.lock")).unwrap_err().to_string();
        assert!(a.contains("launcher.lock") && b.contains("update.lock") && !launcher_alive(sd), "{a} / {b}");
        std::fs::remove_dir_all(d).unwrap();
    }

    #[test]
    fn a_second_update_is_told_who_holds_the_lock() {
        let d = dir("locktest");
        let l = d.join("update.lock").to_string_lossy().into_owned();
        let first = take_lock(&l).unwrap();
        let e = take_lock(&l).unwrap_err();
        assert!(e.contains("another ci-pool update") && e.contains(&format!("process {}", std::process::id())), "{e}");
        drop(first);
        assert!(take_lock(&l).is_ok());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn the_launcher_hands_arguments_and_the_exit_code_to_the_child_and_back() {
        let d = dir("forward");
        let prog = super::super::testutil::copy_of("cmd.exe", &d, "child.exe");
        let pid = std::sync::atomic::AtomicU32::new(0);
        let code = run_program(&prog, &["/c".into(), "exit".into(), "7".into()], false, &|p| pid.store(p, std::sync::atomic::Ordering::Relaxed)).unwrap();
        assert_eq!(code, 7);
        assert!(pid.load(std::sync::atomic::Ordering::Relaxed) > 0);
        assert!(run_program(&d.join("missing.exe"), &[], false, &|_| {}).is_err());
        // The raw marker reaches the child's environment.
        let raw = run_program(&prog, &["/c".into(), format!("if \"%{RAW_ENV}%\"==\"1\" (exit 0) else (exit 9)").into()], true, &|_| {}).unwrap();
        assert_eq!(raw, 0);
        let _ = std::fs::remove_dir_all(&d);
    }

    fn alive(pid: u32) -> bool {
        crate::winsys::pid_alive(pid)
    }

    /// The launcher of the next test: the test binary itself, told by the environment to run a
    /// child (which starts a long-running grandchild) the way the real launcher does.
    #[test]
    fn launcher_that_the_next_test_kills() {
        let Ok(d) = std::env::var("CI_POOL_TEST_LAUNCHER_DIR") else { return };
        let d = PathBuf::from(d);
        let slow = std::env::var("CI_POOL_TEST_SLOW").unwrap();
        let _ = run_program(&d.join("child.exe"), &["/c".into(), format!("{} -n 60 127.0.0.1 > nul", d.join(&slow).display()).into()], false, &|_| {});
    }

    fn pids_named(name: &str) -> Vec<u32> {
        let out = crate::prog::other(super::super::testutil::system_tool("WindowsPowerShell/v1.0/powershell.exe")).args(["-NoProfile", "-Command", &format!("Get-Process -Name '{name}' -ErrorAction SilentlyContinue | ForEach-Object {{ $_.Id }}")]).output().unwrap();
        String::from_utf8_lossy(&out.stdout).lines().filter_map(|l| l.trim().parse().ok()).collect()
    }

    #[test]
    fn what_the_child_started_dies_with_the_launcher() {
        let d = dir("job");
        super::super::testutil::copy_of("cmd.exe", &d, "child.exe");
        let slow = format!("slow-{}", std::process::id());
        super::super::testutil::copy_of("ping.exe", &d, &format!("{slow}.exe"));
        let mut launcher = crate::prog::other(std::env::temp_dir().join(super::super::testutil::copy_of_test_program(&d)))
            .args(["--exact", "update::proc::tests::launcher_that_the_next_test_kills", "--nocapture", "--test-threads=1"])
            .env("CI_POOL_TEST_LAUNCHER_DIR", &d)
            .env("CI_POOL_TEST_SLOW", format!("{slow}.exe"))
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let grand = (0..40).find_map(|_| pids_named(&slow).first().copied().or_else(|| {
            std::thread::sleep(Duration::from_millis(250));
            None
        }));
        let grand = grand.expect("the child started the grandchild");
        assert!(alive(grand));
        // The launcher dies (not a clean exit): the last handle to its job closes and the job ends what is in it.
        launcher.kill().unwrap();
        let _ = launcher.wait();
        let ended = (0..40).any(|_| {
            std::thread::sleep(Duration::from_millis(250));
            !alive(grand)
        });
        assert!(ended, "the grandchild {grand} outlived the launcher");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_running_launcher_is_replaced_in_one_call_and_the_old_one_is_kept_by_name() {
        let d = dir("replace");
        let (exe, new, prev) = (d.join("p.exe"), d.join("p.exe.next"), d.join("p.exe.launcher-p1"));
        let exe = std::env::temp_dir().join(super::super::testutil::copy_of("ping.exe", exe.parent().unwrap(), exe.file_name().unwrap().to_str().unwrap()));
        std::fs::write(&new, b"new program").unwrap();
        let mut child = crate::prog::other(&exe).args(["-n", "4", "127.0.0.1"]).stdout(std::process::Stdio::null()).spawn().unwrap();
        let before = std::fs::read(&exe).unwrap();
        replace_launcher(&exe, &new, &prev).unwrap();
        assert_eq!((std::fs::read(&exe).unwrap(), std::fs::read(&prev).unwrap(), new.exists()), (b"new program".to_vec(), before, false));
        let _ = child.wait();
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_launcher_swap_cannot_move_the_only_home_image_out_of_the_way() {
        let d = dir("atomic-swap");
        let (exe, next, old) = (d.join("p.exe"), d.join("p.next"), d.join("p.old"));
        std::fs::write(&exe, b"working").unwrap();
        std::fs::write(&next, b"replacement").unwrap();
        let held = std::fs::OpenOptions::new().read(true).share_mode(1).open(&next).unwrap();
        assert!(replace_launcher(&exe, &next, &old).is_err());
        assert_eq!(std::fs::read(&exe).unwrap(), b"working");
        assert_eq!(std::fs::read(&old).unwrap(), b"working");
        assert_eq!(std::fs::read(&next).unwrap(), b"replacement");
        drop(held);
        std::fs::remove_dir_all(d).unwrap();
    }

    /// In the child process of the test below: takes its own job, starts a suspended child that is
    /// not assigned to a job, says its pid and ends at once, as a launcher that died would.
    #[test]
    fn guard_child_dies_with_a_suspended_child_not_yet_in_a_job() {
        if std::env::var_os("CI_POOL_GUARD_TEST").is_none() {
            return;
        }
        let _job = guard_self().expect("the launcher's job");
        let d = dir("guardchild");
        let mut c = super::super::testutil::command_of("ping.exe", &d);
        c.args(["-n", "60", "127.0.0.1"]).creation_flags(NO_WINDOW | CREATE_SUSPENDED);
        let child = c.spawn().unwrap();
        println!("SUSPENDED_PID={}", child.id());
        std::process::exit(0);
    }

    #[test]
    fn a_child_started_suspended_and_not_yet_in_a_job_ends_when_the_launcher_dies() {
        let d = dir("guardparent");
        let me = std::env::temp_dir().join(super::super::testutil::copy_of_test_program(&d));
        let out = crate::prog::other(me).args(["--exact", "update::proc::tests::guard_child_dies_with_a_suspended_child_not_yet_in_a_job", "--nocapture", "--test-threads=1"]).env("CI_POOL_GUARD_TEST", "1").output().unwrap();
        let text = String::from_utf8_lossy(&out.stdout).into_owned();
        let pid: u32 = text.split("SUSPENDED_PID=").nth(1).and_then(|p| p.split_whitespace().next()).and_then(|p| p.parse().ok()).unwrap_or_else(|| panic!("no pid in: {text}"));
        let until = Instant::now() + Duration::from_secs(10);
        while crate::winsys::pid_alive(pid) && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(100));
        }
        assert!(!crate::winsys::pid_alive(pid), "the suspended child outlived the process that started it");
    }

    #[test]
    fn nothing_is_shown_from_the_launchers_file_unless_its_lock_is_held() {
        let d = dir("view");
        let sd = d.to_string_lossy().replace('\\', "/");
        let state = LauncherState { pid: 5, protocol: 1, since: 10, handover: Some(super::super::launcher::Handover { to: "0.3.0-aaaaaaaa".into(), jobs: 2 }), blocked: Some(super::super::launcher::Blocked { reason: "no token".into(), since: 20, tries: 3 }), ..Default::default() };
        std::fs::write(launcher_file(&sd), serde_json::to_vec(&state).unwrap()).unwrap();
        // A dead launcher (no lock held): the file says a lot and none of it is shown.
        assert!(launcher_view(&sd).is_none() && crate::update::blocked(&sd).is_none() && crate::update::handover(&sd).is_none());
        let held = take_launcher_lock(&sd).unwrap();
        assert_eq!(launcher_view(&sd), Some(state));
        assert!(crate::update::blocked(&sd).unwrap().contains("no token") && crate::update::handover(&sd) == Some(("0.3.0".into(), 2)));
        drop(held);
        assert!(crate::update::blocked(&sd).is_none(), "the lock is gone, and with it everything the file said");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_launcher_that_starts_while_a_probe_holds_the_lock_takes_it_after_a_wait() {
        let d = dir("retry");
        let sd = d.to_string_lossy().replace('\\', "/");
        let probe = take_launcher_lock(&sd).unwrap();
        let t = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(150));
            drop(probe);
        });
        assert!(take_launcher_lock(&sd).is_err(), "held now");
        assert!(take_launcher_lock_retry(&sd, Duration::from_millis(600)).is_ok(), "free after the wait");
        t.join().unwrap();
        // A lock that stays held is still refused after the one retry.
        let held = take_launcher_lock(&sd).unwrap();
        assert!(take_launcher_lock_retry(&sd, Duration::from_millis(50)).is_err());
        drop(held);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_launcher_is_alive_when_its_lock_is_held_and_a_live_pid_alone_is_not_one() {
        let d = dir("launcherlock");
        let sd = d.to_string_lossy().replace('\\', "/");
        assert!(live_launcher(&sd).is_none());
        // A dead launcher's file with the pid of a live process (ours): reused pid, no launcher.
        std::fs::write(launcher_file(&sd), format!("{{\"pid\":{},\"protocol\":1}}", std::process::id())).unwrap();
        assert!(live_launcher(&sd).is_none(), "the pid is for display, the lock says");
        let held = take_launcher_lock(&sd).unwrap();
        assert!(live_launcher(&sd).is_some());
        let who = take_launcher_lock(&sd).unwrap_err().to_string();
        assert!(who.contains(&format!("process {}", std::process::id())), "{who}");
        drop(held);
        assert!(live_launcher(&sd).is_none(), "the lock dies with its holder");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_child_is_put_in_its_job_before_it_runs_and_then_runs() {
        let d = dir("suspended");
        let prog = std::env::temp_dir().join(super::super::testutil::copy_of("cmd.exe", &d, "child.exe"));
        let mut cmd = crate::prog::other(&prog);
        cmd.args(["/c", "exit", "7"]);
        let (mut child, _job) = spawn_in_job(&mut cmd).unwrap();
        assert_eq!(child.wait().unwrap().code(), Some(7), "it was resumed and ran to its end");
        // A program that does not start is a failed start, not a child.
        assert!(spawn_in_job(&mut crate::prog::other(std::env::temp_dir().join(d.join("missing.exe")))).is_err());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn ctrl_c_and_ctrl_break_are_both_taken_and_close_is_not() {
        // SAFETY: the handler touches nothing.
        let (c, brk, close) = unsafe { (take_break(0), take_break(1), take_break(2)) };
        assert_eq!((c, brk, close), (1, 1, 0));
    }

    struct Files {
        exe: bool,
        backup: bool,
        next: bool,
        restore_fails: bool,
    }

    impl LauncherFiles for Files {
        fn exe_exists(&self) -> bool {
            self.exe
        }
        fn backup_exists(&self) -> bool {
            self.backup
        }
        fn restore_backup(&mut self) -> Result<(), String> {
            if self.restore_fails {
                return Err("access denied".into());
            }
            (self.exe, self.backup) = (true, false);
            Ok(())
        }
        fn remove_next(&mut self) -> Result<(), String> {
            self.next = false;
            Ok(())
        }
    }

    #[test]
    fn after_each_documented_replace_failure_the_home_has_its_launcher_and_the_next_one_goes_last() {
        // 1175: nothing changed. 1176: with a backup name both keep their names. Neither needs a restore.
        for code in [1175, 1176] {
            let mut f = Files { exe: true, backup: false, next: true, restore_fails: false };
            let said = after_failed_replace(code, &mut f);
            assert!(f.exe && !f.next && said.contains(&code.to_string()) && said.contains("is the launcher that was there"), "{code}: {said}");
        }
        // 1177: the old launcher is at its backup name: it is put back, and only then is launcher-next removed.
        let mut f = Files { exe: false, backup: true, next: true, restore_fails: false };
        let said = after_failed_replace(1177, &mut f);
        assert!(f.exe && !f.backup && !f.next && said.contains("put back from its backup name"), "{said}");
        // Put back fails: launcher-next is kept and the person is told the one copy to make.
        let mut g = Files { exe: false, backup: true, next: true, restore_fails: true };
        let said = after_failed_replace(1177, &mut g);
        assert!(!g.exe && g.next && said.contains("could NOT be put back") && said.contains("launcher-next"), "{said}");
        // An unknown code with the launcher gone and no backup: said plainly, next kept.
        let mut h = Files { exe: false, backup: false, next: true, restore_fails: false };
        let said = after_failed_replace(5, &mut h);
        assert!(h.next && said.contains("NO ci-pool.exe"), "{said}");
    }
}
