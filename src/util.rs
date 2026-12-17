use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::OnceLock;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

static START: OnceLock<Instant> = OnceLock::new();
static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

pub const PROTO: u32 = 2;

pub fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

pub fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

pub fn mono_ms() -> u64 {
    START.get_or_init(Instant::now).elapsed().as_millis() as u64
}

pub fn mono() -> u64 {
    mono_ms() / 1000
}

/// What a command said, as far as it got.
#[derive(Debug)]
pub struct Ran {
    pub code: Option<i32>,
    /// At most `OUTPUT_CAP` bytes of what it printed.
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    /// How many bytes it printed beyond the cap (read and thrown away, so the command is never held up by a full pipe).
    pub dropped: u64,
}

/// How long the output of a stopped command is waited for (a grandchild may hold the pipe).
const DRAIN_WAIT: Duration = Duration::from_secs(3);

/// How much of each stream of a command is kept; the rest is counted and dropped. A command that prints without end
/// (a log in a loop) must not grow the supervisor's memory.
pub const OUTPUT_CAP: usize = 1 << 20;

/// Reads `r` to its end and keeps the first `cap` bytes; gives them and how many bytes came after.
fn read_capped<R: std::io::Read>(mut r: R, cap: usize) -> std::io::Result<(Vec<u8>, u64)> {
    let (mut kept, mut dropped) = (Vec::new(), 0u64);
    let mut buf = [0u8; 16 * 1024];
    loop {
        match r.read(&mut buf)? {
            0 => break,
            n => {
                let room = cap.saturating_sub(kept.len()).min(n);
                kept.extend_from_slice(&buf[..room]);
                dropped += (n - room) as u64;
            }
        }
    }
    Ok((kept, dropped))
}

type Drain = std::sync::mpsc::Receiver<std::io::Result<(Vec<u8>, u64)>>;

fn drain<R: std::io::Read + Send + 'static>(r: R) -> Drain {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || tx.send(read_capped(r, OUTPUT_CAP)));
    rx
}

fn drained(rx: Drain, stream: &str) -> Result<(Vec<u8>, u64), String> {
    rx.recv_timeout(DRAIN_WAIT).map_err(|e| format!("draining {stream}: {e}"))?.map_err(|e| format!("reading {stream}: {e}"))
}

/// A Windows job object holding one process and what it starts: ended all at once. Without it a
/// timeout kills the interpreter and leaves what it started (`cmd.exe` and its script's programs).
#[cfg(windows)]
struct Tree(windows_sys::Win32::Foundation::HANDLE);

#[cfg(windows)]
impl Tree {
    /// A job holding the process `pid` (children it starts join it). None when that cannot be done:
    /// the caller then ends the one process.
    fn around(pid: u32) -> Option<Tree> {
        use windows_sys::Win32::Foundation::CloseHandle;
        use windows_sys::Win32::System::JobObjects::{AssignProcessToJobObject, CreateJobObjectW};
        use windows_sys::Win32::System::Threading::{OpenProcess, PROCESS_SET_QUOTA, PROCESS_TERMINATE};
        // SAFETY: plain handles from the calls below, closed here or by `Drop`.
        unsafe {
            let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
            if job.is_null() {
                return None;
            }
            let p = OpenProcess(PROCESS_SET_QUOTA | PROCESS_TERMINATE, 0, pid);
            let held = !p.is_null() && AssignProcessToJobObject(job, p) != 0;
            if !p.is_null() {
                CloseHandle(p);
            }
            if !held {
                CloseHandle(job);
                return None;
            }
            Some(Tree(job))
        }
    }

    fn end(&self) {
        // SAFETY: the handle is the job's, open until `Drop`.
        unsafe { windows_sys::Win32::System::JobObjects::TerminateJobObject(self.0, 1) };
    }
}

#[cfg(windows)]
impl Drop for Tree {
    fn drop(&mut self) {
        // SAFETY: closed once, here. The processes in the job go on (no kill-on-close): only `end` ends them.
        unsafe { windows_sys::Win32::Foundation::CloseHandle(self.0) };
    }
}

/// The command, started with no window and held before its first instruction (`CREATE_SUSPENDED`), put into a
/// job object, and only then let go. Without the wait what it starts in its first moments (`cmd.exe` running a
/// script's programs) is started outside the job and survives the end of the command.
#[cfg(windows)]
fn spawn_held(c: &mut std::process::Command, breakaway: bool) -> Result<(std::process::Child, Option<Tree>), String> {
    use std::os::windows::process::CommandExt;
    use windows_sys::Win32::System::Threading::{CREATE_BREAKAWAY_FROM_JOB, CREATE_NO_WINDOW, CREATE_SUSPENDED};
    // The launcher permits explicit breakaway. Only the program working on the image must
    // survive handover. It still gets its own timeout tree and is recorded before it runs.
    let mut flags = CREATE_NO_WINDOW | CREATE_SUSPENDED;
    if breakaway {
        flags |= CREATE_BREAKAWAY_FROM_JOB;
    }
    c.creation_flags(flags);
    let child = c.spawn().map_err(|e| e.to_string())?;
    let tree = Tree::around(child.id());
    Ok((child, tree))
}

/// Lets a command made by `spawn_held` run. Without it the command would stay held for ever: an error ends it.
#[cfg(windows)]
fn release(child: &mut std::process::Child) -> Result<(), String> {
    if resume_threads(child.id()) {
        return Ok(());
    }
    let _ = child.kill();
    let _ = child.wait();
    Err("the command could not be started (its first thread was not found)".into())
}

/// Resumes the one thread of the held process `pid`.
#[cfg(windows)]
fn resume_threads(pid: u32) -> bool {
    use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{CreateToolhelp32Snapshot, Thread32First, Thread32Next, TH32CS_SNAPTHREAD, THREADENTRY32};
    use windows_sys::Win32::System::Threading::{OpenThread, ResumeThread, THREAD_SUSPEND_RESUME};
    // SAFETY: plain handles from the calls below, closed here; `entry` is the size the call asks for.
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0);
        if snap == INVALID_HANDLE_VALUE {
            return false;
        }
        let mut entry: THREADENTRY32 = std::mem::zeroed();
        entry.dwSize = std::mem::size_of::<THREADENTRY32>() as u32;
        let mut resumed = false;
        let mut more = Thread32First(snap, &mut entry) != 0;
        while more && !resumed {
            if entry.th32OwnerProcessID == pid {
                let t = OpenThread(THREAD_SUSPEND_RESUME, 0, entry.th32ThreadID);
                if !t.is_null() {
                    resumed = ResumeThread(t) != u32::MAX;
                    CloseHandle(t);
                }
            }
            more = Thread32Next(snap, &mut entry) != 0;
        }
        CloseHandle(snap);
        resumed
    }
}

