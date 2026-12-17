//! Who the queue is, and whose comment is its own. The queue leaves one comment on a pull request and finds it again
//! by a marker in its text (the id is remembered, and lost when the memory is). A comment by somebody
//! else that carries the same words is not the queue's, and a second comment of the queue's own is a
//! duplicate that every pass after it would make again.
//!
//! Who the queue is does not come from `GET /user` alone: the token of a GitHub App's installation has
//! no such account (403), and the answer to the queue's own first comment says who wrote it, whatever
//! token it was. So the account is known from, in turn: `/user` when it answers; what was kept of the
//! first comment this queue wrote (`Memory`); and, when neither is known, the comment itself: a bot's
//! comment that carries the mark is the queue's, and that of a user is when it is the author of the
//! queue's own status on the pull request's head.

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// An account: what a comment's `user` and a status's `creator` say.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Author {
    pub login: String,
    #[serde(default)]
    pub id: u64,
}

impl Author {
    /// The account in a `user` (or `creator`) object; none when it names nobody.
    pub fn of(user: &Value) -> Option<Author> {
        let login = user["login"].as_str().filter(|l| !l.is_empty())?;
        Some(Author { login: login.to_string(), id: user["id"].as_u64().unwrap_or(0) })
    }

    /// The account as the memories keep it, `(login, id)`: they are parts that must not use this module.
    pub fn pair(&self) -> (String, u64) {
        (self.login.clone(), self.id)
    }

    pub fn from_pair((login, id): &(String, u64)) -> Author {
        Author { login: login.clone(), id: *id }
    }

    /// Whether `user` is this account: by id when both have one (a login can be renamed), else by login.
    pub fn is(&self, user: &Value) -> bool {
        match (self.id, user["id"].as_u64()) {
            (a, Some(b)) if a != 0 => a == b,
            _ => user["login"].as_str().is_some_and(|l| l.eq_ignore_ascii_case(&self.login)),
        }
    }
}

/// What a read of the comments found.
#[derive(Debug, PartialEq, Eq)]
pub enum Found {
    /// The queue's own comment: by the account it writes as, or by the author of its own status.
    Ours(u64),
    /// Comments that carry the mark and may be the queue's: it does not know who it is, and they are a bot's
    /// (first) or a user's that the status does not tie to it. Before a second comment is written, an edit is
    /// tried on each (GitHub answers 403 for one the token may not edit, and that one is left alone). With the
    /// account known, a comment by another account is somebody else's and is not here.
    Maybe(Vec<u64>),
    /// No comment carries the mark.
    No,
}

/// The first comment of `list` that is the queue's own, else (the account being unknown) the ones that
/// carry `mark` and are not provably somebody else's. `me`: the account the queue writes as, when known.
/// `creator`: the author of the queue's own status on the pull request's head, asked at most once, and
/// only when the comments are a user's alone (a bot's is tried for an edit without it).
pub fn find_own(list: &[Value], me: Option<&Author>, mark: &str, creator: &mut dyn FnMut() -> Option<Author>) -> Found {
    let (mut bots, mut users) = (Vec::new(), Vec::new());
    for c in list.iter().filter(|c| c["body"].as_str().is_some_and(|b| b.contains(mark))) {
        let Some(id) = c["id"].as_u64() else { continue };
        match me {
            Some(me) if me.is(&c["user"]) => return Found::Ours(id),
            // Provably another account's: the one the queue used to write as, or somebody who quotes the mark.
            Some(_) => {}
            None if c["user"]["type"].as_str() == Some("Bot") => bots.push(id),
            None => users.push((id, &c["user"])),
        }
    }
    if bots.is_empty()
        && !users.is_empty()
        && let Some(a) = creator()
        && let Some((id, _)) = users.iter().find(|(_, u)| a.is(u))
    {
        return Found::Ours(*id);
    }
    bots.extend(users.into_iter().map(|(id, _)| id));
    if bots.is_empty() {
        Found::No
    } else {
        bots.truncate(TRIED);
        Found::Maybe(bots)
    }
}

