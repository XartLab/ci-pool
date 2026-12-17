//! Checking a config file and describing it, both read off `Config` itself: the JSON Schema is
//! derived from the struct (so it cannot drift from it), and the validator walks that schema to
//! name the nearest known key for a misspelled one. `config::load` uses `validate` too, so
//! `ci-pool config validate`, `doctor` and the supervisor say the same thing.

use crate::config::{self, Config};
use serde_json::{Value, json};
use std::collections::BTreeMap;

pub mod retired;
use retired::Retired;

/// One thing wrong in a config file: where, what, and what to do about it.
#[derive(Debug, Clone, PartialEq)]
pub struct Problem {
    /// Dotted key path (`host.max_jobz`, `class[1].mem_mbb`); empty when the file as a whole.
    pub key: String,
    pub at: Option<usize>,
    pub message: String,
    pub fix: String,
}

impl Problem {
    pub fn line(&self) -> String {
        let at = self.at.map(|l| format!("line {l}: ")).unwrap_or_default();
        let key = if self.key.is_empty() { String::new() } else { format!("`{}`: ", self.key) };
        let fix = if self.fix.is_empty() { String::new() } else { format!(" | {}", self.fix) };
        format!("{at}{key}{}{fix}", self.message)
    }
}

/// The JSON Schema of the config file, derived from `Config`. Every key is optional because the
/// built-in defaults fill in what a file leaves out; a class entry needs its `repo`.
pub fn schema() -> Value {
    let mut v = serde_json::to_value(schemars::schema_for!(Config)).unwrap_or(Value::Null);
    strip_required(&mut v);
    v["title"] = json!("ci-pool configuration");
    if let Some(class) = v.pointer_mut("/$defs/Class") {
        class["required"] = json!(["repo"]);
    }
    v
}

fn strip_required(v: &mut Value) {
    match v {
        Value::Object(m) => {
            m.remove("required");
            m.values_mut().for_each(strip_required);
        }
        Value::Array(a) => a.iter_mut().for_each(strip_required),
        _ => {}
    }
}

/// Every problem of a config file's text, or none when it loads. Syntax first; then unknown keys
/// (all of them, each with the nearest known one); then what the rest of the loader refuses.
pub fn validate(text: &str) -> Vec<Problem> {
    validate_with(text, config::DEFAULTS)
}

pub fn validate_with(text: &str, defaults: &str) -> Vec<Problem> {
    validate_in(text, defaults, retired::TABLE)
}

/// `validate_with` with the table of retired keys given.
fn validate_in(text: &str, defaults: &str, table: &[Retired]) -> Vec<Problem> {
    let user: toml::Table = match toml::from_str(text) {
        Ok(t) => t,
        Err(e) => {
            let at = e.span().map(|s| text[..s.start.min(text.len())].matches('\n').count() + 1);
            return vec![Problem { key: String::new(), at, message: format!("not valid TOML: {}", e.message().trim()), fix: "fix the syntax at that line".into() }];
        }
    };
    let root = schema();
    let mut out = Vec::new();
    walk(&root, &root, &toml::Value::Table(user), "", text, table, &mut out);
    if out.is_empty() {
        match config::parse_with(text, defaults) {
            Err(e) => out.push(semantic(&e, text, &root)),
            #[cfg(not(windows))]
            Ok(_) => {}
            #[cfg(windows)]
            Ok(cfg) => {
                for (key, url) in [("queue.notify_url", &cfg.queue.notify_url), ("queue.notify_slack_url", &cfg.queue.notify_slack_url)] {
                    if merge_queue::webhook::is_github_api(url) {
                        out.push(Problem { key: key.into(), at: line_of(text, key), message: "a webhook cannot target the GitHub API".into(), fix: "use the URL of a webhook receiver".into() });
                    }
                }
                if let Err(found) = merge_queue::rules::compile(&cfg.queue) {
                    out.extend(found.iter().map(|p| condition_problem(p, text)));
                }
            }
        }
    }
    out
}

/// What is valid in a config file but does not take effect (a `[queue]` section while `enabled = false`).
pub fn notes(text: &str) -> Vec<String> {
    let Ok(c) = config::parse_with(text, config::DEFAULTS) else { return Vec::new() };
    let mut out = Vec::new();
    if !c.queue.enabled && c.queue != queue_settings::Settings::default() {
        out.push("`[queue]` sets values but `enabled = false`: `ci-pool queue` only reports, and nothing in that section takes effect until it is `true`".to_string());
    }
    out
}

