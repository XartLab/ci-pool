//! The one place the merge queue talks HTTP, and the only crate that depends on an HTTP client.
//!
//! `merge-queue` does not depend on `ureq` (a lockfile test says so), so it can name no other client.
//! `Client::call` carries every request, including those of `get`, `graphql` and `send`. A `Client`
//! takes the process's one record of GitHub's limits itself (`Limits::of_process`; `Limits` has no
//! `Default` and no constructor, and `Client` has no way to be given another), and each of its
//! functions asks it whether a request may go before sending and tells it the answer after. There is
//! no trait to implement and no function that sends without asking: a request that skips the limit
//! cannot be made through this crate's API in a build that is not a test build. Test builds (this
//! crate's tests, and the crates that turn on the feature `loopback-only` for theirs) have one record
//! per test thread and `Limits::for_test()` for a clean one. The budget of looks (`budget`) and the clock (`clock`) are here
//! too, because the limit is measured on that clock and spent from that budget.
//!
//! What does not compile, from outside this crate:
//!
//! ```compile_fail
//! // no client holding limits of the caller's own
//! let _ = queue_http::Client::new("token", &queue_http::limit::Limits::of_process());
//! ```
//!
//! ```compile_fail
//! // no record of the caller's own to hold (no `Default`)
//! let _ = queue_http::limit::Limits::default();
//! ```
//!
//! ```compile_fail
//! // no record made in a build that is not a test build
//! let _ = queue_http::limit::Limits::for_test();
//! ```
//!
//! ```compile_fail
//! // no client aimed at another address in a program: `at_local` exists only in test builds
//! let _ = queue_http::Client::new("token").at_local("http://127.0.0.1:1");
//! ```
//!
//! ```compile_fail
//! // no gate of the caller's own that never holds
//! use queue_http::Gate;
//! ```
//!
//! ```compile_fail
//! // no client written out by hand: its fields are private
//! let _ = queue_http::Client { api: String::new() };
//! ```
//!
//! Test builds (feature `loopback-only`, and this crate's own tests) refuse any host that is not this
//! machine, with a panic that names the mistake. The root crate's tests do not turn the feature on.
#![forbid(unsafe_code)]
use serde_json::{json, Value};
use std::time::Duration;
use ureq::tls::{RootCerts, TlsConfig, TlsProvider};

pub use ureq::http::Uri;

pub mod budget;
pub mod clock;
pub mod limit;

use clock::Mono;
use limit::Limits;

const API: &str = "https://api.github.com";

/// The longest answer read, in bytes: set here, not left to the library's own default. GitHub's
/// largest answers (a page of 100 pull requests with their bodies) are a few hundred kilobytes.
pub const MAX_BODY_BYTES: u64 = 16 * 1024 * 1024;

/// How long a request may take, connect to last byte.
pub const TIMEOUT_SECS: u64 = 30;

/// This machine's clock, in seconds since the epoch: for words shown to a person, and for the end of
/// a rate limit that GitHub's answer does not date itself.
pub fn epoch() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// How the text of a request that was held by a limit (never sent) begins after its path: the callers
/// that write tell "held" from "refused" by it.
pub const NOT_SENT: &str = "not sent, ";

/// One answer of `Client::call`: the status, the text, the headers the limits are read from.
#[derive(Clone, Debug)]
pub struct Called {
    pub status: u16,
    pub text: String,
    pub heads: limit::Heads,
}

