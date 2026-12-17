//! Which pull request goes first. A pull request has a priority: the one its first matching rule
//! gives, or `medium` when no rule matches. The queue takes them highest first, then the one that
//! entered the queue earlier, then the lower number. Whether a pull request may stop the test of
//! a batch that is under way is decided by the rule that matched it. No network in here.
use queue_settings::{PriorityRule, HIGH, LOW, MEDIUM};

/// What the conditions of a rule look at in one pull request.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Attrs {
    pub labels: Vec<String>,
    pub author: String,
    pub title: String,
    /// The files it changes; None when they were not read: no rule asks for them, or they could not be read.
    pub files: Option<Vec<String>>,
    /// When GitHub last changed the pull request (an opaque stamp: a review, a label, a push all move it).
    pub updated: String,
}

/// A rule of `[queue] priority_rules` with its priority worked out.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Rule {
    pub name: String,
    pub priority: u32,
    pub label: Option<String>,
    pub author: Option<String>,
    pub title: Option<String>,
    pub files: Option<String>,
    pub interrupt: bool,
}

/// The rules as the queue reads them. A rule with no name is called by its place (`rule 2`).
pub fn rules(set: &[PriorityRule]) -> Result<Vec<Rule>, String> {
    set.iter()
        .enumerate()
        .map(|(i, r)| {
            let priority = match &r.priority {
                Some(p) => p.value().map_err(|e| format!("queue.priority_rules[{i}].priority: {e}"))?,
                None => MEDIUM,
            };
            Ok(Rule {
                name: r.name.clone().unwrap_or_else(|| format!("rule {}", i + 1)),
                priority,
                label: r.label.clone(),
                author: r.author.clone(),
                title: r.title.clone(),
                files: r.files.clone(),
                interrupt: r.allow_checks_interruption.unwrap_or(false),
            })
        })
        .collect()
}

/// Whether any rule looks at the files a pull request changes (they cost a read each).
pub fn wants_files(rules: &[Rule]) -> bool {
    rules.iter().any(|r| r.files.is_some())
}

/// Whether any rule lets its pull request stop a test that is under way.
pub fn may_interrupt(rules: &[Rule]) -> bool {
    rules.iter().any(|r| r.interrupt)
}

/// `*` stands for any run of characters (also none, also `/`), `?` for one character.
pub fn glob(pattern: &str, text: &str, fold: bool) -> bool {
    let chars = |s: &str| -> Vec<char> { if fold { s.to_lowercase().chars().collect() } else { s.chars().collect() } };
    let (p, t) = (chars(pattern), chars(text));
    let (mut pi, mut ti, mut star, mut mark) = (0, 0, None, 0);
    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star = Some(pi);
            mark = ti;
            pi += 1;
        } else if let Some(s) = star {
            pi = s + 1;
            mark += 1;
            ti = mark;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

/// Whether every condition the rule writes holds. A rule that writes none matches everything.
pub fn matches(r: &Rule, a: &Attrs) -> bool {
    r.label.as_deref().is_none_or(|p| a.labels.iter().any(|l| glob(p, l, true)))
        && r.author.as_deref().is_none_or(|p| glob(p, &a.author, true))
        && r.title.as_deref().is_none_or(|p| glob(p, &a.title, true))
        && r.files.as_deref().is_none_or(|p| a.files.as_ref().is_some_and(|f| f.iter().any(|x| glob(p, x, false))))
}

/// The priority a pull request has and what gave it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Rank {
    pub value: u32,
    /// The rule that matched; None: none did.
    pub rule: Option<String>,
    pub interrupt: bool,
    /// A rule looks at the files and this pull request's could not be read: it has the lowest priority.
    pub unread: bool,
}

impl Default for Rank {
    fn default() -> Rank {
        Rank { value: MEDIUM, rule: None, interrupt: false, unread: false }
    }
}

/// Whether every condition of the rule except the one on files holds.
fn matches_apart_from_files(r: &Rule, a: &Attrs) -> bool {
    matches(&Rule { files: None, ..r.clone() }, a)
}

