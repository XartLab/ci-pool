//! How a tested batch becomes history on the base branch: the merge method, the commit message
//! templates, and what a base branch that moved by someone else's hand does to a batch under test.
use serde::Deserialize;

use crate::{Mode, Settings};

/// What lands on the base branch. Whatever the method, the base branch is moved to exactly the
/// commit CI tested on the test branch.
#[derive(Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "kebab-case")]
pub enum MergeMethod {
    // One merge commit per pull request.
    #[default]
    Merge,
    // One new commit per pull request, holding what merging it gives; its own commits are not kept.
    Squash,
    // The pull request's branch rebased onto the base by GitHub; its commits land, no merge commit.
    Rebase,
    // The pull request's own head lands as it is when it is on the base already, else rebased first.
    FastForward,
    // One merge commit per pull request, then one merge commit for the whole batch.
    MergeBatch,
}

impl MergeMethod {
    pub const ALL: [MergeMethod; 5] = [MergeMethod::Merge, MergeMethod::Squash, MergeMethod::Rebase, MergeMethod::FastForward, MergeMethod::MergeBatch];

    /// The name the config uses.
    pub fn name(self) -> &'static str {
        match self {
            MergeMethod::Merge => "merge",
            MergeMethod::Squash => "squash",
            MergeMethod::Rebase => "rebase",
            MergeMethod::FastForward => "fast-forward",
            MergeMethod::MergeBatch => "merge-batch",
        }
    }

    /// Whether what lands holds merge commits.
    pub fn merge_commits(self) -> bool {
        matches!(self, MergeMethod::Merge | MergeMethod::MergeBatch)
    }

    /// Whether the pull request's branch is rebased onto the base, so its new head is what is
    /// tested: one pull request at a time.
    pub fn rebases(self, update_method_rebase: bool) -> bool {
        update_method_rebase || matches!(self, MergeMethod::Rebase | MergeMethod::FastForward)
    }
}

/// Whether a batch under test is stopped when the base branch moves by someone else's hand.
#[derive(Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "lowercase")]
pub enum ResetOnExternalMerge {
    // Its runs are cancelled and it is built again on the new base at once.
    #[default]
    Always,
    // Its runs go on; a red answer still counts. A green one cannot land on the moved base (the
    // base is only ever fast-forwarded), so the batch is built again then.
    Never,
}

/// The names a commit message template may use, each written `{name}`.
pub const TEMPLATE_VARS: [&str; 9] = ["title", "body", "number", "author", "co_authors", "approved_by", "merged_by", "base", "batch"];

/// The `{name}` places of a template, in order.
pub fn template_names(t: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut rest = t;
    while let Some(i) = rest.find('{') {
        rest = &rest[i + 1..];
        let end = rest.find(|c: char| !(c.is_ascii_lowercase() || c == '_')).unwrap_or(rest.len());
        if end > 0 && rest[end..].starts_with('}') {
            out.push(&rest[..end]);
        }
    }
    out
}

