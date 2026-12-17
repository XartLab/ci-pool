//! What a person has said about when the queue may test and land: a pause, freezes (from the
//! config and from `ci-pool queue freeze`) and merge schedules, read into one `Rules` for one
//! queue, and the pure question "may this pull request land now, and if not, why".
//!
//! The records at the top are what the state directory keeps (`holds.json`); `Rules` is what
//! `rules_for` makes of them and of the config. Nothing here reads a file or the clock.
//!
//! Which pull requests a freeze or a rule is about is a `Scope`: fixed fields (base branch globs,
//! labels, authors), all of which must hold. There is no condition language.
use super::same_label;
use crate::schedule::{parse_days, parse_hours, parse_instant, rfc3339, Window, Zone};
use queue_settings::{Freeze as FreezeSpec, Schedule as ScheduleSpec, Select, Settings};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// What the queue knows of a pull request. One type for every judge: a scope asks only its base branch,
/// author and labels, a requirement asks the rest; `gh/facts.rs` is the one place that fills it.
pub use super::facts::Facts;

/// `*` matches any run of characters (also none), `?` one character; everything else must be
/// equal. No recursion and no backtracking beyond the last `*`, so the time is bounded by the
/// product of the two lengths whatever the pattern.
pub fn glob(pattern: &str, text: &str) -> bool {
    let (p, t): (Vec<char>, Vec<char>) = (pattern.chars().collect(), text.chars().collect());
    let (mut pi, mut ti) = (0, 0);
    let mut star: Option<(usize, usize)> = None;
    while ti < t.len() {
        if pi < p.len() && p[pi] == '*' {
            star = Some((pi, ti));
            pi += 1;
        } else if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if let Some((sp, st)) = star {
            pi = sp + 1;
            ti = st + 1;
            star = Some((sp, st + 1));
        } else {
            return false;
        }
    }
    p[pi..].iter().all(|c| *c == '*')
}

/// Accounts are the same whatever the case, as on GitHub. Labels are compared the one way the whole
/// crate compares them, `super::same_label`.
fn same(a: &str, b: &str) -> bool {
    a.eq_ignore_ascii_case(b)
}

/// The pull requests a freeze holds back, an exception lets through, or a rule governs: every
/// given field must hold. A list holds when any one entry of it fits; a `without_` list holds when
/// none does. An empty scope fits every pull request.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Scope {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub base: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub labels: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub without_labels: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub authors: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub without_authors: Vec<String>,
}

impl Scope {
    pub fn is_empty(&self) -> bool {
        *self == Scope::default()
    }

    /// The scope a settings entry names. An empty list is refused (a field that is not wanted is
    /// left out), so is a blank entry.
    pub fn from_select(s: &Select, at: &str) -> Result<Scope, String> {
        let list = |v: &Option<Vec<String>>, key: &str| -> Result<Vec<String>, String> {
            let Some(v) = v else { return Ok(Vec::new()) };
            if v.is_empty() {
                return Err(format!("{at}.{key}: is empty: name at least one entry, or leave `{key}` out"));
            }
            if v.iter().any(|e| e.trim().is_empty()) {
                return Err(format!("{at}.{key}: has a blank entry"));
            }
            Ok(v.iter().map(|e| e.trim().to_string()).collect())
        };
        Ok(Scope {
            base: list(&s.base, "base")?,
            labels: list(&s.labels, "labels")?,
            without_labels: list(&s.without_labels, "without_labels")?,
            authors: list(&s.authors, "authors")?,
            without_authors: list(&s.without_authors, "without_authors")?,
        })
    }

    /// Whether a record read from the state directory is well formed (a hand edit may not be).
    pub fn check(&self, at: &str) -> Result<(), String> {
        let wrap = |v: &Vec<String>| (!v.is_empty()).then(|| v.clone());
        Scope::from_select(&Select { base: wrap(&self.base), labels: wrap(&self.labels), without_labels: wrap(&self.without_labels), authors: wrap(&self.authors), without_authors: wrap(&self.without_authors) }, at).map(|_| ())
    }

    pub fn matches(&self, f: &Facts) -> bool {
        (self.base.is_empty() || self.base.iter().any(|g| glob(g, &f.base)))
            && (self.labels.is_empty() || self.labels.iter().any(|l| f.labels.iter().any(|x| same_label(l, x))))
            && !self.without_labels.iter().any(|l| f.labels.iter().any(|x| same_label(l, x)))
            && (self.authors.is_empty() || self.authors.iter().any(|a| same(a, &f.author)))
            && !self.without_authors.iter().any(|a| same(a, &f.author))
    }

