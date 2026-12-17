//! The Linux half follows the program that runs, not the update: when the supervisor starts it
//! compares the guest's version with its own and puts its own in, when no job runs in the distro.
//! A revert of an update therefore needs no special case (the old program starts, and puts its own
//! guest in), and nobody runs a whole `setup` during an update.
//!
//! This is the one-step guest install that `ci-pool setup --guest-only` of the setup change will do;
//! until that is merged it is this small piece, behind `guest_action` so the decision has tests.

/// The Linux binary this program carries (empty in a build made without one).
const GUEST: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/guest.bin"));

#[derive(Debug, PartialEq)]
pub enum GuestAction {
    /// The guest is what this program needs, or cannot be changed by it.
    Fine,
    Install,
    /// The guest differs but jobs run in the distro: new jobs wait until they end.
    Hold(usize),
    /// The guest cannot work with this program and this build has none to put in.
    Stale(String),
}

/// What to do about the guest that answered `guest-info` with `proto` and `version` (None for a
/// guest from before the version was printed).
pub fn guest_action(proto: u32, want_proto: u32, version: Option<&str>, own: &str, jobs_in_distro: usize, can_install: bool) -> GuestAction {
    let same = proto == want_proto && version == Some(own);
    if same {
        return GuestAction::Fine;
    }
    if !can_install {
        return if proto == want_proto { GuestAction::Fine } else { GuestAction::Stale(format!("guest proto {proto} != supervisor proto {want_proto}: reinstall the guest (`ci-pool setup`)")) };
    }
    if jobs_in_distro > 0 { GuestAction::Hold(jobs_in_distro) } else { GuestAction::Install }
}

/// `version=X.Y.Z` of a `guest-info` answer.
pub fn parse_version(text: &str) -> Option<String> {
    text.split_whitespace().find_map(|kv| kv.strip_prefix("version=")).map(str::to_string)
}

pub fn can_install() -> bool {
    !GUEST.is_empty()
}

/// Puts this program's Linux binary in the distro (written beside, then moved into place, so a
/// running guest command never sees half of it). 120 s at most.
pub trait GuestStep {
    fn run(&self, cfg: &crate::config::Config) -> Result<String, String>;
}

/// This program's own embedded binary, copied in. When the setup change is merged, the real step is
/// `setup::guest_step_here(cfg)` (the same one step as `ci-pool setup --guest-only`): `install`
/// below then calls that instead of `Embedded`, and this type and `GUEST` go.
pub struct Embedded;

impl GuestStep for Embedded {
    fn run(&self, cfg: &crate::config::Config) -> Result<String, String> {
        if GUEST.is_empty() {
            return Err("this build carries no Linux binary".into());
        }
        crate::setup::root(&cfg.wsl.distro, &["/bin/sh", "-c", "set -e; mkdir -p \"$(dirname \"$0\")\"; cat > \"$0.new\"; chmod 755 \"$0.new\"; mv \"$0.new\" \"$0\"", &cfg.wsl.bin], Some(GUEST.to_vec()), 120).map(|_| format!("{} ({} KB)", cfg.wsl.bin, GUEST.len() / 1024))
    }
}

pub fn install(cfg: &crate::config::Config) -> Result<(), String> {
    Embedded.run(cfg).map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_guest_follows_the_program_that_runs_and_waits_for_jobs() {
        let a = |p, v: Option<&str>, jobs, can| guest_action(p, 3, v, "0.2.0", jobs, can);
        assert_eq!(a(3, Some("0.2.0"), 5, true), GuestAction::Fine);
        assert_eq!(a(3, Some("0.1.0"), 0, true), GuestAction::Install);
        assert_eq!(a(3, None, 0, true), GuestAction::Install, "a guest from before it said its version");
        assert_eq!(a(2, Some("0.2.0"), 0, true), GuestAction::Install, "another protocol");
        assert_eq!(a(3, Some("0.1.0"), 2, true), GuestAction::Hold(2), "new jobs wait for the two that run");
        // A build with no Linux binary cannot change it: the protocol has to fit, the version need not.
        assert_eq!(a(3, Some("0.1.0"), 0, false), GuestAction::Fine);
        assert!(matches!(a(2, Some("0.2.0"), 0, false), GuestAction::Stale(m) if m.contains("proto 2")));
        assert_eq!(parse_version("proto=3 version=0.2.0"), Some("0.2.0".into()));
        assert_eq!(parse_version("proto=3"), None);
    }
}
