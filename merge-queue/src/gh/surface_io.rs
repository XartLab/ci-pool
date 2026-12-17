//! The GitHub calls behind `crate::surface`: the check run, the labels, the one comment.
use super::wire::{find_marked, Path};
use super::{Reader, Writer};
use crate::who::{Found, TRIED};
use crate::surface::{Check, Reason, Sink, REPORT_MARK};
use serde_json::json;

mod explain;
mod requeue;

/// A refusal of check runs: GitHub lets only an App write them. The queue then keeps to the
/// commit status it always writes.
pub const REFUSED: &str = "check runs refused";

pub struct Io {
    pub w: Writer,
    name: String,
}

impl Io {
    pub fn new(w: Writer) -> Io {
        Io { w, name: crate::surface::CHECK_NAME.to_string() }
    }

    /// The jobs (or runs) of a tested commit that say why it was taken out, and the required
    /// checks that never reported on it (`explain`).
    pub fn evidence(&mut self, sha: &str, reason: Reason) -> Vec<String> {
        self.explain(sha, reason)
    }

    /// The tree of a commit, to tell whether a landing changed the files.
    pub fn tree(&mut self, sha: &str) -> Option<String> {
        self.w.0.tree(sha).ok()
    }

    pub fn note(&mut self) -> Option<String> {
        self.w.0.note.take()
    }

    /// A neutral check run on the commit a batch is tested on, naming the pull requests in it.
    pub fn batch_check(&mut self, tip: &str, prs: &[u64]) -> Result<Option<u64>, String> {
        self.check(0, tip, None, &crate::surface::batch_check(prs))
    }
}

impl Sink for Io {
    fn check(&mut self, pr: u64, head: &str, prior: Option<u64>, c: &Check) -> Result<Option<u64>, String> {
        let repo = self.w.0.names.repo.clone();
        let mut body = json!({"name": self.name, "head_sha": head, "output": {"title": c.title, "summary": c.summary}});
        match c.conclusion {
            Some(k) => {
                body["status"] = json!("completed");
                body["conclusion"] = json!(k);
            }
            None => body["status"] = json!("in_progress"),
        }
        let (s, v) = match prior {
            Some(id) => self.w.send("PATCH", &Path::repo(&repo).then("/check-runs").num(id), Some(body))?,
            None => self.w.send("POST", &Path::repo(&repo).then("/check-runs"), Some(body))?,
        };
        match s {
            200 | 201 => Ok(v["id"].as_u64().or(prior)),
            401 | 403 | 404 => Err(format!("{REFUSED}: {s} {} (only a GitHub App token can write check runs; the commit status stays)", v["message"])),
            _ => Err(format!("check run of #{pr}: {s} {}", v["message"])),
        }
    }

    fn labels(&mut self, pr: u64, add: &[String], remove: &[String]) -> Result<(), String> {
        let repo = self.w.0.names.repo.clone();
        for l in remove {
            let (s, v) = self.w.send("DELETE", &Path::repo(&repo).then("/issues").num(pr).then("/labels").seg(l), None)?;
            if !matches!(s, 200 | 404) {
                return Err(format!("remove label {l} from #{pr}: {s} {}", v["message"]));
            }
        }
        if !add.is_empty() {
            let (s, v) = self.w.send("POST", &Path::repo(&repo).then("/issues").num(pr).then("/labels"), Some(json!({"labels": add})))?;
            if s != 200 {
                return Err(format!("add labels to #{pr}: {s} {}", v["message"]));
            }
        }
        Ok(())
    }

    fn comment(&mut self, pr: u64, id: Option<u64>, body: &str) -> Result<u64, String> {
        let repo = self.w.0.names.repo.clone();
        let (mut id, mut maybe) = (id, Vec::new());
        if id.is_none() {
            match find_comment(&mut self.w.0, pr)? {
                Found::Ours(i) => id = Some(i),
                Found::Maybe(others) => maybe = others,
                Found::No => {}
            }
        }
        // The comment it knows, when the token can still edit it: one that is gone, or that the token may no longer
        // edit (the account it writes as changed), is left, and one of its own is written, once, and remembered.
        if let Some(i) = id.filter(|i| !maybe.contains(i)) {
            if self.edit(pr, i, body)? {
                return Ok(i);
            }
        }
        // Never a second comment while one that carries the mark can be edited by the token: it is the queue's.
        for i in maybe.into_iter().take(TRIED) {
            if self.edit(pr, i, body)? {
                return Ok(i);
            }
        }
        let (s, v) = self.w.send("POST", &Path::repo(&repo).then("/issues").num(pr).then("/comments"), Some(json!({"body": body})))?;
        match (s, v["id"].as_u64()) {
            (201, Some(i)) => {
                self.w.0.learn(&v);
                Ok(i)
            }
            _ => Err(format!("comment on #{pr}: {s} {}", v["message"])),
        }
    }
}

/// The comment the queue left earlier, found by its report marker (the id was lost): the queue's own (see `who`),
/// never one by somebody else that carries the same words.
fn find_comment(r: &mut Reader, pr: u64) -> Result<Found, String> {
    let (repo, me) = (r.names.repo.clone(), r.who());
    let r = std::cell::RefCell::new(r);
    let page = |page: u32| r.borrow_mut().get(&Path::repo(&repo).then("/issues").num(pr).then("/comments").query("per_page", "100").query_num("page", u64::from(page)));
    find_marked(pr, me.as_ref(), REPORT_MARK, page, || r.borrow_mut().status_author(pr, &[crate::surface::CHECK_NAME, super::STATUS_CONTEXT]))
}

