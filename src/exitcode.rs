//! How the supervisor says why it ended, shared by the supervisor (which exits with these) and the
//! launcher (which reads them): the machine is in a state the program cannot start in. Such an
//! exit is not the version's fault, and a version that ends with one is not a crashing version.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Exit {
    /// The config does not load.
    Config,
    /// No GitHub token, or the supervisor could not start for another reason of the machine.
    Startup,
    /// Another supervisor holds the lock.
    LockHeld,
}

impl Exit {
    pub const fn code(self) -> i32 {
        match self {
            // Above 10 so that no other program's usage error (clap exits 2) reads as one of these.
            Exit::Config => 12,
            Exit::Startup => 13,
            Exit::LockHeld => 14,
        }
    }

    pub fn from_code(code: i32) -> Option<Exit> {
        [Exit::Config, Exit::Startup, Exit::LockHeld].into_iter().find(|e| e.code() == code)
    }

    /// What `doctor` says after "the supervisor cannot start:".
    pub fn why(self) -> &'static str {
        match self {
            Exit::Config => "the config does not load (`ci-pool config validate`)",
            Exit::Startup => "it has no GitHub token or could not start (`gh auth login`, then `ci-pool doctor`)",
            Exit::LockHeld => "another ci-pool holds the supervisor lock (`ci-pool` says which)",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_exit_reads_back_as_itself_and_no_other_code_is_one() {
        for e in [Exit::Config, Exit::Startup, Exit::LockHeld] {
            assert_eq!(Exit::from_code(e.code()), Some(e));
        }
        assert_eq!((Exit::from_code(0), Exit::from_code(1), Exit::from_code(2), Exit::from_code(70)), (None, None, None, None));
        assert!([Exit::Config, Exit::Startup, Exit::LockHeld].iter().all(|e| e.code() > 10), "clap's usage exit is 2");
    }
}