#[cfg(windows)]
/// A requirement or protection the queue cannot use, under its key (`queue.enter.paths[1]`) and on
/// the line of the list it is in (an entry of an inline list has no line of its own).
fn condition_problem(p: &merge_queue::rules::Problem, text: &str) -> Problem {
    let key = format!("queue.{}", p.key);
    let list = key.rsplit_once('[').filter(|(_, n)| n.ends_with(']') && n[..n.len() - 1].chars().all(|c| c.is_ascii_digit())).map_or(key.as_str(), |(l, _)| l);
    let (message, fix) = p.message.split_once(" | ").map_or((p.message.as_str(), "change the setting as the message says"), |(m, f)| (m, f));
    Problem { at: line_of(text, list).or_else(|| line_of(text, "queue")), key, message: message.to_string(), fix: fix.to_string() }
}

fn semantic(e: &str, text: &str, root: &Value) -> Problem {
    let known = all_paths(root);
    let from_serde = e.split("for key `").nth(1).and_then(|r| r.split('`').next()).map(str::to_string);
    let first = e.split_whitespace().next().unwrap_or("").trim_end_matches(',').to_string();
    let key = from_serde.or_else(|| known.iter().any(|(p, _)| *p == first).then_some(first)).unwrap_or_default();
    Problem { at: if key.is_empty() { None } else { line_of(text, &key) }, key, message: e.to_string(), fix: "change the value as the message says".into() }
}

/// The schema nodes a value may be described by: the node itself (references followed) and the
/// members of an `anyOf`/`oneOf`/`allOf` (an optional key is `anyOf [T, null]`).
fn nodes<'a>(root: &'a Value, node: &'a Value) -> Vec<&'a Value> {
    let mut n = node;
    if let Some(name) = n.get("$ref").and_then(Value::as_str).and_then(|r| r.strip_prefix("#/$defs/"))
        && let Some(t) = root.pointer(&format!("/$defs/{name}"))
    {
        n = t;
    }
    let mut out = vec![n];
    for k in ["anyOf", "oneOf", "allOf"] {
        if let Some(a) = n.get(k).and_then(Value::as_array) {
            for m in a {
                out.extend(nodes(root, m));
            }
        }
    }
    out
}

fn walk(root: &Value, node: &Value, val: &toml::Value, path: &str, text: &str, table: &[Retired], out: &mut Vec<Problem>) {
    let join = |k: &str| if path.is_empty() { k.to_string() } else { format!("{path}.{k}") };
    for n in nodes(root, node) {
        match val {
            toml::Value::Table(t) => {
                if let Some(props) = n.get("properties").and_then(Value::as_object) {
                    for (k, v) in t {
                        match props.get(k) {
                            Some(sub) => walk(root, sub, v, &join(k), text, table, out),
                            None => out.push(unknown(root, props, k, path, text, table)),
                        }
                    }
                    return;
                }
                if n.get("additionalProperties").is_some_and(Value::is_object) {
                    t.iter().for_each(|(k, v)| walk(root, &n["additionalProperties"], v, &join(k), text, table, out));
                }
            }
            toml::Value::Array(a) => {
                if let Some(items) = n.get("items") {
                    a.iter().enumerate().for_each(|(i, v)| walk(root, items, v, &format!("{path}[{i}]"), text, table, out));
                }
            }
            _ => {}
        }
    }
}

