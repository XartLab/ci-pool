//! The queue's webhooks go out through here: with `gh/`, the only place that names the client
//! `queue-http`, so a notification is a request like any other (it asks the process's record of limits first, and has
//! a time limit and a size limit).
use std::time::Duration;

/// An address read apart: its scheme and host.
pub struct Address {
    pub scheme: Option<String>,
    pub host: Option<String>,
}

pub fn parse(url: &str) -> Result<Address, String> {
    url.parse::<queue_http::Uri>().map(|u| Address { scheme: u.scheme_str().map(str::to_string), host: u.host().map(str::to_string) }).map_err(|e| e.to_string())
}

pub fn is_github_api(url: &str) -> bool {
    url.parse::<queue_http::Uri>().is_ok_and(|u| u.host().is_some_and(|h| h.trim_end_matches('.').eq_ignore_ascii_case("api.github.com")))
}

/// What posts a JSON body, with its own time limit.
pub struct Hook(queue_http::Hook);

pub fn hook(limit: Duration) -> Hook {
    Hook(queue_http::Hook::new(limit))
}

impl Hook {
    /// The status of the answer.
    pub fn post_json(&self, url: &str, body: String) -> Result<u16, String> {
        self.0.post_json(url, body)
    }
}
