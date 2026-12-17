//! What is trusted when a release is installed: whoever can publish a release of the repository
//! (and so run the release workflow there) controls every machine that updates from it. The
//! checksum only says the download is the file the release holds; the attestation says the
//! repository's release workflow built it. `gh attestation verify` is what checks that.
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const VERIFY_SECS: u64 = 120;
const NO_WINDOW: u32 = 0x0800_0000;

pub(super) struct Unverified(pub(super) PathBuf);

/// Keep the same image open without write/delete sharing through the last probe.
pub(super) struct Verified {
    path: PathBuf,
    _image: std::fs::File,
}

impl Verified {
    pub(super) fn path(&self) -> &Path { &self.path }
}

pub(super) fn verify(Unverified(path): Unverified, checksum: &str, gh: &str, repo: &str, version: &str, resolve: impl FnOnce(&str) -> Result<String, String>) -> Result<Verified, String> {
    use std::os::windows::fs::OpenOptionsExt;
    let image = std::fs::OpenOptions::new().read(true).share_mode(1).open(&path).map_err(|e| format!("{}: {e}", path.display()))?;
    super::verify(&super::proc::file_id(&path)?.sha, checksum)?;
    let commit = resolve(&format!("/repos/{repo}/commits/refs/tags/v{version}"))?;
    if commit.len() != 40 || !commit.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(format!("cannot resolve v{version} to a commit"));
    }
    verify_attestation(gh, &path, repo, version, &commit)?;
    Ok(Verified { path, _image: image })
}

/// The environment `gh` gets: what it needs to find its login and the network, nothing else.
pub fn gh_env(vars: impl Iterator<Item = (String, String)>) -> Vec<(String, String)> {
    const KEEP: &[&str] = &["PATH", "SYSTEMROOT", "WINDIR", "USERPROFILE", "HOME", "APPDATA", "LOCALAPPDATA", "PROGRAMDATA", "TEMP", "TMP", "GH_TOKEN", "GH_HOST", "GH_CONFIG_DIR", "HTTPS_PROXY", "HTTP_PROXY", "NO_PROXY", "SSL_CERT_FILE"];
    vars.filter(|(k, _)| KEEP.contains(&k.to_ascii_uppercase().as_str())).collect()
}

/// The arguments of `gh attestation verify` after the file: the attestation has to be of this
/// repository, made by its release workflow, on the tag of the version being installed.
pub(crate) fn verify_args(repo: &str, version: &str, commit: &str) -> Vec<String> {
    vec!["--repo".into(), repo.into(), "--signer-workflow".into(), format!("{repo}/.github/workflows/release.yml"), "--source-ref".into(), format!("refs/tags/v{version}"), "--source-digest".into(), commit.into()]
}

/// Runs `c` with its output piped, reading both pipes while it runs (a child that writes more than
/// a pipe holds would otherwise wait for a reader that is waiting for it), and ends it after `limit`.
/// Returns whether it succeeded and the last three lines of its output.
pub fn run_limited(mut c: Command, limit: Duration) -> Result<(bool, String), String> {
    use std::io::Read;
    c.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = c.spawn().map_err(|e| e.to_string())?;
    let pipe = |r: Option<Box<dyn Read + Send>>| {
        std::thread::spawn(move || {
            let mut kept = Vec::new();
            if let Some(mut r) = r {
                let mut buf = [0u8; 8192];
                while let Ok(n) = r.read(&mut buf) {
                    if n == 0 {
                        break;
                    }
                    // Only the tail matters; the rest is read and dropped.
                    kept.extend_from_slice(&buf[..n]);
                    if kept.len() > 65536 {
                        kept.drain(..kept.len() - 32768);
                    }
                }
            }
            kept
        })
    };
    let out = pipe(child.stdout.take().map(|r| Box::new(r) as Box<dyn Read + Send>));
    let err = pipe(child.stderr.take().map(|r| Box::new(r) as Box<dyn Read + Send>));
    let start = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break st,
            Ok(None) if start.elapsed() > limit => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("took over {} seconds", limit.as_secs()));
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(50)),
            Err(e) => return Err(e.to_string()),
        }
    };
    let (o, e) = (out.join().unwrap_or_default(), err.join().unwrap_or_default());
    let text = format!("{}{}", String::from_utf8_lossy(&o), String::from_utf8_lossy(&e));
    let tail: Vec<&str> = text.trim().lines().rev().take(3).collect();
    Ok((status.success(), tail.into_iter().rev().collect::<Vec<_>>().join(" / ")))
}

