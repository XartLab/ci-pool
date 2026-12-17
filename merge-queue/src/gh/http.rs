//! The token the queue acts with. Requests are carried by `transport::Net`, which is the one
//! client (`merge-queue/http`, the only crate that depends on the HTTP library and that holds the
//! rate limits); it cannot send without asking the limits it holds.
/// The token the queue acts with: `GH_TOKEN`, else what `gh auth token` says.
pub fn token(program: &str) -> Result<String, String> {
    if let Ok(t) = std::env::var("GH_TOKEN") {
        if !t.trim().is_empty() {
            return Ok(t.trim().to_string());
        }
    }
    gh_auth_token(program)
}

fn gh_auth_token(program: &str) -> Result<String, String> {
    let out = crate::prog::gh(program).map_err(|e| format!("gh auth token: {e}"))?;
    let t = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if !out.status.success() || t.is_empty() {
        return Err("gh auth token returned nothing".into());
    }
    Ok(t)
}

#[test]
fn the_cli_token_is_trimmed_and_an_empty_reply_is_refused() {
    crate::prog::fake::always("gh", "  example\n", || assert_eq!(gh_auth_token("").unwrap(), "example"));
    crate::prog::fake::always("gh", "\n", || assert_eq!(gh_auth_token("").unwrap_err(), "gh auth token returned nothing"));
}
