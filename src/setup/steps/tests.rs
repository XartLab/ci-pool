use std::cell::RefCell;
use std::path::Path;
use std::rc::Rc;

use super::*;
use crate::setup::fake::{self, Fake};
use crate::setup::plan::{Owner, Probe};
use crate::setup::prereq::Wsl;
use crate::setup::real::supervisor_files;

/// A folder made for one test and removed when its thread ends (every test has its own thread).
struct TempHome(PathBuf);

impl Drop for TempHome {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

thread_local! {
    static HOMES: RefCell<Vec<TempHome>> = const { RefCell::new(Vec::new()) };
}

/// The home of a test install: a new folder under the temp directory, which no machine has
/// anything in. Never a drive root and never a path a real install could use.
fn home() -> String {
    static N: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("ci-pool-steps-test-{}-{n}", std::process::id())).join("home");
    std::fs::create_dir_all(&dir).unwrap();
    let text = dir.display().to_string().replace('\\', "/");
    HOMES.with(|h| h.borrow_mut().push(TempHome(dir.parent().unwrap().to_path_buf())));
    text
}

/// A path on a drive, built from parts (a test never writes a drive path out).
fn on(letter: char, rest: &str) -> String {
    format!("{letter}:{rest}")
}

fn facts() -> Facts {
    Facts { gh: Gh::In { login: "me".into(), scopes: Some(vec!["repo".into(), "workflow".into()]) }, wsl: Wsl::On, elevated: true, distros: vec![], running: Some(vec![]), drives: vec![('C', 900_000), ('E', 300_000)], system: 'C', skipped: vec![] }
}

type Calls = Rc<RefCell<Vec<String>>>;

/// A machine that is only what the test says, a context made by the real `Ctx::new` over it, and the
/// calls the machine will hear.
fn scene_with(f: Facts, o: Opts, files: &[(&str, &str)], tune: impl FnOnce(&mut Fake)) -> Result<(Ctx, Calls), String> {
    let mut fk = Fake::new(f);
    fk.files.borrow_mut().extend(files.iter().map(|(p, t)| (p.to_string(), t.to_string())));
    tune(&mut fk);
    let calls = fk.calls.clone();
    Ctx::new(o, Box::new(fk)).map(|c| (c, calls))
}

fn scene(f: Facts, o: Opts, files: &[(&str, &str)]) -> Result<(Ctx, Calls), String> {
    scene_with(f, o, files, |_| {})
}

/// A context over made-up facts in a home of its own: no machine is looked at.
fn ctx(f: Facts, o: Opts, config_text: Option<&str>) -> Ctx {
    let h = home();
    let path = format!("{h}/ci-pool.toml");
    let (o, files) = match config_text {
        Some(t) => (Opts { config: Some(path.clone()), ..o }, vec![(path.as_str(), t)]),
        None => (Opts { home: Some(h.clone()), ..o }, vec![]),
    };
    scene(f, o, &files).unwrap().0
}

fn states(p: &Plan) -> Vec<(&str, &str)> {
    p.steps.iter().map(|s| (s.id.as_str(), s.state)).collect()
}

const LEGACY_TEXT: &str = "owners = [\"me\"]\n[wsl]\nuser = \"runner\"\n";

#[test]
fn everything_a_first_run_lacks_is_said_at_once_with_who_fixes_it() {
    let mut f = facts();
    f.gh = Gh::Missing;
    f.wsl = Wsl::Missing;
    f.elevated = false;
    f.drives = vec![('C', 900_000), ('E', 5_000)];
    let mut c = ctx(f, Opts { distro_dir: Some(on('E', "/img/ci-pool")), ..Opts::default() }, None);
    let p = plan(&mut c);
    let blocked: Vec<(&str, Option<Who>)> = p.steps.iter().filter(|s| s.state == "blocked").map(|s| (s.id.as_str(), s.who)).collect();
    // Elevation blocks only the step that needs it: the service.
    assert_eq!(blocked, [("gh", Some(Who::Agent)), ("wsl", Some(Who::Person)), ("space", Some(Who::Agent)), ("service", Some(Who::Person))]);
    let space = p.steps.iter().find(|s| s.id == "space").unwrap();
    assert!(space.detail.contains("5000") && space.detail.contains("20480"), "{}", space.detail);
    assert!(space.fix.as_deref().unwrap().contains(&format!("--distro-dir {}", on('C', "/ci-pool/distro/ci-pool"))), "{:?}", space.fix);
    assert_eq!(plan::exit_code(&p), 3);
}

#[test]
fn a_machine_with_a_distro_is_never_given_another() {
    let mut f = facts();
    f.distros = vec![("rocky10".into(), on('E', "/wsl/rocky10"))];
    f.drives = vec![('E', 100)];
    let text = "owners = [\"me\"]\n[wsl]\ndistro = \"rocky10\"\n";
    let mut c = ctx(f, Opts { rootfs: Some("x.wsl".into()), ..Opts::default() }, Some(text));
    assert!(matches!(check_distro(&mut c), State::Done(m) if m.contains("rocky10 exists")));
    // No room is needed for an image that is not made.
    assert!(matches!(check_space(&mut c), State::Done(m) if m.contains("no image")));
    assert_eq!(c.distro(), "rocky10");
}

#[test]
fn a_distro_that_is_missing_is_imported_from_the_pinned_file_or_the_one_named() {
    let mut c = ctx(facts(), Opts::default(), None);
    assert!(matches!(check_distro(&mut c), State::Todo(m) if m.contains("dl.rockylinux.org") && m.contains("ci-pool") && m.contains("SHA-256")));
    let (file, img) = (on('D', "/x/rootfs.tar"), on('E', "/img/ci"));
    let mut c = ctx(facts(), Opts { rootfs: Some(file.clone()), distro_dir: Some(img.clone()), ..Opts::default() }, None);
    assert!(matches!(check_distro(&mut c), State::Todo(m) if m.contains(&file) && m.contains(&img) && !m.contains("dl.rockylinux.org")));
}

#[test]
fn a_config_with_nothing_to_serve_is_blocked_and_a_new_one_serves_the_login() {
    let mut c = ctx(facts(), Opts::default(), Some("owners = []\n"));
    let s = check_owners(&mut c);
    assert!(matches!(&s, State::Blocked(_, f) if f.who == Who::Agent && f.command.starts_with("& '/prog/ci-pool.exe' add me --no-pr --config ")), "{s:?}");
    let mut c = ctx(facts(), Opts::default(), Some("owners = [\"acme\"]\n"));
    assert!(matches!(check_owners(&mut c), State::Done(_)));
    let mut c = ctx(facts(), Opts::default(), None);
    assert!(matches!(check_owners(&mut c), State::Done(m) if m.contains("serves me")));
    // With no login there is no account to name: the fix is words, not a command with a hole in it.
    let mut f = facts();
    f.gh = Gh::LoggedOut("x".into());
    let mut c = ctx(f, Opts::default(), Some("owners = []\n"));
    assert!(matches!(check_owners(&mut c), State::Blocked(_, f) if f.command.is_empty() && f.who == Who::Person && !f.note.is_empty()));
}

#[test]
fn the_proof_runs_on_a_first_install_and_with_prove_and_not_on_every_repair() {
    let reason = |c: &mut Ctx| match check_proof(c) {
        State::Skip(w) => w,
        s => format!("{s:?}"),
    };
    assert!(reason(&mut ctx(facts(), Opts { no_verify: true, ..Opts::default() }, None)).contains("--no-verify"));
    assert!(reason(&mut ctx(facts(), Opts { no_start: true, ..Opts::default() }, None)).contains("--no-start"));
    assert!(reason(&mut ctx(facts(), Opts { no_task: true, ..Opts::default() }, None)).contains("--no-task"));
    // A first install (no service yet) proves.
    assert!(matches!(check_proof(&mut ctx(facts(), Opts::default(), None)), State::Todo(_)));
    // A repair of a pool that has its service does not, unless asked.
    let h = home();
    let path = format!("{h}/ci-pool.toml");
    let svc = |prove: bool| scene_with(facts(), Opts { prove, ..Opts::default() }, &[(path.as_str(), "owners = [\"me\"]\n")], |f| f.service = Some(Some(path.clone()))).unwrap().0;
    assert!(reason(&mut svc(false)).contains("--prove"));
    assert!(matches!(check_proof(&mut svc(true)), State::Todo(_)));
    assert!(matches!(check_service(&mut ctx(facts(), Opts { no_task: true, ..Opts::default() }, None)), State::Skip(_)));
}

#[test]
fn only_registering_the_service_needs_an_elevated_prompt() {
    let mut f = facts();
    f.elevated = false;
    // No service yet: blocked, by the person, with the command and what goes with it kept apart.
    let mut c = ctx(f.clone(), Opts::default(), None);
    let State::Blocked(_, fix) = check_service(&mut c) else { panic!("not blocked") };
    assert_eq!((fix.command.as_str(), fix.who), ("& '/prog/ci-pool.exe' setup", Who::Person));
    assert!(fix.note.contains("administrator"), "{}", fix.note);
    // Without the service (--no-task) nothing needs it; an install that has its service is repaired from any prompt.
    assert!(matches!(check_service(&mut ctx(f.clone(), Opts { no_task: true, ..Opts::default() }, None)), State::Skip(_)));
    let h = home();
    let path = format!("{h}/ci-pool.toml");
    let (mut c, _) = scene_with(f, Opts::default(), &[(path.as_str(), "owners = [\"me\"]\n")], |m| m.service = Some(Some(path.clone()))).unwrap();
    assert!(matches!(check_service(&mut c), State::Done(_)));
    // The plan of a machine whose prompt is not elevated shows the service blocked and the rest as it is.
    let p = plan(&mut ctx(facts_not_elevated(), Opts::default(), None));
    assert_eq!(p.steps.iter().filter(|s| s.state == "blocked").map(|s| s.id.as_str()).collect::<Vec<_>>(), ["service"], "{:?}", states(&p));
    assert!(p.steps.iter().all(|s| s.id != "elevated"));
}