    /// The fields that are given, each as one line of words (`labels: release, hotfix`).
    pub fn parts(&self) -> Vec<String> {
        let line = |name: &str, v: &Vec<String>| (!v.is_empty()).then(|| format!("{name}: {}", v.join(", ")));
        [line("base", &self.base), line("labels", &self.labels), line("without_labels", &self.without_labels), line("authors", &self.authors), line("without_authors", &self.without_authors)].into_iter().flatten().collect()
    }
}

/// A pause as kept in the state directory. No `repo`: every repository of the queue; no `base`:
/// every base branch of the repository.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PauseRec {
    #[serde(default)]
    pub repo: Option<String>,
    #[serde(default)]
    pub base: Option<String>,
    pub reason: String,
    pub since: u64,
}

/// A freeze made with `ci-pool queue freeze create`, times already read into instants.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FreezeRec {
    pub id: String,
    pub reason: String,
    /// None: it has begun.
    pub starts: Option<u64>,
    /// None: it lasts until it is deleted.
    pub ends: Option<u64>,
    /// The zone the times were written in, kept to show them back.
    pub timezone: String,
    #[serde(default)]
    pub repos: Vec<String>,
    /// The pull requests it holds back.
    #[serde(default)]
    pub scope: Scope,
    /// The pull requests that go through it (none given: nobody does).
    #[serde(default)]
    pub except: Scope,
    pub created: u64,
}

/// Everything `holds.json` keeps.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Book {
    /// The number the next freeze gets.
    #[serde(default)]
    pub next: u64,
    #[serde(default)]
    pub pauses: Vec<PauseRec>,
    #[serde(default)]
    pub freezes: Vec<FreezeRec>,
    /// The latest changes made by command, with their reasons: (when, what).
    #[serde(default)]
    pub history: Vec<(u64, String)>,
}

/// A freeze in force or to come.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Freeze {
    pub id: String,
    pub reason: String,
    pub starts: Option<u64>,
    pub ends: Option<u64>,
    scope: Scope,
    except: Scope,
}

impl Freeze {
    /// From `starts` (included) to `ends` (not included).
    pub fn active(&self, now: u64) -> bool {
        self.starts.is_none_or(|s| s <= now) && self.ends.is_none_or(|e| now < e)
    }

    /// The pull request is held back: it is in the scope and does not meet every given field of
    /// the exception. No exception written means nobody is excepted.
    pub fn holds_back(&self, f: &Facts) -> bool {
        self.scope.matches(f) && (self.except.is_empty() || !self.except.matches(f))
    }
}

/// A merge schedule rule: the pull requests it governs and the window they may land in.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Rule {
    pub name: String,
    scope: Scope,
    window: Window,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Rules {
    pub pause: Option<PauseRec>,
    pub freezes: Vec<Freeze>,
    pub schedules: Vec<Rule>,
    /// A problem the queue is working around, said on every queued pull request that has nothing
    /// else to be told: the file of pauses and freezes could not be read and its last good copy is
    /// what is in force.
    pub notice: Option<String>,
}

/// Why a pull request may not land now. Its words are what the pull request is told.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Stop {
    /// A freeze holds it back; the queue goes on testing it.
    Frozen(String),
    /// Its merge window is closed; the queue goes on testing it.
    Window(String),
}

impl Stop {
    pub fn why(&self) -> &str {
        match self {
            Stop::Frozen(w) | Stop::Window(w) => w,
        }
    }
}

pub type Stops = BTreeMap<u64, Stop>;

fn applies(repos: &[String], repo: &str) -> bool {
    repos.is_empty() || repos.iter().any(|r| r.eq_ignore_ascii_case(repo))
}

fn repos_ok(repos: &Option<Vec<String>>, at: &str) -> Result<Vec<String>, String> {
    let repos = repos.clone().unwrap_or_default();
    match repos.iter().find(|r| r.matches('/').count() != 1) {
        Some(r) => Err(format!("{at}.repos: `{r}` is not owner/name")),
        None => Ok(repos),
    }
}

