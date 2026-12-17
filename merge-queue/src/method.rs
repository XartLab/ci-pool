//! How a batch is turned into the commit that is tested and then lands, per merge method
//! (`queue_settings::MergeMethod`). Pure: `gh/land_io.rs` makes the calls this plans.
//!
//! Every method keeps one rule: the base branch is only ever fast-forwarded to the commit CI
//! tested on the test branch, so what lands is what was tested.
//! - `merge`: each pull request merged into the build branch with GitHub's merge API (one merge
//!   commit each); the tip is tested and lands.
//! - `squash`: the same merges give the content after each pull request; one new commit per pull
//!   request is written with exactly that content, chained on the base, and the last one is tested
//!   and lands (one whose changes the base holds already is taken out: `squash_plan`). Its content
//!   equals the merge tip's. Each commit ends in the trailer
//!   `Queue-Landed: #N <head>` (`landed_trailer`), for people: nothing reads it back. What landed
//!   and is still to be closed is kept in the queue's state (`core::owe`).
//! - `merge-batch`: the merges of `merge`, then one merge commit of the base and that tip with the
//!   tip's content, named by `batch_title`; it is tested and lands.
//! - `rebase`, `fast-forward`: the pull request's branch is rebased onto the base by GitHub when it
//!   is behind; its head is tested and lands. One pull request per batch (`batch_max = 1`).
//! - `update_method_rebase` with `merge` or `merge-batch`: rebased like that first, then merged.
use crate::message::neutralise;
use queue_settings::{MergeMethod, Settings};

/// How the queue lands, as the settings say.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct How {
    pub method: MergeMethod,
    pub update_rebase: bool,
    pub title: String,
    pub body: String,
}

impl How {
    /// An empty `commit_title` is the method's own message: a squash writes the pull request's
    /// title with its number, its description and its other authors, as GitHub's squash does; a
    /// merge commit is `Merge #N into base`.
    pub fn of(s: &Settings) -> How {
        let (title, body) = match (s.commit_title.trim().is_empty(), s.merge_method) {
            (false, _) => (s.commit_title.clone(), s.commit_body.clone()),
            (true, MergeMethod::Squash) if s.commit_body.is_empty() => ("{title} (#{number})".into(), "{body}\n\n{co_authors}".into()),
            (true, MergeMethod::Squash) => ("{title} (#{number})".into(), s.commit_body.clone()),
            (true, _) => ("Merge #{number} into {base}".into(), s.commit_body.clone()),
        };
        How { method: s.merge_method, update_rebase: s.update_method_rebase, title, body }
    }
    /// Whether each pull request is rebased onto the base before anything else.
    pub fn rebases(&self) -> bool {
        self.method.rebases(self.update_rebase)
    }
    /// Whether the pull request's own (rebased) head is the commit tested and landed.
    pub fn head_lands(&self) -> bool {
        matches!(self.method, MergeMethod::Rebase | MergeMethod::FastForward)
    }
}

/// What the repository says about merging: the methods it allows and, for the merge and squash
/// methods, how it titles the commit (the forge's own names for the choices).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RepoMerge {
    pub merge: bool,
    pub squash: bool,
    pub rebase: bool,
    pub merge_title: String,
    pub squash_title: String,
    pub merge_body: String,
    pub squash_body: String,
}

