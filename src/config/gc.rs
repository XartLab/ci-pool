use serde::Deserialize;

#[derive(Deserialize, schemars::JsonSchema, Clone, Debug)]
#[serde(deny_unknown_fields)]
#[cfg_attr(windows, allow(dead_code))]
pub struct Gc {
    pub max_used_mb: u64,
    pub resume_used_mb: u64,
    pub emergency_used_mb: u64,
    pub workspace_idle_days: u64,
    pub diag_days: u64,
    pub builder_keep_mb: u64,
    pub warm_hours: u64,
    pub kill_used_mb: u64,
    pub keep_cache: Vec<String>,
}

impl Gc {
    /// The watermarks have to run in order, and a kept cache is a plain directory name.
    pub(super) fn check(&self) -> Result<(), String> {
        let g = self;
        if !(g.resume_used_mb < g.max_used_mb && g.max_used_mb <= g.emergency_used_mb && g.emergency_used_mb < g.kill_used_mb) || g.keep_cache.iter().any(|k| k.is_empty() || k.contains('/')) {
            return Err("gc needs resume_used_mb < max_used_mb <= emergency_used_mb < kill_used_mb and plain keep_cache directory names".into());
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use crate::config::{parse, SAMPLE};

    #[test]
    fn inverted_gc_watermarks_rejected() {
        assert!(parse(&SAMPLE.replace("resume_used_mb = 45000", "resume_used_mb = 65000")).is_err());
        assert!(parse(&SAMPLE.replace("emergency_used_mb = 75000", "emergency_used_mb = 50000")).is_err());
        assert!(parse(&SAMPLE.replace("kill_used_mb = 90000", "kill_used_mb = 70000")).is_err());
    }
}
