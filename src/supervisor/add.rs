use super::*;

/// Whether a repository gets runners without being written into `repos`. A listed
/// organization does: its scale sets serve every repository of it, on any branch. A person's
/// account has no scale sets of its own, and discovery reads only default branches, so the
/// pull request that joins such a repository would wait for a runner until it is merged
/// (measured: 11 minutes in the queue, nothing came). A fork's workflows are never looked at.
pub fn served_unlisted(fork: bool, owner_is_org: bool, owner_listed: bool) -> bool {
    !fork && owner_is_org && owner_listed
}

/// `ci-pool add <owner/name | org> [--public] [--config FILE]`: the one step to serve another
/// repository. A running supervisor picks the change up without a restart.
pub fn add(a: &crate::cmd::supervisor::Add, needs: crate::config::Needs) -> i32 {
    let path = a.conf.path(needs);
    let scope = a.scope.clone();
    let dry = a.dry_run;
    let step = (|| -> Result<String, String> {
        let text = std::fs::read_to_string(&path).map_err(|e| format!("read {path}: {e}"))?;
        let cfg = config::parse(&text)?;
        let pool = cfg.wsl.scale_set.clone();
        let Some((owner, _)) = scope.split_once('/') else {
            let new = config::add_scope(&text, &scope, false)?;
            if new != text && !dry {
                crate::util::write_atomic(&path, new.as_bytes()).map_err(|e| format!("write {path}: {e}"))?;
            }
            return Ok(format!("{scope}: every repository of the organization can use  runs-on: {pool}"));
        };
        let program = config::gh_of(&path);
        let gh = Gh::for_program(gh::token(&program)?, &program);
        let info: serde_json::Value = serde_json::from_slice(gh.get(&format!("/repos/{scope}"))?.body()).map_err(|e| e.to_string())?;
        let (fork, public) = (info["fork"].as_bool() == Some(true), info["private"].as_bool() == Some(false) || a.public);
        // Only what discovery cannot serve by itself is written into the file.
        let found = served_unlisted(fork, info["owner"]["type"].as_str() == Some("Organization"), cfg.owners.iter().chain(cfg.orgs.iter()).any(|o| o.eq_ignore_ascii_case(owner)));
        let mut msg = String::new();
        if !found {
            let new = config::add_scope(&text, &scope, public)?;
            if new != text && !dry {
                crate::util::write_atomic(&path, new.as_bytes()).map_err(|e| format!("write {path}: {e}"))?;
            }
            msg = format!("{scope}: {} in {path}{}\n", if dry { "would be listed" } else { "listed" }, if public { " as public (own caches)" } else { "" });
        }
        if a.no_pr {
            return Ok(msg.trim_end().to_string());
        }
        // A repository is served once a workflow names the pool: write that pull request too.
        Ok(format!("{msg}{}", crate::onboard::net::join(&gh, &scope, &pool, &cfg.queue.test_branches(), !dry)?))
    })();
    match step {
        Ok(m) => {
            println!("{m}");
            0
        }
        Err(e) => {
            eprintln!("ci-pool add: {e}");
            1
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn a_persons_repository_is_listed_by_add_or_its_joining_pull_request_never_runs() {
        assert_eq!((served_unlisted(false, true, true), served_unlisted(false, false, true), served_unlisted(true, true, true), served_unlisted(false, true, false)), (true, false, false, false));
    }
}
