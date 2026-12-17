//! What `setup` decides without touching the machine: the words of a plan, the order steps wait
//! for each other in, which name a distro gets, the config of a first install, and where a first
//! install goes. Everything here is a function of plain values, so each rule has a test.
use crate::config::registered_config;
use serde::Serialize;

/// The name of the distro a new install makes. Existing installs keep the name in their config.
pub const NEW_DISTRO: &str = "ci-pool";
/// The name earlier versions gave the distro: an install that never wrote it down keeps it.
pub const LEGACY_DISTRO: &str = "rocky10";
/// Free space the install wants on the drive of the distro's image, in MB: the downloaded root
/// filesystem (0.2 GB) and the imported image (0.5 GB) are small, but the job volume inside the
/// image grows with caches and checkouts up to 60 GB, and the first jobs need room to start.
pub const NEED_FREE_MB: u64 = 20 * 1024;

#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Who {
    /// An agent with a shell can run the fix.
    Agent,
    /// Only the person can: a browser sign-in, an elevated prompt, a reboot.
    Person,
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Fix {
    /// One PowerShell line that can be run as it stands (no placeholders), or empty when no
    /// command exists (free disk space, a reboot, a browser sign-in done by hand).
    pub command: String,
    pub who: Who,
    /// What the person or agent needs to know that is not a command.
    pub note: String,
}

impl Fix {
    pub fn agent(command: impl Into<String>) -> Fix {
        Fix { command: command.into(), who: Who::Agent, note: String::new() }
    }
    pub fn person(command: impl Into<String>) -> Fix {
        Fix { command: command.into(), who: Who::Person, note: String::new() }
    }
    /// A fix of the person's that has no command: only the words.
    pub fn by_hand(note: impl Into<String>) -> Fix {
        Fix { command: String::new(), who: Who::Person, note: note.into() }
    }
    pub fn noting(mut self, note: impl Into<String>) -> Fix {
        self.note = note.into();
        self
    }
}

impl Fix {
    /// How a line of output says it: the command, then what goes with it.
    pub fn say(&self) -> String {
        let who = if self.who == Who::Person { "   (only you can do this)" } else { "" };
        match (self.command.is_empty(), self.note.is_empty()) {
            (true, _) => format!("{}{who}", self.note),
            (false, true) => format!("{}{who}", self.command),
            (false, false) => format!("{}   ({}){who}", self.command, self.note),
        }
    }
}


/// What one step finds on this machine.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum State {
    /// Nothing to do.
    Done(String),
    /// `setup` would do it.
    Todo(String),
    /// `setup` cannot, until the fix is done.
    Blocked(String, Fix),
    /// Not wanted on this run (an option said so, or a step it needs did not work), and why.
    Skip(String),
}

/// One step as a plan says it. The field names are the stable JSON of `setup --plan --json`.
#[derive(Serialize, Clone, PartialEq, Eq, Debug)]
pub struct Report {
    pub id: String,
    /// `done`, `todo`, `blocked` or `skipped`.
    pub state: &'static str,
    pub detail: String,
    /// The command that gets the step done: for `todo` the one that does it, for `blocked` the
    /// one that removes what is missing. Absent when nothing is to be done.
    pub fix: Option<String>,
    pub who: Option<Who>,
    /// What goes with the fix when a command alone is not all of it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

impl Report {
    /// `default` is the step's own fix (what runs it); a blocked state brings its own.
    pub fn of(id: &str, state: &State, default: &Fix) -> Report {
        let (word, detail, fix) = match state {
            State::Done(d) => ("done", d.clone(), None),
            State::Todo(d) => ("todo", d.clone(), Some(default.clone())),
            State::Blocked(d, f) => ("blocked", d.clone(), Some(f.clone())),
            State::Skip(d) => ("skipped", d.clone(), None),
        };
        let note = fix.as_ref().map(|f| f.note.clone()).filter(|n| !n.is_empty());
        Report { id: id.to_string(), state: word, detail, fix: fix.as_ref().map(|f| f.command.clone()), who: fix.map(|f| f.who), note }
    }
}

/// A decision `setup` took by itself, with the reason: every one can be overridden by an argument.
#[derive(Serialize, Clone, PartialEq, Eq, Debug)]
pub struct Choice {
    pub what: String,
    pub value: String,
    pub why: String,
}

/// The plan of one machine.
#[derive(Serialize, Debug, PartialEq, Eq)]
pub struct Plan {
    pub version: u32,
    /// Nothing blocks `ci-pool setup`.
    pub ready: bool,
    /// Nothing blocks and nothing is to be done.
    pub up_to_date: bool,
    /// `person` when a blocked step needs the person, else `agent` when blocked steps are all
    /// ones an agent can fix, else absent.
    pub blocked_by: Option<Who>,
    pub choices: Vec<Choice>,
    pub steps: Vec<Report>,
}

pub fn blocked_by(steps: &[Report]) -> Option<Who> {
    let who = |w: Who| steps.iter().any(|s| s.state == "blocked" && s.who == Some(w));
    if who(Who::Person) {
        Some(Who::Person)
    } else if who(Who::Agent) {
        Some(Who::Agent)
    } else {
        None
    }
}

pub fn plan_of(choices: Vec<Choice>, steps: Vec<Report>) -> Plan {
    let by = blocked_by(&steps);
    Plan { version: 1, ready: by.is_none(), up_to_date: by.is_none() && steps.iter().all(|s| s.state == "done" || s.state == "skipped"), blocked_by: by, choices, steps }
}

/// The exit code of `setup --plan`: 0 nothing blocks, 2 blocked and an agent can fix all of it,
/// 3 blocked and at least one fix is the person's.
pub fn exit_code(p: &Plan) -> i32 {
    match p.blocked_by {
        None => 0,
        Some(Who::Agent) => 2,
        Some(Who::Person) => 3,
    }
}

/// The first step in `needs` that is not done (nor done by this run), by name. A step whose
/// predecessor is not in place is not looked at: there is nothing to look at yet.
pub fn waits_for<'a>(needs: &[&'a str], in_place: &dyn Fn(&str) -> bool) -> Option<&'a str> {
    needs.iter().copied().find(|n| !in_place(n))
}

