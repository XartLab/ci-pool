//! How the queue schedules batches: the settings that decide size, wait, cut and how many are
//! tested at once, as plain values for the pure functions (`sizing`, `split`, `speculate`, `shape`).
use queue_settings::{BatchSizing, Mode, Split};
use std::collections::BTreeMap;

#[derive(Clone, Debug)]
pub struct Plan {
    /// The fewest a batch is sized to, with `sizing` not fixed.
    pub batch_min: usize,
    pub sizing: BatchSizing,
    /// How long a batch that is not full waits for more pull requests. 0: no wait.
    pub wait_secs: u64,
    pub split: Split,
    /// The most rounds of splitting a failed batch gets. None: until the culprit is alone.
    pub rounds_cap: Option<u32>,
    /// The most batches tested at once.
    pub parallel: usize,
    /// Let the number tested at once follow the runners the pool has free.
    pub follow_pool: bool,
    /// How many runners the pool has free right now, when it says (set for each pass).
    pub pool_free: Option<usize>,
    pub mode: Mode,
    pub skip_intermediate: bool,
    pub group: bool,
    pub caps: BTreeMap<String, u32>,
    pub default_cap: u32,
    pub fail_first: bool,
    pub fail_skip: Vec<String>,
    /// Whether what lands may hold merge commits (`merge`, `merge-batch`). Where it may not (`squash`, `rebase`,
    /// `fast-forward`) the base only ever moves to a commit CI tested, so a batch that was built on a base that
    /// has moved since is built again, never joined to it by a merge commit.
    pub merge_commits: bool,
}

impl Plan {
    /// One batch at a time, filled at once, cut in halves: what the queue did before it could do more.
    pub const TODAY: Plan = Plan {
        batch_min: 1,
        sizing: BatchSizing::Fixed,
        wait_secs: 0,
        split: Split::Bisect,
        rounds_cap: None,
        parallel: 1,
        follow_pool: false,
        pool_free: None,
        mode: Mode::Serial,
        skip_intermediate: false,
        group: false,
        caps: BTreeMap::new(),
        default_cap: 0,
        fail_first: false,
        fail_skip: Vec::new(),
        merge_commits: true,
    };

    /// Whether batches wait for each other (serial) or may be tested and landed alone.
    pub fn independent(&self) -> bool {
        self.mode != Mode::Serial
    }
}

impl Default for Plan {
    fn default() -> Plan {
        Plan::TODAY
    }
}
