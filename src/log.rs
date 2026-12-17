use crate::util::{fmt_iso, now};
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::sync::Mutex;

/// The log is moved aside once it is this big (checked on every line, while the program runs).
#[cfg_attr(unix, allow(dead_code))]
pub const ROTATE_BYTES: u64 = 8 << 20;

/// How many moved-aside logs are kept (`ci-pool.log.1` is the newest): the log and its older ones
/// hold at most `(KEEP_FILES + 1) * ROTATE_BYTES`.
#[cfg_attr(unix, allow(dead_code))]
pub const KEEP_FILES: u32 = 3;

/// The log file of the program: what it holds, where, and how big it may grow.
struct Sink {
    file: File,
    path: String,
    /// Bytes in the file now.
    size: u64,
    rotate_bytes: u64,
}

impl Sink {
    fn open(path: &str, rotate_bytes: u64) -> Option<Sink> {
        let size = fs::metadata(path).map(|m| m.len()).unwrap_or(0);
        let file = OpenOptions::new().create(true).append(true).open(path).ok()?;
        let mut s = Sink { file, path: path.to_string(), size, rotate_bytes };
        if s.size > s.rotate_bytes {
            s.rotate();
        }
        Some(s)
    }

    fn write(&mut self, l: &str) {
        if self.size > self.rotate_bytes {
            self.rotate();
        }
        if self.file.write_all(l.as_bytes()).is_ok() {
            self.size += l.len() as u64;
        }
    }

    /// The log becomes `.1`, the older ones move up and the oldest goes. A log that cannot be moved
    /// (something holds it open) is emptied instead: it must not grow without end.
    fn rotate(&mut self) {
        let moved = shift(&self.path, KEEP_FILES);
        let reopened = if moved { OpenOptions::new().create(true).append(true).open(&self.path) } else { OpenOptions::new().write(true).truncate(true).open(&self.path).and_then(|_| OpenOptions::new().append(true).open(&self.path)) };
        if let Ok(f) = reopened {
            self.file = f;
            self.size = 0;
        }
    }
}

/// `path` to `path.1`, `path.1` to `path.2`, ... and `path.keep` is removed. False when `path` could not be moved.
fn shift(path: &str, keep: u32) -> bool {
    let _ = fs::remove_file(format!("{path}.{keep}"));
    let name = |n: u32| if n == 0 { path.to_string() } else { format!("{path}.{n}") };
    let mut moved = true;
    for n in (0..keep).rev() {
        let r = fs::rename(name(n), name(n + 1));
        if n == 0 {
            moved = r.is_ok();
        }
    }
    moved
}

static SINK: Mutex<Option<Sink>> = Mutex::new(None);

type LastWords = Box<dyn Fn() + Send + Sync>;
static LAST_WORDS: Mutex<Vec<LastWords>> = Mutex::new(Vec::new());

/// `f` runs when a thread panics, right after the panic is logged: what has to reach the disk
/// before the process goes. It must not wait for a lock the panicking thread may hold.
pub fn at_panic(f: impl Fn() + Send + Sync + 'static) {
    LAST_WORDS.lock().unwrap_or_else(|e| e.into_inner()).push(Box::new(f));
}

/// Runs what `at_panic` registered (what the panic hook does after it has logged).
pub fn last_words() {
    let Ok(g) = LAST_WORDS.try_lock() else { return };
    for f in g.iter() {
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(f));
    }
}

pub fn init(path: &str, rotate_bytes: u64) {
    if let Some(sink) = Sink::open(path, rotate_bytes) {
        *SINK.lock().unwrap_or_else(|e| e.into_inner()) = Some(sink);
    }
    std::panic::set_hook(Box::new(|info| {
        let at = info.location().map(|l| format!("{}:{}", l.file(), l.line())).unwrap_or_default();
        let msg = info.payload().downcast_ref::<&str>().map(|s| s.to_string()).or_else(|| info.payload().downcast_ref::<String>().cloned()).unwrap_or_default();
        line(&format!("panic at {at}: {msg}"));
        last_words();
    }));
}

pub fn line(msg: &str) {
    let l = format!("{} {msg}\n", fmt_iso(now()));
    let _ = std::io::stderr().write_all(l.as_bytes());
    if let Some(sink) = SINK.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
        sink.write(&l);
    }
}

#[macro_export]
macro_rules! log {
    ($($a:tt)*) => { $crate::log::line(&format!($($a)*)) };
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp(tag: &str) -> String {
        let d = std::env::temp_dir().join(format!("cipool-log-{tag}-{}-{}", std::process::id(), crate::util::now_ms()));
        fs::create_dir_all(&d).unwrap();
        d.join("ci-pool.log").to_string_lossy().into_owned()
    }

    fn size_of(path: &str) -> u64 {
        fs::metadata(path).map(|m| m.len()).unwrap_or(0)
    }

    #[test]
    fn a_log_that_is_written_all_the_time_never_outgrows_its_cap_and_keeps_a_few_older_ones() {
        let path = temp("rotate");
        let mut sink = Sink::open(&path, 1000).unwrap();
        let line = format!("{}\n", "x".repeat(99));
        // Before: only a restart moved the log away, so one that ran for a month grew for a month.
        for _ in 0..200 {
            sink.write(&line);
        }
        assert!(size_of(&path) <= 1000 + line.len() as u64, "the log is {} bytes", size_of(&path));
        let all: u64 = std::iter::once(path.clone()).chain((1..=KEEP_FILES + 2).map(|n| format!("{path}.{n}"))).map(|p| size_of(&p)).sum();
        assert!(all <= (KEEP_FILES as u64 + 1) * (1000 + line.len() as u64), "the log and the older ones hold {all} bytes");
        assert!(size_of(&format!("{path}.{KEEP_FILES}")) > 0 && size_of(&format!("{path}.{}", KEEP_FILES + 1)) == 0, "{KEEP_FILES} older logs are kept, no more");
        // The newest line is in the log itself.
        sink.write("the last line\n");
        assert!(fs::read_to_string(&path).unwrap().ends_with("the last line\n"));
        let _ = fs::remove_dir_all(std::path::Path::new(&path).parent().unwrap());
    }

    #[test]
    fn a_log_that_is_over_its_cap_at_start_is_moved_aside_and_one_that_cannot_be_moved_is_emptied() {
        let path = temp("start");
        fs::write(&path, "y".repeat(5000)).unwrap();
        let sink = Sink::open(&path, 1000).unwrap();
        assert_eq!((size_of(&path), size_of(&format!("{path}.1"))), (0, 5000));
        drop(sink);
        let _ = fs::remove_dir_all(std::path::Path::new(&path).parent().unwrap());
        // Moving it fails (a directory stands where `.1` goes): it is emptied all the same.
        let path = temp("held");
        fs::write(&path, "z".repeat(5000)).unwrap();
        fs::create_dir_all(format!("{path}.1/inside")).unwrap();
        let mut sink = Sink::open(&path, 1000).unwrap();
        sink.write("after\n");
        assert_eq!(fs::read_to_string(&path).unwrap(), "after\n");
        let _ = fs::remove_dir_all(std::path::Path::new(&path).parent().unwrap());
    }
}