/// Runs `c` with `input` on its standard input and waits for it at most `limit`: a command that is
/// still running then is killed, with everything it started (on Windows: it is held at its start, put into a
/// job object and let go, so nothing it starts is outside the job), and the answer is an
/// error. Of what it prints `OUTPUT_CAP` bytes of each stream are kept and the rest counted. Every child process
/// the supervisor waits for goes through here (or has a limit of its own): a child that hangs must not hang the loop.
pub fn run_limited(c: std::process::Command, input: Option<Vec<u8>>, limit: Duration) -> Result<Ran, String> {
    run_limited_noting(c, input, limit, &|_| Ok(()))
}

/// Compaction alone outlives the launcher job. Record its pid while the process is suspended.
#[cfg(windows)]
pub fn run_compaction(script: &str, limit: Duration, note: &dyn Fn(u32) -> Result<(), String>) -> Result<Ran, String> {
    let mut c = crate::prog::diskpart();
    c.args(["/s", script]);
    run_limited_inner(c, None, limit, note, true)
}

/// Record the child before it runs on Windows. Registration alone never permits job breakaway.
pub fn run_limited_noting(c: std::process::Command, input: Option<Vec<u8>>, limit: Duration, note: &dyn Fn(u32) -> Result<(), String>) -> Result<Ran, String> {
    run_limited_inner(c, input, limit, note, #[cfg(windows)] false)
}

fn run_limited_inner(mut c: std::process::Command, input: Option<Vec<u8>>, limit: Duration, note: &dyn Fn(u32) -> Result<(), String>, #[cfg(windows)] breakaway: bool) -> Result<Ran, String> {
    use std::process::Stdio;
    c.stdin(if input.is_some() { Stdio::piped() } else { Stdio::null() }).stdout(Stdio::piped()).stderr(Stdio::piped());
    #[cfg(windows)]
    let (mut child, tree) = spawn_held(&mut c, breakaway)?;
    #[cfg(not(windows))]
    let mut child = c.spawn().map_err(|e| e.to_string())?;
    if let Err(e) = note(child.id()) {
        child.kill().map_err(|kill| format!("{e}; cannot end the held process: {kill}"))?;
        child.wait().map_err(|wait| format!("{e}; cannot reap the held process: {wait}"))?;
        return Err(e);
    }
    if let (Some(data), Some(mut w)) = (input, child.stdin.take()) {
        std::thread::spawn(move || {
            let _ = w.write_all(&data);
        });
    }
    let out = drain(child.stdout.take().expect("stdout was piped"));
    let err = drain(child.stderr.take().expect("stderr was piped"));
    #[cfg(windows)]
    release(&mut child)?;
    let t0 = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(s)) => break Some(s),
            Ok(None) => {}
            Err(e) => return Err(e.to_string()),
        }
        if t0.elapsed() >= limit {
            #[cfg(windows)]
            if let Some(t) = &tree {
                t.end();
            }
            let _ = child.kill();
            let _ = child.wait();
            break None;
        }
        std::thread::sleep(Duration::from_millis(40));
    };
    let status = status.ok_or_else(|| format!("timed out after {}s", limit.as_secs()))?;
    let (stdout, cut_out) = drained(out, "stdout")?;
    let (stderr, cut_err) = drained(err, "stderr")?;
    Ok(Ran { code: status.code(), stdout, stderr, dropped: cut_out + cut_err })
}

#[cfg(unix)]
pub fn run_timeout(program: &str, args: &[&str], secs: u64) -> Option<(i32, String)> {
    use std::io::Read;
    use std::process::Stdio;
    let mut child = crate::prog::other(program).args(args).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().ok()?;
    let mut out = child.stdout.take()?;
    let reader = std::thread::spawn(move || {
        let mut v = Vec::new();
        let _ = out.read_to_end(&mut v);
        String::from_utf8_lossy(&v).into_owned()
    });
    let t0 = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(st)) => return Some((st.code().unwrap_or(-1), reader.join().unwrap_or_default())),
            Ok(None) => {}
            Err(_) => return None,
        }
        if t0.elapsed().as_secs() >= secs {
            let _ = child.kill();
            let _ = child.wait();
            return None;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
}

#[cfg(windows)]
pub fn available_bytes(path: &Path) -> std::io::Result<u64> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
    let w: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    let mut available = 0;
    if unsafe { GetDiskFreeSpaceExW(w.as_ptr(), &mut available, std::ptr::null_mut(), std::ptr::null_mut()) } == 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(available)
}

#[cfg(unix)]
pub fn used_mb(path: &str) -> u64 {
    let Ok(c) = std::ffi::CString::new(path.as_bytes()) else { return 0 };
    let mut s: libc::statvfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statvfs(c.as_ptr(), &mut s) } != 0 {
        return 0;
    }
    (s.f_blocks as u64).saturating_sub(s.f_bfree as u64).saturating_mul(s.f_frsize as u64) / 1_048_576
}

/// Seconds since 1970 of a UTC timestamp such as `2026-12-14T12:41:07Z`. Only the first 19
/// characters are read: fractions of a second are dropped, and so is whatever follows them.
pub fn parse_iso(s: &str) -> Option<u64> {
    let t = humantime::parse_rfc3339(&format!("{}Z", s.get(..19)?)).ok()?;
    Some(t.duration_since(std::time::UNIX_EPOCH).ok()?.as_secs())
}

pub fn fmt_iso(t: u64) -> String {
    use std::fmt::Write;
    let mut out = String::new();
    // A time past the year 9999 has no such form; the bare number says more than a panic.
    match std::time::UNIX_EPOCH.checked_add(std::time::Duration::from_secs(t)).map(|at| write!(out, "{}", humantime::format_rfc3339_seconds(at))) {
        Some(Ok(())) => out,
        _ => t.to_string(),
    }
}

/// The way a file of the state directory (or the config) is written: the bytes go to a temp file
/// beside it, are flushed to disk, and the temp file is renamed over `path`. A reader, a kill or
/// a power cut sees the file as it was or as it is now, never half of either; a failure leaves
/// the old file and no temp file (a kill leaves the temp file: `sweep_temp` removes it at the next
/// start). On Windows a rename over a file another program holds open fails; it is tried again for
/// about a second before the error is returned. On Linux the directory is flushed after the
/// rename. Every such write goes through here (`state_writes_are_atomic` fails on one that does not).
pub fn write_atomic(path: impl AsRef<Path>, bytes: &[u8]) -> std::io::Result<()> {
    write_atomic_inner(path.as_ref(), bytes, false)
}

