//! What `ci-pool update` does once it has the program: put it in a folder of its own, check it, and
//! hand it to the service, which tries it (`launcher::serve`). Nothing here runs the new program
//! before its attestation is verified, and nothing renames, replaces or removes a program file: the
//! one rename is of the staging FOLDER into its final name, once, after the checks.
//!
//! Written against `Env` so that every step can be cut short in a test; each sentence it says
//! comes after the step it states.
use super::layout::{self, Current, Loaded, HOME};

/// What the machine is running as a service.
#[derive(Debug, PartialEq, Clone, Copy)]
pub enum Service {
    /// No scheduled task: nothing judges a trial.
    None,
    /// A task is registered and nothing runs: the trial is tried when the service starts.
    Stopped,
    /// A supervisor runs and no launcher is above it (a program from before the launcher): it would
    /// leave for the drain marker and nothing would start the new version.
    Plain,
    /// A launcher is alive (its pid and protocol are in `launcher.json`): it takes the trial.
    Launcher,
}

pub trait Env {
    fn load(&mut self) -> Loaded;
    fn save(&mut self, c: &Current) -> Result<(), String>;
    /// Stage, verify and probe before the single rename into versions. Only a previously
    /// placed program with the same full digest may be reused.
    fn prepare(&mut self, bytes: &[u8], version: &str, sha: &str, folder: &str) -> Result<(String, layout::Id, u32), FlowErr>;
    fn has_folder(&mut self, folder: &str) -> bool;
    /// Keeps the program beside the launcher under a folder of its own (`@home` names a file that
    /// changes) and returns that folder and what the program is.
    fn adopt_home(&mut self) -> Result<(String, layout::Id), String>;
    fn service(&mut self) -> Service;
    /// The drain marker: the supervisor finishes its jobs and leaves.
    fn ask_drain(&mut self) -> Result<(), String>;
    /// The stop marker: the supervisor leaves now, its jobs are run again.
    fn ask_stop(&mut self) -> Result<(), String>;
    /// Waits up to `secs` for the supervisor to leave; true when it did.
    fn wait_gone(&mut self, secs: u64) -> bool;
    fn now(&self) -> u64;
    fn say(&mut self, m: &str);
    /// The command that installs the launcher for this install, true from a build folder and from the home.
    fn setup_command(&self) -> String {
        "ci-pool setup".into()
    }
}

/// What `update` says when the service runs a program with no launcher above it.
fn plain_message(env: &dyn Env, what: &str) -> String {
    format!("the service runs a program from before the launcher, which would leave for the drain marker and not be started again: {what}. Run `{}` (it installs the launcher and restarts the service), then update", env.setup_command())
}

/// Where a release comes from: the lookup (None: nothing to install) and the download (the program
/// and the SHA-256 named by the release).
pub trait Source {
    fn look(&mut self) -> Result<Option<String>, String>;
    /// Called once every refusal that needs no download has passed, before the download: what a
    /// person's update answers (a rollback's `declined`) is cleared here and nowhere earlier.
    fn accepted(&mut self) -> Result<(), String>;
    fn fetch(&mut self) -> Result<(Vec<u8>, String), String>;
}

#[derive(Debug, PartialEq)]
pub enum Done {
    Nothing,
    Handed(Handed),
}

/// The whole of `ci-pool update`, in its order: a trial under way is followed or said FIRST, before
/// any lookup or download; then the lookup; then the download; then the install.
pub fn update(env: &mut dyn Env, src: &mut dyn Source, wait: bool, o: &Opts) -> Result<Done, FlowErr> {
    let cur = current_of(env)?;
    match trial_first(&cur, wait) {
        Some(TrialFirst::Follow(f)) => return Ok(Done::Handed(Handed::Trying(f))),
        Some(TrialFirst::Refuse(m)) => return Err(FlowErr::Other(m)),
        None => {}
    }
    let Some(version) = src.look()? else { return Ok(Done::Nothing) };
    // Every refusal that needs no download is made before one: what a download does (clearing the
    // last failure, using the network) is not done for an update that cannot be handed over.
    if env.service() == Service::Plain {
        return Err(FlowErr::Other(plain_message(env, "nothing is downloaded or handed over")));
    }
    src.accepted()?;
    let (bytes, sha) = src.fetch()?;
    install(env, &bytes, &sha, &version, o).map(Done::Handed)
}

