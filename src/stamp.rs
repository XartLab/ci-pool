//! `ci-pool stamp`, run by git after every checkout inside a job.
//!
//! A job starts from a fresh checkout, so every source file is "new" and cargo rebuilds the
//! whole workspace even when nothing changed (measured: 47 s for an unchanged tree). The build
//! directory outlives the job, so it knows better: next to it lives a list of the files it was
//! last built from, each with its content hash and the time it had. A file whose content is
//! the same gets that time back; a file that changed keeps the checkout's time, which is newer
//! than anything built, so exactly the crates that changed rebuild.
//!
//! One entry per path, on purpose: giving a file the time of some older build would make cargo
//! trust artifacts that were built from different content.
use std::collections::HashMap;
use std::ffi::{CString, OsStr};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

pub const HOOK_DIR: &str = "/opt/ci/hooks";
pub const HOOK: &str = "#!/bin/sh\n# $3 = 1: a branch checkout (not a single-file checkout).\n[ \"$3\" = 1 ] || exit 0\n/opt/ci/bin/ci-pool stamp >&2\nexit 0\n";

/// Directories tools build inside a checkout and reconcile by themselves when they find them
/// again: installed packages, virtual environments, incremental build state. `git clean`
/// deletes them at the start of every job, which turns each install into a full one
/// (measured: pnpm install took 17 s with every package already in the store, all of it
/// re-creating node_modules).
pub const STATE_DIRS: &[&str] = &[
    "node_modules", ".venv", ".lake", ".next", ".nuxt", ".svelte-kit", ".angular", ".turbo", ".parcel-cache", ".gradle", ".tox", ".nox", ".dart_tool", ".zig-cache", ".mypy_cache", ".ruff_cache", ".pytest_cache",
];
const STATE_DEPTH: usize = 4;

/// State directories under `root`, as paths relative to it. Does not look inside one, nor
/// inside `.git`.
pub fn find_state(root: &Path) -> Vec<std::path::PathBuf> {
    fn walk(dir: &Path, rel: &Path, depth: usize, out: &mut Vec<std::path::PathBuf>) {
        let Ok(rd) = std::fs::read_dir(dir) else { return };
        for e in rd.flatten() {
            if !e.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                continue;
            }
            let name = e.file_name();
            let r = rel.join(&name);
            if STATE_DIRS.iter().any(|s| name == *s) {
                out.push(r);
            } else if depth > 1 && name != ".git" {
                walk(&e.path(), &r, depth - 1, out);
            }
        }
    }
    let mut out = Vec::new();
    walk(root, Path::new(""), STATE_DEPTH, &mut out);
    out.sort();
    out
}

/// Before a job: take the state directories out of every checkout of the slot's work directory
/// and park them next to it, where `git clean` does not reach. Returns how many were parked.
/// Both directories sit in one mount, so each move is a rename, whatever the size.
pub fn park(work: &Path, keep: &Path, own: &dyn Fn(&Path)) -> usize {
    let mut n = 0;
    let dirs = |p: &Path| -> Vec<std::path::PathBuf> { std::fs::read_dir(p).map(|rd| rd.flatten().map(|e| e.path()).filter(|p| p.is_dir()).collect()).unwrap_or_default() };
    for outer in dirs(work).into_iter().filter(|p| p.file_name().map(|n| !n.to_string_lossy().starts_with('_')).unwrap_or(false)) {
        for checkout in dirs(&outer).into_iter().filter(|c| c.join(".git").exists()) {
            let Ok(rel) = checkout.strip_prefix(work) else { continue };
            for state in find_state(&checkout) {
                let (from, to) = (checkout.join(&state), keep.join(rel).join(&state));
                let _ = std::fs::remove_dir_all(&to);
                let Some(parent) = to.parent() else { continue };
                if std::fs::create_dir_all(parent).is_ok() && std::fs::rename(&from, &to).is_ok() {
                    n += 1;
                    // The job puts them back itself, so every directory on the way is its own.
                    let mut up = Some(parent);
                    while let Some(d) = up.filter(|d| d.starts_with(keep)) {
                        own(d);
                        up = d.parent();
                    }
                }
            }
        }
    }
    n
}