fn facts_not_elevated() -> Facts {
    Facts { elevated: false, ..facts() }
}

#[test]
fn a_token_without_workflow_is_a_warning_and_one_without_repo_is_a_block() {
    let mut f = facts();
    f.gh = Gh::In { login: "me".into(), scopes: Some(vec!["repo".into()]) };
    let mut c = ctx(f.clone(), Opts::default(), None);
    let State::Done(m) = check_gh(&mut c) else { panic!("blocked") };
    assert!(m.contains("WARN") && m.contains("ci-pool add") && m.contains("workflow"), "{m}");
    f.gh = Gh::In { login: "me".into(), scopes: Some(vec!["gist".into()]) };
    assert!(matches!(check_gh(&mut ctx(f, Opts::default(), None)), State::Blocked(..)));
}

#[test]
fn a_plan_leaves_what_hangs_on_a_missing_distro_for_after_it() {
    let mut c = ctx(facts(), Opts::default(), None);
    let p = plan(&mut c);
    let ids: Vec<&str> = p.steps.iter().map(|s| s.id.as_str()).collect();
    assert_eq!(ids, ids_of_table());
    let got = states(&p);
    let after = |id: &str| p.steps.iter().find(|s| s.id == id).unwrap().detail.starts_with("after ");
    assert!(after("volume") && after("guest-binary") && after("runner-package") && after("guest-setup") && after("guest-config"), "{got:?}");
    // The distro itself is described, and what only keeps something current is not held back; the
    // service is looked at always, so an elevation block shows on a machine that has no distro yet.
    assert!(!after("distro") && !after("binary") && !after("windows-runner-package") && !after("service"), "{got:?}");
    assert!(p.ready && !p.up_to_date);
}

fn ids_of_table() -> Vec<&'static str> {
    fake::ids()
}

#[test]
fn what_a_step_waits_for_that_failed_is_skipped_in_a_real_run() {
    // A step that failed is not in place: its dependents are skipped, a plan shows them as to do.
    let steps = table();
    let by = |id: &str| steps.iter().find(|s| s.id == id).unwrap();
    assert_eq!(by("volume").needs, ["distro", "binary"]);
    assert!(by("distro").makes && by("volume").makes && !by("binary").makes);
    assert!(steps.iter().take(5).all(|s| s.apply.is_none()), "the requirements come first and change nothing");
    assert!(steps.iter().skip(5).all(|s| s.apply.is_some()));
    // Every step names only steps before it.
    for (i, s) in steps.iter().enumerate() {
        assert!(s.needs.iter().all(|n| steps[..i].iter().any(|x| x.id == *n)), "{} needs a step after it", s.id);
    }
    // The config is settled before the program is put in place, and the program waits for it.
    let pos = |id: &str| steps.iter().position(|s| s.id == id).unwrap();
    assert!(pos("config") < pos("binary") && by("binary").needs == ["config"]);
}

