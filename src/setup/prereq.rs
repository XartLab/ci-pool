//! What `setup` needs from the machine before it changes anything, read once: `gh` and what it
//! is logged in as, WSL, elevation, the distros that exist, the drives. The reading is here; what
//! it means is in pure functions with tests.
use super::plan::Fix;

/// The scopes a login asks for: `repo` to register runners and read workflows and pull requests,
/// `workflow` to open the pull request that moves a repository's jobs to the pool.
pub const SCOPES: [&str; 2] = ["repo", "workflow"];
/// What setup cannot run without. `workflow` is only warned about: `ci-pool add` needs it, setup does not.
pub const REQUIRED: [&str; 1] = ["repo"];

#[derive(Debug, PartialEq, Eq, Clone)]
pub enum Gh {
    /// `gh` is not installed.
    Missing,
    /// `gh` is installed and has no working login (the words it gave).
    LoggedOut(String),
    /// Logged in as `login`; `scopes` is None for a token that does not list them (a
    /// fine-grained one: nothing to check).
    In { login: String, scopes: Option<Vec<String>> },
}

/// `gh api -i user`: headers, an empty line, the JSON body.
pub fn parse_user(out: &str) -> Option<(String, Option<Vec<String>>)> {
    let (head, body) = out.replace("\r\n", "\n").split_once("\n\n").map(|(h, b)| (h.to_string(), b.to_string()))?;
    let login = serde_json::from_str::<serde_json::Value>(body.trim()).ok()?.get("login")?.as_str()?.to_string();
    let scopes = head.lines().find_map(|l| {
        let (k, v) = l.split_once(':')?;
        k.trim().eq_ignore_ascii_case("x-oauth-scopes").then(|| v.split(',').map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect::<Vec<_>>())
    });
    Some((login, scopes))
}

/// `installed`: `gh --version` ran. `api`: exit code and output of `gh api -i user`.
pub fn classify_gh(installed: bool, api: Option<(i32, &str)>) -> Gh {
    if !installed {
        return Gh::Missing;
    }
    match api {
        Some((0, out)) => match parse_user(out) {
            Some((login, scopes)) => Gh::In { login, scopes },
            None => Gh::LoggedOut("gh answered, but not with a user".into()),
        },
        Some((_, out)) => Gh::LoggedOut(out.trim().lines().last().unwrap_or("gh api user failed").to_string()),
        None => Gh::LoggedOut("gh api user did not answer".into()),
    }
}

/// The scopes in `need` that `have` lacks. `admin:*` and `write:*` contain what is under them,
/// and `repo` contains its own parts; only the two names the pool asks for are looked up.
pub fn missing_scopes(have: &[String], need: &[&str]) -> Vec<String> {
    need.iter().filter(|n| !have.iter().any(|h| h == *n)).map(|n| n.to_string()).collect()
}

/// The fix for each way `gh` can be wrong, and who does it.
/// `gh` is how a command names it: `gh`, or `& 'full\\path\\gh.exe'` when setup was told where it is.
pub fn gh_fix(g: &Gh, gh: &str) -> Option<(String, Fix)> {
    match g {
        Gh::Missing => Some(("gh (the GitHub command line) is not installed".into(), Fix::agent("winget install --id GitHub.cli -e --accept-source-agreements --accept-package-agreements --scope user").noting("no elevation; if winget is not there the install file has a fallback (GitHub's own zip); a `gh` that is not on the PATH is given to setup with --gh PATH"))),
        Gh::LoggedOut(why) => Some((format!("gh has no login ({why})"), Fix::person(format!("{gh} auth login --web --scopes '{}'", SCOPES.join(","))).noting("it opens a browser page the person confirms"))),
        Gh::In { scopes: Some(s), .. } => {
            let miss = missing_scopes(s, &REQUIRED);
            (!miss.is_empty()).then(|| (format!("the gh token lacks the scope {}", miss.join(", ")), Fix::person(format!("{gh} auth refresh --scopes '{}'", SCOPES.join(","))).noting("it opens a browser page the person confirms")))
        }
        Gh::In { .. } => None,
    }
}

