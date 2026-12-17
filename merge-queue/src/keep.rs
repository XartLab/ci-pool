//! Everything the queue loop writes into its state directory, and the one way to not write it.
//!
//! The loop (`run_loop`) and its steps (`tick`, `surface_pass`) never touch the disk themselves:
//! they hand what they would write to a `Keep`. A real run is given `Disk`; a dry run
//! (`ci-pool queue` without `--write`, `plan`) is given `Look`, which has nothing in it that can
//! write, so a dry run cannot leave a state file, a status, a list of open queues, a memory of what
//! was shown, a line in an event log or a record of the config, whatever a later change adds to
//! the loop: it has to add a method here, and `Look` answers it without a disk. A test runs a dry
//! pass over a directory and compares every file, and another reads `lib.rs` for a call that
//! writes a file outside this module.
use crate::core::State;
use crate::events::Event;
use crate::{surface, Repo};
use serde::{Deserialize, Serialize};

/// What the loop was last started or reloaded with that passed the check: what a command needs
/// when the config file on disk has a mistake in it (`ci-pool queue pause` must still work).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LastGood {
    /// When it was taken, seconds since the epoch.
    pub at: u64,
    /// The accounts whose repositories the queue serves.
    pub owners: Vec<String>,
    /// The `[queue]` settings it works with, as `settings_signature` says them.
    pub signature: String,
    /// The config file it was read from, as an absolute path: what tells a command whose state
    /// directory this is (a record without it, or of another file, is not that file's).
    #[serde(default)]
    pub config: String,
}

pub(crate) trait Keep {
    fn state(&self, path: &str, s: &State) -> Result<(), String>;
    fn open_list(&self, dir: &str, open: &[Repo]) -> Result<(), String>;
    /// Move a file aside, keeping it: an unreadable list of open queues (where `unread_list` finds
    /// it), the saved state of a queue whose repository is lost.
    fn open_aside(&self, from: &str, to: &str) -> Result<(), String>;
    fn status(&self, dir: &str, report: &serde_json::Value);
    fn memory(&self, path: &str, mem: &surface::Memory) -> Result<(), String>;
    fn events(&self, file: &str, evs: &[Event], t: u64) -> Result<(), String>;
    fn last_good(&self, dir: &str, rec: &LastGood) -> Result<(), String>;
    /// What the conflict passes remember of a queue (`gh::conflict_io::Store` says its text): written
    /// whole, and on the disk before it replaces the old file.
    fn conflicts(&self, path: &str, text: &str) -> Result<(), String>;
    /// A memory of the conflict passes that cannot be read, moved to `to` where a person finds it;
    /// the copies of earlier ones that are no longer kept (`stale`) are removed.
    fn conflicts_aside(&self, from: &str, to: &str, stale: &[String]) -> Result<(), String>;
    /// What the comment commands handled in a repository (`gh::commands_io`), written whole, and on the
    /// disk before it replaces the old file.
    fn commands(&self, path: &str, text: &str) -> Result<(), String>;
    /// One line appended to the log of commands; past 4 MiB the old part is kept as `.old` and a new one starts.
    fn commands_log(&self, path: &str, line: &str);
}

/// The queue that writes.
pub(crate) struct Disk;

/// The dry run: it reads, and says what it would do. Nothing here touches a file.
pub(crate) struct Look;

/// What a loop keeps its files with: `Disk` for a queue that writes, `Look` for a dry run.
pub(crate) fn keeper(write: bool) -> &'static dyn Keep {
    if write {
        &Disk
    } else {
        &Look
    }
}

/// A file that may be written: the one place every write asks first (`Disk`, and the files of `holds`). A path
/// that is empty would put its temporary file (`.tmp`) in whatever folder the program runs in, so no write is
/// made to one: it is an error, not a stray file. In a test, a path inside the crate folder is a leftover that
/// would be committed by accident (it once was: `merge-queue/.tmp`), and the test that writes one panics, named.
pub(crate) fn writable(path: &str) -> Result<(), String> {
    if path.trim().is_empty() {
        return Err("no file name to write to: the path is empty".into());
    }
    #[cfg(test)]
    outside_the_crate_folder(path, env!("CARGO_MANIFEST_DIR"));
    Ok(())
}

