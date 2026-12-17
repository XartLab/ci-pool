//! The parts of the program and the one direction their uses may go.
//!
//! Every module belongs to one part. A part may use itself and the parts below it, except the
//! ones it names in `cannot_use`. A use against that is an error, unless its module edge is in
//! `tools/layering-baseline.txt`, which lists today's violations and only shrinks.

use std::collections::{BTreeMap, BTreeSet};

use crate::rusttext::{blank_noncode, path_uses, without_tests};
use crate::sources::{Line, Source};

pub const BASELINE: &str = "tools/layering-baseline.txt";
const TABLE: &str = "tests/layering/layering.rs (fn parts)";

/// One part. `rank` counts up from the bottom; parts of the same rank do not use each other.
pub struct Part {
    pub name: &'static str,
    /// Parts of different chains are never compared (the merge queue is a crate of its own).
    pub chain: &'static str,
    pub rank: u8,
    /// Modules of the part: a file name without `.rs` for the pool; `merge-queue::name` for the
    /// queue's crate.
    pub modules: &'static [&'static str],
    /// Lower parts it still must not use, with the reason in the design.
    pub cannot_use: &'static [&'static str],
}

/// The one table that says which module is in which part. A module that is missing fails the
/// check until a person puts it into a part.
pub fn parts() -> Vec<Part> {
    vec![
        Part { name: "base", chain: "pool", rank: 0, modules: &["util", "prog", "log", "sha", "caches", "lru", "paging", "ratelimit", "testrules", "exitcode"], cannot_use: &[] },
        Part { name: "config", chain: "pool", rank: 1, modules: &["config"], cannot_use: &[] },
        Part {
            name: "decide",
            chain: "pool",
            rank: 2,
            modules: &["sched", "topo", "peaks", "outcome", "supersede", "cieval", "admit", "flaky", "junit", "jobnote", "vitals", "confcheck", "simulate", "quarantine", "testhealth", "attention"],
            cannot_use: &[],
        },
        Part { name: "github", chain: "pool", rank: 3, modules: &["gh", "scaleset", "discover", "onboard", "token"], cannot_use: &[] },
        // The guest runs untrusted code: it never holds the GitHub token.
        Part { name: "guest", chain: "pool", rank: 4, modules: &["guest", "slot", "door", "domain", "gc", "session_scan", "stamp"], cannot_use: &["github"] },
        Part { name: "diagnose", chain: "pool", rank: 4, modules: &["diagnose", "note", "explain"], cannot_use: &[] },
        Part {
            name: "host",
            chain: "pool",
            rank: 5,
            modules: &["supervisor", "settings", "wsl", "winsys", "winslot", "setup", "upkeep", "health", "bench", "mcp", "testscmd", "update"],
            cannot_use: &[],
        },
        Part { name: "main", chain: "pool", rank: 6, modules: &["main", "cli", "cmd"], cannot_use: &[] },
        Part { name: "queue-core", chain: "queue", rank: 0, modules: &["merge-queue::core", "merge-queue::depends", "merge-queue::priority", "merge-queue::schedule", "merge-queue::scopes", "merge-queue::stacks", "merge-queue::method", "merge-queue::message", "merge-queue::sweep"], cannot_use: &[] },
        // What a base branch demands: recorded answers in, what holds a pull request out.
        Part { name: "queue-protect", chain: "queue", rank: 0, modules: &["merge-queue::protect"], cannot_use: &[] },
        // Comment commands and workflow actions: text and facts in, decisions and the calls to make out; no GitHub.
        Part { name: "queue-commands", chain: "queue", rank: 0, modules: &["merge-queue::actions", "merge-queue::commands", "merge-queue::issued", "merge-queue::owed", "merge-queue::switches"], cannot_use: &[] },
        // Settling a conflict by rule: rules and an abstract store of git objects in, a merged tree and words out. No GitHub.
        Part { name: "queue-conflict", chain: "queue", rank: 0, modules: &["merge-queue::conflict"], cannot_use: &[] },
        // What the queue writes on a pull request: built from what a step did (core), no GitHub.
        // What a pull request has to meet (typed settings), judged over the one plain struct of facts that lives in queue-core (`core::facts`, the freeze scopes read it too): no GitHub.
        Part { name: "queue-rules", chain: "queue", rank: 1, modules: &["merge-queue::rules"], cannot_use: &[] },
        // The one place besides the GitHub layer that names `queue-http`: webhooks are not GitHub requests but are made, held and limited the same way.
        Part { name: "queue-webhook", chain: "queue", rank: 0, modules: &["merge-queue::webhook"], cannot_use: &[] },
        Part { name: "queue-surface", chain: "queue", rank: 1, modules: &["merge-queue::surface"], cannot_use: &[] },
        Part { name: "queue-stats", chain: "queue", rank: 1, modules: &["merge-queue::events", "merge-queue::stats"], cannot_use: &[] },
        Part { name: "queue-prog", chain: "queue", rank: 0, modules: &["merge-queue::prog"], cannot_use: &[] },
        // What the queue tells people and other programs from its files and events: the views, the metrics, the notifications.
        Part { name: "queue-views", chain: "queue", rank: 2, modules: &["merge-queue::views", "merge-queue::metrics", "merge-queue::notify"], cannot_use: &[] },
        Part { name: "queue-io", chain: "queue", rank: 3, modules: &["merge-queue::files", "merge-queue::gh", "merge-queue::pass", "merge-queue::shown", "merge-queue::holds", "merge-queue::info", "merge-queue::keep", "merge-queue::lib", "merge-queue::live", "merge-queue::main", "merge-queue::who", "merge-queue::queue_loop"], cannot_use: &[] },
    ]
}

