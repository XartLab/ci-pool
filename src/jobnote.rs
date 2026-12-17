//! What a job tells the pool about itself when it ends: the note the job may have left in its
//! checkout for the pool.
//!
//! The pool never runs inside a job and a job has no way to hand it an environment variable, so a
//! job that wants to say something writes a small file, `.ci-pool-job`, at the root of its
//! checkout (a step like `echo "rerun = off" >> .ci-pool-job`). One `key = value` per line, `#`
//! starts a comment:
//!
//!   rerun = off      the pool does not run this job again for flaky tests
//!   name = unit      the name the job's test history is kept under, in place of the name GitHub
//!                    shows (a job split in shards, or renamed, keeps one history)
//!
//! A line the pool does not know is returned, not dropped, so the slot can say so.

use serde::{Deserialize, Serialize};
use std::path::Path;

/// File at the root of the checkout.
pub const FILE: &str = ".ci-pool-job";
/// A note larger than this is not read.
const MAX_BYTES: u64 = 4096;
const MAX_NAME: usize = 120;

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct Note {
    /// False when the job asked not to be run again for flaky tests.
    pub rerun: bool,
    /// The name the job's tests are kept under; empty: the name GitHub gave the job.
    pub name: String,
}

impl Default for Note {
    fn default() -> Self {
        Note { rerun: true, name: String::new() }
    }
}

/// The note in `text`, and the lines that say nothing the pool understands.
pub fn parse(text: &str) -> (Note, Vec<String>) {
    let (mut note, mut unknown) = (Note::default(), Vec::new());
    for line in text.lines().map(str::trim).filter(|l| !l.is_empty() && !l.starts_with('#')) {
        let (key, value) = line.split_once('=').map(|(k, v)| (k.trim(), v.trim())).unwrap_or((line, ""));
        match (key, value.to_ascii_lowercase().as_str()) {
            ("rerun", "off" | "false" | "no" | "0") => note.rerun = false,
            ("rerun", "on" | "true" | "yes" | "1") => note.rerun = true,
            ("name", _) if !value.is_empty() && !value.chars().any(char::is_control) => note.name = value.chars().take(MAX_NAME).collect(),
            _ => unknown.push(line.chars().take(80).collect()),
        }
    }
    (note, unknown)
}

/// The note in `checkout`, or the default when there is none. Only a plain file of a few
/// kilobytes is read: a link or a large file is said to be refused.
pub fn read(checkout: &Path) -> (Note, Vec<String>) {
    let path = checkout.join(FILE);
    let Ok(meta) = std::fs::symlink_metadata(&path) else { return (Note::default(), Vec::new()) };
    if !meta.is_file() || meta.len() > MAX_BYTES {
        return (Note::default(), vec![format!("{FILE} is not a plain file under {MAX_BYTES} bytes")]);
    }
    match std::fs::read(&path) {
        Ok(b) => parse(&String::from_utf8_lossy(&b)),
        Err(e) => (Note::default(), vec![format!("{FILE} does not read: {e}")]),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_job_note_turns_reruns_off_and_names_the_job() {
        let (n, unknown) = parse("# written by the job\nrerun = off\nname = unit tests\n");
        assert_eq!(n, Note { rerun: false, name: "unit tests".into() });
        assert!(unknown.is_empty());
        assert_eq!(parse("").0, Note::default(), "no note: reruns stay on, the name is GitHub's");
        assert!(Note::default().rerun && Note::default().name.is_empty());
        assert!(parse("rerun = ON").0.rerun);
    }

    #[test]
    fn a_line_the_pool_does_not_understand_is_returned_not_dropped() {
        let (n, unknown) = parse("rerun = maybe\nnmae = x\nname =\nname = a\u{7}b\nrerun");
        assert_eq!(n, Note::default());
        assert_eq!(unknown.len(), 5, "{unknown:?}");
        assert_eq!(parse(&format!("name = {}", "n".repeat(500))).0.name.len(), MAX_NAME);
    }

    #[test]
    fn a_note_file_is_read_only_when_it_is_a_small_plain_file() {
        let d = std::env::temp_dir().join(format!("cipool-note-{}-{}-{:?}", std::process::id(), crate::util::now_ms(), std::thread::current().id()));
        std::fs::create_dir_all(&d).unwrap();
        assert_eq!(read(&d), (Note::default(), Vec::new()), "no file, no note");
        std::fs::write(d.join(FILE), "rerun = off\nname = shard\n").unwrap();
        assert_eq!(read(&d).0, Note { rerun: false, name: "shard".into() });
        std::fs::write(d.join(FILE), vec![b'#'; MAX_BYTES as usize + 1]).unwrap();
        let (n, said) = read(&d);
        assert_eq!(n, Note::default());
        assert_eq!(said.len(), 1, "a large file is refused out loud");
        std::fs::remove_file(d.join(FILE)).unwrap();
        std::fs::create_dir(d.join(FILE)).unwrap();
        assert_eq!(read(&d).1.len(), 1, "a directory of that name is refused out loud");
        let _ = std::fs::remove_dir_all(&d);
    }
}
