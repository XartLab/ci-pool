//! A command as a value, and the one place that judges it. A comment is a command only if it
//! was never edited after it was made (`created_at` equals `updated_at`), was written by a person
//! (the queue's own account is skipped before this; any other bot is refused), and its author
//! may give it at the moment it is obeyed. A command that acts on the head of a pull request is
//! bound to the head the pull request had when the comment was seen. The same function judges a
//! command when it is first read and again when a deferred one is run, with what is read then.
use crate::commands::{allowed, Restrict, Who};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refusal {
    /// A bot other than the queue's own: no answer.
    Bot,
    /// The comment was changed after it was made.
    Edited,
    /// The author may not give it (the reason is the reply).
    Denied(String),
    /// The pull request has another head than the one the command was given on.
    HeadMoved,
}

impl Refusal {
    /// What the author is told; none for a bot.
    pub fn reply(&self) -> Option<String> {
        match self {
            Refusal::Bot => None,
            Refusal::Edited => Some("an edited comment is not a command: the queue obeys a comment only as it was first written. Comment again.".into()),
            Refusal::Denied(why) => Some(why.clone()),
            Refusal::HeadMoved => Some("the pull request changed after this command was given, and it is not run on a head nobody asked for. Comment again.".into()),
        }
    }
}

/// What is known about a command at the moment it is judged.
pub struct Basis<'a> {
    pub name: &'a str,
    /// The comment's author is of type `Bot`.
    pub bot: bool,
    pub created: &'a str,
    pub updated: &'a str,
    /// The head the pull request had when the command was seen.
    pub head_then: &'a str,
    /// The head now, for a command that is run later (`None`: it was just seen).
    pub head_now: Option<&'a str>,
    /// An earlier try of this command may have pushed to the branch (an answer was lost): the head
    /// is then no longer the one it was given on, by its own doing.
    pub own_push: bool,
}

/// The commands that act on the head of the pull request: they do not run on another one.
pub fn head_bound(name: &str) -> bool {
    matches!(name, "queue" | "requeue" | "update" | "rebase" | "squash" | "copy")
}

/// Whether the comment is what it was when it was made.
pub fn unedited(created: &str, updated: &str) -> bool {
    !created.is_empty() && created == updated
}

pub fn judge(b: &Basis, who: &Who, r: &Restrict) -> Result<(), Refusal> {
    if b.bot {
        return Err(Refusal::Bot);
    }
    allowed(b.name, who, r).map_err(Refusal::Denied)?;
    if !unedited(b.created, b.updated) {
        return Err(Refusal::Edited);
    }
    if head_bound(b.name) && !b.own_push && b.head_now.is_some_and(|now| now != b.head_then || b.head_then.is_empty()) {
        return Err(Refusal::HeadMoved);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::Perm;

    fn restrict() -> Restrict {
        Restrict { min: "write".into(), per: Default::default(), fork_author: vec!["update".into()] }
    }
    fn who(perm: Perm, fork_author: bool) -> Who {
        Who { login: "a".into(), perm, fork_author }
    }
    fn basis<'a>(name: &'a str, created: &'a str, updated: &'a str, then: &'a str, now: Option<&'a str>) -> Basis<'a> {
        Basis { name, bot: false, created, updated, head_then: then, head_now: now, own_push: false }
    }

    #[test]
    fn an_edit_a_bot_or_a_lost_permission_refuses_in_that_order_of_who_is_told() {
        let r = restrict();
        let t = "2026-01-01T00:00:00Z";
        assert_eq!(judge(&basis("queue", t, t, "h", None), &who(Perm::Write, false), &r), Ok(()));
        assert_eq!(judge(&basis("queue", t, "2026-01-01T00:00:01Z", "h", None), &who(Perm::Write, false), &r), Err(Refusal::Edited));
        assert_eq!(judge(&basis("queue", "", "", "h", None), &who(Perm::Write, false), &r), Err(Refusal::Edited), "no creation time: not trusted");
        assert!(matches!(judge(&basis("queue", t, "2026-01-01T00:00:01Z", "h", None), &who(Perm::Read, false), &r), Err(Refusal::Denied(_))), "who may not is told nothing about edits");
        let bot = Basis { bot: true, ..basis("queue", t, t, "h", None) };
        assert_eq!(judge(&bot, &who(Perm::Admin, false), &r), Err(Refusal::Bot));
        assert_eq!(Refusal::Bot.reply(), None);
    }

    #[test]
    fn a_fork_author_has_only_the_listed_commands_even_with_write_access() {
        let r = restrict();
        let t = "2026-01-01T00:00:00Z";
        assert!(matches!(judge(&basis("queue", t, t, "h", None), &who(Perm::Admin, true), &r), Err(Refusal::Denied(_))));
        assert_eq!(judge(&basis("update", t, t, "h", None), &who(Perm::Read, true), &r), Ok(()));
        assert_eq!(judge(&basis("queue", t, t, "h", None), &who(Perm::Admin, false), &r), Ok(()));
    }

    #[test]
    fn a_command_that_acts_on_the_head_runs_only_on_the_head_it_was_given_on() {
        let r = restrict();
        let t = "2026-01-01T00:00:00Z";
        let w = who(Perm::Write, false);
        assert_eq!(judge(&basis("queue", t, t, "a", Some("a")), &w, &r), Ok(()));
        assert_eq!(judge(&basis("queue", t, t, "a", Some("b")), &w, &r), Err(Refusal::HeadMoved));
        assert_eq!(judge(&basis("queue", t, t, "", Some("")), &w, &r), Err(Refusal::HeadMoved), "a command with no recorded head is not run later");
        let own = Basis { own_push: true, ..basis("update", t, t, "a", Some("b")) };
        assert_eq!(judge(&own, &w, &r), Ok(()), "a retry after its own push");
        assert_eq!(judge(&basis("dequeue", t, t, "a", Some("b")), &w, &r), Ok(()), "a stop is not tied to a head");
        assert_eq!(judge(&basis("backport", t, t, "a", Some("b")), &w, &r), Ok(()), "a backport is of whatever merges");
    }
}