pub fn may_use(from: &Part, to: &Part) -> bool {
    from.name == to.name || (from.chain == to.chain && to.rank < from.rank && !from.cannot_use.contains(&to.name))
}

fn allowed_text(all: &[Part], from: &Part) -> String {
    let names: Vec<&str> = all.iter().filter(|p| p.name != from.name && may_use(from, p)).map(|p| p.name).collect();
    match names.as_slice() {
        [] => "itself".to_string(),
        [one] => (*one).to_string(),
        [init @ .., last] => format!("{} and {last}", init.join(", ")),
    }
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
enum Krate {
    Pool,
    Queue,
}

impl Krate {
    fn root_module(self) -> &'static str {
        match self {
            Krate::Pool => "main",
            Krate::Queue => "lib",
        }
    }
    fn qualify(self, module: &str) -> String {
        match self {
            Krate::Pool => module.to_string(),
            Krate::Queue => format!("merge-queue::{module}"),
        }
    }
}

/// The crate and the top-level module a source file belongs to (`src/a/b.rs` is module `a`).
fn locate(path: &str) -> Option<(Krate, String)> {
    let (krate, rest) = match path.strip_prefix("merge-queue/src/") {
        Some(r) => (Krate::Queue, r),
        None => (Krate::Pool, path.strip_prefix("src/")?),
    };
    let first = rest.split('/').next()?;
    Some((krate, first.strip_suffix(".rs").unwrap_or(first).to_string()))
}

/// A use that goes against the direction.
pub struct Violation {
    pub path: String,
    pub line: usize,
    pub target: String,
    pub edge: String,
    pub from_part: &'static str,
    pub allowed: String,
}

pub struct Scan {
    pub unknown: Vec<String>,
    pub violations: Vec<Violation>,
}