fn fake_step(id: &'static str, needs: &'static [&'static str], refresh: bool, check: Check, apply: Option<Apply>) -> Step {
    Step { id, needs, makes: true, refresh, fix: SETUP, who: Who::Agent, hint: "fix it", look: false, check, apply }
}

fn run_over(steps: &[Step], apply: bool) -> Vec<(&'static str, String)> {
    let mut c = ctx(facts(), Opts::default(), None);
    walk_over(&mut c, steps, apply, &mut |_, _| {})
        .into_iter()
        .map(|l| {
            (l.id, match l.state {
                State::Done(_) if l.applied => "applied".to_string(),
                State::Done(_) => "done".to_string(),
                State::Todo(m) => format!("todo {m}"),
                State::Skip(m) => format!("skip {m}"),
                State::Blocked(..) if l.failed => "failed".to_string(),
                State::Blocked(..) => "blocked".to_string(),
            })
        })
        .collect()
}

#[test]
fn a_step_that_failed_skips_what_needs_it_in_a_run_and_a_plan_shows_it_as_to_do() {
    let steps = [
        fake_step("a", &[], false, |_| State::Todo("t".into()), Some(|_| Err("boom".into()))),
        fake_step("b", &["a"], false, |_| State::Todo("t".into()), Some(|_| Ok("b".into()))),
        fake_step("c", &[], false, |_| State::Todo("t".into()), Some(|_| Ok("c".into()))),
    ];
    let run = run_over(&steps, true);
    assert_eq!(run, [("a", "failed".to_string()), ("b", "skip a did not pass".to_string()), ("c", "applied".to_string())]);
    let plan = run_over(&steps, false);
    assert_eq!(plan, [("a", "todo t".to_string()), ("b", "todo after a".to_string()), ("c", "todo t".to_string())]);
}

#[test]
fn a_blocked_requirement_ends_a_run_before_anything_is_changed() {
    let steps = [
        fake_step("need", &[], false, |_| State::Blocked("missing".into(), Fix::person("do it")), None),
        fake_step("go", &[], false, |_| State::Todo("t".into()), Some(|_| panic!("a step changed the machine with a requirement unmet"))),
    ];
    assert_eq!(run_over(&steps, true), [("need", "blocked".to_string())]);
    // A plan goes on to say what the rest would do.
    assert_eq!(run_over(&steps, false).len(), 2);
}

#[test]
fn a_step_that_is_done_runs_again_only_when_it_is_meant_to_be_refreshed() {
    let steps = [
        fake_step("keep", &[], false, |_| State::Done("d".into()), Some(|_| panic!("a done step was applied"))),
        fake_step("again", &[], true, |_| State::Done("d".into()), Some(|_| Ok("redone".into()))),
    ];
    assert_eq!(run_over(&steps, true), [("keep", "done".to_string()), ("again", "applied".to_string())]);
    // A plan never applies anything.
    assert_eq!(run_over(&steps, false), [("keep", "done".to_string()), ("again", "done".to_string())]);
}

/// The real `distro` step over a throw-away name, through the one machine that may do that:
/// `CI_POOL_ROOTFS_FILE=<file> CI_POOL_IMPORT_DIR=<a tmp folder> cargo test --locked --bins
/// apply_distro -- --ignored`. It imports, asks the distro, and unregisters it.
#[test]
#[ignore = "imports and unregisters a distro: CI_POOL_ROOTFS_FILE and CI_POOL_IMPORT_DIR"]
fn apply_distro_imports_a_distro_that_is_not_there_and_answers() {
    let (file, base) = (std::env::var("CI_POOL_ROOTFS_FILE").unwrap(), std::env::var("CI_POOL_IMPORT_DIR").unwrap());
    let name = format!("{}{}", fake::SELFTEST, crate::util::now_ms() % 1_000_000);
    let mut c = ctx(facts(), Opts { distro: Some(name.clone()), rootfs: Some(file), distro_dir: Some(format!("{base}/{name}")), ..Opts::default() }, None);
    c.m = Box::new(fake::SelfTest::new(PathBuf::from(&base)));
    assert!(matches!(check_distro(&mut c), State::Todo(_)));
    let before = c.m.distros().len();
    let r = apply_distro(&mut c);
    let during = c.m.distros().len();
    fake::unregister_selftest(&name);
    println!("apply_distro: {r:?}; distros {before} -> {during} -> {}", c.m.distros().len());
    assert!(r.unwrap().contains("imported as"));
    assert_eq!(during, before + 1);
    assert_eq!(c.m.distros().len(), before);
}

#[test]
fn a_running_supervisor_is_looked_for_in_its_own_state_directory() {
    let mut c = ctx(facts(), Opts::default(), None);
    let home = c.home.display().to_string().replace('\\', "/");
    // The state directory is not beside the program.
    c.cfg.state_dir = "/elsewhere/state".into();
    let (lock, [drain, stop]) = supervisor_files(&c.cfg);
    assert_eq!((lock.as_str(), drain.as_str(), stop.as_str()), ("/elsewhere/state/ci-pool.lock", "/elsewhere/state/drain", "/elsewhere/state/stop"));
    // A first install with no config keeps the default beside the program.
    let fresh = ctx(facts(), Opts::default(), None);
    assert!(supervisor_files(&fresh.cfg).0.ends_with("/state/ci-pool.lock") && supervisor_files(&fresh.cfg).0.starts_with(&fresh.home.display().to_string().replace('\\', "/")));
    assert!(!home.is_empty());
}

// ---- the legacy distro, end to end, through a machine that is only a fake

fn legacy(text: &str) -> (Ctx, Calls) {
    let mut f = facts();
    f.distros = vec![("rocky10".into(), on('E', "/wsl/rocky10"))];
    let h = home();
    let path = format!("{h}/ci-pool.toml");
    scene(f, Opts { config: Some(path.clone()), ..Opts::default() }, &[(path.as_str(), text)]).unwrap()
}

#[test]
fn a_config_that_never_named_its_distro_keeps_rocky10_end_to_end() {
    for text in ["owners = [\"me\"]\n[wsl] # Linux runner settings\nuser = \"runner\"\n", "owners = [\"me\"]\r\n[ wsl ]\r\nuser = \"runner\"", "owners = [\"me\"]\nwsl = { user = \"runner\" }\n"] {
        let (mut c, calls) = legacy(text);
        assert!(c.named.pin && c.distro() == "rocky10", "{text}");
        assert!(matches!(check_config(&mut c), State::Todo(m) if m.contains("rocky10")));
        let r = apply_config(&mut c);
        assert!(r.is_ok(), "{r:?}");
        let log = calls.borrow().join("\n");
        assert!(log.contains("write_config "), "{log}");
        // What was written is the old file with the one key, and the install now says so.
        assert_eq!(c.cfg.wsl.distro, "rocky10");
        assert!(!c.named.pin);
        assert_eq!(plan::named_in(c.config_text.as_deref().unwrap()).as_deref(), Some("rocky10"));
    }
}

#[test]
fn a_pin_that_cannot_be_made_stops_the_run_before_the_program_is_replaced() {
    // The plan says so too.
    let (mut c, _) = legacy(LEGACY_TEXT);
    c.config_text = Some("owners = [\"me\"]\nwsl = 3\n".into());
    assert!(matches!(check_config(&mut c), State::Blocked(m, f) if m.contains("cannot be changed safely") && f.command.is_empty() && f.who == Who::Person));
    let e = apply_config(&mut c).unwrap_err();
    assert!(e.contains("was not changed") && e.contains("by hand"), "{e}");
    // A run: the config comes first; when it fails, nothing after it that needs it is applied.
    let (mut c, calls) = legacy(LEGACY_TEXT);
    let mut lines = Vec::new();
    let steps = [table().remove(5), table().remove(6)];
    assert_eq!((steps[0].id, steps[1].id), ("config", "binary"));
    // The config step does not pass, and the binary is never placed.
    c.config_text = Some("owners = [\"me\"]\nwsl = 3\n".into());
    for l in walk_over(&mut c, &steps, true, &mut |_, _| {}) {
        lines.push((l.id, matches!(l.state, State::Skip(_)), l.failed));
    }
    assert_eq!(lines, [("config", false, false), ("binary", true, false)]);
    assert!(!calls.borrow().iter().any(|l| l.starts_with("place_binary") || l.starts_with("write_config")), "{:?}", calls.borrow());
}

#[test]
fn the_config_is_written_before_the_program_is_placed_in_a_whole_run() {
    let (mut c, calls) = legacy(LEGACY_TEXT);
    let lines = walk(&mut c, true, &mut |_, _| {});
    assert!(!lines.is_empty());
    let log = calls.borrow().clone();
    let at = |what: &str| log.iter().position(|l| l.starts_with(what)).unwrap_or(usize::MAX);
    assert!(at("write_config") < at("place_binary"), "{log:?}");
}

#[test]
fn both_distros_and_no_running_install_to_say_which_asks_the_person_and_one_that_runs_answers() {
    let mut f = facts();
    f.distros = vec![("rocky10".into(), on('E', "/wsl/rocky10")), ("ci-pool".into(), on('E', "/ci-pool/distro/ci-pool"))];
    let h = home();
    let path = format!("{h}/ci-pool.toml");
    let o = || Opts { config: Some(path.clone()), ..Opts::default() };
    let e = scene(f.clone(), o(), &[(path.as_str(), LEGACY_TEXT)]).err().unwrap();
    assert!(e.contains("--distro rocky10") && e.contains("--distro ci-pool"), "{e}");
    // The install that is running says its distro in its status.json.
    let status = format!("{h}/state/status.json");
    let (c, _) = scene(f.clone(), o(), &[(path.as_str(), LEGACY_TEXT), (status.as_str(), "{\"distro\": \"rocky10\"}")]).unwrap();
    assert!(c.named.pin && c.distro() == "rocky10");
    assert!(c.choices.iter().any(|x| x.what == "distro" && x.why.contains("running install")));
    // Or the person says.
    let (c, _) = scene(f, Opts { distro: Some("ci-pool".into()), ..o() }, &[(path.as_str(), LEGACY_TEXT)]).unwrap();
    assert_eq!(c.distro(), "ci-pool");
}

// ---- one home, found again

#[test]
fn a_rerun_with_no_service_goes_on_in_the_home_an_earlier_run_made_and_says_so() {
    // The roomiest drive today is not the one the earlier run chose.
    let mut f = facts();
    f.drives = vec![('C', 900_000), ('D', 800_000), ('E', 300_000)];
    let there = format!("{}:/ci-pool/ci-pool.toml", 'E');
    let with_signs = |signs: Vec<(char, Vec<&'static str>)>| move |m: &mut Fake| m.signs = signs;
    let (c, _) = scene_with(f.clone(), Opts::default(), &[(there.as_str(), "owners = [\"me\"]\n")], with_signs(vec![('E', vec!["config", "program"])])).unwrap();
    assert_eq!(c.path, there);
    assert!(c.choices.iter().any(|x| x.what == "home" && x.value == there && x.why.contains("already on this machine")), "{:?}", c.choices);
    // A killed first run leaves a program, a state folder and a distro folder and no config: that is a home too, continued and said so.
    let (c, _) = scene_with(f.clone(), Opts::default(), &[], with_signs(vec![('E', vec!["program", "state", "distro"])])).unwrap();
    assert_eq!(c.path, there);
    assert!(c.choices.iter().any(|x| x.what == "home" && x.why.contains("part of an install") && x.why.contains("no config yet")), "{:?}", c.choices);
    // Found by its distro image alone (nothing else is left).
    f.distros = vec![("ci-pool".into(), format!("{}:{}", 'E', "\\ci-pool\\distro\\ci-pool"))];
    let (c, _) = scene(f.clone(), Opts::default(), &[]).unwrap();
    assert_eq!(c.path, there);
    // A machine with none of that picks the roomiest drive that is not the system drive.
    f.distros.clear();
    let (c, _) = scene(f.clone(), Opts::default(), &[]).unwrap();
    assert_eq!(c.path, format!("{}:/ci-pool/ci-pool.toml", 'D'));
    // Two homes (one only partial): stop and name both with what each holds.
    let e = scene_with(f, Opts::default(), &[], with_signs(vec![('E', vec!["config"]), ('D', vec!["state"])])).err().unwrap();
    assert!(e.contains("more than one") && e.contains(&format!("{}:/ci-pool (config)", 'E')) && e.contains(&format!("{}:/ci-pool (state)", 'D')), "{e}");
}

// ---- another account's install

fn other_accounts_service(path: &str) -> Ctx {
    scene_with(facts(), Opts::default(), &[(path, "owners = [\"me\"]\n[wsl]\ndistro = \"ci-pool\"\n")], |m| {
        m.service = Some(Some(path.to_string()));
        m.service_user = Some("S-1-5-21-1111".into());
        m.me = Some("S-1-5-21-2222".into());
    })
    .unwrap()
    .0
}

#[test]
fn a_service_another_account_installed_is_not_set_up_again_under_this_one() {
    let h = home();
    let path = format!("{h}/ci-pool.toml");
    let State::Blocked(why, fix) = check_installer(&mut other_accounts_service(&path)) else { panic!("not blocked") };
    assert!(why.contains("S-1-5-21-1111") && why.contains("S-1-5-21-2222"), "{why}");
    // Two real commands, no way to take the install over, and the person's to do.
    assert!(fix.command.is_empty() && fix.who == Who::Person && fix.note.contains("S-1-5-21-1111"), "{fix:?}");
    assert!(fix.note.contains("schtasks /Delete /TN ci-pool /F") && fix.note.contains("wsl --unregister") && !fix.note.contains("take-over") && !fix.note.contains("take over"), "{fix:?}");
    // The plan stops there (the distro is missing from this account's list and is not imported).
    let p = plan(&mut other_accounts_service(&path));
    assert_eq!(plan::exit_code(&p), 3);
    assert!(p.steps.iter().any(|s| s.id == "installer" && s.state == "blocked"));
    // The same account is no problem, and a task whose account is a name cannot be compared and is let through.
    let same = scene_with(facts(), Opts::default(), &[(path.as_str(), "owners = [\"me\"]\n")], |m| {
        m.service = Some(Some(path.clone()));
        m.service_user = Some("S-1-5-21-2222".into());
        m.me = Some("s-1-5-21-2222".into());
    })
    .unwrap()
    .0;
    assert!(matches!({ let mut s = same; check_installer(&mut s) }, State::Done(_)));
}

#[test]
fn a_whole_run_over_another_accounts_service_only_reads_and_writes_nothing() {
    let h = home();
    let path = format!("{h}/ci-pool.toml");
    for opts in [Opts::default(), Opts { prove: true, ..Opts::default() }, Opts { guest_only: false, no_task: true, ..Opts::default() }] {
        let (mut c, calls) = scene_with(facts(), opts, &[(path.as_str(), "owners = [\"me\"]\n[wsl]\ndistro = \"ci-pool\"\n")], |m| {
            m.service = Some(Some(path.clone()));
            m.service_user = Some("S-1-5-21-1111".into());
            m.me = Some("S-1-5-21-2222".into());
        })
        .unwrap();
        let before = c.m.read_file(&path);
        let lines = walk(&mut c, true, &mut |_, _| {});
        assert!(lines.iter().any(|l| l.id == "installer" && matches!(l.state, State::Blocked(..))));
        assert!(!lines.iter().any(|l| l.applied), "a step changed something");
        assert!(calls.borrow().is_empty(), "the run touched the machine: {:?}", calls.borrow());
        assert_eq!(c.m.read_file(&path), before);
    }
}

// ---- what is said, and what it asks

#[test]
fn options_that_cannot_apply_to_an_install_that_is_there_are_said_to_be_ignored() {
    let h = home();
    let path = format!("{h}/ci-pool.toml");
    let mut f = facts();
    f.distros = vec![("ci-pool".into(), format!("{h}/distro/ci-pool"))];
    let o = Opts { config: Some(path.clone()), home: Some(on('E', "/elsewhere")), distro: Some("other".into()), distro_dir: Some(on('E', "/img")), ..Opts::default() };
    let (c, _) = scene(f, o, &[(path.as_str(), "owners = [\"me\"]\n[wsl]\ndistro = \"ci-pool\"\n")]).unwrap();
    let ignored: Vec<&str> = c.choices.iter().filter(|x| x.what == "ignored").map(|x| x.value.as_str()).collect();
    assert_eq!(ignored, ["--home", "--distro", "--distro-dir"], "{:?}", c.choices);
    assert!(c.choices.iter().filter(|x| x.what == "ignored").all(|x| !x.why.is_empty()));
    assert_eq!(c.distro(), "ci-pool");
    // A first install has nothing to ignore.
    let (c, _) = scene(facts(), Opts { home: Some(h), distro: Some("mine".into()), ..Opts::default() }, &[]).unwrap();
    assert!(!c.choices.iter().any(|x| x.what == "ignored"));
}

fn config_step_fix(error: &str, sso: Option<&str>) -> Fix {
    let h = home();
    let path = format!("{h}/ci-pool.toml");
    let (mut c, _) = scene_with(facts(), Opts { config: Some(path.clone()), ..Opts::default() }, &[(path.as_str(), "owners = [\"acme\"]\n")], |m| {
        m.load_error = Some(error.into());
        m.sso = sso.map(str::to_string);
    })
    .unwrap();
    let steps = [table().remove(5)];
    assert_eq!(steps[0].id, "config");
    let lines = walk_over(&mut c, &steps, true, &mut |_, _| {});
    let State::Blocked(_, fix) = lines.into_iter().next().unwrap().state else { panic!("not blocked") };
    fix
}

#[test]
fn a_single_sign_on_refusal_makes_the_authorize_address_the_persons_fix() {
    let fix = config_step_fix("GET /user/repos: 403 Resource protected by organization SAML enforcement.", Some("https://github.com/orgs/acme/sso?authorization_request=ABC"));
    assert_eq!(fix.who, Who::Person);
    assert_eq!(fix.command, "Start-Process 'https://github.com/orgs/acme/sso?authorization_request=ABC'");
    assert!(fake::is_inert(&fix.command));
    // The words of an error are not where the address comes from: text that looks like the header is only text.
    let fix = config_step_fix("GET /x: 403 [x-github-sso: required; url=https://github.com/orgs/acme/sso?authorization_request=ABC]", None);
    assert!(!fix.command.contains("Start-Process"), "{fix:?}");
    // An address that is not on github.com, or that carries anything a shell reads, is never put in a command.
    for bad in ["https://github.com/a'|calc|echo'x", "https://evil.example/sso", "http://github.com/x", "https://github.com.evil.example/x", "https://github.com/a;b", "https://github.com/$(x)", "https://github.com/a`b", "javascript:alert(1)"] {
        let fix = config_step_fix("GET /x: 403", Some(bad));
        assert!(fix.command.is_empty() && fix.who == Who::Person && fix.note.contains("authorize the gh token") && fix.note.contains("settings"), "{bad}: {fix:?}");
    }
    // Any other failure keeps the step's own advice: run setup again, by the program's full path.
    let fix = config_step_fix("GET /x: 500", None);
    assert!(fix.command == "& '/prog/ci-pool.exe' setup" && !fix.note.is_empty(), "{fix:?}");
}

/// The command of a fix is the program by its full path, or one of the few tools a person already has.
fn is_one_command(cmd: &str) -> bool {
    fake::is_inert(cmd) && (cmd.starts_with("& '") || cmd.starts_with("schtasks ") || cmd.starts_with("gh ") || cmd.starts_with("wsl ") || cmd.starts_with("winget ") || cmd.starts_with("Start-Process '"))
}

#[test]
fn every_fix_in_every_plan_is_one_runnable_line_and_prose_is_a_note() {
    let mut scenes: Vec<Plan> = Vec::new();
    // Everything missing, gh logged out, not elevated, no room.
    let mut f = facts();
    f.gh = Gh::LoggedOut("no login".into());
    f.wsl = Wsl::Off("not installed".into());
    f.elevated = false;
    f.drives = vec![('C', 900_000), ('E', 100)];
    scenes.push(plan(&mut ctx(f.clone(), Opts { distro_dir: Some(on('E', "/img/ci-pool")), ..Opts::default() }, None)));
    f.gh = Gh::Missing;
    f.drives = vec![('C', 100), ('E', 100)];
    scenes.push(plan(&mut ctx(f, Opts { distro_dir: Some(on('E', "/img/ci-pool")), ..Opts::default() }, None)));
    scenes.push(plan(&mut ctx(facts(), Opts::default(), Some("owners = []\n"))));
    scenes.push(plan(&mut ctx(facts_not_elevated(), Opts::default(), None)));
    let mut seen = 0;
    for p in &scenes {
        for s in &p.steps {
            if let Some(fix) = &s.fix {
                seen += 1;
                assert!(fix.is_empty() || is_one_command(fix), "{}: {fix:?}", s.id);
                if fix.is_empty() {
                    assert_eq!(s.who, Some(Who::Person), "{}: no command, so it is the person's", s.id);
                    assert!(s.note.as_deref().is_some_and(|n| !n.is_empty()), "{}: no command and no words", s.id);
                }
            }
        }
    }
    assert!(seen > 10);
    // The free-space block of a drive with no other room has no command at all.
    let space = scenes[1].steps.iter().find(|s| s.id == "space").unwrap();
    assert_eq!((space.fix.as_deref(), space.who), (Some(""), Some(Who::Person)));
}

#[test]
fn a_value_from_outside_never_becomes_code_in_a_fix() {
    // The program, the config, the distro, the image folder: each hostile in turn, through the
    // real steps, and every command of the plan stays one inert line.
    for bad in fake::HOSTILE {
        let h = home();
        let cfg = format!("{h}/{bad}.toml");
        let mut f = facts();
        f.drives = vec![('C', 900_000), ('E', 100), ('D', 900_000)];
        let mk = |text: &'static str, o: Opts| {
            let (mut c, _) = scene_with(f.clone(), Opts { config: Some(cfg.clone()), ..o }, &[(cfg.as_str(), text)], |m| m.exe = format!("/p {bad}/ci-pool.exe")).unwrap();
            plan(&mut c)
        };
        let plans = [mk("owners = []\n", Opts::default()), mk("owners = [\"me\"]\n", Opts { distro_dir: Some(on('E', &format!("/{bad}"))), ..Opts::default() })];
        for p in &plans {
            for s in &p.steps {
                if let Some(cmd) = s.fix.as_deref().filter(|c| !c.is_empty()) {
                    assert!(is_one_command(cmd), "{bad}: {}: {cmd}", s.id);
                }
            }
        }
    }
    // A value that cannot be quoted at all (a line break) makes the fix words only.
    let h = home();
    let cfg = format!("{h}/ci-pool.toml");
    let (mut c, _) = scene_with(facts(), Opts { config: Some(cfg.clone()), ..Opts::default() }, &[(cfg.as_str(), "owners = []\n")], |m| m.exe = "/p\nq/ci-pool.exe".into()).unwrap();
    let p = plan(&mut c);
    let owners = p.steps.iter().find(|s| s.id == "owners").unwrap();
    assert_eq!(owners.fix.as_deref(), Some(""), "{owners:?}");
}

#[test]
fn what_a_step_does_to_the_machine_goes_through_the_machine() {
    let (mut c, calls) = legacy("owners = [\"me\"]\n[wsl]\ndistro = \"rocky10\"\n");
    assert!(apply_binary(&mut c).is_ok() && apply_win_runner(&mut c).is_ok() && apply_service(&mut c).is_ok() && apply_proof(&mut c).is_ok());
    let log = calls.borrow().join("\n");
    for want in ["place_binary ", "runner_update", "register_service ", "prove"] {
        assert!(log.contains(want), "{want} not in\n{log}");
    }
}

// ---- setup --guest-only

fn guest_scene(proto: Option<u32>) -> (Ctx, Calls) {
    guest_scene_with(proto, |_| {})
}

fn guest_scene_with(proto: Option<u32>, tune: impl FnOnce(&mut Fake)) -> (Ctx, Calls) {
    let mut f = facts();
    f.distros = vec![("ci-pool".into(), format!("{}/distro/ci-pool", home()))];
    f.running = Some(vec!["ci-pool".into()]);
    let h = home();
    let path = format!("{h}/ci-pool.toml");
    scene_with(f, Opts { config: Some(path.clone()), guest_only: true, ..Opts::default() }, &[(path.as_str(), "owners = [\"me\"]\n[wsl]\ndistro = \"ci-pool\"\n")], |m| {
        m.guest_proto = proto;
        tune(m);
    })
    .unwrap()
}

#[test]
fn guest_only_is_a_plan_of_one_step_that_changes_nothing_else() {
    let steps = guest_table();
    assert_eq!(steps.iter().map(|s| s.id).collect::<Vec<_>>(), ["installer", "guest-binary"]);
    assert_eq!(steps[1].fix, "setup --guest-only");
    let (mut c, _) = guest_scene(Some(wsl::PROTO));
    let p = plan_over(&mut c, &steps);
    assert_eq!(p.steps.len(), 2);
    // A real run through the fake machine: only the guest is touched.
    let (mut c, calls) = guest_scene(Some(wsl::PROTO));
    let lines = walk_guest(&mut c, &mut |_, _| {});
    assert_eq!(lines.len(), 2);
    assert!(matches!(&lines[1].state, State::Done(m) if m.contains(&format!("protocol {}", wsl::PROTO))), "{:?}", lines[1].state);
    let log = calls.borrow().join("\n");
    for never in ["write_config", "place_binary", "register_service", "prove", "import_distro", "fetch_rootfs", "runner_update", "terminate", "load_config"] {
        assert!(!log.contains(never), "--guest-only called {never}:\n{log}");
    }
    // The test build carries no Linux half: it keeps what is installed and writes nothing.
    assert!(!log.contains("root ci-pool /bin/sh -c"), "{log}");
}

/// The write command line, run with a stand-in for the Linux half that is not empty (the test
/// build's own is).
#[test]
fn the_linux_half_is_written_with_the_real_command_line_and_checked_after() {
    let (c, calls) = guest_scene_with(Some(wsl::PROTO), |m| m.image = vec![7u8; 4096]);
    assert!(guest_step(&*c.m, &c.cfg).unwrap().contains(&format!("{} (4 KB), protocol {}", c.cfg.wsl.bin, wsl::PROTO)));
    let log = calls.borrow().join("\n");
    let want = format!("root ci-pool /bin/sh -c set -e; mkdir -p \"$(dirname \"$0\")\"; cat > \"$0.new\"; chmod 755 \"$0.new\"; mv \"$0.new\" \"$0\" {}", c.cfg.wsl.bin);
    assert!(log.contains(&want), "{log}");
}

#[test]
fn the_linux_half_is_not_replaced_under_running_jobs_when_the_protocol_differs() {
    // Another protocol and jobs running: one line, nothing written.
    let (c, calls) = guest_scene_with(Some(wsl::PROTO + 1), |m| {
        m.image = vec![7u8; 16];
        m.jobs = true;
    });
    let e = guest_step(&*c.m, &c.cfg).unwrap_err();
    assert!(!e.contains('\n') && e.contains("jobs are running") && e.contains("run this again when no job runs"), "{e}");
    assert!(calls.borrow().is_empty(), "{:?}", calls.borrow());
    // The same protocol under running jobs is written (a rename: running jobs keep the old file).
    let (c, calls) = guest_scene_with(Some(wsl::PROTO), |m| {
        m.image = vec![7u8; 16];
        m.jobs = true;
    });
    assert!(guest_step(&*c.m, &c.cfg).is_ok() && !calls.borrow().is_empty());
    // Another protocol with nothing running is replaced; the new one must then answer, or it says so.
    let (c, calls) = guest_scene_with(Some(wsl::PROTO + 1), |m| m.image = vec![7u8; 16]);
    let e = guest_step(&*c.m, &c.cfg).unwrap_err();
    assert!(e.contains("was written but answers protocol") && !calls.borrow().is_empty(), "{e}");
}

#[test]
fn guest_only_fails_in_one_line_with_its_fix_when_the_guest_does_not_answer_as_needed() {
    for proto in [None, Some(wsl::PROTO + 1)] {
        let (mut c, _) = guest_scene(proto);
        let lines = walk_guest(&mut c, &mut |_, _| {});
        let State::Blocked(why, fix) = &lines[1].state else { panic!("{:?}", lines[1].state) };
        assert!(lines[1].failed && !why.contains('\n'), "{why}");
        assert_eq!(fix.command, "& '/prog/ci-pool.exe' setup --guest-only");
    }
    // An install that does not exist is not made by it.
    let h = home();
    let e = scene(facts(), Opts { home: Some(h), guest_only: true, ..Opts::default() }, &[]).err().unwrap();
    assert!(e.contains("--guest-only") && e.contains("no config"), "{e}");
}

/// The real machine cannot be made in a test build: its one constructor is `#[cfg(not(test))]`, its
/// field is private, and the only place that calls the constructor is the non-test `machine()`.
#[test]
fn no_test_can_make_the_real_machine() {
    let real = include_str!("../real.rs").replace("\r\n", "\n");
    assert!(real.contains(&["pub struct Real", "(());"].concat()), "the field of Real must stay private");
    assert_eq!(real.matches(&["Real", "(())"].concat()).count(), 2, "Real is made in one place");
    assert!(real.contains("#[cfg(not(test))]\n    pub fn new() -> Real {"));
    let setup = include_str!("../../setup.rs").replace("\r\n", "\n");
    assert!(setup.contains(&["#[cfg(not(test))]\nfn machine() -> Box<dyn machine::Machine> {\n    Box::new(real", "::Real::", "new())"].concat()));
    // No other file of the program names `Real`.
    let mut hits = Vec::new();
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut stack = vec![root];
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d).unwrap().flatten() {
            let p = e.path();
            if p.is_dir() {
                stack.push(p);
            } else if p.extension().is_some_and(|x| x == "rs") {
                let t = std::fs::read_to_string(&p).unwrap();
                let (a, b) = (["real", "::Real"].concat(), ["Real", "::new"].concat());
                if t.lines().filter(|l| !l.trim_start().starts_with("//")).any(|l| l.contains(&a) || l.contains(&b)) {
                    hits.push(p.file_name().unwrap().to_string_lossy().to_string());
                }
            }
        }
    }
    // The guard names it in the snippets it proves are refused.
    hits.retain(|h| h != "guard.rs");
    hits.sort();
    assert_eq!(hits, ["setup.rs"], "a file besides setup.rs names the real machine");
}