/// How many comments with the mark that are not shown to be the queue's own are tried for an edit before it
/// writes one of its own.
pub const TRIED: usize = 3;

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const MARK: &str = "<!-- ci-pool:report -->";

    fn comment(id: u64, login: &str, user_id: u64, kind: &str, marked: bool) -> Value {
        json!({"id": id, "user": {"login": login, "id": user_id, "type": kind}, "body": if marked { format!("report {MARK}") } else { "hello".to_string() }})
    }

    fn none() -> Option<Author> {
        panic!("the status was asked for and nothing needed it")
    }

    #[test]
    fn with_the_account_known_only_its_own_comment_counts_by_id_and_a_renamed_login_is_still_the_same() {
        let me = Author { login: "queue-bot".into(), id: 7 };
        let list = [comment(1, "someone", 9, "User", true), comment(2, "queue-bot", 7, "User", false), comment(3, "queue-renamed", 7, "User", true)];
        assert_eq!(find_own(&list, Some(&me), MARK, &mut none), Found::Ours(3), "the same id under another name is the same account");
        assert_eq!(find_own(&list[..2], Some(&me), MARK, &mut none), Found::No, "somebody else's comment with the mark is not the queue's, and is not edited to make it so");
        assert_eq!(find_own(&list[1..2], Some(&me), MARK, &mut none), Found::No, "its own comment without the mark is not the report");
        let by_login = Author { login: "Queue-Bot".into(), id: 0 };
        assert_eq!(find_own(&[comment(4, "queue-bot", 7, "User", true)], Some(&by_login), MARK, &mut none), Found::Ours(4), "no id kept: the login, in any case");
    }

    #[test]
    fn with_the_account_unknown_a_bots_comment_is_tried_first_and_a_users_is_the_queues_only_when_the_status_says_so() {
        let list = [comment(1, "alice", 9, "User", true), comment(2, "ci-pool[bot]", 77, "Bot", true)];
        assert_eq!(find_own(&list, None, MARK, &mut none), Found::Maybe(vec![2, 1]), "an App's token has no account to ask for: a bot's comment is tried first, and the status is not asked for");
        let users = [comment(1, "alice", 9, "User", true), comment(5, "bob", 10, "User", true)];
        let mut asked = 0;
        let mut creator = || {
            asked += 1;
            Some(Author { login: "bob".into(), id: 10 })
        };
        assert_eq!(find_own(&users, None, MARK, &mut creator), Found::Ours(5), "the author of the queue's own status is the queue");
        assert_eq!(asked, 1, "asked once for the whole list");
        assert_eq!(find_own(&users, None, MARK, &mut || None), Found::Maybe(vec![1, 5]), "nobody to compare with: not shown to be the queue's, and a second comment waits for the edits to be refused");
        let many: Vec<Value> = (1..=10).map(|i| comment(i, "alice", 9, "User", true)).collect();
        assert_eq!(find_own(&many, None, MARK, &mut || None), Found::Maybe(vec![1, 2, 3]), "only a few are tried");
        assert_eq!(find_own(&[comment(1, "alice", 9, "User", false)], None, MARK, &mut none), Found::No);
    }

    #[test]
    fn an_account_is_read_from_a_user_object_and_kept_as_it_is_written() {
        assert_eq!(Author::of(&json!({"login": "a", "id": 3, "type": "Bot"})), Some(Author { login: "a".into(), id: 3 }));
        assert_eq!(Author::of(&json!({"login": ""})), None);
        assert_eq!(Author::of(&Value::Null), None);
        let a = Author { login: "a".into(), id: 3 };
        assert_eq!(serde_json::from_str::<Author>(&serde_json::to_string(&a).unwrap()).unwrap(), a);
        assert_eq!(serde_json::from_str::<Author>(r#"{"login": "old"}"#).unwrap(), Author { login: "old".into(), id: 0 }, "a record without an id still reads");
    }
}