#[derive(Debug, PartialEq)]
pub enum Handed {
    /// Written as `trying`; the live launcher tries it when its supervisor leaves.
    Trying(String),
    /// Written as `trying`, but nothing runs to take it: it is tried when the service starts.
    Waiting(String),
    /// No service: it is the current program now.
    Direct(String),
}

/// Why an install stopped: `Bad` is the fault of the program being installed (it does not verify,
/// does not read the config), which is held against its version; `Other` is not (a trial is under
/// way, a file could not be written).
#[derive(Debug, PartialEq)]
pub enum FlowErr {
    Bad(String),
    Other(String),
}

impl From<String> for FlowErr {
    fn from(s: String) -> FlowErr {
        FlowErr::Other(s)
    }
}

impl std::fmt::Display for FlowErr {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            FlowErr::Bad(s) | FlowErr::Other(s) => f.write_str(s),
        }
    }
}

pub struct Opts {
    pub stop_jobs: bool,
    pub wait_secs: u64,
}

fn current_of(env: &mut dyn Env) -> Result<Current, String> {
    match env.load() {
        Loaded::Ok(c) => Ok(c),
        Loaded::Missing => Ok(Current::default()),
        Loaded::Unreadable(e) => Err(format!("current.json cannot be read ({e}); no version was changed")),
    }
}

/// Makes `next` the thing the service does, and asks the supervisor to leave for it. The order is
/// the point: `trying` is written before the drain marker, so a supervisor that leaves is always
/// followed by the program that was asked for, and one that is asked to leave without it is not.
fn hand_over(env: &mut dyn Env, cur: &Current, folder: &str, needs: u32, o: &Opts) -> Result<Handed, String> {
    let svc = env.service();
    let now = env.now();
    if svc == Service::None {
        env.save(&cur.direct(folder))?;
        env.say(&format!("{folder} is now the current program (no service is registered to try it)"));
        return Ok(Handed::Direct(folder.to_string()));
    }
    if svc == Service::Plain {
        return Err(format!("{folder} is in versions\\ but {}", plain_message(env, "it is not handed over")));
    }
    env.save(&cur.begin_trial(folder, now, needs)?)?;
    env.say(&format!("{folder} is written as the version to try"));
    if svc == Service::Stopped {
        env.say(&format!("no service is running to take it: {folder} is tried when the service starts (`schtasks /Run /TN ci-pool`)"));
        return Ok(Handed::Waiting(folder.to_string()));
    }
    {
        env.ask_drain().map_err(|e| format!("{folder} is queued, but the supervisor could not be asked to leave ({e}): it is tried when the supervisor next leaves"))?;
        env.say("the supervisor was asked to finish its jobs and leave");
        if o.stop_jobs && !env.wait_gone(o.wait_secs) {
            env.ask_stop().map_err(|e| format!("the supervisor could not be told to stop ({e})"))?;
            env.say("the supervisor was told to stop now (--stop-jobs); its jobs are run again");
        }
    }
    env.say(&format!("handed to the service: it starts {folder} when the supervisor has left, and goes back to the current program if it does not come up (`ci-pool update --wait` follows it)"));
    Ok(Handed::Trying(folder.to_string()))
}

/// Prepare the release using its published SHA-256 and hand it to the service.
pub fn install(env: &mut dyn Env, bytes: &[u8], sha: &str, version: &str, o: &Opts) -> Result<Handed, FlowErr> {
    let folder = layout::folder_name(version, sha);
    let cur = current_of(env)?;
    if !cur.trying.is_empty() {
        return Err(format!("{} is being tried since {}: wait for the service to judge it (`ci-pool update --wait`)", cur.trying, crate::util::fmt_iso(cur.tried_at)).into());
    }
    if folder == cur.running() {
        return Err(format!("{folder} is the program that runs already").into());
    }
    if env.service() == Service::Plain {
        return Err(plain_message(env, "nothing is downloaded or handed over").into());
    }
    let (folder, id, needs) = env.prepare(bytes, version, sha, &folder)?;
    env.say(&format!("{folder} is in versions\\"));
    let mut cur = cur.with_id(&folder, id);
    if cur.running() == HOME {
        let (name, hid) = env.adopt_home()?;
        env.say(&format!("the program beside the launcher is kept as {name}: it is what a rollback goes back to"));
        cur = Current { current: name.clone(), ..cur.with_id(&name, hid) };
    }
    Ok(hand_over(env, &cur, &folder, needs, o)?)
}

