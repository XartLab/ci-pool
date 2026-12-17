//! The proof at the end of `setup`: a stand-in job through the real chain, before the pool is
//! called ready. It reuses the checks the tool already has: a job that outgrows its limit through
//! the distro's slot (`bench --raise`), the Windows slot's stand-ins (`win-check`) when the Windows
//! runner package is there, and one registration with GitHub (`scaleset-check`) when the config
//! names a repository to serve.
use crate::config::Config;

/// What the proof looks at on this machine: (distro slot, Windows slot, a repository to register
/// against). Pure, so what is run on which machine has a test.
pub fn parts(win_package: bool, repos: &[String]) -> (bool, bool, Option<String>) {
    (true, win_package, repos.first().cloned())
}

pub fn prove(cfg: &Config, path: &str) -> Result<String, String> {
    let (_, win, repo) = parts(crate::winslot::installed(&cfg.win.dir).is_some(), &cfg.repos);
    let mut said = Vec::new();
    said.push(format!("distro slot: {}", crate::bench::raise_check(path).map_err(|e| format!("distro slot: {e}"))?));
    if win {
        let conf = crate::cli::Conf { config: Some(path.to_string()) };
        if crate::winslot::check(&conf, crate::config::Needs::Changes) != 0 {
            return Err("the Windows slot's stand-in jobs failed (lines above)".into());
        }
        said.push("Windows slot: stand-in jobs passed".into());
    }
    match repo {
        Some(r) => {
            if crate::scaleset::check(r.clone(), "cp-check".into(), cfg.host.gh.clone()) != 0 {
                return Err(format!("registering with GitHub failed for {r} (lines above)"));
            }
            said.push(format!("GitHub: a scale set was made and removed on {r}"));
        }
        None => said.push("GitHub: no repository is named yet, so no registration was tried".into()),
    }
    Ok(said.join("; "))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_proof_covers_what_this_machine_has() {
        let none: Vec<String> = vec![];
        assert_eq!(parts(false, &none), (true, false, None));
        assert_eq!(parts(true, &["a/b".to_string(), "c/d".to_string()]), (true, true, Some("a/b".into())));
    }
}
