use serde::Deserialize;
use std::collections::BTreeMap;

#[derive(Deserialize, schemars::JsonSchema, Clone, Debug)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// Accounts and organizations whose repositories are served when their workflows name the
    /// pool in `runs-on`. Found by the supervisor; nothing is registered by hand.
    #[serde(default)]
    pub owners: Vec<String>,
    #[serde(default)]
    pub repos: Vec<String>,
    /// Organizations served through one organization-level scale set each: every private
    /// repository of the organization can use the pool without being listed.
    #[serde(default)]
    pub orgs: Vec<String>,
    /// The one repository whose "CI health" issue every repository reports into. Unset: the
    /// report is only printed.
    #[serde(default)]
    pub health_repo: Option<String>,
    pub serve_labels: Vec<String>,
    pub implicit_labels: Vec<String>,
    pub state_dir: String,
    pub allow_forks: bool,
    pub public_repos: Vec<String>,
    pub public_events: Vec<String>,
    pub disk_watch: Vec<String>,
    pub host: Host,
    pub wsl: Wsl,
    pub gc: Gc,
    pub class: Vec<Class>,
    #[serde(default)]
    pub win: Win,
    #[serde(default)]
    pub explain: Explain,
    #[serde(default)]
    pub tests: Tests,
    pub env: BTreeMap<String, String>,
    /// The merge queue. It needs no list of repositories: it follows the `ready-to-merge` label
    /// in every repository of the owners.
    #[serde(default)]
    pub queue: Queue,
    /// Where new versions of the program come from, and whether they are installed by themselves.
    #[serde(default)]
    pub update: Update,
}

impl Config {
    /// The lock the supervisor of this install holds for as long as it lives. The one place the
    /// path is made: the supervisor takes it here, `ci-pool update` asks whether it is held here.
    pub fn lock_path(&self) -> String {
        format!("{}/ci-pool.lock", self.state_dir)
    }

    /// A file of the state directory the supervisor reads (`drain`, `stop`, `pause`...). The one
    /// place the path is made, for the supervisor and for whoever writes the marker.
    pub fn marker_path(&self, name: &str) -> String {
        format!("{}/{}", self.state_dir, name)
    }
}

mod class;
mod explain;
mod gc;
mod host;
mod queue;
mod test_results;
mod update;
mod win;
mod wsl;

pub use class::Class;
pub use explain::Explain;
pub use gc::Gc;
#[cfg_attr(not(windows), allow(unused_imports))]
pub use host::{gh_problem, Host};
pub use queue::{guest_copy, Queue};
pub use test_results::{masked as masked_address, scoped as test_scoped, Tests, MAX_GLOBS, MAX_RERUN_ATTEMPTS, SEEN_PER_REPO_DEFAULT, SEEN_PER_REPO_MAX};
pub use update::{Update, DEFAULT_REPO};
pub use win::Win;
pub use wsl::Wsl;

/// Every setting a config file leaves out.
pub const DEFAULTS: &str = include_str!("../../deploy/defaults.toml");

/// `over` on top of `base`: tables merge key by key, anything else is replaced. Classes merge by
/// (repo, label), so a file can change one class and keep the built-in others.
fn merge(base: &mut toml::Table, over: toml::Table) {
    for (k, v) in over {
        match (base.get_mut(&k), v) {
            (Some(toml::Value::Table(b)), toml::Value::Table(o)) => merge(b, o),
            (Some(toml::Value::Array(b)), toml::Value::Array(o)) if k == "class" => {
                let id = |c: &toml::Value| (c.get("repo").and_then(|x| x.as_str()).map(str::to_lowercase), c.get("label").and_then(|x| x.as_str()).map(str::to_lowercase));
                for c in o {
                    match b.iter_mut().find(|x| id(x) == id(&c)) {
                        Some(slot) => *slot = c,
                        None => b.push(c),
                    }
                }
            }
            (_, v) => {
                base.insert(k, v);
            }
        }
    }
}

