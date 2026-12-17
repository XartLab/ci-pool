use serde::Deserialize;

#[derive(Deserialize, schemars::JsonSchema, Clone, Debug)]
#[serde(deny_unknown_fields)]
pub struct Host {
    pub mem_budget_mb: u64,
    pub max_jobs: usize,
    pub poll_active_ms: u64,
    pub poll_idle_ms: u64,
    pub poll_threads: usize,
    /// The jobs read of a run stay as they are while the run's record does not change (a changed
    /// record is asked about at once, and so is one read less than 2 seconds after its update,
    /// the resolution of that time); for a run that is not completed they are asked for anyway
    /// after this long (some runs up to half as long again, so that they do not all fall due at
    /// once), in case a job queued without the record changing. A completed run is not asked
    /// about again.
    pub jobs_refresh_secs: u64,
    pub idle_kill_secs: u64,
    pub kill_grace_secs: u64,
    pub starve_secs: u64,
    pub linger_secs: u64,
    pub free_floor_mb: u64,
    pub host_mem_floor_mb: u64,
    pub target_cap_mb: u64,
    pub learn_min_secs: u64,
    pub strike_limit: u32,
    pub strike_backoff_secs: u64,
    pub strike_backoff_max_secs: u64,
    pub infra_hold_secs: u64,
    pub pin_domains: bool,
    /// The full path of `gh`, when it is not on `PATH` (a `gh` that setup unpacked itself). Empty: the one on `PATH`.
    #[serde(default)]
    pub gh: String,
    /// "poll" lists workflow runs over REST; "scaleset" has GitHub push jobs over a long poll.
    #[serde(default = "default_discovery")]
    pub discovery: String,
    /// Cancel the runs nobody waits for: those of a pull request's older commits when a newer
    /// commit has a run, and the waiting runs of a merged or closed pull request.
    #[serde(default = "default_true")]
    pub cancel_replaced: bool,
    /// With `cancel_replaced`, also cancel the waiting push runs of the default branch once a
    /// newer push of the same workflow has a run. Off where every commit of the default branch
    /// needs its own result.
    #[serde(default = "default_true")]
    pub cancel_replaced_pushes: bool,
    /// A command line, run through `cmd /C` for each entry that appears in or clears from
    /// `attention.json` (what needs a person), with at most 30 seconds. It reads `CI_POOL_ATTENTION`
    /// (`appeared` or `cleared`), `CI_POOL_ATTENTION_KEY`, `_MESSAGE`, `_FIX` and `_SINCE` from its
    /// environment, with what `cmd` reads as syntax (`& | < > ^ % ! "` and parentheses) replaced; the values
    /// arrive in environment variables, so quote them in the script (`echo "%CI_POOL_ATTENTION_MESSAGE%"`).
    /// The command's environment is the `CI_POOL_ATTENTION_*` ones and `PATH`, `SystemRoot`, `TEMP`, `TMP`,
    /// `USERPROFILE`, `COMSPEC`, `PATHEXT`, and the names listed in `attention_env`; nothing else of the
    /// pool's environment reaches it (so no credential does, whatever it is called). At most 6 calls are made in a minute: what
    /// comes beyond is one call with `CI_POOL_ATTENTION=more` that says how many. A command still running after the
    /// 30 seconds is ended with everything it started. Empty: no command is run; the file and the overview say it all the same.
    #[serde(default)]
    pub on_attention: String,
    /// Names of environment variables, besides the ones listed at `on_attention`, that command inherits
    /// (a proxy setting, a mail server). Nothing is inherited by being left out of this list.
    #[serde(default)]
    pub attention_env: Vec<String>,
}

fn default_discovery() -> String {
    "poll".into()
}

fn default_true() -> bool {
    true
}

/// `[host] gh` is the bare name or a full path: a relative path would name another file whenever the
/// program starts in another folder.
pub fn gh_problem(gh: &str) -> Option<String> {
    let g = gh.trim();
    let b = g.as_bytes();
    let absolute = g.starts_with('/') || g.starts_with("\\\\") || (b.len() > 2 && b[0].is_ascii_alphabetic() && b[1] == b':' && (b[2] == b'\\' || b[2] == b'/'));
    (!g.is_empty() && g != "gh" && !absolute).then(|| format!("host.gh = {g:?} is a relative path: give the full path of gh.exe (or leave it empty for the gh on PATH)"))
}

impl Host {
    pub(super) fn check(&self) -> Result<(), String> {
        if self.poll_threads == 0 {
            return Err("host.poll_threads must be > 0".into());
        }
        if self.strike_backoff_max_secs < self.strike_backoff_secs || self.infra_hold_secs == 0 || self.strike_limit == 0 {
            return Err("host.strike_backoff_max_secs must be >= strike_backoff_secs, infra_hold_secs and strike_limit must be > 0".into());
        }
        if let Some(why) = gh_problem(&self.gh) {
            return Err(why);
        }
        if self.discovery != "poll" && self.discovery != "scaleset" {
            return Err("host.discovery must be \"poll\" or \"scaleset\"".into());
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use crate::config::{parse, SAMPLE};

    #[test]
    fn host_gh_is_the_bare_name_or_a_full_path() {
        use super::gh_problem;
        for ok in ["", "gh", "C:\\tools\\gh.exe", "d:/x/gh.exe", "\\\\srv\\s\\gh.exe", "/usr/bin/gh"] {
            assert!(gh_problem(ok).is_none(), "{ok}");
        }
        for bad in ["tools\\gh.exe", "./gh.exe", "..\\gh", "C:gh.exe"] {
            assert!(gh_problem(bad).is_some_and(|m| m.contains("relative")), "{bad}");
        }
        assert!(parse(&SAMPLE.replace("[host]\n", "[host]\ngh = \"bin/gh\"\n")).is_err());
    }

    #[test]
    fn discovery_defaults_to_poll_and_is_validated() {
        let c = parse(SAMPLE).unwrap();
        assert_eq!((c.host.discovery.as_str(), c.wsl.scale_set.as_str()), ("poll", "cp"));
        let t = SAMPLE.replace("max_jobs = 4", "max_jobs = 4\ndiscovery = \"scaleset\"");
        assert_eq!(parse(&t).unwrap().host.discovery, "scaleset");
        assert!(parse(&SAMPLE.replace("max_jobs = 4", "max_jobs = 4\ndiscovery = \"webhook\"")).is_err());
    }

    #[test]
    fn strike_settings_are_validated() {
        assert!(parse(&SAMPLE.replace("strike_backoff_max_secs = 900", "strike_backoff_max_secs = 100")).is_err());
        assert!(parse(&SAMPLE.replace("infra_hold_secs = 30", "infra_hold_secs = 0")).is_err());
        assert!(parse(&SAMPLE.replace("strike_limit = 3", "strike_limit = 0")).is_err());
    }
}
