//! What needs a person now, kept as a file of the state directory (`attention.json`) as well as in
//! the health issue. The issue goes through GitHub, so it says nothing when GitHub itself is the
//! trouble: a token that is refused, a config that cannot be reloaded, requests held back for
//! half an hour or more. This file is local: `ci-pool`, `ci-pool doctor` and the MCP `status` tool print it
//! first, and `[host] on_attention` can be told when an entry appears or clears.
//!
//! Pure: what is wanted now, what was kept, what changed between them. The supervisor decides what
//! is wanted (`supervisor/attend.rs`); the file is written whole through `util::write_atomic`.

use crate::util::{fmt_iso, parse_iso, write_atomic};
use serde_json::{json, Value};

pub const FILE: &str = "attention.json";

/// How old the file may be before a reader says the pool that wrote it is not running.
pub const STALE_SECS: u64 = 600;

/// One thing that needs a person, from when it started to need one.
#[derive(Clone, Debug, PartialEq)]
pub struct Entry {
    /// Stable while the cause lasts: the entry is announced once and reported gone once.
    pub key: String,
    /// Seconds since 1970.
    pub since: u64,
    pub message: String,
    pub fix: String,
}

/// What needs a person according to the pool's state now.
#[derive(Clone, Debug, PartialEq)]
pub struct Want {
    pub key: String,
    pub message: String,
    pub fix: String,
}

/// What changed between two passes: the entries to announce and the ones to say are gone.
#[derive(Debug, Default, PartialEq)]
pub struct Changes {
    pub appeared: Vec<Entry>,
    pub cleared: Vec<Entry>,
}

/// The entries after a pass at time `at`: what is still wanted keeps its `since` (and takes the
/// latest words), what is new starts at `at`, what is no longer wanted is gone. A key wanted twice
/// counts once.
pub fn reconcile(before: &[Entry], wanted: &[Want], at: u64) -> (Vec<Entry>, Changes) {
    let mut now: Vec<Entry> = Vec::new();
    let mut changes = Changes::default();
    for w in wanted {
        if now.iter().any(|e| e.key == w.key) {
            continue;
        }
        let since = match before.iter().find(|e| e.key == w.key) {
            Some(old) => old.since,
            None => {
                changes.appeared.push(Entry { key: w.key.clone(), since: at, message: w.message.clone(), fix: w.fix.clone() });
                at
            }
        };
        now.push(Entry { key: w.key.clone(), since, message: w.message.clone(), fix: w.fix.clone() });
    }
    changes.cleared = before.iter().filter(|e| !now.iter().any(|n| n.key == e.key)).cloned().collect();
    (now, changes)
}

pub fn path(state_dir: &str) -> String {
    format!("{state_dir}/{FILE}")
}

/// The file's content: when it was written and the entries.
pub fn to_json(entries: &[Entry], at: u64) -> Value {
    json!({"ts": fmt_iso(at), "entries": rows(entries)})
}

/// The entries of a file's content, and when it was written (0: not known). Anything that does not
/// read gives none.
pub fn from_json(v: &Value) -> (Vec<Entry>, u64) {
    let text = |e: &Value, k: &str| e[k].as_str().unwrap_or("").to_string();
    let entries = v["entries"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|e| Some(Entry { key: e["key"].as_str().filter(|k| !k.is_empty())?.to_string(), since: e["since"].as_str().and_then(parse_iso).unwrap_or(0), message: text(e, "message"), fix: text(e, "fix") }))
        .collect();
    (entries, v["ts"].as_str().and_then(parse_iso).unwrap_or(0))
}

/// The file of `state_dir`: its entries and when it was written. A file that is not there, or does
/// not read, holds none.
pub fn load(state_dir: &str) -> (Vec<Entry>, u64) {
    std::fs::read(path(state_dir)).ok().and_then(|b| serde_json::from_slice::<Value>(&b).ok()).map(|v| from_json(&v)).unwrap_or_default()
}

/// Writes the file whole (an empty list when nothing needs a person: the file is emptied, not removed).
pub fn save(state_dir: &str, entries: &[Entry], at: u64) -> std::io::Result<()> {
    write_atomic(path(state_dir), &serde_json::to_vec_pretty(&to_json(entries, at)).unwrap_or_default())
}