/// What the tests use as defaults: none, so each sample says everything it relies on.
#[cfg(test)]
const BASE: &str = "";
#[cfg(not(test))]
const BASE: &str = DEFAULTS;

pub fn parse(text: &str) -> Result<Config, String> {
    parse_with(text, BASE)
}

pub fn parse_with(text: &str, defaults: &str) -> Result<Config, String> {
    let mut all: toml::Table = toml::from_str(defaults).map_err(|e| format!("built-in defaults: {e}"))?;
    merge(&mut all, toml::from_str(text).map_err(|e| e.to_string())?);
    let cfg: Config = all.try_into().map_err(|e: toml::de::Error| e.to_string())?;
    if !cfg.class.iter().any(|c| c.repo == "*" && c.label.is_none()) {
        return Err("config needs a class with repo = \"*\" and no label".into());
    }
    // Empty is fine: a freshly set up pool serves nothing until `ci-pool add`.
    if cfg.repos.iter().any(|r| r.matches('/').count() != 1) {
        return Err("repos must be owner/name entries".into());
    }
    if cfg.owners.iter().any(|o| o.is_empty() || !o.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')) {
        return Err("owners must be plain account or organization names".into());
    }
    if cfg.orgs.iter().any(|o| o.is_empty() || !o.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')) {
        return Err("orgs must be plain organization names".into());
    }
    cfg.wsl.check()?;
    cfg.queue.check()?;
    if let Some(e) = crate::quarantine::from_config(&cfg.tests.quarantine).1.first() {
        return Err(format!("tests.quarantine has an entry that does not read: {e}"));
    }
    if let Some(e) = crate::quarantine::skips_from_config(&cfg.tests.skip).1.first() {
        return Err(format!("tests.skip has an entry that does not read: {e}"));
    }
    cfg.tests.check()?;
    if !cfg.orgs.is_empty() && cfg.host.discovery != "scaleset" {
        return Err("orgs need host.discovery = \"scaleset\"".into());
    }
    for r in &cfg.repos {
        let owner = r.split('/').next().unwrap_or("");
        let public = cfg.public_repos.iter().any(|p| p.eq_ignore_ascii_case(r));
        if !public && cfg.orgs.iter().any(|o| o.eq_ignore_ascii_case(owner)) {
            return Err(format!("{r} is already served through orgs: remove it from repos, or list it in public_repos if it is public"));
        }
    }
    cfg.host.check()?;
    if let Some(e) = cfg.queue.landing_problem() {
        return Err(e);
    }
    cfg.queue.scopes.check()?;
    cfg.queue.check_actions()?;
    // The merge queue's scheduling: a combination that cannot work, and the syntax of its patterns
    // (the queue's own glob engine is only on the Windows half).
    #[cfg(windows)]
    merge_queue::schedule_problem(&cfg.queue)?;
    #[cfg(not(windows))]
    cfg.queue.schedule_problem()?;
    // A pull request from a fork is code from someone without write access. Its jobs run as a
    // user of their own that cannot become root, with their own home, work directory and
    // caches (slot.rs), which needs a mount view per job, and the supervisor has to know which
    // job is which before it starts a runner (scale set messages carry that).
    if cfg.allow_forks && (cfg.wsl.job_root.is_empty() || cfg.host.discovery != "scaleset") {
        return Err("allow_forks = true needs wsl.job_root (each job gets its own view of the files) and host.discovery = \"scaleset\"".into());
    }
    for c in &cfg.class {
        c.check(cfg.host.mem_budget_mb)?;
    }
    if cfg.public_repos.iter().any(|p| !cfg.repos.iter().any(|r| r.eq_ignore_ascii_case(p))) {
        return Err("public_repos entries must also be listed in repos".into());
    }
    let plain = |s: &str| !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
    if !plain(&cfg.wsl.scale_set) || cfg.class.iter().filter_map(|c| c.label.as_deref()).any(|l| !plain(l)) {
        return Err("wsl.scale_set and class labels must be plain names (letters, digits, - and _)".into());
    }
    cfg.gc.check()?;
    cfg.queue.check()?;
    cfg.check_queue()?;
    cfg.update.check()?;
    if cfg.env.iter().any(|(k, v)| k.is_empty() || k.contains('=') || v.chars().any(|c| c.is_whitespace() || c == '"')) {
        return Err("env keys must be plain and values must not contain whitespace or quotes".into());
    }
    Ok(cfg)
}