// ---- repairing a live pool does not cut its jobs

fn provision_scene(jobs: bool, conf_after: &str, terminate_error: Option<&str>) -> (Ctx, Calls) {
    provision_scene_with(jobs, conf_after, terminate_error, |_| {})
}

fn provision_scene_with(jobs: bool, conf_after: &str, terminate_error: Option<&str>, more: impl FnOnce(&mut Fake)) -> (Ctx, Calls) {
    let mut f = facts();
    f.distros = vec![("ci-pool".into(), format!("{}/distro/ci-pool", home()))];
    f.running = Some(vec!["ci-pool".into()]);
    let h = home();
    let path = format!("{h}/ci-pool.toml");
    let after = conf_after.to_string();
    let err = terminate_error.map(str::to_string);
    scene_with(f, Opts { config: Some(path.clone()), ..Opts::default() }, &[(path.as_str(), "owners = [\"me\"]\n[wsl]\ndistro = \"ci-pool\"\n")], move |m| {
        m.jobs = jobs;
        m.terminate_error = err;
        more(m);
        // The first read of /etc/wsl.conf is before the script, the second after it.
        m.root_seq = RefCell::new(vec![("cat /etc/wsl.conf".into(), vec!["[boot]\nsystemd=true\n".into(), after])]);
    })
    .unwrap()
}