/// A time written in a config entry; blank is not given.
fn instant(at: &str, key: &str, v: &Option<String>, zone: &Zone) -> Result<Option<u64>, String> {
    v.as_deref().map(str::trim).filter(|t| !t.is_empty()).map(|t| parse_instant(t, zone).map_err(|e| format!("{at}.{key}: {e}"))).transpose()
}

/// A freeze written in the config, as the record a command would have made. `n` counts from 1.
fn rec_of(s: &FreezeSpec, n: usize) -> Result<FreezeRec, String> {
    let at = format!("queue.freeze #{n}");
    let reason = s.reason.as_deref().map(str::trim).filter(|r| !r.is_empty()).ok_or_else(|| format!("{at}: needs a `reason` (it names the freeze wherever the queue says it is holding something back)"))?;
    let timezone = s.timezone.clone().unwrap_or_else(|| "UTC".into());
    let zone = Zone::parse(&timezone).map_err(|e| format!("{at}.timezone: {e}"))?;
    let (starts, ends) = (instant(&at, "starts", &s.starts, &zone)?, instant(&at, "ends", &s.ends, &zone)?);
    if matches!((starts, ends), (Some(a), Some(b)) if b <= a) {
        return Err(format!("{at}: `ends` is not after `starts`"));
    }
    let except = match &s.except {
        Some(e) => {
            let x = Scope::from_select(e, &format!("{at}.except"))?;
            if x.is_empty() {
                return Err(format!("{at}.except: names no field (base, labels, without_labels, authors, without_authors): name one, or leave `except` out"));
            }
            x
        }
        None => Scope::default(),
    };
    Ok(FreezeRec { id: format!("config-{n}"), reason: reason.to_string(), starts, ends, timezone, repos: repos_ok(&s.repos, &at)?, scope: Scope::from_select(&s.scope(), &at)?, except, created: 0 })
}

pub fn freeze_of(r: &FreezeRec) -> Result<Freeze, String> {
    let at = format!("freeze {}", r.id);
    r.scope.check(&format!("{at}: scope"))?;
    r.except.check(&format!("{at}: except"))?;
    Ok(Freeze { id: r.id.clone(), reason: r.reason.clone(), starts: r.starts, ends: r.ends, scope: r.scope.clone(), except: r.except.clone() })
}

fn rule_of(s: &ScheduleSpec, n: usize) -> Result<(Vec<String>, Rule), String> {
    let at = format!("queue.schedule #{n}");
    let given = |v: &Option<String>| v.as_deref().is_some_and(|t| !t.trim().is_empty());
    if s.days.is_none() && !given(&s.hours) && !given(&s.starts) && !given(&s.ends) {
        return Err(format!("{at}: has no window: give at least one of `days` (\"Mon-Fri\"), `hours` (\"09:00-17:00\"), `starts` and `ends` (\"2026-12-24T18:00\")"));
    }
    let timezone = s.timezone.clone().unwrap_or_else(|| "UTC".into());
    let zone = Zone::parse(&timezone).map_err(|e| format!("{at}.timezone: {e}"))?;
    let days = s.days.as_ref().map(|d| parse_days(&d.entries()).map_err(|e| format!("{at}.days: {e}"))).transpose()?;
    let hours = s.hours.as_deref().filter(|h| !h.trim().is_empty()).map(|h| parse_hours(h).map_err(|e| format!("{at}.hours: {e}"))).transpose()?;
    let (starts, ends) = (instant(&at, "starts", &s.starts, &zone)?, instant(&at, "ends", &s.ends, &zone)?);
    if matches!((starts, ends), (Some(a), Some(b)) if b <= a) {
        return Err(format!("{at}: `ends` is not after `starts`"));
    }
    let window = Window::new(days, hours, zone, starts, ends);
    if !window.can_open() {
        return Err(format!("{at}: the window never opens: no day it names falls on the days and hours it names between `starts` and `ends`; widen `days` or `hours`, or move `starts` and `ends`"));
    }
    let scope = Scope::from_select(&s.scope(), &at)?;
    Ok((repos_ok(&s.repos, &at)?, Rule { name: s.name.clone().filter(|n| !n.trim().is_empty()).unwrap_or_else(|| format!("schedule #{n}")), scope, window }))
}

/// The freezes written in the config, as the records a command would have made.
pub fn config_records(set: &Settings) -> Result<Vec<FreezeRec>, String> {
    set.freeze.iter().enumerate().map(|(i, s)| rec_of(s, i + 1)).collect()
}

