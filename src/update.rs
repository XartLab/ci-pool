//! `ci-pool update`: the installed program is replaced by the newest release of the project.
//!
//! The decisions (which version is newer, which asset to take, whether a download may be
//! installed, whether it is time to look, what to roll back to, whether an install worked) are
//! pure functions at the top with their tests; the network and the files are below them.
//!
//! How an update goes: nothing is touched until the download is whole, its SHA-256 matches the
//! release's `.sha256` file and its attestation verifies against the current tag commit. The
//! program goes into a folder of its own under `versions\` (written once, never changed), is
//! checked there, and is handed to the service: the launcher (`<home>\ci-pool.exe`, `launcher.rs`)
//! starts it when the supervisor has left, judges it from what it does, and starts the program that
//! was current again if it is no good. No program file is ever renamed, replaced or removed
//! (`layout.rs` has the layout, `flow.rs` the steps), so a death in the middle has nothing to put right.
// A test build has no real machine, so what only the real machine calls is unused there.
#![cfg_attr(test, allow(dead_code, unused_imports))]

use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::Value;

mod acl;
mod doctor;
mod ending;
mod flow;
mod guestbin;
pub mod install;
mod launcher;
pub mod layout;
mod proc;
mod realenv;
#[cfg(not(test))]
mod source;
pub(crate) mod trust;
#[cfg(test)]
mod testutil;

pub use doctor::doctor_lines;
pub use guestbin::{can_install as guest_can_install, guest_action, install as guest_install, parse_version as guest_version, GuestAction};
pub use launcher::forward;

pub use crate::config::DEFAULT_REPO;
use crate::config::Config;
use crate::gh::Gh;
use crate::util::now;

pub const EXE_ASSET: &str = "ci-pool.exe";
pub const SUM_ASSET: &str = "ci-pool.exe.sha256";
/// The program is about 10 MB; a download past this is not it.
pub const MAX_EXE_BYTES: u64 = 256 * 1024 * 1024;
pub const MAX_SUM_BYTES: u64 = 4096;
const API_SECS: u64 = 30;
const DOWNLOAD_SECS: u64 = 900;
const MAX_HOPS: usize = 5;
/// How often the supervisor looks, when `[update] auto` is on.
pub const CHECK_EVERY_SECS: u64 = 24 * 3600;
/// The hosts a release and its files come from. Anything else is refused, also after a redirect.
const HOSTS: &[&str] = &["api.github.com", "github.com", "objects.githubusercontent.com", "release-assets.githubusercontent.com", "github-releases.githubusercontent.com"];
const API_HOST: &str = "api.github.com";

// ---------------------------------------------------------------- decisions

/// A version as the tags and `Cargo.toml` write it: `1.2.3`, `v1.2.3`, `1.2.3-rc.1`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Version {
    core: [u64; 3],
    pre: Option<String>,
}

impl Version {
    pub fn parse(s: &str) -> Option<Version> {
        let s = s.strip_prefix('v').unwrap_or(s);
        let valid = |part: &str| part.split('.').all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'));
        let s = match s.split_once('+') {
            Some((v, build)) if valid(build) => v,
            Some(_) => return None,
            None => s,
        };
        let (core, pre) = match s.split_once('-') {
            Some((c, p)) if valid(p) && !p.split('.').any(|n| n.len() > 1 && n.starts_with('0') && n.bytes().all(|b| b.is_ascii_digit())) => (c, Some(p.to_string())),
            Some(_) => return None,
            None => (s, None),
        };
        let mut it = core.split('.').map(|n| if (n.len() > 1 && n.starts_with('0')) || !n.bytes().all(|b| b.is_ascii_digit()) { None } else { n.parse::<u64>().ok() });
        let v = Version { core: [it.next()??, it.next()??, it.next()??], pre };
        it.next().is_none().then_some(v)
    }
}

fn pre_order(a: &str, b: &str) -> std::cmp::Ordering {
    use std::cmp::Ordering::*;
    let (mut x, mut y) = (a.split('.'), b.split('.'));
    loop {
        match (x.next(), y.next()) {
            (None, None) => return Equal,
            (None, Some(_)) => return Less,
            (Some(_), None) => return Greater,
            (Some(p), Some(q)) => {
                let numeric = |s: &str| s.bytes().all(|b| b.is_ascii_digit());
                let o = match (numeric(p), numeric(q)) {
                    (true, true) => p.len().cmp(&q.len()).then_with(|| p.cmp(q)),
                    (true, false) => Less,
                    (false, true) => Greater,
                    (false, false) => p.cmp(q),
                };
                if o != Equal {
                    return o;
                }
            }
        }
    }
}

impl Ord for Version {
    fn cmp(&self, o: &Version) -> std::cmp::Ordering {
        self.core.cmp(&o.core).then_with(|| match (&self.pre, &o.pre) {
            (None, None) => std::cmp::Ordering::Equal,
            (None, Some(_)) => std::cmp::Ordering::Greater,
            (Some(_), None) => std::cmp::Ordering::Less,
            (Some(a), Some(b)) => pre_order(a, b),
        })
    }
}

impl PartialOrd for Version {
    fn partial_cmp(&self, o: &Version) -> Option<std::cmp::Ordering> {
        Some(self.cmp(o))
    }
}

#[derive(Debug, PartialEq)]
pub enum Plan {
    /// Installed is the newest.
    UpToDate,
    Install { downgrade: bool },
}

/// What to do about `latest` when `installed` runs. An older release is installed only when the
/// person said so; a version that does not read is never guessed at.
pub fn plan(installed: &str, latest: &str, allow_downgrade: bool) -> Result<Plan, String> {
    let have = Version::parse(installed).ok_or_else(|| format!("the installed version '{installed}' is not a version number"))?;
    let new = Version::parse(latest).ok_or_else(|| format!("the release version '{latest}' is not a version number"))?;
    match new.cmp(&have) {
        std::cmp::Ordering::Equal => Ok(Plan::UpToDate),
        std::cmp::Ordering::Greater => Ok(Plan::Install { downgrade: false }),
        std::cmp::Ordering::Less if allow_downgrade => Ok(Plan::Install { downgrade: true }),
        std::cmp::Ordering::Less => Err(format!("the newest release ({latest}) is older than the installed version ({installed}): refused; --allow-downgrade installs it anyway")),
    }
}

/// One file of a release.
#[derive(Debug, PartialEq, Clone)]
pub struct Asset {
    pub size: u64,
    /// `browser_download_url`: for a public repository, no token.
    pub public_url: String,
    /// The API address of the asset: for a private repository, with the token.
    pub api_url: String,
}

#[derive(Debug, PartialEq)]
pub struct Release {
    pub tag: String,
    /// The tag without its `v`.
    pub version: String,
    pub exe: Asset,
    pub sum: Asset,
}

/// The release's program and checksum files, by exact name. A draft, a pre-release, a missing
/// file or one past its size cap is an error that says what is wrong with the release.
pub fn pick_assets(rel: &Value) -> Result<Release, String> {
    let tag = rel["tag_name"].as_str().ok_or("the release has no tag")?.to_string();
    if rel["draft"].as_bool() == Some(true) || rel["prerelease"].as_bool() == Some(true) {
        return Err(format!("release {tag} is a draft or a pre-release: refused"));
    }
    let version = tag.strip_prefix('v').filter(|_| Version::parse(&tag).is_some_and(|v| v.pre.is_none())).ok_or_else(|| format!("the release tag '{tag}' is not a stable version number"))?.to_string();
    let find = |name: &str, cap: u64| -> Result<Asset, String> {
        let a = rel["assets"].as_array().and_then(|l| l.iter().find(|a| a["name"].as_str() == Some(name))).ok_or_else(|| format!("release {tag} has no {name}{}", if name == SUM_ASSET { ": refusing to install without a checksum" } else { "" }))?;
        let size = a["size"].as_u64().unwrap_or(0);
        if size == 0 || size > cap {
            return Err(format!("{name} of release {tag} is {size} bytes, outside 1..={cap}: refused"));
        }
        Ok(Asset { size, public_url: a["browser_download_url"].as_str().unwrap_or("").to_string(), api_url: a["url"].as_str().unwrap_or("").to_string() })
    };
    Ok(Release { tag: tag.clone(), version, exe: find(EXE_ASSET, MAX_EXE_BYTES)?, sum: find(SUM_ASSET, MAX_SUM_BYTES)? })
}

/// Where a file is read from and whether the token goes along. A private repository's files are
/// only readable through the API with the token; a public one's come from the release host with none.
pub fn source(a: &Asset, private: bool) -> (&str, bool) {
    if private { (&a.api_url, true) } else { (&a.public_url, false) }
}

/// The host of an `https` address, or why the address is refused.
pub fn host_of(url: &str) -> Result<String, String> {
    let rest = url.strip_prefix("https://").ok_or_else(|| format!("{url}: only https addresses are followed"))?;
    let host = rest.split(['/', '?', '#']).next().unwrap_or("");
    // A user name or a port stays in `host`, so it never equals a name of the list.
    Ok(host.to_ascii_lowercase())
}

/// Whether a download may be fetched from (or redirected to) this address.
pub fn url_allowed(url: &str) -> Result<(), String> {
    let h = host_of(url)?;
    if HOSTS.contains(&h.as_str()) { Ok(()) } else { Err(format!("{url}: {h} is not a GitHub release host: refused")) }
}

/// Whether the token goes with a request to this address: the API host only, so it never reaches
/// the host a redirect leads to.
pub fn token_goes(url: &str, first_hop: bool, wanted: bool) -> bool {
    wanted && first_hop && host_of(url).is_ok_and(|h| h == API_HOST)
}