#[test]
fn review_locked_supervisor_must_finish_even_when_jobs_cannot_be_ruled_out() {
    let (mut c, calls) = provision_scene_with(true, "changed", None, |m| {
        m.supervisor_runs = true;
        m.await_error = Some("still pending".into());
    });
    assert_eq!(apply_guest_setup(&mut c).unwrap_err(), "still pending");
    assert!(c.m.restart_pending(&c.cfg).is_some());
    assert!(calls.borrow().iter().any(|s| s.starts_with("await_restart ")));
    assert!(!calls.borrow().iter().any(|s| s.starts_with("terminate ")));
}

#[test]
fn the_distro_is_restarted_after_provisioning_only_when_its_wsl_conf_changed_and_no_job_runs() {
    let same = "[boot]\nsystemd=true\n";
    let changed = "[boot]\nsystemd=true\n[automount]\nenabled=false\n";
    let terminates = |calls: &Calls| calls.borrow().iter().filter(|l| l.starts_with("terminate")).count();
    // Nothing changed: no restart, and it says none is needed.
    let (mut c, calls) = provision_scene(false, same, None);
    let said = apply_guest_setup(&mut c).unwrap();
    assert!(said.contains("needs no restart") && terminates(&calls) == 0, "{said}");
    // Changed and idle: restarted.
    let (mut c, calls) = provision_scene(false, changed, None);
    let said = apply_guest_setup(&mut c).unwrap();
    assert!(said.contains("restarted") && terminates(&calls) == 1, "{said}");
    // Changed with jobs running: NOT restarted, and the command for later is said.
    let (mut c, calls) = provision_scene(true, changed, None);
    let said = apply_guest_setup(&mut c).unwrap();
    assert!(terminates(&calls) == 0 && said.contains("NOT restarted") && said.contains("pending") && said.contains("wsl --terminate ci-pool"), "{said}");
    // A restart that fails is a failure of the step with its reason, not a silent pass.
    let (mut c, _) = provision_scene(false, changed, Some("wsl --terminate ci-pool exited Some(1): boom"));
    let e = apply_guest_setup(&mut c).unwrap_err();
    assert!(e.contains("could not be restarted") && e.contains("boom"), "{e}");
}

#[test]
fn guest_only_does_not_touch_another_accounts_install_either() {
    let h = home();
    let path = format!("{h}/ci-pool.toml");
    let (mut c, calls) = scene_with(facts(), Opts { config: Some(path.clone()), guest_only: true, ..Opts::default() }, &[(path.as_str(), "owners = [\"me\"]\n[wsl]\ndistro = \"ci-pool\"\n")], |m| {
        m.service = Some(Some(path.clone()));
        m.service_user = Some("S-1-5-21-1111".into());
        m.me = Some("S-1-5-21-2222".into());
        m.image = vec![1; 8];
        m.guest_proto = Some(wsl::PROTO + 1);
    })
    .unwrap();
    let lines = walk_guest(&mut c, &mut |_, _| {});
    assert!(matches!(lines[0].state, State::Blocked(..)) && lines.len() == 1 && calls.borrow().is_empty(), "{:?}", calls.borrow());
}

// ---- fail closed over another account's install

fn probe_scene(probe: Probe, resolve: Vec<(String, String)>) -> (Ctx, Calls) {
    let h = home();
    let path = format!("{h}/ci-pool.toml");
    let probe = match probe {
        Probe::Present { user, problem, .. } => Probe::Present { config: Some(path.clone()), user, problem },
        other => other,
    };
    scene_with(facts(), Opts::default(), &[(path.as_str(), "owners = [\"me\"]\n[wsl]\ndistro = \"ci-pool\"\n")], move |m| {
        m.probe = Some(probe);
        m.resolve = resolve;
        m.me = Some("S-1-5-21-2222".into());
    })
    .map(|(mut c, calls)| {
        c.path = path;
        (c, calls)
    })
    .unwrap()
}

#[test]
fn a_service_that_cannot_be_seen_is_not_taken_as_none_and_the_run_only_reads() {
    let name = |u: &str| Probe::Present { config: None, user: Some(u.into()), problem: None };
    for (what, probe, resolve) in [
        ("the query failed", Probe::Unknown("schtasks /Query exited Some(1) (access denied): ERROR: Access is denied.".into()), vec![]),
        ("a task with no account", Probe::Present { config: Some("x".into()), user: None, problem: None }, vec![]),
        ("an account written as a name that does not resolve", name("HOST\\someone"), vec![]),
        ("a name that resolves to another account", name("HOST\\someone"), vec![("HOST\\someone".to_string(), "S-1-5-21-1111".to_string())]),
    ] {
        let (mut c, calls) = probe_scene(probe, resolve);
        assert!(!matches!(c.owner, Owner::None | Owner::Ours), "{what}: {:?}", c.owner);
        let State::Blocked(why, fix) = check_installer(&mut c) else { panic!("{what}: not blocked") };
        assert!(!why.is_empty() && fix.who == Who::Person, "{what}: {fix:?}");
        if matches!(c.owner, Owner::Unknown(_)) {
            assert!(fix.command.starts_with("& '") && fix.command.ends_with(" setup"), "{what}: {}", fix.command);
            assert!(fix.note.contains("elevated") && fix.note.contains("same") == false || fix.note.contains("elevated"), "{what}");
        }
        let lines = walk(&mut c, true, &mut |_, _| {});
        assert!(!lines.iter().any(|l| l.applied) && calls.borrow().is_empty(), "{what}: the run changed something: {:?}", calls.borrow());
        assert_eq!(plan::exit_code(&plan(&mut probe_scene(Probe::Unknown("x".into()), vec![]).0)), 3);
    }
    // An account written as a name that resolves to ours is ours; a query that said "not found" is none.
    let (mut c, _) = probe_scene(name("HOST\\me"), vec![("HOST\\me".to_string(), "S-1-5-21-2222".to_string())]);
    assert_eq!(c.owner, Owner::Ours);
    assert!(matches!(check_installer(&mut c), State::Done(_)));
    let (mut c, _) = probe_scene(Probe::Absent, vec![]);
    assert_eq!(c.owner, Owner::None);
    assert!(matches!(check_installer(&mut c), State::Done(_)));
}

