//! A batch under test (`Build`) and a group of pull requests of a failed batch that waits to be tested (`Part`).
use super::*;

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Build {
    pub base_sha: String,
    pub tip: String,
    pub prs: Vec<u64>,
    /// The head each pull request had when the batch was built, in the order of `prs`. Empty
    /// in a state written before heads were kept: such a batch is not checked against them.
    #[serde(default)]
    pub heads: Vec<String>,
    pub started: u64,
    /// Tree of the tip, kept so the verdict can be remembered by content.
    #[serde(default)]
    pub tree: String,
    /// How often this batch has had its failed jobs run again.
    #[serde(default)]
    pub tries: u32,
    /// The test branch it runs on (0: the queue's own): one per batch tested at the same time.
    #[serde(default)]
    pub slot: usize,
    /// How many rounds of splitting led to this batch: 0 for one cut from the queue.
    #[serde(default)]
    pub round: u32,
    /// The failed batch this one is a part of (its tip); empty for a batch cut from the queue.
    #[serde(default)]
    pub from: String,
    /// The checks that failed in the batch it comes from: when one fails again, the culprit is here.
    #[serde(default)]
    pub suspects: Vec<String>,
    /// The checks that failed again and stopped this batch's runs early, once that happened.
    #[serde(default)]
    pub stopped: Vec<String>,
    /// What the members touch, for the modes and capacities that go by scope (`*`: everything).
    #[serde(default)]
    pub scopes: Vec<String>,
    /// The members that touch each scope the batch has (`monitoring`: one section per scope).
    #[serde(default)]
    pub by_scope: std::collections::BTreeMap<String, Vec<u64>>,
    /// Pull requests that leave without a test when this batch has been resolved.
    #[serde(default)]
    pub drop_after: Vec<u64>,
    /// How many landings by merge there had been when it was built (`Doubt::seq`): it was tested on
    /// a base that held them.
    #[serde(default)]
    pub seen: u64,
    /// The merge commit of the landing that waited when it was started (`State::prepared`), if one did: what
    /// CI says of it is of a base that landing may or may not hold, and nobody is blamed on it until the landing
    /// is settled (`State::unsettled`).
    #[serde(default)]
    pub started_under: Option<String>,
}

/// A group of pull requests of a failed batch that waits to be tested.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "PartRepr")]
pub struct Part {
    pub prs: Vec<u64>,
    pub round: u32,
    pub from: String,
    pub suspects: Vec<String>,
    /// Tested on top of the parts before it, while they run; else only once nothing else runs.
    pub stacked: bool,
    pub drop_after: Vec<u64>,
}

/// What a state file may hold for a part: a bare list of numbers, as written before parts had more.
#[derive(Deserialize)]
#[serde(untagged)]
enum PartRepr {
    Bare(Vec<u64>),
    Full {
        prs: Vec<u64>,
        #[serde(default)]
        round: u32,
        #[serde(default)]
        from: String,
        #[serde(default)]
        suspects: Vec<String>,
        #[serde(default)]
        stacked: bool,
        #[serde(default)]
        drop_after: Vec<u64>,
    },
}

impl From<PartRepr> for Part {
    fn from(r: PartRepr) -> Part {
        match r {
            PartRepr::Bare(prs) => Part::of(prs),
            PartRepr::Full { prs, round, from, suspects, stacked, drop_after } => Part { prs, round, from, suspects, stacked, drop_after },
        }
    }
}

impl Part {
    /// A group with nothing else known about it.
    pub fn of(prs: Vec<u64>) -> Part {
        Part { prs, round: 0, from: String::new(), suspects: Vec::new(), stacked: false, drop_after: Vec::new() }
    }
}

impl State {
    /// The batch `b` again, to be built anew (its base moved, or a member left): what it was cut
    /// from and what it settles stay. What the split inferred about the pull requests it set aside
    /// does not: a part that is built again was not the test that inference rests on. This is the
    /// one way a part is made from a batch, so none is made without saying so.
    pub(crate) fn again(&mut self, b: &Build) -> Part {
        self.void_inference(&b.from);
        Part { prs: b.prs.clone(), round: b.round, from: b.from.clone(), suspects: b.suspects.clone(), stacked: false, drop_after: b.drop_after.clone() }
    }
}
