//! Inspect the install's home for doctor and restrict the new staging folder.
use std::os::windows::process::CommandExt;
use std::path::Path;
use std::process::Command;
use std::time::Duration;

use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;

use crate::prog;

/// Doctor needs every ACL entry, not just the tail that `run_limited` keeps.
fn probe(name: &str, cmd: &mut Command) -> Result<String, String> {
    let out = cmd.creation_flags(CREATE_NO_WINDOW).output().map_err(|e| format!("could not run {name}: {e}"))?;
    let stdout = String::from_utf8_lossy(&out.stdout);
    if !out.status.success() {
        return Err(format!("{name} failed ({}): {stdout}{}", out.status, String::from_utf8_lossy(&out.stderr)));
    }
    if stdout.trim().is_empty() {
        return Err(format!("{name} said nothing"));
    }
    Ok(stdout.trim().to_owned())
}

fn account() -> Result<String, String> {
    probe("whoami", &mut prog::whoami())
}

/// Gives the folder to the installing user and SYSTEM only: the inherited rights are removed.
pub(super) fn lock_down(dir: &Path) -> Result<(), String> {
    let me = account()?;
    let mut c = prog::icacls();
    c.arg(dir).args(["/inheritance:r", "/grant:r"]).arg(format!("{me}:(OI)(CI)F")).arg("SYSTEM:(OI)(CI)F");
    match super::trust::run_limited(c, Duration::from_secs(30)) {
        Ok((true, _)) => Ok(()),
        Ok((false, why)) | Err(why) => Err(format!("icacls could not restrict {}: {why}", dir.display())),
    }
}

/// The accounts that can write in a folder, from `icacls` output, other than the allowed ones (the
/// owner, administrators, SYSTEM, creator owner and the installing user). Deny entries are not writes.
pub fn others_can_write(icacls: &str, path: &str, allowed: &[&str]) -> Vec<String> {
    let mut out = Vec::new();
    for line in icacls.lines() {
        let line = line.trim();
        let line = line.strip_prefix(path).map_or(line, str::trim);
        let Some((who, rights)) = line.rsplit_once(":(") else { continue };
        let who = who.trim();
        if who.is_empty() || rights.contains("DENY") {
            continue;
        }
        let rights = format!("({rights}");
        let groups: Vec<&str> = rights.split(')').map(|g| g.trim_start_matches('(')).collect();
        let writes = groups.iter().any(|g| matches!(*g, "F" | "M" | "W" | "WD" | "AD" | "GA" | "GW" | "WDAC" | "WO"));
        let ok = allowed.iter().any(|a| who.eq_ignore_ascii_case(a));
        if writes && !ok && !out.contains(&who.to_string()) {
            out.push(who.to_string());
        }
    }
    out
}