/// `Location` as an absolute address, given the address that answered.
pub fn resolve(base: &str, location: &str) -> String {
    if location.starts_with("https://") || location.starts_with("http://") {
        location.to_string()
    } else if location.starts_with('/') {
        let host_end = base.strip_prefix("https://").map(|r| "https://".len() + r.find('/').unwrap_or(r.len())).unwrap_or(base.len());
        format!("{}{}", &base[..host_end], location)
    } else {
        location.to_string()
    }
}

/// The SHA-256 a `.sha256` file names: a bare digest, or `sha256sum`'s `<digest>  ci-pool.exe`
/// (a line naming another file is refused).
pub fn expected_sum(text: &str) -> Result<String, String> {
    let line = text.lines().find(|l| !l.trim().is_empty()).ok_or("the checksum file is empty")?;
    let mut it = line.split_whitespace();
    let digest = it.next().unwrap_or("").to_ascii_lowercase();
    if digest.len() != 64 || !digest.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("the checksum file does not start with a SHA-256 digest".into());
    }
    match it.next().map(|n| n.trim_start_matches('*')) {
        Some(n) if n != EXE_ASSET => Err(format!("the checksum file is for {n}, not {EXE_ASSET}")),
        _ => Ok(digest),
    }
}

/// The downloaded bytes are the ones the release's checksum names.
pub fn verify(got_hex: &str, expected: &str) -> Result<(), String> {
    if got_hex.eq_ignore_ascii_case(expected) { Ok(()) } else { Err(format!("the download has sha256 {got_hex}, the release says {expected}: not installed")) }
}

/// Whether it is time to look at the releases again.
pub fn due(checked_at: u64, now: u64, every: u64) -> bool {
    checked_at == 0 || now.saturating_sub(checked_at) >= every || checked_at > now + every
}

/// Whether the supervisor starts an update on its own: `latest` is newer, `current.json` does not say it
/// failed (a bad release is not tried every day; the next one is) and a person did not roll back from it
/// (what was declined is never installed by itself; a newer release is).
pub fn should_auto_install(st: &State, cur: &layout::Current, installed: &str, latest: &str, now: u64) -> bool {
    let same = |v: &str| Version::parse(v).is_some_and(|v| Version::parse(latest).is_some_and(|l| l == v));
    // Whether a version may be tried is asked of `current.json`'s record alone (`Current::auto_may_try`:
    // failed never, not judged again after a day and at most `MAX_NOT_JUDGED` times). `update.json`'s
    // `failed` is what was last attempted, for display; it gates nothing.
    matches!(plan(installed, latest, false), Ok(Plan::Install { .. })) && !same(&st.declined) && cur.auto_may_try(latest, now)
}

/// What `update.json` in the state directory remembers: when the releases were last looked at,
/// what the newest was, and the last update that failed.
#[derive(Serialize, Deserialize, Default, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct State {
    pub checked_at: u64,
    pub latest: String,
    pub failed: Option<Failed>,
    /// The version that was installed before the last update.
    pub previous: String,
    /// A version a person rolled back from: `auto` never installs it (a newer one is).
    pub declined: String,
    /// Why the last look at the releases failed; empty when it worked.
    pub look_error: String,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Failed {
    pub at: u64,
    pub version: String,
    pub why: String,
}

impl State {
    fn read(state_dir: &str) -> Result<State, String> {
        let path = format!("{state_dir}/update.json");
        match std::fs::read_to_string(&path) {
            Ok(t) => serde_json::from_str(&t).map_err(|e| format!("{path}: {e}")),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(State::default()),
            Err(e) => Err(format!("{path}: {e}")),
        }
    }

    /// Saved in the state directory; a write that fails is said, not swallowed.
    pub fn save(&self, state_dir: &str) -> Result<(), String> {
        let text = serde_json::to_vec_pretty(self).map_err(|e| e.to_string())?;
        crate::util::write_atomic(format!("{state_dir}/update.json"), &text).map_err(|e| format!("write {state_dir}/update.json: {e}"))
    }

    pub fn checked(&self, now: u64, latest: &str) -> State {
        State { checked_at: now, latest: latest.to_string(), look_error: String::new(), ..self.clone() }
    }

    /// The look at the releases failed.
    pub fn look_failed(&self, why: &str) -> State {
        State { look_error: why.to_string(), ..self.clone() }
    }

    /// A person rolled back from `version`.
    pub fn rolled_back_from(&self, version: &str) -> State {
        State { declined: version.to_string(), ..self.clone() }
    }

    pub fn failure(&self, now: u64, version: &str, why: &str) -> State {
        State { checked_at: now, failed: Some(Failed { at: now, version: version.to_string(), why: why.to_string() }), ..self.clone() }
    }

    /// An update is under way: what an earlier one left is superseded by this one's result.
    pub fn attempt(&self) -> State {
        State { failed: None, ..self.clone() }
    }

    pub fn success(&self, now: u64, installed_before: &str, version: &str) -> State {
        let newer = Version::parse(version).zip(Version::parse(&self.latest)).is_none_or(|(v, l)| v > l);
        State { checked_at: now, latest: if newer { version.to_string() } else { self.latest.clone() }, failed: None, previous: installed_before.to_string(), declined: self.declined.clone(), look_error: String::new() }
    }
}

/// The one `doctor` line about updates: (level, what, fix), or none when all is as it should be.
/// Nothing here asks the network: it is what the supervisor and `ci-pool update` last saw.
/// Only WARN, never FAIL: the installed program runs, and a FAIL would make the `setup` of the
/// next update attempt fail on the record of the one before. In order: a failed update to a version
/// newer than the installed one (until one succeeds or the installed version reaches it), updates
/// that gave up for jobs on three days, a look at the releases that failed, a newer release.
pub fn doctor_verdict(st: &State, installed: &str, latest: Option<&str>, _now: u64) -> Option<(&'static str, String, String)> {
    if let Some(f) = st.failed.as_ref().filter(|f| matches!(plan(installed, &f.version, false), Ok(Plan::Install { .. }))) {
        return Some(("WARN", format!("the last update (to {}) failed and {installed} stays: {}", f.version, f.why), "`ci-pool update` tries again".into()));
    }
    if !st.look_error.is_empty() {
        return Some(("WARN", format!("the look at the releases failed: {}", st.look_error), "check `gh auth login` (a private repository needs it), `[update] repo` in the config, and that the release has ci-pool.exe and ci-pool.exe.sha256; then `ci-pool update --check`".into()));
    }
    let latest = latest?;
    match plan(installed, latest, false) {
        Ok(Plan::Install { .. }) => Some(("WARN", format!("ci-pool {installed} is installed, {latest} is the newest release"), "`ci-pool update` (or set [update] auto = true in the config)".into())),
        _ => None,
    }
}

// ---------------------------------------------------------------- network

fn release_client(cfg: &Config) -> Result<Gh, String> {
    let program = &cfg.host.gh;
    Ok(Gh::for_program(crate::gh::token(program)?, program))
}

/// One GET that follows redirects only to GitHub's release hosts and sends the token (when asked
/// to) to the first address only. At most `cap` bytes are read.
fn fetch(gh: &Gh, url: &str, private: bool, secs: u64, cap: u64) -> Result<Vec<u8>, String> {
    let mut url = url.to_string();
    for hop in 0..=MAX_HOPS {
        url_allowed(&url)?;
        let mut resp = gh.release_asset(&url, token_goes(&url, hop == 0, private), Duration::from_secs(secs))?;
        let status = resp.status().as_u16();
        if (300..400).contains(&status) {
            let loc = resp.headers().get("location").and_then(|v| v.to_str().ok()).ok_or_else(|| format!("GET {url}: redirect without a location"))?;
            url = resolve(&url, loc);
            continue;
        }
        if status != 200 {
            return Err(format!("GET {url}: status {status}"));
        }
        return resp.body_mut().with_config().limit(cap).read_to_vec().map_err(|e| format!("GET {url}: {e} (at most {cap} bytes are read)"));
    }
    Err(format!("GET {url}: more than {MAX_HOPS} redirects"))
}

/// The newest release of `repo`, and whether the repository is private.
fn newest(repo: &str, gh: &Gh) -> Result<(Release, bool), String> {
    let get = |path: &str| -> Result<Value, String> {
        let b = gh.fresh(&format!("/repos/{repo}{path}"))?;
        serde_json::from_slice(b.body()).map_err(|e| e.to_string())
    };
    let rel = pick_assets(&get("/releases/latest")?)?;
    let private = get("")?["private"].as_bool().ok_or("GitHub did not report repository visibility")?;
    Ok((rel, private))
}

fn repo_of(cfg: &Config) -> Result<&str, String> {
    let r = if cfg.update.repo.is_empty() { DEFAULT_REPO } else { &cfg.update.repo };
    if r.is_empty() { Err("this program was not built by a release, so it does not know where releases are: set repo = \"owner/name\" under [update] in the config".into()) } else { Ok(r) }
}

/// Keep the release's checksum separate until the staged file itself has been read back.
fn download(rel: &Release, private: bool, gh: &Gh) -> Result<(Vec<u8>, String), String> {
    let get = |a: &Asset, secs: u64, cap: u64| {
        let (url, with_token) = source(a, private);
        fetch(gh, url, with_token, secs, cap)
    };
    let sum = get(&rel.sum, API_SECS, MAX_SUM_BYTES)?;
    let want = expected_sum(&String::from_utf8_lossy(&sum))?;
    let exe = get(&rel.exe, DOWNLOAD_SECS, MAX_EXE_BYTES)?;
    Ok((exe, want))
}

// ---------------------------------------------------------------- the install