/// `write_atomic` that first copies the file being replaced to `<path>.prev` (itself written
/// through a temp file and a rename, so `.prev` is never half a copy), so a file that later turns
/// out unreadable can be recovered from the write before it. Only for a file known to be good: the
/// copy replaces the older `.prev`.
pub fn write_atomic_keeping(path: impl AsRef<Path>, bytes: &[u8]) -> std::io::Result<()> {
    write_atomic_inner(path.as_ref(), bytes, true)
}

/// Where `write_atomic_keeping` keeps the file before the last write.
pub fn prev_of(path: &str) -> String {
    format!("{path}.prev")
}

/// The temp file a write of `path` goes through: `<path>.<pid>-<n>.tmp`.
fn temp_of(path: &Path) -> PathBuf {
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(format!(".{}-{}.tmp", std::process::id(), TMP_SEQ.fetch_add(1, Ordering::Relaxed)));
    PathBuf::from(tmp)
}

/// Pauses between the tries of a rename over a file someone holds open: about a second in all.
const RENAME_PAUSES_MS: [u64; 7] = [20, 40, 80, 160, 250, 250, 200];

/// Calls `f`, and again after each of `pauses` while it fails with an error `busy` names (a file
/// another program holds for the moment). Any other error, or the last one, is returned.
pub fn retry_busy<T>(pauses: &[Duration], busy: impl Fn(&std::io::Error) -> bool, mut f: impl FnMut() -> std::io::Result<T>) -> std::io::Result<T> {
    let mut tried = 0;
    loop {
        match f() {
            Err(e) if busy(&e) && tried < pauses.len() => {
                std::thread::sleep(pauses[tried]);
                tried += 1;
            }
            done => return done,
        }
    }
}

/// A file another program has open (Windows: access denied, sharing violation, lock violation).
fn held_open(e: &std::io::Error) -> bool {
    cfg!(windows) && (e.kind() == std::io::ErrorKind::PermissionDenied || matches!(e.raw_os_error(), Some(5 | 32 | 33)))
}

/// What waiting for held state files has cost: the supervisor writes seven files a pass and waits
/// about a second for each, so one program that holds them all open would stop it for seven. The
/// wait is therefore bounded per pass (`begin_cycle`): after the first write that used all of its
/// pauses the others get one try until the next pass. What was waited for and what was given up on
/// is counted for `status.json` and `doctor` ("something holds the state files open").
pub struct Holds {
    spent: AtomicBool,
    retries: AtomicU64,
    given_up: AtomicU64,
    last: AtomicU64,
}

/// `Holds` as it is shown.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct HoldCounts {
    /// Pauses taken in all, since the program started.
    pub retries: u64,
    /// Writes that failed because the file stayed held.
    pub given_up: u64,
    /// When something was last waited for (seconds since 1970, 0 for never).
    pub last: u64,
}

impl Holds {
    pub const fn new() -> Holds {
        Holds { spent: AtomicBool::new(false), retries: AtomicU64::new(0), given_up: AtomicU64::new(0), last: AtomicU64::new(0) }
    }

    /// A new pass of the supervisor: the wait may be spent again.
    pub fn begin_cycle(&self) {
        self.spent.store(false, Ordering::Relaxed);
    }

    pub fn counts(&self) -> HoldCounts {
        HoldCounts { retries: self.retries.load(Ordering::Relaxed), given_up: self.given_up.load(Ordering::Relaxed), last: self.last.load(Ordering::Relaxed) }
    }

    /// `f` with the `pauses` that are left of this pass (none after the full wait was used once).
    pub fn retry<T>(&self, pauses: &[Duration], busy: impl Fn(&std::io::Error) -> bool, mut f: impl FnMut() -> std::io::Result<T>) -> std::io::Result<T> {
        let allowed = if self.spent.load(Ordering::Relaxed) { &pauses[..0] } else { pauses };
        let mut tries = 0usize;
        let r = retry_busy(allowed, &busy, || {
            tries += 1;
            f()
        });
        let paused = tries - 1;
        if paused > 0 {
            self.retries.fetch_add(paused as u64, Ordering::Relaxed);
            self.last.store(now(), Ordering::Relaxed);
        }
        if !pauses.is_empty() && paused >= pauses.len() {
            self.spent.store(true, Ordering::Relaxed);
        }
        if r.as_ref().is_err_and(|e| busy(e)) {
            self.given_up.fetch_add(1, Ordering::Relaxed);
            self.last.store(now(), Ordering::Relaxed);
        }
        r
    }
}

static HOLDS: Holds = Holds::new();

/// The wait for held files is counted per pass, process wide: a test that holds a file another program
/// would write over takes this, so tests that hold files (here and in `winslot`) run one after the other
/// and one's wait is not counted in, or spent for, the other's.
#[cfg(all(test, windows))]
pub static HOLDING: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// A new pass of the supervisor (see `Holds`).
pub fn begin_cycle() {
    HOLDS.begin_cycle();
}

/// What waiting for held state files has cost so far.
pub fn hold_counts() -> HoldCounts {
    HOLDS.counts()
}

/// Renames `from` over `to`, trying again for about a second when `to` is held open (less when
/// this pass of the supervisor has already waited that long for another file).
fn rename_over(from: &Path, to: &Path) -> std::io::Result<()> {
    let pauses: Vec<Duration> = RENAME_PAUSES_MS.iter().map(|m| Duration::from_millis(*m)).collect();
    HOLDS.retry(&pauses, held_open, || {
        let r = std::fs::rename(from, to);
        #[cfg(test)]
        if r.as_ref().err().is_some_and(held_open) {
            REFUSED.lock().unwrap_or_else(|e| e.into_inner()).push(to.to_path_buf());
        }
        r
    })
}

/// For tests: the files a rename was refused over, one entry per refusal. A test that holds a file
/// open waits for its own refusals here to let go, instead of letting go after a time that the
/// write may or may not have reached.
#[cfg(test)]
static REFUSED: std::sync::Mutex<Vec<PathBuf>> = std::sync::Mutex::new(Vec::new());