/// How long, in the words of the overview.
pub fn span(secs: u64) -> String {
    if secs >= 7200 {
        format!("{} h", secs / 3600)
    } else if secs >= 120 {
        format!("{} min", secs / 60)
    } else {
        format!("{secs} s")
    }
}

/// An entry as one reader says it, without its fix: `message (for 2 h)`.
pub fn what_of(e: &Entry, at: u64) -> String {
    format!("{} (for {})", e.message, span(at.saturating_sub(e.since)))
}

/// A list that was last written long ago is the list of a pool that is not running: said, so it is
/// not read as what is wrong now. Nothing when it is recent or was never written.
pub fn stale_note(written: u64, at: u64) -> Option<String> {
    (written > 0 && at.saturating_sub(written) > STALE_SECS).then(|| format!("this list was last written {} ago: the pool that kept it up to date is not running", span(at - written)))
}

/// The lines the overview prints first: one per entry, `needs a person: what (since when) | fix`,
/// and a note when the list is old. Nothing when nothing needs a person.
pub fn lines(entries: &[Entry], written: u64, at: u64) -> Vec<String> {
    let mut out: Vec<String> = entries.iter().map(|e| format!("needs a person: {} | {}", what_of(e, at), e.fix)).collect();
    if !out.is_empty() {
        out.extend(stale_note(written, at).map(|n| format!("({n})")));
    }
    out
}

/// The rows of a list of entries as `status.json` and `attention.json` keep them.
pub fn rows(entries: &[Entry]) -> Vec<Value> {
    entries.iter().map(|e| json!({"key": e.key, "since": fmt_iso(e.since), "message": e.message, "fix": e.fix})).collect()
}

/// What the hook is told for one change: (event, entry).
pub fn hook_calls(changes: &Changes) -> Vec<(&'static str, &Entry)> {
    changes.appeared.iter().map(|e| ("appeared", e)).chain(changes.cleared.iter().map(|e| ("cleared", e))).collect()
}

/// What a reader says of a pool whose config file does not load.
pub const CONFIG_UNLOADED: &str = "the config file does not load: the pool runs with the last one that did";

/// Where the supervisor says it runs: a small file beside the program, which a reader finds with no
/// config. The config can fail to load (a typo after an edit) while the supervisor goes on with the
/// last one that did, and the files that say so (`attention.json`, `status.json`) are in a directory
/// only that config names.
pub const RUN_RECORD: &str = "ci-pool-run.json";

/// What the record holds.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Running {
    /// The absolute path of the config file the supervisor was started with.
    pub config: String,
    pub state_dir: String,
    pub pid: u32,
    pub started: String,
}

/// A path as it is compared: slashes one way, no `\\?\` prefix, case folded (the paths are Windows').
pub fn normal(path: &str) -> String {
    path.replace('\\', "/").trim_start_matches("//?/").to_lowercase()
}

/// `path` made absolute (against the current directory), written with forward slashes.
pub fn absolute(path: &str) -> String {
    std::path::absolute(path).map(|p| p.to_string_lossy().replace('\\', "/")).unwrap_or_else(|_| path.replace('\\', "/"))
}

/// Where the record is: beside the program, as the default config is.
pub fn record_dir() -> std::path::PathBuf {
    std::env::current_exe().ok().and_then(|e| crate::config::home_dir(&e)).unwrap_or_else(|| ".".into())
}

/// Written at start by the supervisor, atomically.
pub fn write_record(dir: &std::path::Path, config: &str, state_dir: &str, pid: u32, at: u64) -> std::io::Result<()> {
    let r = Running { config: absolute(config), state_dir: absolute(state_dir), pid, started: fmt_iso(at) };
    write_atomic(dir.join(RUN_RECORD), &serde_json::to_vec_pretty(&r).unwrap_or_default())
}

/// The record in `dir`: none when the supervisor never started from there; an error when it is there and does not read.
pub fn read_record(dir: &std::path::Path) -> Result<Option<Running>, String> {
    match std::fs::read(dir.join(RUN_RECORD)) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("{RUN_RECORD}: {e}")),
        Ok(b) => serde_json::from_slice(&b).map(Some).map_err(|e| format!("{RUN_RECORD}: {e}")),
    }
}