/// The distro an install uses, and whether its name is to be written into an existing config.
#[derive(Debug, PartialEq, Eq)]
pub struct Named {
    pub name: String,
    pub pin: bool,
}

/// `arg`: `--distro`. `config`: None when there is no config file yet, else what the file names
/// (None inside when it names none). `registered`: the distros of this machine. `running`: the
/// distro the registered service's last `status.json` names.
/// A new install is named by the argument or `NEW_DISTRO`. An existing config's own name stays
/// whatever the default is today. A config that never named one belongs to the install that made
/// it: the distro the running install says it uses; else the legacy name when that distro is
/// there and the new one is not; with both there and nothing saying which, the answer is the
/// person's (`--distro`), never a guess.
pub fn distro_name(arg: Option<&str>, config: Option<Option<&str>>, registered: &[String], running: Option<&str>) -> Result<Named, String> {
    let has = |n: &str| registered.iter().any(|r| r.eq_ignore_ascii_case(n));
    Ok(match config {
        None => Named { name: arg.unwrap_or(NEW_DISTRO).to_string(), pin: false },
        Some(Some(n)) => Named { name: n.to_string(), pin: false },
        Some(None) => match (arg, running) {
            (Some(a), _) => Named { name: a.to_string(), pin: true },
            (None, Some(r)) if has(r) => Named { name: r.to_string(), pin: true },
            (None, _) if has(LEGACY_DISTRO) && has(NEW_DISTRO) => {
                return Err(format!("this config never named its distro and both {LEGACY_DISTRO} and {NEW_DISTRO} exist here, and no running install says which it uses: name it with --distro {LEGACY_DISTRO} or --distro {NEW_DISTRO}"));
            }
            (None, _) if has(LEGACY_DISTRO) => Named { name: LEGACY_DISTRO.to_string(), pin: true },
            (None, _) => Named { name: NEW_DISTRO.to_string(), pin: false },
        },
    })
}

/// Whether a `status.json` text lists jobs: its `jobs` array (what the supervisor deployed today
/// writes) is not empty, or, in a version that has it, the distro's memory in use is above 0.
pub fn jobs_from_status(text: &str) -> bool {
    let v: serde_json::Value = serde_json::from_str(text).unwrap_or_default();
    let listed = v.get("jobs").and_then(|j| j.as_array()).is_some_and(|j| !j.is_empty());
    let used = v.get("memory").and_then(|m| m.as_array()).and_then(|a| a.iter().find(|m| m["side"] == "distro")).and_then(|m| m["used_mb"].as_u64()).is_some_and(|u| u > 0);
    listed || used
}

/// The number a command that counts the distro's job units printed (its last line), or None.
pub fn units_from_output(text: &str) -> Option<usize> {
    text.trim().lines().last()?.trim().parse().ok()
}

/// Whether jobs run in the distro: the distro's own count of active job units, and `status.json`
/// as a second signal (only while it is fresh). Either saying jobs means jobs, and a count that
/// could not be had is not known, which is taken as jobs running.
pub fn jobs_running(units: Option<usize>, status: Option<&str>, status_fresh: bool) -> bool {
    units.is_none_or(|n| n > 0) || (status_fresh && status.is_some_and(jobs_from_status))
}

/// What the machine says about the registered service (the task `ci-pool`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Probe {
    /// The query worked and said there is no such task.
    Absent,
    /// A task exists: the config it runs with and the account it runs as, as far as its definition says.
    /// `problem` is what `setup::restart_problem` (handed to `probe_of`) faults in its definition: a task that would not bring a dead supervisor back.
    Present { config: Option<String>, user: Option<String>, problem: Option<String> },
    /// The query failed, or said something that is not "not found": nobody knows.
    Unknown(String),
}

/// Whose the service is, from the probe and the account running setup.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Owner {
    /// There is none (only said when the query worked and said so).
    None,
    /// The account running setup.
    Ours,
    /// Another account (its SID).
    Foreign(String),
    /// Not known, and why.
    Unknown(String),
}

