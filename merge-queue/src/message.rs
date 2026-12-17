//! The message of a commit the queue writes, from the templates `commit_title` and `commit_body`
//! (`queue_settings::TEMPLATE_VARS`). Pure: the facts of the pull request are read by
//! `gh/facts_io.rs`, and only the ones a template names.
use serde_json::Value;

/// What a template may say about one pull request.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Facts {
    pub title: String,
    pub body: String,
    pub number: u64,
    /// The login of the pull request's author.
    pub author: String,
    /// `Name <email>` of every other person who wrote one of its commits, each once.
    pub co_authors: Vec<String>,
    /// `login <noreply address>` of every reviewer whose last word is an approval.
    pub approved_by: Vec<String>,
    /// `login <noreply address>` of the account the queue runs as; empty: not read.
    pub merged_by: String,
    pub base: String,
    /// The pull requests of the batch.
    pub batch: Vec<u64>,
}

/// What has to be read for templates to be filled in.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Needs {
    /// The pull request itself: title, description, author.
    pub pull: bool,
    pub commits: bool,
    pub reviews: bool,
    /// The account the queue runs as.
    pub actor: bool,
}

impl Needs {
    pub fn any(&self) -> bool {
        self.pull || self.commits || self.reviews || self.actor
    }
}

/// Which reads the templates call for. The default title needs none.
pub fn needs(templates: &[&str]) -> Needs {
    let mut n = Needs::default();
    for name in templates.iter().flat_map(|t| queue_settings::template_names(t)) {
        match name {
            "title" | "body" | "author" => n.pull = true,
            // The author is left out of the co-authors, so it is read too.
            "co_authors" => (n.pull, n.commits) = (true, true),
            "approved_by" => n.reviews = true,
            "merged_by" => n.actor = true,
            _ => {}
        }
    }
    n
}

/// How much of a pull request's description `{body}` brings in, in bytes; the rest is cut, and the
/// message says so.
pub const BODY_MAX: usize = 16_384;
/// How many `Co-authored-by` trailers `{co_authors}` writes at most: the first people, in the
/// order of the commits.
pub const CO_AUTHORS_MAX: usize = 20;
/// Trailer keys an author's text may not bring into a message: the ones the queue writes, and the
/// ones that claim someone's word.
const AUTHORITY: [&str; 6] = ["co-authored-by", "signed-off-by", "approved-by", "merged-by", "reviewed-by", "queue-landed"];
/// What GitHub reads in a commit message as "do not run CI", in any case.
const SKIPS: [&str; 5] = ["[skip ci]", "[ci skip]", "[no ci]", "[skip actions]", "[actions skip]"];

/// Text an author controls (a title, a description, a name), made safe to put into a commit the
/// queue writes, which lands and is pushed: a CI skip marker loses its brackets or its colon
/// (`(skip ci)`, `skip-checks true`), so CI runs on what lands; a line that starts like one of the
/// `AUTHORITY` trailers keeps its words with its key set off in backticks, so it is text and never
/// a trailer. The queue's own trailers come after it, always last (`message_with`).
pub fn neutralise(text: &str) -> String {
    text.split('\n').map(|l| not_a_trailer(&no_skip(l))).collect::<Vec<_>>().join("\n")
}

fn no_skip(line: &str) -> String {
    let low = line.to_ascii_lowercase();
    let mut b = line.as_bytes().to_vec();
    for m in SKIPS {
        for (at, _) in low.match_indices(m) {
            (b[at], b[at + m.len() - 1]) = (b'(', b')');
        }
    }
    for (at, k) in low.match_indices("skip-checks") {
        let after = &low[at + k.len()..];
        let j = at + k.len() + after.len() - after.trim_start_matches([' ', '\t']).len();
        if b.get(j) == Some(&b':') {
            b[j] = b' ';
        }
    }
    // Only ASCII bytes were exchanged for ASCII bytes.
    String::from_utf8(b).unwrap_or_else(|_| line.to_string())
}

fn not_a_trailer(line: &str) -> String {
    let t = line.trim_start();
    match t.split_once(':') {
        Some((k, rest)) if AUTHORITY.contains(&k.trim_end().to_ascii_lowercase().as_str()) => format!("{}`{}:`{rest}", &line[..line.len() - t.len()], k.trim_end()),
        _ => line.to_string(),
    }
}