/// Reads every file's `crate::<module>` uses (test code left out) and sorts them into those that
/// follow the direction and those that do not.
pub fn scan(files: &[Source], all: &[Part]) -> Scan {
    let part_of = |qualified: &str| all.iter().find(|p| p.modules.contains(&qualified));
    let located: Vec<(&Source, Krate, String)> = files.iter().filter_map(|f| locate(&f.path).map(|(k, m)| (f, k, m))).collect();
    let known: BTreeSet<(Krate, &str)> = located.iter().map(|(_, k, m)| (*k, m.as_str())).collect();
    let mut unknown = BTreeSet::new();
    let mut violations = Vec::new();
    for (file, krate, module) in &located {
        let from_q = krate.qualify(module);
        let Some(from) = part_of(&from_q) else {
            unknown.insert(format!("{}: module `{module}` is in no part | add it to a part in the table in {TABLE}, so its dependencies are checked", file.path));
            continue;
        };
        let code = without_tests(&blank_noncode(&file.text));
        if *krate == Krate::Queue && module == "gh" {
            if let Some(line) = paging_loop(&code, &file.text) {
                unknown.insert(format!("{}:{line}: hand-written paging loop | use gh::paging::walk so a repeated page or too many requests stops the read", file.path));
            }
        }
        // The crate that holds the HTTP client and the rate limits: only the GitHub layer names it, so
        // that no other layer can make a request, whatever its own imports.
        if *krate == Krate::Queue && module != "gh" && module != "webhook" && names_word(&code, "queue_http") {
            unknown.insert(format!("{}: names `queue_http`, but only the GitHub layer (merge-queue/src/gh.rs and gh/) and merge-queue/src/webhook.rs may | go through a function of gh/ instead, so that every request is made where the rate limits are asked", file.path));
        }
        let mut uses = path_uses(&code, "crate::");
        if file.path == "merge-queue/src/main.rs" {
            uses.extend(path_uses(&code, "merge_queue::"));
        }
        for (line, target) in uses {
            let to_module = if known.contains(&(*krate, target.as_str())) { target.clone() } else { krate.root_module().to_string() };
            if to_module == *module {
                continue;
            }
            let to_q = krate.qualify(&to_module);
            let Some(to) = part_of(&to_q) else { continue };
            if may_use(from, to) {
                continue;
            }
            violations.push(Violation {
                path: file.path.clone(),
                line,
                target,
                edge: format!("{from_q} -> {to_q}"),
                from_part: from.name,
                allowed: allowed_text(all, from),
            });
        }
    }
    Scan { unknown: unknown.into_iter().collect(), violations }
}

/// Look inside production loops for REST page parameters, cursor reads or a page fetch.
/// The blanked source keeps offsets into the original string literals.
fn paging_loop(code: &str, raw: &str) -> Option<usize> {
    use crate::rusttext::{is_ident, line_of, matching};
    for keyword in ["loop", "while", "for"] {
        for (i, _) in code.match_indices(keyword) {
            let rest = &code[i + keyword.len()..];
            if code[..i].bytes().next_back().is_some_and(is_ident) || rest.bytes().next().is_some_and(is_ident) {
                continue;
            }
            let Some((head, _)) = rest.split_once('{') else { continue };
            if head.contains(';') || (keyword == "for" && !names_word(head, "in")) {
                continue;
            }
            let open = i + keyword.len() + head.len();
            let end = matching(code.as_bytes(), open);
            let body = &code[open..=end];
            let text = &raw[open..=end];
            let page_var = head.split_whitespace().next() == Some("page") && head.contains("..");
            let fetch = ["get_page", "fetch_page", "next_page", "has_next_page"].iter().any(|word| names_word(body, word));
            let request = ["get", "fetch", "ask", "call", "query", "query_num", "graphql"].iter().any(|word| names_word(body, word));
            let parameter = ["\"page\"", "?page=", "&page=", "\"after\"", "hasNextPage", "endCursor"].iter().any(|word| text.contains(word));
            if page_var || fetch || (request && parameter) {
                return Some(line_of(code, i));
            }
        }
    }
    None
}

/// Whether the code names this identifier as a whole word (`use x`, `x::y`, `use z as x` all do).
fn names_word(code: &str, word: &str) -> bool {
    let ident = |c: char| c.is_alphanumeric() || c == '_';
    code.match_indices(word).any(|(i, _)| !code[..i].chars().next_back().is_some_and(ident) && !code[i + word.len()..].chars().next().is_some_and(ident))
}