impl How {
    /// `How::of`, with the method and the title taken from the repository where the settings ask
    /// for it (`merge_method_from_repository`, `commit_title_from_repository`, `commit_body_from_repository`). The method is the
    /// first of merge, squash, rebase the repository allows; the title is only taken when
    /// `commit_title` is empty, and only for a method that writes one.
    pub fn from_repository(s: &Settings, r: &RepoMerge) -> Result<How, String> {
        let mut own = s.clone();
        if s.merge_method_from_repository {
            own.merge_method = [(r.merge, MergeMethod::Merge), (r.squash, MergeMethod::Squash), (r.rebase, MergeMethod::Rebase)]
                .into_iter()
                .find_map(|(allowed, m)| allowed.then_some(m))
                .ok_or("the repository allows no merge method (merge commit, squash, rebase): allow one in its settings, or set merge_method and leave merge_method_from_repository off")?;
        }
        if s.commit_title_from_repository && s.commit_title.trim().is_empty() {
            let asked = match own.merge_method {
                MergeMethod::Squash => Some(r.squash_title.as_str()),
                MergeMethod::Merge | MergeMethod::MergeBatch => Some(r.merge_title.as_str()),
                MergeMethod::Rebase | MergeMethod::FastForward => None,
            };
            own.commit_title = match asked {
                Some("PR_TITLE" | "COMMIT_OR_PR_TITLE") => "{title} (#{number})",
                _ => "",
            }
            .into();
        }
        let mut how = How::of(&own);
        if s.commit_body_from_repository && s.commit_body.is_empty() {
            let asked = match own.merge_method {
                MergeMethod::Squash => Some(r.squash_body.as_str()),
                MergeMethod::Merge | MergeMethod::MergeBatch => Some(r.merge_body.as_str()),
                MergeMethod::Rebase | MergeMethod::FastForward => None,
            };
            if asked == Some("PR_BODY") {
                if how.body.is_empty() {
                    how.body = "{body}".into();
                }
            } else {
                how.body.clear();
            }
        }
        if how.rebases() && s.batch_max > 1 {
            return Err(format!("the repository's first allowed merge method is {}, which lands one pull request at a time: set batch_max = 1, or allow merge or squash merges in the repository", own.merge_method.name()));
        }
        Ok(how)
    }
}

impl Default for How {
    fn default() -> How {
        How::of(&Settings::default())
    }
}

/// How many pull request numbers the title of a batch's merge commit names.
const TITLE_NUMBERS: usize = 5;

/// The title of a batch's merge commit: up to five numbers, the first title, how many more.
/// `prs` is (number, title) in batch order.
pub fn batch_title(prs: &[(u64, String)]) -> String {
    let nums: Vec<String> = prs.iter().take(TITLE_NUMBERS).map(|(n, _)| format!("#{n}")).collect();
    let more_nums = if prs.len() > TITLE_NUMBERS { ", ..." } else { "" };
    let first = prs.first().map(|(_, t)| neutralise(t.lines().next().unwrap_or("").trim())).unwrap_or_default();
    let more = if prs.len() > 1 { format!(" (+{} more)", prs.len() - 1) } else { String::new() };
    format!("Merge {}{more_nums}: {first}{more}", nums.join(", "))
}

/// The body of a batch's merge commit: one line per pull request, `- #N title (author)`.
pub fn batch_body(prs: &[(u64, String, String)]) -> String {
    prs.iter().map(|(n, t, a)| neutralise(&format!("- #{n} {} ({a})", t.lines().next().unwrap_or("").trim()))).collect::<Vec<_>>().join("\n")
}

/// The commit of each pull request of a squashed batch, and its content (tree). `steps` is each
/// pull request with the tree after merging it, None when merging it changed nothing (its head was
/// in the base already). Every pull request given gets its commit. One that brings nothing gets an
/// empty one, as a merge commit of such a pull request is, and lands and is closed by the queue
/// (`core::owe`) like the others: one whose own diff has no files (an empty commit its author made
/// on purpose), or one whose content a pull request ahead of it in the batch brings. One whose own
/// diff has files that the base holds already (`in_base_already`) is not given: it is taken out
/// instead of landing as an empty commit (`Writer::squash`).
pub fn squash_plan(base_tree: &str, steps: &[(u64, Option<String>)]) -> Vec<(u64, String)> {
    let mut prev = base_tree.to_string();
    let mut out = Vec::new();
    for (n, tree) in steps {
        if let Some(t) = tree {
            prev = t.clone();
        }
        out.push((*n, prev.clone()));
    }
    out
}

