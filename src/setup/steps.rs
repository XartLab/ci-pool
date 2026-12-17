//! The steps of `setup`, in one table. Each step has a `check` (what it finds on this machine,
//! without changing anything) and an `apply` (what it does); `setup --plan` runs the checks and
//! `setup` runs the checks and then the applies, through the same `walk`. A step with no `apply`
//! is a requirement: `setup` looks at all of them before it changes anything.
use std::collections::HashMap;
use std::path::{Path, PathBuf};

use super::fix;
use super::machine::Machine;
use super::plan::{self, Choice, Fix, Named, Plan, Report, State, Who};
use super::prereq::{self, Facts, Gh};
use super::{rootfs, Opts};
use crate::config::Config;
use crate::wsl;

/// Everything a step reads or leaves for the next one.
pub struct Ctx {
    pub o: Opts,
    pub f: Facts,
    pub path: String,
    pub home: PathBuf,
    pub exe: PathBuf,
    pub named: Named,
    pub config_text: Option<String>,
    pub cfg: Config,
    /// The config handed to the distro (discovered repositories written in), once `config` ran.
    pub guest_text: Vec<u8>,
    pub choices: Vec<Choice>,
    /// None: no service is registered. Some(None): one is, and its config is unreadable.
    pub service: Option<Option<String>>,
    /// What is wrong with the registered task's definition (it would not bring a dead supervisor back): setup writes it again.
    pub service_problem: Option<String>,
    /// The account running setup.
    pub me: Option<String>,
    /// Whose the service is (fails closed: only a query that said "none" is none).
    pub owner: plan::Owner,
    /// A home found by its signs where a supervisor looks alive and this run has not proven it is its own.
    pub found_alive: Option<String>,
    /// The fix a failing apply says is its own (the address to authorize a token, say), instead
    /// of the step's standing hint.
    pub fix_now: Option<Fix>,
    /// The only way a step reaches the machine.
    pub m: Box<dyn Machine>,
}

type Check = fn(&mut Ctx) -> State;
type Apply = fn(&mut Ctx) -> Result<String, String>;

pub struct Step {
    pub id: &'static str,
    /// Steps that must be in place before this one is looked at.
    pub needs: &'static [&'static str],
    /// Not being done yet means what depends on it has nothing to look at (a distro that is not
    /// there cannot be probed); a plan then says "after <id>" for those. Steps that only keep
    /// something current (the copy of this program, a package) do not hold the others back.
    pub makes: bool,
    /// Done already or not, `setup` runs it again (it is how an install is repaired and brought
    /// up to date); `--plan` reports it as it finds it.
    pub refresh: bool,
    /// The fix of a `todo` step: the command that does it.
    pub fix: &'static str,
    pub who: Who,
    /// What to do when the apply fails.
    pub hint: &'static str,
    /// A plan looks at this step even when a step it waits for is not in place yet.
    pub look: bool,
    pub check: Check,
    pub apply: Option<Apply>,
}

/// The arguments of the command that sets up again; `Ctx::line` puts the program in front.
const SETUP: &str = "setup";

macro_rules! step {
    ($id:expr, $needs:expr, $check:expr, $apply:expr, $hint:expr) => {
        Step { id: $id, needs: $needs, makes: false, refresh: true, fix: SETUP, who: Who::Agent, hint: $hint, look: false, check: $check, apply: Some($apply) }
    };
}

/// The table. The first five are requirements (no `apply`), the rest change the machine.
pub fn table() -> Vec<Step> {
    let req = |id, check| Step { id, needs: &[], makes: false, refresh: false, fix: "", who: Who::Agent, hint: "", look: false, check, apply: None };
    let made = |s: Step| Step { makes: true, ..s };
    vec![
        req("gh", check_gh),
        req("wsl", check_wsl),
        req("installer", check_installer),
        req("space", check_space),
        req("owners", check_owners),
        step!("config", &[], check_config, apply_config, "check the directory is writable and the config is valid: ci-pool config validate"),
        Step { refresh: false, ..step!("binary", &["config"], check_binary, apply_binary, "let running jobs finish, then retry setup without --no-task or --no-start if the supervisor needs to drain") },
        made(step!("distro", &["config", "binary"], check_distro, apply_distro, "see the message; --rootfs FILE imports a root filesystem you have, --distro-dir DIR says where the image goes")),
        step!("guest-binary", &["distro", "binary"], check_guest_binary, apply_guest_binary, "build with deploy/build.ps1, which embeds the Linux binary"),
        made(step!("volume", &["distro", "binary"], check_volume, apply_volume, "see the message; the script is deploy/volume.sh and is safe to run again")),
        made(step!("runner-package", &["volume", "binary"], check_runner, apply_runner, "see the message; the script is deploy/runner.sh and is safe to run again")),
        step!("windows-runner-package", &["config"], check_win_runner, apply_win_runner, "see the message; `ci-pool runner-update` tries again. Jobs in the distro do not need it"),
        made(step!("guest-setup", &["runner-package", "guest-binary", "binary"], check_guest_setup, apply_guest_setup, "see the message; the script is deploy/provision.sh and is safe to run again")),
        made(step!("guest-config", &["guest-setup", "guest-binary", "binary"], check_guest_config, apply_guest_config, "run setup again; if it repeats, run ci-pool doctor")),
        Step { refresh: false, look: true, ..step!("service", &["guest-config", "binary"], check_service, apply_service, "run this from an elevated prompt") },
        Step { refresh: false, ..step!("launcher", &["service", "binary"], check_launcher, apply_launcher, "the service did not come up as set up: ci-pool doctor says why, schtasks /Run /TN ci-pool starts it") },
        step!("proof", &["service", "launcher"], check_proof, apply_proof, "see the message; ci-pool doctor says what is wrong, and --no-verify leaves the proof out"),
    ]
}