/// `path` as a comparable string: absolute, `.` and `..` resolved without asking the disk, `/` between the parts.
#[cfg(test)]
fn plain(path: &str) -> String {
    let p = std::path::Path::new(path);
    let whole = if p.is_absolute() { p.to_path_buf() } else { std::env::current_dir().unwrap_or_default().join(p) };
    let mut parts: Vec<String> = Vec::new();
    for c in whole.components() {
        match c {
            std::path::Component::ParentDir => {
                parts.pop();
            }
            std::path::Component::CurDir => {}
            other => parts.push(other.as_os_str().to_string_lossy().trim_start_matches(r"\\?\").to_string()),
        }
    }
    let joined = parts.join("/").replace('\\', "/").replace("//", "/");
    if cfg!(windows) {
        joined.to_lowercase()
    } else {
        joined
    }
}

/// Panics, naming the running test, when `path` is `dir` or in it.
#[cfg(test)]
fn outside_the_crate_folder(path: &str, dir: &str) {
    let (file, folder) = (plain(path), plain(dir));
    if file == folder || file.starts_with(&format!("{folder}/")) {
        let thread = std::thread::current();
        panic!("test `{}` wrote `{path}` inside the crate folder `{dir}`: a test run leaves nothing there; give the test a path under the temporary folder (`std::env::temp_dir()`)", thread.name().unwrap_or("(a thread of no name)"));
    }
}

/// A file written whole or not at all: a temporary file beside it, renamed over it.
fn put(path: &str, text: &str) -> Result<(), String> {
    writable(path)?;
    let tmp = format!("{path}.tmp");
    std::fs::write(&tmp, text).map_err(|e| format!("write {tmp}: {e}"))?;
    std::fs::rename(&tmp, path).map_err(|e| format!("rename {tmp}: {e}"))
}

/// A file written whole, its bytes on the disk before the name points at them: a crash in between
/// leaves the old file, never an empty or a cut one.
fn synced(path: &str, text: &str) -> Result<(), String> {
    use std::io::Write;
    writable(path)?;
    let tmp = format!("{path}.tmp");
    let write = || -> std::io::Result<()> {
        parent_of(path);
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(text.as_bytes())?;
        f.sync_all()?;
        drop(f);
        std::fs::rename(&tmp, path)
    };
    write().map_err(|e| e.to_string())
}

fn parent_of(path: &str) {
    let _ = std::fs::create_dir_all(std::path::Path::new(path).parent().unwrap_or(std::path::Path::new(".")));
}

impl Keep for Disk {
    fn state(&self, path: &str, s: &State) -> Result<(), String> {
        put(path, &crate::files::state_text(s)?)
    }

    fn open_list(&self, dir: &str, open: &[Repo]) -> Result<(), String> {
        put(&format!("{dir}/open.json"), &serde_json::to_string(open).map_err(|e| e.to_string())?)
    }

    fn open_aside(&self, from: &str, to: &str) -> Result<(), String> {
        writable(to)?;
        std::fs::rename(from, to).map_err(|e| e.to_string())
    }

    fn status(&self, dir: &str, report: &serde_json::Value) {
        let file = format!("{dir}/status.json");
        if writable(&file).is_ok() {
            let _ = std::fs::write(file, report.to_string());
        }
    }

    fn memory(&self, path: &str, mem: &surface::Memory) -> Result<(), String> {
        writable(path)?;
        parent_of(path);
        put(path, &serde_json::to_string_pretty(mem).map_err(|e| e.to_string())?)
    }

    fn events(&self, file: &str, evs: &[Event], t: u64) -> Result<(), String> {
        writable(file)?;
        crate::events::append(file, evs, t)
    }

    fn last_good(&self, dir: &str, rec: &LastGood) -> Result<(), String> {
        writable(&path_of_last_good(dir))?;
        let _ = std::fs::create_dir_all(dir);
        put(&path_of_last_good(dir), &serde_json::to_string(rec).map_err(|e| e.to_string())?)
    }

    fn conflicts(&self, path: &str, text: &str) -> Result<(), String> {
        synced(path, text).map_err(|e| format!("what the conflict passes remember could not be written to {path}: {e}"))
    }

    fn commands(&self, path: &str, text: &str) -> Result<(), String> {
        synced(path, text).map_err(|e| format!("what the comment commands handled could not be written to {path}: {e}"))
    }

    fn commands_log(&self, path: &str, line: &str) {
        use std::io::Write;
        if writable(path).is_err() {
            return;
        }
        parent_of(path);
        if std::fs::metadata(path).map(|m| m.len() > 4 << 20).unwrap_or(false) {
            let _ = std::fs::rename(path, format!("{path}.old"));
        }
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
            let _ = writeln!(f, "{line}");
        }
    }

    fn conflicts_aside(&self, from: &str, to: &str, stale: &[String]) -> Result<(), String> {
        writable(to)?;
        std::fs::rename(from, to).map_err(|e| e.to_string())?;
        for old in stale {
            let _ = std::fs::remove_file(old);
        }
        Ok(())
    }
}

impl Keep for Look {
    fn state(&self, _: &str, _: &State) -> Result<(), String> {
        Ok(())
    }
    fn open_list(&self, _: &str, _: &[Repo]) -> Result<(), String> {
        Ok(())
    }
    fn open_aside(&self, _: &str, _: &str) -> Result<(), String> {
        Ok(())
    }
    fn status(&self, _: &str, _: &serde_json::Value) {}
    fn memory(&self, _: &str, _: &surface::Memory) -> Result<(), String> {
        Ok(())
    }
    fn events(&self, _: &str, _: &[Event], _: u64) -> Result<(), String> {
        Ok(())
    }
    fn last_good(&self, _: &str, _: &LastGood) -> Result<(), String> {
        Ok(())
    }
    fn conflicts(&self, _: &str, _: &str) -> Result<(), String> {
        Ok(())
    }
    fn conflicts_aside(&self, _: &str, _: &str, _: &[String]) -> Result<(), String> {
        Ok(())
    }
    fn commands(&self, _: &str, _: &str) -> Result<(), String> {
        Ok(())
    }
    fn commands_log(&self, _: &str, _: &str) {}
}

/// Where the record of the last good config is kept in a queue's state directory.
pub fn path_of_last_good(dir: &str) -> String {
    format!("{dir}/last-good.json")
}

/// A path as an absolute one with `/` only and no `.` or `..`, for telling whether two names are one
/// file. Nothing is looked up on disk: a file that is gone is still named, and a link is not followed.
pub fn absolute(path: &str) -> String {
    use std::path::{Component, PathBuf};
    let whole = std::path::absolute(path).unwrap_or_else(|_| PathBuf::from(path));
    let mut out = PathBuf::new();
    for part in whole.components() {
        match part {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            other => out.push(other.as_os_str()),
        }
    }
    out.to_string_lossy().replace('\\', "/")
}

/// Whether these two names are one file (on Windows, whatever the case). A name that is blank is
/// no file.
pub fn same_file(a: &str, b: &str) -> bool {
    if a.trim().is_empty() || b.trim().is_empty() {
        return false;
    }
    let (a, b) = (absolute(a), absolute(b));
    if cfg!(windows) { a.eq_ignore_ascii_case(&b) } else { a == b }
}

/// The record the loop last wrote in this state directory, if one can be read.
pub fn read_last_good(dir: &str) -> Option<LastGood> {
    serde_json::from_str(&std::fs::read_to_string(path_of_last_good(dir)).ok()?).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_write_to_a_path_that_is_empty_is_refused_and_leaves_no_file_in_the_folder_the_program_runs_in() {
        let stray = std::path::Path::new(".tmp").exists();
        for path in ["", "  "] {
            let said = Disk.state(path, &State::default()).unwrap_err();
            assert!(said.contains("path is empty"), "{said}");
            assert!(Disk.memory(path, &surface::Memory::default()).is_err());
            assert!(Disk.conflicts(path, "{}").unwrap_err().contains("path is empty"));
        }
        assert_eq!(std::path::Path::new(".tmp").exists(), stray, "a file was left in the folder the tests run in");
    }

    #[test]
    fn a_dry_run_keep_writes_nothing_whatever_it_is_given() {
        let dir = std::env::temp_dir().join(format!("mq-look-{}", std::process::id()));
        let file = dir.join("q.json").to_string_lossy().replace('\\', "/");
        Look.state(&file, &State::default()).unwrap();
        Look.conflicts(&file, "{}").unwrap();
        Look.conflicts_aside(&file, &format!("{file}.unread.1"), &[]).unwrap();
        assert!(!dir.exists(), "the dry run made {dir:?}");
    }

    #[test]
    fn the_conflict_memory_is_written_whole_through_a_file_beside_it_and_an_unreadable_one_is_moved_aside() {
        let dir = std::env::temp_dir().join(format!("mq-conflicts-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let file = dir.join("deep").join("q.json").to_string_lossy().replace('\\', "/");
        Disk.conflicts(&file, "{\"a\":1}").unwrap();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "{\"a\":1}");
        Disk.conflicts(&file, "{\"a\":2}").unwrap();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "{\"a\":2}");
        assert!(!std::path::Path::new(&format!("{file}.tmp")).exists(), "the temporary file is renamed over the old one");
        let (aside, old) = (format!("{file}.unread.5"), format!("{file}.unread.1"));
        std::fs::write(&old, "x").unwrap();
        Disk.conflicts_aside(&file, &aside, &[old.clone()]).unwrap();
        assert!(!std::path::Path::new(&file).exists() && std::path::Path::new(&aside).exists() && !std::path::Path::new(&old).exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_test_that_writes_inside_the_crate_folder_panics_and_names_itself_and_one_that_writes_elsewhere_does_not() {
        let crate_dir = env!("CARGO_MANIFEST_DIR");
        let inside = [format!("{crate_dir}/notes.md"), format!("{crate_dir}\\out.json"), "notes.md".into(), "./sub/../out.json".into(), format!("{crate_dir}/src/../state/q.json")];
        for path in &inside {
            let said = std::panic::catch_unwind(|| writable(path)).unwrap_err();
            let said = said.downcast_ref::<String>().cloned().unwrap_or_default();
            assert!(said.contains("keep::tests::a_test_that_writes_inside_the_crate_folder_panics") && said.contains(path.as_str()) && said.contains("temp_dir"), "{said}");
        }
        // Every writer asks: a test that hands the path to `Disk` is named too.
        let said = std::panic::catch_unwind(|| Disk.conflicts("out.json", "{}")).unwrap_err();
        assert!(said.downcast_ref::<String>().is_some_and(|s| s.contains("inside the crate folder")));
        assert!(!std::path::Path::new("out.json").exists(), "nothing was written");
        let outside = std::env::temp_dir().join("mq-keep-guard").to_string_lossy().into_owned();
        assert!(writable(&outside).is_ok() && writable(&format!("{crate_dir}-other/x")).is_ok() && writable(&format!("{crate_dir}/../x")).is_ok());
    }
}