/// The state directory of the supervisor that runs with the config file `config`, from its record:
/// only when the record names this file. Otherwise, what could not be matched and how to name it.
pub fn find_state(record: Result<Option<Running>, String>, config: &str) -> Result<String, String> {
    match record {
        Err(e) => Err(format!("where the pool keeps its files is not known: {e} (the supervisor writes it again at its next start)")),
        Ok(None) => Err(format!("where the pool keeps its files is not known: no {RUN_RECORD} beside the program, so no supervisor started from here")),
        Ok(Some(r)) if normal(&r.config) == normal(&absolute(config)) => Ok(r.state_dir),
        Ok(Some(r)) => Err(format!("the supervisor was started with the config {}, not {}: name that file with `--config {}`", r.config, absolute(config), r.config)),
    }
}

/// A text safe to expand in a command line of `cmd.exe` (`echo %CI_POOL_ATTENTION_MESSAGE%`) and in
/// the shells a script hands it to: what an interpreter reads as syntax (`& | < > ^ % ! "`, the quotes `'` and
/// the backtick, `$`, and the parentheses that close a block) is replaced, and so are line ends and NUL. A
/// script should quote the variables all the same.
pub fn plain(text: &str) -> String {
    text.chars()
        .map(|c| match c {
            '&' | '|' | '<' | '>' | '^' | '%' | '!' | '\n' | '\r' | '\0' | '"' | '\'' | '`' | '$' => ' ',
            '(' => '[',
            ')' => ']',
            c => c,
        })
        .collect()
}

/// The variables the hook inherits from the pool's environment, besides the ones the pool sets for it (`CI_POOL_ATTENTION_*`)
/// and the names a person lists (`[host] attention_env`). Everything else is not given to it: the hook is a command a
/// person wrote, and the pool's environment holds the GitHub token when the service was given one; a list of what
/// to keep out would be one name short, an allow-list is not.
pub const HOOK_INHERITS: [&str; 7] = ["PATH", "SystemRoot", "TEMP", "TMP", "USERPROFILE", "COMSPEC", "PATHEXT"];

/// Whether the hook gets the variable `name` (names compare without regard to case, as on Windows).
pub fn hook_inherits(name: &str, listed: &[String]) -> bool {
    name.to_ascii_uppercase().starts_with("CI_POOL_ATTENTION_") || HOOK_INHERITS.iter().any(|n| n.eq_ignore_ascii_case(name)) || listed.iter().any(|n| n.trim().eq_ignore_ascii_case(name))
}

/// What of an environment the hook gets (`hook_inherits`), in the order it came.
pub fn hook_environment(vars: impl IntoIterator<Item = (String, String)>, listed: &[String]) -> Vec<(String, String)> {
    vars.into_iter().filter(|(k, _)| hook_inherits(k, listed)).collect()
}