/// What `ci-pool update` was given.
#[derive(Debug, Default)]
pub struct Opts {
    /// The config of the install (`Conf::path`: named, or the one beside the program; `update` changes
    /// the install it names and never takes the registered service's on its own).
    pub path: String,
    pub check: bool,
    pub rollback: bool,
    pub allow_downgrade: bool,
    /// Follow the trial until the service has judged it, and exit by what it decided.
    pub wait: bool,
    pub wait_secs: u64,
    /// End the jobs that are still running after the wait (they are run again). Only a person says so.
    pub stop_jobs: bool,
    /// Started by the supervisor: never ends a job, never installs without a verified attestation,
    /// and leaves quietly when another update runs.
    pub auto: bool,
    /// Print the launcher protocol this program speaks and nothing else (`update` asks it of a staged program).
    pub launcher_protocol: bool,
}

/// Whether a service is registered (`setup` has the same query).
fn registered(task: Result<Option<String>, String>) -> Result<bool, String> {
    task.map(|xml| xml.is_some())
}

fn say(m: &str) {
    println!("{m}");
}

/// Changes what `update.json` holds and saves it.
fn upd(cfg: &Config, f: impl FnOnce(State) -> State) -> Result<(), String> {
    f(State::read(&cfg.state_dir)?).save(&cfg.state_dir)
}

#[cfg(not(test))]
pub fn run(o: &Opts) -> i32 {
    let res = run_inner(o);
    if let Err(e) = &res {
        eprintln!("update: {e}");
    }
    if !o.launcher_protocol {
        let ran = std::env::current_exe().ok();
        for l in ending::closing_lines(&res, ending::installed_in(&o.path).as_ref(), ran.as_deref()) {
            say(&l);
        }
    }
    i32::from(res.is_err())
}

/// A test build has no real machine to run an update on.
#[cfg(test)]
pub fn run(_: &Opts) -> i32 {
    panic!("tests do not run an update on a real install")
}

/// The version that runs: what `current.json` names, or the program beside the launcher.
fn installed_version(home: &Path, cur: &layout::Current) -> Result<String, String> {
    match layout::version_of(cur.running()) {
        Some(v) => Ok(v.to_string()),
        None => proc::exe_version(&layout::program(home, layout::HOME)).ok_or_else(|| format!("{} is not an installed ci-pool (it does not answer --version)", layout::program(home, layout::HOME).display())),
    }
}

#[cfg(not(test))]
fn run_inner(o: &Opts) -> Result<(), String> {
    if o.launcher_protocol {
        println!("{}", layout::LAUNCHER_PROTOCOL);
        return Ok(());
    }
    let path = o.path.clone();
    let cfg = crate::settings::load_cfg(&path)?;
    let home: PathBuf = Path::new(&path).parent().map(Path::to_path_buf).unwrap_or_else(|| PathBuf::from("."));
    let _lock = if o.check {
        None
    } else {
        match proc::try_update_lock(&cfg.marker_path("update.lock")) {
            Ok(l) => Some(l),
            Err(proc::LockError::Busy(e)) if o.auto => {
                say(&e);
                return Ok(());
            }
            Err(e) => return Err(e.to_string()),
        }
    };
    let cur = match layout::Current::load(&home) {
        layout::Loaded::Ok(c) => c,
        layout::Loaded::Missing => layout::Current::default(),
        layout::Loaded::Unreadable(e) => return Err(format!("current.json: {e}")),
    };
    let installed = installed_version(&home, &cur)?;
    if let Some(trial) = flow::trial_first(&cur, o.wait) {
        return match trial {
            flow::TrialFirst::Follow(f) => conclude(o, &home, flow::Handed::Trying(f), &installed),
            flow::TrialFirst::Refuse(m) => Err(m),
        };
    }
    let registered = !o.check && registered(crate::setup::registered_xml())?;
    let fopts = flow::Opts { stop_jobs: o.stop_jobs, wait_secs: o.wait_secs };

    if o.rollback {
        let mut env = realenv::RealEnv::new(&home, &cfg, &path, registered, None);
        let (handed, from) = flow::rollback(&mut env, &fopts)?;
        // What was rolled back from is not installed again by `auto` (a newer release is).
        upd(&cfg, |s| s.rolled_back_from(&installed))?;
        return conclude(o, &home, handed, &from);
    }

    let repo = repo_of(&cfg)?.to_string();
    let gh = release_client(&cfg)?;
    let mut env = realenv::RealEnv::new(&home, &cfg, &path, registered, Some((&gh, &repo)));
    let mut src = source::RealSource { o, cfg: &cfg, cur: &cur, installed: installed.clone(), repo: &repo, gh: &gh, rel: None };
    match flow::update(&mut env, &mut src, o.wait, &fopts) {
        Ok(flow::Done::Nothing) => Ok(()),
        Ok(flow::Done::Handed(handed)) => conclude(o, &home, handed, &installed),
        Err(flow::FlowErr::Bad(e)) => {
            if let Some((rel, _)) = &src.rel {
                upd(&cfg, |s| s.failure(now(), &rel.version, &e)).map_err(|write| format!("{e}; {write}"))?;
            }
            Err(e)
        }
        Err(e @ flow::FlowErr::Other(_)) => Err(e.to_string()),
    }
}

/// What the person is told once the program is handed over, and `--wait`.
#[cfg(not(test))]
fn conclude(o: &Opts, home: &Path, handed: flow::Handed, from: &str) -> Result<(), String> {
    match handed {
        flow::Handed::Direct(f) => {
            say(&format!("{from} -> {f}; the previous program is kept (`ci-pool update --rollback`)"));
            Ok(())
        }
        flow::Handed::Waiting(f) => {
            say(&format!("{from} -> {f} is written as the version to try; nothing runs to take it yet: start the service (`schtasks /Run /TN ci-pool`) and it is tried"));
            Ok(())
        }
        flow::Handed::Trying(f) if !o.wait => {
            say(&format!("{from} -> {f}: the service tries it and goes back to {from} if it does not come up; `ci-pool update --wait` follows it, `ci-pool doctor` says how it went"));
            Ok(())
        }
        flow::Handed::Trying(f) => {
            say(&format!("waiting for the service to judge {f} (up to {} s)", o.wait_secs));
            let state_dir = match layout::Current::load(home) {
                layout::Loaded::Ok(c) if !c.state_dir.is_empty() => c.state_dir,
                _ => format!("{}/state", home.to_string_lossy().replace('\\', "/")),
            };
            let mut said = String::new();
            for _ in 0..o.wait_secs / 2 {
                if let Some((v, jobs)) = handover(&state_dir) {
                    let t = layout::handover_text(&v, jobs);
                    if t != said {
                        say(&t);
                        said = t;
                    }
                }
                if let layout::Loaded::Ok(c) = layout::Current::load(home) {
                    if let Some(v) = flow::wait_verdict(&c, &f) {
                        return v.map(|m| say(&m));
                    }
                }
                std::thread::sleep(Duration::from_secs(2));
            }
            Err(format!("{f} was not judged within {} s: it is still being tried (`ci-pool doctor`)", o.wait_secs))
        }
    }
}

/// What the update keeps, for `ci-pool clean`: (path, KB, leftover). The programs the install uses
/// are listed and are not leftovers; what the supervisor's upkeep would remove is, and so are the
/// files an earlier scheme left beside the program (nothing reads them).
pub fn kept(cfg: &Config, apply: bool) -> Result<Vec<(String, u64, bool)>, String> {
    let home = crate::config::home_dir(&std::env::current_exe().map_err(|e| e.to_string())?).ok_or("cannot locate the installation")?;
    kept_in(&home, &cfg.state_dir, apply)
}

fn kept_in(home: &Path, state_dir: &str, apply: bool) -> Result<Vec<(String, u64, bool)>, String> {
    let _lock = apply.then(|| proc::take_lock(&format!("{state_dir}/update.lock"))).transpose()?;
    let mut found: Vec<(PathBuf, bool)> = ["ci-pool.exe.prev", "ci-pool.exe.prev2", "ci-pool.exe.new", "ci-pool.exe.old", "ci-pool.exe.failed", "ci-pool.update.json", "ci-pool.update.json.bad"].iter().map(|n| (home.join(n), true)).collect();
    let disposable = layout::program(home, layout::HOME).is_file() && !proc::launcher_alive(state_dir);
    found.push((home.join("ci-pool.exe.launcher-next"), disposable));
    for entry in std::fs::read_dir(home).map_err(|e| format!("{}: {e}", home.display()))? {
        let e = entry.map_err(|e| e.to_string())?;
        if e.file_name().to_string_lossy().starts_with("ci-pool.exe.launcher-p") { found.push((e.path(), disposable)); }
    }
    if let layout::Loaded::Ok(cur) = layout::Current::load(&home) {
        let names = version_entries(&home);
        let gone = layout::removable(&cur, &names, &|p| crate::winsys::pid_alive(p));
        found.extend(names.iter().map(|n| (home.join(layout::VERSIONS).join(n), gone.contains(n))));
    }
    for e in std::fs::read_dir(Path::new(state_dir).join("update")).into_iter().flatten().flatten() {
        found.push((e.path(), true));
    }
    found
        .into_iter()
        .filter(|(p, _)| p.exists())
        .map(|(p, leftover)| {
            let kb = std::fs::metadata(if p.is_dir() { p.join("ci-pool.exe") } else { p.clone() }).map(|m| m.len()).unwrap_or(0).div_ceil(1024);
            if leftover && apply {
                if p.is_dir() { std::fs::remove_dir_all(&p) } else { std::fs::remove_file(&p) }.map_err(|e| format!("remove {}: {e}", p.display()))?;
            }
            Ok((p.to_string_lossy().replace('\\', "/"), kb, leftover))
        })
        .collect()
}

