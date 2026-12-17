//! What went wrong with a request or an action, as a value: the kind says what to do about it, and
//! the words are only for people. No code decides by looking into the words (a test in
//! `tests/layering` fails on `starts_with("failed")` and its kin outside tests).
use std::fmt;

/// Where a failure comes from, as the place that made it knows it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// The write budget of the minute, the hour or a half of it is used up: nothing was sent.
    Budget,
    /// GitHub asked to be asked less often (or the queue is waiting out such a request): nothing
    /// was sent, or the answer was a refusal to serve; for this many seconds more.
    RateLimited(u64),
    /// GitHub answered and refused (4xx): nothing was done, and sending it again changes nothing.
    Refused(u16),
    /// GitHub failed (5xx): the request may or may not have been done.
    Server(u16),
    /// No answer at all: the request may or may not have been done.
    Network,
    /// The account of the token is not known, so an answer cannot be told from somebody else's
    /// and is not written: it waits until the login has been read once (or `bot_name` is set).
    Identity,
    /// A dry run: nothing is ever sent.
    Dry,
    /// A choice of the queue's own: the action looked and did nothing, and says why.
    Declined,
    /// Anything else (a malformed answer, a limit of the queue itself).
    Other,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Fail {
    pub kind: Kind,
    pub msg: String,
}

impl Fail {
    pub fn new(kind: Kind, msg: impl Into<String>) -> Fail {
        Fail { kind, msg: msg.into() }
    }

    pub fn other(msg: impl Into<String>) -> Fail {
        Fail::new(Kind::Other, msg)
    }

    pub fn declined(msg: impl Into<String>) -> Fail {
        Fail::new(Kind::Declined, msg)
    }

    /// The kind of failure an answer with this status is.
    pub fn of_status(status: u16, msg: impl Into<String>) -> Fail {
        let kind = match status {
            429 => Kind::RateLimited(60),
            // A request that timed out may have been done.
            408 => Kind::Server(408),
            400..=499 => Kind::Refused(status),
            500..=599 => Kind::Server(status),
            _ => Kind::Other,
        };
        Fail::new(kind, msg)
    }

    /// The thing asked for is not there.
    pub fn not_found(&self) -> bool {
        self.kind == Kind::Refused(404)
    }

    /// Surely nothing was done: a limit or a budget stopped it, GitHub refused it, or it was not sent.
    /// A 5xx or no answer at all may have been done.
    pub fn nothing_sent(&self) -> bool {
        matches!(self.kind, Kind::Budget | Kind::RateLimited(_) | Kind::Identity | Kind::Dry | Kind::Declined | Kind::Refused(_))
    }

    /// Stopped by a limit (the write budget or GitHub's): nothing is consumed, no try counted.
    pub fn is_later(&self) -> bool {
        matches!(self.kind, Kind::Budget | Kind::RateLimited(_) | Kind::Identity)
    }
}

impl fmt::Display for Fail {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.msg)
    }
}

impl From<String> for Fail {
    fn from(msg: String) -> Fail {
        Fail::other(msg)
    }
}

impl From<&str> for Fail {
    fn from(msg: &str) -> Fail {
        Fail::other(msg)
    }
}

/// What an action came to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Act {
    /// It did what it was asked (or found it already done); what it did, for a person to read.
    Done(String),
    /// It looked and did nothing, and a person should read why (nothing to do, refused by its own rules).
    Noted(String),
    /// A limit stopped it before it consumed anything: it stays owed, no try is counted.
    Later(Fail),
    /// It did not happen, and why. Whether it is tried again follows from the kind.
    Failed(Fail),
}

impl Act {
    pub fn of(r: Result<String, Fail>) -> Act {
        match r {
            Ok(t) => Act::Done(t),
            Err(f) if f.kind == Kind::Declined => Act::Noted(f.msg),
            Err(f) if f.is_later() => Act::Later(f),
            Err(f) => Act::Failed(f),
        }
    }

    /// Whether it went through: it did what was asked, or looked and found nothing to do.
    pub fn went(&self) -> bool {
        matches!(self, Act::Done(_) | Act::Noted(_))
    }

    /// Whether a person should read the result: it is more than "done".
    pub fn to_read(&self) -> bool {
        !matches!(self, Act::Done(_))
    }

    /// Went or not, and the words: for logs and tests.
    pub fn pair(&self) -> (bool, String) {
        (self.went(), self.text())
    }

    pub fn text(&self) -> String {
        match self {
            Act::Done(t) | Act::Noted(t) => t.clone(),
            Act::Later(f) | Act::Failed(f) => f.msg.clone(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rust_files(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
        for e in std::fs::read_dir(dir).unwrap().flatten() {
            let p = e.path();
            if p.is_dir() {
                rust_files(&p, out);
            } else if p.extension().is_some_and(|x| x == "rs") {
                out.push(p);
            }
        }
    }

    /// What to do about a failure is read from its kind, never from its words: a text that starts
    /// with "failed" or "deferred:" decided `copy` that it was done when a limit stopped it.
    #[test]
    fn no_code_decides_by_looking_into_the_words_of_a_failure() {
        let mut files = Vec::new();
        rust_files(&std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src"), &mut files);
        let words = ["starts_with(\"failed", "starts_with(\"deferred", "starts_with(\"not done", "starts_with(\"nothing to do", "starts_with(\"dry run", ".contains(\": rate limited", ".contains(\": 404 ", "\"GET \", \"POST \"", "starts_with(\"GET ", "starts_with(\"POST "];
        let mut found = Vec::new();
        // The files of the comment commands and the switches: what the reader of the queue's own pass says as text is
        // not this part's, and is judged by its own tests.
        let mine = ["actions.rs", "commands.rs", "owed.rs", "switches.rs", "actions_io.rs", "commands_io.rs", "serve_io.rs", "pick_io.rs", "outbox_io.rs", "waiting_io.rs", "switch_io.rs", "gate_io.rs"];
        for f in files.iter().filter(|f| !f.ends_with("fail.rs") && f.file_name().and_then(|n| n.to_str()).is_some_and(|n| mine.contains(&n))) {
            let text = std::fs::read_to_string(f).unwrap();
            let code = text.split("#[cfg(test)]").next().unwrap_or("");
            for (n, l) in code.lines().enumerate() {
                if !l.trim_start().starts_with("//") && words.iter().any(|w| l.contains(w)) {
                    found.push(format!("{}:{}: {}", f.display(), n + 1, l.trim()));
                }
            }
        }
        assert!(found.is_empty(), "a decision is made from the words of a failure | match on `Fail::kind`, `Fail::is_later`, `Fail::not_found` or `Act` instead:\n{}", found.join("\n"));
    }

    #[test]
    fn a_limit_is_later_and_a_refusal_is_final_and_a_server_error_may_have_been_done() {
        assert!(Fail::new(Kind::Budget, "x").is_later() && Fail::new(Kind::RateLimited(3), "x").is_later());
        assert!(Fail::of_status(422, "x").nothing_sent() && !Fail::of_status(500, "x").nothing_sent());
        assert!(!Fail::of_status(408, "x").nothing_sent());
        assert_eq!(Act::of(Err(Fail::declined("d"))), Act::Noted("d".into()));
        assert!(Fail::of_status(404, "x").not_found());
        assert_eq!(Act::of(Err(Fail::new(Kind::Budget, "w"))), Act::Later(Fail::new(Kind::Budget, "w")));
    }
}