/// `--rollback`: the previous program becomes the one to try, the same way.
pub fn rollback(env: &mut dyn Env, o: &Opts) -> Result<(Handed, String), String> {
    let cur = current_of(env)?;
    let target = cur.previous.clone();
    if !cur.trying.is_empty() {
        return Err(format!("{} is being tried since {}: wait for the service to judge it", cur.trying, crate::util::fmt_iso(cur.tried_at)));
    }
    if target.is_empty() || target == cur.running() {
        return Err("no previous program is kept: nothing to go back to".into());
    }
    if cur.failed.contains(&target) {
        return Err(format!("the previous program {target} already failed: nothing to go back to"));
    }
    if !layout::valid_name(&target) || (target != HOME && !env.has_folder(&target)) {
        return Err(format!("the previous program {target} is not in versions\\ any more: nothing to go back to"));
    }
    let from = cur.running().to_string();
    let h = hand_over(env, &cur, &target, 0, o)?;
    Ok((h, from))
}

/// What `update --wait` has seen of the trial of `target`: `None` while it goes on.
pub fn wait_verdict(cur: &Current, target: &str) -> Option<Result<String, String>> {
    if cur.trying == target {
        return None;
    }
    if cur.running() == target {
        return Some(Ok(format!("{target} is the current program")));
    }
    if cur.failed.iter().any(|f| f == target) {
        return Some(Err(format!("{target} was rejected; the current program is {} (`ci-pool doctor`, update.json and ci-pool.log say why)", cur.running())));
    }
    Some(Err(format!("{target} is no longer being tried and is not current: another update changed current.json")))
}

/// What an update does first when a trial is under way, before anything is downloaded: `--wait`
/// follows it, anything else says so and stops.
#[derive(Debug, PartialEq)]
pub enum TrialFirst {
    Follow(String),
    Refuse(String),
}

pub fn trial_first(cur: &Current, wait: bool) -> Option<TrialFirst> {
    if cur.trying.is_empty() {
        return None;
    }
    if wait {
        return Some(TrialFirst::Follow(cur.trying.clone()));
    }
    Some(TrialFirst::Refuse(format!("{} is being tried since {}: nothing is downloaded; `ci-pool update --wait` follows it, and an update can follow when it has been judged", cur.trying, crate::util::fmt_iso(cur.tried_at))))
}

#[cfg(test)]
pub(crate) mod fake {
    use super::*;
    use std::collections::BTreeSet;

    pub struct Died;

    /// A folder tree of names and one current.json, whose every change is a step that can be the death of the process.
    pub struct Fake {
        pub folders: BTreeSet<String>,
        pub staging: Option<Vec<u8>>,
        pub staging_half: bool,
        pub current: Option<String>,
        pub service: Service,
        pub drained: bool,
        pub stopped: bool,
        pub steps: usize,
        pub die_at: Option<usize>,
        pub log: Vec<String>,
        pub verify_ok: bool,
        pub check_ok: bool,
        pub needs: u32,
        pub gone: bool,
        pub ran_unverified: bool,
        pub verified: bool,
        pub clock: u64,
        /// What each folder holds, to tell a name that holds the same program from one that does not.
        pub contents: std::collections::BTreeMap<String, Vec<u8>>,
    }