/// `setup --guest-only`: the one step that puts this program's Linux half into the install's
/// distro and checks it answers. Nothing else of a setup is in it.
pub fn guest_table() -> Vec<Step> {
    // Another account's install is not touched by this either: the same requirement stops it first.
    let installer = Step { id: "installer", needs: &[], makes: false, refresh: false, fix: "", who: Who::Agent, hint: "", look: false, check: check_installer, apply: None };
    vec![installer, Step { refresh: true, fix: "setup --guest-only", ..step!("guest-binary", &[], check_guest_binary, apply_guest_binary, "the distro did not take it within 120 seconds or does not answer: ci-pool doctor says why; run this again") }]
}

// ---------------------------------------------------------------- the context

impl Ctx {
    pub fn new(mut o: Opts, m: Box<dyn Machine>) -> Result<Ctx, String> {
        let mut f = m.facts(o.gh.as_deref());
        let probe = m.service();
        let me = m.current_user();
        let owner = plan::classify_owner(&probe, me.as_deref(), &|n| m.resolve_sid(n));
        let service = plan::service_of(&probe);
        let service_problem = plan::task_to_rewrite(&probe);
        let mut found_alive = None;
        let named_service = service.as_ref().map(|r| r.as_deref());
        let (mut path, taken) = plan::choose_config(o.config.as_deref(), &m.default_config_path(), named_service, &|p| m.is_file(p))?;
        let mut choices = Vec::new();
        if !f.skipped.is_empty() {
            choices.push(Choice { what: "skipped-drives".into(), value: f.skipped.iter().map(|s| format!("{}: ({})", s.0, s.1)).collect::<Vec<_>>().join("; "), why: "not searched for an install and not chosen for a new one".into() });
        }
        if taken {
            choices.push(Choice { what: "config".into(), value: path.clone(), why: "the service on this machine runs with it; that install is the one brought up to date (name another with --config)".into() });
        }
        if o.config.is_none() && service.is_none() {
            if let Some(h) = &o.home {
                path = format!("{}/ci-pool.toml", h.replace('\\', "/").trim_end_matches('/'));
                choices.push(Choice { what: "home".into(), value: path.clone(), why: "--home".into() });
            } else if !m.is_file(&path) {
                // An earlier run of setup may have made a home on another drive, a whole one or only
                // part of one (a killed run leaves a program, a state folder, a distro folder and no
                // config): look for it before choosing again, or every rerun starts another.
                let looked: Vec<(char, Result<Vec<&'static str>, String>)> = f.drives.iter().map(|d| (d.0, m.home_signs(d.0))).collect();
                let silent: Vec<&str> = looked.iter().filter_map(|(_, r)| r.as_ref().err().map(String::as_str)).collect();
                if !silent.is_empty() {
                    return Err(format!("{}: setup does not guess where an earlier install is when a drive cannot be searched; name it with --config FILE, or where the home goes with --home DIR", silent.join("; ")));
                }
                let found: Vec<(char, Vec<&'static str>)> = looked.into_iter().filter_map(|(l, r)| r.ok().map(|s| (l, s))).collect();
                let homes = plan::find_homes(&found, &f.distros);
                match homes.as_slice() {
                    [] => {
                        if f.drives.is_empty() && !f.skipped.is_empty() {
                            return Err(format!("no drive could be chosen for the home: {}; setup does not guess on a drive whose kind it could not read; name where it goes with --home DIR", f.skipped.iter().map(|s| format!("{}: ({})", s.0, s.1)).collect::<Vec<_>>().join("; ")));
                        }
                        if let Some((l, why)) = plan::pick_drive(&f.drives, f.system) {
                            path = format!("{l}:/ci-pool/ci-pool.toml");
                            choices.push(Choice { what: "home".into(), value: path.clone(), why });
                        }
                    }
                    [h] => {
                        path = format!("{}/ci-pool.toml", h.path);
                        if m.supervisor_alive(&h.path) {
                            found_alive = Some(h.path.clone());
                        }
                        let why = if h.signs.iter().any(|s| s == "config") {
                            "an install of ci-pool is already on this machine here; this run continues it".to_string()
                        } else {
                            format!("a part of an install of ci-pool is on this machine here ({}) with no config yet; this run continues it", h.signs.join(", "))
                        };
                        choices.push(Choice { what: "home".into(), value: path.clone(), why });
                    }
                    many => return Err(format!("more than one ci-pool home is on this machine: {}; name the one to use with --home (and remove the other when it is not wanted)", many.iter().map(plan::Home::say).collect::<Vec<_>>().join("; "))),
                }
            }
        }
        let home = Path::new(&path).parent().map(Path::to_path_buf).unwrap_or_else(|| PathBuf::from("."));
        let config_text = m.read_file(&path);
        // Without `--gh`, the config being updated says which gh its pool uses (`[host] gh`): the facts and the
        // config load run that one, not whichever is first on PATH.
        if o.gh.is_none() {
            let named = config_text.as_deref().and_then(|t| m.parse_config(&path, t).ok()).map(|c| c.host.gh).filter(|g| !g.trim().is_empty());
            if let Some(g) = named {
                f = m.facts(Some(&g));
                o.gh = Some(g);
            }
        }
        if o.guest_only && config_text.is_none() {
            return Err(format!("--guest-only puts the Linux half into the distro of an install that exists, and there is no config at {path}: name the install with --config"));
        }
        let registered: Vec<String> = f.distros.iter().map(|d| d.0.clone()).collect();
        let in_config = config_text.as_deref().map(plan::named_in);
        // What the install that is running says its distro is: its state directory's status.json.
        let running = config_text.as_deref().and_then(|t| m.parse_config(&path, t).ok()).and_then(|c| m.settle(c, &path).ok()).and_then(|c| m.read_file(&format!("{}/status.json", c.state_dir))).and_then(|t| plan::status_distro(&t));
        let named = plan::distro_name(o.distro.as_deref(), in_config.as_ref().map(|n| n.as_deref()), &registered, running.as_deref())?;
        let login = match &f.gh {
            Gh::In { login, .. } => Some(login.clone()),
            _ => None,
        };
        let cfg = match &config_text {
            Some(t) => {
                let mut c = m.parse_config(&path, t)?;
                if named.pin || in_config.as_ref().is_some_and(Option::is_none) {
                    c.wsl.distro = named.name.clone();
                }
                m.settle(c, &path)?
            }
            None => {
                let text = plan::new_config_text(super::TEMPLATE, &named.name, plan::default_owner(false, login.as_deref()).as_deref());
                m.settle(m.parse_config(&path, &text)?, &path)?
            }
        };
        choices.push(Choice {
            what: "distro".into(),
            value: named.name.clone(),
            why: match (&config_text, named.pin, &o.distro) {
                (None, _, Some(_)) => "--distro".into(),
                (None, _, None) => format!("a new install: the neutral name {}", plan::NEW_DISTRO),
                (Some(_), true, Some(_)) => "--distro".into(),
                (Some(_), true, None) if running.is_some() => "the distro the running install says it uses".into(),
                (Some(_), true, None) => format!("an existing install that never named its distro keeps {}", plan::LEGACY_DISTRO),
                (Some(_), false, _) => "the name in the existing config".into(),
            },
        });
        let exe = home.join("ci-pool.exe");
        let mut c = Ctx { o, f, path, home, exe, named, config_text, cfg, guest_text: Vec::new(), choices, service, service_problem, me, owner, found_alive, fix_now: None, m };
        c.say_ignored(in_config.as_ref().is_some_and(Option::is_some));
        let (value, why) = match (c.f.elevated, c.o.no_task) {
            (true, _) => ("yes", "this shell is elevated".to_string()),
            (false, true) => ("no", "this shell is not elevated; with --no-task no step needs it".to_string()),
            (false, false) => ("no", format!("only the step `service` (registering the task) needs an elevated PowerShell signed in as the same account; every other step runs from this shell. Run once from an elevated one: {}", c.elevated_line().unwrap_or_else(|| "setup".into()))),
        };
        c.choices.insert(0, Choice { what: "elevated".into(), value: value.into(), why });
        if c.distro_registered().is_none() {
            let dir = c.image_dir();
            let why = if c.o.distro_dir.is_some() { "--distro-dir".to_string() } else { format!("beside the pool's state, on the drive of the install ({})", fp(&dir).to_string().chars().next().unwrap_or('?')) };
            c.choices.push(Choice { what: "image-directory".into(), value: fp(&dir).to_string().replace('\\', "/"), why });
        }
        if c.config_text.is_none() {
            if let Some(o) = plan::default_owner(false, login.as_deref()) {
                c.choices.push(Choice { what: "owner".into(), value: o, why: "the account gh is logged in as; written into the new config only".into() });
            }
        }
        Ok(c)
    }

    /// Options that cannot apply to an install that is already there are said to be ignored.
    fn say_ignored(&mut self, config_names_distro: bool) {
        let installed = self.service.is_some() || self.config_text.is_some() || self.o.config.is_some();
        let mut ignored = Vec::new();
        if self.o.home.is_some() && installed {
            ignored.push(("--home", "an install is already there: this run repairs it where it is"));
        }
        if self.o.distro.is_some() && config_names_distro {
            ignored.push(("--distro", "the config already names its distro"));
        }
        if self.o.distro_dir.is_some() && self.distro_registered().is_some() {
            ignored.push(("--distro-dir", "the distro exists: its image stays where it is"));
        }
        for (flag, why) in ignored {
            self.choices.push(Choice { what: "ignored".into(), value: flag.into(), why: why.into() });
        }
    }

    /// The program as a person or an agent runs it: the installed one when it is there, else the
    /// one running now, by its full path (never the bare name, which finds whatever is first on PATH).
    fn program(&self) -> String {
        let installed = fp(&self.exe);
        if self.m.is_file(&installed) { installed } else { self.m.current_exe() }
    }

    /// The one line that needs an elevated prompt: the whole of `setup` (every step repeats safely), with the `gh` it was given.
    fn elevated_line(&self) -> Option<String> {
        match self.o.gh.as_deref() {
            Some(g) => self.line("setup --gh {}", &[g]),
            None => self.line(SETUP, &[]),
        }
    }

    /// The last line of a run: the installed program, quoted so that it can follow `&` as it is.
    pub fn program_line(&self) -> Option<String> {
        let installed = fp(&self.exe);
        self.m.is_file(&installed).then(|| fix::quoted(&installed).ok()).flatten().map(|q| format!("program: {q}"))
    }

    /// `& 'full\path\ci-pool.exe' <words>` with each `{}` of `words` replaced by the next of `vals`
    /// through `fix::arg`; None when a value cannot be put in a command (the fix is then words).
    fn line(&self, words: &str, vals: &[&str]) -> Option<String> {
        let mut out = format!("{} ", fix::program(&self.program()).ok()?);
        let mut it = vals.iter();
        for (i, part) in words.split("{}").enumerate() {
            if i > 0 {
                out.push_str(&fix::arg(it.next()?).ok()?);
            }
            out.push_str(part);
        }
        Some(out.trim_end().to_string())
    }

    /// A fix the agent can run, or words when a value in it is not safe to put in a command.
    fn agent(&self, words: &str, vals: &[&str], note: impl Into<String>) -> Fix {
        match self.line(words, vals) {
            Some(cmd) => Fix::agent(cmd).noting(note),
            None => Fix::by_hand(note),
        }
    }

    pub fn distro(&self) -> &str {
        &self.named.name
    }

    /// The directory of the distro of this name, when it exists.
    fn distro_registered(&self) -> Option<&str> {
        self.f.distros.iter().find(|d| d.0.eq_ignore_ascii_case(self.distro())).map(|d| d.1.as_str())
    }

    fn running(&self) -> bool {
        self.f.running.iter().flatten().any(|r| r.eq_ignore_ascii_case(self.distro()))
    }

    /// Why a distro is not looked at, when it is not running or the list of running ones could not be had.
    fn not_looked_at(&self) -> String {
        match self.f.running {
            None => format!("`wsl -l --running` did not answer, so it is not known whether {} runs: not looked at", self.distro()),
            Some(_) => format!("{} is not running or not there yet: not looked at", self.distro()),
        }
    }

    fn image_dir(&self) -> PathBuf {
        match &self.o.distro_dir {
            Some(d) => PathBuf::from(d),
            None => self.home.join("distro").join(self.distro()),
        }
    }

    /// What a command prints in the distro, when it is there and running: `--plan` never starts
    /// a distro to look at it.
    fn probe(&self, script: &str) -> Option<String> {
        if self.distro_registered().is_none() || !self.running() {
            return None;
        }
        self.m.root(self.distro(), &["/bin/sh", "-c", script], None, 60).ok()
    }
}

// ---------------------------------------------------------------- requirements

fn check_gh(c: &mut Ctx) -> State {
    let gh = match c.o.gh.as_deref().map(fix::program) {
        Some(Ok(p)) => p,
        _ => "gh".to_string(),
    };
    match prereq::gh_fix(&c.f.gh, &gh) {
        Some((why, fix)) => State::Blocked(why, fix),
        None => State::Done(match &c.f.gh {
            Gh::In { login, scopes: Some(s) } => {
                let warn = if prereq::missing_scopes(s, &["workflow"]).is_empty() { String::new() } else { "; WARN the token lacks the scope workflow, which only `ci-pool add` (when it opens the pull request that moves a repository's jobs to the pool) needs: gh auth refresh --scopes workflow".to_string() };
                format!("logged in as {login}, scopes {}{warn}", s.join(" "))
            }
            Gh::In { login, .. } => format!("logged in as {login}"),
            _ => String::new(),
        }),
    }
}

fn check_wsl(c: &mut Ctx) -> State {
    match prereq::wsl_fix(&c.f.wsl) {
        Some((why, fix)) => State::Blocked(why, fix),
        None => State::Done("WSL answers".into()),
    }
}

/// An install made by another account is theirs: its task runs as them, its distros are in their
/// WSL, and its files are theirs to change. Nothing here goes near it, and when it cannot be told
/// whose the service is, the run only reads: the run stops, and says what was not readable.
fn check_installer(c: &mut Ctx) -> State {
    match (&c.owner, &c.me) {
        (plan::Owner::Foreign(t), me) => State::Blocked(
            format!("the service on this machine was installed by the account {t}; this run is by {}", me.as_deref().unwrap_or("?")),
            Fix::by_hand(format!("run setup signed in as {t} (the install is theirs), or have {t} remove it first: schtasks /Delete /TN ci-pool /F and wsl --unregister <its distro>, both run as {t}")),
        ),
        (plan::Owner::Unknown(why), _) => State::Blocked(
            format!("whose the service of this machine is cannot be read ({why}); this run only reads and changes nothing"),
            match c.elevated_line() {
                Some(cmd) => Fix::person(cmd),
                None => Fix::by_hand(""),
            }
            .noting("run setup from an elevated PowerShell (Run as administrator) signed in as the account that will own the pool: there the Task Scheduler can be read, so the service is either seen or known to be absent, and setup goes on from that"),
        ),
        _ => match &c.found_alive {
            Some(home) => State::Blocked(
                format!("a ci-pool home was found at {home} by what is in it, and a supervisor there looks alive (a fresh status.json or a held lock); this run cannot show it is its own, so it writes nothing there"),
                Fix::by_hand(format!("if {home} is this account's pool, name it with --config (its ci-pool.toml) or --home; if it is another account's, run setup signed in as that account")),
            ),
            None => State::Done("no other account's install is in the way".into()),
        },
    }
}

fn check_space(c: &mut Ctx) -> State {
    if c.distro_registered().is_some() {
        return State::Done(format!("{} exists: no image to make", c.distro()));
    }
    let dir = c.image_dir();
    let letter = fp(&dir).to_string().chars().next().unwrap_or('?').to_ascii_uppercase();
    let free = c.f.drives.iter().find(|d| d.0 == letter).map(|d| d.1).or_else(|| c.m.free_mb(letter));
    let Some(free) = free else { return State::Done(format!("free space of {}: not readable here, not checked", fp(&dir))) };
    match plan::space_check(&format!("{letter}:"), free, plan::NEED_FREE_MB) {
        Ok(m) => State::Done(m),
        Err(e) => {
            let other = c.f.drives.iter().filter(|d| d.0 != letter && d.1 >= plan::NEED_FREE_MB).max_by_key(|d| d.1);
            let fix = match other {
                Some((l, _)) => c.agent("setup --distro-dir {}", &[&format!("{l}:/ci-pool/distro/{}", c.distro())], format!("{letter}: has too little room; the image goes to {l}: instead")),
                None => Fix::by_hand(format!("free {} MB on {letter}: (or connect a drive with that much room) and run setup again", plan::NEED_FREE_MB.saturating_sub(free))),
            };
            State::Blocked(e, fix)
        }
    }
}

fn check_owners(c: &mut Ctx) -> State {
    let login = match &c.f.gh {
        Gh::In { login, .. } => Some(login.clone()),
        _ => None,
    };
    let Some(text) = &c.config_text else {
        return State::Done(match login {
            Some(l) => format!("a new config serves {l}, the account gh is logged in as"),
            None => "a new config is written; gh must be logged in for it to name an owner".into(),
        });
    };
    let empty = match c.m.parse_config(&c.path, text) {
        Ok(k) => k.owners.is_empty() && k.repos.is_empty() && k.orgs.is_empty(),
        Err(e) => return State::Blocked(format!("{} does not load: {}", c.path, e.lines().next().unwrap_or("")), c.agent("config validate {}", &[&c.path.clone()], "the message says which key and line")),
    };
    if !empty {
        return State::Done("the config names what to serve".into());
    }
    let fix = match login {
        Some(l) => c.agent("add {} --no-pr --config {}", &[&l, &c.path.clone()], "names the account the pool serves in the config"),
        None => Fix::by_hand(format!("name the account or organization the pool serves in {} (ci-pool add NAME --no-pr --config FILE)", c.path)),
    };
    State::Blocked(format!("{} serves nothing: owners is empty", c.path), fix)
}

/// The fix for a single sign-on refusal whose address is not one to follow.
fn sso_words() -> Fix {
    Fix::by_hand("authorize the gh token for the organization in GitHub's settings (Settings, Developer settings, Personal access tokens, Configure SSO), then run setup again")
}

// ---------------------------------------------------------------- the steps

/// A path with forward slashes, as the config and the plan write them.
fn fp(p: &Path) -> String {
    p.display().to_string().replace('\\', "/")
}

fn check_binary(c: &mut Ctx) -> State {
    let same = c.m.is_this_program(&c.exe);
    if same && c.m.home_current(&c.cfg, &c.exe, &c.path) {
        State::Done(format!("{} (already in place)", fp(&c.exe)))
    } else if same {
        State::Todo(format!("writes current.json beside {}: the service starts the program the home names", fp(&c.exe)))
    } else {
        State::Todo(format!("copies this program to {}", fp(&c.exe)))
    }
}

fn apply_binary(c: &mut Ctx) -> Result<String, String> {
    // A running supervisor is asked to finish its jobs and leave only when this run is going to
    // start one again; the machine finds it by the lock of the config's own `state_dir`.
    let restart = !c.o.no_task && !c.o.no_start;
    c.m.place_binary(&c.cfg, &c.exe, &c.path, restart, c.o.wait_secs)
}

fn check_distro(c: &mut Ctx) -> State {
    if let Some(dir) = c.distro_registered() {
        return State::Done(format!("{} exists (image in {dir})", c.distro()));
    }
    let from = match &c.o.rootfs {
        Some(f) => format!("the root filesystem {f}"),
        None => format!("{} {} ({} MB from {}, checked against its published SHA-256)", rootfs::ROCKY.distribution, rootfs::ROCKY.version, rootfs::ROCKY.bytes / 1_048_576, rootfs::ROCKY.host),
    };
    State::Todo(format!("imports {from} as {}, image in {}", c.distro(), fp(&c.image_dir())))
}

fn apply_distro(c: &mut Ctx) -> Result<String, String> {
    let d = c.distro().to_string();
    let mut made = String::new();
    if c.distro_registered().is_none() {
        let dir = c.image_dir();
        let (file, downloaded) = match c.o.rootfs.clone() {
            Some(f) if c.m.is_file(&f) => (PathBuf::from(f), false),
            Some(f) => return Err(format!("--rootfs {f} is not a file")),
            None => {
                println!("     distro: downloading {} ({} MB) from {}", rootfs::ROCKY.version, rootfs::ROCKY.bytes / 1_048_576, rootfs::ROCKY.host);
                (c.m.fetch_rootfs(&c.home.join("rootfs"))?, true)
            }
        };
        // The downloaded image stays until the import worked: a failed import does not download again.
        c.m.import_distro(&d, &dir, &file)?;
        if downloaded {
            c.m.discard(&file, &c.home.join("rootfs"));
        }
        c.f.distros = c.m.distros();
        made = format!("imported as {d}, image in {}; ", fp(&dir));
    } else if let Some(dir) = c.distro_registered().map(str::to_string) {
        // The distro is registered, so its import is done: a marker of it that is still there is stale.
        if c.m.remove_import_marker(&dir, &d)? {
            made = "the stale marker of its finished import was removed; ".into();
        }
    }
    c.m.root(&d, &["/bin/true"], None, 120).map(|_| format!("{made}{d} answers"))
}

fn check_guest_binary(c: &mut Ctx) -> State {
    if !c.running() {
        return State::Todo(format!("installs {} in {} ({})", c.cfg.wsl.bin, c.distro(), c.not_looked_at()));
    }
    match c.m.guest_info(&c.cfg) {
        Ok(p) if p == wsl::PROTO => State::Done(format!("{} speaks protocol {p}", c.cfg.wsl.bin)),
        Ok(p) => State::Todo(format!("the installed guest speaks protocol {p}, this program needs {}", wsl::PROTO)),
        Err(_) => State::Todo(format!("installs {} in {}", c.cfg.wsl.bin, c.distro())),
    }
}

/// How long putting the Linux half in the distro may take before it fails.
const GUEST_SECS: u64 = 120;

fn apply_guest_binary(c: &mut Ctx) -> Result<String, String> {
    guest_step(&*c.m, &c.cfg)
}

/// Puts this program's Linux half into the install's distro and checks it answers with this
/// program's protocol. The one step of `setup --guest-only`, a function over a machine so the
/// supervisor can call it at its own start (through `setup::guest_step_here`). When jobs run in the
/// distro and the installed half speaks another protocol it refuses in one line: replacing it would
/// cut them, and the caller decides when to try again.
pub fn guest_step(m: &dyn Machine, cfg: &Config) -> Result<String, String> {
    let (d, bin) = (cfg.wsl.distro.clone(), cfg.wsl.bin.clone());
    let image = m.guest_image();
    let installed = m.guest_info(cfg);
    if image.is_empty() {
        return installed.and_then(|p| if p == wsl::PROTO { Ok(format!("kept the installed one (protocol {p}); this build carries none")) } else { Err(format!("installed guest speaks protocol {p}, need {}", wsl::PROTO)) });
    }
    if let Ok(p) = installed {
        if p != wsl::PROTO && m.jobs_in_distro(cfg) {
            return Err(format!("jobs are running in {d} and its Linux half speaks protocol {p}, this program needs {}: not replaced now, run this again when no job runs", wsl::PROTO));
        }
    }
    m.root(&d, &["/bin/sh", "-c", "set -e; mkdir -p \"$(dirname \"$0\")\"; cat > \"$0.new\"; chmod 755 \"$0.new\"; mv \"$0.new\" \"$0\"", &bin], Some(image.clone()), GUEST_SECS)?;
    // The guest must now answer with this program's protocol.
    match m.guest_info(cfg) {
        Ok(p) if p == wsl::PROTO => Ok(format!("{bin} ({} KB), protocol {p}", image.len() / 1024)),
        Ok(p) => Err(format!("{bin} was written but answers protocol {p}, this program needs {}", wsl::PROTO)),
        Err(e) => Err(format!("{bin} was written but does not answer: {e}")),
    }
}

/// Runs a script of `deploy/` in the distro and says its last line.
fn script(c: &Ctx, text: &str, secs: u64) -> Result<String, String> {
    c.m.root(c.distro(), &["/bin/sh", "-s"], Some(text.as_bytes().to_vec()), secs).map(|s| s.trim().lines().last().unwrap_or("").to_string())
}

fn probed(c: &Ctx, script: &str, want: &str, done: &str, todo: &str) -> State {
    match c.probe(script) {
        Some(o) if o.contains(want) => State::Done(done.into()),
        Some(_) => State::Todo(todo.into()),
        None => State::Todo(format!("{todo} ({})", c.not_looked_at())),
    }
}

fn check_volume(c: &mut Ctx) -> State {
    probed(c, "findmnt -no FSTYPE /var/ci", "xfs", "/var/ci is an XFS volume", "makes the XFS job volume (deploy/volume.sh)")
}

fn apply_volume(c: &mut Ctx) -> Result<String, String> {
    script(c, super::VOLUME, 900)
}

fn check_runner(c: &mut Ctx) -> State {
    probed(c, "test -x /opt/ci/runner/current/bin/Runner.Listener && echo yes", "yes", "a runner package is installed", "installs the runner package (deploy/runner.sh)")
}

fn apply_runner(c: &mut Ctx) -> Result<String, String> {
    script(c, super::RUNNER, 900)
}

fn check_win_runner(c: &mut Ctx) -> State {
    match c.m.win_runner(&c.cfg.win.dir) {
        Some(v) => State::Done(format!("Windows runner {v} is installed")),
        None => State::Todo("downloads GitHub's Windows runner package (jobs in the distro do not need it)".into()),
    }
}

fn apply_win_runner(c: &mut Ctx) -> Result<String, String> {
    c.m.runner_update(&c.cfg, c.o.gh.as_deref())
}

fn check_guest_setup(c: &mut Ctx) -> State {
    probed(c, "id runner >/dev/null 2>&1 && systemctl is-enabled ci-pool-gc.timer", "enabled", "the runner user, limits and timers are in place", "sets up the runner user, limits and timers (deploy/provision.sh)")
}

fn apply_guest_setup(c: &mut Ctx) -> Result<String, String> {
    // Settings in /etc/wsl.conf only apply to a fresh start of the distro, and a fresh start cuts
    // every job running in it: it is done only when the file changed (or an earlier run left it
    // pending) and no job runs. Otherwise it is recorded for the supervisor, which does it when idle.
    let conf = |c: &Ctx| c.m.root(c.distro(), &["/bin/sh", "-c", "if [ -e /etc/wsl.conf ]; then cat /etc/wsl.conf; fi"], None, 60).map_err(|e| format!("/etc/wsl.conf could not be read in {}: {e}", c.distro()));
    let before = conf(c)?;
    script(c, super::PROVISION, 1800)?;
    let done = "runner package, user, limits and timers in place";
    let changed = conf(c)? != before;
    let earlier = c.m.restart_pending(&c.cfg);
    if !changed && earlier.is_none() {
        return Ok(format!("{done}; the distro needs no restart"));
    }
    let d = c.distro().to_string();
    let why = if changed { "/etc/wsl.conf changed".to_string() } else { earlier.map(|e| e.1).unwrap_or_default() };
    let jobs = c.m.jobs_in_distro(&c.cfg);
    // The marker first: whatever happens next (a job runs, someone is in the distro, the supervisor is slow), the restart is not forgotten.
    let reason = if jobs { format!("{why}; jobs were running in {d} (or could not be counted)") } else { why.clone() };
    c.m.note_restart_pending(&c.cfg, &reason).map_err(|e| format!("{done}, but the pending restart of {d} could not be recorded: {e}"))?;
    // A supervisor that runs restarts the distro under the rules it has for it (no job, no command of someone else, the gap): setup waits for it.
    if c.m.supervisor_runs(&c.cfg) {
        c.m.await_restart(&c.cfg, c.o.wait_secs)?;
        return Ok(format!("{done}; {d} restarted by the supervisor ({why})"));
    }
    if jobs {
        let cmd = fix::arg(&d).map(|a| format!("wsl --terminate {a}")).unwrap_or_else(|_| "wsl --terminate <the distro>".into());
        return Ok(format!("{done}; {why} and jobs are running in {d} (or cannot be counted), so it is NOT restarted now: a restart of the distro is pending, recorded in the state folder; the supervisor does it when no job runs in it, or run `{cmd}` yourself when none does"));
    }
    match c.m.terminate(&c.cfg) {
        Ok(()) => {
            c.m.clear_restart_pending(&c.cfg).map_err(|e| format!("{done}; {d} restarted, but its pending marker could not be removed: {e}"))?;
            Ok(format!("{done}; {d} restarted ({why})"))
        }
        Err(e) => Err(format!("{done}, but {d} could not be restarted to apply /etc/wsl.conf: {e} (the restart stays pending: run setup again when it can)")),
    }
}

fn check_guest_config(c: &mut Ctx) -> State {
    let p = c.cfg.wsl.guest_config.clone();
    probed(c, &format!("test -s {p} && echo yes"), "yes", &format!("{p} and the job-start hook are in place"), &format!("writes {p} and the job-start hook"))
}

fn apply_guest_config(c: &mut Ctx) -> Result<String, String> {
    if c.guest_text.is_empty() {
        return Err("no config to hand the guest".into());
    }
    c.m.guest_sync(&c.cfg, &c.guest_text).map(|_| format!("{} and the job-start hook", c.cfg.wsl.guest_config))
}

fn check_service(c: &mut Ctx) -> State {
    if c.o.no_task {
        return State::Skip("--no-task".into());
    }
    match &c.service {
        Some(_) => match &c.service_problem {
            None => State::Done("registered as the task ci-pool".into()),
            // Writing the task again is registering it: the same elevated prompt.
            Some(p) if !c.f.elevated => State::Blocked(format!("the registered task would not bring the pool back ({p}) and writing it again needs an elevated prompt, which this one is not"), match c.elevated_line() { Some(cmd) => Fix::person(cmd), None => Fix::by_hand("") }.noting("run it from PowerShell opened with Run as administrator, signed in as the account that owns the pool; or add --no-task to leave the task as it is")),
            Some(p) => State::Todo(format!("writes the task ci-pool again, in place ({p}){}", if c.o.no_start { "" } else { "; the supervisor that runs is not stopped" })),
        },
        // Only registering needs an elevated prompt: an install that has its service is repaired from any.
        None if !c.f.elevated => State::Blocked("registering the service needs an elevated prompt and this one is not".into(), match c.elevated_line() { Some(cmd) => Fix::person(cmd), None => Fix::by_hand("") }.noting("run it from PowerShell opened with Run as administrator, signed in as the account that will own the pool; or add --no-task to install without the service")),
        None => State::Todo(format!("registers the task ci-pool to start with the machine{}", if c.o.no_start { "" } else { " and starts it" })),
    }
}

fn apply_service(c: &mut Ctx) -> Result<String, String> {
    c.m.register_service(&c.exe, &c.path, &c.home, !c.o.no_start)
}

/// The service is a launcher over the program that was set up, not a plain supervisor and not an older version.
fn check_launcher(c: &mut Ctx) -> State {
    if c.o.no_task {
        return State::Skip("--no-task".into());
    }
    if c.o.no_start {
        return State::Skip("--no-start: the service is not started".into());
    }
    match c.m.launcher_runs(&c.cfg, &c.exe, &c.path) {
        Ok(m) => State::Done(m),
        Err(_) => State::Todo("starts the service when no launcher runs, and reads back that a launcher runs this program".into()),
    }
}

fn apply_launcher(c: &mut Ctx) -> Result<String, String> {
    let command = c.line(SETUP, &[]).unwrap_or_else(|| "ci-pool setup".into());
    c.m.bring_up(&c.cfg, &c.exe, &c.path, &command)
}

fn check_proof(c: &mut Ctx) -> State {
    let why = if c.o.no_task {
        "--no-task: the service is not registered"
    } else if c.o.no_start {
        "--no-start: the service is not started, so there is nothing to prove yet"
    } else if c.o.no_verify {
        "--no-verify"
    } else if c.service.is_some() && !c.o.prove {
        "the pool already runs: a repair does not run the proof job again (--prove does)"
    } else {
        return State::Todo("runs a stand-in job through the distro slot, one through the Windows slot when its runner package is there, and one registration with GitHub".into());
    };
    State::Skip(why.into())
}

fn apply_proof(c: &mut Ctx) -> Result<String, String> {
    c.m.prove(&c.cfg, &c.path)
}

// ---------------------------------------------------------------- walking the table

/// One line of output of `walk`.
pub struct Line {
    pub id: &'static str,
    pub state: State,
    /// The step ran (only in a real run).
    pub applied: bool,
    /// Failed while applying.
    pub failed: bool,
}

/// Goes through the table. With `apply` false it only checks (the plan); with `apply` true it
/// does what each step finds to do. `say` gets each line as it is known. A real run ends after
/// the requirements when any of them is blocked: nothing has been changed by then.
pub fn walk(c: &mut Ctx, apply: bool, say: &mut dyn FnMut(&Line, &Step)) -> Vec<Line> {
    walk_over(c, &table(), apply, say)
}

fn walk_over(c: &mut Ctx, steps: &[Step], apply: bool, say: &mut dyn FnMut(&Line, &Step)) -> Vec<Line> {
    let mut in_place: HashMap<&'static str, bool> = HashMap::new();
    let mut lines: Vec<Line> = Vec::new();
    let first_change = steps.iter().position(|s| s.apply.is_some()).unwrap_or(steps.len());
    for (i, s) in steps.iter().enumerate() {
        if apply && i == first_change && lines.iter().any(|l| matches!(l.state, State::Blocked(..))) {
            break;
        }
        let (line, placed) = match plan::waits_for(s.needs, &|n| in_place.get(n).copied().unwrap_or(false) || (!apply && (s.look || !steps.iter().any(|x| x.id == n && x.makes)))) {
            Some(dep) => {
                let state = if apply { State::Skip(format!("{dep} did not pass")) } else { State::Todo(format!("after {dep}")) };
                (Line { id: s.id, state, applied: false, failed: false }, false)
            }
            None => one(c, s, apply),
        };
        in_place.insert(s.id, placed);
        say(&line, s);
        lines.push(line);
    }
    lines
}

/// One step: its line, and whether it is in place for the steps that need it.
fn one(c: &mut Ctx, s: &Step, apply: bool) -> (Line, bool) {
    let line = |state, applied, failed| Line { id: s.id, state, applied, failed };
    let state = (s.check)(c);
    let runs = apply && s.apply.is_some();
    match state {
        State::Blocked(..) => (line(state, false, false), false),
        State::Skip(_) => (line(state, false, false), true),
        State::Done(_) if !(runs && s.refresh) => (line(state, false, false), true),
        _ if !runs => (line(state, false, false), false),
        _ => match (s.apply.expect("a step that runs has an apply"))(c) {
            Ok(m) => (line(State::Done(m), true, false), true),
            Err(e) => {
                let fix = c.fix_now.take().unwrap_or_else(|| Fix { command: c.line(if s.fix.is_empty() { SETUP } else { s.fix }, &[]).unwrap_or_default(), who: s.who, note: s.hint.to_string() });
                (line(State::Blocked(e, fix), true, true), false)
            }
        },
    }
}

/// A real run of the one step of `--guest-only`.
pub fn walk_guest(c: &mut Ctx, say: &mut dyn FnMut(&Line, &Step)) -> Vec<Line> {
    walk_over(c, &guest_table(), true, say)
}

/// The plan of this machine: the checks of every step, nothing changed.
pub fn plan(c: &mut Ctx) -> Plan {
    plan_over(c, &table())
}

/// The same for any table (the one step of `--guest-only` has its own).
pub fn plan_over(c: &mut Ctx, steps: &[Step]) -> Plan {
    let lines = walk_over(c, steps, false, &mut |_, _| {});
    let reports = lines.iter().zip(steps).map(|(l, s)| Report::of(l.id, &l.state, &Fix { command: if s.fix.is_empty() { String::new() } else { c.line(s.fix, &[]).unwrap_or_default() }, who: s.who, note: String::new() })).collect();
    plan::plan_of(c.choices.clone(), reports)
}

mod config_step;
use config_step::{apply_config, check_config};

#[cfg(test)]
mod tests;
