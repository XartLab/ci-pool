//! How `update` ends: the lines it prints last, in the forms `setup` ends in.
use super::{installed_version, layout};
use std::path::{Path, PathBuf};

/// The program the install runs after an update: its version, its file, and the version the service is
/// still trying (not yet the installed one).
#[derive(Debug, PartialEq)]
pub struct Installed {
    pub version: String,
    pub path: PathBuf,
    pub trying: Option<String>,
}

/// How `update` ends, in the forms `setup` ends in (`setup::closing_lines`): a failure puts ONE line
/// `blocked: update: <why>` (a reason of several lines is cut to its first); the text says which program is
/// installed now (a version that is only being tried is not it); and `program: '<path>'` is the LAST line only
/// when the installed file is the program that ran this command, so use that path from then on.
pub fn closing_lines(res: &Result<(), String>, installed: Option<&Installed>, ran: Option<&Path>) -> Vec<String> {
    let mut out = Vec::new();
    if let Err(e) = res {
        out.push(format!("blocked: update: {}", e.lines().next().unwrap_or("").trim()));
    }
    let Some(inst) = installed else { return out };
    out.push(match &inst.trying {
        Some(t) => format!("installed: version {} at {} (version {t} is being tried by the service and is not the installed one yet)", inst.version, inst.path.display()),
        None => format!("installed: version {} at {}", inst.version, inst.path.display()),
    });
    let same = ran.is_some_and(|r| r.canonicalize().ok().is_some_and(|r| Some(r) == inst.path.canonicalize().ok()));
    if same {
        out.extend(crate::setup::program_line(&inst.path.display().to_string()));
    }
    out
}

/// What `current.json` of the home of `path` says runs.
pub fn installed_in(path: &str) -> Option<Installed> {
    let home = Path::new(path).parent()?;
    let layout::Loaded::Ok(cur) = layout::Current::load(home) else { return None };
    let version = installed_version(home, &cur).ok()?;
    Some(Installed { version, path: layout::program(home, cur.running()), trying: (!cur.trying.is_empty()).then(|| layout::version_of(&cur.trying).unwrap_or(&cur.trying).to_string()) })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn update_ends_like_setup_blocked_line_for_a_failure_the_installed_program_and_program_only_for_the_one_that_ran() {
        let d = std::env::temp_dir().join(format!("cp-end-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        let (a, b) = (d.join("a.exe"), d.join("b.exe"));
        std::fs::write(&a, b"x").unwrap();
        std::fs::write(&b, b"y").unwrap();
        let inst = Installed { version: "1.2.3".into(), path: a.clone(), trying: None };
        let ok = closing_lines(&Ok(()), Some(&inst), Some(&a));
        assert_eq!(ok.len(), 2, "{ok:?}");
        assert!(ok[0].starts_with("installed: version 1.2.3 at ") && ok[1].starts_with("program: '") && ok[1].contains("a.exe"));
        // Another program ran it: the installed one is named, and no `program:` line is printed.
        let other = closing_lines(&Ok(()), Some(&inst), Some(&b));
        assert_eq!(other.len(), 1, "{other:?}");
        // A failure says so in one `blocked:` line, before the rest, cut to its first line.
        let bad = closing_lines(&Err("no room\nsecond line".into()), Some(&inst), Some(&a));
        assert_eq!(bad[0], "blocked: update: no room");
        assert_eq!(bad.len(), 3);
        // A version that is only being tried is not the installed one.
        let trying = Installed { version: "1.2.3".into(), path: a.clone(), trying: Some("1.3.0".into()) };
        let t = closing_lines(&Ok(()), Some(&trying), None);
        assert_eq!(t.len(), 1);
        assert!(t[0].contains("1.3.0 is being tried") && t[0].contains("not the installed one yet"), "{t:?}");
        assert_eq!(closing_lines(&Err("x".into()), None, None), vec!["blocked: update: x".to_string()]);
        let _ = std::fs::remove_dir_all(&d);
    }
}