/// Fails closed: only a query that succeeded and said "not found" is "none"; a task whose account
/// is missing or cannot be turned into a SID is not known.
pub fn classify_owner(probe: &Probe, me: Option<&str>, resolve: &dyn Fn(&str) -> Option<String>) -> Owner {
    match probe {
        Probe::Absent => Owner::None,
        Probe::Unknown(why) => Owner::Unknown(why.clone()),
        Probe::Present { user: None, .. } => Owner::Unknown("the task has no account (UserId) in its definition".into()),
        Probe::Present { user: Some(u), .. } => {
            let Some(me) = me else { return Owner::Unknown("the account running setup is not known".into()) };
            let sid = if u.to_ascii_uppercase().starts_with("S-1-") { Some(u.clone()) } else { resolve(u) };
            match sid {
                None => Owner::Unknown(format!("the task runs as {u}, which is a name that does not resolve to an account SID here")),
                Some(s) if s.eq_ignore_ascii_case(me) => Owner::Ours,
                Some(s) => Owner::Foreign(s),
            }
        }
    }
}

/// What the Task Scheduler's registry tree says about the task: its key is there, is not there, or
/// could not be read (any other answer of the registry). Read through the registry API, so the
/// display language of the machine plays no part.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskKey {
    Present,
    Absent,
    Unreadable(u32),
}

/// The registry's answer to opening the task's key: 0 is there, 2 (file not found) is not there,
/// anything else (access denied among them) is not known.
pub fn task_key_of(code: u32) -> TaskKey {
    match code {
        0 => TaskKey::Present,
        2 => TaskKey::Absent,
        other => TaskKey::Unreadable(other),
    }
}

/// The registry's answer "access denied": the key is there but this token may not read it (on a
/// machine where the task exists its key is for SYSTEM and Administrators only).
pub const ACCESS_DENIED: u32 = 5;

/// The probe from the registry and the task's definition (`schtasks /Query /XML`: its exit code and its
/// XML, never its words). Key absent (2) is none. Key readable, or access denied (5): `schtasks` is
/// asked, and exit 0 with XML is present (and the XML says whose it is); anything else is not known. Any
/// other registry answer is not known, `schtasks` is not asked.
pub fn probe_of(key: TaskKey, query: impl FnOnce() -> Option<(Option<i32>, Vec<u8>)>, fault: fn(&str) -> Option<String>) -> Probe {
    let ask = |denied: bool| match query() {
        Some((Some(0), out)) if !out.is_empty() => {
            let xml = String::from_utf8_lossy(&out);
            Probe::Present { config: registered_config(&xml), user: task_user(&xml), problem: fault(&xml) }
        }
        Some((code, _)) if denied => Probe::Unknown(format!("the task's key in the registry cannot be read (access denied) and schtasks /Query did not give its definition (exit {code:?}): this shell is not allowed to look")),
        Some((code, _)) => Probe::Unknown(format!("the task is registered but its definition cannot be read (schtasks /Query exited {code:?})")),
        None if denied => Probe::Unknown("the task's key in the registry cannot be read (access denied) and schtasks did not answer".into()),
        None => Probe::Unknown("the task is registered but schtasks did not answer".into()),
    };
    match key {
        TaskKey::Absent => Probe::Absent,
        TaskKey::Unreadable(code) if code == ACCESS_DENIED => ask(true),
        TaskKey::Unreadable(code) => Probe::Unknown(format!("the task's key in the registry cannot be read (error {code})")),
        TaskKey::Present => ask(false),
    }
}

/// The `distro` a `status.json` text names.
pub fn status_distro(text: &str) -> Option<String> {
    serde_json::from_str::<serde_json::Value>(text).ok()?.get("distro")?.as_str().map(str::to_string)
}

/// Why a config could not be loaded, with the address GitHub asked to be visited when the cause is
/// an organization's single sign-on (read from the response header, not from words).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConfigError {
    pub message: String,
    pub sso: Option<String>,
}

impl ConfigError {
    pub fn plain(message: impl Into<String>) -> ConfigError {
        ConfigError { message: message.into(), sso: None }
    }
}

/// What is wrong with a registered task that setup writes again in place (`setup::restart_problem` names it);
/// None when there is no task, nobody knows, or the task is sound.
pub fn task_to_rewrite(probe: &Probe) -> Option<String> {
    match probe {
        Probe::Present { problem, .. } => problem.clone(),
        _ => None,
    }
}

/// The parts of a probe `Ctx` keeps: whether a service is registered and the config it names
/// (the shape the steps always used).
pub fn service_of(probe: &Probe) -> Option<Option<String>> {
    match probe {
        Probe::Present { config, .. } => Some(config.clone()),
        _ => None,
    }
}

/// Whether `path` is inside the folder `dir` (case does not matter, `\` and `/` are the same).
pub fn under_dir(path: &str, dir: &str) -> bool {
    let norm = |p: &str| strip_verbatim(p).replace('\\', "/").trim_end_matches('/').to_ascii_lowercase();
    let (p, d) = (norm(path), norm(dir));
    !d.is_empty() && p.len() > d.len() && p.starts_with(&d) && p.as_bytes()[d.len()] == b'/'
}

/// A path without the `\\?\` prefix the registry gives to a distro's folder.
pub fn strip_verbatim(p: &str) -> &str {
    p.strip_prefix("\\\\?\\").or_else(|| p.strip_prefix("//?/")).unwrap_or(p)
}

/// A ci-pool home found on a machine: its folder and the signs of it that exist ("config",
/// "program", "state", "distro" for files and folders, "distro-registered" for a WSL distro whose
/// image lies under it).
#[derive(Debug, PartialEq, Eq, Clone)]
pub struct Home {
    pub path: String,
    pub signs: Vec<String>,
}

