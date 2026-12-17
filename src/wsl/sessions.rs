//! The count of commands of someone else in the distro, asked of the guest.

use super::{base, decode, run_with};
use crate::config::Config;
use std::time::Duration;

/// What is known of commands someone else runs in the distro (`guest-reclaim` counts them; a distro that does not answer cannot).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Sessions {
    Unknown,
    Count(usize),
}

/// The arguments of the count-only query (no slot is removed by it: it has no `--need-mb` to meet).
fn sessions_args(cfg: &Config) -> Vec<String> {
    vec![cfg.wsl.bin.clone(), "guest-sessions".into()]
}

/// What the count says when the guest has no `guest-sessions`: it is older than this program.
pub const GUEST_TOO_OLD: &str = "the guest in the distro is older than this program: run `ci-pool setup`";

/// How many commands of someone else run in the distro now. Only counts: `guest-reclaim` also removes
/// what idle slots keep, and a question must not cost every repository its warm slot.
pub fn guest_sessions(cfg: &Config) -> Result<usize, String> {
    let mut c = base(cfg);
    c.args(sessions_args(cfg));
    let o = run_with(c, None, Duration::from_secs(60))?;
    if o.code != Some(0) {
        let said = decode(&o.stderr);
        // The guest in the distro is an older program: it has no such command (its parser says so), and a count is not what is missing.
        if said.contains("unrecognized subcommand") {
            return Err(GUEST_TOO_OLD.to_string());
        }
        return Err(format!("guest-sessions exit {:?}: {}", o.code, said.trim()));
    }
    let text = decode(&o.stdout);
    crate::util::parse_sessions(&text).ok_or_else(|| format!("guest-sessions unreadable: {}", text.trim()))
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_count_of_sessions_is_a_query_that_removes_nothing() {
        let cfg = crate::config::parse_with("", crate::config::DEFAULTS).unwrap();
        let args = super::sessions_args(&cfg);
        assert_eq!(args.len(), 2, "{args:?}");
        assert!(args[1] == "guest-sessions" && !args.iter().any(|a| a.contains("reclaim") || a.contains("need-mb")), "{args:?}");
    }
}