/// Makes the rename of a file in `path`'s directory durable (Linux). The file is in place either
/// way; a filesystem that cannot flush a directory is no reason to fail the write.
#[cfg(unix)]
fn sync_dir(path: &Path) {
    let dir = path.parent().filter(|d| !d.as_os_str().is_empty()).unwrap_or(Path::new("."));
    if let Ok(d) = std::fs::File::open(dir) {
        let _ = d.sync_all();
    }
}

#[cfg(not(unix))]
fn sync_dir(_path: &Path) {}

fn write_atomic_inner(path: &Path, bytes: &[u8], keep: bool) -> std::io::Result<()> {
    let tmp = temp_of(path);
    let mut parked: Option<PathBuf> = None;
    let done = (|| {
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
        drop(f);
        if keep && path.is_file() {
            let mut prev = path.as_os_str().to_owned();
            prev.push(".prev");
            let (prev, copy) = (PathBuf::from(prev), temp_of(path));
            parked = Some(copy.clone());
            // Written, not `fs::copy`: a copy keeps the age of the file (Windows), and a temp file that old is
            // taken for one a killed write left, by `clean --apply` and `sweep_temp`, while the rename is waited for.
            let old = std::fs::read(path)?;
            let mut c = std::fs::File::create(&copy)?;
            c.write_all(&old)?;
            c.sync_all()?;
            drop(c);
            rename_over(&copy, &prev)?;
        }
        rename_over(&tmp, path)?;
        sync_dir(path);
        Ok(())
    })();
    if done.is_err() {
        let _ = std::fs::remove_file(&tmp);
        if let Some(c) = parked {
            let _ = std::fs::remove_file(c);
        }
    }
    done
}

/// Whether `name` is a temp file of `write_atomic`: `<something>.<pid>-<n>.tmp`, exactly.
pub fn is_temp_name(name: &str) -> bool {
    let Some(stem) = name.strip_suffix(".tmp") else { return false };
    let Some((head, tail)) = stem.rsplit_once('.') else { return false };
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    !head.is_empty() && tail.split_once('-').is_some_and(|(pid, n)| digits(pid) && digits(n))
}

/// A temp file older than this was left by a process that was killed.
pub const TEMP_STALE_SECS: u64 = 60;

/// The temp files of `write_atomic` in `dir` that are older than `TEMP_STALE_SECS`: with their size.
pub fn stale_temps(dir: &Path) -> Vec<(PathBuf, u64)> {
    let Ok(rd) = std::fs::read_dir(dir) else { return Vec::new() };
    rd.filter_map(|e| e.ok())
        .filter(|e| is_temp_name(&e.file_name().to_string_lossy()))
        .filter_map(|e| {
            let m = e.metadata().ok().filter(|m| m.is_file())?;
            let age = m.modified().ok().and_then(|t| SystemTime::now().duration_since(t).ok()).map(|d| d.as_secs()).unwrap_or(0);
            (age >= TEMP_STALE_SECS).then(|| (e.path(), m.len()))
        })
        .collect()
}

/// Removes the temp files a killed write left in `dir`; returns how many went.
pub fn sweep_temp(dir: &Path) -> usize {
    stale_temps(dir).into_iter().filter(|(p, _)| std::fs::remove_file(p).is_ok()).count()
}

/// One word for a shell, whatever it contains.
pub fn sh_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

pub fn slug(repo: &str) -> String {
    repo.chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' }).collect()
}

/// Reads a file a job's code controls (it could be a link to a device or a file of someone else, a
/// FIFO, a directory): opened without following a link and without blocking, only if the opened
/// handle is a regular file, at most `max` bytes (more is an error, not a cut). The error never
/// holds file content.
pub fn read_regular(path: &Path, max: u64) -> Result<Vec<u8>, String> {
    use std::io::Read;
    let mut o = std::fs::OpenOptions::new();
    o.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        o.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    #[cfg(not(unix))]
    if std::fs::symlink_metadata(path).map(|m| !m.is_file()).unwrap_or(true) {
        return Err("not a regular file".into());
    }
    let f = o.open(path).map_err(|e| format!("not opened: {}", e.kind()))?;
    if !f.metadata().map(|m| m.is_file()).unwrap_or(false) {
        return Err("not a regular file".into());
    }
    let mut buf = Vec::new();
    f.take(max + 1).read_to_end(&mut buf).map_err(|e| format!("not read: {}", e.kind()))?;
    if buf.len() as u64 > max {
        return Err(format!("over {max} bytes"));
    }
    Ok(buf)
}

/// The line the Linux half prints for `guest-sessions` and the Windows half reads: one literal pair, so the two
/// halves cannot drift. `Err` (the distro could not be looked at) is printed as `sessions=?`, which reads
/// back as no answer: the caller then does not stop the distro.
pub const SESSIONS_KEY: &str = "sessions=";

/// `sessions=N`, or `sessions=?` when the count could not be had: the one way a line carries it.
pub fn sessions_field(n: &Result<usize, String>) -> String {
    match n {
        Ok(n) => format!("{SESSIONS_KEY}{n}"),
        Err(_) => format!("{SESSIONS_KEY}?"),
    }
}

pub fn sessions_text(n: &Result<usize, String>) -> String {
    format!("guest-sessions {}", sessions_field(n))
}