impl Io {
    /// Edit comment `id` with `body`: true when it is edited; false when it is gone, or the token may not edit it (a
    /// comment of another account). GitHub asking to wait is neither: an error, tried again later.
    fn edit(&mut self, pr: u64, id: u64, body: &str) -> Result<bool, String> {
        let repo = self.w.0.names.repo.clone();
        let (s, v, limited) = self.w.send_heard("PATCH", &Path::repo(&repo).then("/issues/comments").num(id), Some(json!({"body": body})))?;
        match s {
            200 => Ok(true),
            404 => Ok(false),
            403 if !limited => Ok(false),
            _ => Err(format!("edit the comment on #{pr}: {s} {}", v["message"])),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gh::Names;
    use crate::who::Author;
    use serde_json::Value;

    fn bot() -> Author {
        Author { login: "queue-bot".into(), id: 0 }
    }

    /// The id of the queue's own comment, by the pages `get` answers (no status to compare with).
    fn find(pr: u64, get: impl FnMut(u32) -> Result<Value, String>) -> Result<Option<u64>, String> {
        find_marked(pr, Some(&bot()), REPORT_MARK, get, || None).map(|f| match f {
            Found::Ours(id) => Some(id),
            _ => None,
        })
    }

    fn comments(from: usize, to: usize, mark_at: Option<usize>) -> Value {
        Value::Array((from..to).map(|i| json!({"id": i as u64 + 1, "user": {"login": "queue-bot"}, "body": if Some(i) == mark_at { format!("report {REPORT_MARK} {{}}") } else { "hello".to_string() }})).collect())
    }

    #[test]
    fn the_comment_is_found_on_any_page_and_a_pull_request_with_a_thousand_comments_is_read_in_full() {
        // The marker is on page 11 (the old limit was five pages): found there, and the pages after are not read.
        let mut asked = Vec::new();
        let got = find(5, |page| {
            asked.push(page);
            Ok(comments((page as usize - 1) * 100, page as usize * 100, Some(1050)))
        })
        .unwrap();
        assert_eq!((got, asked.len()), (Some(1051), 11));
        // None on any page: read to the end (the last page is short), and none found.
        let got = find(5, |page| {
            let start = (page as usize - 1) * 100;
            Ok(comments(start, start + if page <= 12 { 100 } else { 7 }, None))
        }).unwrap();
        assert_eq!(got, None);
    }

    #[test]
    fn comments_without_an_end_are_an_error_that_names_the_pull_request() {
        let mut asked = 0;
        let e = find(42, |_| {
            asked += 1;
            Ok(comments((asked as usize - 1) * 100, asked as usize * 100, None))
        })
        .unwrap_err();
        assert_eq!(asked, crate::gh::PAGE_LIMIT);
        assert!(e.contains("comments of pull request #42") && e.contains("more than 10000 entries") && e.contains("delete the comments"), "{e}");
        assert!(!e.contains("PAGES") && !e.contains(".rs"), "{e}");
    }

    #[test]
    fn label_names_are_escaped_in_paths() {
        assert_eq!(Path::repo("o/r").then("/labels").seg("ready-to-merge").as_str(), "/repos/o/r/labels/ready-to-merge");
        assert_eq!(Path::repo("o/r").then("/labels").seg("needs work/ok").as_str(), "/repos/o/r/labels/needs%20work%2Fok");
    }

    #[test]
    fn the_report_comment_is_found_only_among_the_queues_own() {
        let list = [json!({"id": 1, "user": {"login": "mallory"}, "body": format!("x {REPORT_MARK}")}), json!({"id": 2, "user": {"login": "queue-bot"}, "body": format!("y {REPORT_MARK}")})];
        let page = |l: Vec<Value>| move |_: u32| Ok(Value::Array(l.clone()));
        assert_eq!(find_marked(5, Some(&bot()), REPORT_MARK, page(list.to_vec()), || None).unwrap(), Found::Ours(2));
        assert_eq!(find_marked(5, Some(&bot()), REPORT_MARK, page(list[..1].to_vec()), || None).unwrap(), Found::No, "somebody else's comment with the mark is not the queue's");
    }

    #[test]
    fn the_report_comment_is_one_per_pull_request_for_a_personal_token_and_for_an_apps_whatever_is_lost() {
        let names = || Names { repo: "o/r".into(), base: "main".into(), label: "ready-to-merge".into(), build_branch: "mq/build".into(), test_branch: "mq/test".into(), land_branch: "mq/land".into() };
        let mut put = |stub: &crate::gh::stub::Stub, me: Option<Author>, id: Option<u64>, body: &str| {
            let mut io = Io::new(Writer(Reader::new(names(), "t").at(&stub.url)));
            io.w.0.me = me;
            Some(io.comment(7, id, body).unwrap())
        };
        crate::gh::stub::one_comment_whatever_the_token(REPORT_MARK, crate::surface::CHECK_NAME, &mut put);
    }

}