fn set_list(text: &str, key: &str, items: &[String], after: &str) -> Result<String, String> {
    let line = format!("{key} = [{}]", items.iter().map(|i| format!("\"{i}\"")).collect::<Vec<_>>().join(", "));
    let is = |l: &str, k: &str| l.trim_start().strip_prefix(k).map(|r| r.trim_start().starts_with('=')).unwrap_or(false);
    let mut out: Vec<String> = Vec::new();
    let mut done = false;
    for l in text.lines() {
        if !done && is(l, key) {
            if !l.trim_end().ends_with(']') {
                return Err(format!("{key} spans several lines: put it on one line first"));
            }
            out.push(line.clone());
            done = true;
        } else {
            out.push(l.to_string());
        }
    }
    if !done {
        // After its anchor when the file has one; otherwise ahead of the first table, where
        // top-level keys have to be.
        match out.iter().position(|l| is(l, after)) {
            Some(at) => out.insert(at + 1, line),
            None => {
                let at = out.iter().position(|l| l.trim_start().starts_with('[')).unwrap_or(out.len());
                out.insert(at, line);
                if at + 1 < out.len() {
                    out.insert(at + 1, String::new());
                }
            }
        }
    }
    Ok(out.join("\n") + "\n")
}

/// The config text with one more repository ("owner/name") or organization (bare name) in it.
/// The result is parsed before it is returned, so a file this writes always loads.
pub fn add_scope(text: &str, scope: &str, public: bool) -> Result<String, String> {
    let cfg = parse(text)?;
    let has = |v: &[String]| v.iter().any(|x| x.eq_ignore_ascii_case(scope));
    let mut out = text.to_string();
    if scope.contains('/') {
        if !has(&cfg.repos) {
            let mut v = cfg.repos.clone();
            v.push(scope.to_string());
            out = set_list(&out, "repos", &v, "repos")?;
        }
        if public && !has(&cfg.public_repos) {
            let mut v = cfg.public_repos.clone();
            v.push(scope.to_string());
            out = set_list(&out, "public_repos", &v, "repos")?;
        }
    } else {
        if public {
            return Err("--public is for a single repository: list each public repository of an organization by name".into());
        }
        if !has(&cfg.orgs) {
            let mut v = cfg.orgs.clone();
            v.push(scope.to_string());
            out = set_list(&out, "orgs", &v, "repos")?;
        }
    }
    parse(&out).map_err(|e| format!("adding {scope} would break the config: {e}"))?;
    Ok(out)
}

/// The config text with what discovery found written into it: the supervisor, the guest and
/// every command then read one complete file. Lists already in the text are kept and extended.
pub fn with_found(text: &str, repos: &[String], orgs: &[String], public: &[String]) -> Result<String, String> {
    let cfg = parse(text)?;
    let join = |old: &[String], new: &[String]| {
        let mut v = old.to_vec();
        for n in new {
            if !v.iter().any(|x| x.eq_ignore_ascii_case(n)) {
                v.push(n.clone());
            }
        }
        format!("[{}]", v.iter().map(|i| format!("\"{i}\"")).collect::<Vec<_>>().join(", "))
    };
    let is = |l: &str, k: &str| l.trim_start().strip_prefix(k).map(|r| r.trim_start().starts_with('=')).unwrap_or(false);
    // Top-level keys must come before the first table, so the three lists go to the top.
    let mut out = format!("repos = {}\norgs = {}\npublic_repos = {}\n", join(&cfg.repos, repos), join(&cfg.orgs, orgs), join(&cfg.public_repos, public));
    let mut top = true;
    for l in text.lines() {
        if l.trim_start().starts_with('[') {
            top = false;
        }
        if top && ["repos", "orgs", "public_repos"].iter().any(|k| is(l, k)) {
            if !l.trim_end().ends_with(']') {
                return Err("repos, orgs and public_repos must each be on one line".into());
            }
            continue;
        }
        out.push_str(l);
        out.push('\n');
    }
    parse(&out).map_err(|e| format!("what discovery found does not fit the config: {e}"))?;
    Ok(out)
}