/// A description cut at `BODY_MAX` bytes, on a character's boundary.
fn cut(body: &str) -> String {
    if body.len() <= BODY_MAX {
        return body.to_string();
    }
    let end = (0..=BODY_MAX).rev().find(|i| body.is_char_boundary(*i)).unwrap_or(0);
    format!("{}\n\n(the description is cut here: it is longer than {BODY_MAX} bytes)", &body[..end])
}

/// Adds one trailer line per person to `out`; what stays in the template's place is nothing.
fn trailers(out: &mut Vec<String>, key: &str, people: &[String]) -> String {
    out.extend(people.iter().map(|p| format!("{key}: {}", neutralise(p).replace(['\r', '\n'], " "))));
    String::new()
}

/// A template filled in, author text neutralised. A `{name}` that is not a variable stays as it is,
/// and what a variable brings in (a description that holds `{title}`) is not read as a template
/// again. The trailer variables add their lines to `found` and leave nothing in place.
fn render(t: &str, f: &Facts, found: &mut Vec<String>) -> String {
    let mut out = String::with_capacity(t.len());
    let mut rest = t;
    while let Some(i) = rest.find('{') {
        out.push_str(&rest[..i]);
        rest = &rest[i..];
        let name_len = rest[1..].find(|c: char| !(c.is_ascii_lowercase() || c == '_')).unwrap_or(rest.len() - 1);
        let name = &rest[1..1 + name_len];
        let closed = rest[1 + name_len..].starts_with('}');
        let value = match name {
            _ if !closed => None,
            "title" => Some(neutralise(&f.title)),
            "body" => Some(neutralise(&cut(&f.body))),
            "number" => Some(f.number.to_string()),
            "author" => Some(neutralise(&f.author)),
            "co_authors" => Some(trailers(found, "Co-authored-by", &f.co_authors)),
            "approved_by" => Some(trailers(found, "Approved-by", &f.approved_by)),
            "merged_by" => Some(trailers(found, "Merged-by", if f.merged_by.is_empty() { &[] } else { std::slice::from_ref(&f.merged_by) })),
            "base" => Some(f.base.clone()),
            "batch" => Some(f.batch.iter().map(|n| format!("#{n}")).collect::<Vec<_>>().join(", ")),
            _ => None,
        };
        match value {
            Some(v) => {
                out.push_str(&v);
                rest = &rest[2 + name_len..];
            }
            None => {
                out.push('{');
                rest = &rest[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

/// The whole message: the title on one line, then a blank line and the body when there is one.
pub fn message(title: &str, body: &str, f: &Facts) -> String {
    message_with(title, body, f, &[])
}

/// `message`, then a blank line and the queue's own trailers, always last: the ones the templates
/// name, in their order, then `own`.
pub fn message_with(title: &str, body: &str, f: &Facts, own: &[String]) -> String {
    let mut found = Vec::new();
    let t = render(title, f, &mut found).lines().map(str::trim).filter(|l| !l.is_empty()).collect::<Vec<_>>().join(" ");
    let b = render(body, f, &mut found).replace("\r\n", "\n");
    let b = b.trim_end().trim_start_matches('\n');
    found.extend(own.iter().cloned());
    let mut out = t;
    if !b.trim().is_empty() {
        out = format!("{out}\n\n{b}");
    }
    if !found.is_empty() {
        out = format!("{out}\n\n{}", found.join("\n"));
    }
    out
}

/// GitHub's private address of an account, as trailers name people.
pub fn noreply(login: &str, id: u64) -> String {
    format!("{login} <{id}+{login}@users.noreply.github.com>")
}

fn is_bot(user: &Value) -> bool {
    user["type"].as_str() == Some("Bot") || user["login"].as_str().is_some_and(|l| l.ends_with("[bot]"))
}

/// The other people who wrote the commits of a pull request (as `GET /pulls/{n}/commits` lists
/// them), each address once: not its author, not bots, not merge commits; at most `CO_AUTHORS_MAX`.
pub fn co_authors_from(commits: &[Value], author: &str) -> Vec<String> {
    let mut seen: Vec<String> = Vec::new();
    let mut out = Vec::new();
    for c in commits {
        let who = &c["commit"]["author"];
        let (name, email) = (who["name"].as_str().unwrap_or(""), who["email"].as_str().unwrap_or(""));
        let login = c["author"]["login"].as_str().unwrap_or("");
        let merge = c["parents"].as_array().is_some_and(|p| p.len() > 1);
        if email.is_empty() || merge || is_bot(&c["author"]) || (!login.is_empty() && login.eq_ignore_ascii_case(author)) || seen.contains(&email.to_lowercase()) {
            continue;
        }
        seen.push(email.to_lowercase());
        out.push(format!("{name} <{email}>"));
        if out.len() == CO_AUTHORS_MAX {
            break;
        }
    }
    out
}

/// The reviewers whose last review (as `GET /pulls/{n}/reviews` lists them, oldest first) approves,
/// in the order they first reviewed. A comment does not take an approval back.
pub fn approvers_from(reviews: &[Value]) -> Vec<String> {
    let mut last: Vec<(String, u64, String)> = Vec::new();
    for r in reviews {
        let (Some(login), Some(state)) = (r["user"]["login"].as_str(), r["state"].as_str()) else { continue };
        if state == "COMMENTED" || state == "PENDING" {
            continue;
        }
        let id = r["user"]["id"].as_u64().unwrap_or(0);
        match last.iter_mut().find(|x| x.0 == login) {
            Some(x) => x.2 = state.to_string(),
            None => last.push((login.to_string(), id, state.to_string())),
        }
    }
    last.into_iter().filter(|x| x.2 == "APPROVED").map(|(l, id, _)| noreply(&l, id)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn facts() -> Facts {
        Facts {
            title: "Fix the login redirect".into(),
            body: "It looped.\r\nNow it does not; see {title}.".into(),
            number: 42,
            author: "octo".into(),
            co_authors: vec!["Hu Bot <hu@example.com>".into()],
            approved_by: vec![noreply("mona", 7)],
            merged_by: noreply("queue-bot", 9),
            base: "main".into(),
            batch: vec![42, 43],
        }
    }

    #[test]
    fn the_default_title_is_todays_message_and_needs_nothing_read() {
        let f = facts();
        assert_eq!(message("Merge #{number} into {base}", "", &f), "Merge #42 into main");
        assert_eq!(needs(&["Merge #{number} into {base}", ""]), Needs::default());
        assert!(!needs(&["Merge #{number} into {base}", ""]).any());
    }

    #[test]
    fn every_variable_is_filled_in_once_and_trailers_are_lines() {
        let f = facts();
        let m = message("{title} (#{number})", "{body}\n\nBatch {batch} by {author} {nope} {\n\n{co_authors}{approved_by}{merged_by}", &f);
        assert_eq!(m, "Fix the login redirect (#42)\n\nIt looped.\nNow it does not; see {title}.\n\nBatch #42, #43 by octo {nope} {\n\nCo-authored-by: Hu Bot <hu@example.com>\nApproved-by: mona <7+mona@users.noreply.github.com>\nMerged-by: queue-bot <9+queue-bot@users.noreply.github.com>");
        assert_eq!(needs(&["{title}", "{co_authors}{approved_by}{merged_by}"]), Needs { pull: true, commits: true, reviews: true, actor: true });
    }

    #[test]
    fn an_empty_body_leaves_the_title_alone_and_a_title_stays_one_line() {
        let f = Facts { title: "two\nlines".into(), ..facts() };
        assert_eq!(message("{title}", "{co_authors}", &Facts { co_authors: vec![], ..f.clone() }), "two lines");
        assert_eq!(message("{title}", "\n{merged_by}", &Facts { merged_by: String::new(), ..f }), "two lines");
    }

    #[test]
    fn co_authors_are_the_other_people_each_address_once() {
        let c = |name: &str, email: &str, login: Option<&str>, kind: &str, parents: usize| {
            json!({"commit": {"author": {"name": name, "email": email}}, "author": login.map(|l| json!({"login": l, "type": kind})), "parents": vec![json!({}); parents]})
        };
        let commits = [c("Octo", "o@x", Some("octo"), "User", 1), c("Hu", "hu@x", Some("hu"), "User", 1), c("Hu again", "HU@x", None, "User", 1), c("Dep", "d@x", Some("dependabot[bot]"), "Bot", 1), c("Merger", "m@x", Some("m"), "User", 2), c("Ann", "ann@x", None, "User", 1)];
        assert_eq!(co_authors_from(&commits, "Octo"), ["Hu <hu@x>", "Ann <ann@x>"]);
    }

    #[test]
    fn approvers_are_those_whose_last_word_approves() {
        let r = |login: &str, id: u64, state: &str| json!({"user": {"login": login, "id": id}, "state": state});
        let reviews = [r("a", 1, "APPROVED"), r("b", 2, "APPROVED"), r("b", 2, "CHANGES_REQUESTED"), r("a", 1, "COMMENTED"), r("c", 3, "CHANGES_REQUESTED"), r("c", 3, "APPROVED")];
        assert_eq!(approvers_from(&reviews), [noreply("a", 1), noreply("c", 3)]);
    }

    const MARKERS: [&str; 7] = ["[skip ci]", "[ci skip]", "[no ci]", "[skip actions]", "[actions skip]", "skip-checks: true", "skip-checks:true"];

    fn has_marker(s: &str) -> bool {
        let l = s.to_lowercase();
        MARKERS.iter().any(|m| l.contains(m))
    }

    #[test]
    fn an_authors_ci_skip_markers_are_defused_in_every_spelling_github_honours() {
        for m in MARKERS.iter().map(|m| m.to_string()).chain(["[SKIP CI]".into(), "[Ci Skip]".into(), "Skip-Checks: TRUE".into(), "SKIP-CHECKS:true".into()]) {
            let f = Facts { title: format!("Fix {m} now"), body: format!("Done.\n\n{m}"), co_authors: vec![format!("{m} Bob <b@x>")], ..facts() };
            let msg = message("{title} {author}", "{body}\n\n{co_authors}", &f);
            assert!(!has_marker(&msg), "{m}: {msg}");
            let word = m.trim_matches(|c| c == '[' || c == ']').split([':', ' ']).next().unwrap().to_lowercase();
            assert!(msg.to_lowercase().contains(&word), "the words are kept: {msg}");
        }
    }

    /// The lines of `msg` that a reader of trailers takes for one of the keys an author may not write.
    fn authority_lines(msg: &str) -> Vec<String> {
        let keys = ["co-authored-by", "signed-off-by", "approved-by", "merged-by", "reviewed-by", "queue-landed"];
        msg.lines().filter(|l| l.split_once(':').is_some_and(|(k, _)| keys.contains(&k.trim().to_lowercase().as_str()))).map(str::to_string).collect()
    }

    #[test]
    fn an_authors_trailer_lines_stay_text_and_the_queues_own_trailers_come_last() {
        for key in ["Co-authored-by", "Signed-off-by", "Approved-by", "Merged-by", "Reviewed-by", "Queue-Landed", "co-authored-by", "SIGNED-OFF-BY", " Reviewed-by "] {
            let line = format!("{key}: Mallory <m@x>");
            let f = Facts { title: line.clone(), body: format!("Done.\n\n{line}"), ..facts() };
            let msg = message("{title}", "{body}\n\n{co_authors}", &f);
            assert_eq!(msg.rsplit("\n\n").next(), Some("Co-authored-by: Hu Bot <hu@example.com>"), "{msg}");
            assert_eq!(authority_lines(&msg), ["Co-authored-by: Hu Bot <hu@example.com>"], "{msg}");
            assert_eq!(msg.matches("Mallory <m@x>").count(), 2, "kept as text: {msg}");
            let alone = message("{title}", "{body}", &f);
            assert!(authority_lines(&alone).is_empty(), "no trailer of the queue's, still none of the author's: {alone}");
        }
    }

    #[test]
    fn a_long_description_is_cut_and_says_so() {
        let f = Facts { body: "é".repeat(40_000), ..facts() };
        let msg = message("{title}", "{body}", &f);
        assert!(msg.len() < 17_000 && msg.len() > 16_000, "{}", msg.len());
        assert!(msg.ends_with("bytes)"), "{}", &msg[msg.len() - 80..]);
    }

    #[test]
    fn a_cut_that_falls_inside_a_character_keeps_only_whole_characters() {
        // Byte BODY_MAX falls inside a character of two, three and four bytes: the cut is at the
        // start of that character, the last boundary before it.
        for (lead, ch, kept) in [("a", "é", BODY_MAX - 1), ("ab", "€", BODY_MAX - 2), ("a", "😀", BODY_MAX - 3)] {
            let body = format!("{lead}{}", ch.repeat(BODY_MAX));
            assert!(!body.is_char_boundary(BODY_MAX), "{ch}: byte {BODY_MAX} must fall inside a character");
            let out = cut(&body);
            assert_eq!(out.find("\n\n(the description is cut here"), Some(kept), "{ch}");
            assert_eq!(&out[..kept], &body[..kept], "{ch}");
        }
    }

    #[test]
    fn co_authors_are_bounded() {
        let commits: Vec<Value> = (0..30).map(|i| json!({"commit": {"author": {"name": format!("P{i}"), "email": format!("p{i}@x")}}, "author": null, "parents": [{}]})).collect();
        let c = co_authors_from(&commits, "octo");
        assert_eq!(c.len(), 20);
        assert_eq!(c[19], "P19 <p19@x>");
    }
}
