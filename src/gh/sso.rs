//! What an `X-GitHub-SSO` header says, and what a pool does with it.

/// What an `X-GitHub-SSO` header says.
#[derive(Debug, PartialEq, Clone)]
pub enum SsoNote {
    /// `required; url=...`: the token must be authorized for an organization, at this address.
    Required(String),
    /// `partial-results; organizations=1,2`: the answer left these organizations (by id) out.
    Partial(Vec<String>),
}

/// The note an `X-GitHub-SSO` header carries, if it is one of the two forms.
pub fn sso_note(v: &str) -> Option<SsoNote> {
    let part = |key: &str| v.split(';').find_map(|p| p.trim().strip_prefix(key)).map(str::to_string);
    if let Some(u) = part("url=") {
        return Some(SsoNote::Required(u));
    }
    if v.trim_start().starts_with("partial-results") {
        let orgs: Vec<String> = part("organizations=").map(|o| o.split(',').map(|x| x.trim().to_string()).filter(|x| !x.is_empty()).collect()).unwrap_or_default();
        return Some(SsoNote::Partial(orgs));
    }
    None
}

/// What one header changes: a required note stores its address; a partial one adds its organizations
/// to those left out and never touches the address.
pub fn take_sso(note: Option<SsoNote>, address: &mut Option<String>, left_out: &mut Vec<String>) {
    match note {
        Some(SsoNote::Required(u)) => *address = Some(u),
        Some(SsoNote::Partial(orgs)) => {
            for o in orgs {
                if !left_out.contains(&o) {
                    left_out.push(o);
                }
            }
        }
        None => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_single_sign_on_address_is_the_one_the_header_names() {
        assert_eq!(sso_note("required; url=https://github.com/orgs/a/sso?authorization_request=X"), Some(SsoNote::Required("https://github.com/orgs/a/sso?authorization_request=X".into())));
        // A partial result has no address, and never stands in for one.
        // The partial form is its own fact: which organizations were left out.
        assert_eq!(sso_note("partial-results; organizations=1,2"), Some(SsoNote::Partial(vec!["1".into(), "2".into()])));
        assert_eq!(sso_note("required; url=https://github.com/orgs/a/sso?x=1"), Some(SsoNote::Required("https://github.com/orgs/a/sso?x=1".into())));
        assert_eq!(sso_note("something else"), None);
        // Each header is its own fact: a partial result never erases a stored address, nor a later address the organizations.
        let (mut address, mut left) = (None, Vec::new());
        take_sso(sso_note("required; url=https://github.com/orgs/a/sso?x=1"), &mut address, &mut left);
        take_sso(sso_note("partial-results; organizations=7,8"), &mut address, &mut left);
        take_sso(sso_note("partial-results; organizations=8,9"), &mut address, &mut left);
        take_sso(None, &mut address, &mut left);
        assert_eq!(address.as_deref(), Some("https://github.com/orgs/a/sso?x=1"));
        assert_eq!(left, ["7", "8", "9"]);
    }
}
