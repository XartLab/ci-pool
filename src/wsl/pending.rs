//! The marker of a distro restart that setup left pending.

use crate::config::Config;

/// The marker of a distro restart that nothing could do yet (jobs were running): the state
/// folder's `restart-pending`, which says since when and why. Setup writes it, the supervisor
/// restarts the distro when no job runs in it and removes it, `doctor` names it.
pub fn restart_marker(cfg: &Config) -> String {
    cfg.marker_path("restart-pending")
}

/// The text of the marker: seconds since the epoch on the first line, the reason after it.
pub fn pending_text(since: u64, reason: &str) -> String {
    format!("{since}\n{}\n", reason.replace('\n', " "))
}

/// (since, reason) from the text of the marker; None when it is not one.
pub fn parse_pending(text: &str) -> Option<(u64, String)> {
    let (first, rest) = text.split_once('\n')?;
    Some((first.trim().parse().ok()?, rest.trim().to_string()))
}

/// The pending restart of the distro, if the marker is there. A marker that cannot be read is still pending (since 0).
pub fn restart_pending(cfg: &Config) -> Option<(u64, String)> {
    let path = restart_marker(cfg);
    if !std::path::Path::new(&path).exists() {
        return None;
    }
    Some(std::fs::read_to_string(&path).ok().and_then(|t| parse_pending(&t)).unwrap_or((0, "the marker could not be read".into())))
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_pending_restart_marker_round_trips_and_a_bad_one_is_not_a_time() {
        let t = super::pending_text(1_700_000_000, "wsl.conf changed\nwhile jobs ran");
        assert_eq!(super::parse_pending(&t), Some((1_700_000_000, "wsl.conf changed while jobs ran".to_string())));
        assert_eq!(super::parse_pending("x\nwhy"), None);
        assert_eq!(super::parse_pending(""), None);
    }
}
