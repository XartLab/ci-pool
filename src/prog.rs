//! Where the pool starts the programs that reach outside itself: `wsl.exe` (the distro, and with it
//! everything `systemctl` and the guest do), `schtasks`, `diskpart`, `gh`, `git`, `whoami`, `icacls`,
//! and any program named by a variable. Every start in the program goes through one function here, and a guard
//! (`tests/layering/spawn.rs`) fails on a `Command::new` of one of those names, or of a program that is
//! not written out, anywhere else.
//!
//! The reason is the tests. A test that drives the supervisor (`schedule`, `on_event`, a pass of the
//! loop) reaches these programs through code that was written for the real machine: a distro that
//! is short of disk space is emptied, stopped and compacted, a job's exit drops the caches of the
//! distro. In a test build the functions here do not start the real program: they panic ("a test
//! reached wsl.exe: give the test a fake"), unless the test said what the program answers
//! (`fake::always`, `fake::queue`), and then the "program" is a command that prints that answer and
//! exits with its code. A panic that something caught (`caught` in `supervisor/contain.rs`) is raised
//! again there, at every level, so a test cannot pass on a part that quietly failed for reaching the machine.

use std::ffi::OsStr;
use std::process::Command;

/// The programs that have a function of their own.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Prog {
    Wsl,
    Schtasks,
    Diskpart,
    Gh,
    Git,
    Systemctl,
    Whoami,
    Icacls,
}

impl Prog {
    pub const ALL: [Prog; 8] = [Prog::Wsl, Prog::Schtasks, Prog::Diskpart, Prog::Gh, Prog::Git, Prog::Systemctl, Prog::Whoami, Prog::Icacls];

    pub fn name(self) -> &'static str {
        match self {
            Prog::Wsl => "wsl.exe",
            Prog::Schtasks => "schtasks.exe",
            Prog::Diskpart => "diskpart",
            Prog::Gh => "gh",
            Prog::Git => "git",
            Prog::Systemctl => "systemctl",
            Prog::Whoami => "whoami",
            Prog::Icacls => "icacls",
        }
    }

    /// The program a path or a name stands for, if it is one of these (`C:\Windows\System32\wsl.exe` is `Wsl`).
    pub fn of_name(program: &OsStr) -> Option<Prog> {
        let p = program.to_string_lossy().replace('\\', "/").to_lowercase();
        let file = p.rsplit('/').next().unwrap_or("");
        let stem = file.strip_suffix(".exe").unwrap_or(file);
        Prog::ALL.into_iter().find(|k| k.name().strip_suffix(".exe").unwrap_or(k.name()) == stem)
    }
}

/// `wsl.exe`: the distro, and every command run in it (`systemctl`, `sleep`, the guest half).
pub fn wsl() -> Command {
    start(Prog::Wsl)
}

/// `schtasks.exe`: the task that starts the supervisor.
pub fn schtasks() -> Command {
    start(Prog::Schtasks)
}

/// `diskpart`: compacts the distro's disk image.
pub fn diskpart() -> Command {
    start(Prog::Diskpart)
}

/// `gh`: GitHub's own client, asked for a token.
pub fn gh() -> Command {
    start(Prog::Gh)
}

/// `git`: the checkout a job is in.
pub fn git() -> Command {
    start(Prog::Git)
}

/// `systemctl`, in the distro (the guest half runs there).
pub fn systemctl() -> Command {
    start(Prog::Systemctl)
}

/// `whoami`: the account running the install or doctor.
pub fn whoami() -> Command {
    start(Prog::Whoami)
}

/// `icacls`: inspect the install's home or restrict the staging directory.
pub fn icacls() -> Command {
    start(Prog::Icacls)
}

/// Any other program, named by a variable (a path found at run time, a command a person wrote). In a
/// test build it is not one of the programs above under another name, and not the test program itself.
pub fn other(program: impl AsRef<OsStr>) -> Command {
    #[cfg(test)]
    fake::check_other(program.as_ref());
    Command::new(program)
}

fn start(p: Prog) -> Command {
    #[cfg(test)]
    return fake::command(p);
    #[cfg(not(test))]
    Command::new(p.name())
}

#[cfg(test)]
#[cfg_attr(unix, allow(unused_imports))]
pub use fake::{reached, take_reached};

#[cfg(all(test, windows))]
pub fn system_tool(name: &str) -> std::path::PathBuf {
    std::path::PathBuf::from(std::env::var_os("SystemRoot").expect("SystemRoot")).join("System32").join(name)
}

#[cfg(all(test, windows))]
pub fn program_files() -> std::path::PathBuf {
    std::path::PathBuf::from(std::env::var_os("ProgramFiles").expect("ProgramFiles"))
}

/// What a test says the programs answer.
#[cfg(test)]
pub mod fake {
    use super::*;
    use std::collections::HashMap;
    use std::path::PathBuf;
    use std::sync::{Arc, Mutex};

    /// What one start of the program prints and how it ends.
    #[derive(Clone, Debug)]
    pub struct Answer {
        pub code: i32,
        pub stdout: String,
        pub stderr: String,
        /// It takes this long (seconds) before it prints.
        pub delay_secs: u64,
    }

