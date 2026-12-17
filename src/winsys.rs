use std::io;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::os::windows::ffi::OsStrExt;
use windows_sys::Win32::Foundation::{CloseHandle, GetLastError, LocalFree, ERROR_INVALID_PARAMETER};
use windows_sys::Win32::Security::Authorization::ConvertSidToStringSidW;
use windows_sys::Win32::Security::{GetTokenInformation, TokenUser, TOKEN_QUERY, TOKEN_USER};
use windows_sys::Win32::System::Registry::{RegCloseKey, RegEnumKeyExW, RegGetValueW, RegOpenKeyExW, HKEY, HKEY_CURRENT_USER, KEY_READ, RRF_RT_REG_SZ};
use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
use windows_sys::Win32::System::Threading::{GetCurrentProcess, GetExitCodeProcess, OpenProcess, OpenProcessToken, TerminateProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_TERMINATE};

pub fn kill_pid(pid: u32) -> bool {
    unsafe {
        let h = OpenProcess(PROCESS_TERMINATE, 0, pid);
        if h.is_null() {
            return false;
        }
        let ok = TerminateProcess(h, 1) != 0;
        CloseHandle(h);
        ok
    }
}

pub fn free_disk_mb(path: &str) -> Option<u64> {
    crate::util::available_bytes(std::path::Path::new(path)).ok().map(|bytes| bytes / 1_048_576)
}

pub fn total_mem_mb() -> Option<u64> {
    let mut m: MEMORYSTATUSEX = unsafe { std::mem::zeroed() };
    m.dwLength = std::mem::size_of::<MEMORYSTATUSEX>() as u32;
    let ok = unsafe { GlobalMemoryStatusEx(&mut m) };
    (ok != 0).then_some(m.ullTotalPhys / 1_048_576)
}

pub fn avail_mem_mb() -> Option<u64> {
    let mut m: MEMORYSTATUSEX = unsafe { std::mem::zeroed() };
    m.dwLength = std::mem::size_of::<MEMORYSTATUSEX>() as u32;
    let ok = unsafe { GlobalMemoryStatusEx(&mut m) };
    (ok != 0).then_some(m.ullAvailPhys / 1_048_576)
}

fn wide(s: &str) -> Vec<u16> {
    std::ffi::OsStr::new(s).encode_wide().chain(Some(0)).collect()
}

fn from_wide(w: &[u16]) -> String {
    String::from_utf16_lossy(&w[..w.iter().position(|&c| c == 0).unwrap_or(w.len())])
}

/// Only a missing process or a confirmed exit proves the pid is no longer running.
pub fn pid_alive(pid: u32) -> bool {
    const STILL_ACTIVE: u32 = 259;
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if h.is_null() {
            return GetLastError() != ERROR_INVALID_PARAMETER;
        }
        let mut code = 0u32;
        let ok = GetExitCodeProcess(h, &mut code) != 0;
        CloseHandle(h);
        !ok || code == STILL_ACTIVE
    }
}

struct Times {
    created: u64,
    used_cpu: bool,
}

