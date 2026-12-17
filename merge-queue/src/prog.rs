//! The queue builds on its own. Its GitHub and notes calls take canned answers in unit tests.
//! `gh/boundary_tests.rs` counts the starts here and the callers of these operations.
use std::process::{Command, Output};

/// `gh auth token` of the program named (`gh` when none is).
pub fn gh(program: &str) -> std::io::Result<Output> {
    #[cfg(test)]
    {
        let _ = program;
        return Ok(fake::answer("gh"));
    }
    #[cfg(not(test))]
    Command::new(if program.is_empty() { "gh" } else { program }).args(["auth", "token"]).output()
}

pub fn git(dir: &str, args: &[&str]) -> std::io::Result<Output> {
    #[cfg(test)]
    {
        let _ = (dir, args);
        Ok(fake::answer("git"))
    }
    #[cfg(not(test))]
    Command::new("git").arg("-C").arg(dir).args(args).output()
}

pub fn shell(command: &str) -> Command {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let mut c = Command::new("cmd");
        c.arg("/C").raw_arg(command);
        c
    }
    #[cfg(not(windows))]
    {
        let mut c = Command::new("sh");
        c.arg("-c").arg(command);
        c
    }
}

#[cfg(test)]
pub mod fake {
    use super::Output;
    use std::cell::RefCell;

    thread_local! {
        static ANSWERS: RefCell<Option<(&'static str, Box<dyn Iterator<Item = String>>)>> = const { RefCell::new(None) };
    }

    pub fn always(program: &'static str, text: &str, test: impl FnOnce()) {
        ANSWERS.set(Some((
            program,
            Box::new(std::iter::repeat(text.to_owned())),
        )));
        test();
        ANSWERS.take();
    }

    pub fn queue(program: &'static str, texts: &[&str], test: impl FnOnce()) {
        let replies: Vec<_> = texts.iter().map(|s| s.to_string()).collect();
        ANSWERS.set(Some((program, Box::new(replies.into_iter()))));
        test();
        ANSWERS.take();
    }

    pub(super) fn answer(program: &str) -> Output {
        ANSWERS.with_borrow_mut(|slot| {
            let Some((name, replies)) = slot else {
                panic!("a test reached {program}: give the test a fake")
            };
            assert_eq!(*name, program);
            let stdout = replies
                .next()
                .expect("more starts than fake answers")
                .into_bytes();
            Output {
                status: Default::default(),
                stdout,
                stderr: Vec::new(),
            }
        })
    }
}

// These tests exercise a real process boundary, independently of the queue's Git and gh calls.
#[cfg(test)]
pub fn lock_holder(dir: &str) -> std::process::Child {
    Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "holds::tests::the_holder_in_another_process",
            "--nocapture",
            "--test-threads=1",
        ])
        .env("CI_POOL_TEST_LOCK_DIR", dir)
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap()
}
