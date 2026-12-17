//! One run of `notify_command`, held to a limit whatever the command does: its input is written
//! from a thread of its own (a command that never reads it cannot hold the run), its standard
//! error is waited for only until the limit, and everything it started is stopped when the run
//! ends. On Windows that is a job object the command starts in (suspended until it is inside, so
//! nothing it starts gets out first); elsewhere a process group of its own.
//!
//! The one place of the crate that may use `unsafe` (system calls with no safe form in the standard
//! library: `kill` on a group, a job object); the crate denies it everywhere else, and a test lists
//! the places (`gh/boundary_tests.rs`).
#![allow(unsafe_code)]
use std::io::{Read, Write};
use std::process::{ExitStatus, Stdio};
use std::sync::mpsc::channel;
use std::time::{Duration, Instant};

/// Run `command` through the shell with `input` on its standard input and `env` added to its
/// environment. Returns by `limit` (and the moment it takes to stop what is left); what the
/// command started and left running is stopped then too.
pub fn run(command: &str, env: &[(&str, &str)], input: Vec<u8>, limit: Duration) -> Result<(), String> {
    let deadline = Instant::now() + limit;
    let mut c = crate::prog::shell(command);
    c.envs(env.iter().copied()).stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::piped());
    os::Group::prepare(&mut c);
    let mut child = c.spawn().map_err(|x| format!("could not start: {x}"))?;
    let group = match os::Group::join(&child) {
        Ok(g) => g,
        Err(x) => {
            let _ = child.kill();
            let _ = child.wait();
            return Err(format!("could not hold what it starts: {x}"));
        }
    };
    if let Some(mut i) = child.stdin.take() {
        std::thread::spawn(move || {
            let _ = i.write_all(&input);
        });
    }
    let (tx, said) = channel();
    if let Some(mut e) = child.stderr.take() {
        std::thread::spawn(move || {
            let mut s = Vec::new();
            let _ = e.read_to_end(&mut s);
            let _ = tx.send(String::from_utf8_lossy(&s).into_owned());
        });
    }
    let status = ended(&mut child, deadline, limit);
    // A process the command left may hold its standard error open: wait for it only until the limit.
    let stderr = status.as_ref().ok().and_then(|_| said.recv_timeout(deadline.saturating_duration_since(Instant::now())).ok());
    group.end();
    let _ = child.kill();
    let _ = child.wait();
    let status = status?;
    if status.success() {
        return Ok(());
    }
    let stderr = stderr.or_else(|| said.recv_timeout(Duration::from_millis(200)).ok()).unwrap_or_default();
    let first = stderr.lines().find(|l| !l.trim().is_empty()).unwrap_or("").trim();
    Err(if first.is_empty() { format!("ended with {status}") } else { format!("ended with {status}: {first}") })
}

/// The command's own end, or an error once `deadline` passes with it still running.
fn ended(child: &mut std::process::Child, deadline: Instant, limit: Duration) -> Result<ExitStatus, String> {
    loop {
        match child.try_wait().map_err(|x| x.to_string())? {
            Some(s) => return Ok(s),
            None if Instant::now() >= deadline => return Err(format!("still running after {}, stopped", secs(limit))),
            None => std::thread::sleep(Duration::from_millis(20)),
        }
    }
}

/// `20s`, `1s`, `0.5s`.
fn secs(d: Duration) -> String {
    let s = (d.as_millis() as f64 / 1000.0 * 10.0).round() / 10.0;
    format!("{s}s")
}

#[cfg(unix)]
mod os {
    use std::process::{Child, Command};

    /// The process group the command leads.
    pub struct Group(libc::pid_t);

    impl Group {
        pub fn prepare(c: &mut Command) {
            use std::os::unix::process::CommandExt;
            c.process_group(0);
        }

        pub fn join(child: &Child) -> Result<Group, String> {
            libc::pid_t::try_from(child.id()).map(Group).map_err(|e| e.to_string())
        }

        /// Stop every process still in the group.
        pub fn end(&self) {
            // SAFETY: a plain system call; a group with no process left answers ESRCH.
            unsafe {
                libc::kill(-self.0, libc::SIGKILL);
            }
        }
    }
}

#[cfg(windows)]
mod os {
    use std::os::windows::io::AsRawHandle;
    use std::process::{Child, Command};
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{CreateToolhelp32Snapshot, Thread32First, Thread32Next, TH32CS_SNAPTHREAD, THREADENTRY32};
    use windows_sys::Win32::System::JobObjects::{AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation, SetInformationJobObject, TerminateJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE};
    use windows_sys::Win32::System::Threading::{OpenThread, ResumeThread, CREATE_SUSPENDED, THREAD_SUSPEND_RESUME};

    /// A job object holding the command and all it starts; closing it ends them.
    pub struct Group(HANDLE);

    impl Group {
        /// The command starts suspended, so nothing runs before it is inside the job.
        pub fn prepare(c: &mut Command) {
            use std::os::windows::process::CommandExt;
            c.creation_flags(CREATE_SUSPENDED);
        }

        pub fn join(child: &Child) -> Result<Group, String> {
            let err = || std::io::Error::last_os_error().to_string();
            // SAFETY: plain calls with valid arguments; the job handle is owned by `Group`, which
            // closes it, and the child's handle is valid while `child` lives.
            unsafe {
                let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
                if job.is_null() {
                    return Err(format!("no job object: {}", err()));
                }
                let g = Group(job);
                let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
                info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
                if SetInformationJobObject(job, JobObjectExtendedLimitInformation, (&raw const info).cast(), size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32) == 0 {
                    return Err(format!("job object limits: {}", err()));
                }
                if AssignProcessToJobObject(job, child.as_raw_handle() as HANDLE) == 0 {
                    return Err(format!("into a job object: {}", err()));
                }
                resume(child.id())?;
                Ok(g)
            }
        }

        /// Stop every process in the job.
        pub fn end(&self) {
            // SAFETY: the handle is the job's, open until drop.
            unsafe {
                TerminateJobObject(self.0, 1);
            }
        }
    }

    impl Drop for Group {
        fn drop(&mut self) {
            // SAFETY: the handle is the job's and closed once; what is still in it ends.
            unsafe {
                CloseHandle(self.0);
            }
        }
    }

    /// Start the threads of a process created suspended (one: its first).
    fn resume(pid: u32) -> Result<(), String> {
        // SAFETY: the snapshot and thread handles are checked and closed here; `te` has its size set.
        unsafe {
            let snap = CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0);
            if snap == INVALID_HANDLE_VALUE {
                return Err(format!("thread list: {}", std::io::Error::last_os_error()));
            }
            let mut te: THREADENTRY32 = std::mem::zeroed();
            te.dwSize = size_of::<THREADENTRY32>() as u32;
            let mut resumed = 0;
            let mut more = Thread32First(snap, &mut te) != 0;
            while more {
                if te.th32OwnerProcessID == pid {
                    let t = OpenThread(THREAD_SUSPEND_RESUME, 0, te.th32ThreadID);
                    if !t.is_null() {
                        resumed += (ResumeThread(t) != u32::MAX) as u32;
                        CloseHandle(t);
                    }
                }
                more = Thread32Next(snap, &mut te) != 0;
            }
            CloseHandle(snap);
            if resumed == 0 { Err("its first thread could not be started".into()) } else { Ok(()) }
        }
    }
}