#[test]
fn a_home_found_by_its_signs_with_a_live_supervisor_is_never_written_to() {
    let mut f = facts();
    f.drives = vec![('C', 900_000), ('E', 300_000)];
    let signs = vec![('E', vec!["program", "state"])];
    let there = format!("{}:/ci-pool/ci-pool.toml", 'E');
    let alive = |a: bool| {
        let signs = signs.clone();
        scene_with(f.clone(), Opts::default(), &[(there.as_str(), "owners = [\"me\"]\n[wsl]\ndistro = \"ci-pool\"\n")], move |m| {
            m.signs = signs;
            m.alive = a;
        })
        .unwrap()
    };
    let (mut c, calls) = alive(true);
    assert_eq!(c.path, there);
    let State::Blocked(why, fix) = check_installer(&mut c) else { panic!("not blocked") };
    assert!(why.contains("looks alive") && fix.who == Who::Person, "{why}");
    let lines = walk(&mut c, true, &mut |_, _| {});
    assert!(!lines.iter().any(|l| l.applied) && calls.borrow().is_empty(), "{:?}", calls.borrow());
    // The same home with nothing alive in it is continued.
    let (mut c, _) = alive(false);
    assert!(matches!(check_installer(&mut c), State::Done(_)));
}

// ---- a restart of the distro that waits for it to be idle is kept, done and named

#[test]
fn a_restart_left_pending_is_recorded_and_remembered_by_a_second_run_and_done_when_idle() {
    let same = "[boot]\nsystemd=true\n";
    let changed = "[boot]\nsystemd=true\n[automount]\nenabled=false\n";
    // Changed under jobs: recorded with the reason.
    let (mut c, calls) = provision_scene(true, changed, None);
    let said = apply_guest_setup(&mut c).unwrap();
    assert!(said.contains("recorded in the state folder") && said.contains("supervisor does it"), "{said}");
    assert!(c.m.restart_pending(&c.cfg).is_some_and(|(_, why)| why.contains("wsl.conf changed")));
    assert!(calls.borrow().iter().any(|l| l.starts_with("note_restart_pending")) && !calls.borrow().iter().any(|l| l.starts_with("terminate")));
    // Run again: nothing changed this time, but it is still pending: it says so, and does not say none is needed.
    let (mut c2, _) = provision_scene(true, same, None);
    let pending = c.m.restart_pending(&c.cfg).unwrap();
    c2.m.note_restart_pending(&c2.cfg, &pending.1).unwrap();
    let said = apply_guest_setup(&mut c2).unwrap();
    assert!(said.contains("pending") && !said.contains("needs no restart"), "{said}");
    // Idle now: restarted, and the marker is removed.
    let (mut c3, calls) = provision_scene(false, same, None);
    c3.m.note_restart_pending(&c3.cfg, "wsl.conf changed; jobs were running").unwrap();
    let said = apply_guest_setup(&mut c3).unwrap();
    assert!(said.contains("restarted") && c3.m.restart_pending(&c3.cfg).is_none(), "{said}");
    assert!(calls.borrow().iter().any(|l| l.starts_with("terminate")) && calls.borrow().iter().any(|l| l == "clear_restart_pending"));
}

#[test]
fn a_registered_distro_with_its_import_marker_still_there_loses_the_stale_marker() {
    let mut f = facts();
    let image = format!("{}/distro/ci-pool", home());
    f.distros = vec![("ci-pool".into(), image.clone())];
    f.running = Some(vec!["ci-pool".into()]);
    let h = home();
    let path = format!("{h}/ci-pool.toml");
    let marker = format!("{image}/{}", crate::setup::rootfs::IN_PROGRESS);
    let (mut c, calls) = scene(f, Opts { config: Some(path.clone()), ..Opts::default() }, &[(path.as_str(), "owners = [\"me\"]\n[wsl]\ndistro = \"ci-pool\"\n"), (marker.as_str(), &crate::setup::rootfs::marker_text("ci-pool"))]).unwrap();
    let said = apply_distro(&mut c).unwrap();
    assert!(said.contains("stale marker") && !c.m.is_file(&marker), "{said}");
    assert!(calls.borrow().iter().any(|l| l.starts_with("remove_import_marker")) && !calls.borrow().iter().any(|l| l.starts_with("import_distro")));
    // The marker of another distro's import is not ours to remove.
    let (mut c, calls) = scene(c.f.clone(), Opts { config: Some(path.clone()), ..Opts::default() }, &[(path.as_str(), "owners = [\"me\"]\n[wsl]\ndistro = \"ci-pool\"\n"), (marker.as_str(), &crate::setup::rootfs::marker_text("other"))]).unwrap();
    assert!(!apply_distro(&mut c).unwrap().contains("stale") && c.m.is_file(&marker) && !calls.borrow().iter().any(|l| l.starts_with("remove_import_marker")));
}

#[test]
fn a_gh_that_is_not_on_path_is_written_to_the_config_once_and_the_plan_says_who_needs_an_elevation() {
    let h = home();
    let path = format!("{h}/ci-pool.toml");
    let text = "owners = [\"me\"]\n[wsl]\ndistro = \"ci-pool\"\n";
    let gh = "//host/my tools/gh.exe";
    let o = Opts { config: Some(path.clone()), gh: Some(gh.into()), ..Opts::default() };
    let (mut c, calls) = scene(facts(), o.clone(), &[(path.as_str(), text)]).unwrap();
    assert!(matches!(check_config(&mut c), State::Todo(m) if m.contains("gh path")), "a config without the gh is to be changed");
    let said = apply_config(&mut c).unwrap();
    assert!(said.contains("gh = "), "{said}");
    let written = c.m.read_file(&path).unwrap();
    assert!(written.contains("[host]") && written.contains("my tools/gh.exe") && written.contains("distro = \"ci-pool\""), "{written}");
    assert!(calls.borrow().iter().any(|l| l.starts_with("write_config")));
    // The same path again changes nothing and writes nothing.
    let (mut c, calls) = scene(facts(), o.clone(), &[(path.as_str(), written.as_str())]).unwrap();
    assert!(matches!(check_config(&mut c), State::Done(_)));
    apply_config(&mut c).unwrap();
    assert!(!calls.borrow().iter().any(|l| l.starts_with("write_config")), "{:?}", calls.borrow());
    // A shell that is not elevated is told up front which step needs it, and the exact line (with the gh it was given).
    let (c, _) = scene(facts_not_elevated(), o.clone(), &[(path.as_str(), text)]).unwrap();
    let e = c.choices.first().unwrap();
    assert_eq!((e.what.as_str(), e.value.as_str()), ("elevated", "no"));
    assert!(e.why.contains("`service`") && e.why.contains("--gh '//host/my tools/gh.exe'") && e.why.contains("& '"), "{}", e.why);
    let (c, _) = scene(facts(), o, &[(path.as_str(), text)]).unwrap();
    assert_eq!((c.choices[0].what.as_str(), c.choices[0].value.as_str()), ("elevated", "yes"));
}

#[test]
fn the_last_line_of_a_run_is_the_installed_program_quoted_and_nothing_when_it_is_not_there() {
    let h = home();
    let path = format!("{h}/ci-pool.toml");
    let exe = format!("{h}/ci-pool.exe");
    let text = "owners = [\"me\"]\n[wsl]\ndistro = \"ci-pool\"\n";
    let o = Opts { config: Some(path.clone()), ..Opts::default() };
    let (c, _) = scene(facts(), o.clone(), &[(path.as_str(), text)]).unwrap();
    assert_eq!(c.program_line(), None);
    let (c, _) = scene(facts(), o, &[(path.as_str(), text), (exe.as_str(), "x")]).unwrap();
    let line = c.program_line().unwrap();
    assert!(line.starts_with("program: '") && line.ends_with("/ci-pool.exe'"), "{line}");
    assert_eq!(fix::quoted("//h/it's/ci-pool.exe").unwrap(), "'//h/it''s/ci-pool.exe'");
}

#[test]
fn the_gh_setup_was_given_is_the_gh_its_facts_and_its_config_load_run() {
    let h = home();
    let path = format!("{h}/ci-pool.toml");
    let gh = "//host/tools/gh.exe";
    let o = Opts { config: Some(path.clone()), gh: Some(gh.into()), ..Opts::default() };
    let (mut c, calls) = scene(facts(), o, &[(path.as_str(), "owners = [\"me\"]\n[wsl]\ndistro = \"ci-pool\"\n")]).unwrap();
    assert!(calls.borrow().iter().any(|l| l == &format!("facts gh={gh}")), "the facts ran another gh: {:?}", calls.borrow());
    let _ = apply_config(&mut c);
    assert!(calls.borrow().iter().any(|l| l.starts_with("load_config") && l.ends_with(&format!("gh={gh}"))), "{:?}", calls.borrow());
    // Without --gh nothing but the bare name is run.
    let (_, calls) = scene(facts(), Opts { config: Some(path.clone()), ..Opts::default() }, &[(path.as_str(), "owners = [\"me\"]\n")]).unwrap();
    assert!(!calls.borrow().iter().any(|l| l.starts_with("facts")));
    // Without --gh, the gh the config being updated names is the one the facts and the config load run.
    let pinned = "//host/tools/gh/gh.exe";
    let text = format!("owners = [\"me\"]\n[host]\ngh = \"{pinned}\"\n[wsl]\ndistro = \"ci-pool\"\n");
    let (mut c, calls) = scene(facts(), Opts { config: Some(path.clone()), ..Opts::default() }, &[(path.as_str(), text.as_str())]).unwrap();
    assert!(calls.borrow().iter().any(|l| l == &format!("facts gh={pinned}")), "{:?}", calls.borrow());
    let _ = apply_config(&mut c);
    assert!(calls.borrow().iter().any(|l| l.starts_with("load_config") && l.ends_with(&format!("gh={pinned}"))), "{:?}", calls.borrow());
}

