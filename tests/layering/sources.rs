//! The files the guards read, and the baseline files that list today's exceptions.

use std::fs;
use std::path::{Path, PathBuf};

/// One Rust file: its path from the repository root (always with `/`) and its text.
#[derive(Debug, Clone)]
pub struct Source {
    pub path: String,
    pub text: String,
}

/// A fixture: a source file written inline.
#[cfg(test)]
pub fn src(path: &str, text: &str) -> Source {
    Source { path: path.to_string(), text: text.to_string() }
}

/// One line of a baseline file that holds an entry (comments and blank lines are not).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Line {
    pub no: usize,
    pub text: String,
}

/// The folders whose `.rs` files make up the program.
pub const SOURCE_DIRS: [&str; 2] = ["src", "merge-queue/src"];

pub fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

/// Every `.rs` file under `src/` and `merge-queue/src/`, in path order.
pub fn load_sources() -> Vec<Source> {
    let root = repo_root();
    let mut out = Vec::new();
    for dir in SOURCE_DIRS {
        walk(&root.join(dir), dir, &mut out);
    }
    out.sort_by(|a, b| a.path.cmp(&b.path));
    assert!(!out.is_empty(), "no .rs file under {} (is the test run from the repository?)", root.display());
    out
}

fn walk(dir: &Path, rel: &str, out: &mut Vec<Source>) {
    let Ok(entries) = fs::read_dir(dir) else { return };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        let path = entry.path();
        let rel_path = format!("{rel}/{name}");
        if path.is_dir() {
            walk(&path, &rel_path, out);
        } else if name.ends_with(".rs") {
            let text = fs::read_to_string(&path).unwrap_or_else(|e| panic!("cannot read {rel_path}: {e}"));
            out.push(Source { path: rel_path, text });
        }
    }
}

/// A text file of the repository, by its path from the root.
pub fn read_repo_file(rel: &str) -> String {
    fs::read_to_string(repo_root().join(rel)).unwrap_or_else(|e| panic!("cannot read {rel}: {e}"))
}

/// The entries of a baseline file: every line that is not blank and does not start with `#`.
pub fn baseline_lines(text: &str) -> Vec<Line> {
    text.lines()
        .enumerate()
        .map(|(i, l)| Line { no: i + 1, text: l.trim().to_string() })
        .filter(|l| !l.text.is_empty() && !l.text.starts_with('#'))
        .collect()
}

pub fn read_baseline(rel: &str) -> Vec<Line> {
    baseline_lines(&read_repo_file(rel))
}