    impl Answer {
        pub fn ok(stdout: &str) -> Answer {
            Answer { code: 0, stdout: stdout.into(), stderr: String::new(), delay_secs: 0 }
        }

        pub fn fail(code: i32, stderr: &str) -> Answer {
            Answer { code, stdout: String::new(), stderr: stderr.into(), delay_secs: 0 }
        }

        /// Answers like `ok`, but only after `secs` seconds (a program that hangs).
        pub fn slow(secs: u64, stdout: &str) -> Answer {
            Answer { delay_secs: secs, ..Answer::ok(stdout) }
        }
    }

    enum Said {
        /// Each start takes the next; one start more than there are answers is a test that did not expect it.
        Queue(Vec<Answer>),
        Always(Answer),
    }

    #[derive(Default)]
    struct Table {
        said: HashMap<Prog, Said>,
        started: HashMap<Prog, usize>,
        reached: Option<String>,
        files: Vec<PathBuf>,
        image: Option<String>,
        n: usize,
    }

    type Shared = Arc<Mutex<Table>>;

    thread_local! {
        /// What this thread's starts are answered from. A thread a test starts takes the table of the test (`inherit`).
        static TABLE: std::cell::RefCell<Shared> = std::cell::RefCell::new(Shared::default());
    }

    fn table<T>(f: impl FnOnce(&mut Table) -> T) -> T {
        let t = TABLE.with(|t| t.borrow().clone());
        let mut g = t.lock().unwrap_or_else(|e| e.into_inner());
        f(&mut g)
    }

    #[cfg(windows)]
    pub fn register_image(dir: &str) {
        table(|t| t.image = Some(dir.into()));
    }

    #[cfg(windows)]
    pub fn image_dir(state: &str) -> String {
        table(|t| t.image.as_deref().unwrap_or(state).to_string())
    }

    /// Alive while the test says what the programs answer; what it was given is forgotten with it.
    pub struct Faked;

    impl Drop for Faked {
        fn drop(&mut self) {
            let files = table(|t| {
                t.said.clear();
                t.started.clear();
                t.reached = None;
                std::mem::take(&mut t.files)
            });
            for f in files {
                let _ = std::fs::remove_file(f);
            }
        }
    }

    /// Every start of `prog` in this test is answered with `answer`.
    pub fn always(prog: Prog, answer: Answer) -> Faked {
        table(|t| t.said.insert(prog, Said::Always(answer)));
        Faked
    }

    /// The first start of `prog` is answered with the first of `answers`, the second with the second.
    pub fn queue(prog: Prog, answers: Vec<Answer>) -> Faked {
        let mut answers = answers;
        answers.reverse();
        table(|t| t.said.insert(prog, Said::Queue(answers)));
        Faked
    }

    /// How many times `prog` was started by this test (and the threads that took its table).
    pub fn started(prog: Prog) -> usize {
        table(|t| t.started.get(&prog).copied().unwrap_or(0))
    }

    /// What a start that nothing was told about said: the test reached the machine. It stays on record
    /// (every `caught` between the start and the test raises it again) until `take_reached`.
    pub fn reached() -> Option<String> {
        table(|t| t.reached.clone())
    }

    /// `reached`, and forgotten: for a test that reached on purpose.
    pub fn take_reached() -> Option<String> {
        table(|t| t.reached.take())
    }

    /// A thread that a test starts (a worker, a background look) answers from the table of the test that started it:
    /// `inherit(f)` is `f` with that table taken over in the thread it runs in.
    pub fn inherit<T>(f: impl FnOnce() -> T) -> impl FnOnce() -> T {
        let mine = TABLE.with(|t| t.borrow().clone());
        move || {
            let before = TABLE.with(|t| std::mem::replace(&mut *t.borrow_mut(), mine));
            let out = f();
            TABLE.with(|t| *t.borrow_mut() = before);
            out
        }
    }

    fn reach(what: String) -> ! {
        table(|t| t.reached = Some(what.clone()));
        panic!("{what}");
    }

    pub(super) fn check_other(program: &OsStr) {
        if let Some(p) = Prog::of_name(program) {
            reach(format!("a test reached {} by another name ({}): give the test a fake and start it with prog::{}()", p.name(), program.to_string_lossy(), p.name().trim_end_matches(".exe")));
        }
        if std::env::current_exe().is_ok_and(|e| e.as_os_str() == program) {
            reach("a test started the test program itself: give the test a fake".into());
        }
    }

    pub(super) fn command(p: Prog) -> Command {
        let answer = table(|t| match t.said.get_mut(&p) {
            Some(Said::Always(a)) => Ok(a.clone()),
            Some(Said::Queue(q)) => q.pop().ok_or("one more start than the test gave answers for"),
            None => Err("no fake was installed"),
        });
        let answer = match answer {
            Ok(a) => a,
            Err(why) => reach(format!("a test reached {}: give the test a fake ({why}; prog::fake::always or prog::fake::queue)", p.name())),
        };
        table(|t| *t.started.entry(p).or_insert(0) += 1);
        printing(&answer)
    }