/// Every problem in the config's freezes and schedules, for `check` and `config validate`.
pub fn check_settings(set: &Settings) -> Result<(), String> {
    rules_for(set, &Book::default(), "o/r", "main").map(|_| ())
}

/// What applies to the queue of `repo` and `base`: the configured and the made freezes and the
/// merge schedules that name this repository (or none), and the pause that covers it.
pub fn rules_for(set: &Settings, book: &Book, repo: &str, base: &str) -> Result<Rules, String> {
    let mut recs = config_records(set)?;
    recs.extend(book.freezes.iter().cloned());
    let mut freezes = Vec::new();
    for r in &recs {
        // Every entry is read, so a mistake in one that names another repository is still found.
        let f = freeze_of(r)?;
        if applies(&r.repos, repo) {
            freezes.push(f);
        }
    }
    let mut schedules = Vec::new();
    for (i, s) in set.schedule.iter().enumerate() {
        let (repos, rule) = rule_of(s, i + 1)?;
        if applies(&repos, repo) {
            schedules.push(rule);
        }
    }
    let pause = book.pauses.iter().filter(|p| pause_covers(p, repo, base)).min_by_key(|p| p.since).cloned();
    Ok(Rules { pause, freezes, schedules, notice: None })
}

/// A pause covers a queue when it names no repository or this one, and no base branch or this one.
pub fn pause_covers(p: &PauseRec, repo: &str, base: &str) -> bool {
    p.repo.as_deref().is_none_or(|r| r.eq_ignore_ascii_case(repo)) && p.base.as_deref().is_none_or(|b| b == base)
}

pub fn frozen_text(f: &Freeze) -> String {
    match f.ends {
        Some(e) => format!("frozen: {} (until {})", f.reason, rfc3339(e)),
        None => format!("frozen: {} (until someone removes the freeze)", f.reason),
    }
}

fn window_text(r: &Rule, opens: Option<u64>) -> String {
    match opens {
        Some(t) => format!("waiting_schedule: the merge window of {} is closed, it opens {}", r.name, rfc3339(t)),
        None => format!("waiting_schedule: the merge window of {} is closed and does not open again", r.name),
    }
}

