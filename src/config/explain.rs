use serde::Deserialize;

/// A model's sentence for failures no rule knows. Off until `repos` names a repository: the
/// end of a failed job's log leaves the machine for wherever `url` leads.
#[derive(Deserialize, schemars::JsonSchema, Clone, Debug)]
#[serde(deny_unknown_fields, default)]
pub struct Explain {
    /// An OpenAI-compatible chat completions address, e.g. a gateway on this machine.
    pub url: String,
    pub model: String,
    /// The repositories whose failures may be sent, as owner/name.
    pub repos: Vec<String>,
    /// The name of an environment variable holding the key, when the address wants one.
    pub key_env: String,
    pub timeout_secs: u64,
    /// Whether the model is also asked which of the pool's tools to run first. Switch it off for
    /// a model that describes a failure well and picks tools badly: it is then asked for the
    /// sentence and who has to act only, and a tool it names anyway is not believed.
    pub next: bool,
}

impl Default for Explain {
    fn default() -> Self {
        Explain { url: String::new(), model: String::new(), repos: Vec::new(), key_env: String::new(), timeout_secs: 0, next: true }
    }
}