#[derive(Debug, PartialEq, Eq, Clone)]
pub enum Wsl {
    /// No `wsl.exe` at all.
    Missing,
    /// `wsl.exe` is there and says the feature is not usable (its words).
    Off(String),
    On,
}

/// The names `wsl -l --running -q` printed (the answer: spawned, exit code, text); None when it did not answer with an exit code 0.
pub fn running_distros(answer: Option<(bool, Option<i32>, String)>) -> Option<Vec<String>> {
    let (_, code, text) = answer?;
    (code == Some(0)).then(|| text.lines().map(|l| l.trim().trim_start_matches('\u{feff}').to_string()).filter(|l| !l.is_empty()).collect())
}

pub fn classify_wsl(spawned: bool, status: Option<(i32, &str)>) -> Wsl {
    match (spawned, status) {
        (false, _) => Wsl::Missing,
        (true, Some((0, _))) => Wsl::On,
        (true, Some((_, t))) => Wsl::Off(t.trim().lines().next().unwrap_or("wsl --status failed").to_string()),
        (true, None) => Wsl::Off("wsl --status did not answer".into()),
    }
}

/// WSL cannot be switched on from here: it needs an elevated prompt and a restart.
pub fn wsl_fix(w: &Wsl) -> Option<(String, Fix)> {
    const CMD: &str = "wsl --install --no-distribution";
    const NOTE: &str = "run it from an elevated prompt, then restart the machine; after the restart start again from the top";
    match w {
        Wsl::On => None,
        Wsl::Missing => Some(("wsl.exe is not on this machine: the Windows Subsystem for Linux is not installed".into(), Fix::person(CMD).noting(NOTE))),
        Wsl::Off(t) => Some((format!("WSL does not work here ({t})"), Fix::person(CMD).noting(NOTE))),
    }
}

/// Everything read from the machine, once per run.
#[derive(Clone)]
pub struct Facts {
    pub gh: Gh,
    pub wsl: Wsl,
    pub elevated: bool,
    /// (name, directory) of every distro of this user.
    pub distros: Vec<(String, String)>,
    /// Names of the distros running now; None when `wsl -l --running` did not answer (not the same as none running).
    pub running: Option<Vec<String>>,
    /// (letter, free MB) of the fixed drives.
    pub drives: Vec<(char, u64)>,
    pub system: char,
    /// Fixed drives that are not searched or used, and why (external bus, or not readable).
    pub skipped: Vec<(char, String)>,
}

/// The drives a disk query (`<letter> <bus type>` per line) lets a home be searched on and made on,
/// and the ones it does not, with why. Fails closed: only a drive whose bus type is read and is an
/// internal one is kept; a USB disk is taken away when its owner pleases, and a drive whose bus
/// type cannot be read is not looked at. `query` None: the query itself failed.
pub fn split_drives(fixed: &[char], query: Option<&str>) -> (Vec<char>, Vec<(char, String)>) {
    let bus = |l: char| query.and_then(|q| q.lines().find_map(|line| {
        let mut w = line.split_whitespace();
        let (d, b) = (w.next()?, w.next()?);
        (d.chars().count() == 1 && d.chars().next()?.eq_ignore_ascii_case(&l)).then(|| b.to_ascii_lowercase())
    }));
    let (mut kept, mut skipped) = (Vec::new(), Vec::new());
    for &l in fixed {
        match bus(l).as_deref() {
            Some("usb" | "1394" | "sd" | "mmc") => skipped.push((l, "on a disk of an external bus (USB or similar)".to_string())),
            Some(_) => kept.push(l),
            None => skipped.push((l, "its bus type could not be read".to_string())),
        }
    }
    (kept, skipped)
}

#[cfg(test)]
mod tests {
    use super::*;

    const OUT: &str = "HTTP/2.0 200 OK\r\nX-Oauth-Scopes: gist, read:org, repo, workflow\r\nContent-Type: application/json\r\n\r\n{\"login\":\"octo\",\"id\":1}";

