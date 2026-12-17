//! `[queue] requeue_checkbox`: the comment of a pull request taken out ends with a box; a person
//! who ticks it gets the queue's label put back at the next pass. Reading a comment that did not
//! change costs no rate limit (it is asked with its ETag).
use super::Io;
use crate::gh::wire::Path;
use crate::surface::progress::{self, Step};
use crate::surface::{Memory, Sink};

impl Io {
    /// Put `label` back on every pull request recently taken out whose box is ticked, and write
    /// `requeued` into its history so the box is not acted on twice. Returns those numbers and
    /// what could not be read or written.
    pub fn requeue_ticked(&mut self, mem: &mut Memory, label: &str, ready: &[u64], now: u64, telling: &mut crate::core::Round) -> (Vec<u64>, Vec<String>) {
        let (mut done, mut errs) = (Vec::new(), Vec::new());
        for (n, id) in progress::requeue_candidates(mem, ready, now) {
            let path = Path::repo(&self.w.0.names.repo).then("/issues/comments").num(id);
            let ticked = match self.w.0.get(&path) {
                Ok(c) => progress::requeue_ticked(c["body"].as_str().unwrap_or("")),
                Err(e) => {
                    errs.push(e);
                    continue;
                }
            };
            if !ticked || !telling.charge(n) {
                continue;
            }
            match self.labels(n, &[label.to_string()], &[]) {
                Ok(()) => {
                    mem.so_far.entry(n).or_default().push(Step { state: progress::REQUEUED.into(), since: now });
                    done.push(n);
                }
                Err(e) => errs.push(e),
            }
        }
        (done, errs)
    }
}
