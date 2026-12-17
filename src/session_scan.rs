//! Count other commands from a complete procfs snapshot.
use std::{fs, path::Path};

/// Parent and session of a process, from a line of `/proc/<pid>/stat`. The name is in
/// parentheses and may hold spaces; the fields after it are state, ppid, process group, session.
fn stat_of(stat: &str) -> Option<(i64, i64)> {
    let mut f = stat.rsplit_once(')')?.1.split_whitespace();
    Some((f.nth(1)?.parse().ok()?, f.nth(1)?.parse().ok()?))
}

/// One process of the distro, as far as telling whose it is takes.
#[derive(Clone)]
struct Proc {
    pid: i64,
    ppid: i64,
    session: i64,
    exe: String,
    cgroup: String,
}

/// How many processes are someone else's command in the distro: compacting the image means
/// stopping the distro under them. Two places hold such commands:
/// - what is started from Windows (a shell, a build, this command) runs in the cgroup of WSL's
///   own init, beside init's helpers; this command's own session is not someone else;
/// - a login through a service (ssh, a console) gets a session scope of its own. WSL keeps one
///   such login per user by itself, a `login` started by init with its shell, and nobody types
///   there, so that pair is not counted.
/// A terminal does not tell: a getty always has one and so does every call of the pool.
/// (Measured: with nothing but the pool in the distro, six processes had a terminal.)
fn others(procs: &[Proc], own_session: i64) -> usize {
    let exe_of = |pid: i64| procs.iter().find(|p| p.pid == pid).map(|p| p.exe.as_str()).unwrap_or("");
    let wsl_login = |p: &Proc| p.exe.ends_with("/login") && exe_of(p.ppid) == "/init";
    procs
        .iter()
        .filter(|p| {
            let cg = p.cgroup.trim();
            if cg == "0::/init.scope" {
                return p.exe != "/init" && !p.exe.ends_with("/systemd") && p.session != own_session;
            }
            let scope = cg.rsplit('/').next().unwrap_or("");
            if cg.contains("/user.slice/") && scope.starts_with("session-") && scope.ends_with(".scope") {
                return !wsl_login(p) && !procs.iter().any(|q| q.pid == p.ppid && wsl_login(q));
            }
            false
        })
        .count()
}

pub(crate) fn sessions(root: &Path, executable: impl Fn(&Path) -> std::io::Result<std::path::PathBuf>) -> Result<usize, String> {
    let stat = |dir: &Path| fs::read_to_string(dir.join("stat")).map_err(|e| format!("{}/stat: {e}", dir.display()));
    let mut procs = Vec::new();
    for entry in fs::read_dir(root).map_err(|e| format!("/proc: {e}"))? {
        let entry = entry.map_err(|e| format!("/proc entry: {e}"))?;
        let Ok(pid) = entry.file_name().to_string_lossy().parse() else { continue };
        let dir = entry.path();
        let text = stat(&dir)?;
        let (ppid, session) = stat_of(&text).ok_or_else(|| format!("/proc/{pid}/stat is unreadable"))?;
        // Zombies and kernel threads (PF_KTHREAD in field 9) have no executable.
        let mut fields = text.rsplit_once(')').expect("parsed stat").1.split_whitespace();
        if fields.next() == Some("Z") || fields.nth(5).is_some_and(|s| s.parse::<u64>().is_ok_and(|flags| flags & 0x0020_0000 != 0)) {
            continue;
        }
        let exe = executable(&dir.join("exe")).map_err(|e| format!("/proc/{pid}/exe: {e}"))?.to_string_lossy().into_owned();
        let cgroup = fs::read_to_string(dir.join("cgroup")).map_err(|e| format!("/proc/{pid}/cgroup: {e}"))?;
        if !cgroup.trim().starts_with("0::/") {
            return Err(format!("/proc/{pid}/cgroup has no unified hierarchy"));
        }
        procs.push(Proc { pid, ppid, session, exe, cgroup });
    }
    let own = stat_of(&stat(&root.join("self"))?).ok_or("/proc/self/stat cannot be read")?.1;
    Ok(others(&procs, own))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn review_incomplete_live_shell_is_never_an_idle_distro() {
        let root = std::env::temp_dir().join(format!("cp-session-scan-{}", std::process::id()));
        fs::create_dir_all(root.join("self")).unwrap();
        fs::write(root.join("self/stat"), "900 (pool) S 2 900 900").unwrap();
        let shell = root.join("812");
        fs::create_dir_all(&shell).unwrap();
        let scan = || sessions(&root, |p| fs::read_to_string(p).map(Into::into));
        let fields = [("cgroup", "0::/init.scope"), ("stat", "812 (bash) S 2 812 812"), ("exe", "/bin/bash")];
        for (name, value) in fields { fs::write(shell.join(name), value).unwrap(); }
        assert_eq!(scan(), Ok(1));
        for (name, value) in fields {
            fs::remove_file(shell.join(name)).unwrap();
            assert!(scan().is_err(), "missing {name}");
            fs::write(shell.join(name), value).unwrap();
        }
        fs::remove_dir_all(&shell).unwrap();
        assert_eq!(scan(), Ok(0));
        fs::remove_dir_all(root).unwrap();
    }
}

#[cfg(test)]
mod classification {
    use super::*;
    #[test]
    fn someone_elses_command_in_the_distro_is_told_from_the_pools_own_and_from_services() {
        assert_eq!(stat_of("812 (bash) S 811 812 812 34816 812 4194560 1"), Some((811, 812)));
        assert_eq!(stat_of("77 (tmux: server) S 1 77 70 34817 -1 4194560 1"), Some((1, 70)), "a name with a space");
        assert_eq!(stat_of("garbage"), None);
        let p = |pid, ppid, session, exe: &str, cgroup: &str| Proc { pid, ppid, session, exe: exe.into(), cgroup: format!("{cgroup}\n") };
        let (init, kept) = ("0::/init.scope", "0::/user.slice/user-0.slice/session-c1.scope");
        // What a distro holds with nothing but the pool in it: nobody.
        let quiet = vec![
            p(1, 0, 1, "/usr/lib/systemd/systemd", init),
            p(2, 1, 0, "/init", init),
            p(175, 1, 175, "/sbin/agetty", "0::/system.slice/system-getty.slice/getty@tty1.service"),
            p(444, 2, 444, "/usr/bin/login", kept),
            p(469, 444, 469, "/usr/bin/bash", kept),
            p(453, 1, 453, "/usr/lib/systemd/systemd", "0::/user.slice/user-0.slice/user@0.service/init.scope"),
            p(898, 2, -1, "/init", init),
            p(900, 898, 900, "/opt/ci/bin/ci-pool", init),
            p(901, 900, 900, "/usr/sbin/fstrim", init),
        ];
        assert_eq!(others(&quiet, 900), 0);
        let with = |more: Vec<Proc>| others(&[quiet.clone(), more].concat(), 900);
        assert_eq!(with(vec![p(812, 2, 812, "/usr/bin/bash", init)]), 1, "a shell or a build started from Windows");
        // A login through ssh: its daemon's helper, the shell and what runs in it.
        let ssh = "0::/user.slice/user-1000.slice/session-7.scope";
        assert_eq!(with(vec![p(700, 600, 700, "/usr/sbin/sshd", ssh), p(701, 700, 701, "/usr/bin/bash", ssh), p(702, 701, 701, "/usr/bin/cargo", ssh)]), 3);
        // Something started from the shell WSL keeps is still someone's.
        assert_eq!(with(vec![p(470, 469, 469, "/usr/bin/make", kept)]), 1);
    }

}
