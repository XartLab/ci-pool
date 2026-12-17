//! What the repository itself says about merging: which methods it allows and how it titles a
//! merge or squash commit. Read once when a queue opens, only when a setting asks for it
//! (`merge_method_from_repository`, `commit_title_from_repository`).
use super::labelled::Net;
use super::wire::Path;
use crate::method::RepoMerge;
use serde_json::Value;

/// The repository's merge settings from its own record (`allow_merge_commit`, `allow_squash_merge`,
/// `allow_rebase_merge`, `merge_commit_title`, `squash_merge_commit_title`).
pub fn parse(repo: &Value) -> RepoMerge {
    let flag = |k: &str| repo[k].as_bool().unwrap_or(false);
    let text = |k: &str| repo[k].as_str().unwrap_or("").to_string();
    RepoMerge { merge: flag("allow_merge_commit"), squash: flag("allow_squash_merge"), rebase: flag("allow_rebase_merge"), merge_title: text("merge_commit_title"), squash_title: text("squash_merge_commit_title"), merge_body: text("merge_commit_message"), squash_body: text("squash_merge_commit_message") }
}

/// Ask for it: one read of the repository. A read that fails says what was being asked.
pub fn read(net: &mut dyn Net, repo: &str) -> Result<RepoMerge, String> {
    let r = net.get(&Path::repo(repo), None);
    if r.status != 200 {
        return Err(r.failure(&format!("{repo}: asking which merge methods the repository allows")));
    }
    Ok(parse(&r.body))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn the_methods_and_titles_are_read_from_the_repository_record() {
        let r = parse(&json!({"allow_merge_commit": false, "allow_squash_merge": true, "allow_rebase_merge": true, "merge_commit_title": "MERGE_MESSAGE", "squash_merge_commit_title": "PR_TITLE", "merge_commit_message": "PR_BODY", "squash_merge_commit_message": "BLANK"}));
        assert_eq!(r, RepoMerge { merge: false, squash: true, rebase: true, merge_title: "MERGE_MESSAGE".into(), squash_title: "PR_TITLE".into(), merge_body: "PR_BODY".into(), squash_body: "BLANK".into() });
        assert_eq!(parse(&json!({})), RepoMerge::default(), "a record that says nothing allows nothing");
    }
}