fn times(h: &OwnedHandle) -> io::Result<Times> {
    use windows_sys::Win32::Foundation::FILETIME;
    use windows_sys::Win32::System::Threading::GetProcessTimes;
    let zero = FILETIME { dwLowDateTime: 0, dwHighDateTime: 0 };
    let (mut created, mut exited, mut kernel, mut user) = (zero, zero, zero, zero);
    if unsafe { GetProcessTimes(h.as_raw_handle(), &mut created, &mut exited, &mut kernel, &mut user) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let ticks = |t: FILETIME| (u64::from(t.dwHighDateTime) << 32) | u64::from(t.dwLowDateTime);
    Ok(Times { created: ticks(created), used_cpu: ticks(kernel) != 0 || ticks(user) != 0 })
}

/// Windows counts 100 ns ticks since 1601. The pool's older records keep whole Unix seconds.
pub fn start_secs(created: u64) -> u64 {
    (created / 10_000_000).saturating_sub(11_644_473_600)
}

pub fn process_created(pid: u32) -> io::Result<u64> {
    let raw = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if raw.is_null() {
        return Err(io::Error::last_os_error());
    }
    Ok(times(&unsafe { OwnedHandle::from_raw_handle(raw) })?.created)
}

/// When the process started, in seconds since 1970 (None: it is gone or may not be looked at).
pub fn process_started(pid: u32) -> Option<u64> {
    match process_created(pid) {
        Ok(0) | Err(_) => None,
        Ok(t) => Some(start_secs(t)),
    }
}

/// A resumed child can still have zero CPU time before its first turn. Read its suspend count without changing it.
fn still_suspended(pid: u32) -> io::Result<bool> {
    use windows_sys::Wdk::System::Threading::{NtQueryInformationThread, ThreadSuspendCount};
    use windows_sys::Win32::Foundation::{ERROR_NO_MORE_FILES, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{CreateToolhelp32Snapshot, Thread32First, Thread32Next, TH32CS_SNAPTHREAD, THREADENTRY32};
    use windows_sys::Win32::System::Threading::{GetProcessIdOfThread, OpenThread, THREAD_QUERY_LIMITED_INFORMATION};
    // SAFETY: each successful handle is owned here. Both queries write to sized local values.
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0);
        if snap == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        let snap = OwnedHandle::from_raw_handle(snap);
        let mut entry: THREADENTRY32 = std::mem::zeroed();
        entry.dwSize = size_of::<THREADENTRY32>() as u32;
        let mut tid = None;
        let mut more = Thread32First(snap.as_raw_handle(), &mut entry);
        while more != 0 {
            if entry.th32OwnerProcessID == pid && tid.replace(entry.th32ThreadID).is_some() {
                return Ok(false);
            }
            more = Thread32Next(snap.as_raw_handle(), &mut entry);
        }
        if GetLastError() != ERROR_NO_MORE_FILES {
            return Err(io::Error::last_os_error());
        }
        let Some(tid) = tid else { return Ok(false) };
        let thread = OpenThread(THREAD_QUERY_LIMITED_INFORMATION, 0, tid);
        if thread.is_null() {
            return Err(io::Error::last_os_error());
        }
        let thread = OwnedHandle::from_raw_handle(thread);
        let owner = GetProcessIdOfThread(thread.as_raw_handle());
        if owner == 0 {
            return Err(io::Error::last_os_error());
        }
        if owner != pid {
            return Ok(false);
        }
        let mut count = 0u32;
        let status = NtQueryInformationThread(thread.as_raw_handle(), ThreadSuspendCount, (&raw mut count).cast(), size_of::<u32>() as u32, std::ptr::null_mut());
        if status < 0 {
            return Err(io::Error::other(format!("reading thread suspend count: NTSTATUS {status:#x}")));
        }
        Ok(count > 0)
    }
}

/// Identify, end and wait on the same process handle, even if the pid is recycled while recovering the hold.
pub fn end_unstarted(pid: u32, created: u64) -> io::Result<bool> {
    use windows_sys::Win32::Foundation::{WAIT_OBJECT_0, WAIT_TIMEOUT};
    use windows_sys::Win32::System::Threading::{WaitForSingleObject, PROCESS_SYNCHRONIZE};
    unsafe {
        let raw = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_TERMINATE | PROCESS_SYNCHRONIZE, 0, pid);
        if raw.is_null() {
            return Err(io::Error::last_os_error());
        }
        let process = OwnedHandle::from_raw_handle(raw);
        let t = times(&process)?;
        if t.created != created || t.used_cpu || !still_suspended(pid)? {
            return Ok(false);
        }
        if TerminateProcess(raw, 1) == 0 {
            return Err(io::Error::last_os_error());
        }
        match WaitForSingleObject(raw, 5000) {
            WAIT_OBJECT_0 => Ok(true),
            WAIT_TIMEOUT => Err(io::Error::new(io::ErrorKind::TimedOut, "the suspended worker has not exited")),
            _ => Err(io::Error::last_os_error()),
        }
    }
}

/// The current user's SID as `S-1-5-21-...`.
pub fn current_user_sid() -> Option<String> {
    unsafe {
        let mut token = std::ptr::null_mut();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
            return None;
        }
        let mut need = 0u32;
        GetTokenInformation(token, TokenUser, std::ptr::null_mut(), 0, &mut need);
        let mut buf = vec![0u64; (need as usize).div_ceil(8).max(1)];
        let got = GetTokenInformation(token, TokenUser, buf.as_mut_ptr().cast(), need, &mut need) != 0;
        CloseHandle(token);
        if !got {
            return None;
        }
        let mut s: *mut u16 = std::ptr::null_mut();
        if ConvertSidToStringSidW((*buf.as_ptr().cast::<TOKEN_USER>()).User.Sid, &mut s) == 0 {
            return None;
        }
        let len = (0..).take_while(|&i| *s.add(i) != 0).count();
        let out = String::from_utf16_lossy(std::slice::from_raw_parts(s, len));
        LocalFree(s.cast());
        Some(out)
    }
}

