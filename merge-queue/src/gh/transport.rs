//! What carries the queue's requests to GitHub. `Net` is the network; in tests a scripted GitHub
//! (`gh/fake.rs`) takes its place, which is how every write sequence is cut between two of its
//! writes and finished on the next pass. What an answer means (the cache of conditional answers,
//! the rate limits) is the reader's: this only carries.
use super::*;

pub use queue_http::{Called as Reply, Outcome};

/// One request. `path` is under the API root (`/repos/...`; `/graphql` for GraphQL), `etag` makes
/// a GET conditional, `version` asks for that version of GitHub's API. A redirect is the answer and
/// is never followed (see `Reader::fetch`).
pub trait Wire: Send {
    fn call(&mut self, method: &str, path: &Path, body: Option<&Value>, etag: Option<&str>, version: Option<&str>) -> Outcome;
    /// Send to another API root from now on (a server on this machine, in the tests).
    fn at(&mut self, _api: &str) {}
}

/// GitHub over the network, with the token: every request goes through `queue_http::Client`, the
/// one place the queue talks HTTP. The client asks the process's one record of limits before it sends
/// and tells it the answer after, so a request made here cannot skip it.
pub struct Net {
    client: queue_http::Client,
    #[cfg(test)]
    token: String,
}

impl Net {
    pub fn new(token: &str) -> Net {
        Net { client: queue_http::Client::new(token), #[cfg(test)] token: token.to_string() }
    }
}

impl Wire for Net {
    fn call(&mut self, method: &str, path: &Path, body: Option<&Value>, etag: Option<&str>, version: Option<&str>) -> Outcome {
        self.client.call(queue_http::Request::Api { method, path: path.as_str(), body, etag, version })
    }

    /// Only in test builds, and only a server on this machine (`Client::at_local` panics on any other).
    #[cfg(test)]
    fn at(&mut self, api: &str) {
        self.client = queue_http::Client::new(&self.token).at_local(api);
    }
}