/// Every problem: modules in no part, uses against the direction that the baseline does not list,
/// and baseline lines that no longer match a use.
pub fn check(files: &[Source], all: &[Part], baseline: &[Line]) -> Vec<String> {
    let found = scan(files, all);
    let mut problems = found.unknown.clone();
    let mut listed: BTreeMap<&str, usize> = BTreeMap::new();
    for l in baseline {
        if !is_edge(&l.text) {
            problems.push(format!("{BASELINE}:{}: `{}` is not a module edge | write one `from -> to` per line, e.g. `sched -> supervisor`", l.no, l.text));
        } else if let Some(first) = listed.insert(l.text.as_str(), l.no) {
            problems.push(format!("{BASELINE}:{}: `{}` is listed twice (first on line {first}) | remove one of them", l.no, l.text));
        }
    }
    let violating: BTreeSet<&str> = found.violations.iter().map(|v| v.edge.as_str()).collect();
    for v in &found.violations {
        if !listed.contains_key(v.edge.as_str()) {
            problems.push(format!(
                "{}:{} uses crate::{}, but {} may use only {} | move the shared piece down, or pass it in as an argument; an old edge is listed in {BASELINE}: remove its line when you fix it",
                v.path, v.line, v.target, v.from_part, v.allowed
            ));
        }
    }
    for (edge, no) in &listed {
        if is_edge(edge) && !violating.contains(edge) {
            problems.push(format!("{BASELINE}:{no}: `{edge}` is no longer a use against the direction | remove the line: the baseline only shrinks, so a fixed edge must not stay listed"));
        }
    }
    problems
}

fn is_edge(text: &str) -> bool {
    match text.split_once(" -> ") {
        Some((a, b)) => !a.trim().is_empty() && !b.trim().is_empty() && !a.contains(' ') && !b.contains(' '),
        None => false,
    }
}