/// After a checkout: put parked state directories back where they were, unless the checkout
/// brought its own. Returns how many came back.
pub fn unpark(checkout: &Path) -> usize {
    let text = checkout.to_string_lossy();
    let Some(at) = text.rfind("/_work/") else { return 0 };
    let keep = Path::new(&text[..at]).join("_keep").join(&text[at + 7..]);
    let mut n = 0;
    for state in find_state(&keep) {
        let to = checkout.join(&state);
        if !to.exists() && to.parent().is_some_and(|p| p.is_dir()) && std::fs::rename(keep.join(&state), &to).is_ok() {
            n += 1;
        }
    }
    n
}

type Seen = HashMap<Vec<u8>, (String, i64, i64)>;

/// `sha sec nsec path` records separated by NUL.
pub fn parse(list: &[u8]) -> Seen {
    let mut m = Seen::new();
    for rec in list.split(|b| *b == 0).filter(|r| !r.is_empty()) {
        let mut p = rec.splitn(4, |b| *b == b' ');
        let (Some(sha), Some(sec), Some(nsec), Some(path)) = (p.next(), p.next(), p.next(), p.next()) else { continue };
        let num = |b: &[u8]| std::str::from_utf8(b).ok().and_then(|s| s.parse::<i64>().ok());
        if let (Some(sec), Some(nsec)) = (num(sec), num(nsec)) {
            m.insert(path.to_vec(), (String::from_utf8_lossy(sha).into_owned(), sec, nsec));
        }
    }
    m
}

/// (hash, path) of every regular file and link in `git ls-files -s -z` output.
pub fn index(out: &[u8]) -> Vec<(String, Vec<u8>)> {
    out.split(|b| *b == 0)
        .filter_map(|rec| {
            let tab = rec.iter().position(|b| *b == b'\t')?;
            let head = std::str::from_utf8(&rec[..tab]).ok()?;
            let mut f = head.split(' ');
            let (mode, sha, stage) = (f.next()?, f.next()?, f.next()?);
            (mode != "160000" && stage == "0").then(|| (sha.to_string(), rec[tab + 1..].to_vec()))
        })
        .collect()
}

/// Which files get an earlier time back, and the list to keep for next time.
pub fn decide(seen: &Seen, files: &[(String, Vec<u8>)], now_of: impl Fn(&[u8]) -> Option<(i64, i64)>) -> (Vec<(Vec<u8>, i64, i64)>, Vec<u8>) {
    let (mut back, mut list) = (Vec::new(), Vec::new());
    for (sha, path) in files {
        let t = match seen.get(path) {
            Some((s, sec, nsec)) if s == sha => {
                back.push((path.clone(), *sec, *nsec));
                Some((*sec, *nsec))
            }
            _ => now_of(path),
        };
        if let Some((sec, nsec)) = t {
            list.extend_from_slice(format!("{sha} {sec} {nsec} ").as_bytes());
            list.extend_from_slice(path);
            list.push(0);
        }
    }
    (back, list)
}

fn set_time(path: &[u8], sec: i64, nsec: i64) -> bool {
    let Ok(c) = CString::new(path) else { return false };
    let t = libc::timespec { tv_sec: sec as libc::time_t, tv_nsec: nsec as _ };
    unsafe { libc::utimensat(libc::AT_FDCWD, c.as_ptr(), [t, t].as_ptr(), libc::AT_SYMLINK_NOFOLLOW) == 0 }
}