pub fn parse_sessions(line: &str) -> Option<usize> {
    line.split_whitespace().find_map(|w| w.strip_prefix(SESSIONS_KEY))?.parse().ok()
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_sessions_line_reads_back_as_printed_and_an_unreadable_count_reads_as_no_answer() {
        for n in [0usize, 1, 17] {
            assert_eq!(super::parse_sessions(&super::sessions_text(&Ok(n))), Some(n));
        }
        assert_eq!(super::parse_sessions(&super::sessions_text(&Err("no /proc".into()))), None);
        // `guest-reclaim` carries the same field and `parse_reclaimed` reads it through the same key.
        assert_eq!(super::sessions_field(&Ok(4)), "sessions=4");
        assert_eq!(super::parse_sessions("guest-reclaim freed_mb=0 slots=0 busy=0 trim=ok"), None);
    }

    #[cfg(windows)]
    #[test]
    fn a_command_that_runs_over_its_limit_is_ended_with_what_it_started() {
        // A program of its own name, started by `cmd` (as a hook's script starts programs): the name says if it lives.
        // (`tasklist` cuts an image name at 25 characters, so a longer one is never seen: a test that cannot see it proves nothing.)
        let dir = std::env::temp_dir().join(format!("cipool-tree-{}-{}", std::process::id(), now_ms()));
        std::fs::create_dir_all(&dir).unwrap();
        let name = format!("cptree{}x.exe", std::process::id());
        assert!(name.len() <= 25, "{name}");
        std::fs::copy(r"C:\Windows\System32\PING.EXE", dir.join(&name)).unwrap();
        let alive = |name: &str| {
            let o = crate::prog::other(crate::prog::system_tool("tasklist.exe")).args(["/FI", &format!("IMAGENAME eq {name}"), "/NH"]).output().unwrap();
            String::from_utf8_lossy(&o.stdout).contains(name)
        };
        let mut c = crate::prog::other(crate::prog::system_tool("cmd.exe"));
        c.args(["/C", &format!("{} -n 120 127.0.0.1 >nul", dir.join(&name).display())]);
        // Seen running while the command waits, or the check below says nothing.
        let seen = {
            let name = name.clone();
            std::thread::spawn(move || {
                let t = Instant::now();
                while t.elapsed() < Duration::from_millis(2500) {
                    let o = crate::prog::other(crate::prog::system_tool("tasklist.exe")).args(["/FI", &format!("IMAGENAME eq {name}"), "/NH"]).output().unwrap();
                    if String::from_utf8_lossy(&o.stdout).contains(&name) {
                        return true;
                    }
                    std::thread::sleep(Duration::from_millis(200));
                }
                false
            })
        };
        let t0 = Instant::now();
        let e = run_limited(c, None, Duration::from_secs(4)).unwrap_err();
        assert!(e.contains("timed out"), "{e}");
        assert!(t0.elapsed() < Duration::from_secs(20));
        assert!(seen.join().unwrap(), "the program the command started was running while it waited");
        // Before: `cmd` was ended and its child ran on for two minutes.
        let t1 = Instant::now();
        while alive(&name) && t1.elapsed() < Duration::from_secs(10) {
            std::thread::sleep(Duration::from_millis(200));
        }
        assert!(!alive(&name), "what the command started is ended with it");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(windows)]
    #[test]
    fn a_command_that_ends_in_time_leaves_what_it_started_alone() {
        let mut c = crate::prog::other(crate::prog::system_tool("cmd.exe"));
        c.args(["/C", "echo done"]);
        let ran = run_limited(c, None, Duration::from_secs(20)).unwrap();
        assert_eq!((ran.code, String::from_utf8_lossy(&ran.stdout).trim().to_string()), (Some(0), "done".to_string()));
    }

    use super::*;

    #[test]
    fn a_pipe_read_error_is_not_eof() {
        struct Broken;
        impl std::io::Read for Broken {
            fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> { Err(std::io::Error::other("lost reply")) }
        }
        assert!(drained(drain(Broken), "stdout").unwrap_err().contains("lost reply"));
    }

    #[cfg(windows)]
    #[test]
    fn review_a_lost_running_list_reply_is_an_error_even_on_exit_zero() {
        let mut c = crate::prog::other(crate::prog::system_tool("cmd.exe"));
        use std::os::windows::process::CommandExt;
        c.arg("/C").raw_arg(format!(r#"start "" /b "{}" -n 6 127.0.0.1 & exit /b 0"#, crate::prog::system_tool("ping.exe").display()));
        let result = run_limited(c, None, Duration::from_secs(15));
        assert!(result.unwrap_err().contains("stdout"));
    }

    #[test]
    fn what_a_command_prints_beyond_the_cap_is_counted_and_dropped() {
        let (kept, dropped) = read_capped(std::io::Cursor::new(vec![b'x'; 100_000]), 40_000).unwrap();
        assert_eq!((kept.len(), dropped), (40_000, 60_000));
        let (kept, dropped) = read_capped(std::io::Cursor::new(b"short".to_vec()), 40_000).unwrap();
        assert_eq!((kept, dropped), (b"short".to_vec(), 0));
    }

    #[cfg(windows)]
    #[test]
    fn a_command_that_prints_without_end_costs_the_cap_and_is_not_held_up_by_a_full_pipe() {
        let dir = std::env::temp_dir().join(format!("cipool-cap-{}-{}", std::process::id(), now_ms()));
        std::fs::create_dir_all(&dir).unwrap();
        let big = dir.join("big.txt");
        // 3 MiB, 1 KiB a line (a plain write: a file of this test).
        std::fs::write(&big, "y".repeat(1022).repeat(3 * 1024).as_bytes()).unwrap();
        let total = std::fs::metadata(&big).unwrap().len();
        let mut c = crate::prog::other(crate::prog::system_tool("cmd.exe"));
        c.args(["/C", "type"]).arg(&big);
        let t0 = Instant::now();
        let ran = run_limited(c, None, Duration::from_secs(30)).unwrap();
        // Before: all of it was kept (and a command that printed gigabytes took them from the supervisor's memory).
        assert_eq!((ran.code, ran.stdout.len(), ran.dropped), (Some(0), OUTPUT_CAP, total - OUTPUT_CAP as u64), "in {:?}", t0.elapsed());
        assert!(ran.stdout.iter().all(|b| *b == b'y'));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(windows)]
    #[test]
    fn a_command_is_held_at_its_start_until_it_is_in_its_job_and_only_then_let_go() {
        use std::os::windows::io::AsRawHandle;
        use std::os::windows::process::CommandExt;
        use windows_sys::Win32::System::JobObjects::IsProcessInJob;
        let dir = std::env::temp_dir().join(format!("cipool-held-{}-{}", std::process::id(), now_ms()));
        std::fs::create_dir_all(&dir).unwrap();
        let mark = dir.join("ran.txt");
        let mut c = crate::prog::other(crate::prog::system_tool("cmd.exe"));
        c.arg("/C").raw_arg(format!("echo up>\"{}\"", mark.display()));
        let (mut child, tree) = spawn_held(&mut c, false).unwrap();
        // Before: the command ran from its first instruction and was put into the job a moment later: what it started
        // in that moment was outside it. Held, it has done nothing yet, and is in the job already.
        std::thread::sleep(Duration::from_millis(600));
        assert!(!mark.exists(), "the command ran before it was let go");
        assert!(child.try_wait().unwrap().is_none(), "it has not ended: it is held");
        let tree = tree.expect("the job object was made");
        let mut inside = 0;
        // SAFETY: the handles are open (the child's until it is dropped, the job's until `tree` is).
        let ok = unsafe { IsProcessInJob(child.as_raw_handle() as _, tree.0, &mut inside) };
        assert!(ok != 0 && inside != 0, "the held command is in the job");
        release(&mut child).unwrap();
        let status = child.wait().unwrap();
        assert!(status.success() && mark.exists(), "let go, it ran");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn iso_round_trip() {
        let t = parse_iso("2026-12-14T12:41:07Z").unwrap();
        assert_eq!(fmt_iso(t), "2026-12-14T12:41:07Z");
        assert_eq!(parse_iso("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(parse_iso("2000-02-29T23:59:59Z"), Some(951868799));
    }

    #[test]
    fn iso_rejects_garbage() {
        assert_eq!(parse_iso("nope"), None);
        assert_eq!(parse_iso("2026-1x-14T12:41:07Z"), None);
        assert_eq!(parse_iso("2026-02-30T12:41:07Z"), None);
        assert_eq!(parse_iso("1969-12-31T23:59:59Z"), None);
    }

    #[test]
    fn iso_reads_the_seconds_and_drops_what_follows() {
        let t = parse_iso("2026-12-14T05:33:21Z");
        assert_eq!(parse_iso("2026-12-14T05:33:21.1234567Z"), t);
        assert_eq!(parse_iso("2026-12-14T05:33:21"), t);
    }

    #[test]
    fn a_time_too_far_ahead_is_still_printed() {
        assert_eq!(fmt_iso(253_402_300_799), "9999-12-31T23:59:59Z");
        assert_eq!(fmt_iso(253_402_300_800), "253402300800");
        assert_eq!(fmt_iso(u64::MAX), u64::MAX.to_string());
    }

    #[test]
    fn slug_flattens() {
        assert_eq!(slug("Acme/Web-App"), "Acme_Web-App");
    }
    fn scratch(tag: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("cipool-util-{tag}-{}-{}", std::process::id(), now_ms()));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn names(d: &Path) -> Vec<String> {
        let mut v: Vec<String> = std::fs::read_dir(d).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
        v.sort();
        v
    }

    #[test]
    fn an_atomic_write_replaces_the_file_whole_and_leaves_nothing_beside_it() {
        let d = scratch("atomic");
        let f = d.join("state.json");
        write_atomic(&f, b"one").unwrap();
        write_atomic(&f, b"two, longer").unwrap();
        write_atomic(&f, b"3").unwrap();
        assert_eq!(std::fs::read(&f).unwrap(), b"3", "the shorter write leaves nothing of the longer one");
        assert_eq!(names(&d), ["state.json"]);
        let _ = std::fs::remove_dir_all(&d);
    }

    /// Taken by a test that makes a rename be refused (a held file, a directory in the way): the wait for
    /// refused renames is counted per pass of the process (`Holds`), so these tests run one after the other.
    fn one_refusal_at_a_time() -> Option<std::sync::MutexGuard<'static, ()>> {
        #[cfg(windows)]
        return Some(HOLDING.lock().unwrap_or_else(|e| e.into_inner()));
        #[cfg(not(windows))]
        None
    }

    #[test]
    fn a_write_that_fails_leaves_the_old_file_and_no_temp_file() {
        let _one = one_refusal_at_a_time();
        let d = scratch("fail");
        let f = d.join("state.json");
        write_atomic(&f, b"old").unwrap();
        // Renaming a file over a directory fails: the target cannot be replaced.
        let blocked = d.join("blocked");
        std::fs::create_dir_all(blocked.join("inside")).unwrap();
        assert!(write_atomic(&blocked, b"new").is_err());
        assert_eq!(names(&d), ["blocked", "state.json"], "no temp file stays after a failed write");
        assert_eq!(std::fs::read(&f).unwrap(), b"old");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_keeping_write_leaves_the_write_before_it_as_prev() {
        let d = scratch("keep");
        let f = d.join("tests.json");
        write_atomic_keeping(&f, b"first").unwrap();
        assert!(!d.join("tests.json.prev").exists(), "nothing was replaced yet");
        write_atomic_keeping(&f, b"second").unwrap();
        write_atomic_keeping(&f, b"third").unwrap();
        assert_eq!(std::fs::read(&f).unwrap(), b"third");
        assert_eq!(std::fs::read(prev_of(f.to_str().unwrap())).unwrap(), b"second");
        assert_eq!(names(&d), ["tests.json", "tests.json.prev"]);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_busy_rename_is_tried_again_and_any_other_error_is_not() {
        let pauses = [Duration::from_millis(1); 3];
        let busy = |e: &std::io::Error| e.kind() == std::io::ErrorKind::PermissionDenied;
        let mut calls = 0;
        let r = retry_busy(&pauses, busy, || {
            calls += 1;
            if calls < 3 { Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied)) } else { Ok(calls) }
        });
        assert_eq!(r.unwrap(), 3, "held twice, then free");
        calls = 0;
        let r: std::io::Result<()> = retry_busy(&pauses, busy, || {
            calls += 1;
            Err(std::io::Error::from(std::io::ErrorKind::NotFound))
        });
        assert!(r.is_err() && calls == 1, "not a file held open: no second try");
        calls = 0;
        let r: std::io::Result<()> = retry_busy(&pauses, busy, || {
            calls += 1;
            Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied))
        });
        assert!(r.is_err() && calls == 4, "held for good: the pauses are used and the error comes back ({calls})");
    }

    #[test]
    fn a_pass_that_waited_the_whole_time_for_one_held_file_does_not_wait_again_for_the_others() {
        let h = Holds::new();
        let pauses = [Duration::from_millis(1); 4];
        let busy = |_: &std::io::Error| true;
        let held = |calls: &mut u32| -> std::io::Result<()> {
            *calls += 1;
            Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied))
        };
        let mut calls = 0;
        assert!(h.retry(&pauses, busy, || held(&mut calls)).is_err());
        assert_eq!(calls, 5, "the first file: one try and the four pauses");
        // Before: each of the seven files of a pass waited its second too, on the thread that runs the pool.
        calls = 0;
        assert!(h.retry(&pauses, busy, || held(&mut calls)).is_err());
        assert_eq!(calls, 1, "the next file of the same pass: one try");
        h.begin_cycle();
        calls = 0;
        assert!(h.retry(&pauses, busy, || held(&mut calls)).is_err());
        assert_eq!(calls, 5, "the next pass waits again");
        let c = h.counts();
        assert_eq!((c.retries, c.given_up), (8, 3), "what was waited for and given up on is counted, for `status.json`");
        assert!(c.last > 0);
        // A file that is let go in time costs the pauses it needed, is not given up on, and does not spend the pass.
        let h = Holds::new();
        let mut n = 0;
        let r = h.retry(&pauses, busy, || {
            n += 1;
            if n < 3 { Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied)) } else { Ok(n) }
        });
        assert_eq!((r.unwrap(), h.counts().retries, h.counts().given_up), (3, 2, 0));
        calls = 0;
        assert!(h.retry(&pauses, busy, || held(&mut calls)).is_err());
        assert_eq!(calls, 5, "the wait was not spent");
        // Errors that are not a hold are not waited for and not counted as one.
        let h = Holds::new();
        let r: std::io::Result<()> = h.retry(&pauses, |_| false, || Err(std::io::ErrorKind::NotFound.into()));
        assert!(r.is_err() && h.counts() == HoldCounts::default());
    }

    /// Windows only: seven files held in one pass are one wait, not seven.
    #[cfg(windows)]
    #[test]
    fn four_held_files_in_one_pass_cost_one_wait_and_not_four() {
        use std::os::windows::fs::OpenOptionsExt;
        let _one = HOLDING.lock().unwrap_or_else(|e| e.into_inner());
        let d = scratch("held-many");
        let files: Vec<PathBuf> = (0..4).map(|i| d.join(format!("f{i}.json"))).collect();
        let mut holds = Vec::new();
        for f in &files {
            write_atomic(f, b"old").unwrap();
            holds.push(std::fs::OpenOptions::new().read(true).share_mode(1).open(f).unwrap());
        }
        // The pass starts here, not before the files are set up: a test of another module that writes over a
        // directory spends the wait of whatever pass is on (it is process wide), and the time to set up is time for it to.
        begin_cycle();
        let (before, paused_before) = (hold_counts().given_up, hold_counts().retries);
        for f in &files {
            assert!(write_atomic(f, b"new").is_err(), "held for good");
        }
        // Counted, not timed: the first file uses every pause of the pass, the other three get none.
        let paused = hold_counts().retries - paused_before;
        assert!(paused <= RENAME_PAUSES_MS.len() as u64, "before: four times the pauses ({} each); now {paused}", RENAME_PAUSES_MS.len());
        assert!(hold_counts().given_up >= before + 4 && paused > 0, "what was given up on is counted");
        drop(holds);
        for f in &files {
            assert_eq!(std::fs::read(f).unwrap(), b"old", "the old file is whole");
        }
        let _ = std::fs::remove_dir_all(&d);
    }

    /// Windows only: a rename over a file another program holds open fails there.
    #[cfg(windows)]
    #[test]
    fn a_write_over_a_file_someone_holds_open_waits_for_it_instead_of_failing() {
        use std::os::windows::fs::OpenOptionsExt;
        let _one = HOLDING.lock().unwrap_or_else(|e| e.into_inner());
        begin_cycle();
        let d = scratch("held");
        let f = d.join("state.json");
        write_atomic(&f, b"old").unwrap();
        // Another program reads it and shares reads only: no rename or delete over it until it lets go.
        let held = std::fs::OpenOptions::new().read(true).share_mode(1).open(&f).unwrap();
        let hold = {
            let f = f.clone();
            std::thread::spawn(move || {
                // Lets go once the write has been refused twice over this file, whenever that is: no time decides
                // whether the write meets the hold (before: a sleep of 300 ms from the thread's start).
                let refused = || REFUSED.lock().unwrap_or_else(|e| e.into_inner()).iter().filter(|p| **p == f).count();
                let give_up = Instant::now() + Duration::from_secs(30);
                while refused() < 2 && Instant::now() < give_up {
                    std::thread::yield_now();
                }
                drop(held);
            })
        };
        write_atomic(&f, b"new").expect("before: this failed at once with `Access is denied`");
        hold.join().unwrap();
        assert_eq!(std::fs::read(&f).unwrap(), b"new");
        assert_eq!(names(&d), ["state.json"], "no temp file stays");
        // Held longer than the tries last: the error comes back, the old file is whole, and nothing is left beside it.
        let held = std::fs::OpenOptions::new().read(true).share_mode(1).open(&f).unwrap();
        assert!(write_atomic(&f, b"newer").is_err());
        drop(held);
        assert_eq!((std::fs::read(&f).unwrap(), names(&d)), (b"new".to_vec(), vec!["state.json".to_string()]));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn only_the_exact_temp_names_of_an_atomic_write_are_known_as_such() {
        for yes in ["tests.json.4812-0.tmp", "status.json.17-250.tmp", "a.b.c.1-2.tmp"] {
            assert!(is_temp_name(yes), "{yes}");
        }
        for no in ["tests.json", "x.tmp", "x.12.tmp", "x.12-.tmp", "x.-3.tmp", "x.12-3a.tmp", ".12-3.tmp", "x.12-3.tmp.bak", "scratch.tmp", "report-1-2.tmp"] {
            assert!(!is_temp_name(no), "{no}");
        }
    }

    #[test]
    fn what_a_killed_write_left_is_removed_when_it_is_old_and_only_then() {
        let d = scratch("sweep");
        let old = SystemTime::now() - Duration::from_secs(3600);
        let make = |name: &str, age: Option<SystemTime>| {
            let f = std::fs::File::create(d.join(name)).unwrap();
            if let Some(t) = age {
                f.set_modified(t).unwrap();
            }
        };
        make("tests.json.4812-0.tmp", Some(old));
        make("status.json.17-9.tmp", Some(old));
        make("tests.json.4812-1.tmp", None); // a write in progress
        make("notes.tmp", Some(old)); // not the pattern
        make("tests.json", Some(old));
        assert_eq!(stale_temps(&d).len(), 2);
        assert_eq!(sweep_temp(&d), 2);
        assert_eq!(names(&d), ["notes.tmp", "tests.json", "tests.json.4812-1.tmp"]);
        assert_eq!(sweep_temp(&d), 0);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn the_copy_kept_as_prev_is_made_now_and_is_not_old_enough_to_be_swept_as_one_a_kill_left() {
        let d = scratch("prev-fresh");
        let f = d.join("tests.json");
        write_atomic(&f, b"one").unwrap();
        // The file being replaced is a day old: a copy that kept its age would be taken for the leftover of a killed write
        // by `sweep_temp` (and `clean --apply`) while the rename was waiting for a held `.prev`.
        std::fs::File::options().write(true).open(&f).unwrap().set_modified(SystemTime::now() - Duration::from_secs(86_400)).unwrap();
        write_atomic_keeping(&f, b"two").unwrap();
        let prev = std::fs::metadata(prev_of(f.to_str().unwrap())).unwrap().modified().unwrap();
        assert!(SystemTime::now().duration_since(prev).unwrap() < Duration::from_secs(TEMP_STALE_SECS), "the copy is as old as its write, not as the file it copies");
        assert_eq!(std::fs::read(prev_of(f.to_str().unwrap())).unwrap(), b"one");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn the_copy_kept_as_prev_is_made_through_a_temp_file_and_never_left_half_done() {
        let _one = one_refusal_at_a_time();
        let d = scratch("prev");
        let f = d.join("tests.json");
        write_atomic_keeping(&f, b"one").unwrap();
        write_atomic_keeping(&f, b"two").unwrap();
        // `.prev` cannot be replaced (here, a directory is in the way): the write fails whole.
        let prev = d.join("tests.json.prev");
        std::fs::remove_file(&prev).unwrap();
        std::fs::create_dir_all(prev.join("inside")).unwrap();
        assert!(write_atomic_keeping(&f, b"three").is_err());
        assert_eq!(std::fs::read(&f).unwrap(), b"two", "the file is as it was");
        assert_eq!(names(&d), ["tests.json", "tests.json.prev"], "no copy and no temp file left over");
        let _ = std::fs::remove_dir_all(&d);
    }

    /// The files in the program's source that write or move a file by hand (`fs::write`,
    /// `File::create`, `fs::rename`, `fs::copy`) outside tests, with how many such lines each has and
    /// why that is not a state file. A state file is written by `write_atomic`: a write cut short by
    /// a kill leaves half a file, which the next start reads as an empty history. The list is a
    /// ratchet: a new plain write anywhere fails the test until it is moved to `write_atomic` (or
    /// named here with its reason, which a reviewer sees), and a number that is too high fails too,
    /// so the list only shrinks.
    const PLAIN_WRITES: &[(&str, usize, &str)] = &[
        ("door.rs", 3, "one-shot ask/answer files in a per-run directory that the other side polls; they do not outlive the run"),
        ("domain.rs", 1, "renames the work directory of a domain change aside before the marker is written; a failed rename is refused, not ignored"),
        ("flaky/keep.rs", 1, "renames a damaged tests.json aside; writes nothing"),
        ("flaky/seen.rs", 1, "renames a table file that does not read aside as <file>.bad; writes nothing"),
        ("gh.rs", 1, "the runner package download: a name of its own, checksum-verified before it is used"),
        ("guest.rs", 3, "two kernel knobs under /proc/sys/vm, and the guest's own temp-and-rename for a file that needs a mode"),
        ("log.rs", 1, "rotates the log file; the log is appended, not replaced"),
        ("setup.rs", 1, "the installer's task definition file, written whole and registered at once"),
        ("setup/real/rootfs_io.rs", 3, "the downloaded root filesystem (a .part file of its own, size- and checksum-verified before it is renamed into place or used) and the in-progress marker of an import"),
        ("setup/real.rs", 3, "copy the program to a temporary name and rename it over the destination, and copy the unpacked gh into the home"),
        ("update/testutil.rs", 2, "a test's copy of a system program (cmd.exe, ping.exe) or of the test program itself into a temp folder, the one place a test starts one"),
        ("slot.rs", 5, "a copied tool, cgroup knobs and scratch files of a job: rebuilt by every job, and read by nothing after a kill (the slot's markers `repo`, `domain` and `uid` are written atomically)"),
        ("stamp.rs", 3, "moves directories of kept state, and writes a list beside its own rename"),
        ("update.rs", 1, "the supervisor's log of the detached `update --auto` (File::create of update.log): a log, not state"),
        ("update/proc.rs", 4, "copy the proven launcher to launcher-next, restore a legacy backup by rename, and stage and rename the home program under versions"),
        ("update/realenv.rs", 2, "write a staged download and rename the complete folder into versions"),
        ("upkeep.rs", 1, "the diskpart script, a scratch file for diskpart.exe, removed after"),
        ("util.rs", 3, "write_atomic's own steps: the temp file, the copy for .prev and the retried rename"),
        ("winslot.rs", 9, "the runner package install (a half install is detected and redone) and the `win-check` stand-in job's scratch files"),
    ];

    fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
        for e in std::fs::read_dir(dir).unwrap().flatten() {
            let p = e.path();
            if p.is_dir() {
                rust_files(&p, out);
            } else if p.extension().is_some_and(|x| x == "rs") {
                out.push(p);
            }
        }
    }

    #[test]
    fn state_writes_are_atomic() {
        let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut files = Vec::new();
        rust_files(&src, &mut files);
        let mut found: std::collections::BTreeMap<String, Vec<String>> = Default::default();
        for f in files {
            let rel = f.strip_prefix(&src).unwrap().to_string_lossy().replace('\\', "/");
            let text = std::fs::read_to_string(&f).unwrap_or_else(|e| panic!("src/{rel}: {e}"));
            let lines: Vec<&str> = text.lines().collect();
            let end = (0..lines.len()).find(|&i| lines[i].trim() == "#[cfg(test)]" && lines.get(i + 1).is_some_and(|n| n.contains("mod tests"))).unwrap_or(lines.len());
            for (i, l) in lines[..end].iter().enumerate() {
                if !l.trim_start().starts_with("//") && ["fs::write(", "fs::rename(", "File::create(", "fs::copy("].iter().any(|p| l.contains(p)) {
                    found.entry(rel.clone()).or_default().push(format!("src/{rel}:{}: {}", i + 1, l.trim()));
                }
            }
        }
        let mut bad = Vec::new();
        for (rel, lines) in &found {
            let allowed = PLAIN_WRITES.iter().find(|(f, _, _)| f == rel).map(|(_, n, _)| *n).unwrap_or(0);
            if lines.len() > allowed {
                bad.push(format!("{rel}: {} plain write(s), {allowed} allowed:\n  {}", lines.len(), lines.join("\n  ")));
            } else if lines.len() < allowed {
                bad.push(format!("{rel}: only {} plain write(s) left: lower its number in PLAIN_WRITES from {allowed} to {}", lines.len(), lines.len()));
            }
        }
        for (rel, n, why) in PLAIN_WRITES {
            assert!(!why.is_empty(), "{rel} has no reason");
            if !found.contains_key(*rel) {
                bad.push(format!("{rel}: no plain write left ({n} listed): remove it from PLAIN_WRITES"));
            }
        }
        assert!(bad.is_empty(), "a state file is written with `crate::util::write_atomic` (or `write_atomic_keeping`), not by hand. A write that is not of a state file goes into PLAIN_WRITES (util.rs) with its reason:\n{}", bad.join("\n"));
    }
}
