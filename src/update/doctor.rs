//! Read-only checks of the installed version, update record and live launcher.
use super::{acl, blocked, doctor_verdict, given_up_lines, handover, layout, now, plain_line, proc, Config, Path, State};

/// The doctor's lines: what the last update did, whether a newer release is known, and what is
/// wrong with the layout (`layout::verdicts`). Nothing asks the network (`doctor` and the MCP tool
/// must never wait on it) and nothing changes: the state is what the supervisor's daily look, the
/// launcher and `ci-pool update` last saw. With `[update] auto` on, a look that has not happened
/// for three days is a WARN too.
pub fn doctor_lines(cfg: &Config, home: &Path) -> Vec<(&'static str, String, String)> {
    let mut v = Vec::new();
    let st = match State::read(&cfg.state_dir) {
        Ok(st) => st,
        Err(e) => {
            v.push(("FAIL", e, "repair update.json before enabling automatic updates".into()));
            State::default()
        }
    };
    let loaded = layout::Current::load(home);
    let last = st.failed.as_ref().map(|f| format!("{}: {}", f.version, f.why)).unwrap_or_default();
    if proc::launcher_alive(&cfg.state_dir) {
        if let Err(e) = proc::read_launcher(&cfg.state_dir) {
            v.push(("FAIL", e, "check free space and write permissions in the state directory".into()));
        }
    }
    if let Some((version, jobs)) = handover(&cfg.state_dir) {
        v.push(("PASS", layout::handover_text(&version, jobs), String::new()));
    }
    if let Some(why) = blocked(&cfg.state_dir) {
        v.push(("WARN", format!("the supervisor cannot start: {why}"), "fix that; the launcher starts it again by itself".into()));
    }
    if let layout::Loaded::Ok(c) = &loaded {
        v.extend(given_up_lines(c, &last));
    }
    v.extend(layout::verdicts(&loaded, &|n| layout::program(home, n).is_file(), proc::supervisor_running(cfg) || proc::live_launcher(&cfg.state_dir).is_some(), now(), &last));
    if let Some(l) = plain_line(proc::supervisor_running(cfg), proc::live_launcher(&cfg.state_dir).is_some(), layout::program(home, layout::HOME).is_file(), home) {
        v.push(l);
    }
    if let Some(l) = acl::home_verdict(home) {
        v.push(l);
    }
    let state = Path::new(&cfg.state_dir);
    for p in [layout::Current::path(home), state.join("update.json"), state.join("update.lock"), state.join("launcher.lock")] {
        if let Some(l) = file_verdict(&p) {
            v.push(l);
        }
    }
    let installed = match &loaded {
        layout::Loaded::Ok(c) => layout::version_of(c.running()).map(str::to_string),
        _ => None,
    }
    .unwrap_or_else(|| env!("CARGO_PKG_VERSION").to_string());
    if let Some(l) = doctor_verdict(&st, &installed, Some(st.latest.as_str()).filter(|l| !l.is_empty()), now()) {
        v.push(l);
        return v;
    }
    let silent_days = now().saturating_sub(st.checked_at) / 86400;
    if cfg.update.auto && st.checked_at > 0 && silent_days >= 3 {
        v.push(("WARN", format!("[update] auto is on, but the releases were last looked at {silent_days} days ago"), "the supervisor looks once a day while no job runs; `ci-pool update --check` looks now".into()));
    }
    v
}

/// A file the update needs to write that is there and cannot be (read-only) or read (unreadable).
pub fn file_verdict(p: &Path) -> Option<(&'static str, String, String)> {
    let md = match std::fs::metadata(p) {
        Ok(m) if m.is_file() => m,
        Ok(_) => return Some(("FAIL", format!("{} is not a file", p.display()), "move the directory out of the way".into())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
        Err(e) => return Some(("FAIL", format!("cannot inspect {}: {e}", p.display()), "check the file's permissions".into())),
    };
    if md.permissions().readonly() {
        return Some(("FAIL", format!("{} is read-only: the update cannot record what it does", p.display()), format!("clear the read-only attribute (attrib -r \"{}\")", p.display())));
    }
    std::fs::File::open(p).err().map(|e| ("FAIL", format!("{} cannot be read: {e}", p.display()), "check the file's permissions".into()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::super::tests::tree;

    #[test]
    fn doctor_names_unusable_locks_and_corrupt_update_and_live_launcher_state() {
        use crate::prog::{fake, Prog};
        let _acl = fake::always(Prog::Icacls, fake::Answer::ok("SYSTEM:(F)"));
        let _user = fake::always(Prog::Whoami, fake::Answer::ok("user"));
        let home = tree("doctor-locks");
        let mut cfg = crate::config::parse(crate::config::SAMPLE).unwrap();
        cfg.state_dir = home.to_string_lossy().into_owned();
        let held = proc::take_launcher_lock(&cfg.state_dir).unwrap();
        std::fs::create_dir(home.join("update.lock")).unwrap();
        for name in ["launcher.json", "update.json"] {
            std::fs::write(home.join(name), "{").unwrap();
        }
        let lines = doctor_lines(&cfg, &home);
        for name in ["update.lock", "launcher.json", "update.json"] {
            assert!(lines.iter().any(|(level, what, fix)| *level == "FAIL" && what.contains(name) && !fix.is_empty()), "{name}: {lines:?}");
        }
        drop(held);
        assert!(!doctor_lines(&cfg, &home).iter().any(|(_, what, _)| what.contains("launcher.json")));
        std::fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn a_file_the_update_cannot_write_or_read_is_a_doctor_line() {
        let d = tree("filev");
        let f = d.join("update.json");
        assert_eq!(file_verdict(&f), None, "nothing there is nothing to say");
        std::fs::write(&f, "{}").unwrap();
        assert_eq!(file_verdict(&f), None);
        let mut perm = std::fs::metadata(&f).unwrap().permissions();
        perm.set_readonly(true);
        std::fs::set_permissions(&f, perm.clone()).unwrap();
        let (level, what, fix) = file_verdict(&f).unwrap();
        assert!(level == "FAIL" && what.contains("read-only") && fix.contains("attrib -r"), "{what}");
        perm.set_readonly(false);
        std::fs::set_permissions(&f, perm).unwrap();
        let _ = std::fs::remove_dir_all(&d);
    }

}