fn unknown(root: &Value, props: &serde_json::Map<String, Value>, k: &str, path: &str, text: &str, table: &[Retired]) -> Problem {
    let full = if path.is_empty() { k.to_string() } else { format!("{path}.{k}") };
    if let Some(fix) = retired::removed_fix(table, &full) {
        return Problem { at: line_of(text, &full), key: full, message: "removed key".into(), fix };
    }
    let near = props.keys().map(|c| (distance(k, c), c)).min().filter(|(d, c)| *d <= (k.len().max(c.len()) / 3).max(2));
    // The table the key sits in is not "elsewhere": `schedule` inside `[[queue.schedule]]` is not a key of `queue.schedule`.
    let inside = |p: &str| full.strip_prefix(p).is_some_and(|rest| rest.starts_with('.') || rest.starts_with('['));
    let elsewhere: Vec<String> = all_paths(root).into_iter().map(|(p, _)| p).filter(|p| p.rsplit('.').next() == Some(k) && *p != full && !inside(p)).collect();
    let others = || elsewhere.iter().map(|p| format!("`{p}`")).collect::<Vec<_>>().join(" or ");
    let fix = if let Some((_, c)) = near {
        format!("did you mean `{}`?", if path.is_empty() { c.to_string() } else { format!("{path}.{c}") })
    } else if !elsewhere.is_empty() && path.is_empty() {
        format!("`{k}` is a key of {}", others())
    } else {
        // Inside a table the keys that exist there are always named, as the way to find the right one.
        let mut names: Vec<&str> = props.keys().map(String::as_str).collect();
        let more = names.len().saturating_sub(16);
        names.truncate(16);
        let mut fix = format!("known keys here: {}{}", names.join(", "), if more > 0 { format!(", and {more} more (`ci-pool config schema` lists all)") } else { String::new() });
        if !elsewhere.is_empty() {
            fix.push_str(&format!("; `{k}` is also a key of {}", others()));
        }
        fix
    };
    Problem { at: line_of(text, &full), key: full, message: "unknown key".into(), fix }
}

/// Every key path the schema knows, with whether the key may be null (an optional field), arrays
/// of tables written `name[]`.
pub fn all_paths(root: &Value) -> Vec<(String, bool)> {
    fn go(root: &Value, node: &Value, path: &str, out: &mut Vec<(String, bool)>, depth: usize) {
        if depth > 6 {
            return;
        }
        for n in nodes(root, node) {
            if let Some(props) = n.get("properties").and_then(Value::as_object) {
                for (k, v) in props {
                    let p = if path.is_empty() { k.clone() } else { format!("{path}.{k}") };
                    out.push((p.clone(), nullable(root, v)));
                    go(root, v, &p, out, depth + 1);
                }
            }
            if let Some(items) = n.get("items") {
                go(root, items, &format!("{path}[]"), out, depth + 1);
            }
        }
    }
    let mut out = Vec::new();
    go(root, root, "", &mut out, 0);
    out
}

fn nullable(root: &Value, node: &Value) -> bool {
    nodes(root, node).iter().any(|n| n["type"] == "null" || n["type"].as_array().is_some_and(|t| t.iter().any(|x| x == "null")))
}

use queue_settings::template::distance;

/// The line (1-based) where a key path is written: `host.max_jobz`, `class[1].mem_mbb`, or a
/// table header itself.
pub fn line_of(text: &str, path: &str) -> Option<usize> {
    let mut table = String::new();
    let mut seen: BTreeMap<String, usize> = BTreeMap::new();
    for (i, l) in text.lines().enumerate() {
        let t = l.trim();
        if let Some(h) = t.strip_prefix("[[") {
            let name = h.split("]]").next().unwrap_or("").trim().to_string();
            let n = seen.entry(name.clone()).or_insert(0);
            table = format!("{name}[{n}]");
            *n += 1;
        } else if t.starts_with('[') {
            table = t.trim_matches(|c| c == '[' || c == ']').trim().to_string();
        } else if let Some((k, _)) = t.split_once('=') {
            let k = k.trim().trim_matches('"');
            let full = if table.is_empty() { k.to_string() } else { format!("{table}.{k}") };
            if full == path {
                return Some(i + 1);
            }
            continue;
        } else {
            continue;
        }
        if table == path {
            return Some(i + 1);
        }
    }
    None
}

/// One problem as a workflow command (`::error file=F,line=N::text`): a job that runs
/// `config validate --annotations` on a pull request that changes the file shows the problem on
/// the line of the change. The text is escaped the way workflow commands need.
pub fn annotation(level: &str, file: &str, p: &Problem) -> String {
    let prop = |s: &str| s.replace('%', "%25").replace('\r', "%0D").replace('\n', "%0A").replace(':', "%3A").replace(',', "%2C");
    let line = p.at.map(|l| format!(",line={l}")).unwrap_or_default();
    let text = p.line().replace('%', "%25").replace('\r', "%0D").replace('\n', "%0A");
    format!("::{level} file={}{line},title=ci-pool config::{text}", prop(file))
}