fn version_entries(home: &Path) -> Vec<String> {
    std::fs::read_dir(home.join(layout::VERSIONS)).into_iter().flatten().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect()
}

/// For the supervisor: what a version that was started as a trial (`CI_POOL_TRIAL`) says to the jobs
/// that wait, `None` when jobs are admitted. Report an overdue trial once.
#[cfg(not(test))]
pub fn trial_hold() -> (Option<String>, Option<String>) {
    static STARTED: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    static SAID: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    let folder = std::env::var(proc::TRIAL_ENV).unwrap_or_default();
    let home = std::env::current_exe().ok().and_then(|p| crate::config::home_dir(&p)).unwrap_or_default();
    trial_hold_in(&home, &folder, STARTED.get_or_init(std::time::Instant::now).elapsed().as_secs(), &SAID)
}

/// A test build is never a trial, unless the test says so for its own thread (`set_trial_for_test`):
/// the same function `Pool::new` wires in, so a test can tell that the wiring is there.
#[cfg(test)]
pub fn trial_hold() -> (Option<String>, Option<String>) {
    TRIAL_FOR_TEST.with(|t| t.borrow().clone())
}

#[cfg(test)]
thread_local! {
    static TRIAL_FOR_TEST: std::cell::RefCell<(Option<String>, Option<String>)> = const { std::cell::RefCell::new((None, None)) };
}

#[cfg(test)]
pub fn set_trial_for_test(hold: Option<&str>) {
    TRIAL_FOR_TEST.with(|t| *t.borrow_mut() = (hold.map(str::to_string), None));
}

/// `trial_hold` for a home, a trial folder and the seconds since the trial started: the file is read
/// on every call, so the pass after `current.json` names the folder admits jobs.
pub fn trial_hold_in(home: &Path, folder: &str, elapsed: u64, said: &std::sync::atomic::AtomicBool) -> (Option<String>, Option<String>) {
    match layout::trial_hold(folder, &layout::Current::load(home), elapsed) {
        layout::Hold::No => (None, None),
        layout::Hold::Hold(m) => (Some(m), None),
        layout::Hold::Overdue(m) => {
            let warning = (!said.swap(true, std::sync::atomic::Ordering::Relaxed)).then(|| m.clone());
            (Some(m), warning)
        }
    }
}

/// The supervisor's upkeep, about once an hour: the version folders nothing needs are removed
/// (`layout::removable`). Only when `current.json` reads, so a damaged one removes nothing.
pub fn sweep_hourly(home: &Path, state_dir: &str) -> Result<(), String> {
    static LAST: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let t = now();
    if t.saturating_sub(LAST.load(std::sync::atomic::Ordering::Relaxed)) < 3600 {
        return Ok(());
    }
    LAST.store(t, std::sync::atomic::Ordering::Relaxed);
    let _lock = proc::take_lock(&format!("{state_dir}/update.lock"))?;
    if let layout::Loaded::Ok(cur) = layout::Current::load(home) {
        for n in layout::removable(&cur, &version_entries(home), &|p| crate::winsys::pid_alive(p)) {
            let path = home.join(layout::VERSIONS).join(n);
            std::fs::remove_dir_all(&path).map_err(|e| format!("remove {}: {e}", path.display()))?;
        }
    }
    Ok(())
}

// ---------------------------------------------------------------- the supervisor and doctor

/// The supervisor's daily step (when `[update] auto` is on and no job runs): look at the releases
/// and, for a newer one, start `ci-pool update --auto` as a program of its own that outlives this
/// supervisor (the update asks the supervisor to leave). Returns what to log, empty for nothing.
pub fn auto_step(cfg: &Config, config_path: &str) -> Result<String, String> {
    use std::os::windows::process::CommandExt;
    let st = State::read(&cfg.state_dir)?;
    if !due(st.checked_at, now(), CHECK_EVERY_SECS) {
        return Ok(String::new());
    }
    let lookup = repo_of(cfg).and_then(|r| newest(r, &release_client(cfg)?));
    let lock = proc::take_lock(&cfg.marker_path("update.lock"))?;
    let st = State::read(&cfg.state_dir)?;
    let (rel, _) = match lookup {
        Ok(x) => x,
        Err(e) => {
            st.look_failed(&e).save(&cfg.state_dir).map_err(|write| format!("{e}; {write}"))?;
            return Err(e);
        }
    };
    let st = st.checked(now(), &rel.version);
    st.save(&cfg.state_dir)?;
    drop(lock);
    let installed = env!("CARGO_PKG_VERSION");
    let cur = match layout::Current::load(&std::env::current_exe().ok().and_then(|p| crate::config::home_dir(&p)).unwrap_or_default()) {
        layout::Loaded::Ok(c) => c,
        layout::Loaded::Missing => layout::Current::default(),
        layout::Loaded::Unreadable(e) => return Err(format!("current.json: {e}")),
    };
    if !should_auto_install(&st, &cur, installed, &rel.version, now()) {
        return Ok(format!("update: {installed} is installed, newest release {}: nothing to do", rel.version));
    }
    let me = std::env::current_exe().map_err(|e| e.to_string())?;
    let log = Path::new(&cfg.state_dir).join("update.log");
    let start = |flags: u32| {
        let f = std::fs::File::create(&log).map_err(|e| e.to_string())?;
        crate::prog::other(&me).args(["update", "--auto", "--config", config_path]).stdout(f.try_clone().map_err(|e| e.to_string())?).stderr(f).creation_flags(flags).spawn().map(|_| ()).map_err(|e| e.to_string())
    };
    // DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP | CREATE_BREAKAWAY_FROM_JOB; the last may be refused
    // where the supervisor's job does not allow it, then the update starts without it.
    start(0x0000_0008 | 0x0000_0200 | 0x0100_0000).or_else(|_| start(0x0000_0008 | 0x0000_0200)).map_err(|e| format!("start ci-pool update: {e}"))?;
    Ok(format!("update: {installed} is installed, {} is the newest release: ci-pool update started (its output: {})", rel.version, log.display()))
}

/// The warning about a supervisor with no launcher above it. Whenever the home has a program (every
/// program carries the launcher) such a service is plain, with or without `versions\\`; the fix names
/// the exact command, true from any folder.
pub fn plain_line(supervisor: bool, launcher: bool, home_has_program: bool, home: &Path) -> Option<(&'static str, String, String)> {
    if !(supervisor && !launcher && home_has_program) {
        return None;
    }
    let config = format!("{}/ci-pool.toml", home.to_string_lossy().replace('\\', "/"));
    Some(("WARN", "a supervisor runs with no launcher above it (a program from before the launcher, or started by hand): `ci-pool update` hands nothing over".into(), format!("run `ci-pool setup --config \"{config}\"` (from this folder or any other)")))
}

/// What the launcher says it waits for while the old supervisor drains: (version, jobs). Read from the
/// launcher's one file, and only while its lock is held.
pub fn handover(state_dir: &str) -> Option<(String, u32)> {
    let h = proc::launcher_view(state_dir)?.handover?;
    Some((layout::version_of(&h.to).unwrap_or(&h.to).to_string(), h.jobs))
}

/// Why the supervisor cannot start, if the live launcher says it cannot (the same file and rule).
pub fn blocked(state_dir: &str) -> Option<String> {
    let b = proc::launcher_view(state_dir)?.blocked?;
    Some(format!("{} (since {}, {} tries)", b.reason, crate::util::fmt_iso(b.since), b.tries))
}

