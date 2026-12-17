use serde::Deserialize;

#[derive(Deserialize, schemars::JsonSchema, Clone, Debug)]
#[serde(deny_unknown_fields)]
pub struct Class {
    pub repo: String,
    pub label: Option<String>,
    pub mem_mb: u64,
    pub mem_min_mb: u64,
    pub threads: u32,
    pub max_running: usize,
    pub max_secs: u64,
    pub targets: u32,
    pub big_l3: bool,
    /// Jobs of this class keep the real per-slot path and the Docker socket. For jobs that
    /// start containers with directories mounted from the workspace.
    #[serde(default)]
    pub real_paths: bool,
    /// Jobs of this class run on Windows itself, not in the distro (`winslot.rs`).
    #[serde(default)]
    pub windows: bool,
}

impl Class {
    /// `budget_mb`: `host.mem_budget_mb`, 0 when the machine decides.
    pub(super) fn check(&self, budget_mb: u64) -> Result<(), String> {
        if self.threads == 0 || self.max_running == 0 || self.mem_mb == 0 || self.max_secs < 60 {
            return Err("class threads, max_running and mem_mb must be > 0 and max_secs >= 60".into());
        }
        if self.mem_min_mb > self.mem_mb || (!self.windows && budget_mb != 0 && self.mem_mb > budget_mb) {
            return Err("class mem_min_mb must be <= mem_mb and mem_mb must fit host.mem_budget_mb".into());
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use crate::config::{parse_with, parse, DEFAULTS, SAMPLE};

    #[test]
    fn a_file_can_change_one_class_and_keep_the_others() {
        let c = parse_with("[[class]]\nrepo = \"*\"\nlabel = \"docker\"\nmem_mb = 9999\nmem_min_mb = 0\nthreads = 2\nmax_running = 1\nmax_secs = 60\ntargets = 0\nbig_l3 = false\n\n[[class]]\nrepo = \"o/big\"\nmem_mb = 7000\nmem_min_mb = 0\nthreads = 8\nmax_running = 1\nmax_secs = 60\ntargets = 0\nbig_l3 = false\n", DEFAULTS).unwrap();
        let docker: Vec<_> = c.class.iter().filter(|k| k.label.as_deref() == Some("docker")).collect();
        assert_eq!((docker.len(), docker[0].mem_mb, docker[0].real_paths), (1, 9999, false));
        assert!(c.class.iter().any(|k| k.repo == "*" && k.label.is_none()) && c.class.iter().any(|k| k.repo == "o/big"));
    }

    #[test]
    fn class_floor_above_seed_rejected() {
        let t = SAMPLE.replace("mem_min_mb = 600", "mem_min_mb = 900");
        assert!(parse(&t).is_err());
    }

    #[test]
    fn class_seed_above_budget_rejected() {
        let t = SAMPLE.replace("mem_mb = 4000", "mem_mb = 9000");
        assert!(parse(&t).is_err());
    }
}