/// `ci-pool config validate [FILE...]`: exit 0 only when every file is valid.
#[cfg(windows)]
pub fn cmd_validate(files: &[String], annotations: bool) -> i32 {
    let mut bad = 0;
    // With no file named the config is looked for (beside the program, else the service's); with files nothing is looked up.
    let default = if files.is_empty() { vec![config::default_path(config::Needs::Reads)] } else { Vec::new() };
    for path in if files.is_empty() { &default[..] } else { files } {
        let text = match std::fs::read_to_string(path) {
            Ok(t) => t,
            Err(e) => {
                println!("FAIL {path}: cannot read: {e} | name the file: `ci-pool config validate FILE`");
                bad += 1;
                continue;
            }
        };
        let found = validate(&text);
        for p in &found {
            println!("FAIL {path}: {}", p.line());
            if annotations {
                println!("{}", annotation("error", path, p));
            }
        }
        if found.is_empty() {
            println!("PASS {path}: valid");
            for n in notes(&text) {
                println!("NOTE {path}: {n}");
            }
            if let Some(w) = missing_gh(&text) {
                println!("WARN {path}: {w}");
            }
            for w in retired::deprecations(retired::TABLE, &text) {
                println!("WARN {path}: {}", w.line());
                if annotations {
                    println!("{}", annotation("warning", path, &w));
                }
            }
        } else {
            println!("{} problem(s) in {path}", found.len());
            bad += 1;
        }
    }
    i32::from(bad > 0)
}

/// A warning when `[host] gh` names a full path that is not a file here.
pub fn missing_gh(text: &str) -> Option<String> {
    let g = text.parse::<toml::Table>().ok()?.get("host")?.get("gh")?.as_str()?.to_string();
    (!g.is_empty() && g != "gh" && !std::path::Path::new(&g).is_file()).then(|| format!("host.gh = {g:?} is not a file on this machine | run `ci-pool setup --gh <full path of gh.exe>`, or empty the key"))
}