/// The two destinations have different credential and header rules.
pub enum Request<'a> {
    Api { method: &'a str, path: &'a str, body: Option<&'a Value>, etag: Option<&'a str>, version: Option<&'a str> },
    Webhook { url: &'a str, body: String },
}

#[derive(Debug)]
pub enum Outcome {
    Sent(Called),
    NotSent(String),
    MaybeSent(String),
}

impl Outcome {
    /// A writer needs to look before it repeats a request whose answer was lost.
    pub fn write_result(self) -> Result<Called, String> {
        match self {
            Self::Sent(r) => Ok(r),
            Self::NotSent(e) => Err(e),
            Self::MaybeSent(e) => Err(format!("{e} (the request may have been sent: look before writing again)")),
        }
    }
}

/// What an answer from GitHub amounts to. Status 0: none came (or the request was not sent because a
/// rate limit holds); the body then says why in `message`.
#[derive(Clone, Debug)]
pub struct Raw {
    pub status: u16,
    pub etag: Option<String>,
    pub body: Value,
    /// The size of the answer's text.
    pub bytes: usize,
    /// Whether a request went out (it counts against the allowance).
    pub sent: bool,
}

impl Raw {
    fn none(why: impl Into<String>, sent: bool) -> Raw {
        Raw { status: 0, etag: None, body: json!({"message": why.into()}), bytes: 0, sent }
    }
}

/// Which allowance a request spends: the search API has its own, every other REST call is `core`.
pub fn resource_of(path: &str) -> &'static str {
    if path == "/graphql" { "graphql" } else if path.starts_with("/search") { "search" } else { "core" }
}

pub struct Client {
    agent: ureq::Agent,
    token: String,
    /// The API root: GitHub's, except where a test points it at a server on this machine.
    api: String,
    limits: Limits,
    max_body: u64,
}


/// Whether the API root names this machine (only the guard of test builds asks).
#[cfg(any(test, feature = "loopback-only"))]
fn is_loopback(api: &str) -> bool {
    let rest = api.split_once("://").map_or(api, |(_, r)| r);
    let host = rest.split('/').next().unwrap_or("");
    // `http://localhost:1@elsewhere` names `elsewhere`: an address with user information is never this machine.
    if host.contains('@') {
        return false;
    }
    let host = if host.starts_with('[') { host.split(']').next().map(|h| format!("{h}]")).unwrap_or_default() } else { host.split(':').next().unwrap_or("").to_string() };
    matches!(host.as_str(), "127.0.0.1" | "localhost" | "[::1]")
}

impl Client {
    /// A client for GitHub, holding the process's one record of limits.
    pub fn new(token: &str) -> Client {
        Self::build(token, Duration::from_secs(TIMEOUT_SECS))
    }

    fn build(token: &str, timeout: Duration) -> Client {
        let tls = TlsConfig::builder().provider(TlsProvider::NativeTls).root_certs(RootCerts::PlatformVerifier).build();
        let config = ureq::Agent::config_builder().tls_config(tls).http_status_as_error(false).max_redirects(0).timeout_connect(Some(Duration::from_secs(TIMEOUT_SECS / 3))).timeout_global(Some(timeout)).user_agent("merge-queue");
        #[cfg(any(test, feature = "loopback-only"))]
        let config = config.proxy(None);
        let agent = config.build().into();
        Client { agent, token: token.to_string(), api: API.to_string(), limits: Limits::of_process(), max_body: MAX_BODY_BYTES }
    }

    /// The same client against a server on this machine (the tests of other crates): it still goes
    /// through the limits it holds, and is not reached through whatever proxy the machine has. Only in
    /// test builds (this crate's, and those that turn on `loopback-only`): there is no way to aim a
    /// client elsewhere in a program.
    #[cfg(any(test, feature = "loopback-only"))]
    pub fn at_local(mut self, api: &str) -> Client {
        self.api = api.to_string();
        self.agent = ureq::Agent::config_builder().proxy(None).http_status_as_error(false).max_redirects(0).timeout_global(Some(Duration::from_secs(10))).user_agent("merge-queue").build().into();
        self
    }

    /// In test builds: other bounds, to show that they hold (a short timeout, a small cap).
    #[cfg(any(test, feature = "loopback-only"))]
    pub fn bounded(mut self, timeout: Duration, max_body: u64) -> Client {
        self.agent = ureq::Agent::config_builder().proxy(None).http_status_as_error(false).max_redirects(0).timeout_connect(Some(timeout / 3)).timeout_global(Some(timeout)).user_agent("merge-queue").build().into();
        self.max_body = max_body;
        self
    }

    /// Words for a person, with the token taken out of them whatever put it there.
    fn plain(&self, s: impl std::fmt::Display) -> String {
        let s = s.to_string();
        if self.token.is_empty() { s } else { s.replace(&self.token, "***") }
    }