/// The `gh` a config file names (`[host] gh`), empty for the one on `PATH`; read straight from the
/// file, so a file that does not load still says. Nothing is remembered.
#[cfg_attr(unix, allow(dead_code))]
pub fn gh_of(path: &str) -> String {
    std::fs::read_to_string(path).ok().and_then(|t| t.parse::<toml::Table>().ok()).and_then(|t| t.get("host")?.get("gh")?.as_str().map(str::to_string)).unwrap_or_default()
}

pub fn load(path: &str) -> Result<Config, String> {
    let text = std::fs::read_to_string(path).map_err(|e| {
        let hint = if e.kind() == std::io::ErrorKind::NotFound { missing_hint(path) } else { String::new() };
        format!("read {path}: {e}{hint}")
    })?;
    parse_file(path, &text)
}

/// `parse` for the text of the file `path`: a failure names every problem with its line and fix.
/// One validator for `config validate`, doctor and the supervisor (`parse` stops at the first).
pub fn parse_file(path: &str, text: &str) -> Result<Config, String> {
    parse(text).map_err(|e| {
        let found = crate::confcheck::validate(text);
        if found.is_empty() { format!("{path}: {e}") } else { found.iter().map(|p| format!("{path}: {}", p.line())).collect::<Vec<_>>().join("\n") }
    })
}