#[test]
fn a_gh_unpacked_in_the_temporary_folder_is_copied_into_the_home_and_the_copy_is_pinned() {
    let h = home();
    let path = format!("{h}/ci-pool.toml");
    let temp_gh = "//host/scratch/temp/gh-1/gh/bin/gh.exe";
    let text = "owners = [\"me\"]\n[wsl]\ndistro = \"ci-pool\"\n";
    let o = Opts { config: Some(path.clone()), gh: Some(temp_gh.into()), ..Opts::default() };
    let (mut c, calls) = scene(facts(), o.clone(), &[(path.as_str(), text), (temp_gh, "gh")]).unwrap();
    let copy = format!("{h}/tools/gh/gh.exe");
    assert!(matches!(check_config(&mut c), State::Todo(m) if m.contains("copies the gh")));
    apply_config(&mut c).unwrap();
    assert!(calls.borrow().iter().any(|l| l == &format!("copy_file {temp_gh} {copy}")), "{:?}", calls.borrow());
    let written = c.m.read_file(&path).unwrap();
    assert!(written.contains("tools/gh/gh.exe") && !written.contains("temp"), "{written}");
    assert!(c.m.is_file(&copy));
    // Run again with another unpacked copy: the pinned path stays, and a copy that is there is Done.
    let (mut c, _) = scene(facts(), o, &[(path.as_str(), written.as_str()), (temp_gh, "gh"), (copy.as_str(), "gh")]).unwrap();
    assert!(matches!(check_config(&mut c), State::Done(_)));
    assert!(plan::under_dir("//host/scratch/temp/x", "//host/scratch/temp") && !plan::under_dir("//host/scratch/temporary/x", "//host/scratch/temp"));
}

#[test]
fn when_no_drive_could_be_read_setup_says_so_and_takes_home() {
    let mut f = facts();
    f.drives = vec![];
    f.skipped = vec![('C', "its bus type could not be read".into()), ('E', "its bus type could not be read".into())];
    let e = scene(f.clone(), Opts::default(), &[]).err().expect("no drive: no home chosen");
    assert!(e.contains("--home DIR") && e.contains("C: (its bus type could not be read)") && e.contains("does not guess"), "{e}");
    // With --home it goes on, on the folder named, and takes the free space of that drive from the machine.
    let h = home();
    let (c, _) = scene(f, Opts { home: Some(h.clone()), ..Opts::default() }, &[]).unwrap();
    assert!(c.choices.iter().any(|ch| ch.what == "home" && ch.why == "--home"));
}

#[test]
fn a_gh_under_the_short_form_of_the_temporary_folder_is_still_under_it() {
    let h = home();
    let path = format!("{h}/ci-pool.toml");
    let short = "//host/SCRATC~1/temp/gh-2/gh/bin/gh.exe";
    let o = Opts { config: Some(path.clone()), gh: Some(short.into()), ..Opts::default() };
    let (mut c, calls) = scene(facts(), o, &[(path.as_str(), "owners = [\"me\"]\n[wsl]\ndistro = \"ci-pool\"\n"), (short, "gh")]).unwrap();
    apply_config(&mut c).unwrap();
    assert!(calls.borrow().iter().any(|l| l == &format!("copy_file {short} {h}/tools/gh/gh.exe")), "{:?}", calls.borrow());
}

#[test]
fn every_step_that_writes_into_or_stops_the_distro_waits_for_the_program_to_be_in_place() {
    let steps = table();
    for id in ["distro", "guest-binary", "volume", "runner-package", "guest-setup", "guest-config"] {
        let s = steps.iter().find(|s| s.id == id).unwrap();
        assert!(s.needs.contains(&"binary"), "{id} writes into or stops the distro and does not wait for `binary`: {:?}", s.needs);
    }
}

#[test]
fn a_program_that_could_not_be_placed_ends_everything_that_touches_the_distro() {
    let h = home();
    let path = format!("{h}/ci-pool.toml");
    let mut f = facts();
    f.distros = vec![("ci-pool".into(), format!("{h}/distro/ci-pool"))];
    f.running = Some(vec!["ci-pool".into()]);
    let (mut c, calls) = scene(f, Opts { config: Some(path.clone()), ..Opts::default() }, &[(path.as_str(), "owners = [\"me\"]\n[wsl]\ndistro = \"ci-pool\"\n")]).unwrap();
    let mut steps = table();
    let binary = steps.iter_mut().find(|s| s.id == "binary").unwrap();
    binary.check = |_| State::Todo("copies this program".into());
    binary.apply = Some(|_| Err("the supervisor did not leave".into()));
    let lines = walk_over(&mut c, &steps, true, &mut |_, _| {});
    let state = |id: &str| lines.iter().find(|l| l.id == id).map(|l| l.state.clone()).unwrap();
    assert!(matches!(state("binary"), State::Blocked(..)));
    for id in ["distro", "guest-binary", "volume", "runner-package", "guest-setup", "guest-config", "service", "proof"] {
        assert!(matches!(state(id), State::Skip(_)), "{id}: {:?}", state(id));
    }
    let said = calls.borrow().join("\n");
    assert!(!said.contains("terminate") && !said.contains("guest_sync") && !said.contains("import_distro"), "{said}");
}

#[test]
fn while_a_supervisor_runs_setup_leaves_the_marker_waits_for_it_and_never_stops_the_distro_itself() {
    let changed = "[boot]\nsystemd=true\n[automount]\nenabled=false\n";
    let terminates = |calls: &Calls| calls.borrow().iter().filter(|l| l.starts_with("terminate")).count();
    // The supervisor restarts it: the step passes and says who did.
    let (mut c, calls) = provision_scene_with(false, changed, None, |m| m.supervisor_runs = true);
    let said = apply_guest_setup(&mut c).unwrap();
    assert!(said.contains("restarted by the supervisor") && terminates(&calls) == 0, "{said}");
    assert!(calls.borrow().iter().any(|l| l.starts_with("note_restart_pending")) && calls.borrow().iter().any(|l| l.starts_with("await_restart")));
    // It does not within the wait: blocked with what it says it waits for, the marker stays, nothing was stopped.
    let (mut c, calls) = provision_scene_with(false, changed, None, |m| {
        m.supervisor_runs = true;
        m.await_error = Some("the restart is pending: someone has a shell in the distro (1 command)".into());
    });
    let e = apply_guest_setup(&mut c).unwrap_err();
    assert!(e.starts_with("the restart is pending: someone has a shell"), "{e}");
    assert!(terminates(&calls) == 0 && calls.borrow().iter().any(|l| l.starts_with("note_restart_pending")), "{:?}", calls.borrow());
}

#[test]
fn without_a_supervisor_setup_stops_the_distro_and_a_refusal_of_that_stop_is_said_and_leaves_the_restart_pending() {
    let changed = "[boot]\nsystemd=true\n[automount]\nenabled=false\n";
    let (mut c, calls) = provision_scene(false, changed, Some("3 command(s) of someone else run in the distro: it is not stopped"));
    let e = apply_guest_setup(&mut c).unwrap_err();
    assert!(e.contains("3 command(s) of someone else run in the distro") && e.contains("stays pending"), "{e}");
    assert!(c.m.restart_pending(&c.cfg).is_some(), "the refused stop is not forgotten");
    assert!(calls.borrow().iter().any(|l| l.starts_with("terminate")));
    // The stop that goes through clears the marker it wrote first.
    let (mut c, _) = provision_scene(false, changed, None);
    apply_guest_setup(&mut c).unwrap();
    assert!(c.m.restart_pending(&c.cfg).is_none());
}

/// One run of `setup` over a machine that is only what the test says: its exit code and every line it printed.
fn ran(guest: bool, o: Opts, tune: impl FnOnce(&mut Fake)) -> (i32, Vec<String>) {
    let mut f = facts();
    f.distros = vec![("ci-pool".into(), format!("{}/distro/ci-pool", home()))];
    let mut fk = Fake::new(f);
    tune(&mut fk);
    let mut out: Vec<String> = Vec::new();
    let code = if guest {
        crate::setup::run_guest_only(o, Box::new(fk), &mut |l| out.push(l.to_string()))
    } else {
        crate::setup::run_over(o, Box::new(fk), &|_| 0, &mut |l| out.push(l.to_string()))
    };
    (code, out)
}

#[test]
fn setup_restarts_before_closing_on_placement_and_dependent_step_failures() {
    for failed_copy in [true, false] {
        let h = home();
        let mut f = Fake::new(facts());
        f.facts.distros = vec![("ci-pool".into(), format!("{h}/distro/ci-pool"))];
        f.files.borrow_mut().push((format!("{h}/ci-pool.exe"), "installed".into()));
        f.placement_error = failed_copy.then(|| "copy failed".into());
        let out = Rc::new(RefCell::new(Vec::new()));
        f.restart_log = Some(out.clone());
        f.bring_up = Err("restart access denied".into());
        let opts = Opts { home: Some(h), ..Opts::default() };
        let code = crate::setup::run_over(opts, Box::new(f), &|_| 0, &mut |l| out.borrow_mut().push(l.to_string()));
        let lines = out.borrow();
        assert_eq!(code, 1, "{lines:?}");
        let blocked = lines.iter().position(|l| l.starts_with("blocked: ")).unwrap();
        let step = if failed_copy { "binary" } else { "guest-binary" };
        assert!(lines[blocked].starts_with(&format!("blocked: {step}:")), "{lines:?}");
        let attempt = lines.iter().position(|l| l == "service restart").unwrap();
        let failure = lines.iter().position(|l| l.starts_with("FAIL service:") && l.contains("restart access denied") && l.contains("schtasks /Run /TN ci-pool"));
        assert!(failure.is_some_and(|i| attempt < i && i < blocked), "{lines:?}");
        assert_eq!(lines.iter().filter(|l| l.starts_with("blocked: ")).count(), 1);
        if failed_copy {
            assert_eq!(blocked, lines.len() - 1);
        } else {
            assert!(lines.last().unwrap().starts_with("program: '"), "{lines:?}");
        }
    }
}

