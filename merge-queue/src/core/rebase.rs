//! What the merge methods that rebase a pull request's branch (`rebase`, `fast-forward`,
//! `update_method_rebase`) tell the core about each one (`Hub::rebased`), and what the core keeps of
//! the ones that could not be rebased (`State::unrebased`).
use super::Backoff;
use serde::{Deserialize, Serialize};

/// What the last build did to a pull request's branch, for merge methods that rebase it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Rebase {
    /// Rebased onto the base: its new head, which is what was merged.
    Head(String),
    /// GitHub answered that it cannot be rebased, and its head, read again, had not moved: one of
    /// `REBASE_TRIES`.
    Refused(String),
    /// Not a try: GitHub gave no answer about it (no connection, a 5xx, a rate limit, a read that
    /// failed), it got a new commit meanwhile, or a pause, a freeze or a closed merge window holds
    /// pushes into its branch (`pushes_held`). It waits (`REBASE_BACKOFF`) behind the others.
    Later(String),
}

/// How often a pull request could not be rebased at one head, and what it was told.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Unrebased {
    pub head: String,
    /// GitHub's refusals (`Rebase::Refused`).
    pub tries: u32,
    pub told: String,
    /// Passes in a row GitHub gave no answer about it (`Rebase::Later`), and the time before which
    /// it is not built again.
    #[serde(default)]
    pub waits: u32,
    #[serde(default)]
    pub until: u64,
}

/// How often a pull request that cannot be rebased is tried before it is left out.
pub const REBASE_TRIES: u32 = 3;

/// How long a pull request whose rebase GitHub gave no answer about waits before it is tried again.
pub const REBASE_BACKOFF: Backoff = Backoff { grace: 0, first_secs: 60, cap_secs: 900 };