    #[test]
    fn only_a_drive_whose_bus_is_read_and_internal_is_searched() {
        let out = "C NVMe\nD SATA\nE USB\nf usb\nG SD\nH Virtual\nnot a line\nEE USB\n";
        let all = ['C', 'D', 'E', 'F', 'G', 'H', 'I'];
        let (kept, skipped) = split_drives(&all, Some(out));
        assert_eq!(kept, ['C', 'D', 'H']);
        assert_eq!(skipped.iter().map(|s| s.0).collect::<Vec<_>>(), ['E', 'F', 'G', 'I']);
        assert!(skipped[0].1.contains("external") && skipped[3].1.contains("could not be read"), "{skipped:?}");
        // The query failed: nothing is searched, and every drive says why.
        let (kept, skipped) = split_drives(&['C', 'D'], None);
        assert!(kept.is_empty() && skipped.len() == 2 && skipped.iter().all(|s| s.1.contains("could not be read")));
    }

    #[test]
    fn the_account_and_its_scopes_are_read_from_gh() {
        assert_eq!(parse_user(OUT), Some(("octo".into(), Some(vec!["gist".into(), "read:org".into(), "repo".into(), "workflow".into()]))));
        // A token that lists no scopes (fine-grained): nothing to check.
        assert_eq!(parse_user("HTTP/2.0 200 OK\n\n{\"login\":\"o\"}"), Some(("o".into(), None)));
        assert_eq!(parse_user("not a response"), None);
    }

    #[test]
    fn gh_is_missing_logged_out_or_in() {
        assert_eq!(classify_gh(false, None), Gh::Missing);
        assert!(matches!(classify_gh(true, Some((1, "gh: To get started with GitHub CLI, please run:  gh auth login"))), Gh::LoggedOut(w) if w.contains("gh auth login")));
        assert!(matches!(classify_gh(true, None), Gh::LoggedOut(_)));
        assert!(matches!(classify_gh(true, Some((0, OUT))), Gh::In { login, .. } if login == "octo"));
    }

    #[test]
    fn who_fixes_what_is_wrong_with_gh() {
        use super::super::plan::Who;
        assert_eq!(gh_fix(&Gh::Missing, "gh").unwrap().1.who, Who::Agent);
        assert_eq!(gh_fix(&Gh::LoggedOut("x".into()), "gh").unwrap().1.who, Who::Person);
        assert!(gh_fix(&Gh::LoggedOut("x".into()), "gh").unwrap().1.command.contains("repo,workflow"));
        // After a fallback install the sign-in names the gh it was given, and the install of gh needs no elevation.
        assert!(gh_fix(&Gh::LoggedOut("x".into()), "& '\\\\h\\t\\gh.exe'").unwrap().1.command.starts_with("& '\\\\h\\t\\gh.exe' auth login"));
        assert!(gh_fix(&Gh::Missing, "gh").unwrap().1.command.ends_with("--scope user"));
        // Without `repo` setup cannot work; without `workflow` it works and only warns (the step says which command needs it).
        let narrow = Gh::In { login: "o".into(), scopes: Some(vec!["gist".into(), "workflow".into()]) };
        let (why, fix) = gh_fix(&narrow, "gh").unwrap();
        assert!(why.contains("repo"), "{why}");
        assert_eq!(fix.who, Who::Person);
        assert!(gh_fix(&Gh::In { login: "o".into(), scopes: Some(vec!["repo".into()]) }, "gh").is_none());
        assert!(gh_fix(&Gh::In { login: "o".into(), scopes: Some(vec!["repo".into(), "workflow".into()]) }, "gh").is_none());
        assert!(gh_fix(&Gh::In { login: "o".into(), scopes: None }, "gh").is_none());
    }

    #[test]
    fn wsl_is_missing_off_or_on_and_never_switched_on_by_setup() {
        assert_eq!(classify_wsl(false, None), Wsl::Missing);
        assert_eq!(classify_wsl(true, Some((0, "Default Distribution: x"))), Wsl::On);
        assert!(matches!(classify_wsl(true, Some((1, "The Windows Subsystem for Linux is not installed.\n"))), Wsl::Off(t) if t.contains("not installed")));
        let (_, fix) = wsl_fix(&Wsl::Missing).unwrap();
        assert_eq!(fix.who, super::super::plan::Who::Person);
        assert!(fix.command.contains("wsl --install --no-distribution"));
        assert!(wsl_fix(&Wsl::On).is_none());
    }
}
