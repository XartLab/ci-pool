//! The pull requests the queue works with: a number and a head (`Pr`), what GitHub says about one (`Labelled`)
//! and what CI says about a commit (`Verdict`).

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Pr {
    pub number: u64,
    pub head_sha: String,
}

/// Whether a pull request is open, closed without merging, or merged. The listing holds open ones;
/// `Hub::fresh` can say any of the three.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PrState {
    #[default]
    Open,
    Closed,
    Merged,
}

/// One pull request, with what GitHub says about it. The queue's listing (`gh::labelled`) holds the
/// open ones that carry its label, read once per repository per pass whatever the base branch, and
/// every queue of the repository takes its share from that one read; `Hub::fresh` returns the same
/// facts for any pull request asked for by number, whatever its label, base or state.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Labelled {
    pub number: u64,
    pub title: String,
    /// The description, as written (what `Depends-On:` is read from).
    pub body: String,
    /// The commit the pull request's branch is at.
    pub head: String,
    /// The pull request's branch.
    pub head_ref: String,
    pub base: String,
    /// The author's login; empty for an account that has been deleted.
    pub author: String,
    /// The branch lives in another repository (a fork).
    pub fork: bool,
    /// `owner/name` of the repository the branch lives in; empty when that repository is gone.
    pub head_repo: String,
    /// The author lets people who can write to the base repository push to the branch.
    pub maintainer_can_modify: bool,
    pub draft: bool,
    /// RFC 3339 times as GitHub writes them.
    pub created: String,
    pub updated: String,
    /// Every label name: all of them (GitHub allows 100 on a pull request), and a read in which a
    /// pull request has more than was read fails with a message instead of giving a cut list.
    pub labels: Vec<String>,
    /// Open, closed or merged: always open in the listing.
    pub state: PrState,
    /// GitHub's `reviewDecision`: `APPROVED`, `CHANGES_REQUESTED`, `REVIEW_REQUIRED`, or empty when the
    /// base branch asks for no review.
    pub review_decision: String,
    /// The title of the milestone, empty when there is none.
    pub milestone: String,
    /// The commit GitHub says the pull request was merged as (`mergeCommit.oid`): empty while it is not merged or
    /// where GitHub names none. A merge by someone else is another commit than the queue's.
    pub merge_commit: String,
    /// When each label was last put on, as GitHub's label events of the pull request say (the last
    /// 100 of them): (label name in lower case, RFC 3339 time), one entry a label. The queue's order
    /// is by when its own label was put on (`ready_on`).
    pub labelled_at: Vec<(String, String)>,
}

impl Labelled {
    /// What the queue's own steps work with.
    pub fn pr(&self) -> Pr {
        Pr { number: self.number, head_sha: self.head.clone() }
    }
    /// When `label` was last put on (RFC 3339), if GitHub's events said.
    pub fn label_time(&self, label: &str) -> Option<&str> {
        self.labelled_at.iter().find(|(l, _)| l.eq_ignore_ascii_case(label)).map(|(_, t)| t.as_str())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verdict {
    /// Nothing has reported on this commit.
    Nothing,
    Pending,
    Green,
    Red,
    /// Nothing failed, but a run was cancelled before it could say anything about the content.
    Interrupted,
}
