//! The kept comment of a pull request: found again by its marker when its id was lost (the queue's own comment
//! only, `who`), edited, or written. Who the queue is comes from `Reader::who` and from the answer to the comment
//! it writes (`Reader::learn`), so a token that cannot ask `GET /user` still finds its own comment.
use super::RepoHandle;
use crate::conflict::report::{CHECK_NAME, KEPT_MARK};
use crate::gh::wire::{find_marked, Path};
use crate::who::Found;
use serde_json::json;

impl RepoHandle<'_> {
    /// The kept comment of a pull request, found by its marker when its id was lost: the queue's own
    /// comment only, never one by somebody else that carries the same words.
    pub(super) fn find_kept(&mut self, pr: u64) -> Result<Found, String> {
        let (repo, me) = (self.repo(), self.w.0.who());
        let r = std::cell::RefCell::new(&mut self.w.0);
        let page = |page: u32| r.borrow_mut().get(&Path::repo(&repo).then("/issues").num(pr).then("/comments").query("per_page", "100").query_num("page", u64::from(page)));
        find_marked(pr, me.as_ref(), KEPT_MARK, page, || r.borrow_mut().status_author(pr, &[CHECK_NAME, crate::surface::CHECK_NAME, crate::gh::STATUS_CONTEXT]))
    }

    /// Edit comment `id`: true when it is edited; false when it is gone, or the token may not edit it (a comment of
    /// another account: the one the queue used to write as). GitHub asking to wait is an error, tried again later.
    pub(super) fn edit(&mut self, pr: u64, id: u64, body: &str) -> Result<bool, String> {
        let repo = self.repo();
        let (s, v, limited) = self.w.send_heard("PATCH", &Path::repo(&repo).then("/issues/comments").num(id), Some(json!({"body": body})))?;
        match s {
            200 => Ok(true),
            404 => Ok(false),
            403 if !limited => Ok(false),
            _ => Err(format!("edit the comment on #{pr}: {s} {}", v["message"])),
        }
    }

    pub(super) fn write(&mut self, pr: u64, body: &str) -> Result<u64, String> {
        let repo = self.repo();
        let (s, v) = self.w.send("POST", &Path::repo(&repo).then("/issues").num(pr).then("/comments"), Some(json!({"body": body})))?;
        match (s, v["id"].as_u64()) {
            (201, Some(id)) => {
                // Who wrote it says who the queue is, whatever token it has.
                self.w.0.learn(&v);
                Ok(id)
            }
            _ => Err(format!("comment on #{pr}: {s} {}", v["message"])),
        }
    }
}