/// Today's violating edges, the text of the baseline file.
pub fn baseline_text(files: &[Source], all: &[Part]) -> String {
    let edges: BTreeSet<String> = scan(files, all).violations.into_iter().map(|v| v.edge).collect();
    edges.into_iter().map(|e| format!("{e}\n")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sources::{baseline_lines, src};

    fn fixture() -> Vec<Part> {
        vec![
            Part { name: "base", chain: "pool", rank: 0, modules: &["util"], cannot_use: &[] },
            Part { name: "config", chain: "pool", rank: 1, modules: &["config"], cannot_use: &[] },
            Part { name: "decide", chain: "pool", rank: 2, modules: &["sched", "peaks"], cannot_use: &[] },
            Part { name: "github", chain: "pool", rank: 3, modules: &["gh"], cannot_use: &[] },
            Part { name: "guest", chain: "pool", rank: 4, modules: &["slot"], cannot_use: &["github"] },
            Part { name: "diagnose", chain: "pool", rank: 4, modules: &["note"], cannot_use: &[] },
            Part { name: "host", chain: "pool", rank: 5, modules: &["supervisor"], cannot_use: &[] },
            Part { name: "main", chain: "pool", rank: 6, modules: &["main"], cannot_use: &[] },
            Part { name: "queue-core", chain: "queue", rank: 0, modules: &["merge-queue::core"], cannot_use: &[] },
            Part { name: "queue-io", chain: "queue", rank: 1, modules: &["merge-queue::gh", "merge-queue::lib"], cannot_use: &[] },
        ]
    }

    fn files(list: &[(&str, &str)]) -> Vec<Source> {
        let mut all = vec![
            src("src/util.rs", ""),
            src("src/config.rs", ""),
            src("src/sched.rs", ""),
            src("src/peaks.rs", ""),
            src("src/gh.rs", ""),
            src("src/slot.rs", ""),
            src("src/note.rs", ""),
            src("src/supervisor.rs", ""),
            src("src/main.rs", ""),
        ];
        for (path, text) in list {
            all.retain(|f| f.path != *path);
            all.push(src(path, text));
        }
        all
    }

    fn check_with(list: &[(&str, &str)], baseline: &str) -> Vec<String> {
        check(&files(list), &fixture(), &baseline_lines(baseline))
    }

    #[test]
    fn a_use_against_the_direction_is_caught_with_its_line_cause_and_fix() {
        let p = check_with(&[("src/sched.rs", "use crate::peaks;\n\nuse crate::supervisor::run;\n")], "");
        assert_eq!(p.len(), 1, "{p:?}");
        assert_eq!(
            p[0],
            "src/sched.rs:3 uses crate::supervisor, but decide may use only base and config | move the shared piece down, or pass it in as an argument; an old edge is listed in tools/layering-baseline.txt: remove its line when you fix it"
        );
    }

    #[test]
    fn uses_down_and_inside_a_part_pass() {
        let p = check_with(
            &[
                ("src/sched.rs", "use crate::{config, util, peaks};\n"),
                ("src/supervisor.rs", "use crate::sched; use crate::gh; use crate::note; use crate::slot; use crate::util;\n"),
                ("src/main.rs", "use crate::supervisor;\n"),
            ],
            "",
        );
        assert!(p.is_empty(), "{p:?}");
    }

    #[test]
    fn the_guest_never_uses_github_and_the_two_siblings_never_use_each_other() {
        let p = check_with(&[("src/slot.rs", "use crate::gh;\nuse crate::note;\n"), ("src/note.rs", "use crate::slot;\nuse crate::supervisor;\n")], "");
        assert_eq!(p.len(), 4, "{p:?}");
        let has = |start: &str| p.iter().any(|m| m.starts_with(start));
        assert!(has("src/slot.rs:1 uses crate::gh, but guest may use only base, config and decide |"), "{p:?}");
        assert!(has("src/slot.rs:2 uses crate::note, but guest may use only base, config and decide |"), "{p:?}");
        assert!(has("src/note.rs:1 uses crate::slot, but diagnose may use only base, config, decide and github |"), "{p:?}");
        assert!(has("src/note.rs:2 uses crate::supervisor, but diagnose may use only base, config, decide and github |"), "{p:?}");
    }

    #[test]
    fn a_listed_edge_passes_a_new_one_fails() {
        let list = [("src/sched.rs", "use crate::supervisor;\n"), ("src/peaks.rs", "use crate::gh;\n")];
        let p = check_with(&list, "sched -> supervisor\n");
        assert_eq!(p.len(), 1, "{p:?}");
        assert!(p[0].starts_with("src/peaks.rs:1 uses crate::gh"), "{p:?}");
    }

    #[test]
    fn a_stale_baseline_line_is_caught() {
        let p = check_with(&[("src/sched.rs", "use crate::config;\n")], "# old\nsched -> supervisor\n");
        assert_eq!(p.len(), 1, "{p:?}");
        assert!(p[0].starts_with("tools/layering-baseline.txt:2: `sched -> supervisor` is no longer a use against the direction | remove the line"), "{p:?}");
    }

    #[test]
    fn an_allowed_edge_in_the_baseline_is_stale_too() {
        let p = check_with(&[("src/sched.rs", "use crate::config;\n")], "sched -> config\n");
        assert_eq!(p.len(), 1, "{p:?}");
    }

    #[test]
    fn a_malformed_or_repeated_baseline_line_is_caught() {
        let list = [("src/sched.rs", "use crate::supervisor;\n")];
        let p = check_with(&list, "sched supervisor\nsched -> supervisor\nsched -> supervisor\n");
        assert_eq!(p.len(), 2, "{p:?}");
        assert!(p[0].contains("is not a module edge") && p[1].contains("is listed twice"), "{p:?}");
    }

    #[test]
    fn a_module_in_no_part_fails_and_says_where_to_add_it() {
        let p = check_with(&[("src/fresh.rs", "use crate::util;\n")], "");
        assert_eq!(p.len(), 1, "{p:?}");
        assert!(p[0].starts_with("src/fresh.rs: module `fresh` is in no part | add it to a part in the table in "), "{p:?}");
    }

    #[test]
    fn a_handwritten_paging_loop_in_gh_fails_layering() {
        for body in [
            r#"for n in 1.. { api.get(&path.query_num("page", n))?; }"#,
            r#"loop { let reply = net.graphql(query, &vars); if !reply["hasNextPage"] { break; } }"#,
            "while more { let rows = get_page(n)?; n += 1; }",
            "for page in 1..=MAX { let v = fetch(page)?; }",
            r#"while more { net.graphql(query, &json!({"after": cursor})); }"#,
        ] {
            let p = check_with(&[("merge-queue/src/gh/sample.rs", body)], "");
            assert!(p.iter().any(|problem| problem.contains("gh::paging")), "{body}: {p:?}");
        }
        let good = "for item in page { save(item); }\n#[cfg(test)] fn fake() { loop { get_page(n); } }";
        assert!(check_with(&[("merge-queue/src/gh/sample.rs", good)], "").is_empty());
        let fixture = r#"for (i, rows) in chunks.enumerate() { answers.push(format!("?per_page=100&page={i}")); }"#;
        assert!(check_with(&[("merge-queue/src/gh/sample.rs", fixture)], "").is_empty());
    }

    #[test]
    fn only_the_github_layer_names_the_http_crate() {
        let all = vec![
            Part { name: "core", chain: "queue", rank: 0, modules: &["merge-queue::core"], cannot_use: &[] },
            Part { name: "io", chain: "queue", rank: 2, modules: &["merge-queue::gh", "merge-queue::lib"], cannot_use: &[] },
        ];
        let files = vec![
            src("merge-queue/src/gh/http.rs", "use queue_http::Client;\n"),
            src("merge-queue/src/gh.rs", "pub use queue_http::{budget, clock};\n"),
            src("merge-queue/src/core/failing.rs", "use queue_http::Client;\n"),
            src("merge-queue/src/lib.rs", "use queue_http as q;\n"),
            src("merge-queue/src/core/mod.rs", "// queue_http is only a word in a comment\nfn queue_http_like() {}\n"),
        ];
        let found = scan(&files, &all);
        let mut who: Vec<&str> = found.unknown.iter().map(|u| u.split(':').next().unwrap()).collect();
        who.sort();
        assert_eq!(who, ["merge-queue/src/core/failing.rs", "merge-queue/src/lib.rs"]);
    }

    #[test]
    fn test_code_and_comments_do_not_count() {
        let text = "// crate::supervisor\nfn f() { let _ = \"crate::supervisor\"; }\n#[cfg(test)]\nmod tests { use crate::supervisor; }\n";
        assert!(check_with(&[("src/sched.rs", text)], "").is_empty());
    }

    #[test]
    fn an_item_of_the_crate_root_counts_as_a_use_of_the_root_module() {
        let p = check_with(&[("src/sched.rs", "fn f() { crate::dispatch(); }\n")], "");
        assert_eq!(p.len(), 1, "{p:?}");
        assert!(p[0].contains("uses crate::dispatch, but decide may use only base and config"), "{p:?}");
    }

    #[test]
    fn the_queue_crate_is_its_own_chain() {
        let mut all = files(&[]);
        all.push(src("merge-queue/src/core.rs", "use crate::gh;\n"));
        all.push(src("merge-queue/src/gh.rs", "use crate::core::Pr; use crate::Held;\n"));
        all.push(src("merge-queue/src/lib.rs", ""));
        all.push(src("merge-queue/src/main.rs", ""));
        let mut p = check(&all, &fixture(), &[]);
        p.retain(|m| !m.contains("is in no part"));
        assert_eq!(p.len(), 1, "{p:?}");
        assert!(p[0].starts_with("merge-queue/src/core.rs:1 uses crate::gh, but queue-core may use only itself"), "{p:?}");
    }

    #[test]
    fn the_real_table_gives_every_module_one_part_only() {
        let all = parts();
        let mut seen = BTreeSet::new();
        for p in &all {
            for m in p.modules {
                assert!(seen.insert(*m), "module `{m}` is in two parts");
            }
        }
    }
}
