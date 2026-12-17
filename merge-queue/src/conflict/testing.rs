//! An in-memory repository for the tests of the merge: every commit is its list of files, a tree
//! is stored as a commit too.
use super::tree::{Change, Entry, Files, Objects};
use std::collections::HashMap;

/// A repository in memory: every commit is its list of files; a tree is stored as a commit too.
#[derive(Default)]
pub struct Mem {
    pub files: HashMap<String, Files>,
    pub parents: HashMap<String, Vec<String>>,
    pub blobs: HashMap<String, Vec<u8>>,
    pub next: u32,
    pub trees_made: u32,
    /// Blobs the merge downloaded.
    pub blob_reads: u32,
    pub commits_made: u32,
    /// The message of each commit made.
    pub messages: Vec<String>,
}

impl Mem {
    pub fn blob(&mut self, text: &[u8]) -> String {
        let id = format!("blob-{}", String::from_utf8_lossy(text).replace('\n', "|"));
        self.blobs.insert(id.clone(), text.to_vec());
        id
    }
    /// A commit with these files, `(path, mode, text)`, on top of `parents`.
    pub fn commit_of(&mut self, id: &str, parents: &[&str], files: &[(&str, &str, &str)]) {
        let mut f = Files::new();
        for (p, mode, text) in files {
            let sha = self.blob(text.as_bytes());
            f.insert(p.to_string(), Entry { mode: mode.to_string(), sha, size: text.len() as u64 });
        }
        self.files.insert(id.to_string(), f);
        self.parents.insert(id.to_string(), parents.iter().map(|p| p.to_string()).collect());
    }
    pub fn text(&self, commit: &str, path: &str) -> Option<String> {
        Some(String::from_utf8(self.blobs[&self.files[commit].get(path)?.sha].clone()).unwrap())
    }
    pub fn ancestors(&self, c: &str) -> Vec<String> {
        let mut out = vec![c.to_string()];
        let mut i = 0;
        while i < out.len() {
            for p in self.parents.get(&out[i]).cloned().unwrap_or_default() {
                if !out.contains(&p) {
                    out.push(p);
                }
            }
            i += 1;
        }
        out
    }
}

impl Objects for Mem {
    fn merge_base(&mut self, a: &str, b: &str) -> Result<String, String> {
        let of_a = self.ancestors(a);
        self.ancestors(b).into_iter().find(|x| of_a.contains(x)).ok_or_else(|| "no common ancestor".to_string())
    }
    fn files(&mut self, commit: &str) -> Result<Files, String> {
        self.files.get(commit).cloned().ok_or_else(|| format!("no commit {commit}"))
    }
    fn blob(&mut self, sha: &str) -> Result<Vec<u8>, String> {
        self.blob_reads += 1;
        self.blobs.get(sha).cloned().ok_or_else(|| format!("no blob {sha}"))
    }
    fn tree(&mut self, on: &str, changes: &[Change]) -> Result<String, String> {
        let mut f = self.files[on].clone();
        for c in changes {
            match c {
                Change::Blob { path, mode, sha } => {
                    let size = self.blobs.get(sha).map_or(0, |b| b.len() as u64);
                    f.insert(path.clone(), Entry { mode: mode.clone(), sha: sha.clone(), size });
                }
                Change::Text { path, mode, text } => {
                    let sha = self.blob(text.as_bytes());
                    f.insert(path.clone(), Entry { mode: mode.clone(), sha, size: text.len() as u64 });
                }
                Change::Delete { path } => {
                    f.remove(path);
                }
            }
        }
        self.next += 1;
        self.trees_made += 1;
        let id = format!("tree{}", self.next);
        self.files.insert(id.clone(), f);
        Ok(id)
    }
    fn commit(&mut self, tree: &str, parents: &[String], message: &str) -> Result<String, String> {
        self.messages.push(message.to_string());
        self.next += 1;
        self.commits_made += 1;
        let id = format!("merge{}", self.next);
        self.files.insert(id.clone(), self.files[tree].clone());
        self.parents.insert(id.clone(), parents.to_vec());
        Ok(id)
    }
}