/// `gh attestation verify FILE` pinned to the repository, its release workflow and the version's
/// tag (`verify_args`), with a time limit. Run before anything downloaded is executed.
fn verify_attestation(gh: &str, file: &Path, repo: &str, version: &str, commit: &str) -> Result<(), String> {
    use std::os::windows::process::CommandExt;
    // The `gh` the config names (`[host] gh`), the one the token comes from.
    let mut c = crate::gh::command(gh);
    c.args(["attestation", "verify"]).arg(file).args(verify_args(repo, version, commit)).env_clear().envs(gh_env(std::env::vars())).creation_flags(NO_WINDOW);
    match run_limited(c, Duration::from_secs(VERIFY_SECS)) {
        Ok((true, _)) => Ok(()),
        Ok((false, text)) => Err(format!("gh attestation verify failed: {text}")),
        Err(e) if e.starts_with("took over") => Err(format!("gh attestation verify {e}")),
        Err(e) => Err(format!("gh attestation verify could not start ({e}): install the GitHub CLI and run `gh auth login`")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn provenance_is_bound_to_the_current_commit_of_the_tag() {
        let digest = "b".repeat(40);
        assert!(verify_args("o/r", "1.2.3", &digest).ends_with(&["--source-digest".into(), digest]));
        let mut release = serde_json::json!({"tag_name":"vv1.2.3", "assets":[{"name":"ci-pool.exe","size":1},{"name":"ci-pool.exe.sha256","size":64}]});
        assert!(super::super::pick_assets(&release).is_err());
        release["tag_name"] = "v1.2.3".into();
        assert!(super::super::pick_assets(&release).is_ok());
    }

    #[test]
    fn manual_verification_failure_never_authorizes_a_version_probe() {
        let _answer = crate::prog::fake::always(crate::prog::Prog::Gh, crate::prog::fake::Answer::fail(1, "wrong source digest"));
        let p = std::env::temp_dir().join(format!("ci-pool-rejected-{}", std::process::id()));
        std::fs::write(&p, b"replacement").unwrap();
        let result = verify(Unverified(p.clone()), &crate::sha::sha256_hex(b"replacement"), "gh", "o/r", "1.2.3", |url| {
            assert_eq!(url, "/repos/o/r/commits/refs/tags/v1.2.3");
            Ok("b".repeat(40))
        });
        assert!(result.err().unwrap().contains("wrong source digest"));
        std::fs::remove_file(p).unwrap();
    }

    #[test]
    fn empty_gh_uses_the_path_verifier() {
        let _answer = crate::prog::fake::always(crate::prog::Prog::Gh, crate::prog::fake::Answer::ok("verified"));
        verify_attestation("", Path::new("download"), "o/r", "1.2.3", &"a".repeat(40)).unwrap();
    }

    #[test]
    fn a_child_with_more_output_than_a_pipe_holds_is_read_while_it_runs() {
        let dir = std::env::temp_dir().join(format!("ci-pool-update-bigout-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let big = dir.join("big.txt");
        std::fs::write(&big, "x".repeat(1 << 20) + "\nthe last line\n").unwrap();
        let mut c = super::super::testutil::command_of("cmd.exe", &dir);
        c.args(["/c", "type"]).arg(&big);
        let (ok, tail) = run_limited(c, Duration::from_secs(20)).unwrap();
        assert!(ok && tail.ends_with("the last line"), "{tail}");
        // And one that never ends is ended at the limit.
        let mut hang = super::super::testutil::command_of("ping.exe", &dir);
        hang.args(["-n", "30", "127.0.0.1"]);
        assert!(run_limited(hang, Duration::from_millis(500)).unwrap_err().contains("took over"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_attestation_is_pinned_to_the_repository_its_release_workflow_and_the_tag() {
        let a = verify_args("o/r", "0.2.0", &"a".repeat(40)).join(" ");
        assert_eq!(a, format!("--repo o/r --signer-workflow o/r/.github/workflows/release.yml --source-ref refs/tags/v0.2.0 --source-digest {}", "a".repeat(40)));
    }

    #[test]
    fn an_unverified_release_is_never_installed_even_when_a_person_says_so() {
        let _answer = crate::prog::fake::always(crate::prog::Prog::Gh, crate::prog::fake::Answer::ok("verified"));
        let p = std::env::temp_dir().join(format!("ci-pool-staged-{}", std::process::id()));
        std::fs::write(&p, b"replacement").unwrap();
        let check = |bytes| verify(Unverified(p.clone()), &crate::sha::sha256_hex(bytes), "gh", "o/r", "1.2.3", |_| Ok("b".repeat(40)));
        assert!(check(b"original").err().unwrap().contains("sha256"));
        let verified = check(b"replacement").unwrap();
        assert!(std::fs::write(&p, b"changed").is_err());
        assert_eq!(std::fs::read(verified.path()).unwrap(), b"replacement");
        drop(verified);
        std::fs::remove_file(p).unwrap();
    }

    #[test]
    fn gh_gets_its_login_and_the_network_and_no_other_secret() {
        let vars = ["PATH", "GH_TOKEN", "UserProfile", "AWS_SECRET_ACCESS_KEY", "NPM_TOKEN", "HTTPS_PROXY", "OPENAI_API_KEY"].map(|k| (k.to_string(), "v".to_string()));
        let kept: Vec<String> = gh_env(vars.into_iter()).into_iter().map(|(k, _)| k).collect();
        assert_eq!(kept, ["PATH", "GH_TOKEN", "UserProfile", "HTTPS_PROXY"]);
    }
}