/// The first rule that matches decides; no match is `medium`, which cannot be changed. Rules are tried
/// in order, so what is not known only matters from the first rule that has to look at it: a rule
/// before it that needs no files and matches decides, files or not. When the files of a pull request
/// are not known and a rule that would otherwise match looks at them, that rule cannot be said to match
/// or not to match, and a later one must not win in its place: the pull request gets the lowest priority
/// of that rule and of the later ones that could match (and `medium`, when none of them would decide it
/// whatever the files), and never stops a test. An author can make that happen (a pull request that
/// changes more files than GitHub lists).
pub fn rank(rules: &[Rule], a: &Attrs) -> Rank {
    for (i, r) in rules.iter().enumerate() {
        if !matches_apart_from_files(r, a) {
            continue;
        }
        if r.files.is_none() || a.files.is_some() {
            if matches(r, a) {
                return Rank { value: r.priority, rule: Some(r.name.clone()), interrupt: r.interrupt, unread: false };
            }
            continue;
        }
        // From here the answer depends on files nobody could read.
        let later: Vec<&Rule> = rules[i..].iter().filter(|q| matches_apart_from_files(q, a)).collect();
        let default_reachable = later.iter().all(|q| q.files.is_some());
        let value = later.iter().map(|q| q.priority).chain(default_reachable.then_some(MEDIUM)).min().unwrap_or(MEDIUM);
        return Rank { value, rule: None, interrupt: false, unread: true };
    }
    Rank::default()
}

/// A priority in words: `high (3000)` for the three named ones, the number for the rest.
pub fn word(value: u32) -> String {
    match value {
        LOW => format!("low ({LOW})"),
        MEDIUM => format!("medium ({MEDIUM})"),
        HIGH => format!("high ({HIGH})"),
        n => n.to_string(),
    }
}

/// Where a pull request's priority comes from, for the person reading its status.
pub fn why(r: &Rank) -> String {
    if r.unread {
        return format!("priority {}: its changed files could not be read, so a rule on files cannot be told to apply, and it may not stop a test", word(r.value));
    }
    match &r.rule {
        Some(name) => format!("priority {} by rule `{name}`", word(r.value)),
        None => format!("priority {}, no rule matched", word(r.value)),
    }
}

/// A pull request in line.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    pub number: u64,
    pub value: u32,
    /// When it entered the queue (seconds); what the queue has not seen yet counts as the latest.
    pub entered: u64,
}

/// Highest priority first, then the one that entered earlier, then the lower number.
pub fn order(entries: &mut [Entry]) {
    entries.sort_by_key(|e| (std::cmp::Reverse(e.value), e.entered, e.number));
}