#[cfg(windows)]
pub fn cmd_schema() -> i32 {
    println!("{}", serde_json::to_string_pretty(&schema()).unwrap_or_default());
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    fn keys(p: &[Problem]) -> Vec<&str> {
        p.iter().map(|x| x.key.as_str()).collect()
    }

    #[test]
    fn misspelled_action_variables_name_the_key_and_nearest_word() {
        for key in ["comment_on_conflict", "copy_body", "backport_title"] {
            let problems = validate(&format!("owners = ['me']\n[queue]\n{key} = '{{{{ aprovvers }}}}'"));
            assert_eq!(problems[0].key, format!("queue.{key}"));
            assert_eq!(problems[0].at, Some(3));
            assert!(problems[0].message.contains("aprovvers") && problems[0].message.contains("approvers"));
        }
    }

    #[test]
    fn queue_permissions_and_review_people_are_checked_before_commands_run() {
        for (key, value, invalid) in [
            ("commands_permission", "'wite'", "wite"),
            ("command_permissions", "{queue='triag'}", "triag"),
            ("dismiss_approvals", "['{{ authro }}']", "authro"),
            ("dismiss_change_requests", "['{{ merged_by }}']", "merged_by"),
        ] {
            let p = validate(&format!("owners=['example']\n[queue]\n{key}={value}"));
            assert_eq!(p[0].key, format!("queue.{key}"));
            assert_eq!(p[0].at, Some(3));
            assert!(p[0].message.contains(invalid));
        }
    }

    #[test]
    fn a_queue_section_that_is_not_enabled_is_said_not_to_take_effect() {
        assert!(validate("owners = [\"me\"]\n[queue]\ncomment_on_conflict = \"x\"\nreview_users = [\"a\"]\n").is_empty());
        assert!(notes("owners = [\"me\"]\n").is_empty());
        assert!(notes("owners = [\"me\"]\n[queue]\nbatch_max = 9\n")[0].contains("`enabled = false`"));
        assert!(notes("owners = [\"me\"]\n[queue]\nenabled = true\nbatch_max = 9\n").is_empty());
    }

    #[test]
    fn a_host_gh_that_is_not_a_file_is_a_warning_and_the_bare_name_is_not() {
        assert!(super::missing_gh("[host]\ngh = \"//nohost/none/gh.exe\"\n").is_some_and(|w| w.contains("not a file") && w.contains("setup --gh")));
        assert!(super::missing_gh("[host]\ngh = \"gh\"\n").is_none() && super::missing_gh("owners = []\n").is_none() && super::missing_gh("[host]\ngh = \"\"\n").is_none());
    }

    #[test]
    fn the_built_in_defaults_and_the_template_are_valid() {
        assert_eq!(validate(config::DEFAULTS), vec![]);
        assert_eq!(validate(include_str!("../deploy/template.toml")), vec![]);
    }

    #[test]
    fn a_notify_url_that_is_not_valid_is_never_printed_in_full_since_its_path_can_hold_a_token() {
        for url in ["hooks.example.invalid/services/T0/B0/SECRETTOKEN", "ftp://user:hunter2@hooks.example.invalid/services/SECRETTOKEN?k=SECRETTOKEN", "https://"] {
            let p = validate(&format!("owners = [\"me\"]\n[tests]\nnotify_url = \"{url}\"\n"));
            let said: String = p.iter().map(Problem::line).collect::<Vec<_>>().join("\n");
            if url != "https://" {
                assert!(!p.is_empty(), "{url}");
            }
            assert!(!said.contains("SECRETTOKEN") && !said.contains("hunter2"), "{said}");
        }
    }

    #[test]
    fn a_misspelled_key_names_the_nearest_known_one_and_its_line() {
        let p = validate("owners = [\"me\"]\n\n[host]\nmax_jobz = 3\n[queue]\nbatch_mx = 2\n");
        assert_eq!(keys(&p), ["host.max_jobz", "queue.batch_mx"]);
        assert_eq!(p[0].at, Some(4));
        assert_eq!(p[0].fix, "did you mean `host.max_jobs`?");
        assert_eq!(p[1].at, Some(6));
        assert_eq!(p[1].fix, "did you mean `queue.batch_max`?");
    }

    #[test]
    fn the_modes_that_land_untested_combinations_are_refused_without_scopes_and_the_fix_is_said() {
        let with = |q: &str| validate(&format!("owners = [\"me\"]\n[queue]\n{q}\n"));
        for mode in ["parallel", "isolated"] {
            let on = format!("mode = \"{mode}\"\nmax_parallel_checks = 3\n");
            // No scopes, and barrier files alone, name no part of the repository.
            for extra in ["", "[queue.scopes.barrier_files]\ninclude = [\"Cargo.lock\"]\n"] {
                let p = with(&format!("{on}{extra}"));
                assert_eq!(p.len(), 1, "{mode} {extra:?}: {p:?}");
                assert!(p[0].message.contains("queue.scopes.files") || p[0].message.contains("a files source"), "{}", p[0].message);
            }
            let p = with(&format!("{on}[queue.scopes.files.web]\ninclude = [\"web/**\"]\n"));
            assert!(p.is_empty(), "{p:?}");
        }
        let p = with("mode = \"parallel\"\nmax_parallel_checks = 3");
        assert_eq!((keys(&p), p[0].at), (vec!["queue.mode"], Some(3)), "the problem names its key and line: {p:?}");
        assert!(with("mode = \"serial\"").is_empty(), "the default mode needs nothing");
    }

    #[test]
    fn a_removed_key_is_refused_with_the_change_to_make_not_only_the_nearest_key() {
        use super::retired::{Retired, Stage};
        let table = [Retired { key: "host.max_job", stage: Stage::Removed, instead: "set `host.max_jobs`, one key for every job" }];
        let found = validate_in("[host]\nmax_job = 3\n", config::DEFAULTS, &table);
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!((found[0].key.as_str(), found[0].at, found[0].message.as_str()), ("host.max_job", Some(2), "removed key"));
        assert!(found[0].fix.contains("set `host.max_jobs`") && found[0].fix.contains("Removed"), "{:?}", found[0]);
        let plain = validate_in("[host]\nmax_job = 3\n", config::DEFAULTS, &[]);
        assert!(plain[0].fix.contains("did you mean"), "without an entry the nearest key is still named");
    }

    #[test]
    fn a_problem_is_written_as_a_workflow_command_with_its_file_and_line_and_the_text_escaped() {
        let p = &validate("[host]\nmax_jobz = 3\n")[0];
        let a = annotation("error", "conf/ci,pool.toml", p);
        assert!(a.starts_with("::error file=conf/ci%2Cpool.toml,line=2,title=ci-pool config::"), "{a}");
        assert!(a.contains("host.max_jobz") && a.contains("did you mean") && !a.contains('\n'), "{a}");
        let whole_file = Problem { key: String::new(), at: None, message: "100% bad\nsecond".into(), fix: String::new() };
        assert_eq!(annotation("warning", "a.toml", &whole_file), "::warning file=a.toml,title=ci-pool config::100%25 bad%0Asecond");
    }

    #[test]
    fn a_key_in_the_wrong_table_says_where_it_belongs() {
        let p = validate("max_jobs = 3\n");
        assert_eq!(p[0].fix, "`max_jobs` is a key of `host.max_jobs`");
        let p = validate("[[class]]\nrepo = \"o/x\"\nmem_mbb = 1\n");
        assert_eq!((p[0].key.as_str(), p[0].at), ("class[0].mem_mbb", Some(3)));
    }

    #[test]
    fn syntax_errors_have_their_line() {
        let p = validate("owners = [\"me\"]\nhost = = 2\n");
        assert_eq!(p.len(), 1);
        assert_eq!(p[0].at, Some(2));
    }

    #[cfg(windows)]
    #[test]
    fn webhook_validation_refuses_the_github_api_host() {
        for host in ["api.github.com", "API.GitHub.com.:443"] {
            let p = validate(&format!("[queue]\nnotify_url = \"https://{host}/secret\"\n"));
            assert_eq!(p.len(), 1, "{p:?}");
            assert_eq!((p[0].key.as_str(), p[0].at), ("queue.notify_url", Some(2)));
            assert!(!p[0].message.contains("secret"));
        }
        assert!(validate("[queue]\nnotify_url = \"https://hooks.example/api.github.com\"\n").is_empty());
    }

    #[cfg(windows)]
    #[test]
    fn a_requirement_that_cannot_be_used_is_reported_with_its_key_and_line() {
        let p = validate("[queue.enter]\nlabels = [\"a\"]\npaths = [\"src/{a\"]\n\n[queue.protections]\ntitle_regex = \"(?<=a)b\"\n");
        assert_eq!(p.len(), 2, "{p:?}");
        assert_eq!((p[0].key.as_str(), p[0].at), ("queue.enter.paths[0]", Some(3)), "{p:?}");
        assert!(p[0].message.contains("never closed"), "{p:?}");
        assert_eq!((p[1].key.as_str(), p[1].at), ("queue.protections.title_regex", Some(6)), "{p:?}");
    }

    #[cfg(windows)]
    #[test]
    fn auto_queue_without_an_entry_requirement_and_a_team_without_an_organization_are_refused() {
        let p = validate("[queue.protections]\nauto_queue = true\n");
        assert_eq!(p.len(), 1, "{p:?}");
        assert_eq!((p[0].key.as_str(), p[0].at), ("queue.protections.auto_queue", Some(2)), "{p:?}");
        assert!(p[0].message.contains("[queue.enter]"), "{p:?}");
        let p = validate("[queue.enter]\nauthors = [\"@core\"]\n");
        assert_eq!((p.len(), p[0].key.as_str()), (1, "queue.enter.authors[0]"), "{p:?}");
        assert!(p[0].message.contains("@org/team"), "{p:?}");
        assert!(validate("[queue.enter]\nauthors = [\"@org/core\", \"alice\"]\nchecks = [\"ci\", { name = \"lint\", app_id = 15368 }]\n").is_empty());
    }

    #[test]
    fn what_the_loader_refuses_is_reported_with_its_key_and_line() {
        let p = validate("[host]\npoll_threads = 0\n");
        assert_eq!(p.len(), 1);
        assert_eq!((p[0].key.as_str(), p[0].at), ("host.poll_threads", Some(2)));
        let p = validate("[host]\nmax_jobs = \"many\"\n");
        assert_eq!(p.len(), 1, "{p:?}");
    }

    #[test]
    fn a_merge_method_that_rebases_with_batches_of_more_than_one_is_refused_with_the_fix() {
        let p = validate("[queue]\nbatch_max = 3\nmerge_method = \"fast-forward\"\n");
        assert_eq!((p.len(), p[0].key.as_str(), p[0].at), (1, "queue.merge_method", Some(3)), "{p:?}");
        assert!(p[0].message.contains("set queue.batch_max = 1"), "{p:?}");
        assert!(validate("[queue]\nbatch_max = 1\nmerge_method = \"rebase\"\n").is_empty());
    }

    #[test]
    fn every_key_of_the_struct_is_in_the_schema_and_in_the_defaults_file() {
        // The schema is derived from `Config`, so a key of the struct is in it by construction.
        // The defaults file is the other list: a key the struct has and the file lacks is
        // either a missing default or an optional key (null in the schema).
        let root = schema();
        let defaults: toml::Table = toml::from_str(config::DEFAULTS).unwrap();
        let mut seen = std::collections::BTreeSet::new();
        fn paths(v: &toml::Value, path: &str, out: &mut std::collections::BTreeSet<String>) {
            match v {
                toml::Value::Table(t) => t.iter().for_each(|(k, v)| {
                    let p = if path.is_empty() { k.clone() } else { format!("{path}.{k}") };
                    out.insert(p.clone());
                    // `env` holds free-form names, which no schema lists.
                    if p != "env" {
                        paths(v, &p, out);
                    }
                }),
                toml::Value::Array(a) => {
                    // An empty list default (`rules = []`) has no element to show its fields in.
                    if a.is_empty() {
                        out.insert(format!("{path}[]<empty>"));
                    }
                    a.iter().for_each(|v| paths(v, &format!("{path}[]"), out))
                }
                _ => {}
            }
        }
        paths(&toml::Value::Table(defaults), "", &mut seen);
        let empty: Vec<String> = seen.iter().filter_map(|p| p.strip_suffix("[]<empty>")).map(str::to_string).collect();
        // The documented example of a workflow entry has to be a setting the queue accepts.
        let example = config::DEFAULTS.lines().find_map(|line| line.strip_prefix("# dispatch_on_landing = ")).unwrap();
        let entry: toml::Table = toml::from_str(&format!("dispatch_on_landing = {example}")).unwrap();
        let settings: queue_settings::Settings = entry.try_into().unwrap();
        settings.check_actions().unwrap();
        let in_schema: std::collections::BTreeSet<String> = all_paths(&root).into_iter().map(|(p, _)| p).collect();
        let missing_from_defaults: Vec<_> = all_paths(&root).into_iter().filter(|(p, null)| !null && !seen.contains(p) && !empty.iter().any(|e| p.starts_with(&format!("{e}[].")))).map(|(p, _)| p).collect();
        assert!(missing_from_defaults.is_empty(), "these keys exist in a section of src/config/ (for [queue]: merge-queue/settings/src/lib.rs) but have no value in deploy/defaults.toml: add `key = value` under the same table there: {missing_from_defaults:?}");
        let missing_from_schema: Vec<_> = seen.iter().filter(|p| !p.ends_with("<empty>") && !in_schema.contains(*p) && !p.starts_with("env.")).collect();
        assert!(missing_from_schema.is_empty(), "deploy/defaults.toml sets keys no section has: add the field to its section file in src/config/ (for [queue]: merge-queue/settings/src/lib.rs), or remove the line: {missing_from_schema:?}");
    }

    #[test]
    fn the_published_schema_is_the_one_the_struct_makes() {
        let published: Value = serde_json::from_str(include_str!("../deploy/ci-pool.schema.json")).expect("deploy/ci-pool.schema.json is JSON");
        assert_eq!(published, schema(), "a setting changed: regenerate the published schema with `ci-pool config schema > deploy/ci-pool.schema.json` (no other file changes for it)");
    }

    #[test]
    fn an_unknown_key_in_a_queue_schedule_names_the_keys_that_exist_there() {
        let text = crate::config::SAMPLE.replace("[env]", "[queue]\n[[queue.schedule]]\nname = \"x\"\nschedule = \"Mon-Fri 09:00-17:00\"\n[env]");
        let p = validate(&text);
        let fix = p.iter().find(|p| p.key.ends_with(".schedule")).map(|p| p.fix.clone()).unwrap_or_default();
        assert!(fix.contains("name") && fix.contains("repos") && !fix.contains("is a key of"), "{p:?}");
    }
}
