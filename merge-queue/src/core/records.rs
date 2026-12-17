//! What the state keeps beside the batches: a pull request that waits for one below it in its stack, an answer
//! about one, one that left the queue and whose stack is still to be taken out, and GitHub's last refusal.
use super::*;

/// A queued pull request waiting for one below it in its stack that is not queued or was closed.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Waiting {
    pub since: u64,
    /// The pull request it waits for.
    pub on: u64,
    pub why: String,
    /// What it waits for is a draft: a person has to mark it ready, not label it.
    #[serde(default)]
    pub draft: bool,
}

/// One answer of `order::interrupt`'s question about a pull request at a head commit.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Probed {
    pub sha: String,
    /// When it was asked.
    pub at: u64,
    /// Its own checks failed on this commit: asked again only for a new commit.
    pub settled: bool,
    /// Something keeps it out (an approval, a dependency, a rule): asked again when the pull request
    /// changes or one lands, and in any case after `order::PROBE_CEILING` seconds. When its checks
    /// have not finished, after `order::PROBE_AGAIN`.
    #[serde(default)]
    pub held: bool,
    /// What `Attrs::updated` of the pull request was, and how many had landed (`State::landings`).
    #[serde(default)]
    pub updated: String,
    #[serde(default)]
    pub landings: u64,
}

/// A pull request that left the queue and whose stack above it is still to be taken out with it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Owed {
    pub gone: u64,
    pub why: String,
    /// How many times paying it failed in a row, and what the last failure said.
    #[serde(default)]
    pub tries: u32,
    #[serde(default)]
    pub last: String,
    /// Not tried again before this time (seconds).
    #[serde(default)]
    pub until: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Refusal {
    pub why: String,
    /// How many times in a row it was refused.
    pub tries: u32,
    pub until: u64,
}