/// The environment the hook runs with for one change: the words, made plain (`plain`); nothing secret
/// is ever in an entry.
pub fn hook_env(event: &str, e: &Entry) -> Vec<(&'static str, String)> {
    vec![("CI_POOL_ATTENTION", event.to_string()), ("CI_POOL_ATTENTION_KEY", plain(&e.key)), ("CI_POOL_ATTENTION_MESSAGE", plain(&e.message)), ("CI_POOL_ATTENTION_FIX", plain(&e.fix)), ("CI_POOL_ATTENTION_SINCE", fmt_iso(e.since))]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn want(key: &str, msg: &str) -> Want {
        Want { key: key.into(), message: msg.into(), fix: "fix it".into() }
    }

    fn temp(tag: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("cipool-record-{tag}-{}-{}", std::process::id(), crate::util::now_ms()));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn where_the_supervisor_runs_is_found_without_a_config_and_only_for_the_file_it_names() {
        let d = temp("find");
        assert_eq!(read_record(&d), Ok(None));
        let cfg = d.join("conf").join("ci-pool.toml");
        write_record(&d, cfg.to_str().unwrap(), d.join("state").to_str().unwrap(), 4242, 1_800_000_000).unwrap();
        let r = read_record(&d).unwrap().unwrap();
        assert_eq!((r.pid, r.started.as_str()), (4242, "2027-01-15T08:00:00Z"));
        assert!(std::path::Path::new(&r.config).is_absolute() && r.state_dir.ends_with("/state"), "{r:?}");
        // The same file, said another way (case, slashes): its state directory.
        let again = cfg.to_str().unwrap().to_uppercase().replace('\\', "/");
        assert_eq!(find_state(read_record(&d), &again), Ok(r.state_dir.clone()));
        // Another file: what did not match and how to name the right one.
        let why = find_state(read_record(&d), &d.join("other.toml").to_string_lossy()).unwrap_err();
        assert!(why.contains("not ") && why.contains(&format!("`--config {}`", r.config)) && why.contains("other.toml"), "{why}");
        // No record, and a record that does not read.
        assert!(find_state(Ok(None), "x.toml").unwrap_err().contains("no supervisor started from here"));
        std::fs::write(d.join(RUN_RECORD), b"{not json").unwrap();
        assert!(find_state(read_record(&d), "x.toml").unwrap_err().contains("ci-pool-run.json"));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn an_entry_appears_once_keeps_its_start_and_is_gone_when_its_cause_is() {
        let (first, c) = reconcile(&[], &[want("a", "one"), want("b", "two")], 100);
        assert_eq!(first.iter().map(|e| (e.key.as_str(), e.since)).collect::<Vec<_>>(), vec![("a", 100), ("b", 100)]);
        assert_eq!((c.appeared.len(), c.cleared.len()), (2, 0));
        // Later: "a" lasts (new words, old start), "b" is gone, "c" is new.
        let (second, c) = reconcile(&first, &[want("a", "one, worse"), want("c", "three")], 200);
        assert_eq!(second.iter().map(|e| (e.key.as_str(), e.since, e.message.as_str())).collect::<Vec<_>>(), vec![("a", 100, "one, worse"), ("c", 200, "three")]);
        assert_eq!(c.appeared.iter().map(|e| e.key.as_str()).collect::<Vec<_>>(), vec!["c"]);
        assert_eq!(c.cleared.iter().map(|e| (e.key.as_str(), e.since)).collect::<Vec<_>>(), vec![("b", 100)]);
        // Nothing wanted: emptied, and every entry said gone.
        let (third, c) = reconcile(&second, &[], 300);
        assert!(third.is_empty() && c.appeared.is_empty() && c.cleared.len() == 2);
        // The same key twice counts once; the same wants again change nothing.
        let (once, c) = reconcile(&[], &[want("a", "x"), want("a", "y")], 5);
        assert_eq!((once.len(), c.appeared.len()), (1, 1));
        assert_eq!(reconcile(&once, &[want("a", "x")], 9).1, Changes::default());
    }

    #[test]
    fn the_file_round_trips_and_an_unreadable_one_holds_nothing() {
        let entries = vec![Entry { key: "github:token".into(), since: 1_800_000_000, message: "GitHub refuses the token".into(), fix: "run: gh auth login".into() }];
        let (back, ts) = from_json(&to_json(&entries, 1_800_000_050));
        assert_eq!((back, ts), (entries.clone(), 1_800_000_050));
        assert_eq!(from_json(&json!({"entries": "no"})), (vec![], 0));
        assert_eq!(from_json(&json!({"entries": [{"since": "x"}, {"key": ""}]})).0.len(), 0, "an entry without a key is not one");
        let d = std::env::temp_dir().join(format!("cipool-attention-{}-{}", std::process::id(), crate::util::now_ms()));
        std::fs::create_dir_all(&d).unwrap();
        let s = d.to_str().unwrap();
        assert_eq!(load(s), (vec![], 0), "no file: nothing needs a person");
        save(s, &entries, 1_800_000_050).unwrap();
        assert_eq!(load(s).0, entries);
        // Emptied when the cause clears: the file stays, with no entries.
        save(s, &[], 1_800_000_100).unwrap();
        assert_eq!(load(s), (vec![], 1_800_000_100));
        std::fs::write(path(s), b"{not json").unwrap();
        assert_eq!(load(s), (vec![], 0));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn the_overview_lines_say_what_how_long_and_what_to_do_and_when_the_list_is_old() {
        let e = vec![Entry { key: "k".into(), since: 1000, message: "the config cannot be reloaded".into(), fix: "ci-pool config validate".into() }];
        assert_eq!(lines(&e, 1000 + 3 * 3600 - 30, 1000 + 3 * 3600), vec!["needs a person: the config cannot be reloaded (for 3 h) | ci-pool config validate".to_string()]);
        assert_eq!(what_of(&e[0], 1000 + 90), "the config cannot be reloaded (for 90 s)");
        let old = lines(&e, 1000, 1000 + 3 * 3600);
        assert!(old.len() == 2 && old[1].contains("last written 3 h ago") && old[1].contains("not running"), "{old:?}");
        assert!(lines(&[], 1, 1_000_000).is_empty(), "an empty list prints nothing");
    }

    #[test]
    fn the_hook_hears_each_change_once_in_words() {
        let (now, c) = reconcile(&[], &[want("a", "one")], 100);
        let calls = hook_calls(&c);
        assert_eq!(calls.len(), 1);
        let env = hook_env(calls[0].0, calls[0].1);
        assert!(env.contains(&("CI_POOL_ATTENTION", "appeared".to_string())) && env.contains(&("CI_POOL_ATTENTION_KEY", "a".to_string())));
        let (_, c) = reconcile(&now, &[], 200);
        assert_eq!(hook_calls(&c).iter().map(|x| x.0).collect::<Vec<_>>(), vec!["cleared"]);
    }

    #[test]
    fn the_hook_inherits_what_is_listed_and_nothing_else_so_a_credential_under_any_name_stays_out() {
        // Before: a list of names that look like credentials was removed, and a token under another name (`MY_BOT`, `NPM_AUTH`,
        // `SSH_AGENT_SOCK`...) went through.
        let vars = ["PATH", "Path", "SystemRoot", "TEMP", "TMP", "USERPROFILE", "COMSPEC", "PATHEXT", "CI_POOL_ATTENTION_KEY", "GH_TOKEN", "GITHUB_TOKEN", "MY_BOT", "NPM_AUTH", "HTTPS_PROXY", "COMPUTERNAME", "gh_pat", "RUSTUP_HOME"];
        let all = |listed: &[String]| hook_environment(vars.iter().map(|n| (n.to_string(), format!("v-{n}"))), listed).into_iter().map(|(k, _)| k).collect::<Vec<_>>();
        assert_eq!(all(&[]), vec!["PATH", "Path", "SystemRoot", "TEMP", "TMP", "USERPROFILE", "COMSPEC", "PATHEXT", "CI_POOL_ATTENTION_KEY"]);
        // A person names what else the command needs (any case), and only that.
        assert_eq!(all(&["https_proxy".into(), " COMPUTERNAME ".into()]), vec!["PATH", "Path", "SystemRoot", "TEMP", "TMP", "USERPROFILE", "COMSPEC", "PATHEXT", "CI_POOL_ATTENTION_KEY", "HTTPS_PROXY", "COMPUTERNAME"]);
        assert!(!hook_inherits("GH_TOKEN", &[]) && !hook_inherits("CI_POOL_ATTENTIONX", &[]) && hook_inherits("ci_pool_attention_fix", &[]));
    }

    #[test]
    fn what_the_hook_reads_holds_nothing_the_command_interpreter_takes_for_syntax() {
        // Before: a key with a bar split `echo %CI_POOL_ATTENTION_KEY%` into two commands.
        let e = Entry { key: "reload|file".into(), since: 1_800_000_000, message: "line 7: `host.max_jobz`: unknown key | did you mean `host.max_jobs`? & \"more\"\r\n100% >x".into(), fix: "a|b".into() };
        for (name, v) in hook_env("appeared", &e) {
            assert!(!v.contains(['&', '|', '<', '>', '^', '%', '"', '\n', '\r']), "{name}: {v}");
        }
        assert_eq!(plain("a|b&c"), "a b c");
        // Before: `!` (delayed expansion) and the parentheses of a block went through.
        assert_eq!(plain("a!b (for 2 min)"), "a b [for 2 min]");
        assert!(!hook_env("appeared", &e).iter().any(|(_, v)| v.contains(['!', '(', ')'])));
        // Before: a shell the script hands the text to read `$(...)`, a backtick, `'` and NUL as syntax.
        assert_eq!(plain("a$(rm -rf x) `id` 'q' \"d\" z\0y"), "a [rm -rf x]  id   q   d  z y");
        let env = hook_env("cleared", &e);
        assert!(env.iter().all(|(_, v)| !v.contains(['\'', '`', '$', '\0'])), "{env:?}");
        assert!(env.iter().any(|(k, v)| *k == "CI_POOL_ATTENTION_MESSAGE" && v.contains("did you mean  host.max_jobs ?") && v.contains(" more ")));
    }
}