/// A WARN when the home can be written by accounts other than its owner, administrators and SYSTEM:
/// a program placed there would run as the service. The rights of an existing home are never changed.
pub fn home_verdict(home: &Path) -> Option<(&'static str, String, String)> {
    let failed = |why: String| {
        Some(("WARN", format!("could not check who can write in {}: {why}", home.display()), format!("run `whoami` and `icacls \"{}\"` as the installing user, then rerun doctor", home.display())))
    };
    let acl = match probe("icacls", prog::icacls().arg(home)) {
        Ok(acl) => acl,
        Err(why) => return failed(why),
    };
    let who = match account() {
        Ok(who) => who,
        Err(why) => return failed(why),
    };
    let allowed = ["NT AUTHORITY\\SYSTEM", "BUILTIN\\Administrators", "CREATOR OWNER", who.as_str()];
    let others = others_can_write(&acl, &home.display().to_string(), &allowed);
    if others.is_empty() {
        return None;
    }
    Some(("WARN", format!("{} can be written by {}: a program placed there would run as the service", home.display(), others.join(", ")), format!("remove their write rights yourself (the install's rights are not changed): icacls \"{}\" /inheritance:r /grant:r \"{who}:(OI)(CI)F\" \"SYSTEM:(OI)(CI)F\" \"BUILTIN\\Administrators:(OI)(CI)F\"", home.display())))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::prog::fake::{always, Answer};
    use crate::prog::Prog;

    #[test]
    fn doctor_warns_when_the_acl_probe_cannot_start() {
        // A NUL in the argument makes Command fail before it starts the process.
        let _acl = always(Prog::Icacls, Answer::ok(""));
        let home = Path::new("bad\0home");
        let (level, what, fix) = home_verdict(home).expect("a failed probe cannot clear the home");
        assert_eq!(level, "WARN");
        assert!(what.contains("icacls") && what.contains(&*home.to_string_lossy()), "{what}");
        assert!(fix.contains("icacls"), "{fix}");
    }

    #[test]
    fn doctor_reports_stderr_when_icacls_fails_instead_of_clearing_the_home() {
        let _acl = always(Prog::Icacls, Answer::fail(5, "Access denied"));
        let _user = always(Prog::Whoami, Answer::ok("PC\\owner"));
        let (level, what, fix) = home_verdict(Path::new("D:\\pool")).expect("the ACL was not read");
        assert_eq!(level, "WARN");
        assert!(what.contains("icacls") && what.contains("Access denied"), "{what}");
        assert!(fix.contains("icacls \"D:\\pool\"") && !fix.contains("/grant"), "{fix}");
    }

    #[test]
    fn doctor_reports_a_failed_whoami_instead_of_recommending_a_grant() {
        let _acl = always(Prog::Icacls, Answer::ok("D:\\pool PC\\owner:(F)"));
        let _user = always(Prog::Whoami, Answer::fail(1, "identity unavailable"));
        let (level, what, fix) = home_verdict(Path::new("D:\\pool")).unwrap();
        assert_eq!(level, "WARN");
        assert!(what.contains("whoami") && what.contains("identity unavailable"), "{what}");
        assert!(fix.contains("whoami") && !fix.contains("/grant"), "{fix}");
    }

    #[test]
    fn doctor_checks_the_whole_acl_and_excludes_the_installing_user() {
        let _user = always(Prog::Whoami, Answer::ok("PC\\owner\r\n"));
        let _acl = prog::fake::queue(Prog::Icacls, vec![
            Answer::ok("D:\\pool Everyone:(W)\n PC\\owner:(F)\n NT AUTHORITY\\SYSTEM:(F)\n BUILTIN\\Users:(RX)\n"),
            Answer::ok("D:\\pool PC\\owner:(F)\n"),
        ]);
        let home = Path::new("D:\\pool");
        let (level, what, _) = home_verdict(home).unwrap();
        assert_eq!(level, "WARN");
        assert!(what.contains("Everyone") && !what.contains("PC\\owner"), "{what}");
        assert_eq!(home_verdict(home), None);
    }

    #[test]
    fn staging_cannot_grant_rights_when_whoami_failed_even_with_stdout() {
        let _user = always(Prog::Whoami, Answer { stdout: "PC\\wrong".into(), ..Answer::fail(1, "identity unavailable") });
        let why = lock_down(Path::new("staging")).unwrap_err();
        assert!(why.contains("whoami") && why.contains("identity unavailable"), "{why}");
        assert_eq!(prog::fake::started(Prog::Icacls), 0);
    }

    #[test]
    fn staging_reports_a_refused_acl_change() {
        let _user = always(Prog::Whoami, Answer::ok("PC\\owner"));
        let _acl = always(Prog::Icacls, Answer::fail(5, "Access denied"));
        let why = lock_down(Path::new("staging")).unwrap_err();
        assert!(why.contains("icacls") && why.contains("staging") && why.contains("Access denied"), "{why}");
    }

    #[test]
    fn a_home_that_others_can_write_is_said_with_the_icacls_line_and_nothing_is_changed() {
        let path = "D:\\pool";
        let text = "D:\\pool NT AUTHORITY\\SYSTEM:(OI)(CI)(F)\n       BUILTIN\\Administrators:(OI)(CI)(F)\n       PC\\owner:(OI)(CI)(F)\n       BUILTIN\\Users:(OI)(CI)(RX)\n       PC\\other:(OI)(CI)(M)\n       Everyone:(OI)(CI)(W)\n       PC\\denied:(DENY)(W)\n\nSuccessfully processed 1 files; Failed processing 0 files\n";
        let allowed = ["NT AUTHORITY\\SYSTEM", "BUILTIN\\Administrators", "CREATOR OWNER", "PC\\owner"];
        assert_eq!(others_can_write(text, path, &allowed), vec!["PC\\other".to_string(), "Everyone".to_string()]);
        assert!(others_can_write("D:\\pool BUILTIN\\Users:(OI)(CI)(RX)\n", path, &allowed).is_empty(), "read and execute is not write");
    }
}