/// For each of these pull requests that may not land at `now`, why not. `issue` is the reason a
/// freezing issue gave (it holds back every pull request). A missing row cannot
/// establish that a member is outside a freeze or schedule.
///
/// The cost is one look at each pull request against the freezes in force and the rule that
/// governs it, and one arithmetic step per rule that is asked (when its window opens), however
/// many pull requests and authors there are.
pub fn stops(rules: &Rules, issue: Option<&str>, facts: &BTreeMap<u64, Facts>, prs: &[u64], now: u64) -> Stops {
    let mut out = Stops::new();
    if let Some(why) = issue {
        out.extend(prs.iter().map(|n| (*n, Stop::Frozen(why.to_string()))));
        return out;
    }
    let active: Vec<(&Freeze, String)> = rules.freezes.iter().filter(|f| f.active(now)).map(|f| (f, frozen_text(f))).collect();
    if active.is_empty() && rules.schedules.is_empty() {
        return out;
    }
    // Per rule, asked once: None while not asked, then None (open) or the words of the closed window.
    let mut closed: Vec<Option<Option<String>>> = vec![None; rules.schedules.len()];
    for n in prs {
        let Some(f) = facts.get(n) else {
            out.insert(*n, Stop::Frozen(format!("frozen: could not read #{n} to check freezes and merge windows")));
            continue;
        };
        if let Some((_, text)) = active.iter().find(|(fr, _)| fr.holds_back(f)) {
            out.insert(*n, Stop::Frozen(text.clone()));
        } else if let Some(i) = rules.schedules.iter().position(|r| r.scope.matches(f)) {
            let r = &rules.schedules[i];
            let text = closed[i].get_or_insert_with(|| (!r.window.holds(now)).then(|| window_text(r, r.window.next_open(now))));
            if let Some(t) = text {
                out.insert(*n, Stop::Window(t.clone()));
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::schedule::to_utc;

    fn paris(y: i64, mo: i64, d: i64, h: i64, mi: i64) -> u64 {
        to_utc(&Zone::parse("Europe/Paris").unwrap(), y, mo, d, h, mi, 0).unwrap()
    }

    fn facts(entries: &[(u64, &[&str], &str)]) -> BTreeMap<u64, Facts> {
        entries.iter().map(|(n, l, a)| (*n, Facts { base: "main".into(), author: a.to_string(), labels: l.iter().map(|x| x.to_string()).collect(), ..Default::default() })).collect()
    }

    fn settings(toml: &str) -> Settings {
        toml::from_str(toml).unwrap()
    }

    fn pr(base: &str, author: &str, labels: &[&str]) -> Facts {
        Facts { base: base.into(), author: author.into(), labels: labels.iter().map(|l| l.to_string()).collect(), ..Default::default() }
    }

    #[test]
    fn a_freeze_is_active_between_its_instants_and_open_ended_when_they_are_left_out() {
        let set = settings("[[freeze]]\nreason = \"release\"\nstarts = \"2026-12-24T18:00\"\nends = \"2026-12-25T06:00\"\ntimezone = \"Europe/Paris\"\n");
        let r = rules_for(&set, &Book::default(), "o/r", "main").unwrap();
        let f = &r.freezes[0];
        assert_eq!((f.id.as_str(), f.starts, f.ends), ("config-1", Some(paris(2026, 12, 24, 18, 0)), Some(paris(2026, 12, 25, 6, 0))));
        assert!(!f.active(paris(2026, 12, 24, 17, 59)) && f.active(paris(2026, 12, 24, 18, 0)) && f.active(paris(2026, 12, 25, 5, 59)) && !f.active(paris(2026, 12, 25, 6, 0)), "the end is the first moment outside");
        let open = rules_for(&settings("[[freeze]]\nreason = \"until further notice\"\n"), &Book::default(), "o/r", "main").unwrap();
        assert!(open.freezes[0].active(0) && open.freezes[0].active(u64::MAX / 2));
        assert_eq!(frozen_text(&open.freezes[0]), "frozen: until further notice (until someone removes the freeze)");
        assert_eq!(frozen_text(f), "frozen: release (until 2026-12-25T05:00:00Z)");
    }

    #[test]
    fn a_scope_is_every_field_it_names_and_an_exception_is_every_field_it_names() {
        let set = settings("[[freeze]]\nreason = \"release\"\nbase = [\"main\", \"release/*\"]\nlabels = [\"release\", \"rc\"]\nwithout_authors = [\"bot\"]\nexcept = { labels = [\"hotfix\", \"urgent\"], authors = [\"alice\"] }\n");
        let r = rules_for(&set, &Book::default(), "o/r", "main").unwrap();
        let f = &r.freezes[0];
        assert!(f.holds_back(&pr("main", "bob", &["release"])) && f.holds_back(&pr("release/1.2", "bob", &["rc"])), "a list fits when one entry does");
        assert!(!f.holds_back(&pr("dev", "bob", &["release"])), "outside the base globs");
        assert!(!f.holds_back(&pr("main", "bob", &["docs"])), "none of the labels");
        assert!(!f.holds_back(&pr("main", "bot", &["release"])), "an author that is left out");
        assert!(f.holds_back(&pr("main", "bob", &["release", "hotfix"])), "one field of the exception is not enough");
        assert!(f.holds_back(&pr("main", "alice", &["release"])), "nor is the other");
        assert!(!f.holds_back(&pr("main", "ALICE", &["release", "Urgent"])), "both fields together let it through, whatever the case");
        // No scope: every pull request. No exception written: nobody is excepted.
        let all = rules_for(&settings("[[freeze]]\nreason = \"x\"\n"), &Book::default(), "o/r", "main").unwrap();
        assert!(all.freezes[0].holds_back(&pr("any", "anyone", &["hotfix"])));
        let without = rules_for(&settings("[[freeze]]\nreason = \"x\"\nwithout_labels = [\"hotfix\"]\n"), &Book::default(), "o/r", "main").unwrap();
        assert!(without.freezes[0].holds_back(&pr("main", "a", &[])) && !without.freezes[0].holds_back(&pr("main", "a", &["HotFix"])));
    }

    #[test]
    fn labels_in_a_scope_are_compared_the_way_the_rest_of_the_queue_compares_them() {
        // Not only ASCII: a scope that names `Überholt` fits a pull request labelled `überholt`, as
        // `same_label` says for the listing and the feed.
        let set = settings("[[freeze]]\nreason = \"x\"\nlabels = [\"Überholt\"]\nexcept = { labels = [\"HOTFIX-Δ\"] }\n");
        let f = &rules_for(&set, &Book::default(), "o/r", "main").unwrap().freezes[0];
        assert!(f.holds_back(&pr("main", "a", &["überholt"])) && !f.holds_back(&pr("main", "a", &["other"])));
        assert!(!f.holds_back(&pr("main", "a", &["Überholt", "hotfix-δ"])), "the exception, in the other case");
        assert!(same_label("Überholt", "überholt"));
    }

    #[test]
    fn branch_globs_match_with_star_and_question_mark_and_never_blow_up() {
        for (p, t, want) in [("main", "main", true), ("main", "Main", false), ("release/*", "release/1.2", true), ("release/*", "release/", true), ("release/*", "hotfix/1", false), ("*", "", true), ("*-x", "a-b-x", true), ("a*b*c", "a--b--c", true), ("a*b*c", "a--c", false), ("v?.0", "v1.0", true), ("v?.0", "v10.0", false), ("?", "", false), ("", "", true), ("", "a", false), ("*\u{e9}", "caf\u{e9}", true)] {
            assert_eq!(glob(p, t), want, "{p:?} against {t:?}");
        }
        // A pattern made to make a matcher backtrack for ever answers at once.
        let started = std::time::Instant::now();
        assert!(!glob(&"a*".repeat(500), &"a".repeat(499)));
        assert!(!glob(&format!("{}b", "*a".repeat(300)), &"a".repeat(5000)));
        assert!(started.elapsed().as_millis() < 2000, "{:?}", started.elapsed());
    }

    #[test]
    fn freezes_and_schedules_name_their_repositories_and_the_pause_its_scope() {
        let set = settings("[[freeze]]\nreason = \"a\"\nrepos = [\"o/r\"]\n[[freeze]]\nreason = \"b\"\nrepos = [\"o/other\"]\n[[freeze]]\nreason = \"c\"\n");
        let r = rules_for(&set, &Book::default(), "O/R", "main").unwrap();
        assert_eq!(r.freezes.iter().map(|f| f.reason.as_str()).collect::<Vec<_>>(), vec!["a", "c"]);
        let pause = |repo: Option<&str>, base: Option<&str>, since: u64| PauseRec { repo: repo.map(str::to_string), base: base.map(str::to_string), reason: format!("p{since}"), since };
        let book = Book { pauses: vec![pause(Some("o/other"), None, 1), pause(None, Some("dev"), 2), pause(Some("o/r"), Some("main"), 3), pause(None, None, 4)], ..Book::default() };
        // The oldest pause that covers the queue is the one named.
        assert_eq!(rules_for(&Settings::default(), &book, "o/r", "main").unwrap().pause.unwrap().reason, "p3");
        assert_eq!(rules_for(&Settings::default(), &book, "o/r", "dev").unwrap().pause.unwrap().reason, "p2");
        assert_eq!(rules_for(&Settings::default(), &book, "x/y", "main").unwrap().pause.unwrap().reason, "p4");
        assert!(rules_for(&Settings::default(), &Book::default(), "o/r", "main").unwrap().pause.is_none());
    }

    #[test]
    fn a_config_that_cannot_be_read_says_which_entry_and_what_is_wrong() {
        let bad = |toml: &str| check_settings(&settings(toml)).unwrap_err();
        assert!(bad("[[freeze]]\n").contains("queue.freeze #1: needs a `reason`"));
        assert!(bad("[[freeze]]\nreason = \"x\"\ntimezone = \"Mars/Olympus\"\n").contains("queue.freeze #1.timezone: unknown time zone"));
        assert!(bad("[[freeze]]\nreason = \"x\"\nstarts = \"soon\"\n").contains("queue.freeze #1.starts"));
        assert!(bad("[[freeze]]\nreason = \"x\"\nstarts = \"2026-02-30\"\n").contains("queue.freeze #1.starts"), "an impossible date");
        assert!(bad("[[freeze]]\nreason = \"x\"\nends = \"2026-13-01\"\n").contains("queue.freeze #1.ends"));
        assert!(bad("[[freeze]]\nreason = \"x\"\nstarts = \"2026-12-25\"\nends = \"2026-12-24\"\n").contains("`ends` is not after `starts`"));
        assert!(bad("[[freeze]]\nreason = \"x\"\nstarts = \"2026-12-25\"\nends = \"2026-12-25\"\n").contains("`ends` is not after `starts`"));
        assert!(bad("[[freeze]]\nreason = \"x\"\nlabels = []\n").contains("queue.freeze #1.labels: is empty"));
        assert!(bad("[[freeze]]\nreason = \"x\"\nauthors = [\" \"]\n").contains("blank entry"));
        assert!(bad("[[freeze]]\nreason = \"x\"\nexcept = {}\n").contains("`except`: names no field") || bad("[[freeze]]\nreason = \"x\"\nexcept = {}\n").contains("except: names no field"));
        assert!(bad("[[freeze]]\nreason = \"x\"\nrepos = [\"norepo\"]\n").contains("is not owner/name"));
        assert!(bad("[[schedule]]\n").contains("queue.schedule #1: has no window"));
        assert!(bad("[[schedule]]\nname = \"x\"\nlabels = [\"a\"]\n").contains("has no window"), "a scope is not a window");
        assert!(bad("[[schedule]]\ndays = \"Someday\"\n").contains("queue.schedule #1.days: `Someday` is not a day"));
        assert!(bad("[[schedule]]\ndays = []\n").contains("queue.schedule #1.days: `days` is empty"));
        assert!(bad("[[schedule]]\nhours = \"9-17\"\n").contains("queue.schedule #1.hours"));
        assert!(bad("[[schedule]]\nhours = \"09:00-09:00\"\n").contains("same time"));
        assert!(bad("[[schedule]]\ndays = \"Mon\"\ntimezone = \"Mars/Olympus\"\n").contains("queue.schedule #1.timezone: unknown time zone"));
        assert!(bad("[[schedule]]\nstarts = \"2026-12-25\"\nends = \"2026-12-24\"\n").contains("`ends` is not after `starts`"));
        assert!(bad("[[schedule]]\nstarts = \"2026-02-30\"\n").contains("queue.schedule #1.starts"));
        assert!(bad("[[schedule]]\ndays = \"Sat\"\nstarts = \"2026-12-14\"\nends = \"2026-12-18\"\n").contains("the window never opens"), "Monday to Thursday has no Saturday");
        assert!(bad("[[schedule]]\nhours = \"09:00-10:00\"\nstarts = \"2026-12-14T11:00\"\nends = \"2026-12-14T12:00\"\n").contains("the window never opens"));
        assert!(bad("[[schedule]]\nbase = [\"main\"]\nhours = \"09:00-17:00\"\nlabels = []\n").contains("labels: is empty"));
        for ok in ["", "[[schedule]]\ndays = \"Mon-Fri\"\n", "[[schedule]]\nhours = \"22:00-02:00\"\n", "[[schedule]]\nstarts = \"2026-12-24T18:00\"\nends = \"2026-12-26\"\n", "[[schedule]]\ndays = [\"Sat\"]\nstarts = \"2026-12-14\"\nends = \"2026-12-21\"\n", "[[schedule]]\nends = \"2020-01-01\"\n"] {
            assert!(check_settings(&settings(ok)).is_ok(), "{ok}: {:?}", check_settings(&settings(ok)));
        }
    }

    #[test]
    fn a_closed_window_stops_only_the_pull_requests_its_rule_governs() {
        let set = settings(
            "[[schedule]]\nname = \"deps\"\nauthors = [\"dependabot[bot]\"]\nwithout_labels = [\"hotfix\"]\ndays = \"Mon-Fri\"\nhours = \"09:00-11:00\"\ntimezone = \"Europe/Paris\"\n[[schedule]]\nname = \"rest\"\ndays = \"Mon-Sun\"\n",
        );
        let rules = rules_for(&set, &Book::default(), "o/r", "main").unwrap();
        let f = facts(&[(21, &[], "dependabot[bot]"), (22, &[], "alice"), (23, &["hotfix"], "dependabot[bot]")]);
        let sat = paris(2026, 12, 19, 10, 0);
        let s = stops(&rules, None, &f, &[21, 22, 23], sat);
        assert_eq!(s.keys().copied().collect::<Vec<_>>(), vec![21], "alice's falls under the rule that is always open; the hotfix is not governed by the first rule");
        assert_eq!(s[&21].why(), "waiting_schedule: the merge window of deps is closed, it opens 2026-12-21T08:00:00Z");
        // Inside the window nothing is stopped; at its end the stop is back.
        assert!(stops(&rules, None, &f, &[21, 22, 23], paris(2026, 12, 15, 10, 59) + 59).is_empty());
        assert_eq!(stops(&rules, None, &f, &[21], paris(2026, 12, 15, 11, 0)).len(), 1);
    }

    #[test]
    fn the_first_rule_a_pull_request_meets_is_the_only_one_that_governs_it() {
        let set = settings("[[schedule]]\nname = \"first\"\nlabels = [\"a\"]\ndays = \"Mon-Sun\"\n[[schedule]]\nname = \"second\"\ndays = \"Mon-Fri\"\n");
        let rules = rules_for(&set, &Book::default(), "o/r", "main").unwrap();
        let sat = paris(2026, 12, 19, 10, 0);
        let s = stops(&rules, None, &facts(&[(1, &["a"], "x"), (2, &[], "x")]), &[1, 2], sat);
        assert_eq!(s.keys().copied().collect::<Vec<_>>(), vec![2]);
    }

    #[test]
    fn a_freeze_comes_before_a_window_and_a_freezing_issue_holds_everyone() {
        let set = settings("[[freeze]]\nreason = \"release\"\nlabels = [\"release\"]\n[[schedule]]\ndays = \"Mon-Fri\"\nhours = \"09:00-11:00\"\ntimezone = \"Europe/Paris\"\n");
        let rules = rules_for(&set, &Book::default(), "o/r", "main").unwrap();
        let f = facts(&[(1, &["release"], "x"), (2, &[], "x")]);
        let sat = paris(2026, 12, 19, 10, 0);
        let s = stops(&rules, None, &f, &[1, 2], sat);
        assert!(matches!(&s[&1], Stop::Frozen(w) if w.starts_with("frozen: release")) && matches!(&s[&2], Stop::Window(_)));
        let issue = stops(&Rules::default(), Some("frozen by #9"), &f, &[1, 2], sat);
        assert_eq!(issue.values().map(Stop::why).collect::<Vec<_>>(), vec!["frozen by #9", "frozen by #9"]);
        // A freeze that has not begun, or has ended, stops nobody.
        let later = rules_for(&settings("[[freeze]]\nreason = \"x\"\nstarts = \"2030-01-01\"\n"), &Book::default(), "o/r", "main").unwrap();
        assert!(stops(&later, None, &f, &[1, 2], sat).is_empty());
    }

    #[test]
    fn a_window_that_opens_late_says_so_and_one_that_never_does_again_says_that() {
        let set = settings("[[schedule]]\nstarts = \"2030-01-01T00:00\"\nends = \"2030-01-02T00:00\"\n");
        let rules = rules_for(&set, &Book::default(), "o/r", "main").unwrap();
        let s = stops(&rules, None, &facts(&[(1, &[], "x")]), &[1], paris(2026, 12, 19, 10, 0));
        assert_eq!(s[&1].why(), "waiting_schedule: the merge window of schedule #1 is closed, it opens 2030-01-01T00:00:00Z");
        let over = stops(&rules, None, &facts(&[(1, &[], "x")]), &[1], to_utc(&Zone::UTC, 2030, 1, 2, 0, 0, 0).unwrap());
        assert!(over[&1].why().ends_with("is closed and does not open again"), "{}", over[&1].why());
        // Inside the span, and a minute before its end, it is open.
        assert!(stops(&rules, None, &facts(&[(1, &[], "x")]), &[1], to_utc(&Zone::UTC, 2030, 1, 1, 23, 59, 0).unwrap()).is_empty());
    }

    #[test]
    fn the_cost_of_the_stops_does_not_grow_with_the_number_of_distinct_authors_and_labels() {
        let set = settings("[[freeze]]\nreason = \"x\"\nlabels = [\"frozen\"]\n[[schedule]]\ndays = \"Mon-Fri\"\nhours = \"09:00-11:00\"\ntimezone = \"Europe/Paris\"\n");
        let rules = rules_for(&set, &Book::default(), "o/r", "main").unwrap();
        let n = 20_000u64;
        let f: BTreeMap<u64, Facts> = (1..=n).map(|i| (i, pr("main", &format!("author-{i}"), &[&format!("label-{i}")]))).collect();
        let prs: Vec<u64> = (1..=n).collect();
        let started = std::time::Instant::now();
        let s = stops(&rules, None, &f, &prs, paris(2026, 12, 19, 10, 0));
        assert_eq!(s.len(), n as usize);
        assert!(started.elapsed().as_millis() < 1000, "{n} pull requests took {:?}", started.elapsed());
    }
}
