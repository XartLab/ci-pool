//! Ask the guest to reclaim disk space and report how many other commands are running.

use super::{base, decode, run_with};
use crate::config::Config;
use std::time::Duration;

/// What `guest-reclaim` says it did: MB removed, idle slots emptied, held slots that had
/// something kept, commands of someone else running in the distro, whether `fstrim` worked.
#[derive(Debug, PartialEq)]
pub struct DiskReclaimed {
    pub freed_mb: u64,
    pub slots: usize,
    pub busy: usize,
    pub sessions: usize,
    pub trimmed: bool,
}

fn parse_reclaimed(line: &str) -> Option<DiskReclaimed> {
    let word = |k: &str| line.split_whitespace().find_map(|w| w.strip_prefix(k));
    let num = |k: &str| word(k)?.parse::<u64>().ok();
    Some(DiskReclaimed { freed_mb: num("freed_mb=")?, slots: num("slots=")? as usize, busy: num("busy=")? as usize, sessions: num(crate::util::SESSIONS_KEY)? as usize, trimmed: word("trim=")? == "ok" })
}

/// Removes what idle slots keep until `need_mb` are free, and trims the distro's filesystems.
/// Named apart from `guest_reclaim`, which gives page cache back to the host.
pub fn guest_reclaim_disk(cfg: &Config, need_mb: u64) -> Result<DiskReclaimed, String> {
    let mut c = base(cfg);
    c.arg(&cfg.wsl.bin).args(["guest-reclaim", "--config", cfg.wsl.guest_config.as_str(), "--need-mb", &need_mb.to_string()]);
    let o = run_with(c, None, Duration::from_secs(3600))?;
    if o.code != Some(0) {
        return Err(format!("guest-reclaim exit {:?}: {}", o.code, decode(&o.stderr).trim()));
    }
    let text = decode(&o.stdout);
    parse_reclaimed(&text).ok_or_else(|| format!("guest-reclaim unreadable: {}", text.trim()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_the_guest_says_it_reclaimed_is_read_back() {
        assert_eq!(parse_reclaimed("guest-reclaim freed_mb=8200 slots=3 busy=1 sessions=0 trim=ok\n"), Some(DiskReclaimed { freed_mb: 8200, slots: 3, busy: 1, sessions: 0, trimmed: true }));
        assert_eq!(parse_reclaimed("guest-reclaim freed_mb=0 slots=0 busy=0 sessions=2 trim=failed").map(|r| (r.sessions, r.trimmed)), Some((2, false)));
        assert_eq!(parse_reclaimed("guest-reclaim: no such config"), None);
    }
}
