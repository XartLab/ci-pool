//! A refusal that is a property of the repository: GitHub refuses to move the base to the merge commit the
//! queue made (a fresh commit has no checks, and a base whose protection asks for status checks on the commit,
//! a signed commit or a pull request does not take it), so asking again in an hour, or a day, is asking
//! for the same. The queue lands batch by batch by fast-forward to the commit that was tested instead (it has
//! its checks) until it is reloaded, and says why once, in `doctor`, with what to change.
use super::*;

/// Landing several batches by one merge is refused on this base.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NoMerge {
    /// What GitHub said, as it said it.
    pub why: String,
    pub since: u64,
    /// Not a refusal GitHub's words named as a property but one that was given up `GIVE_UPS_MAX` times: it
    /// stays until the queue is reloaded. A property named by the text ends after `NO_MERGE_SECS`.
    #[serde(default)]
    pub counted: bool,
}

/// How long a refusal that the text names as a property of the repository is believed: the queue asks again after.
pub const NO_MERGE_SECS: u64 = 3600;

/// How many merges that were given up in a row make a refusal the queue does not know the words of a property.
pub const GIVE_UPS_MAX: u32 = 3;

impl NoMerge {
    pub fn new(why: String, since: u64) -> NoMerge {
        NoMerge { why, since, counted: false }
    }

    /// Whether this is over (a property named by the text is believed for an hour).
    pub fn over(&self, now: u64) -> bool {
        !self.counted && now >= self.since + NO_MERGE_SECS
    }

    /// What a person is told, in `doctor` and on the pull requests of the landing.
    pub fn words(&self) -> String {
        let until = if self.counted { "until it is reloaded" } else { "for an hour, then it asks again" };
        let how = if self.counted { format!("a merge was given up {GIVE_UPS_MAX} times for want of the base moving to it") } else { "GitHub refused it".to_string() };
        format!("landing several batches by one merge is refused here ({how}; GitHub said: {}): the queue lands batch by batch, each by fast-forward to the commit that was tested, {until}; to land by one merge let the queue's identity bypass the base branch's protection (required status checks, pull request, signed commits), or accept one batch at a time", self.why)
    }

    /// What is said when even a fast-forward of the base is refused for a reason that is a property of it.
    pub fn words_land(&self) -> String {
        format!("nothing can land on this base branch: GitHub refuses the queue to move it (GitHub said: {}); the queue asks again, and lands again when it can; to land here let the queue's identity bypass the base branch's protection (pull request required, status checks, signed commits), or merge by hand", self.why)
    }
}

/// Whether what GitHub answered to the move of the base to a merge commit the queue made is a property of
/// the repository (its protection or rules refuse a commit like this one), not a trouble of the moment:
/// the words are matched, the text is kept.
pub fn is_property(e: &str) -> bool {
    let e = e.to_lowercase();
    ["status check", "required check", "protected branch", "branch protection", "gh006", "gh013", "rule violations", "repository rule", "ruleset", "must be made through a pull request", "changes must be made through", "signed commit", "verified signature", "signatures", "linear history", "merge commits are not allowed"].iter().any(|k| e.contains(k))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_a_protected_base_says_to_a_commit_with_no_checks_is_a_property_of_the_repository() {
        for says in [
            "fast-forward main: 422 \"Required status check \\\"test\\\" is expected.\"",
            "fast-forward main: 422 \"Protected branch update failed for refs/heads/main.\"",
            "fast-forward main: 403 \"GH006: Protected branch update failed\"",
            "fast-forward main: 422 \"Repository rule violations found: Changes must be made through a pull request.\"",
            "fast-forward main: 422 \"Commits must have verified signatures.\"",
        ] {
            assert!(is_property(says), "{says}");
        }
        for says in ["fast-forward main: 502 \"Bad Gateway\"", "fast-forward main: 403 \"You have exceeded a secondary rate limit\"", "connection reset", "fast-forward main: 500 \"Server Error\""] {
            assert!(!is_property(says), "{says}");
        }
    }
}