    /// The text of an answer, at most `max_body` bytes of it.
    fn read(&self, r: &mut ureq::http::Response<ureq::Body>) -> Result<String, String> {
        r.body_mut().with_config().limit(self.max_body).read_to_string().map_err(|e| self.plain(e))
    }

    pub fn api(&self) -> &str {
        &self.api
    }

    /// In test builds: a request to any host but this machine is a mistake of the test.
    fn guard(&self) {
        #[cfg(any(test, feature = "loopback-only"))]
        assert!(is_loopback(&self.api), "a test made a request to {}: tests talk to a server on this machine (`Client::at_local`), never to GitHub, so that they spend no real allowance and send no real token", self.api);
    }

    /// Why a request for this allowance is not sent now; None: go on.
    fn hold(&self, resource: &str) -> Option<String> {
        self.limits.blocks(resource, Mono::now()).map(|w| w.why)
    }

    /// One GET, with `etag` as `If-None-Match` when there is one, whatever it answers. A redirect is
    /// not followed (the agent has `max_redirects(0)`): GitHub answers 301 for a repository that was
    /// renamed, and following it would send the request on without the token (a redirected request
    /// never carries it); the 301 is the answer, and the caller says where the repository went.
    pub fn get(&self, path: &str, etag: Option<&str>) -> Raw {
        let r = match self.call(Request::Api { method: "GET", path, body: None, etag, version: None }) {
            Outcome::Sent(r) => r,
            Outcome::NotSent(e) => return Raw::none(e, false),
            Outcome::MaybeSent(e) => return Raw::none(e, true),
        };
        let body = match r.status {
            304 => Value::Null,
            200 => match serde_json::from_str(&r.text) {
                Ok(v) => v,
                Err(e) => return Raw::none(self.plain(e), true),
            },
            _ => serde_json::from_str(&r.text).unwrap_or_else(|_| json!({"message": r.text})),
        };
        Raw { status: r.status, etag: r.heads.etag, body, bytes: r.text.len(), sent: true }
    }

    /// Check the process hold before dispatch and observe even a response with a broken body.
    pub fn call(&self, request: Request<'_>) -> Outcome {
        let resource = match &request {
            Request::Api { path, .. } => resource_of(path),
            Request::Webhook { .. } => "webhook",
        };
        if let Some(why) = self.hold(resource) {
            return Outcome::NotSent(format!("{NOT_SENT}{why}"));
        }
        let sent = match request {
            Request::Webhook { url, body } => {
                #[cfg(any(test, feature = "loopback-only"))]
                assert!(is_loopback(url), "tests talk to a server on this machine");
                self.agent.post(url).header("Content-Type", "application/json").send(body)
            }
            Request::Api { method, path, body, etag, version } => {
                self.guard();
                match self.github(method, path, body, etag, version) {
                    Ok(sent) => sent,
                    Err(e) => return Outcome::NotSent(e),
                }
            }
        };
        let mut r = match sent {
            Ok(r) => r,
            Err(e) => {
                let before = match &e {
                    ureq::Error::Io(io) => io.kind() == std::io::ErrorKind::ConnectionRefused,
                    ureq::Error::Timeout(t) => matches!(t, ureq::Timeout::Resolve | ureq::Timeout::Connect),
                    other => matches!(other, ureq::Error::HostNotFound | ureq::Error::ConnectionFailed | ureq::Error::BadUri(_) | ureq::Error::Tls(_)),
                };
                return if before { Outcome::NotSent(self.plain(e)) } else { Outcome::MaybeSent(self.plain(e)) };
            }
        };
        let status = r.status().as_u16();
        let mut heads = limit::Heads::of(|n| r.headers().get(n).and_then(|v| v.to_str().ok()).map(str::to_string));
        let text = if status == 304 { Ok(String::new()) } else { self.read(&mut r) };
        let signals = heads.signals(status, resource, text.as_deref().unwrap_or(""));
        if let Some(d) = limit::decide(&signals, epoch()) {
            self.limits.observe(&signals.resource, d, Mono::now());
        }
        heads.heard = true;
        match text {
            Ok(text) => Outcome::Sent(Called { status, text, heads }),
            Err(e) => Outcome::MaybeSent(e),
        }
    }

