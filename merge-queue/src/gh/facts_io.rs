//! What a commit message template says about a pull request (`crate::message`), read only when a
//! template names it: the default title needs no call at all, and the title, description and
//! author come with the shared reader's facts (`Reader::listed`).
use super::*;
use crate::message::{self, Facts, Needs};

impl Reader {
    fn array(&mut self, what: &str, path: Path) -> Result<Vec<Value>, String> {
        let fix = "take the label off the pull request, or write a commit message template that does not name it";
        all_pages(what, fix, |n| Ok(self.get(&path.clone().query_num("per_page", 100).query_num("page", u64::from(n)))?.as_array().cloned().unwrap_or_default()))
    }

    /// The facts of one pull request of a batch, as far as `need` asks for them. The answers are
    /// asked with ETags, so reading them again for the same pull request costs no rate limit.
    pub(super) fn message_facts(&mut self, p: &Pr, need: Needs, batch: &[u64]) -> Result<Facts, String> {
        let repo = self.names.repo.clone();
        let mut f = Facts { number: p.number, base: self.names.base.clone(), batch: batch.to_vec(), ..Facts::default() };
        if need.pull {
            // The pass's listing, or what GitHub said about it a moment ago (`fresh`); asked by
            // number only when this process has read neither (a build resumed before any listing).
            if self.listed(p.number).is_none() {
                self.fresh(&[p.number])?;
            }
            let l = self.listed(p.number).ok_or_else(|| format!("GitHub does not know #{}, so its title and author are not known", p.number))?;
            (f.title, f.body, f.author) = (l.title.clone(), l.body.clone(), l.author.clone());
        }
        if need.commits {
            let commits = self.array("commits of a pull request", Path::repo(&repo).then("/pulls").num(p.number).then("/commits"))?;
            f.co_authors = message::co_authors_from(&commits, &f.author);
        }
        if need.reviews {
            let reviews = self.array("reviews of a pull request", Path::repo(&repo).then("/pulls").num(p.number).then("/reviews"))?;
            f.approved_by = message::approvers_from(&reviews);
        }
        // Who the queue is (`who`: `/user`, else what its own comment said). An App's token that
        // has said neither: the trailer is left out.
        if need.actor {
            if let Some(me) = self.who() {
                f.merged_by = message::noreply(&me.login, me.id);
            }
        }
        Ok(f)
    }
}
