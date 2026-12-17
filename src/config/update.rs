use serde::Deserialize;

/// The repository this program was released from, used when `[update] repo` is empty. The release
/// workflow builds with `CI_POOL_RELEASE_REPO` set to its own repository, so no name is written in
/// the sources; a program built by hand has none and asks for `[update] repo`. The one place it is read.
pub const DEFAULT_REPO: &str = match option_env!("CI_POOL_RELEASE_REPO") {
    Some(r) => r,
    None => "",
};

/// Where new versions of the program come from, and whether the supervisor installs them.
#[derive(Deserialize, schemars::JsonSchema, Clone, Debug)]
#[serde(deny_unknown_fields, default)]
pub struct Update {
    /// Once a day the supervisor looks for a newer release and, when no job is running, installs it
    /// (`ci-pool update`). Off: `ci-pool doctor` says when a newer one exists and nothing changes
    /// by itself.
    pub auto: bool,
    /// The GitHub repository whose releases are read, as owner/name. Empty: the project's own.
    pub repo: String,
}

impl Default for Update {
    fn default() -> Self {
        Update { auto: false, repo: String::new() }
    }
}

impl Update {
    pub(super) fn check(&self) -> Result<(), String> {
        let ok = |p: &str| !p.is_empty() && p.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.');
        if !self.repo.is_empty() && !(self.repo.matches('/').count() == 1 && self.repo.split('/').all(ok)) {
            return Err("update.repo must be an owner/name repository, or empty for the project's own".into());
        }
        if self.auto && self.repo.is_empty() && DEFAULT_REPO.is_empty() {
            return Err("update.auto = true needs update.repo = \"owner/name\": this program was not built by a release, so it does not know where releases are".into());
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use crate::config::{parse, SAMPLE};

    #[test]
    fn update_repo_is_owner_slash_name() {
        assert!(parse(&format!("{SAMPLE}\n[update]\nrepo = \"acme/pool\"\n")).is_ok());
        assert!(parse(&format!("{SAMPLE}\n[update]\nrepo = \"acme\"\n")).is_err());
        assert!(parse(&format!("{SAMPLE}\n[update]\nrepo = \"https://x/y\"\n")).is_err());
    }

    #[test]
    fn automatic_update_needs_a_repository_it_can_read_releases_from() {
        // A program built by hand knows none; one built by the release workflow knows its own.
        assert_eq!(parse(&format!("{SAMPLE}\n[update]\nauto = true\n")).is_ok(), !super::DEFAULT_REPO.is_empty());
        assert!(parse(&format!("{SAMPLE}\n[update]\nauto = true\nrepo = \"acme/pool\"\n")).is_ok());
        assert!(parse(&format!("{SAMPLE}\n[update]\nauto = false\n")).is_ok());
    }
}