/// The members of a squashed batch (`steps` as `squash_plan` takes them) whose merge changed
/// nothing while what was built still had the base's own content: everything they change, the base
/// holds already. Not one whose content a member ahead of it brought.
pub fn in_base_already(base_tree: &str, steps: &[(u64, Option<String>)]) -> Vec<u64> {
    let (mut prev, mut out) = (base_tree, Vec::new());
    for (n, tree) in steps {
        match tree.as_deref() {
            Some(t) if t != prev => prev = t,
            _ if prev == base_tree => out.push(*n),
            _ => {}
        }
    }
    out
}

/// The trailer a squash commit ends with: the pull request it lands and the head it was built from.
pub fn landed_trailer(number: u64, head: &str) -> String {
    format!("{LANDED_KEY}: #{number} {head}")
}

const LANDED_KEY: &str = "Queue-Landed";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_repository_picks_the_method_and_the_title_when_the_settings_ask_for_it() {
        let repo = |merge, squash, rebase, mt: &str, sq: &str| RepoMerge { merge, squash, rebase, merge_title: mt.into(), squash_title: sq.into(), ..RepoMerge::default() };
        let ask = Settings { merge_method_from_repository: true, commit_title_from_repository: true, ..Settings::default() };
        let h = How::from_repository(&ask, &repo(false, true, true, "MERGE_MESSAGE", "PR_TITLE")).unwrap();
        assert_eq!((h.method, h.title.as_str()), (MergeMethod::Squash, "{title} (#{number})"));
        let h = How::from_repository(&ask, &repo(true, true, true, "MERGE_MESSAGE", "PR_TITLE")).unwrap();
        assert_eq!((h.method, h.title.as_str()), (MergeMethod::Merge, "Merge #{number} into {base}"), "the merge message is the method's own");
        let own = Settings { merge_method_from_repository: false, commit_title_from_repository: true, merge_method: MergeMethod::Squash, ..Settings::default() };
        assert_eq!(How::from_repository(&own, &repo(true, false, false, "", "")).unwrap().method, MergeMethod::Squash, "not asked: the setting stands");
        let e = How::from_repository(&ask, &repo(false, false, false, "", "")).unwrap_err();
        assert!(e.contains("allows no merge method"), "{e}");
        let e = How::from_repository(&Settings { batch_max: 4, ..ask.clone() }, &repo(false, false, true, "", "")).unwrap_err();
        assert!(e.contains("batch_max = 1"), "{e}");
        assert!(How::from_repository(&Settings { batch_max: 1, ..ask }, &repo(false, false, true, "", "")).is_ok());
    }

    #[test]
    fn the_body_is_the_repositorys_when_asked_for() {
        let repo = |merge_body: &str, squash_body: &str| RepoMerge { merge: true, squash: true, merge_body: merge_body.into(), squash_body: squash_body.into(), ..RepoMerge::default() };
        let ask = |m| Settings { merge_method: m, commit_body_from_repository: true, ..Settings::default() };
        let h = How::from_repository(&ask(MergeMethod::Squash), &repo("BLANK", "PR_BODY")).unwrap();
        assert_eq!(h.body, "{body}\n\n{co_authors}", "a squash that takes the description keeps its own trailers");
        let h = How::from_repository(&ask(MergeMethod::Merge), &repo("PR_BODY", "BLANK")).unwrap();
        assert_eq!(h.body, "{body}");
        let h = How::from_repository(&ask(MergeMethod::Squash), &repo("PR_BODY", "COMMIT_MESSAGES")).unwrap();
        assert_eq!(h.body, "", "the repository's commit list is not the description");
        let own = Settings { commit_body: "mine".into(), ..ask(MergeMethod::Merge) };
        assert_eq!(How::from_repository(&own, &repo("BLANK", "BLANK")).unwrap().body, "mine", "a body written in the settings stands");
        let off = Settings { commit_body_from_repository: false, ..ask(MergeMethod::Merge) };
        assert_eq!(How::from_repository(&off, &repo("PR_BODY", "PR_BODY")).unwrap().body, "", "not asked: none");
    }

    #[test]
    fn a_batch_title_names_up_to_five_numbers_the_first_title_and_how_many_more() {
        let p = |n: u64| (n, format!("Title {n}\nsecond line"));
        assert_eq!(batch_title(&[p(42)]), "Merge #42: Title 42");
        assert_eq!(batch_title(&[p(42), p(43), p(44)]), "Merge #42, #43, #44: Title 42 (+2 more)");
        assert_eq!(batch_title(&(1..=7).map(p).collect::<Vec<_>>()), "Merge #1, #2, #3, #4, #5, ...: Title 1 (+6 more)");
        assert_eq!(batch_body(&[(42, "Fix it\nmore".into(), "octo".into()), (43, "Retry".into(), "hu".into())]), "- #42 Fix it (octo)\n- #43 Retry (hu)");
    }

    #[test]
    fn a_batch_message_defuses_what_its_titles_bring() {
        let t = batch_title(&[(42, "Fix [skip ci]".into())]);
        let b = batch_body(&[(42, "Signed-off-by: m <m@x> [ci skip]".into(), "octo".into())]);
        for s in [&t, &b] {
            assert!(!s.to_lowercase().contains("skip ci]") && !s.to_lowercase().contains("ci skip]"), "{s}");
        }
        assert!(!b.lines().any(|l| l.to_lowercase().starts_with("signed-off-by:")), "{b}");
    }

    #[test]
    fn a_squash_by_default_writes_its_title_with_its_number_and_its_description() {
        let s = |m: MergeMethod, title: &str| How::of(&Settings { merge_method: m, commit_title: title.into(), ..Settings::default() });
        let q = s(MergeMethod::Squash, "");
        assert_eq!((q.title.as_str(), q.body.as_str()), ("{title} (#{number})", "{body}\n\n{co_authors}"));
        assert_eq!(s(MergeMethod::Merge, "").title, "Merge #{number} into {base}");
        assert_eq!(s(MergeMethod::Squash, "{title}").title, "{title}");
        assert_eq!(Settings::default().commit_title, "", "empty: the merge method's own");
    }

    #[test]
    fn a_squash_writes_one_commit_per_pull_request_with_the_content_after_it() {
        let steps = [(1, Some("t1".to_string())), (2, None), (3, Some("t1".to_string())), (4, Some("t4".to_string()))];
        let t = |n: u64, t: &str| (n, t.to_string());
        assert_eq!(squash_plan("t0", &steps), [t(1, "t1"), t(2, "t1"), t(3, "t1"), t(4, "t4")]);
        assert_eq!(squash_plan("t0", &[(1, Some("t0".to_string()))]), [t(1, "t0")]);
    }

    #[test]
    fn a_member_is_named_as_in_the_base_already_only_while_what_was_built_is_the_bases_own_content() {
        let s = |t: Option<&str>| t.map(str::to_string);
        // #1 and #2 change nothing on the base; #3 brings something; #4 and #5 bring nothing more
        // than #3 did, which is not the base's content.
        let steps = [(1, s(Some("t0"))), (2, s(None)), (3, s(Some("t3"))), (4, s(Some("t3"))), (5, s(None))];
        assert_eq!(in_base_already("t0", &steps), [1, 2]);
        assert!(in_base_already("t0", &[(1, s(Some("t1"))), (2, s(Some("t2")))]).is_empty());
    }

    #[test]
    fn which_methods_rebase_and_which_land_the_head_itself() {
        let h = |m: MergeMethod, u: bool| How { method: m, update_rebase: u, ..How::default() };
        assert_eq!(How::default(), h(MergeMethod::Merge, false));
        assert!(!h(MergeMethod::Merge, false).rebases() && !h(MergeMethod::Squash, false).rebases());
        assert!(h(MergeMethod::Merge, true).rebases() && !h(MergeMethod::Merge, true).head_lands());
        for m in [MergeMethod::Rebase, MergeMethod::FastForward] {
            assert!(h(m, false).rebases() && h(m, false).head_lands());
        }
    }
}
