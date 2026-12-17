//! `ci-pool queue-info`: read the metadata of a batch from the git note the queue left on its
//! test commit, in a checkout. Plain `git` is enough; this only parses and prints what it finds.
use crate::scopes::Meta;

/// A name or revision that cannot be read as an option and has nothing a shell or git would split.
fn plain(s: &str) -> bool {
    !s.is_empty() && !s.starts_with('-') && s.chars().all(|c| c.is_ascii_alphanumeric() || "._/~^@-".contains(c))
}

/// The only two things this module may ask git to do, checked at run time before anything starts:
/// show the note a notes ref has on a revision (read only), and fetch that one notes ref from
/// `origin`. Everything else (`push`, any other `fetch`, `remote`, `config`, an option before the
/// subcommand) is refused with the reason.
fn allowed(args: &[&str]) -> Result<(), String> {
    match args {
        ["notes", "--ref", r, "show", rev] if plain(r) && plain(rev) => Ok(()),
        ["fetch", "--quiet", "origin", spec] if spec.strip_prefix("+refs/notes/").and_then(|x| x.split_once(":refs/notes/")).is_some_and(|(a, b)| a == b && plain(a)) => Ok(()),
        _ => Err(format!("git {} is refused: queue-info only reads the note of a batch (`notes --ref R show REV`) and fetches that notes ref (`fetch --quiet origin +refs/notes/R:refs/notes/R`)", args.join(" "))),
    }
}

fn git(dir: &str, args: &[&str]) -> Result<String, String> {
    allowed(args)?;
    let o = crate::prog::git(dir, args).map_err(|e| format!("git: {e} | is git installed and on PATH?"))?;
    if o.status.success() {
        Ok(String::from_utf8_lossy(&o.stdout).trim().to_string())
    } else {
        Err(String::from_utf8_lossy(&o.stderr).trim().to_string())
    }
}

/// The metadata of the batch whose test commit is `rev` (default HEAD) in the checkout `dir`.
/// `fetch`: bring the notes ref from `origin` first (a checkout does not fetch notes by itself).
pub fn read(dir: &str, rev: &str, notes_ref: &str, fetch: bool) -> Result<Meta, String> {
    if fetch {
        git(dir, &["fetch", "--quiet", "origin", &format!("+refs/notes/{notes_ref}:refs/notes/{notes_ref}")])
            .map_err(|e| format!("fetch notes {notes_ref}: {e} | this build is not a queue batch, or the queue publishes no notes (`notes_ref` in [queue.scopes])"))?;
    }
    let text = git(dir, &["notes", "--ref", notes_ref, "show", rev]).map_err(|e| format!("no batch metadata on {rev}: {e} | a build that is not a queue batch has none; treat its scopes as unknown"))?;
    serde_json::from_str(&text).map_err(|e| format!("batch metadata on {rev} does not read: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fetching_the_notes_ref_precedes_reading_the_note() {
        let meta = Meta { scopes: vec!["api".into()], all_scopes: false, pull_requests: vec![], previous_failed_batches: vec![], previous_check_retries: vec![], checking_base_sha: "b".into() };
        crate::prog::fake::queue("git", &["", &meta.json()], || {
            assert_eq!(read(".", "HEAD", "ci-pool", true).unwrap(), meta);
        });
    }

    #[test]
    fn git_is_asked_only_to_read_a_note_or_fetch_the_notes_ref() {
        for ok in [&["notes", "--ref", "ci-pool", "show", "HEAD"][..], &["fetch", "--quiet", "origin", "+refs/notes/ci-pool:refs/notes/ci-pool"]] {
            assert!(allowed(ok).is_ok(), "{ok:?}");
        }
        for bad in [&["push", "origin", "main"][..], &["fetch", "origin"], &["fetch", "--quiet", "origin", "+refs/heads/main:refs/heads/main"], &["fetch", "--quiet", "origin", "+refs/notes/a:refs/notes/b"], &["remote", "add", "x", "y"], &["config", "--global", "user.name", "x"], &["-c", "core.sshCommand=x", "notes", "--ref", "a", "show", "HEAD"], &["notes", "--ref", "a", "add", "-m", "x", "HEAD"], &["notes", "--ref", "--upload-pack=x", "show", "HEAD"], &["notes", "--ref", "a", "show", "--output=x"]] {
            assert!(allowed(bad).is_err(), "{bad:?}");
            assert!(git(".", bad).unwrap_err().contains("is refused"), "{bad:?}");
        }
    }
}