impl Home {
    pub fn say(&self) -> String {
        format!("{} ({})", self.path, self.signs.join(", "))
    }
}

/// The homes of earlier installs of this program: any drive that has `ci-pool/` with any sign of
/// one (the config, the program, the state folder, the distro folder), and the folder above
/// `distro/<name>` of a distro whose registered image lies under a `ci-pool` home. Forward slashes,
/// once each (compared without case). `drives`: each drive's letter and the signs found there.
pub fn find_homes(drives: &[(char, Vec<&'static str>)], distros: &[(String, String)]) -> Vec<Home> {
    let mut out: Vec<Home> = Vec::new();
    let mut add = |path: String, signs: Vec<String>| match out.iter_mut().find(|h| h.path.eq_ignore_ascii_case(&path)) {
        Some(h) => {
            let more: Vec<String> = signs.into_iter().filter(|s| !h.signs.contains(s)).collect();
            h.signs.extend(more)
        }
        None => out.push(Home { path, signs }),
    };
    for (l, signs) in drives {
        if !signs.is_empty() {
            add(format!("{l}:/ci-pool"), signs.iter().map(|s| s.to_string()).collect());
        }
    }
    for (_, base) in distros {
        let b = strip_verbatim(base).replace('\\', "/");
        let parts: Vec<&str> = b.split('/').collect();
        if let Some(i) = parts.windows(2).position(|w| w[0].eq_ignore_ascii_case("ci-pool") && w[1].eq_ignore_ascii_case("distro")) {
            add(parts[..=i].join("/"), vec!["distro-registered".to_string()]);
        }
    }
    out
}

/// The distro an existing config text names, if it does.
pub fn named_in(text: &str) -> Option<String> {
    let v: toml::Value = text.parse().ok()?;
    v.get("wsl")?.get("distro")?.as_str().map(str::to_string)
}

/// The config of a first install: the template with the distro, and the account `gh` is logged
/// in as when the template names no owner (`login` None leaves it empty).
pub fn new_config_text(template: &str, distro: &str, login: Option<&str>) -> String {
    let text = template.replace("@DISTRO@", distro);
    match login {
        Some(l) => text.replacen("owners = []", &format!("owners = [\"{l}\"]"), 1),
        None => text,
    }
}

/// An existing config with `distro = name` added to its `wsl` table, edited as a TOML document so
/// comments, order, spacing and line endings stay as they are. The result is parsed and compared
/// with the old file: every old key unchanged and exactly one key added, or nothing is returned and
/// the error says what to add by hand. A config that already names a distro comes back as it is.
pub fn pin_distro(text: &str, name: &str) -> Result<String, String> {
    set_key(text, "wsl", "distro", name, false)
}

/// The same for `[host] gh = path`: set when it is missing or names another file, and the result
/// is the old file with that one key different.
pub fn pin_gh(text: &str, path: &str) -> Result<String, String> {
    set_key(text, "host", "gh", path, true)
}

fn set_key(text: &str, table: &str, key: &str, value: &str, replace: bool) -> Result<String, String> {
    let by_hand = |why: String| format!("{why}; add this to the file by hand:\n[{table}]\n{key} = {}", toml_edit::value(value));
    let old: toml::Table = text.parse().map_err(|e| by_hand(format!("the file does not parse ({e})")))?;
    let current = old.get(table).and_then(|w| w.get(key));
    if current.is_some() && (!replace || current.and_then(|v| v.as_str()) == Some(value)) {
        return Ok(text.to_string());
    }
    // The document is edited with line feeds and written back with the file's own endings.
    let crlf = text.contains("\r\n");
    let mut doc: toml_edit::DocumentMut = text.replace("\r\n", "\n").parse().map_err(|e| by_hand(format!("the file does not parse as a document ({e})")))?;
    match doc.get_mut(table) {
        None => {
            let mut t = toml_edit::Table::new();
            t.insert(key, toml_edit::value(value));
            doc.insert(table, toml_edit::Item::Table(t));
        }
        Some(item) => match item.as_table_like_mut() {
            Some(t) => {
                t.insert(key, toml_edit::value(value));
            }
            None => return Err(by_hand(format!("`{table}` is not a table"))),
        },
    }
    let out = if crlf { doc.to_string().replace("\r\n", "\n").replace('\n', "\r\n") } else { doc.to_string() };
    let new: toml::Table = out.parse().map_err(|e| by_hand(format!("the edited file would not parse ({e})")))?;
    let mut want = old;
    let t = want.entry(table).or_insert_with(|| toml::Value::Table(toml::Table::new()));
    t.as_table_mut().ok_or_else(|| by_hand(format!("`{table}` is not a table")))?.insert(key.into(), toml::Value::String(value.into()));
    if new != want {
        return Err(by_hand("the edit would have changed more than the one key".into()));
    }
    Ok(out)
}

/// Where a first install goes: the fixed drive with the most free space that is not the system
/// drive; the system drive only when it is the only one that has room. `drives`: (letter, free
/// MB). Returns the letter and the reason.
pub fn pick_drive(drives: &[(char, u64)], system: char) -> Option<(char, String)> {
    let gb = |mb: u64| format!("{} GB", mb / 1024);
    let best = |roomy_only: bool, others: bool| {
        drives.iter().filter(|(l, f)| (!others || !l.eq_ignore_ascii_case(&system)) && (!roomy_only || *f >= NEED_FREE_MB)).max_by_key(|(_, f)| *f).copied()
    };
    if let Some((l, f)) = best(true, true) {
        return Some((l, format!("{l}: has the most free space ({}) of the drives that are not the system drive ({system}:); the image and the caches grow, so they stay off the system drive", gb(f))));
    }
    if let Some((l, f)) = best(true, false) {
        return Some((l, format!("{l}: is the only drive with {} free; it has {}", gb(NEED_FREE_MB), gb(f))));
    }
    best(false, false).map(|(l, f)| (l, format!("{l}: has the most free space of all drives, {}, which is less than the {} an install wants", gb(f), gb(NEED_FREE_MB))))
}

/// Whether the drive of the image has room, in words that say the numbers.
pub fn space_check(drive: &str, free_mb: u64, need_mb: u64) -> Result<String, String> {
    if free_mb >= need_mb {
        Ok(format!("{drive} has {} MB free, {need_mb} MB wanted", free_mb))
    } else {
        Err(format!("{drive} has {free_mb} MB free and the install wants {need_mb} MB (short by {} MB)", need_mb - free_mb))
    }
}

/// The login `setup` offers as the first owner: only for a config it creates, never for one that
/// exists (a person's list of owners is theirs), and only when `gh` said who is logged in.
pub fn default_owner(config_exists: bool, login: Option<&str>) -> Option<String> {
    if config_exists { None } else { login.filter(|l| !l.is_empty()).map(str::to_string) }
}


/// Which config this run installs with. One named on the command line is taken as said. With
/// none named, an install the service already runs with is the one to repair or bring up to
/// date: the config beside this program is only for a machine that has no service yet.
/// `registered`: None when no service is registered, else the config read from it (None when
/// it could not be read). A service whose config cannot be found is an error, never a reason
/// to start a new install: the path may only have been misread (schtasks prints in the
/// console's code page). True when the service's config was taken.
pub fn choose_config(named: Option<&str>, beside: &str, registered: Option<Option<&str>>, exists: &dyn Fn(&str) -> bool) -> Result<(String, bool), String> {
    let norm = |p: &str| p.replace('\\', "/");
    match (named, registered) {
        (Some(n), _) => Ok((norm(n), false)),
        (None, None) => Ok((norm(beside), false)),
        (None, Some(Some(r))) if norm(r).eq_ignore_ascii_case(&norm(beside)) => Ok((norm(beside), false)),
        (None, Some(Some(r))) if exists(r) => Ok((norm(r), true)),
        (None, Some(r)) => Err(format!("a service is registered on this machine and its config ({}) is not found from here", r.unwrap_or("not readable from the task"))),
    }
}

/// The account the registered task runs as, from its definition.
pub fn task_user(task_xml: &str) -> Option<String> {
    // The `UserId` of the principal, not the first in the document: a logon trigger carries one too.
    let principals = task_xml.split_once("<Principals>")?.1.split_once("</Principals>")?.0;
    let u = principals.split_once("<UserId>")?.1.split_once("</UserId>")?.0.trim();
    (!u.is_empty()).then(|| u.to_string())
}


#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_account_is_the_one_of_the_principal_not_the_first_in_the_document() {
        let xml = "<Task><Triggers><LogonTrigger><UserId>S-1-5-21-9</UserId></LogonTrigger></Triggers><Principals><Principal><UserId>S-1-5-21-1</UserId></Principal></Principals></Task>";
        assert_eq!(task_user(xml).as_deref(), Some("S-1-5-21-1"));
        assert_eq!(task_user("<Task><Triggers><LogonTrigger><UserId>S-1-5-21-9</UserId></LogonTrigger></Triggers></Task>"), None);
    }

    #[test]
    fn a_distro_folder_with_the_verbatim_prefix_is_found_under_its_home() {
        let d = |base: &str| vec![("ci-pool".to_string(), base.to_string())];
        let homes = find_homes(&[], &d("\\\\?\\//h/ci-pool/distro/ci-pool"));
        assert_eq!(homes.iter().map(|h| h.path.as_str()).collect::<Vec<_>>(), ["//h/ci-pool"], "{homes:?}");
        assert_eq!(strip_verbatim("\\\\?\\x\\y"), "x\\y");
        assert_eq!(strip_verbatim("x"), "x");
    }

    #[test]
    fn the_task_is_none_present_or_not_known_whatever_language_the_machine_speaks() {
        fn fault(_: &str) -> Option<String> {
            Some("faulty".into())
        }
        assert_eq!((task_key_of(0), task_key_of(2), task_key_of(5), task_key_of(1722)), (TaskKey::Present, TaskKey::Absent, TaskKey::Unreadable(5), TaskKey::Unreadable(1722)));
        let never = || -> Option<(Option<i32>, Vec<u8>)> { panic!("the definition is asked only when the key is there") };
        assert_eq!(probe_of(TaskKey::Absent, never, fault), Probe::Absent);
        assert!(matches!(probe_of(TaskKey::Unreadable(1722), never, fault), Probe::Unknown(m) if m.contains("error 1722")));
        let xml = "<Task><Principals><Principal><UserId>S-1-5-21-1</UserId></Principal></Principals><Actions><Exec><Arguments>run --config /p/c.toml</Arguments></Exec></Actions></Task>";
        assert_eq!(probe_of(TaskKey::Present, || Some((Some(0), xml.as_bytes().to_vec())), fault), Probe::Present { config: Some("/p/c.toml".into()), user: Some("S-1-5-21-1".into()), problem: Some("faulty".into()) });
        // Access denied to the key (a shell that is not elevated, the task exists): schtasks is asked, and its
        // exit code and XML decide: 0 with XML is present; anything else is not known, never none.
        assert_eq!(probe_of(TaskKey::Unreadable(ACCESS_DENIED), || Some((Some(0), xml.as_bytes().to_vec())), fault), Probe::Present { config: Some("/p/c.toml".into()), user: Some("S-1-5-21-1".into()), problem: Some("faulty".into()) });
        for q in [Some((Some(1), b"ERROR: Access is denied".to_vec())), Some((Some(0), vec![])), Some((None, vec![])), None] {
            assert!(matches!(probe_of(TaskKey::Unreadable(ACCESS_DENIED), || q, fault), Probe::Unknown(m) if m.contains("access denied")));
        }
        // The key is there and the definition cannot be read, in any words: not known, never none.
        for q in [Some((Some(1), b"any words of any language".to_vec())), Some((None, vec![])), None] {
            assert!(matches!(probe_of(TaskKey::Present, || q, fault), Probe::Unknown(_)));
        }
    }

    #[test]
    fn a_service_is_ours_only_when_its_account_is_shown_to_be_ours() {
        let none = |_: &str| None;
        let me = Some("S-1-5-21-2");
        let present = |u: Option<&str>| Probe::Present { config: None, user: u.map(str::to_string), problem: None };
        assert_eq!(classify_owner(&Probe::Absent, me, &none), Owner::None);
        assert_eq!(classify_owner(&present(Some("s-1-5-21-2")), me, &none), Owner::Ours);
        assert_eq!(classify_owner(&present(Some("S-1-5-21-1")), me, &none), Owner::Foreign("S-1-5-21-1".into()));
        // No account in the task, a name that does not resolve, the query failed, nobody knows who runs setup: not known.
        assert!(matches!(classify_owner(&present(None), me, &none), Owner::Unknown(_)));
        assert!(matches!(classify_owner(&present(Some("HOST\\someone")), me, &none), Owner::Unknown(_)));
        assert!(matches!(classify_owner(&Probe::Unknown("denied".into()), me, &none), Owner::Unknown(w) if w == "denied"));
        assert!(matches!(classify_owner(&present(Some("S-1-5-21-2")), None, &none), Owner::Unknown(_)));
        // A name is resolved through the machine.
        assert_eq!(classify_owner(&present(Some("HOST\\me")), me, &|_| Some("S-1-5-21-2".into())), Owner::Ours);
        assert_eq!(classify_owner(&present(Some("HOST\\x")), me, &|_| Some("S-1-5-21-9".into())), Owner::Foreign("S-1-5-21-9".into()));
    }

    #[test]
    fn jobs_are_told_by_the_distro_and_by_the_status_and_not_knowing_counts_as_jobs() {
        // The keys of a status.json the supervisor deployed today writes: a `jobs` array and no `memory`.
        let old = r#"{"ts":"2026-01-01T00:00:00Z","paused":false,"drain":false,"guest_ok":true,"proto":5,"jobs":[{"id":7,"class":"cp"}],"queue":[],"blocked":[],"errors":{}}"#;
        let idle = r#"{"ts":"2026-01-01T00:00:00Z","paused":false,"guest_ok":true,"jobs":[],"queue":[],"blocked":[],"errors":{}}"#;
        assert!(jobs_from_status(old) && !jobs_from_status(idle) && !jobs_from_status("not json"));
        assert!(jobs_from_status(r#"{"memory":[{"side":"distro","used_mb":5}]}"#));
        assert_eq!((units_from_output("3\n"), units_from_output("warn\n0"), units_from_output("x"), units_from_output("")), (Some(3), Some(0), None, None));
        assert!(jobs_running(Some(2), Some(idle), true), "the distro says jobs");
        assert!(jobs_running(Some(0), Some(old), true), "the status says jobs");
        assert!(!jobs_running(Some(0), Some(idle), true));
        assert!(!jobs_running(Some(0), Some(old), false), "a stale status is no signal when the distro says none");
        assert!(jobs_running(None, Some(idle), true) && jobs_running(None, None, false), "an answer that cannot be had is jobs");
        assert!(jobs_running(Some(1), None, false), "a status older than the limit with processes alive");
    }

    fn rep(id: &str, s: State) -> Report {
        Report::of(id, &s, &Fix::agent("ci-pool setup"))
    }

    #[test]
    fn a_plan_says_who_blocks_it() {
        let ok = vec![rep("a", State::Done("x".into())), rep("b", State::Todo("y".into()))];
        assert_eq!(exit_code(&plan_of(vec![], ok.clone())), 0);
        let agent = vec![rep("a", State::Blocked("no gh".into(), Fix::agent("winget install --id GitHub.cli -e")))];
        assert_eq!(exit_code(&plan_of(vec![], agent.clone())), 2);
        // A person's fix next to an agent's: the person is the one to tell.
        let mut both = agent;
        both.push(rep("c", State::Blocked("no login".into(), Fix::person("gh auth login"))));
        let p = plan_of(vec![], both);
        assert_eq!((exit_code(&p), p.blocked_by, p.ready), (3, Some(Who::Person), false));
        // A step that is only to do does not block; one that is all done is up to date.
        assert!(plan_of(vec![], ok).ready);
        assert!(plan_of(vec![], vec![rep("a", State::Done("x".into())), rep("s", State::Skip("--no-task".into()))]).up_to_date);
    }

    #[test]
    fn a_step_carries_the_fix_that_matches_its_state() {
        let d = Fix::agent("ci-pool setup");
        assert_eq!(Report::of("a", &State::Done("x".into()), &d).fix, None);
        assert_eq!(Report::of("a", &State::Todo("x".into()), &d).fix.as_deref(), Some("ci-pool setup"));
        let b = Report::of("a", &State::Blocked("x".into(), Fix::person("gh auth login")), &d);
        assert_eq!((b.state, b.fix.as_deref(), b.who), ("blocked", Some("gh auth login"), Some(Who::Person)));
    }

    #[test]
    fn a_step_waits_for_the_ones_it_needs() {
        let placed = |n: &str| n == "distro";
        assert_eq!(waits_for(&["distro"], &placed), None);
        assert_eq!(waits_for(&["distro", "config"], &placed), Some("config"));
        assert_eq!(waits_for(&[], &placed), None);
    }

    #[test]
    fn a_new_install_gets_the_neutral_name_and_an_old_one_keeps_its_own() {
        let reg = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let named = |n: &str, p: bool| Named { name: n.into(), pin: p };
        // No config yet: the argument, else the neutral name.
        let name = |a: Option<&str>, c: Option<Option<&str>>, r: &[String], run: Option<&str>| distro_name(a, c, r, run).unwrap();
        assert_eq!(name(None, None, &reg(&["rocky10"]), None), named("ci-pool", false));
        assert_eq!(name(Some("mine"), None, &[], None), named("mine", false));
        // A config that names its distro keeps it, whatever the argument and the machine say.
        assert_eq!(name(Some("other"), Some(Some("rocky10")), &reg(&["ci-pool"]), None), named("rocky10", false));
        // A config that never named one, on a machine that has the legacy distro and not the new one.
        assert_eq!(name(None, Some(None), &reg(&["Rocky10", "docker-desktop"]), None), named("rocky10", true));
        assert_eq!(name(None, Some(None), &[], None), named("ci-pool", false));
        assert_eq!(name(Some("x"), Some(None), &reg(&["rocky10"]), None), named("x", true));
        // Both distros there: what the running install says it uses, else the person is asked.
        let both = reg(&["rocky10", "ci-pool"]);
        assert_eq!(name(None, Some(None), &both, Some("rocky10")), named("rocky10", true));
        assert_eq!(name(None, Some(None), &both, Some("ci-pool")), named("ci-pool", true));
        let e = distro_name(None, Some(None), &both, None).unwrap_err();
        assert!(e.contains("--distro rocky10") && e.contains("--distro ci-pool"), "{e}");
        // A running install that names a distro this user does not have is not believed.
        assert!(distro_name(None, Some(None), &both, Some("gone")).is_err());
        assert_eq!(name(Some("rocky10"), Some(None), &both, None), named("rocky10", true));
    }




    #[test]
    fn the_name_in_a_config_is_read_and_written() {
        assert_eq!(named_in("owners = []\n[wsl]\ndistro = \"rocky10\"\n").as_deref(), Some("rocky10"));
        assert_eq!(named_in("owners = []\n[wsl]\nuser = \"runner\"\n"), None);
        assert_eq!(named_in("owners = []\n"), None);
        assert_eq!(pin_distro("owners = []\n[wsl]\nuser = \"r\"\n", "rocky10").unwrap(), "owners = []\n[wsl]\nuser = \"r\"\ndistro = \"rocky10\"\n");
        let named = "[wsl]\ndistro = \"mine\"\n";
        assert_eq!(pin_distro(named, "rocky10").unwrap(), named);
    }

    #[test]
    fn a_new_config_serves_the_account_gh_is_logged_in_as() {
        let t = "owners = []\n[wsl]\ndistro = \"@DISTRO@\"\n";
        assert_eq!(new_config_text(t, "ci-pool", Some("me")), "owners = [\"me\"]\n[wsl]\ndistro = \"ci-pool\"\n");
        assert_eq!(new_config_text(t, "d", None), "owners = []\n[wsl]\ndistro = \"d\"\n");
        // The real template parses with the owner written in.
        let real = new_config_text(include_str!("../../deploy/template.toml"), "ci-pool", Some("me"));
        assert_eq!(crate::config::parse_with(&real, crate::config::DEFAULTS).unwrap().owners, ["me"]);
        // Only a config that does not exist gets an owner offered.
        assert_eq!(default_owner(false, Some("me")).as_deref(), Some("me"));
        assert_eq!(default_owner(true, Some("me")), None);
        assert_eq!(default_owner(false, None), None);
        assert_eq!(default_owner(false, Some("")), None);
    }

    #[test]
    fn a_first_install_goes_to_the_roomiest_drive_that_is_not_the_system_drive() {
        let gb = |g: u64| g * 1024;
        let pick = |d: &[(char, u64)]| pick_drive(d, 'C').map(|p| p.0);
        assert_eq!(pick(&[('C', gb(900)), ('D', gb(100)), ('E', gb(300))]), Some('E'));
        // Not enough room off the system drive: the system drive, and it says so.
        let (l, why) = pick_drive(&[('C', gb(900)), ('D', gb(5))], 'C').unwrap();
        assert_eq!(l, 'C');
        assert!(why.contains("only drive"), "{why}");
        // Nowhere has room: the roomiest, and the space check names the number.
        assert_eq!(pick(&[('C', gb(3)), ('D', gb(8))]), Some('D'));
        assert_eq!(pick(&[]), None);
        assert!(pick_drive(&[('C', gb(900)), ('E', gb(300))], 'C').unwrap().1.contains("not the system drive"));
    }

    #[test]
    fn a_drive_without_room_is_refused_with_the_numbers() {
        assert!(space_check("E:", 30_000, NEED_FREE_MB).is_ok());
        assert!(space_check("E:", NEED_FREE_MB, NEED_FREE_MB).is_ok());
        let e = space_check("E:", 5_000, NEED_FREE_MB).unwrap_err();
        assert!(e.contains("5000") && e.contains("20480") && e.contains("15480"), "{e}");
    }

    #[test]
    fn the_default_name_is_the_one_the_built_in_defaults_and_the_template_carry() {
        assert_eq!(crate::config::parse_with(&include_str!("../../deploy/template.toml").replace("@DISTRO@", NEW_DISTRO), crate::config::DEFAULTS).unwrap().wsl.distro, NEW_DISTRO);
        assert_eq!(named_in(include_str!("../../deploy/defaults.toml")).as_deref(), Some(NEW_DISTRO));
    }

    /// The old file and the new one, as data: the new one has exactly `wsl.distro` more.
    #[test]
    fn the_gh_path_is_set_as_one_key_and_replaced_only_when_it_differs() {
        let p = "//h/t dir/gh.exe";
        let out = pin_gh("owners = []\n[host]\nmax_jobs = 2\n", p).unwrap();
        assert!(out.contains("gh = ") && out.contains("max_jobs = 2"), "{out}");
        assert_eq!(pin_gh(&out, p).unwrap(), out, "the same path changes nothing");
        let other = pin_gh(&out, "//h/other/gh.exe").unwrap();
        assert!(other.contains("//h/other/gh.exe") && !other.contains("t dir"), "{other}");
        let crlf = pin_gh("owners = []\r\n", p).unwrap();
        assert!(crlf.contains("[host]\r\ngh") && !crlf.replace("\r\n", "").contains('\n'), "{crlf:?}");
        assert!(pin_gh("host = 3\n", p).unwrap_err().contains("by hand"));
    }

    fn pinned(text: &str) -> Result<String, String> {
        let out = pin_distro(text, "rocky10")?;
        let (old, new): (toml::Table, toml::Table) = (text.parse().unwrap(), out.parse().unwrap());
        assert_eq!(new["wsl"]["distro"].as_str(), Some("rocky10"), "{out}");
        for (k, v) in &old {
            if k != "wsl" {
                assert_eq!(&new[k], v, "{k} changed: {out}");
            }
        }
        for (k, v) in old.get("wsl").and_then(|w| w.as_table()).into_iter().flatten() {
            assert_eq!(&new["wsl"][k], v, "wsl.{k} changed: {out}");
        }
        Ok(out)
    }

    #[test]
    fn a_distro_is_added_to_the_wsl_table_however_the_table_is_written() {
        // A header with a comment, spaces inside the brackets, a quoted key.
        let o = pinned("owners = [\"a\"]\n[wsl] # Linux runner settings\nuser = \"r\"\n").unwrap();
        assert!(o.contains("[wsl] # Linux runner settings") && o.matches("[wsl]").count() == 1, "{o}");
        assert!(pinned("[ wsl ]\nuser = \"r\"\n").is_ok());
        assert!(pinned("[\"wsl\"]\nuser = \"r\"\n").is_ok());
        // The dotted form at the top of the file, and an inline table.
        let o = pinned("owners = []\nwsl.user = \"r\"\n").unwrap();
        assert!(!o.contains("[wsl]"), "{o}");
        assert!(pinned("wsl = { user = \"r\" }\nowners = []\n").is_ok());
        // A file with no wsl table gets one; no final newline; comments and order kept.
        let o = pinned("# mine\nowners = [\"a\"] # who").unwrap();
        assert!(o.starts_with("# mine\nowners = [\"a\"] # who") && o.contains("[wsl]"), "{o}");
        // Windows line endings survive in what was there.
        let o = pinned("owners = [\"a\"]\r\n[wsl]\r\nuser = \"r\"\r\n").unwrap();
        assert!(o.starts_with("owners = [\"a\"]\r\n[wsl]\r\nuser"), "{o:?}");
    }

    #[test]
    fn a_config_that_names_its_distro_in_any_form_is_left_alone_and_a_broken_one_is_not_written() {
        for t in ["wsl.distro = \"mine\"\n", "wsl = { distro = \"mine\" }\n", "[ wsl ] # c\ndistro = \"mine\"\n"] {
            assert_eq!(pin_distro(t, "rocky10").unwrap(), t, "{t}");
        }
        let e = pin_distro("owners = [\n", "rocky10").unwrap_err();
        assert!(e.contains("by hand") && e.contains("distro = \"rocky10\""), "{e}");
        assert!(pin_distro("wsl = 3\n", "rocky10").unwrap_err().contains("by hand"));
    }
}
