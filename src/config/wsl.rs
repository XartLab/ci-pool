use serde::Deserialize;

#[derive(Deserialize, schemars::JsonSchema, Clone, Debug)]
#[serde(deny_unknown_fields)]
pub struct Wsl {
    pub distro: String,
    pub user: String,
    pub bin: String,
    pub slice: String,
    pub runner_group: u64,
    pub name_prefix: String,
    pub slots_dir: String,
    pub cache_dir: String,
    pub runner_dir: String,
    pub guest_config: String,
    pub hook: String,
    pub mem_max_factor: f64,
    pub tasks_max: u64,
    pub stop_secs: u64,
    /// Scale set name, which is also what workflows write in `runs-on`. A class with a label
    /// gets its own scale set named `<scale_set>-<label>`.
    #[serde(default = "default_scale_set")]
    pub scale_set: String,
    /// Every job sees its runner and work directory at this one path, whatever slot it got, so
    /// caches that record absolute paths (cargo, sccache, ccache) hit across slots. Each job gets
    /// its own mount view; the Docker socket is hidden in it because the Docker daemon would
    /// resolve that path outside the view. Empty turns this off for all classes.
    #[serde(default = "default_job_root")]
    pub job_root: String,
    /// Slots of jobs that run code from outside the repository (pull requests from forks):
    /// each has its own user, home, work directory and caches, all below this directory.
    #[serde(default = "default_outside_dir")]
    pub outside_dir: String,
    /// Those users are named `<outside_user><slot number>` and are created on first use.
    #[serde(default = "default_outside_user")]
    pub outside_user: String,
}

fn default_scale_set() -> String {
    "cp".into()
}

fn default_job_root() -> String {
    "/ci/w".into()
}

fn default_outside_dir() -> String {
    "/var/ci/outside".into()
}

fn default_outside_user() -> String {
    "cp-out".into()
}

impl Wsl {
    pub(super) fn check(&self) -> Result<(), String> {
        let jr = &self.job_root;
        if !jr.is_empty() && (!jr.starts_with('/') || jr.ends_with('/') || jr.chars().any(char::is_whitespace) || jr.starts_with(&self.slots_dir)) {
            return Err("wsl.job_root must be an absolute path without a trailing slash, outside wsl.slots_dir, or empty".into());
        }
        let ou = &self.outside_user;
        let od = &self.outside_dir;
        if ou.is_empty() || !ou.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_') || *ou == self.user || ou == "root" {
            return Err("wsl.outside_user must be a plain name that is neither wsl.user nor root".into());
        }
        if !od.starts_with('/') || od.ends_with('/') || [&self.slots_dir, &self.cache_dir].iter().any(|d| od.starts_with(d.as_str()) || d.starts_with(od.as_str())) {
            return Err("wsl.outside_dir must be an absolute path apart from wsl.slots_dir and wsl.cache_dir".into());
        }
        if self.mem_max_factor < 1.0 {
            return Err("wsl.mem_max_factor must be >= 1".into());
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use crate::config::{parse, SAMPLE};

    #[test]
    fn job_root_defaults_on_and_is_checked() {
        assert_eq!(parse(SAMPLE).unwrap().wsl.job_root, "/ci/w");
        let with = |v: &str| parse(&SAMPLE.replace("stop_secs = 15", &format!("stop_secs = 15\njob_root = \"{v}\"")));
        assert_eq!(with("").unwrap().wsl.job_root, "");
        assert!(with("ci/w").is_err() && with("/ci/w/").is_err() && with("/var/ci/slots/x").is_err());
    }

    #[test]
    fn memory_cap_factor_below_one_rejected() {
        let t = SAMPLE.replace("mem_max_factor = 3.0", "mem_max_factor = 0.5");
        assert!(parse(&t).is_err());
    }
}