#[cfg(test)]
pub const SAMPLE: &str = r#"
repos = ["o/a", "o/b"]
serve_labels = ["self-hosted", "linux", "x64", "alpha", "beta"]
implicit_labels = ["self-hosted", "Linux", "X64"]
state_dir = "state"
allow_forks = false
public_repos = ["o/b"]
public_events = ["push", "pull_request", "merge_group", "workflow_dispatch", "schedule"]
disk_watch = ['<no such drive>:\']

[host]
mem_budget_mb = 8000
max_jobs = 4
poll_active_ms = 3000
poll_idle_ms = 8000
poll_threads = 4
jobs_refresh_secs = 20
idle_kill_secs = 90
kill_grace_secs = 60
starve_secs = 600
linger_secs = 300
free_floor_mb = 20000
host_mem_floor_mb = 3000
target_cap_mb = 12000
learn_min_secs = 45
strike_limit = 3
strike_backoff_secs = 300
strike_backoff_max_secs = 900
infra_hold_secs = 30
pin_domains = true

[wsl]
distro = "<no such distro>"
user = "runner"
bin = "/opt/ci/bin/ci-pool"
slice = "ci.slice"
runner_group = 1
name_prefix = "cp-"
slots_dir = "/var/ci/slots"
cache_dir = "/var/ci/cache"
runner_dir = "/opt/ci/runner/current"
guest_config = "/etc/ci-pool/ci-pool.toml"
hook = "/opt/ci/bin/hook-start.sh"
mem_max_factor = 3.0
tasks_max = 8192
stop_secs = 15

[gc]
max_used_mb = 60000
resume_used_mb = 45000
emergency_used_mb = 75000
workspace_idle_days = 14
diag_days = 3
builder_keep_mb = 20000
warm_hours = 6
kill_used_mb = 90000
keep_cache = ["uv"]

[[class]]
repo = "*"
mem_mb = 1500
mem_min_mb = 0
threads = 2
max_running = 4
max_secs = 14400
targets = 0
big_l3 = false

[[class]]
repo = "o/a"
mem_mb = 4000
mem_min_mb = 0
threads = 8
max_running = 2
max_secs = 7200
targets = 2
big_l3 = true

[[class]]
repo = "o/a"
label = "beta"
mem_mb = 800
mem_min_mb = 600
threads = 1
max_running = 3
max_secs = 900
targets = 0
big_l3 = false

[[class]]
repo = "*"
label = "gamma"
mem_mb = 700
mem_min_mb = 0
threads = 1
max_running = 2
max_secs = 600
targets = 0
big_l3 = false

[env]
CARGO_PROFILE_DEV_DEBUG = "0"
"#;

/// The install's home for a program at `exe`: the folder of `ci-pool.exe` and the config, which is
/// also where `versions\<name>\ci-pool.exe` (a program the launcher starts) belongs to.
#[cfg_attr(unix, allow(dead_code))]
pub fn home_dir(exe: &std::path::Path) -> Option<std::path::PathBuf> {
    let dir = exe.parent()?;
    let versions = dir.parent().filter(|v| v.file_name().is_some_and(|n| n == "versions"));
    Some(versions.and_then(|v| v.parent()).unwrap_or(dir).to_path_buf())
}

/// The config the registered service is started with, from the task's definition.
#[cfg_attr(unix, allow(dead_code))]
pub fn registered_config(task_xml: &str) -> Option<String> {
    let args = task_xml.split_once("<Arguments>")?.1.split_once("</Arguments>")?.0;
    let c = args.split_once("--config")?.1.trim().trim_matches('"').trim();
    (!c.is_empty()).then(|| c.replace('\\', "/"))
}

/// Which config a command uses when none is named: `ci-pool.toml` beside the program when it is there,
/// else the config of the registered service (the same lookup `setup` makes) when that file exists, else
/// the one beside the program, which then fails with the file's name. The second value says which was
/// taken when it is not the one beside the program.
pub fn resolve_default(beside: &str, exists: &dyn Fn(&str) -> bool, registered: &dyn Fn() -> Option<String>) -> (String, Option<String>) {
    if exists(beside) {
        return (beside.to_string(), None);
    }
    match registered() {
        Some(r) if exists(&r) => {
            let said = format!("no ci-pool.toml beside the program ({beside}): using {r}, the config of the registered service (name another with --config)");
            (r, Some(said))
        }
        _ => (beside.to_string(), None),
    }
}

#[cfg(windows)]
fn registered_now() -> Option<String> {
    use std::os::windows::process::CommandExt;
    let mut c = crate::prog::schtasks();
    c.args(["/Query", "/TN", "ci-pool", "/XML"]).creation_flags(0x0800_0000);
    let o = crate::util::run_limited(c, None, std::time::Duration::from_secs(30)).ok()?;
    (o.code == Some(0)).then(|| registered_config(&String::from_utf8_lossy(&o.stdout))).flatten()
}

#[cfg(not(windows))]
fn registered_now() -> Option<String> {
    None
}

/// `ci-pool.toml` beside the program: the config of a machine with no service yet (setup asks the
/// service itself and does not go through `default_path`).
pub fn beside_program() -> String {
    let dir = std::env::current_exe().ok().and_then(|e| home_dir(&e)).map(|d| d.to_string_lossy().replace('\\', "/"));
    format!("{}/ci-pool.toml", dir.unwrap_or_else(|| ".".into()))
}

/// What a command does with the config it takes. A command that only reads may take the config of the
/// registered service when none sits beside the program; one that changes something never does (it would
/// act on an install the person did not name).
#[cfg_attr(unix, allow(dead_code))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Needs {
    Reads,
    Changes,
}

static NAMED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Called when `--config` was given: no hint to name it is added to a missing file then.
#[cfg_attr(unix, allow(dead_code))]
pub fn config_was_named() {
    NAMED.store(true, std::sync::atomic::Ordering::Relaxed);
}