/// Whether a waiting pull request with this rank may stop the test of a batch whose members have
/// these priorities: its rule allows it, and it outranks every one of them (a member it does not
/// outrank would be put behind it by mistake).
pub fn outranks(batch: &[u32], waiting: &Rank) -> bool {
    waiting.interrupt && !batch.is_empty() && batch.iter().all(|v| waiting.value > *v)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rule(name: &str, priority: u32) -> Rule {
        Rule { name: name.into(), priority, label: None, author: None, title: None, files: None, interrupt: false }
    }
    fn labelled(l: &str) -> Attrs {
        Attrs { labels: vec![l.into()], ..Attrs::default() }
    }

    #[test]
    fn the_first_matching_rule_decides_and_no_match_is_medium() {
        let urgent = Rule { label: Some("urgent".into()), ..rule("urgent", HIGH) };
        let any_label = Rule { label: Some("*".into()), ..rule("anything", LOW) };
        let rs = [urgent, any_label];
        assert_eq!(rank(&rs, &labelled("urgent")).value, HIGH);
        let r = rank(&rs, &labelled("docs"));
        assert_eq!((r.value, r.rule.as_deref()), (LOW, Some("anything")));
        let none = rank(&rs, &Attrs::default());
        assert_eq!((none.value, none.rule, none.interrupt), (MEDIUM, None, false));
        assert_eq!(rank(&[], &labelled("urgent")).value, MEDIUM);
    }

    #[test]
    fn a_pull_request_whose_files_are_unknown_gets_the_lowest_priority_and_never_stops_a_test() {
        // The rule on files comes first: a pull request that touches `secret/` is low. A later rule on a
        // label (which may stop a test) must not win because the files could not be read.
        let secret = Rule { files: Some("secret/*".into()), ..rule("secret", LOW) };
        let urgent = Rule { label: Some("urgent".into()), interrupt: true, ..rule("urgent", HIGH) };
        let rs = [secret, urgent];
        let known = Attrs { files: Some(vec!["secret/key.txt".into()]), ..labelled("urgent") };
        let r = rank(&rs, &known);
        assert_eq!((r.value, r.rule.as_deref(), r.interrupt, r.unread), (LOW, Some("secret"), false, false));
        // Known files that touch nothing in `secret/`: the label rule decides, and may stop a test.
        let other = Attrs { files: Some(vec!["src/a.rs".into()]), ..labelled("urgent") };
        let r = rank(&rs, &other);
        assert_eq!((r.value, r.interrupt), (HIGH, true));
        // Unknown files: the lowest of what the rules give, no rule named, no interruption.
        let r = rank(&rs, &labelled("urgent"));
        assert_eq!((r.value, r.rule.clone(), r.interrupt, r.unread), (LOW, None, false, true));
        assert!(!outranks(&[LOW], &r) && why(&r).contains("could not be read"));
        // When no rule gives less than medium and nothing else could decide, medium is what no match gives.
        let all_high = [Rule { files: Some("a/*".into()), ..rule("a", HIGH) }, Rule { label: Some("x".into()), ..rule("x", 5000) }];
        let r = rank(&all_high, &labelled("y"));
        assert_eq!((r.value, r.unread), (MEDIUM, true));
        // A later rule that needs no files and matches decides what the files rule leaves open: medium is out of reach.
        let r = rank(&all_high, &labelled("x"));
        assert_eq!((r.value, r.unread), (HIGH, true));
        // No rule looks at files: not knowing them changes nothing.
        let r = rank(&[urgent_only()], &labelled("urgent"));
        assert_eq!((r.value, r.unread), (HIGH, false));
    }

    #[test]
    fn an_earlier_rule_that_needs_no_files_decides_whatever_the_files_are() {
        // First match: a rule before the one on files that matches is the rank, and the files only matter
        // from the rule that has to look at them.
        let urgent = Rule { label: Some("urgent".into()), interrupt: true, ..rule("urgent", HIGH) };
        let docs = Rule { files: Some("docs/*".into()), ..rule("docs", LOW) };
        let rs = [urgent, docs];
        let r = rank(&rs, &labelled("urgent"));
        assert_eq!((r.value, r.rule.as_deref(), r.interrupt, r.unread), (HIGH, Some("urgent"), true, false));
        assert!(outranks(&[MEDIUM], &r));
        // Not labelled: now the rule on files is the first that could match, so unknown files make it unread.
        let r = rank(&rs, &labelled("other"));
        assert_eq!((r.value, r.rule, r.interrupt, r.unread), (LOW, None, false, true));
        // A rule before the one on files whose other conditions do not hold cannot be what decides.
        let r = rank(&[Rule { files: Some("docs/*".into()), label: Some("x".into()), ..rule("a", HIGH) }, rule("b", LOW)], &labelled("y"));
        assert_eq!((r.value, r.rule.as_deref(), r.unread), (LOW, Some("b"), false));
    }

    fn urgent_only() -> Rule {
        Rule { label: Some("urgent".into()), interrupt: true, ..rule("urgent", HIGH) }
    }

    #[test]
    fn the_name_of_a_rule_changes_nothing_but_the_words() {
        let a = Rule { label: Some("x".into()), ..rule("one", 5000) };
        let b = Rule { name: "two".into(), ..a.clone() };
        assert_eq!(rank(&[a], &labelled("x")).value, rank(&[b], &labelled("x")).value);
        assert_eq!(why(&Rank { value: 5000, rule: Some("one".into()), interrupt: false, unread: false }), "priority 5000 by rule `one`");
        assert_eq!(why(&Rank::default()), "priority medium (2000), no rule matched");
        assert_eq!(word(HIGH), "high (3000)");
    }

    #[test]
    fn every_condition_a_rule_writes_must_hold() {
        let r = Rule { label: Some("Bug".into()), author: Some("alice".into()), title: Some("*fix*".into()), files: Some("src/*".into()), ..rule("all", HIGH) };
        let ok = Attrs { labels: vec!["bug".into()], author: "Alice".into(), title: "A Fix for it".into(), files: Some(vec!["docs/a.md".into(), "src/x/y.rs".into()]), updated: String::new() };
        assert!(matches(&r, &ok));
        assert!(!matches(&r, &Attrs { labels: vec![], ..ok.clone() }));
        assert!(!matches(&r, &Attrs { author: "bob".into(), ..ok.clone() }));
        assert!(!matches(&r, &Attrs { title: "feature".into(), ..ok.clone() }));
        assert!(!matches(&r, &Attrs { files: Some(vec!["docs/a.md".into()]), ..ok.clone() }));
        // A path is matched with its case; files that were not read match nothing.
        assert!(!matches(&r, &Attrs { files: Some(vec!["SRC/x.rs".into()]), ..ok.clone() }));
        assert!(!matches(&r, &Attrs { files: None, ..ok }));
        assert!(matches(&rule("empty", LOW), &Attrs::default()));
    }

    #[test]
    fn wildcards_stand_for_runs_and_single_characters() {
        for (p, t, want) in [("a*c", "abbbc", true), ("a*c", "ac", true), ("a?c", "ac", false), ("a?c", "abc", true), ("*", "", true), ("", "", true), ("", "a", false), ("*x*y*", "1x2y3", true), ("*x*y*", "1y2x3", false), ("src/*", "src/a/b.rs", true), ("a*", "b", false)] {
            assert_eq!(glob(p, t, false), want, "{p} {t}");
        }
        assert!(glob("URGENT", "urgent", true) && !glob("URGENT", "urgent", false));
    }

    #[test]
    fn the_queue_takes_the_highest_priority_then_the_earlier_then_the_lower_number() {
        let e = |number, value, entered| Entry { number, value, entered };
        let mut v = vec![e(5, MEDIUM, 10), e(2, MEDIUM, 30), e(9, HIGH, 40), e(7, 5000, 50), e(3, MEDIUM, 10), e(8, LOW, 1)];
        order(&mut v);
        assert_eq!(v.iter().map(|x| x.number).collect::<Vec<_>>(), vec![7, 9, 3, 5, 2, 8]);
    }

    #[test]
    fn an_interrupting_pull_request_must_outrank_every_member_of_the_batch() {
        let up = |value| Rank { value, rule: None, interrupt: true, unread: false };
        assert!(outranks(&[MEDIUM, LOW], &up(HIGH)));
        assert!(!outranks(&[MEDIUM, HIGH], &up(HIGH)));
        assert!(!outranks(&[MEDIUM, 3500], &up(HIGH)));
        assert!(!outranks(&[LOW], &Rank { interrupt: false, ..up(HIGH) }));
        assert!(!outranks(&[], &up(HIGH)));
    }

    #[test]
    fn rules_are_read_from_the_settings_with_their_places_as_names() {
        let set: queue_settings::Settings = toml_free();
        let rs = rules(&set.priority_rules).unwrap();
        assert_eq!((rs[0].name.as_str(), rs[0].priority, rs[0].interrupt), ("rule 1", MEDIUM, false));
        assert_eq!((rs[1].name.as_str(), rs[1].priority, rs[1].interrupt), ("urgent", HIGH, true));
        assert!(may_interrupt(&rs) && !wants_files(&rs));
        let bad = [PriorityRule { priority: Some(queue_settings::Priority::Name("soon".into())), ..PriorityRule::default() }];
        assert!(rules(&bad).unwrap_err().contains("priority_rules[0].priority"));
    }

    fn toml_free() -> queue_settings::Settings {
        use queue_settings::Priority;
        queue_settings::Settings {
            priority_rules: vec![
                PriorityRule::default(),
                PriorityRule { name: Some("urgent".into()), priority: Some(Priority::Name("high".into())), allow_checks_interruption: Some(true), ..PriorityRule::default() },
            ],
            ..queue_settings::Settings::default()
        }
    }
}