    /// A command that prints `answer` and ends with its code, whatever it is given as arguments.
    fn printing(a: &Answer) -> Command {
        let dir = std::env::temp_dir().join(format!("cipool-fake-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let n = table(|t| {
            t.n += 1;
            t.n
        });
        let tag = format!("{:?}-{n}", std::thread::current().id());
        let (out, err) = (dir.join(format!("{tag}.out")), dir.join(format!("{tag}.err")));
        crate::util::write_atomic(&out, a.stdout.as_bytes()).unwrap();
        crate::util::write_atomic(&err, a.stderr.as_bytes()).unwrap();
        table(|t| t.files.extend([out.clone(), err.clone()]));
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            let mut c = crate::prog::other(system_tool("cmd.exe"));
            // A leading quote makes cmd /C strip the first and last quotes of the whole line.
            let wait = if a.delay_secs > 0 { format!("@\"{}\" -n {} 127.0.0.1 >nul & ", system_tool("ping.exe").display(), a.delay_secs + 1) } else { String::new() };
            // What comes after `rem` (the arguments the caller adds) is a comment.
            c.arg("/C").raw_arg(format!("{wait}type \"{}\" & type \"{}\" 1>&2 & exit /b {} & rem", out.display(), err.display(), a.code));
            c
        }
        #[cfg(not(windows))]
        {
            let mut c = Command::new("/bin/sh");
            c.arg("-c").arg(format!("sleep {}; cat '{}'; cat '{}' >&2; exit {}", a.delay_secs, out.display(), err.display(), a.code)).arg("fake");
            c
        }
    }
}

/// `f`, for a thread: in a test build the thread answers from the fakes of the test that starts it; in the program, `f` itself.
#[cfg(test)]
pub fn inherit<T>(f: impl FnOnce() -> T) -> impl FnOnce() -> T {
    fake::inherit(f)
}

#[cfg(not(test))]
pub fn inherit<T>(f: impl FnOnce() -> T) -> impl FnOnce() -> T {
    f
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::fake::*;

    #[test]
    fn a_program_that_nothing_was_told_about_is_not_started_and_the_test_that_reached_it_says_so() {
        let r = std::panic::catch_unwind(|| wsl());
        assert!(r.is_err(), "no fake: the real wsl.exe is not started");
        let said = take_reached().expect("the reach is on record for whoever caught the panic");
        assert!(said.contains("a test reached wsl.exe") && said.contains("give the test a fake"), "{said}");
        assert!(take_reached().is_none(), "said once");
    }

    #[test]
    fn a_faked_program_prints_its_answer_ends_with_its_code_and_ignores_what_it_is_given() {
        let _f = always(Prog::Wsl, Answer { code: 3, stdout: "out & more\n".into(), stderr: "err\n".into(), delay_secs: 0 });
        let o = wsl().args(["-d", "x y", "--exec", "bash", "-c", "echo $((1+1)) | cat"]).output().unwrap();
        assert_eq!((o.status.code(), String::from_utf8_lossy(&o.stdout).trim().to_string(), String::from_utf8_lossy(&o.stderr).trim().to_string()), (Some(3), "out & more".to_string(), "err".to_string()));
        assert_eq!(started(Prog::Wsl), 1);
        // Another program is still not faked.
        assert!(std::panic::catch_unwind(|| gh()).is_err());
        let _ = take_reached();
    }

    #[test]
    fn answers_in_a_queue_come_one_by_one_and_one_start_too_many_is_a_test_that_did_not_expect_it() {
        let _f = queue(Prog::Gh, vec![Answer::ok("one\n"), Answer::fail(1, "two\n")]);
        assert_eq!(String::from_utf8_lossy(&gh().output().unwrap().stdout).trim(), "one");
        assert_eq!(gh().output().unwrap().status.code(), Some(1));
        let e = std::panic::catch_unwind(|| gh()).unwrap_err();
        let said = take_reached().unwrap();
        assert!(said.contains("one more start"), "{said} / {e:?}");
    }

    #[test]
    fn a_program_named_by_a_variable_is_not_one_of_the_listed_under_another_name_and_not_the_test_itself() {
        for name in ["C:\\Windows\\System32\\wsl.exe", "WSL", "/usr/bin/systemctl", "schtasks.EXE", "git", "WHOAMI.exe", "icacls"] {
            assert!(std::panic::catch_unwind(|| other(name)).is_err(), "{name}");
            let said = take_reached().unwrap();
            assert!(said.contains("by another name"), "{said}");
        }
        let me = std::env::current_exe().unwrap();
        assert!(std::panic::catch_unwind(|| other(&me)).is_err());
        assert!(take_reached().unwrap().contains("the test program itself"));
        // Any other program is just that program.
        let _ = other(r"C:\Windows\System32\cmd.exe");
        assert!(take_reached().is_none());
        assert_eq!(Prog::of_name(OsStr::new("D:\\x\\Diskpart.exe")), Some(Prog::Diskpart));
        assert_eq!(Prog::of_name(OsStr::new("/bin/bash")), None);
    }
}