impl Settings {
    /// Why the merge method or the commit message templates cannot work as set, with the fix.
    pub fn landing_problem(&self) -> Option<String> {
        if self.merge_method.rebases(self.update_method_rebase) && self.batch_max > 1 {
            let what = if self.update_method_rebase && !self.merge_method.rebases(false) { "queue.update_method_rebase = true".to_string() } else { format!("queue.merge_method = \"{}\"", self.merge_method.name()) };
            return Some(format!("{what} rebases each pull request onto the base and tests its new head, so a batch holds one pull request; queue.batch_max is {}: set queue.batch_max = 1, or use merge_method merge, squash or merge-batch without update_method_rebase", self.batch_max));
        }
        // A pull request rebased by GitHub stands on the base branch whatever is asked: a batch built on another one under
        // test would be tested and recorded as standing on it, and land on something else.
        if self.merge_method.rebases(self.update_method_rebase) && self.max_parallel_checks > 1 && self.mode != Mode::Isolated {
            let what = if self.update_method_rebase && !self.merge_method.rebases(false) { "queue.update_method_rebase = true".to_string() } else { format!("queue.merge_method = \"{}\"", self.merge_method.name()) };
            return Some(format!("{what} rebases each pull request onto the base branch, so a batch can only stand on the base, never on another batch under test; queue.max_parallel_checks is {} and queue.mode is not \"isolated\": set queue.max_parallel_checks = 1, or queue.mode = \"isolated\" (with scopes), or use merge_method merge, squash or merge-batch without update_method_rebase", self.max_parallel_checks));
        }
        if !self.commit_title.is_empty() && self.commit_title.trim().is_empty() {
            return Some("queue.commit_title is blank: a commit needs a title; leave it empty (\"\") for the merge method's own".into());
        }
        for (key, t) in [("commit_title", &self.commit_title), ("commit_body", &self.commit_body)] {
            if let Some(bad) = template_names(t).into_iter().find(|n| !TEMPLATE_VARS.contains(n)) {
                return Some(format!("queue.{key} uses {{{bad}}}, which is not a variable: use {}", TEMPLATE_VARS.map(|v| format!("{{{v}}}")).join(", ")));
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn with(toml_text: &str) -> Settings {
        toml::from_str(toml_text).unwrap()
    }

    #[test]
    fn the_methods_read_by_their_config_names_and_the_default_is_today() {
        let s = Settings::default();
        assert_eq!((s.merge_method, s.update_method_rebase, s.commit_title.as_str(), s.commit_body.as_str(), s.reset_on_external_merge), (MergeMethod::Merge, false, "", "", ResetOnExternalMerge::Always));
        for m in MergeMethod::ALL {
            assert_eq!(with(&format!("merge_method = \"{}\"", m.name())).merge_method, m);
        }
        assert!(toml::from_str::<Settings>("merge_method = \"octopus\"").is_err());
        assert_eq!(with("reset_on_external_merge = \"never\"").reset_on_external_merge, ResetOnExternalMerge::Never);
        assert_eq!(s.landing_problem(), None);
    }

    #[test]
    fn a_method_that_rebases_needs_batches_of_one_and_says_how_to_fix_it() {
        let p = with("merge_method = \"fast-forward\"").landing_problem().unwrap();
        assert!(p.starts_with("queue.merge_method = \"fast-forward\" rebases") && p.contains("set queue.batch_max = 1"), "{p}");
        let p = with("update_method_rebase = true").landing_problem().unwrap();
        assert!(p.starts_with("queue.update_method_rebase = true"), "{p}");
        for ok in ["merge_method = \"rebase\"\nbatch_max = 1", "update_method_rebase = true\nbatch_max = 1", "merge_method = \"squash\"", "merge_method = \"merge-batch\""] {
            assert_eq!(with(ok).landing_problem(), None, "{ok}");
        }
    }

    #[test]
    fn a_method_that_rebases_cannot_stand_a_batch_on_another_one_under_test_and_says_how_to_fix_it() {
        // GitHub rebases a pull request onto the base branch only: a batch recorded as built on another batch under test would
        // be tested as standing on it and land on something else.
        let p = with("merge_method = \"rebase\"\nbatch_max = 1\nmax_parallel_checks = 2").landing_problem().unwrap();
        assert!(p.starts_with("queue.merge_method = \"rebase\" rebases") && p.contains("max_parallel_checks is 2") && p.contains("queue.mode = \"isolated\""), "{p}");
        let p = with("update_method_rebase = true\nbatch_max = 1\nmax_parallel_checks = 3\nmode = \"parallel\"").landing_problem().unwrap();
        assert!(p.starts_with("queue.update_method_rebase = true"), "{p}");
        for ok in ["merge_method = \"rebase\"\nbatch_max = 1\nmax_parallel_checks = 2\nmode = \"isolated\"", "merge_method = \"rebase\"\nbatch_max = 1", "merge_method = \"squash\"\nmax_parallel_checks = 4"] {
            assert_eq!(with(ok).landing_problem(), None, "{ok}");
        }
    }

    #[test]
    fn a_template_may_name_only_known_variables_and_needs_a_title() {
        assert_eq!(template_names("{title} (#{number}) {x y} {} {co_authors}"), ["title", "number", "co_authors"]);
        let p = with("commit_title = \"{title} by {who}\"").landing_problem().unwrap();
        assert!(p.starts_with("queue.commit_title uses {who}, which is not a variable: use {title}, {body}"), "{p}");
        assert!(with("commit_body = \"{bodies}\"").landing_problem().unwrap().starts_with("queue.commit_body uses {bodies}"));
        assert!(with("commit_title = \"  \"").landing_problem().unwrap().starts_with("queue.commit_title is blank"));
        assert_eq!(with("commit_title = \"\"").landing_problem(), None, "empty: the method's own");
        assert_eq!(with("commit_title = \"{title} (#{number})\"\ncommit_body = \"{body}\\n\\n{co_authors}{approved_by}\"").landing_problem(), None);
    }
}