#[test]
fn every_way_a_run_exits_with_one_has_a_blocked_line_and_the_guest_only_run_too() {
    let h = home();
    let bad_gh = || Opts { gh: Some("rel\\gh.exe".into()), home: Some(h.clone()), ..Opts::default() };
    let guest = |o: Opts| Opts { guest_only: true, ..o };
    let mut paths: Vec<(&str, (i32, Vec<String>))> = vec![
        ("a run whose options cannot be read", ran(false, bad_gh(), |_| {})),
        ("a guest-only run whose options cannot be read", ran(true, guest(bad_gh()), |_| {})),
        ("a requirement that is not met", ran(false, Opts { home: Some(h.clone()), ..Opts::default() }, |m| m.facts.gh = Gh::Missing)),
        ("a step that fails", ran(false, Opts { home: Some(h.clone()), ..Opts::default() }, |m| m.load_error = Some("the config does not read".into()))),
        ("a guest that does not answer", ran(true, guest(Opts { home: Some(h.clone()), ..Opts::default() }), |_| {})),
    ];
    paths.push(("another account's install", ran(true, guest(Opts { home: Some(h.clone()), ..Opts::default() }), |m| {
        m.service = Some(Some("/else/ci-pool.toml".into()));
        m.service_user = Some("S-1-5-21-1111".into());
        m.me = Some("S-1-5-21-2222".into());
    })));
    for (what, (code, out)) in &paths {
        assert_eq!(*code, 1, "{what}: {out:?}");
        assert!(out.iter().any(|l| l.starts_with("blocked: ")), "{what} exits 1 and says no `blocked:` line: {out:?}");
    }
    // The doctor finding problems after every step passed is its own line, whatever the lines before it.
    let done = vec![Line { id: "binary", state: State::Done("ok".into()), applied: true, failed: false }];
    assert_eq!(crate::setup::verdict(false, false, "x", true, true, "cp", true, &[]).0, 1);
    assert!(crate::setup::closing_lines(&done, None, 3).iter().any(|l| l.starts_with("blocked: doctor: 3 problem(s)")));
}

#[test]
fn a_wsl_conf_that_cannot_be_read_fails_the_step_with_the_reason_and_is_not_taken_for_one_that_needs_no_restart() {
    let (mut c, calls) = provision_scene_with(false, "[boot]\nsystemd=true\n", None, |m| m.root_fails = vec![("cat /etc/wsl.conf".into(), "cat: /etc/wsl.conf: Permission denied".into())]);
    let e = apply_guest_setup(&mut c).unwrap_err();
    assert!(e.contains("/etc/wsl.conf could not be read in ci-pool") && e.contains("Permission denied") && !e.contains("needs no restart"), "{e}");
    assert!(!calls.borrow().iter().any(|l| l.starts_with("terminate") || l.starts_with("note_restart_pending")), "nothing was decided on what could not be read");
}

#[test]
fn a_list_of_running_distros_that_did_not_come_is_unknown_and_the_probes_say_they_could_not_look() {
    use crate::setup::prereq::running_distros;
    let said = |code: Option<i32>, text: &str| running_distros(Some((true, code, text.to_string())));
    assert_eq!(said(Some(0), "\u{feff}ci-pool\r\n\r\nrocky10\n"), Some(vec!["ci-pool".to_string(), "rocky10".to_string()]));
    assert_eq!(said(Some(0), ""), Some(vec![]), "nothing runs");
    assert_eq!(said(Some(1), "The Windows Subsystem for Linux has no installed distributions."), None, "a failed command's words are not names of distros");
    assert_eq!(said(None, "program timed out"), None);
    assert_eq!(running_distros(None), None);
    // The probes of a distro that exists say that they could not look, not that nothing runs.
    let mut f = facts();
    f.distros = vec![("ci-pool".into(), format!("{}/distro/ci-pool", home()))];
    f.running = None;
    let h = home();
    let path = format!("{h}/ci-pool.toml");
    let (mut c, _) = scene(f, Opts { config: Some(path.clone()), ..Opts::default() }, &[(path.as_str(), "owners = [\"me\"]\n[wsl]\ndistro = \"ci-pool\"\n")]).unwrap();
    for state in [check_volume(&mut c), check_runner(&mut c), check_guest_binary(&mut c)] {
        let State::Todo(why) = state else { panic!("{state:?}") };
        assert!(why.contains("did not answer") && why.contains("not known whether ci-pool runs") && !why.contains("is not running"), "{why}");
    }
}

#[test]
fn a_drive_that_does_not_answer_when_searched_for_an_earlier_install_blocks_setup_by_name_and_a_home_given_skips_the_search() {
    let silent = |m: &mut Fake| m.silent = vec!['E'];
    let e = scene_with(facts(), Opts::default(), &[], silent).err().expect("setup does not guess");
    assert!(e.contains("the drive E: did not answer within 5 seconds") && e.contains("--home DIR") && e.contains("--config FILE"), "{e}");
    // The search is not made when the person names where the home goes.
    let h = home();
    assert!(scene_with(facts(), Opts { home: Some(h), ..Opts::default() }, &[], silent).is_ok());
}

// ---- a registered task that would not bring the pool back

const BOOT_ONLY_TASK: &str = "<Task><Principals><Principal><UserId>S-1-5-21-me</UserId></Principal></Principals><Settings><MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy></Settings><Triggers><BootTrigger /></Triggers></Task>";

/// An install whose service is registered with `xml` as its definition, run by the account that runs setup.
fn task_scene(xml: &str, o: Opts, elevated: bool) -> (Ctx, Calls, Rc<RefCell<Option<String>>>) {
    let h = home();
    let path = format!("{h}/ci-pool.toml");
    let mut f = facts();
    f.elevated = elevated;
    let shared = Rc::new(RefCell::new(Some(xml.to_string())));
    let held = shared.clone();
    let (c, calls) = scene_with(f, Opts { config: Some(path.clone()), ..o }, &[(path.as_str(), "owners = [\"me\"]\n")], |m| {
        m.service = Some(Some(path.clone()));
        m.service_user = Some("S-1-5-21-me".into());
        m.task_xml = held;
    })
    .unwrap();
    (c, calls, shared)
}

#[test]
fn a_task_with_only_a_boot_trigger_is_written_again_and_then_passes_what_doctor_checks() {
    let (mut c, calls, xml) = task_scene(BOOT_ONLY_TASK, Opts::default(), true);
    assert!(crate::setup::restart_problem(xml.borrow().as_deref().unwrap()).is_some());
    let State::Todo(what) = check_service(&mut c) else { panic!("a task with no repeating trigger is work to do") };
    assert!(what.contains("no repeating trigger") && what.contains("not stopped"), "{what}");
    assert!(plan(&mut c).steps.iter().any(|s| s.id == "service" && s.state == "todo"));
    apply_service(&mut c).unwrap();
    assert!(calls.borrow().iter().any(|l| l.starts_with("register_service ") && l.ends_with("start=true")), "{:?}", calls.borrow());
    assert_eq!(crate::setup::restart_problem(xml.borrow().as_deref().unwrap()), None, "what setup writes passes the check doctor makes");
}

#[test]
fn every_fault_restart_problem_names_is_work_for_setup() {
    let sound = crate::setup::task_xml(Path::new("/p/ci-pool.exe"), "/p/c.toml", Path::new("/p"), "S-1-5-21-me");
    let (mut c, _, _) = task_scene(&sound, Opts::default(), true);
    assert!(matches!(check_service(&mut c), State::Done(_)), "a sound task is left alone");
    for bad in [sound.replace("PT5M", "PT1H"), sound.replace("<Enabled>true</Enabled>", "<Enabled>false</Enabled>"), sound.replace("IgnoreNew", "StopExisting"), sound.replace("<Interval>PT5M</Interval>", "")] {
        let (mut c, _, _) = task_scene(&bad, Opts::default(), true);
        assert!(matches!(check_service(&mut c), State::Todo(_)), "{bad}");
    }
}

#[test]
fn a_sound_task_is_not_written_again() {
    let sound = crate::setup::task_xml(Path::new("/p/ci-pool.exe"), "/p/c.toml", Path::new("/p"), "S-1-5-21-me");
    let (mut c, calls, _) = task_scene(&sound, Opts::default(), true);
    assert!(matches!(check_service(&mut c), State::Done(_)));
    assert!(plan(&mut c).steps.iter().any(|s| s.id == "service" && s.state == "done"));
    assert!(!calls.borrow().iter().any(|l| l.starts_with("register_service")), "{:?}", calls.borrow());
}

#[test]
fn a_faulty_task_is_blocked_without_an_elevated_prompt_and_left_alone_with_no_task() {
    let (mut c, _, _) = task_scene(BOOT_ONLY_TASK, Opts::default(), false);
    let State::Blocked(why, _) = check_service(&mut c) else { panic!("rewriting the task needs an elevated prompt") };
    assert!(why.contains("elevated") && why.contains("no repeating trigger"), "{why}");
    let (mut c, _, _) = task_scene(BOOT_ONLY_TASK, Opts { no_task: true, ..Opts::default() }, true);
    assert!(matches!(check_service(&mut c), State::Skip(_)));
}
