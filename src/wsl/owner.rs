use super::{Config, Duration, Fail, Out, base, decode, failed, run_with};

/// Who serves a distro: the state folder of the supervisor (what its jobs, its caches and its config are kept by), the program that
/// runs it on this machine, and since when. Two supervisors with different state folders on one distro would stop each other's
/// jobs and write each other's guest config, so the distro says who serves it (`claim_distro`).
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Owner {
    pub state_dir: String,
    pub pid: u32,
    pub since: u64,
}

impl Owner {
    pub fn this(cfg: &Config) -> Owner {
        Owner { state_dir: cfg.state_dir.clone(), pid: std::process::id(), since: crate::util::now() }
    }
}

/// The file in the distro that says who serves it: under the pool's run folder there (`/run` is emptied when the distro stops, as are
/// its jobs), named by the distro.
pub fn owner_file(distro: &str) -> String {
    let name: String = distro.chars().map(|c| if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') { c } else { '_' }).collect();
    format!("/run/ci-pool/{name}.owner")
}

/// What the owner file says to the supervisor that reads it.
#[derive(Debug, PartialEq)]
pub enum Verdict {
    /// The file is of an earlier run of this very state folder, or of a program that is gone: it is taken over.
    Take,
    /// Another supervisor, alive, serves the distro.
    Rival(Owner),
    /// The file says nothing that can be read (it may be half written): nothing is taken over.
    Unreadable(String),
}

fn same_folder(a: &str, b: &str) -> bool {
    let norm = |s: &str| s.replace('\\', "/").trim_end_matches('/').to_lowercase();
    norm(a) == norm(b)
}

/// Whether the program that wrote an owner file (at `since`) still runs: a pid that runs is not enough, since Windows hands a pid
/// to another program once it is free. `started` is when the program that has the pid now started (None: not readable).
pub fn owner_alive(running: bool, started: Option<u64>, since: u64) -> bool {
    running && started.is_none_or(|s| s <= since + 2)
}

/// What the text of the owner file means for `me`; `alive` says whether the program of this pid (that wrote the file at the
/// time given) runs on this machine. Pure.
pub fn judge_owner(file: &str, me: &Owner, alive: &dyn Fn(u32, u64) -> bool) -> Verdict {
    match serde_json::from_str::<Owner>(file.trim()) {
        Err(e) => Verdict::Unreadable(format!("{e}: {:?}", file.trim().chars().take(80).collect::<String>())),
        Ok(o) if same_folder(&o.state_dir, &me.state_dir) || o.pid == me.pid || !alive(o.pid, o.since) => Verdict::Take,
        Ok(o) => Verdict::Rival(o),
    }
}

/// How a claim of the distro came out.
#[derive(Debug, PartialEq)]
pub enum Claim {
    Taken,
    Rival(Owner),
}

const OWNER_SECS: u64 = 20;

/// One `sh` command in the distro, as root, on the owner file, with `input` on its standard input.
fn owner_sh(cfg: &Config, script: &str, input: &str) -> Result<Out, Fail> {
    let mut c = base(cfg);
    c.args(["/bin/sh", "-c", script, "sh", &owner_file(&cfg.wsl.distro)]);
    run_with(c, Some(input.as_bytes().to_vec()), Duration::from_secs(OWNER_SECS)).map_err(Fail::NoAnswer)
}

/// The distro is served by `me`: the owner file is created (with `noclobber`, so only one creates it) or, when it is of an earlier run of
/// this state folder or of a program that is gone, replaced. Another supervisor that is alive keeps it: `Claim::Rival`.
pub fn claim_distro(_image: &crate::supervisor::ImageLock, cfg: &Config, me: &Owner) -> Result<Claim, Fail> {
    let mine = serde_json::to_string(me).map_err(|e| Fail::Other(e.to_string()))?;
    let make = "mkdir -p /run/ci-pool && set -C && cat > \"$1\"";
    if owner_sh(cfg, make, &mine)?.code == Some(0) {
        return Ok(Claim::Taken);
    }
    let read = owner_sh(cfg, "cat -- \"$1\"", "")?;
    if read.code != Some(0) {
        return Err(failed(&read, format!("the file that says who serves the distro could not be made or read: {}", decode(&read.stderr).trim())));
    }
    match judge_owner(&decode(&read.stdout), me, &|pid, since| owner_alive(crate::winsys::pid_alive(pid), crate::winsys::process_started(pid), since)) {
        Verdict::Rival(o) => Ok(Claim::Rival(o)),
        Verdict::Unreadable(why) => Err(Fail::Other(format!("the file that says who serves the distro cannot be read ({why}): remove it with `wsl -d {} -u root rm {}` if no supervisor runs", cfg.wsl.distro, owner_file(&cfg.wsl.distro)))),
        Verdict::Take => {
            // The image lock spans the read and replacement. Publish the new owner in one rename.
            let replace = r#"cat > "$1.new" && mv -f -- "$1.new" "$1""#;
            let out = owner_sh(cfg, replace, &mine)?;
            if out.code != Some(0) {
                return Err(failed(&out, format!("cannot replace the distro owner: exit {:?}: {}", out.code, decode(&out.stderr).trim())));
            }
            Ok(Claim::Taken)
        }
    }
}

/// Gives the distro up (at the end): the file goes only when it is still this supervisor's.
pub fn release_distro(cfg: &Config, me: &Owner) -> Result<(), String> {
    let mine = serde_json::to_string(me).map_err(|e| e.to_string())?;
    let out = owner_sh(cfg, "[ \"$(cat -- \"$1\")\" = \"$(cat)\" ] && rm -- \"$1\"", &mine)?;
    if out.code != Some(0) {
        return Err(format!("cannot release the distro claim: exit {:?}: {}", out.code, decode(&out.stderr).trim()));
    }
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{parse, SAMPLE};
    fn owner(dir: &str, pid: u32) -> Owner {
        Owner { state_dir: dir.into(), pid, since: 1_800_000_000 }
    }

    #[test]
    fn a_distro_says_who_serves_it_by_a_file_named_after_it_under_the_pools_run_folder() {
        assert_eq!(owner_file("rocky10"), "/run/ci-pool/rocky10.owner");
        assert_eq!(owner_file("My Distro/../x"), "/run/ci-pool/My_Distro_.._x.owner", "no path of its own, whatever the name");
    }

    #[test]
    fn a_second_supervisor_on_the_distro_of_a_live_one_with_another_state_folder_is_told_so_and_a_dead_or_earlier_one_is_taken_over() {
        let me = owner("D:/state/a", 100);
        let alive = |pid: u32, _since: u64| pid == 200;
        let json = |o: &Owner| serde_json::to_string(o).unwrap();
        // Another state folder, its program runs: the distro is not ours.
        assert_eq!(judge_owner(&json(&owner("D:/state/b", 200)), &me, &alive), Verdict::Rival(owner("D:/state/b", 200)));
        // The program is gone (the supervisor crashed and the distro was not restarted): the file is stale.
        assert_eq!(judge_owner(&json(&owner("D:/state/b", 300)), &me, &alive), Verdict::Take);
        // Our own state folder (an earlier run of this supervisor), in any spelling, alive or not.
        assert_eq!(judge_owner(&json(&owner("d:\\State\\A\\", 200)), &me, &alive), Verdict::Take);
        // What cannot be read is not taken over.
        assert!(matches!(judge_owner("", &me, &alive), Verdict::Unreadable(_)));
        assert!(matches!(judge_owner("{\"state_dir\": 5}", &me, &alive), Verdict::Unreadable(_)));
    }

    #[test]
    fn a_pid_that_another_program_took_since_is_not_a_live_rival() {
        // The file says pid 200 since 1_800_000_000. Before: a pid that runs was enough, and a reused one held the distro for ever.
        assert!(owner_alive(true, Some(1_799_999_000), 1_800_000_000), "it started before the claim: it is the one");
        assert!(owner_alive(true, Some(1_800_000_001), 1_800_000_000), "the clocks of the file and of the process differ by a second");
        assert!(!owner_alive(true, Some(1_800_000_500), 1_800_000_000), "it started after the claim: another program with the pid");
        assert!(owner_alive(true, None, 1_800_000_000), "its start cannot be read (not allowed to): it is taken to be the one");
        assert!(!owner_alive(false, Some(1), 1_800_000_000), "no such program");
        let me = owner("D:/state/a", 100);
        let reused = |pid: u32, since: u64| owner_alive(pid == 200, Some(1_800_000_500), since);
        assert_eq!(judge_owner(&serde_json::to_string(&owner("D:/state/b", 200)).unwrap(), &me, &reused), Verdict::Take);
    }

    #[test]
    fn the_distro_is_claimed_with_one_command_that_makes_the_file_and_the_second_supervisor_reads_whose_it_is() {
        let mut cfg = parse(SAMPLE).unwrap();
        let dir = std::env::temp_dir().join(format!("cp-owner-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        cfg.state_dir = dir.to_string_lossy().into_owned();
        let image = crate::supervisor::ImageLock::acquire(&cfg).unwrap().unwrap();
        let me = owner("D:/state/a", 100);
        let _w = crate::prog::fake::queue(crate::prog::Prog::Wsl, vec![crate::prog::fake::Answer::ok("")]);
        assert_eq!(claim_distro(&image, &cfg, &me), Ok(Claim::Taken));
        // The file is there already: `set -C` made the command fail, and the file is read. The program of that owner runs (this one).
        let other = owner("D:/state/b", std::process::id());
        let _w = crate::prog::fake::queue(crate::prog::Prog::Wsl, vec![crate::prog::fake::Answer::fail(1, "cannot create: File exists"), crate::prog::fake::Answer::ok(&serde_json::to_string(&other).unwrap())]);
        assert_eq!(claim_distro(&image, &cfg, &me), Ok(Claim::Rival(other)));
        // Nothing can be read there: it is an error to try again, not a claim.
        let _w = crate::prog::fake::queue(crate::prog::Prog::Wsl, vec![crate::prog::fake::Answer::fail(1, "no"), crate::prog::fake::Answer::fail(1, "cat: No such file")]);
        let e = claim_distro(&image, &cfg, &me).unwrap_err();
        assert!(e.text().contains("could not be made or read") && matches!(e, Fail::Other(_)), "{e:?}: the distro answered, it is not one that needs a restart");
        drop(image);
        std::fs::remove_dir_all(dir).unwrap();
    }

}
