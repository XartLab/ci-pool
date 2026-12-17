//! The install file (`skills/ci-pool-install/SKILL.md`) as the release publishes it: the one line
//! that names the repository filled in. The release workflow runs `ci-pool skill --repo OWNER/NAME`.

/// The file as it is in the tree, with the placeholder.
pub const SKILL: &str = include_str!("../../skills/ci-pool-install/SKILL.md");
const PLACEHOLDER: &str = "$repo = 'OWNER/ci-pool'";

/// `OWNER/NAME`: an owner (any login GitHub allows: letters, digits, hyphens, and `_` in a managed user's) that does not start with a hyphen or an underscore, a
/// name of letters, digits, `.`, `_` and `-`, neither of them empty, and a name that is not `.` or `..`.
pub fn valid_repo(r: &str) -> bool {
    let Some((o, n)) = r.split_once('/') else { return false };
    let owner = !o.is_empty() && o.chars().next().is_some_and(|c| c.is_ascii_alphanumeric()) && o.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'));
    let name = !n.is_empty() && n != "." && n != ".." && n.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'));
    owner && name
}

/// `text` with the one placeholder line's repository replaced by `repo`; nothing else changes.
pub fn fill(text: &str, repo: &str) -> Result<String, String> {
    if !valid_repo(repo) {
        return Err(format!("{repo:?} is not a repository name (OWNER/NAME: letters, digits, '.', '_' and '-')"));
    }
    if text.matches(PLACEHOLDER).count() != 1 {
        return Err("the file has no single `$repo` placeholder line".into());
    }
    Ok(text.replacen(PLACEHOLDER, &format!("$repo = '{repo}'"), 1))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_repository_name_is_checked_the_way_github_names_them() {
        for ok in ["acme/tool", "a-b/c.d_e", "A1/x", "a_b/c", "user_corp/repo"] {
            assert!(valid_repo(ok), "{ok}");
        }
        for bad in ["", "acme", "a/b/c", "/x", "x/", "-x/y", "./b", "../..", "a/..", "a/.", "a b/c", "a/b'c", "a/b;c", "a\\b/c", "a/b\nc", "_a/c"] {
            assert!(!valid_repo(bad), "{bad:?}");
        }
    }

    #[test]
    fn the_release_asset_is_the_install_file_with_only_the_repository_line_changed() {
        let out = fill(SKILL, "acme/tool").unwrap();
        assert_eq!(out.matches("$repo = 'acme/tool'").count(), 1);
        assert!(!out.contains("OWNER"));
        assert_eq!(out.replace("$repo = 'acme/tool'", PLACEHOLDER), SKILL);
        assert!(fill(SKILL, "-x/y").is_err() && fill("no placeholder", "a/b").is_err());
        assert!(fill(&format!("{SKILL}\n{PLACEHOLDER}"), "a/b").is_err());
    }
}