/// A version that was tried and not judged `MAX_NOT_JUDGED` times is failed for `auto` for good: said,
/// with the reason of the last try.
pub fn given_up_lines(c: &layout::Current, last_reason: &str) -> Vec<(&'static str, String, String)> {
    c.not_judged
        .iter()
        .filter(|(f, n)| **n >= layout::MAX_NOT_JUDGED && c.failed.contains(f))
        .map(|(f, n)| ("WARN", format!("{} was tried {n} times and never judged: `auto` does not try it again (last reason: {})", layout::version_of(f).unwrap_or(f), if last_reason.is_empty() { "see ci-pool.log" } else { last_reason }), "find why it does not come up (`ci-pool.log`, the launcher's lines); `ci-pool update` still installs it by hand".to_string()))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn v(s: &str) -> Version {
        Version::parse(s).unwrap()
    }

    fn release(extra: Value) -> Value {
        let mut r = json!({"tag_name": "v0.2.0", "draft": false, "prerelease": false, "assets": [
            {"name": "ci-pool.exe", "size": 9000000, "browser_download_url": "https://github.com/o/r/releases/download/v0.2.0/ci-pool.exe", "url": "https://api.github.com/repos/o/r/releases/assets/1"},
            {"name": "ci-pool.exe.sha256", "size": 90, "browser_download_url": "https://github.com/o/r/releases/download/v0.2.0/ci-pool.exe.sha256", "url": "https://api.github.com/repos/o/r/releases/assets/2"},
            {"name": "ci-pool.cdx.json", "size": 5, "browser_download_url": "x", "url": "y"}]});
        for (k, val) in extra.as_object().unwrap() {
            r[k] = val.clone();
        }
        r
    }

    #[test]
    fn versions_compare_as_numbers_and_a_pre_release_is_older() {
        assert!(v("0.10.0") > v("0.9.9"));
        assert!(v("v1.0.0") > v("0.99.99"));
        assert!(v("1.0.0") > v("1.0.0-rc.1"));
        assert!(v("1.0.0-rc.10") > v("1.0.0-rc.2"));
        assert!(v("1.0.0-rc.1") > v("1.0.0-beta"));
        assert_eq!(v("1.2.3+build5"), v("1.2.3"));
        assert!(v("1.0.0-18446744073709551616") < v("1.0.0-alpha"));
        for bad in ["vv1.2.3", "1.02.3", "1.2.3-01", "1.2.3+", "1.2.3+a/b"] { assert!(Version::parse(bad).is_none()); }
        for bad in ["", "1.2", "1.2.3.4", "a.b.c", "1.2.x", "1.2.3-", "-1.2.3", "1..3"] {
            assert!(Version::parse(bad).is_none(), "{bad}");
        }
    }

    #[test]
    fn a_release_is_installed_when_newer_and_an_older_one_only_when_allowed() {
        assert_eq!(plan("0.1.0", "0.2.0", false), Ok(Plan::Install { downgrade: false }));
        assert_eq!(plan("0.2.0", "0.2.0", false), Ok(Plan::UpToDate));
        assert!(plan("0.2.0", "0.1.0", false).unwrap_err().contains("--allow-downgrade"));
        assert_eq!(plan("0.2.0", "0.1.0", true), Ok(Plan::Install { downgrade: true }));
        assert!(plan("0.2.0", "latest", true).is_err() && plan("dev", "0.2.0", true).is_err());
    }

    #[test]
    fn the_program_and_its_checksum_are_taken_by_exact_name() {
        let r = pick_assets(&release(json!({}))).unwrap();
        assert_eq!((r.tag.as_str(), r.version.as_str(), r.exe.size, r.sum.size), ("v0.2.0", "0.2.0", 9_000_000, 90));
        assert!(r.exe.public_url.ends_with("/ci-pool.exe") && r.sum.api_url.ends_with("/assets/2"));
        // No checksum file: refused, and the message says why.
        let mut no_sum = release(json!({}));
        no_sum["assets"].as_array_mut().unwrap().remove(1);
        assert!(pick_assets(&no_sum).unwrap_err().contains("without a checksum"));
        let mut no_exe = release(json!({}));
        no_exe["assets"].as_array_mut().unwrap().remove(0);
        assert!(pick_assets(&no_exe).unwrap_err().contains("no ci-pool.exe"));
        // A file with a similar name is not the file.
        let mut other = release(json!({}));
        other["assets"][0]["name"] = json!("ci-pool.exe.zip");
        assert!(pick_assets(&other).is_err());
        assert!(pick_assets(&release(json!({"draft": true}))).is_err());
        assert!(pick_assets(&release(json!({"prerelease": true}))).is_err());
        assert!(pick_assets(&release(json!({"tag_name": "nightly"}))).is_err());
        let mut big = release(json!({}));
        big["assets"][0]["size"] = json!(MAX_EXE_BYTES + 1);
        assert!(pick_assets(&big).unwrap_err().contains("outside"));
        let mut empty = release(json!({}));
        empty["assets"][1]["size"] = json!(0);
        assert!(pick_assets(&empty).is_err());
    }

    #[test]
    fn the_token_goes_to_the_api_only_and_only_for_a_private_repository() {
        let a = Asset { size: 1, public_url: "https://github.com/o/r/x".into(), api_url: "https://api.github.com/repos/o/r/releases/assets/1".into() };
        assert_eq!(source(&a, false), ("https://github.com/o/r/x", false));
        assert_eq!(source(&a, true), ("https://api.github.com/repos/o/r/releases/assets/1", true));
        assert!(token_goes(&a.api_url, true, true));
        assert!(!token_goes(&a.api_url, true, false));
        assert!(!token_goes(&a.api_url, false, true), "not after a redirect");
        assert!(!token_goes("https://objects.githubusercontent.com/x", true, true), "not to a download host");
    }

    #[test]
    fn only_github_release_hosts_over_https_are_followed() {
        for ok in ["https://github.com/o/r/releases/download/v1/ci-pool.exe", "https://objects.githubusercontent.com/a?b=c", "https://release-assets.githubusercontent.com/x", "https://API.github.com/x"] {
            assert!(url_allowed(ok).is_ok(), "{ok}");
        }
        for bad in ["http://github.com/x", "https://evil.example/x", "https://github.com.evil.example/x", "https://github.com@evil.example/x", "https://github.com:8443/x", "https://evilgithub.com/x", "ftp://github.com/x", "https://githubusercontent.com/x", "https://github.com.evil.example"] {
            assert!(url_allowed(bad).is_err(), "{bad}");
        }
        assert_eq!(resolve("https://github.com/a/b", "/c/d"), "https://github.com/c/d");
        assert_eq!(resolve("https://github.com", "/c"), "https://github.com/c");
        assert_eq!(resolve("https://github.com/a", "https://objects.githubusercontent.com/z"), "https://objects.githubusercontent.com/z");
        // A relative path that is no path is not followed anywhere.
        assert!(url_allowed(&resolve("https://github.com/a", "evil.example/x")).is_err());
    }

    #[test]
    fn the_checksum_file_is_read_and_compared() {
        let d = "a".repeat(64);
        assert_eq!(expected_sum(&format!("{d}  ci-pool.exe\n")), Ok(d.clone()));
        assert_eq!(expected_sum(&format!("{}\n", d.to_uppercase())), Ok(d.clone()));
        assert_eq!(expected_sum(&format!("{d} *ci-pool.exe")), Ok(d.clone()));
        assert!(expected_sum(&format!("{d}  other.exe")).unwrap_err().contains("other.exe"));
        for bad in ["", "\n\n", "xyz", &"a".repeat(63), &"g".repeat(64)] {
            assert!(expected_sum(bad).is_err(), "{bad}");
        }
        assert!(verify(&d, &d.to_uppercase()).is_ok());
        assert!(verify(&d, &"b".repeat(64)).unwrap_err().contains("not installed"));
        // The digest of the bytes is what is compared.
        assert_eq!(crate::sha::sha256_hex(b"abc"), "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
    }

    #[test]
    fn it_is_time_to_look_once_a_day() {
        assert!(due(0, 1_000_000, CHECK_EVERY_SECS), "never looked");
        assert!(!due(1_000_000, 1_000_000 + CHECK_EVERY_SECS - 1, CHECK_EVERY_SECS));
        assert!(due(1_000_000, 1_000_000 + CHECK_EVERY_SECS, CHECK_EVERY_SECS));
        assert!(due(10_000_000, 1_000_000, CHECK_EVERY_SECS), "a clock set back far");
        assert!(!due(1_000_100, 1_000_000, CHECK_EVERY_SECS), "a clock off by minutes");
    }

    #[test]
    fn a_release_that_failed_is_not_tried_again_by_itself() {
        let ok = State::default();
        assert!(should_auto_install(&ok, &layout::Current::default(), "0.1.0", "0.2.0", 0));
        assert!(!should_auto_install(&ok, &layout::Current::default(), "0.2.0", "0.2.0", 0));
        assert!(!should_auto_install(&ok, &layout::Current::default(), "0.3.0", "0.2.0", 0), "never an older one by itself");
        // `update.json` keeps what was last attempted, for display; it gates nothing.
        let shown = ok.failure(5, "0.2.0", "x");
        assert!(should_auto_install(&shown, &layout::Current::default(), "0.1.0", "0.2.0", 0));
        // `current.json`'s record does.
        let rec = layout::Current { current: "0.1.0-aaaaaaaa".into(), trying: "0.2.0-bbbbbbbb".into(), ..Default::default() }.reject();
        assert!(!should_auto_install(&shown, &rec, "0.1.0", "0.2.0", 0));
        assert!(should_auto_install(&shown, &rec, "0.1.0", "0.2.1", 0), "the next release is tried");
    }

    #[test]
    fn doctor_warns_of_a_failed_update_and_a_later_try_clears_it() {
        let now = 100 * 86400;
        let st = State::default();
        assert_eq!(doctor_verdict(&st, "0.2.0", Some("0.2.0"), now), None);
        assert_eq!(doctor_verdict(&st, "0.2.0", None, now), None);
        assert_eq!(doctor_verdict(&st, "0.3.0", Some("0.2.0"), now), None, "newer than the newest release is not a warning");
        let (level, what, fix) = doctor_verdict(&st, "0.1.0", Some("0.2.0"), now).unwrap();
        assert!(level == "WARN" && what.contains("0.2.0") && fix.contains("ci-pool update"));
        // fail -> the next attempt starts: setup's doctor must not see the old failure.
        let bad = st.failure(9, "0.2.0", "sha256 differs");
        let (level, what, _) = doctor_verdict(&bad, "0.1.0", Some("0.2.0"), now).unwrap();
        assert!(level == "WARN" && what.contains("sha256 differs"), "a failed update is said, but never as a FAIL");
        let during = bad.attempt();
        assert!(during.failed.is_none() && during.checked_at == bad.checked_at);
        // fail -> retry succeeds -> doctor says nothing.
        let ok = during.success(10, "0.1.0", "0.2.0");
        assert_eq!((doctor_verdict(&ok, "0.2.0", Some("0.2.0"), now), ok.previous.as_str()), (None, "0.1.0"));
        // fail -> rollback: the old install runs; what happened is a WARN, which stops once the
        // installed version reaches the failed one by any means.
        let rolled = during.failure(11, "0.2.0", "the old program is back");
        assert_eq!(doctor_verdict(&rolled, "0.1.0", None, now).unwrap().0, "WARN");
        assert_eq!(doctor_verdict(&rolled, "0.2.0", Some("0.2.0"), now), None);
    }

    #[test]
    fn doctor_says_what_the_look_and_the_supervisor_found() {
        let now = 100 * 86400;
        // A look that failed is a WARN with its reason and its fix, not silence.
        let e = State::default().look_failed("GET https://api.github.com/repos/x/y/releases/latest: status 404");
        let (level, what, fix) = doctor_verdict(&e, "0.1.0", None, now).unwrap();
        assert!(level == "WARN" && what.contains("404") && fix.contains("gh auth login"));
        assert_eq!(doctor_verdict(&e.checked(now, "0.1.0"), "0.1.0", Some("0.1.0"), now), None, "a look that works clears it");
    }

    #[test]
    fn a_version_a_person_rolled_back_from_is_not_installed_by_itself() {
        let st = State::default().rolled_back_from("0.2.0");
        assert!(!should_auto_install(&st, &layout::Current::default(), "0.1.0", "0.2.0", 0), "the rolled-back version stays declined");
        assert!(should_auto_install(&st, &layout::Current::default(), "0.1.0", "0.2.1", 0), "a newer one is installed");
        assert!(should_auto_install(&State::default(), &layout::Current::default(), "0.1.0", "0.2.0", 0));
        // A person's update clears it (done in run_inner by writing an empty `declined`).
        assert!(should_auto_install(&State { declined: String::new(), ..st }, &layout::Current::default(), "0.1.0", "0.2.0", 0));
    }

    #[test]
    fn the_state_survives_a_round_trip_and_a_missing_file_is_empty() {
        let dir = std::env::temp_dir().join(format!("ci-pool-update-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let d = dir.to_str().unwrap();
        assert_eq!(State::read(d).unwrap(), State::default());
        let s = State::default().checked(77, "0.2.0").failure(88, "0.2.0", "why");
        s.save(d).unwrap();
        assert_eq!(State::read(d).unwrap(), s);
        std::fs::write(dir.join("update.json"), "not json").unwrap();
        assert!(State::read(d).unwrap_err().contains("update.json"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_lock_and_markers_are_where_the_config_puts_the_state_directory() {
        use std::os::windows::fs::OpenOptionsExt;
        let dir = std::env::temp_dir().join(format!("ci-pool-update-statedir-{}", std::process::id()));
        let elsewhere = dir.join("elsewhere-state");
        std::fs::create_dir_all(&elsewhere).unwrap();
        // A config whose state directory is not under the folder the config file is in.
        let mut cfg = crate::config::parse(crate::config::SAMPLE).unwrap();
        cfg.state_dir = elsewhere.to_str().unwrap().replace('\\', "/");
        assert!(cfg.lock_path().ends_with("elsewhere-state/ci-pool.lock") && cfg.marker_path("drain").ends_with("elsewhere-state/drain"));
        assert!(!proc::supervisor_running(&cfg), "no lock yet");
        let held = std::fs::OpenOptions::new().write(true).create(true).share_mode(0).open(cfg.lock_path()).unwrap();
        assert!(proc::supervisor_running(&cfg), "a supervisor holding the lock there is seen");
        drop(held);
        assert!(!proc::supervisor_running(&cfg));
        let _ = std::fs::remove_dir_all(&dir);
    }

    pub(super) fn tree(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("ci-pool-update-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn put_version(home: &Path, name: &str) {
        let d = home.join("versions").join(name);
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("ci-pool.exe"), vec![0u8; 2048]).unwrap();
    }

    #[test]
    fn an_invalid_selection_cannot_replace_a_readable_current_or_its_backup() {
        let home = tree("invalid-selection");
        let current = layout::Current { current: "0.1.0-aaaaaaaa".into(), ..Default::default() };
        current.save(&home).unwrap();
        let invalid = layout::Current { trying: "../escape".into(), ..current.clone() };
        assert!(invalid.save(&home).is_err());
        assert_eq!(layout::Current::load(&home), layout::Loaded::Ok(current));
        std::fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn a_timeout_budget_survives_each_retry_on_disk() {
        let home = tree("retry-budget");
        let b = "0.2.0-bbbbbbbb";
        let mut cur = layout::Current { current: "0.1.0-aaaaaaaa".into(), ..Default::default() };
        for day in 1..=3 {
            let now = day * layout::RETRY_TIMED_OUT_SECS;
            assert!(cur.auto_may_try("0.2.0", now));
            cur.begin_trial(b, now, 1).unwrap().save(&home).unwrap();
            let layout::Loaded::Ok(trial) = layout::Current::load(&home) else { panic!() };
            cur = trial.reject_timed_out(now);
            cur.save(&home).unwrap();
            assert_eq!(u64::from(cur.not_judged[b]), day);
        }
        assert!(!cur.auto_may_try("0.2.0", u64::MAX));
        assert_eq!(given_up_lines(&cur, "timeout")[0].0, "WARN");
        std::fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn promoting_a_rollback_preserves_the_decline_for_the_next_daily_check() {
        let home = tree("decline");
        let dir = home.to_str().unwrap();
        State::default().rolled_back_from("0.2.0").save(dir).unwrap();
        State::read(dir).unwrap().success(100, "", "0.1.0").save(dir).unwrap();
        let ask = |v| should_auto_install(&State::read(dir).unwrap(), &layout::Current::default(), "0.1.0", v, 90000);
        assert!(!ask("0.2.0") && ask("0.3.0"));
        std::fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn a_service_query_error_cannot_authorize_direct_install() {
        use crate::prog::{Prog, fake};
        let _answer = fake::always(Prog::Schtasks, fake::Answer::fail(1, "access denied"));
        assert!(registered(crate::setup::query_task_xml().map(Some)).unwrap_err().contains("access denied"));
        assert!(registered(Err("timed out".into())).is_err());
        assert_eq!(registered(Ok(None)), Ok(false));
    }

    #[test]
    fn clean_preserves_both_recovery_files_when_the_home_image_is_missing() {
        let home = tree("lost-image");
        for n in ["ci-pool.exe.launcher-next", "ci-pool.exe.launcher-p1"] {
            crate::util::write_atomic(home.join(n), b"program").unwrap();
        }
        kept_in(&home, home.to_str().unwrap(), true).unwrap();
        for n in ["ci-pool.exe.launcher-next", "ci-pool.exe.launcher-p1"] {
            assert_eq!(std::fs::read(home.join(n)).unwrap(), b"program");
        }
        std::fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn cleanup_cannot_remove_a_downgrade_between_placement_and_selection() {
        use std::os::windows::fs::OpenOptionsExt;
        let home = tree("clean-locked");
        let (a, b, c) = ("0.1.0-aaaaaaaa", "0.2.0-bbbbbbbb", "0.3.0-cccccccc");
        for name in [a,b,c] { put_version(&home, name); }
        let sd = home.to_str().unwrap();
        layout::Current { state_dir: sd.into(), current: c.into(), ..Default::default() }.save(&home).unwrap();
        let lock = proc::take_lock(&format!("{sd}/update.lock")).unwrap();
        assert!(kept_in(&home, sd, true).unwrap_err().contains("another ci-pool update"));
        assert!(layout::program(&home, a).exists());
        assert!(sweep_hourly(&home, sd).unwrap_err().contains("another ci-pool update"));
        assert!(layout::program(&home, a).exists());
        drop(lock);
        let held = std::fs::OpenOptions::new().read(true).share_mode(1).open(layout::program(&home, a)).unwrap();
        assert!(kept_in(&home, sd, true).unwrap_err().contains(a));
        drop(held);
        std::fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn even_a_suspended_launcher_cannot_make_a_trial_admit_jobs() {
        let home = tree("suspended-admission");
        let said = std::sync::atomic::AtomicBool::new(false);
        let b = "0.2.0-bbbbbbbb";
        layout::Current { current: "0.1.0-aaaaaaaa".into(), trying: b.into(), ..Default::default() }.save(&home).unwrap();
        for elapsed in [900, 901, 7200] {
            let (hold, _) = trial_hold_in(&home, b, elapsed, &said);
            assert!(crate::supervisor::admission_with_trial(false, String::new(), hold).0);
        }
        std::fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn clean_lists_what_the_install_uses_and_removes_only_what_it_does_not() {
        let home = tree("clean");
        let state = home.join("state");
        std::fs::create_dir_all(&state).unwrap();
        let (a, b, c, d, e) = ("0.1.0-aaaaaaaa", "0.2.0-bbbbbbbb", "0.3.0-cccccccc", "0.0.9-99999999", "0.0.8-88888888");
        for n in [a, b, c, d, e] {
            put_version(&home, n);
        }
        std::fs::create_dir_all(home.join("versions").join(".staging-1")).unwrap();
        layout::Current { current: b.into(), previous: a.into(), ..Default::default() }.save(&home).unwrap();
        // What an earlier scheme left, and what nothing reads.
        for old in ["ci-pool.exe.prev", "ci-pool.exe.prev2", "ci-pool.update.json"] {
            std::fs::write(home.join(old), "x").unwrap();
        }
        let listed = kept_in(&home, &state.to_string_lossy(), false).unwrap();
        let flag = |n: &str| listed.iter().find(|(p, _, _)| p.ends_with(n)).map(|(_, _, left)| *left);
        assert_eq!((flag(a), flag(b), flag(c)), (Some(false), Some(false), Some(false)), "current, previous and one more are not leftovers");
        assert_eq!((flag(d), flag(e), flag(".staging-1")), (Some(true), Some(true), Some(true)));
        assert_eq!((flag("ci-pool.exe.prev"), flag("ci-pool.exe.prev2"), flag("ci-pool.update.json")), (Some(true), Some(true), Some(true)));
        kept_in(&home, &state.to_string_lossy(), true).unwrap();
        assert!(home.join("versions").join(b).join("ci-pool.exe").is_file() && home.join("versions").join(a).join("ci-pool.exe").is_file());
        assert!(!home.join("versions").join(d).exists() && !home.join("ci-pool.exe.prev").exists());
        // An install whose current.json does not read has nothing removed from versions\.
        std::fs::write(layout::Current::path(&home), "{ broken").unwrap();
        put_version(&home, d);
        kept_in(&home, &state.to_string_lossy(), true).unwrap();
        assert!(home.join("versions").join(d).exists());
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn the_installed_version_is_read_from_current_json_not_from_the_program_that_runs_the_update() {
        // From the home exe or from a version folder alike: nothing here looks at what runs.
        let home = Path::new("D:/nowhere");
        let cur = layout::Current { current: "0.4.1-0123abcd".into(), ..Default::default() };
        assert_eq!(installed_version(home, &cur).unwrap(), "0.4.1");
        let pre = layout::Current { current: "1.0.0-rc.1-0123abcd".into(), ..Default::default() };
        assert_eq!(installed_version(home, &pre).unwrap(), "1.0.0-rc.1");
        // The launcher's own program (an install from before versions) is asked.
        assert!(installed_version(home, &layout::Current::default()).is_err(), "no program there to ask");
    }

    // ------------------------------------------------------------ the rule about program files

    /// The functions that are the launcher replace: the one operation that changes a program file
    /// that exists. Each is here for one reason (`reason_for` is what the guard says about it).
    const THE_LAUNCHER_REPLACE: [(&str, &str); 4] = [
        ("replace_launcher", "keep a hard link to the old launcher and replace its name with one FileRenameInfoEx operation"),
        ("upgrade_launcher", "copies the new launcher beside the old one (launcher-next) for that call"),
        ("restore_backup", "after a failed replace, puts the old launcher back from its backup name so the home is never without ci-pool.exe"),
        ("remove_next", "after a failed replace, removes launcher-next, and only once the old launcher is back"),
    ];
    /// The upkeep that removes version folders `layout::removable` chose (not current, previous or
    /// trying) and what `ci-pool clean` lists.
    const UPKEEP: [&str; 2] = ["sweep_hourly", "kept_in"];

    /// `text` with the inside of comments, strings and char literals blanked (same length, same lines),
    /// so that braces, parentheses and names found in it are code.
    fn blank(text: &str) -> String {
        let b = text.as_bytes();
        let mut out = b.to_vec();
        let (mut i, n) = (0, b.len());
        let wipe = |out: &mut Vec<u8>, from: usize, to: usize| {
            for k in from..to.min(out.len()) {
                if out[k] != b'\n' {
                    out[k] = b' ';
                }
            }
        };
        while i < n {
            if b[i] == b'/' && i + 1 < n && b[i + 1] == b'/' {
                let e = b[i..].iter().position(|c| *c == b'\n').map_or(n, |p| i + p);
                wipe(&mut out, i, e);
                i = e;
            } else if b[i] == b'/' && i + 1 < n && b[i + 1] == b'*' {
                let e = text[i + 2..].find("*/").map_or(n, |p| i + 2 + p + 2);
                wipe(&mut out, i, e);
                i = e;
            } else if b[i] == b'r' && i + 1 < n && (b[i + 1] == b'"' || b[i + 1] == b'#') && (i == 0 || !(b[i - 1].is_ascii_alphanumeric() || b[i - 1] == b'_')) {
                let hashes = b[i + 1..].iter().take_while(|c| **c == b'#').count();
                if b.get(i + 1 + hashes) == Some(&b'"') {
                    let close = format!("\"{}", "#".repeat(hashes));
                    let e = text[i + 2 + hashes..].find(&close).map_or(n, |p| i + 2 + hashes + p + close.len());
                    wipe(&mut out, i + 2 + hashes, e.saturating_sub(close.len()));
                    i = e;
                } else {
                    i += 1;
                }
            } else if b[i] == b'"' {
                let mut e = i + 1;
                while e < n && b[e] != b'"' {
                    e += if b[e] == b'\\' { 2 } else { 1 };
                }
                wipe(&mut out, i + 1, e);
                i = e + 1;
            } else if b[i] == b'\'' {
                // A char literal ('x' or '\n'), not a lifetime.
                let close = if b.get(i + 1) == Some(&b'\\') { b[i + 2..].iter().position(|c| *c == b'\'').map(|p| i + 2 + p) } else if b.get(i + 2) == Some(&b'\'') { Some(i + 2) } else { None };
                match close {
                    Some(c) => {
                        wipe(&mut out, i + 1, c);
                        i = c + 1;
                    }
                    None => i += 1,
                }
            } else {
                i += 1;
            }
        }
        String::from_utf8_lossy(&out).into_owned()
    }

    /// The index of the bracket that closes the one at `open` (in blanked text).
    fn close_of(code: &str, open: usize) -> usize {
        let (mut depth, b) = (0i32, code.as_bytes());
        for (k, c) in b.iter().enumerate().skip(open) {
            match c {
                b'(' | b'{' | b'[' => depth += 1,
                b')' | b'}' | b']' => {
                    depth -= 1;
                    if depth == 0 {
                        return k;
                    }
                }
                _ => {}
            }
        }
        code.len()
    }

    /// The byte ranges of `#[cfg(test)]` items (a module, a function, a use), attribute included.
    fn test_ranges(code: &str) -> Vec<(usize, usize)> {
        let mut out = Vec::new();
        let mut at = 0;
        while let Some(p) = code[at..].find("#[cfg(test)]") {
            let start = at + p;
            let after = start + "#[cfg(test)]".len();
            let stop = code[after..].find(|c| c == '{' || c == ';').map_or(code.len(), |q| after + q);
            let end = if code.as_bytes().get(stop) == Some(&b'{') { close_of(code, stop) + 1 } else { stop + 1 };
            out.push((start, end.min(code.len())));
            at = end.min(code.len());
        }
        out
    }

    /// (name, start, end) of every `fn` of the blanked code.
    fn functions(code: &str) -> Vec<(String, usize, usize)> {
        let mut out = Vec::new();
        let mut at = 0;
        while let Some(p) = code[at..].find("fn ") {
            let i = at + p;
            at = i + 3;
            if i > 0 && (code.as_bytes()[i - 1].is_ascii_alphanumeric() || code.as_bytes()[i - 1] == b'_') {
                continue;
            }
            let name: String = code[i + 3..].chars().take_while(|c| c.is_alphanumeric() || *c == '_').collect();
            let Some(open) = code[i..].find(|c| c == '{' || c == ';').map(|q| i + q) else { continue };
            if code.as_bytes()[open] == b'{' {
                out.push((name, i, close_of(code, open)));
            }
        }
        out
    }

    /// The arguments (as written) of the call whose `(` is at `open`.
    fn args_of(orig: &str, code: &str, open: usize) -> Vec<String> {
        let close = close_of(code, open);
        let (mut depth, mut start, mut out) = (0i32, open + 1, Vec::new());
        for (k, c) in code.as_bytes().iter().enumerate().take(close).skip(open + 1) {
            match c {
                b'(' | b'{' | b'[' => depth += 1,
                b')' | b'}' | b']' => depth -= 1,
                b',' if depth == 0 => {
                    out.push(orig[start..k].trim().to_string());
                    start = k + 1;
                }
                _ => {}
            }
        }
        out.push(orig[start..close].trim().to_string());
        out
    }

    /// Whether a path expression is under a staging folder or the state folder (or is `current.json`,
    /// which names programs and is not one).
    fn under_allowed(arg: &str) -> bool {
        let a = arg.to_ascii_lowercase();
        ["staging", "staged", "state_dir", "marker", "launcher_file", "lock", "update.json", "update.log", "&log", "self::path(home)"].iter().any(|t| a.contains(t))
    }

    /// Every call in `source` that changes a file in a way the rule forbids; the rule: outside
    /// `THE_LAUNCHER_REPLACE`, a rename takes a staging folder, a copy goes into one, and anything
    /// that removes, truncates, links, creates or writes works under a staging folder or the state
    /// folder; the `UPKEEP` functions may remove version folders.
    fn violations(name: &str, source: &str) -> Vec<String> {
        let orig = source.replace("\r\n", "\n");
        let code = blank(&orig);
        let skip = test_ranges(&code);
        let fns = functions(&code);
        let in_test = |i: usize| skip.iter().any(|(a, b)| i >= *a && i < *b);
        let enclosing = |i: usize| fns.iter().filter(|(_, a, b)| i >= *a && i <= *b).max_by_key(|(_, a, _)| *a).map(|(n, _, _)| n.clone()).unwrap_or_default();
        let mut bad = Vec::new();
        let needles = ["fs::rename(", "fs::copy(", "fs::remove_file(", "fs::remove_dir_all(", "fs::remove_dir(", "fs::write(", "File::create(", "fs::hard_link(", "symlink_file(", "symlink_dir(", ".set_len(", "ReplaceFileW(", "SetFileInformationByHandle(", "write_atomic(", "write_atomic_keeping(", "OpenOptions::new("];
        for needle in needles {
            let mut at = 0;
            while let Some(p) = code[at..].find(needle) {
                let i = at + p;
                at = i + needle.len();
                if in_test(i) {
                    continue;
                }
                let f = enclosing(i);
                let launcher = THE_LAUNCHER_REPLACE.iter().any(|(n, _)| *n == f);
                let upkeep = UPKEEP.contains(&f.as_str());
                let open = i + needle.len() - 1;
                let line = orig[..i].matches('\n').count() + 1;
                let ok = if needle == "OpenOptions::new(" {
                    let end = code[i..].find(';').map_or(code.len(), |q| i + q);
                    let chain = &code[i..end];
                    let writes = [".write(true)", ".append(true)", ".create(true)", ".create_new(true)", ".truncate(true)"].iter().any(|w| chain.contains(w));
                    !writes || chain.find(".open(").is_some_and(|o| under_allowed(&args_of(&orig, &code, i + o + ".open".len())[0]))
                } else {
                    let args = args_of(&orig, &code, open);
                    match needle {
                        "ReplaceFileW(" | "SetFileInformationByHandle(" => launcher,
                        "fs::rename(" => launcher || args[0].to_ascii_lowercase().contains("staging"),
                        "fs::copy(" => launcher || args.get(1).is_some_and(|a| a.to_ascii_lowercase().contains("staging")),
                        "fs::remove_file(" | "fs::remove_dir_all(" | "fs::remove_dir(" => launcher || upkeep || under_allowed(&args[0]),
                        ".set_len(" => true,
                        _ => launcher || under_allowed(&args[0]),
                    }
                };
                if !ok {
                    bad.push(format!("{name}:{line} in fn {f}: {}", orig.lines().nth(line - 1).unwrap_or("").trim()));
                }
            }
        }
        bad
    }

    fn update_sources() -> Vec<(&'static str, &'static str)> {
        vec![
            ("update.rs", include_str!("update.rs")),
            ("update/acl.rs", include_str!("update/acl.rs")),
            ("update/doctor.rs", include_str!("update/doctor.rs")),
            ("update/flow.rs", include_str!("update/flow.rs")),
            ("update/guestbin.rs", include_str!("update/guestbin.rs")),
            ("update/launcher.rs", include_str!("update/launcher.rs")),
            ("update/layout.rs", include_str!("update/layout.rs")),
            ("update/proc.rs", include_str!("update/proc.rs")),
            ("update/realenv.rs", include_str!("update/realenv.rs")),
            ("update/source.rs", include_str!("update/source.rs")),
            ("update/trust.rs", include_str!("update/trust.rs")),
        ]
    }

    #[test]
    fn no_call_of_the_update_code_changes_a_program_file_except_the_launcher_replace() {
        let bad: Vec<String> = update_sources().into_iter().flat_map(|(n, t)| violations(n, t)).collect();
        let allowed: Vec<String> = THE_LAUNCHER_REPLACE.iter().map(|(n, why)| format!("  {n}: {why}")).collect();
        assert!(bad.is_empty(), "these calls rename, remove, truncate, link, create or copy over a path that is not under a staging folder or the state folder (only the launcher replace may, in these functions:\n{}):\n{}", allowed.join("\n"), bad.join("\n"));
        // The named functions exist (a rename of one must be noticed here) and the rule sees a test module's end properly.
        let all: String = update_sources().into_iter().map(|(_, t)| t).collect::<Vec<_>>().join("\n");
        for f in THE_LAUNCHER_REPLACE.iter().map(|(n, _)| n).chain(UPKEEP.iter()) {
            assert!(all.contains(&format!("fn {f}(")), "{f} is named in the rule and is not there any more");
        }
    }

    #[test]
    fn a_trial_admits_nothing_until_current_json_names_it_and_warns_once_when_overdue() {
        use std::sync::atomic::AtomicBool;
        let d = std::env::temp_dir().join(format!("ci-pool-update-hold-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let b = "0.2.0-bbbbbbbb";
        let said = AtomicBool::new(false);
        let cur = |current: &str| layout::Current { current: current.into(), trying: b.into(), ..Default::default() }.save(&d).unwrap();
        cur("0.1.0-aaaaaaaa");
        let (hold, once) = trial_hold_in(&d, b, 20, &said);
        assert!(hold.as_deref().is_some_and(|m| m.contains("on trial for 20 s")) && once.is_none());
        // Through the admission the supervisor uses: the held pass plans nothing and says why.
        let (plan_hold, why) = crate::supervisor::admission_with_trial(false, String::new(), hold);
        assert!(plan_hold && why.contains("on trial"));
        // current.json names the folder: the next pass admits.
        cur(b);
        let (hold, once) = trial_hold_in(&d, b, 21, &said);
        assert!(hold.is_none() && once.is_none());
        assert_eq!(crate::supervisor::admission_with_trial(false, String::new(), hold), (false, String::new()));
        // Late promotion still holds jobs and says why once.
        cur("0.1.0-aaaaaaaa");
        let (hold, once) = trial_hold_in(&d, b, 900, &said);
        assert!(hold.is_some() && once.as_deref().is_some_and(|m| m.contains("jobs wait")));
        assert!(trial_hold_in(&d, b, 901, &said).1.is_none(), "said once");
        // The scale-set caps close for a trial too.
        assert!(crate::supervisor::caps_closed(false, false, false, false, true));
        assert!(!crate::supervisor::caps_closed(false, false, false, false, false));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_plain_service_is_warned_about_whenever_the_home_has_a_program_not_only_with_versions() {
        let home = Path::new("D:/pool");
        let l = plain_line(true, false, true, home).unwrap();
        assert!(l.2.contains("ci-pool setup --config \"D:/pool/ci-pool.toml\""), "{l:?}");
        assert!(plain_line(true, true, true, home).is_none() && plain_line(false, false, true, home).is_none() && plain_line(true, false, false, home).is_none());
    }

    #[test]
    fn doctor_names_a_version_given_up_after_three_tries_with_the_last_reason() {
        let mut c = layout::Current { failed: vec!["0.2.0-bbbbbbbb".into()], ..Default::default() };
        c.not_judged.insert("0.2.0-bbbbbbbb".into(), 2);
        assert!(given_up_lines(&c, "x").is_empty());
        c.not_judged.insert("0.2.0-bbbbbbbb".into(), 3);
        let l = given_up_lines(&c, "0.2.0: its config schema refuses the config");
        assert_eq!(l.len(), 1);
        assert!(l[0].1.contains("0.2.0") && l[0].1.contains("3 times") && l[0].1.contains("refuses the config"), "{l:?}");
    }

    #[test]
    fn auto_asks_one_function_and_a_timeout_is_tried_again_after_a_day_while_a_failure_never_is() {
        let cur = |timed: bool| {
            let t = layout::Current { current: "0.1.0-aaaaaaaa".into(), trying: "0.2.0-bbbbbbbb".into(), ..Default::default() };
            if timed { t.reject_timed_out(1000) } else { t.reject() }
        };
        let st = State::default();
        let day = layout::RETRY_TIMED_OUT_SECS;
        assert!(!should_auto_install(&st, &cur(false), "0.1.0", "0.2.0", 1000 + 10 * day), "failed: never");
        assert!(!should_auto_install(&st, &cur(true), "0.1.0", "0.2.0", 1000 + day - 1));
        assert!(should_auto_install(&st, &cur(true), "0.1.0", "0.2.0", 1000 + day), "timed out: again after 24 h");
        // The two ask the same function.
        for (c, at) in [(cur(false), 5), (cur(true), 5), (cur(true), 1000 + day)] {
            assert_eq!(c.auto_may_try("0.2.0", at), at >= 1000 + day || c.failed.is_empty());
        }
        // Judged later: the timeout entry goes.
        let again = layout::Current { trying: "0.2.0-bbbbbbbb".into(), ..cur(true) }.promote();
        assert!(again.timed_out.is_empty());
    }

    #[test]
    fn the_rule_catches_what_it_is_for() {
        let bad = |src: &str| !violations("x.rs", src).is_empty();
        // Each of these touches a program file and is refused, whatever the line looks like.
        assert!(bad("fn a() { std::fs::rename(&exe, &old).unwrap(); }"));
        assert!(bad("fn a() { std::fs::copy(src, home.join(\"ci-pool.exe\")).unwrap(); }"));
        assert!(bad("fn a() { let _ = std::fs::remove_file(layout::program(home, name)); }"));
        assert!(bad("fn a() { std::fs::write(exe, bytes).unwrap(); }"));
        assert!(bad("fn a() { std::fs::OpenOptions::new().write(true).truncate(true).open(&exe).unwrap(); }"));
        assert!(bad("fn a() { let f = std::fs::File::create(exe); }"));
        assert!(bad("fn a() { let _ = std::fs::remove_dir_all(\n  home.join(\"versions\")); }"));
        assert!(bad("fn a() { ReplaceFileW(a, b, c); }"));
        assert!(bad("fn a() { SetFileInformationByHandle(file, class, data, size); }"));
        // A call after a test module that is not the last item is still seen; one inside it is not.
        assert!(bad("#[cfg(test)]\nmod tests { fn t() { std::fs::remove_file(x); } }\nfn later() { std::fs::remove_file(exe); }"));
        assert!(!bad("#[cfg(test)]\nmod tests { fn t() { std::fs::remove_file(x); } }"));
        // A string or a comment that says it is not a call.
        assert!(!bad("fn a() { let s = \"std::fs::remove_file(exe)\"; } // std::fs::rename(a, b)"));
        // What is allowed: staging, the state folder, current.json, and the named launcher replace.
        assert!(!bad("fn a() { std::fs::remove_dir_all(&staging); std::fs::rename(&staging, &to); std::fs::copy(&exe, staging.join(\"ci-pool.exe\")); }"));
        assert!(!bad("fn a() { std::fs::write(self.marker(\"drain\"), \"\"); write_atomic(format!(\"{state_dir}/update.json\"), &t); }"));
        assert!(!bad("fn replace_launcher() { ReplaceFileW(a, b, c); }"));
        assert!(!bad("fn upgrade_launcher() { std::fs::copy(program, &next); }"));
        // And CRLF is the same text.
        assert!(bad("fn a() {\r\n std::fs::remove_file(exe);\r\n}"));
    }
}