/// Whether this process runs elevated (as an administrator with the full token).
pub fn is_elevated() -> bool {
    use windows_sys::Win32::Security::{TokenElevation, TOKEN_ELEVATION};
    unsafe {
        let mut token = std::ptr::null_mut();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
            return false;
        }
        let mut e = TOKEN_ELEVATION { TokenIsElevated: 0 };
        let mut got = 0u32;
        let ok = GetTokenInformation(token, TokenElevation, (&mut e as *mut TOKEN_ELEVATION).cast(), std::mem::size_of::<TOKEN_ELEVATION>() as u32, &mut got) != 0;
        CloseHandle(token);
        ok && e.TokenIsElevated != 0
    }
}

/// The letters of the fixed (not removable, not network) drives, upper case.
pub fn fixed_drives() -> Vec<char> {
    use windows_sys::Win32::Storage::FileSystem::{GetDriveTypeW, GetLogicalDrives};
    const DRIVE_FIXED: u32 = 3;
    let mask = unsafe { GetLogicalDrives() };
    ('A'..='Z')
        .enumerate()
        .filter(|(i, _)| mask & (1 << i) != 0)
        .map(|(_, l)| l)
        .filter(|l| unsafe { GetDriveTypeW(wide(&format!("{l}:\\")).as_ptr()) } == DRIVE_FIXED)
        .collect()
}

/// (DistributionName, BasePath) of every WSL distro registered for the current user.
pub fn wsl_distros() -> Vec<(String, String)> {
    let key = wide(r"Software\Microsoft\Windows\CurrentVersion\Lxss");
    let mut root = std::ptr::null_mut();
    if unsafe { RegOpenKeyExW(HKEY_CURRENT_USER, key.as_ptr(), 0, KEY_READ, &mut root) } != 0 {
        return Vec::new();
    }
    let text = |k: HKEY, name: &str| -> Option<String> {
        let n = wide(name);
        let mut bytes = 0u32;
        let probe = unsafe { RegGetValueW(k, std::ptr::null(), n.as_ptr(), RRF_RT_REG_SZ, std::ptr::null_mut(), std::ptr::null_mut(), &mut bytes) };
        if probe != 0 {
            return None;
        }
        let mut buf = vec![0u16; (bytes as usize / 2) + 1];
        let mut size = (buf.len() * 2) as u32;
        let r = unsafe { RegGetValueW(k, std::ptr::null(), n.as_ptr(), RRF_RT_REG_SZ, std::ptr::null_mut(), buf.as_mut_ptr().cast(), &mut size) };
        (r == 0).then(|| from_wide(&buf))
    };
    let mut out = Vec::new();
    for i in 0.. {
        let mut name = [0u16; 256];
        let mut len = name.len() as u32;
        if unsafe { RegEnumKeyExW(root, i, name.as_mut_ptr(), &mut len, std::ptr::null(), std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null_mut()) } != 0 {
            break;
        }
        let mut sub = std::ptr::null_mut();
        if unsafe { RegOpenKeyExW(root, name.as_ptr(), 0, KEY_READ, &mut sub) } != 0 {
            continue;
        }
        if let (Some(d), Some(b)) = (text(sub, "DistributionName"), text(sub, "BasePath")) {
            out.push((d, b));
        }
        unsafe { RegCloseKey(sub) };
    }
    unsafe { RegCloseKey(root) };
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_current_user_has_a_sid_and_the_registry_lists_without_failing() {
        let sid = current_user_sid().unwrap();
        assert!(sid.starts_with("S-1-") && sid.len() > 8, "{sid}");
        for (name, _) in wsl_distros() {
            assert!(!name.is_empty());
        }
    }

    #[test]
    fn a_running_process_says_when_it_started_and_a_gone_one_does_not() {
        let me = process_started(std::process::id()).expect("this process started at a time");
        let now = crate::util::now();
        assert!(me <= now + 2 && now - me < 7 * 86_400, "started {me}, now {now}");
        assert_eq!(process_started(0xFFFF_FFF0), None);
    }
}