    fn github(&self, method: &str, path: &str, body: Option<&Value>, etag: Option<&str>, version: Option<&str>) -> Result<Result<ureq::http::Response<ureq::Body>, ureq::Error>, String> {
        let url = format!("{}{path}", self.api);
        let auth = format!("Bearer {}", self.token);
        let accept = "application/vnd.github+json";
        let a = &self.agent;
        let sent = match (method, body) {
            ("GET", _) => {
                let mut rb = a.get(&url).header("Authorization", auth).header("Accept", accept);
                if let Some(v) = version {
                    rb = rb.header("X-GitHub-Api-Version", v);
                }
                if let Some(e) = etag {
                    rb = rb.header("If-None-Match", e);
                }
                rb.call()
            }
            ("DELETE", _) => a.delete(&url).header("Authorization", auth).header("Accept", accept).call(),
            ("PATCH", Some(b)) => a.patch(&url).header("Authorization", auth).header("Accept", accept).header("Content-Type", "application/json").send(b.to_string()),
            ("POST", Some(b)) => a.post(&url).header("Authorization", auth).header("Accept", accept).header("Content-Type", "application/json").send(b.to_string()),
            ("POST" | "PATCH", None) => return Err(format!("{method} {path}: no body")),
            _ => return Err(format!("{method} {path}: this client sends GET, POST, PATCH and DELETE only")),
        };
        Ok(sent)
    }

    /// One GraphQL POST, whatever it answers.
    pub fn graphql(&self, query: &str, vars: &Value) -> Raw {
        let body = json!({"query": query, "variables": vars});
        let r = match self.call(Request::Api { method: "POST", path: "/graphql", body: Some(&body), etag: None, version: None }) {
            Outcome::Sent(r) => r,
            Outcome::NotSent(e) => return Raw::none(e, false),
            Outcome::MaybeSent(e) => return Raw::none(format!("graphql: {e}"), true),
        };
        let parsed = serde_json::from_str(&r.text).unwrap_or_else(|_| json!({"message": r.text.chars().take(200).collect::<String>()}));
        Raw { status: r.status, etag: None, body: parsed, bytes: r.text.len(), sent: true }
    }

    /// One write (`POST`, `PATCH`, `DELETE`): the status and the body, and whether a request may have
    /// gone out (it counts against the allowance). A write that failed after it left (a timeout) is
    /// `Err` with `sent` true and says "may have been sent". The writes of the queue that are repeated
    /// are the ones where a repeat does no harm or where the caller looks first: commit statuses
    /// (same context replaces), labels, forced branch updates and deletes (a 404 is accepted), the
    /// comment (found again by its marker before another is made); a check run may be made twice.
    pub fn send(&self, method: &str, path: &str, body: Option<Value>) -> (Result<(u16, Value), String>, bool) {
        if !matches!(method, "POST" | "PATCH" | "DELETE") {
            return (Err(format!("{method} {path}: this client sends POST, PATCH and DELETE only")), false);
        }
        let outcome = self.call(Request::Api { method, path, body: body.as_ref(), etag: None, version: None });
        let sent = !matches!(outcome, Outcome::NotSent(_));
        let answer = outcome.write_result().map(|r| (r.status, serde_json::from_str(&r.text).unwrap_or(Value::Null)));
        (answer, sent)
    }
}

/// A tokenless client. The only operation exposed is an event POST.
pub struct Hook(Client);

impl Hook {
    pub fn new(limit: Duration) -> Hook {
        Hook(Client::build("", limit))
    }

    /// POST a JSON text; the status of the answer, or why none came (the words may name the address:
    /// the caller takes it out).
    pub fn post_json(&self, url: &str, body: String) -> Result<u16, String> {
        self.0.call(Request::Webhook { url, body }).write_result().map(|answer| answer.status)
    }
}

#[cfg(test)]
mod tests;