    impl Fake {
        pub fn new(cur: Option<&Current>) -> Fake {
            Fake { folders: BTreeSet::new(), staging: None, staging_half: false, current: cur.map(|c| serde_json::to_string(c).unwrap()), service: Service::Launcher, drained: false, stopped: false, steps: 0, die_at: None, log: vec![], verify_ok: true, check_ok: true, needs: 0, gone: false, ran_unverified: false, verified: false, clock: 5000, contents: Default::default() }
        }

        fn step(&mut self, what: &str) {
            self.steps += 1;
            if self.die_at == Some(self.steps) {
                self.log.push(format!("{}: DIED before {what}", self.steps));
                std::panic::resume_unwind(Box::new(Died));
            }
            self.log.push(format!("{}: {what}", self.steps));
        }

        pub fn cur(&self) -> Option<Current> {
            self.current.as_ref().map(|t| serde_json::from_str(t).unwrap())
        }
    }

    impl Env for Fake {
        fn load(&mut self) -> Loaded {
            match self.cur() {
                Some(c) => Loaded::Ok(c),
                None => Loaded::Missing,
            }
        }

        fn save(&mut self, c: &Current) -> Result<(), String> {
            self.step(&format!("write current.json (trying={})", c.trying));
            self.current = Some(serde_json::to_string(c).unwrap());
            Ok(())
        }

        fn prepare(&mut self, bytes: &[u8], version: &str, sha: &str, folder: &str) -> Result<(String, layout::Id, u32), FlowErr> {
            // The staging folder is half written until the step ends; it is never under a final name.
            self.step("write the staging folder");
            self.staging = Some(bytes.to_vec());
            self.verified = false;
            let long = layout::folder_name_long(version, sha);
            self.step("verify the attestation of the staged program");
            if !self.verify_ok {
                return Err(FlowErr::Bad("no attestation".into()));
            }
            self.verified = true;
            self.say("the build attestation is verified");
            self.step("run the staged program (--version, config validate)");
            if !self.verified {
                self.ran_unverified = true;
            }
            if !self.check_ok { return Err(FlowErr::Bad("config validate failed".into())); }
            let same = |f: &Fake, n: &str| f.contents.get(n).map_or(true, |c| *c == f.staging.clone().unwrap_or_default());
            let name = if self.folders.contains(folder) && !same(self, folder) { long.to_string() } else { folder.to_string() };
            if self.folders.contains(&name) && !same(self, &name) {
                return Err(format!("{name} holds another program").into());
            }
            self.step(&format!("rename the staging folder to versions\\{name}"));
            if let Some(b) = self.staging.take() {
                self.contents.insert(name.clone(), b);
                self.folders.insert(name.clone());
            }
            Ok((name, layout::Id { sha: sha.to_string(), size: 0, mtime: 0 }, self.needs))
        }

        fn has_folder(&mut self, f: &str) -> bool {
            self.folders.contains(f)
        }

        fn adopt_home(&mut self) -> Result<(String, layout::Id), String> {
            self.step("keep the home program under versions\\");
            let name = "0.0.1-0000home".to_string();
            self.folders.insert(name.clone());
            Ok((name, layout::Id { sha: "home".into(), size: 0, mtime: 0 }))
        }

        fn service(&mut self) -> Service {
            self.service
        }

        fn ask_drain(&mut self) -> Result<(), String> {
            self.step("write the drain marker");
            self.drained = true;
            Ok(())
        }

        fn ask_stop(&mut self) -> Result<(), String> {
            self.step("write the stop marker");
            self.stopped = true;
            Ok(())
        }

        fn wait_gone(&mut self, _: u64) -> bool {
            self.gone
        }

        fn now(&self) -> u64 {
            self.clock
        }

        fn setup_command(&self) -> String {
            "ci-pool setup --config D:/pool/ci-pool.toml".into()
        }

        fn say(&mut self, m: &str) {
            self.log.push(format!("say: {m}"));
        }
    }

