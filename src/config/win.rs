use serde::Deserialize;

/// Jobs that run on Windows itself.
#[derive(Deserialize, schemars::JsonSchema, Clone, Debug, Default)]
#[serde(deny_unknown_fields, default)]
pub struct Win {
    /// Where the Windows runner package, slots and tools live. Empty: `<state_dir>/win`.
    pub dir: String,
    /// What Windows jobs may use together. 0: derived from the machine's memory and the VM's.
    pub mem_budget_mb: u64,
}