/// Never fails a checkout: whatever goes wrong, the job just builds as if this did not exist.
pub fn run() -> i32 {
    let Ok(cwd) = std::env::current_dir() else { return 0 };
    let back = unpark(&cwd);
    if back > 0 {
        eprintln!("ci-pool: {back} dependency and build-state directories from the last job are back in place");
    }
    let Some(target) = std::env::var_os("CARGO_TARGET_DIR").filter(|t| Path::new(t).is_dir()) else { return 0 };
    let Ok(out) = crate::prog::git().args(["ls-files", "-s", "-z"]).output() else { return 0 };
    if !out.status.success() {
        return 0;
    }
    // One list per checkout location: a job may check out several repositories.
    let key = cwd.as_os_str().as_bytes().iter().fold(0xcbf29ce484222325u64, |h, b| (h ^ *b as u64).wrapping_mul(0x100000001b3));
    let list_path = Path::new(&target).join(format!(".cp-stamps-{key:016x}"));
    let seen = parse(&std::fs::read(&list_path).unwrap_or_default());
    let files = index(&out.stdout);
    let (back, list) = decide(&seen, &files, |p| std::fs::symlink_metadata(OsStr::from_bytes(p)).ok().map(|m| (m.mtime(), m.mtime_nsec())));
    let done = back.iter().filter(|(p, s, n)| set_time(p, *s, *n)).count();
    let tmp = list_path.with_extension("tmp");
    if std::fs::write(&tmp, &list).and_then(|_| std::fs::rename(&tmp, &list_path)).is_err() {
        let _ = std::fs::remove_file(&list_path);
    }
    eprintln!("ci-pool: {done} of {} files are unchanged since this build directory last saw them and keep their time", files.len());
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unchanged_files_get_their_time_back_and_changed_ones_do_not() {
        let files = index(b"100644 aaa 0\tsrc/a.rs\x00100644 bbb 0\tsrc/b.rs\x00160000 ccc 0\tsub\x00100644 ddd 1\tconflict\x00120000 eee 0\tlink\x00");
        assert_eq!(files.len(), 3);
        let (back, list) = decide(&Seen::new(), &files, |_| Some((100, 5)));
        assert!(back.is_empty());
        let seen = parse(&list);
        assert_eq!(seen[&b"src/a.rs".to_vec()], ("aaa".to_string(), 100, 5));
        // Next checkout: a.rs is the same, b.rs changed.
        let next = index(b"100644 aaa 0\tsrc/a.rs\x00100644 b22 0\tsrc/b.rs\x00");
        let (back, list) = decide(&seen, &next, |_| Some((200, 0)));
        assert_eq!(back, vec![(b"src/a.rs".to_vec(), 100, 5)]);
        let seen = parse(&list);
        assert_eq!((seen[&b"src/a.rs".to_vec()].1, seen[&b"src/b.rs".to_vec()].1, seen.len()), (100, 200, 2));
        // Going back to the old b.rs must not bring back its old time: the build directory now
        // holds what was built from b22.
        let (back, _) = decide(&seen, &index(b"100644 bbb 0\tsrc/b.rs\x00"), |_| Some((300, 0)));
        assert!(back.is_empty());
    }

    #[test]
    fn state_directories_are_parked_and_come_back() {
        let root = std::env::temp_dir().join(format!("cp-park-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let (work, keep) = (root.join("_work"), root.join("_keep"));
        let co = work.join("r/r");
        for d in [".git", "node_modules/a", "packages/x/node_modules/b", "backend/.venv/bin", "src", "node_modules/c/node_modules"] {
            std::fs::create_dir_all(co.join(d)).unwrap();
        }
        std::fs::create_dir_all(work.join("_temp/node_modules")).unwrap();
        assert_eq!(find_state(&co).len(), 3);
        assert_eq!(park(&work, &keep, &|_| {}), 3);
        assert!(!co.join("node_modules").exists() && keep.join("r/r/packages/x/node_modules/b").is_dir() && work.join("_temp/node_modules").is_dir());
        // The next checkout brings its own backend/.venv: that one is left alone.
        std::fs::create_dir_all(co.join("backend/.venv")).unwrap();
        assert_eq!(unpark(&co), 2);
        assert!(co.join("node_modules/a").is_dir() && co.join("packages/x/node_modules/b").is_dir() && !co.join("backend/.venv/bin").exists());
        assert_eq!(unpark(&root.join("elsewhere")), 0);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_path_with_spaces_survives_the_list() {
        let (_, list) = decide(&Seen::new(), &[("abc".into(), b"dir/my file.rs".to_vec())], |_| Some((1, 2)));
        assert_eq!(parse(&list)[&b"dir/my file.rs".to_vec()], ("abc".to_string(), 1, 2));
    }
}