/// The config a command uses when none is named. `Reads`: see `resolve_default`, decided once, and it
/// says once on stderr when it is the service's config. `Changes`: only the one beside the program.
#[cfg_attr(unix, allow(dead_code))]
pub fn default_path(needs: Needs) -> String {
    static P: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    if needs == Needs::Changes {
        return beside_program();
    }
    P.get_or_init(|| {
        let beside = beside_program();
        let (path, said) = resolve_default(&beside, &|p| std::path::Path::new(p).is_file(), &registered_now);
        if let Some(s) = said {
            eprintln!("{s}");
        }
        path
    })
    .clone()
}

/// The words after a missing config: when `--config` was not given and the file is the one beside the
/// program, the config of the registered service is named so the person can pass it.
pub fn missing_hint(path: &str) -> String {
    if NAMED.load(std::sync::atomic::Ordering::Relaxed) || path != beside_program() {
        return String::new();
    }
    hint_for(registered_now().as_deref())
}

pub fn hint_for(service: Option<&str>) -> String {
    match service {
        Some(s) => format!(" | no ci-pool.toml beside this program; the installed pool's is {s}: name it with --config to act on that install"),
        None => " | no ci-pool.toml beside this program: name the config with --config".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(windows)]
    #[test]
    fn the_service_lookup_answers_the_config_of_the_task_and_nothing_when_there_is_no_task_or_it_cannot_be_asked() {
        use crate::prog::fake::{always, started, Answer};
        use crate::prog::Prog;
        let xml = "<Task><Actions><Exec><Arguments>run --config \"E:\\pool\\ci-pool.toml\"</Arguments></Exec></Actions></Task>";
        {
            let _s = always(Prog::Schtasks, Answer::ok(xml));
            assert_eq!(registered_now().as_deref(), Some("E:/pool/ci-pool.toml"));
            assert_eq!(started(Prog::Schtasks), 1);
        }
        {
            let _s = always(Prog::Schtasks, Answer::fail(1, "ERROR: The system cannot find the file specified."));
            assert_eq!(registered_now(), None, "no task");
        }
        {
            let _s = always(Prog::Schtasks, Answer::fail(1, "ERROR: Access is denied."));
            assert_eq!(registered_now(), None, "denied");
        }
    }

    #[test]
    fn a_command_without_config_takes_the_one_beside_the_program_else_the_services_else_names_the_missing_one() {
        let beside = "/pool/new/ci-pool.toml";
        let theirs = "/pool/live/ci-pool.toml";
        let reg = || Some(theirs.to_string());
        // Beside the program wins, and the service is not even asked.
        let (p, said) = resolve_default(beside, &|f| f == beside || f == theirs, &|| panic!("not asked"));
        assert_eq!((p.as_str(), said), (beside, None));
        // None beside, a service registered with a file that is there: the service's, said.
        let (p, said) = resolve_default(beside, &|f| f == theirs, &reg);
        assert_eq!(p, theirs);
        assert!(said.is_some_and(|s| s.contains(theirs) && s.contains("--config")));
        // Neither (no service, or its file is gone): the one beside the program, and the load's message names --config.
        assert_eq!(resolve_default(beside, &|_| false, &|| None), (beside.to_string(), None));
        assert_eq!(resolve_default(beside, &|f| f == "/other", &reg), (beside.to_string(), None));
        // A change never takes the service's config: the missing file's message names it for the person to pass.
        assert_eq!(default_path(Needs::Changes), beside_program());
        assert!(hint_for(Some("//h/live/ci-pool.toml")).contains("the installed pool's is //h/live/ci-pool.toml: name it with --config to act on that install"));
        assert!(hint_for(None).contains("--config"));
        // A named config, or a file that is not the one beside the program, gets no hint.
        assert!(missing_hint("/no/such/folder/ci-pool.toml").is_empty());
        let e = load("/no/such/folder/ci-pool.toml").unwrap_err();
        assert!(e.starts_with("read /no/such/folder/ci-pool.toml") && !e.contains("--config"), "{e}");
    }

    #[test]
    fn the_home_of_a_program_in_a_version_folder_is_the_install() {
        use std::path::Path;
        assert_eq!(home_dir(Path::new("D:/p/ci-pool.exe")).unwrap(), Path::new("D:/p"));
        assert_eq!(home_dir(Path::new("D:/p/versions/0.2.0-ab12cd34/ci-pool.exe")).unwrap(), Path::new("D:/p"));
        assert_eq!(home_dir(Path::new("D:/p/other/0.2.0/ci-pool.exe")).unwrap(), Path::new("D:/p/other/0.2.0"));
    }

    #[test]
    fn sample_parses() {
        let c = parse(SAMPLE).unwrap();
        assert_eq!(c.class.len(), 4);
        assert_eq!(c.env["CARGO_PROFILE_DEV_DEBUG"], "0");
    }

    #[test]
    fn missing_default_class_rejected() {
        let t = SAMPLE.replace("repo = \"*\"", "repo = \"o/z\"");
        assert!(parse(&t).is_err());
    }

    #[test]
    fn orgs_need_scale_sets_and_do_not_overlap_private_repos() {
        let scale = SAMPLE.replace("max_jobs = 4", "max_jobs = 4\ndiscovery = \"scaleset\"");
        let with = |orgs: &str| scale.replace("repos = [\"o/a\", \"o/b\"]", &format!("repos = [\"o/a\", \"o/b\"]\norgs = {orgs}"));
        assert_eq!(parse(&with("[\"acme\"]")).unwrap().orgs, vec!["acme".to_string()]);
        assert!(parse(&SAMPLE.replace("repos = [\"o/a\", \"o/b\"]", "repos = [\"o/a\", \"o/b\"]\norgs = [\"acme\"]")).is_err());
        let e = parse(&with("[\"o\"]")).unwrap_err();
        assert!(e.contains("o/a") && e.contains("orgs"), "{e}");
        assert!(parse(&with("[\"bad/name\"]")).is_err());
    }

    #[test]
    fn add_scope_edits_one_line_and_keeps_the_rest() {
        let scale = SAMPLE.replace("max_jobs = 4", "max_jobs = 4\ndiscovery = \"scaleset\"");
        let t = add_scope(&scale, "o/c", false).unwrap();
        assert_eq!(parse(&t).unwrap().repos, vec!["o/a", "o/b", "o/c"]);
        assert_eq!(t.lines().count(), scale.lines().count());
        let t = add_scope(&t, "o/d", true).unwrap();
        let c = parse(&t).unwrap();
        assert!(c.repos.contains(&"o/d".to_string()) && c.public_repos.contains(&"o/d".to_string()));
        let t = add_scope(&t, "acme", false).unwrap();
        assert_eq!(parse(&t).unwrap().orgs, vec!["acme"]);
        assert_eq!(add_scope(&t, "acme", false).unwrap(), t);
        assert_eq!(add_scope(&t, "O/A", false).unwrap(), t);
    }

    #[test]
    fn add_scope_refuses_what_would_not_load() {
        assert!(add_scope(SAMPLE, "acme", false).unwrap_err().contains("scaleset"));
        let scale = SAMPLE.replace("max_jobs = 4", "max_jobs = 4\ndiscovery = \"scaleset\"");
        assert!(add_scope(&scale, "o", false).unwrap_err().contains("o/a"));
        assert!(add_scope(&scale, "acme", true).is_err());
        assert!(add_scope(&scale, "a/b/c", false).is_err());
    }

    #[test]
    fn a_config_of_a_few_lines_is_complete() {
        let t = include_str!("../../deploy/template.toml").replace("@DISTRO@", "d");
        let c = parse_with(&t, DEFAULTS).unwrap();
        assert!(c.owners.is_empty() && c.repos.is_empty() && c.host.discovery == "scaleset" && c.wsl.distro == "d");
        assert!(c.class.iter().any(|k| k.label.as_deref() == Some("docker") && k.real_paths));
        assert_eq!(c.host.mem_budget_mb, 0);
        let c = parse_with("owners = [\"me\", \"acme\"]\n[host]\nmax_jobs = 3\n", DEFAULTS).unwrap();
        assert_eq!((c.owners.len(), c.host.max_jobs, c.wsl.scale_set.as_str()), (2, 3, "cp"));
        assert!(parse_with("owners = [\"a/b\"]", DEFAULTS).is_err());
        assert!(parse_with(&include_str!("../../deploy/template.toml").replace("@DISTRO@", "d"), DEFAULTS).is_ok());
    }

    #[test]
    fn a_repository_can_be_added_to_a_file_that_lists_none() {
        let bare: String = SAMPLE.lines().filter(|l| !l.starts_with("repos ")).map(|l| if l.starts_with("public_repos ") { "public_repos = []\n".to_string() } else { format!("{l}\n") }).collect();
        let bare = format!("owners = [\"me\"]\n{bare}");
        let t = add_scope(&bare, "o/fork", true).unwrap();
        assert!(t.find("\nrepos = [\"o/fork\"]\n").expect("the list") < t.find("\n[").unwrap(), "{t}");
        let c = parse(&t).unwrap();
        assert!(c.repos == vec!["o/fork"] && c.public_repos.contains(&"o/fork".to_string()));
    }

    #[test]
    fn found_repositories_are_written_into_the_text() {
        let scale = SAMPLE.replace("max_jobs = 4", "max_jobs = 4\ndiscovery = \"scaleset\"");
        let t = with_found(&scale, &["me/x".into(), "O/A".into(), "acme/open".into()], &["acme".into()], &["acme/open".into()]).unwrap();
        let c = parse(&t).unwrap();
        assert_eq!(c.repos, vec!["o/a", "o/b", "me/x", "acme/open"]);
        assert_eq!((c.orgs, c.public_repos), (vec!["acme".to_string()], vec!["o/b".to_string(), "acme/open".to_string()]));
        assert_eq!(with_found(&t, &[], &[], &[]).map(|x| parse(&x).unwrap().repos), Ok(c.repos.clone()));
        // A private repository of a served organization is covered by the organization.
        assert!(with_found(&scale, &["acme/secret".into()], &["acme".into()], &[]).is_err());
    }

    #[test]
    fn unknown_field_rejected() {
        let t = SAMPLE.replace("max_jobs = 4", "max_jobs = 4\nbogus = 1");
        assert!(parse(&t).is_err());
    }

    #[test]
    fn public_repo_must_be_listed() {
        let t = SAMPLE.replace("public_repos = [\"o/b\"]", "public_repos = [\"o/z\"]");
        assert!(parse(&t).is_err());
    }

    #[test]
    fn env_with_space_rejected() {
        let t = SAMPLE.replace("\"0\"", "\"a b\"");
        assert!(parse(&t).is_err());
    }
    #[test]
    fn forks_are_refused_while_all_jobs_share_caches() {
        // The sample polls for jobs: then the supervisor cannot tell jobs apart beforehand.
        let forks = SAMPLE.replace("allow_forks = false", "allow_forks = true");
        assert!(parse(&forks).unwrap_err().contains("allow_forks"));
        let scale = forks.replace("pin_domains = true", "pin_domains = true\ndiscovery = \"scaleset\"");
        assert!(parse(&scale).is_ok());
        assert!(parse(&scale.replace("stop_secs = 15", "stop_secs = 15\njob_root = \"\"")).unwrap_err().contains("allow_forks"));
        assert!(parse(&SAMPLE.replace("stop_secs = 15", "stop_secs = 15\noutside_user = \"runner\"")).unwrap_err().contains("outside_user"));
        assert!(parse(&SAMPLE.replace("stop_secs = 15", "stop_secs = 15\noutside_dir = \"/var/ci/slots/out\"")).unwrap_err().contains("outside_dir"));
    }
}