/// Which signs of a ci-pool home are in `<letter>:/ci-pool`, by what is in them and not by their
/// names: `config` (a `ci-pool.toml` that loads as this program's config), `state` (a
/// `state/status.json` with this program's `proto` key), `distro` (an import marker of ours in a
/// folder of `distro/`). A folder of something else called `state` or `distro` is no sign. A drive
/// that does not answer within a few seconds is an error naming it, not "no signs": asking never hangs the caller, and the answer
/// is not taken for an empty drive.
pub fn home_signs(letter: char) -> Result<Vec<&'static str>, String> {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(home_signs_in(&format!("{letter}:/ci-pool")));
    });
    rx.recv_timeout(std::time::Duration::from_secs(5)).map_err(|_| format!("the drive {letter}: did not answer within 5 seconds"))
}

/// The signs by content, for a folder given whole (what `home_signs` does on a drive).
pub fn home_signs_in(home: &str) -> Vec<&'static str> {
    use std::path::Path;
    let mut out = Vec::new();
    let read = |p: String| std::fs::read_to_string(p).ok();
    if read(format!("{home}/ci-pool.toml")).is_some_and(|t| crate::config::parse_with(&t, crate::config::DEFAULTS).is_ok()) {
        out.push("config");
    }
    if read(format!("{home}/state/status.json")).and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok()).is_some_and(|v| v.get("proto").is_some()) {
        out.push("state");
    }
    let marked = std::fs::read_dir(Path::new(home).join("distro")).map(|d| d.flatten().any(|e| read(format!("{}/{}", e.path().display(), ".ci-pool-import-in-progress")).is_some_and(|t| t.starts_with("wsl --import ")))).unwrap_or(false);
    if marked {
        out.push("distro");
    }
    out
}

/// The registry's answer to opening a key of HKEY_LOCAL_MACHINE for reading: 0 when it is there,
/// else the error code (2 not found, 5 access denied).
pub fn open_machine_key(subkey: &str) -> u32 {
    use windows_sys::Win32::System::Registry::HKEY_LOCAL_MACHINE;
    let key: Vec<u16> = subkey.encode_utf16().chain(std::iter::once(0)).collect();
    let mut h: HKEY = std::ptr::null_mut();
    let rc = unsafe { RegOpenKeyExW(HKEY_LOCAL_MACHINE, key.as_ptr(), 0, KEY_READ, &mut h) };
    if rc == 0 {
        unsafe { RegCloseKey(h) };
    }
    rc
}

/// Whether a supervisor looks alive in a state folder: its `status.json` was written within five
/// minutes, or its lock is held.
pub fn supervisor_alive(state: &str) -> bool {
    use std::os::windows::fs::OpenOptionsExt;
    let fresh = std::fs::metadata(format!("{state}/status.json")).and_then(|m| m.modified()).ok().and_then(|t| t.elapsed().ok()).is_some_and(|age| age < std::time::Duration::from_secs(300));
    let lock = format!("{state}/ci-pool.lock");
    fresh || (std::path::Path::new(&lock).exists() && std::fs::OpenOptions::new().write(true).share_mode(0).open(&lock).is_err())
}

#[cfg(test)]
mod home_tests {
    use super::home_signs_in;

    #[test]
    fn a_home_is_known_by_what_is_in_it_and_not_by_the_names_of_its_folders() {
        let root = std::env::temp_dir().join(format!("ci-pool-signs-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let home = root.join("ci-pool");
        let at = |p: &str| home.join(p);
        std::fs::create_dir_all(at("state")).unwrap();
        std::fs::create_dir_all(at("distro/other")).unwrap();
        std::fs::write(at("ci-pool.exe"), b"MZ").unwrap();
        let h = home.display().to_string().replace('\\', "/");
        // Folders called state and distro, a program, and a config that is not ours: nothing.
        std::fs::write(at("ci-pool.toml"), "this is = not [ a config").unwrap();
        std::fs::write(at("state/status.json"), "{\"other\": 1}").unwrap();
        std::fs::write(at("distro/other/ext4.vhdx"), b"x").unwrap();
        assert!(home_signs_in(&h).is_empty(), "{:?}", home_signs_in(&h));
        // What is ours: a config that loads, a status with the proto key, an import marker of ours.
        std::fs::write(at("ci-pool.toml"), "owners = [\"me\"]\n").unwrap();
        std::fs::write(at("state/status.json"), "{\"proto\": 5, \"jobs\": []}").unwrap();
        std::fs::write(at("distro/other/.ci-pool-import-in-progress"), "wsl --import other was running here").unwrap();
        assert_eq!(home_signs_in(&h), ["config", "state", "distro"]);
        let _ = std::fs::remove_dir_all(&root);
    }
}