    pub fn run<E>(f: &mut Fake, what: impl FnOnce(&mut Fake) -> Result<Handed, E>) -> Result<Result<Handed, E>, &'static str> {
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| what(f)));
        match r {
            Ok(v) => Ok(v),
            Err(p) if p.is::<Died>() => Err("died"),
            Err(p) => std::panic::resume_unwind(p),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::fake::*;
    use super::*;

    const A: &str = "0.1.0-aaaaaaaa";
    const B: &str = "0.2.0-bbbbbbbb";
    const SHA_B: &str = "bbbbbbbb0000";
    const OPTS: Opts = Opts { stop_jobs: false, wait_secs: 0 };

    fn quiet() {
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| {
            let old = std::panic::take_hook();
            std::panic::set_hook(Box::new(move |i| {
                if i.payload().is::<Died>() || i.payload().is::<super::super::launcher::fake::Died>() || i.payload().is::<super::super::launcher::fake::Finished>() {
                    return;
                }
                old(i)
            }));
        });
    }

    fn installed() -> Current {
        Current { current: A.into(), ..Default::default() }
    }

    #[test]
    fn rollback_never_retries_a_failed_previous_version() {
        let mut f = Fake::new(Some(&Current { previous: B.into(), failed: vec![B.into()], ..installed() }));
        f.folders.insert(B.into());
        assert!(rollback(&mut f, &OPTS).is_err());
        assert!(!f.drained && f.cur().unwrap().trying.is_empty());
    }

    fn go(f: &mut Fake) -> Result<Result<Handed, FlowErr>, &'static str> {
        run(f, |f| install(f, b"program", SHA_B, "0.2.0", &OPTS))
    }

    #[test]
    fn an_update_writes_the_version_to_try_and_only_then_asks_the_supervisor_to_leave() {
        quiet();
        let mut f = Fake::new(Some(&installed()));
        assert_eq!(go(&mut f), Ok(Ok(Handed::Trying(B.into()))));
        let c = f.cur().unwrap();
        assert_eq!((c.current.as_str(), c.trying.as_str()), (A, B), "the running program stays current until the service has judged the new one");
        assert!(f.folders.contains(B) && f.staging.is_none() && f.drained && !f.stopped);
        let log = f.log.join("\n");
        let at = |s: &str| log.find(s).unwrap_or_else(|| panic!("{s}\n{log}"));
        assert!(at("verify the attestation") < at("run the staged program") && at("run the staged program") < at("rename the staging folder"));
        assert!(at("rename the staging folder") < at("write current.json") && at("write current.json") < at("write the drain marker"));
        // Each sentence comes after the fact it states.
        assert!(at("write the drain marker") < at("say: the supervisor was asked") && at("say: the supervisor was asked") < at("say: handed to the service"));
        assert!(at("write current.json") < at("say: 0.2.0-bbbbbbbb is written as the version to try"));
        assert!(at("rename the staging folder") < at("say: 0.2.0-bbbbbbbb is in versions"));
        assert!(!f.ran_unverified);
    }

    #[test]
    fn nothing_downloaded_runs_when_the_attestation_does_not_verify() {
        quiet();
        let mut f = Fake::new(Some(&installed()));
        f.verify_ok = false;
        assert!(go(&mut f).unwrap().unwrap_err().to_string().contains("no attestation"));
        assert!(!f.log.iter().any(|l| l.contains("run the staged program")) && f.folders.is_empty() && f.cur().unwrap().trying.is_empty() && !f.drained);
    }

    #[test]
    fn a_program_that_cannot_read_the_config_is_never_handed_over() {
        quiet();
        let mut f = Fake::new(Some(&installed()));
        f.check_ok = false;
        assert!(go(&mut f).unwrap().unwrap_err().to_string().contains("config validate"));
        assert!(f.folders.is_empty() && f.cur().unwrap().trying.is_empty() && !f.drained);
    }

    #[test]
    fn without_a_service_the_program_is_current_at_once_and_nothing_is_drained() {
        quiet();
        let mut f = Fake::new(None);
        f.service = Service::None;
        assert_eq!(go(&mut f), Ok(Ok(Handed::Direct(B.into()))));
        let c = f.cur().unwrap();
        assert_eq!((c.current.as_str(), c.previous.as_str(), c.trying.as_str()), (B, "0.0.1-0000home", ""));
        assert!(!f.drained);
    }

    #[test]
    fn a_service_whose_supervisor_is_not_running_is_given_the_trial_without_a_drain() {
        quiet();
        let mut f = Fake::new(Some(&installed()));
        f.service = Service::Stopped;
        assert_eq!(go(&mut f), Ok(Ok(Handed::Waiting(B.into()))), "nothing runs to take it: it is not said to be handed to the service");
        assert!(!f.drained);
        assert!(!f.log.iter().any(|l| l.contains("handed to the service")), "{:?}", f.log);
        assert!(f.log.iter().any(|l| l.contains("tried when the service starts")));
    }

    #[test]
    fn a_service_that_is_a_plain_program_is_handed_nothing_and_nothing_is_downloaded() {
        quiet();
        let mut f = Fake::new(Some(&installed()));
        f.service = Service::Plain;
        let e = go(&mut f).unwrap().unwrap_err().to_string();
        assert!(e.contains("ci-pool setup") && e.contains("before the launcher"), "{e}");
        assert!(f.log.is_empty() && !f.drained && f.cur().unwrap().trying.is_empty(), "{:?}", f.log);
    }

    #[test]
    fn a_rollback_is_not_handed_to_a_plain_program_either() {
        quiet();
        let mut f = Fake::new(Some(&Current { current: B.into(), previous: A.into(), ..Default::default() }));
        f.folders.insert(A.into());
        f.service = Service::Plain;
        assert!(rollback(&mut f, &OPTS).unwrap_err().contains("ci-pool setup"));
        assert!(f.cur().unwrap().trying.is_empty() && !f.drained);
    }

    #[test]
    fn a_folder_of_the_same_name_that_holds_another_program_is_never_reused() {
        quiet();
        let mut f = Fake::new(Some(&installed()));
        f.folders.insert(B.into());
        f.contents.insert(B.into(), b"another program".to_vec());
        let r = go(&mut f).unwrap().unwrap();
        let long = "0.2.0-bbbbbbbb0000";
        assert_eq!(r, Handed::Trying(long.into()));
        assert_eq!(f.contents[B], b"another program".to_vec(), "the existing program is untouched");
        assert_eq!(f.contents[long], b"program".to_vec());
        let c = f.cur().unwrap();
        assert_eq!(c.trying, long);
        assert_eq!(c.ids[long].sha, SHA_B, "current.json keeps the whole hash of what it names");
        // The very same program is not stored twice.
        let mut g = Fake::new(Some(&installed()));
        g.folders.insert(B.into());
        g.contents.insert(B.into(), b"program".to_vec());
        assert_eq!(go(&mut g).unwrap().unwrap(), Handed::Trying(B.into()));
    }

    #[test]
    fn a_trial_under_way_is_followed_or_said_before_anything_is_downloaded() {
        let c = Current { current: A.into(), trying: B.into(), tried_at: 1000, ..Default::default() };
        assert_eq!(trial_first(&c, true), Some(TrialFirst::Follow(B.into())));
        assert!(matches!(trial_first(&c, false), Some(TrialFirst::Refuse(m)) if m.contains("nothing is downloaded") && m.contains("--wait")));
        assert_eq!(trial_first(&installed(), true), None);
    }

    #[test]
    fn the_first_update_keeps_the_home_program_under_a_name_of_its_own_before_anything_names_it() {
        quiet();
        let mut f = Fake::new(None);
        assert_eq!(go(&mut f), Ok(Ok(Handed::Trying(B.into()))));
        let c = f.cur().unwrap();
        assert_eq!(c.current, "0.0.1-0000home", "@home is only the fallback of a missing current.json");
        assert!(f.folders.contains("0.0.1-0000home") && c.ids.contains_key("0.0.1-0000home"));
        let log = f.log.join("\n");
        assert!(log.find("keep the home program").unwrap() < log.find("write current.json").unwrap());
        // After the trial is good, previous is that folder.
        assert_eq!(c.promote().previous, "0.0.1-0000home");
    }

    struct Src {
        calls: Vec<&'static str>,
        version: Option<&'static str>,
    }

    impl Source for Src {
        fn look(&mut self) -> Result<Option<String>, String> {
            self.calls.push("look");
            Ok(self.version.map(str::to_string))
        }
        fn accepted(&mut self) -> Result<(), String> {
            self.calls.push("accepted");
            Ok(())
        }
        fn fetch(&mut self) -> Result<(Vec<u8>, String), String> {
            self.calls.push("download");
            Ok((b"program".to_vec(), SHA_B.to_string()))
        }
    }

    #[test]
    fn a_plain_service_is_refused_before_the_download_and_the_last_failure_is_not_cleared() {
        quiet();
        let mut src = Src { calls: vec![], version: Some("0.2.0") };
        let mut f = Fake::new(Some(&installed()));
        f.service = Service::Plain;
        let e = update(&mut f, &mut src, false, &OPTS).unwrap_err().to_string();
        assert_eq!(src.calls, vec!["look"], "{e}");
        assert!(e.contains("ci-pool setup --config D:/pool/ci-pool.toml") && e.contains("nothing is downloaded"), "{e}");
        assert!(f.log.is_empty());
    }

    #[test]
    fn with_a_trial_on_no_lookup_and_no_download_is_made() {
        quiet();
        let trying = Current { current: A.into(), trying: B.into(), tried_at: 1000, ..Default::default() };
        let mut src = Src { calls: vec![], version: Some("0.2.0") };
        let mut f = Fake::new(Some(&trying));
        let e = update(&mut f, &mut src, false, &OPTS).unwrap_err().to_string();
        assert!(e.contains("nothing is downloaded") && src.calls.is_empty() && f.log.is_empty(), "{e} {:?}", src.calls);
        // --wait follows it, again without a call to the network.
        assert_eq!(update(&mut f, &mut src, true, &OPTS), Ok(Done::Handed(Handed::Trying(B.into()))));
        assert!(src.calls.is_empty());
        // Without a trial: lookup, then download, then the install, in that order.
        let mut g = Fake::new(Some(&installed()));
        assert_eq!(update(&mut g, &mut src, false, &OPTS), Ok(Done::Handed(Handed::Trying(B.into()))));
        assert_eq!(src.calls, vec!["look", "accepted", "download"]);
        // Nothing to install: no download.
        let mut none = Src { calls: vec![], version: None };
        assert_eq!(update(&mut Fake::new(Some(&installed())), &mut none, false, &OPTS), Ok(Done::Nothing));
        assert_eq!(none.calls, vec!["look"]);
    }

    #[test]
    fn jobs_are_ended_only_when_the_person_said_so_and_the_wait_ran_out() {
        quiet();
        let mut f = Fake::new(Some(&installed()));
        go(&mut f).unwrap().unwrap();
        assert!(!f.stopped, "no --stop-jobs: the supervisor is only asked to drain");
        let mut g = Fake::new(Some(&installed()));
        run(&mut g, |g| install(g, b"program", SHA_B, "0.2.0", &Opts { stop_jobs: true, wait_secs: 1 })).unwrap().unwrap();
        assert!(g.stopped, "--stop-jobs and the supervisor did not leave in time");
        let mut h = Fake::new(Some(&installed()));
        h.gone = true;
        run(&mut h, |h| install(h, b"program", SHA_B, "0.2.0", &Opts { stop_jobs: true, wait_secs: 1 })).unwrap().unwrap();
        assert!(!h.stopped, "it left by itself");
    }

    #[test]
    fn a_second_update_is_refused_while_one_is_being_tried_and_the_running_version_is_not_reinstalled() {
        quiet();
        let mut f = Fake::new(Some(&Current { current: A.into(), trying: "0.3.0-cccccccc".into(), ..Default::default() }));
        assert!(go(&mut f).unwrap().unwrap_err().to_string().contains("is being tried"));
        assert!(f.log.is_empty(), "nothing was touched: {:?}", f.log);
        let mut g = Fake::new(Some(&Current { current: B.into(), ..Default::default() }));
        assert!(go(&mut g).unwrap().unwrap_err().to_string().contains("runs already"));
    }

    #[test]
    fn rollback_makes_the_previous_program_the_one_to_try() {
        quiet();
        let mut f = Fake::new(Some(&Current { current: B.into(), previous: A.into(), ..Default::default() }));
        f.folders.insert(A.into());
        let r = run(&mut f, |f| rollback(f, &OPTS).map(|(h, _)| h)).unwrap().unwrap();
        assert_eq!(r, Handed::Trying(A.into()));
        assert_eq!(f.cur().unwrap().trying, A);
        // Nothing to go back to: said, nothing touched.
        let mut g = Fake::new(Some(&Current { current: B.into(), ..Default::default() }));
        assert!(rollback(&mut g, &OPTS).unwrap_err().contains("nothing to go back to"));
        let mut h = Fake::new(Some(&Current { current: B.into(), previous: A.into(), ..Default::default() }));
        assert!(rollback(&mut h, &OPTS).unwrap_err().contains("not in versions"));
        // The first install's launcher is what a first update goes back to.
        let mut k = Fake::new(Some(&Current { current: B.into(), previous: HOME.into(), ..Default::default() }));
        assert_eq!(run(&mut k, |k| rollback(k, &OPTS).map(|(h, _)| h)).unwrap().unwrap(), Handed::Trying(HOME.into()));
    }

    #[test]
    fn follow_says_good_rejected_or_not_yet() {
        let trying = Current { current: A.into(), trying: B.into(), ..Default::default() };
        assert_eq!(wait_verdict(&trying, B), None);
        assert!(wait_verdict(&trying.promote(), B).unwrap().is_ok());
        assert!(wait_verdict(&trying.reject(), B).unwrap().unwrap_err().contains("rejected"));
        assert!(wait_verdict(&Current { current: A.into(), ..Default::default() }, B).unwrap().is_err());
    }

    /// The update process dies at every step; the task starts the launcher; afterwards a good
    /// program runs and current.json names it, and no version folder was ever half there.
    #[test]
    fn the_update_dying_at_any_step_leaves_a_good_program_running_after_the_launcher_starts() {
        use super::super::launcher::fake as lf;
        quiet();
        let mut table = Vec::new();
        for svc in [Service::Launcher, Service::Stopped, Service::Plain] {
            table.push(format!("service: {svc:?}\n  n | update died before                                        | after the launcher starts: running, current, trying"));
            let mut whole = Fake::new(Some(&installed()));
            whole.service = svc;
            let _ = go(&mut whole).unwrap();
            let total = whole.steps;
            for n in 1..=total + 1 {
                let mut f = Fake::new(Some(&installed()));
                f.service = svc;
                f.die_at = Some(n);
                let r = go(&mut f);
                let died = f.log.iter().find(|l| l.contains("DIED")).map(|l| l.split("DIED before ").nth(1).unwrap_or("").to_string()).unwrap_or_else(|| "-".into());
                assert!(r.is_err() == (n <= total), "n={n} total={total}");
                // A version folder is whole or not there: staging is the only place a half-written one lives.
                assert!(f.folders.iter().all(|x| x == B) && (f.folders.is_empty() || f.staging.is_none()), "n={n}");
                // The launcher starts (the supervisor of A left only if the drain marker was written).
                let mut l = lf::Fake::new(&f.cur().unwrap());
                l.programs.insert(A.into(), lf::Behaviour::Healthy);
                if f.folders.contains(B) {
                    l.programs.insert(B.into(), lf::Behaviour::Healthy);
                }
                let r = lf::run(&mut l);
                assert_eq!(r, Err("finished"), "n={n}");
                let c = l.cur();
                let running = l.running_folder().unwrap_or("-").to_string();
                assert!(running == c.current && c.trying.is_empty() && (c.current == A || c.current == B), "update died before step {n} ({died}): running {running}, {c:?}\n{}", l.log.join("\n"));
                // A new version that was handed over (trying written) is tried and good; otherwise nothing changed.
                assert_eq!(c.current == B, f.cur().unwrap().trying == B, "n={n}");
                table.push(format!("{n:>3} | {:<58} | {running}, {}, {:?}", died.chars().take(58).collect::<String>(), c.current, c.trying));
            }
        }
        eprintln!("{}", table.join("\n"));
    }
}
