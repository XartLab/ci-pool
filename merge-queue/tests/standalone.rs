//! `merge-queue` as its own program: without `--write` it is a dry run, and a dry run leaves
//! nothing on this machine, not even the state directory. Run as the program is run, because the
//! directory used to be made by its `main`, outside what the library's own tests reach.
use std::path::Path;
use std::process::Output;

mod prog {
    /// The full path of a tool: a path given is kept, a name is looked up in `PATH` (with `.exe` on Windows), so a
    /// test never starts a program by a bare name. A name that is nowhere is left as it is and fails to start.
    pub fn system_tool(name: &str) -> std::path::PathBuf {
        let given = std::path::Path::new(name);
        if given.is_absolute() {
            return given.to_path_buf();
        }
        let file = if cfg!(windows) { format!("{name}.exe") } else { name.to_string() };
        std::env::var_os("PATH")
            .and_then(|p| std::env::split_paths(&p).map(|d| d.join(&file)).find(|f| f.is_file()))
            .unwrap_or_else(|| given.to_path_buf())
    }

    pub fn standalone() -> std::process::Command {
        std::process::Command::new(system_tool(env!("CARGO_BIN_EXE_merge-queue")))
    }

    pub fn git(dir: &str, args: &[&str]) {
        let o = std::process::Command::new(system_tool("git")).arg("-C").arg(dir).args(args).output().unwrap();
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    }
}

#[test]
fn the_note_on_a_commit_is_read_back_and_a_plain_commit_has_none() {
    use merge_queue::{info::read, scopes::Meta};
    let dir = fresh("info");
    let d = dir.to_str().unwrap();
    crate::prog::git(d, &["init", "-q"]);
    crate::prog::git(d, &["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-q", "--allow-empty", "-m", "x"]);
    let meta = Meta { scopes: vec!["api".into()], all_scopes: false, pull_requests: vec![], previous_failed_batches: vec![], previous_check_retries: vec![], checking_base_sha: "b".into() };
    let none = read(d, "HEAD", "ci-pool", false).unwrap_err();
    assert!(none.contains("no batch metadata"), "{none}");
    crate::prog::git(d, &["-c", "user.name=t", "-c", "user.email=t@t", "notes", "--ref", "ci-pool", "add", "-m", &meta.json(), "HEAD"]);
    assert_eq!(read(d, "HEAD", "ci-pool", false).unwrap(), meta);
    std::fs::remove_dir_all(&dir).unwrap();
}

/// Runs `merge-queue once --config FILE [extra]` against a config whose state directory does not
/// exist. Nothing leaves the machine: the token is made up and every request goes to a proxy on a
/// port nobody listens on, so the search for labelled pull requests fails at once and locally.
fn once(dir: &Path, extra: &[&str]) -> Output {
    let conf = dir.join("config.toml");
    let state = dir.join("state").to_string_lossy().replace('\\', "/");
    std::fs::write(&conf, format!("state_dir = {state:?}\nowners = [\"nobody-in-particular\"]\n")).unwrap();
    let dead = "http://127.0.0.1:9";
    let mut cmd = crate::prog::standalone();
    cmd.args(["once", "--config"]).arg(&conf).args(extra).env("GH_TOKEN", "not-a-token").env_remove("NO_PROXY").env_remove("no_proxy");
    for var in ["HTTPS_PROXY", "https_proxy", "HTTP_PROXY", "http_proxy", "ALL_PROXY", "all_proxy"] {
        cmd.env(var, dead);
    }
    cmd.output().unwrap()
}

fn fresh(name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("mq-standalone-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn names(dir: &Path) -> Vec<String> {
    let mut v: Vec<String> = std::fs::read_dir(dir).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
    v.sort();
    v
}

#[test]
fn a_dry_run_of_the_standalone_program_makes_no_state_directory_and_a_real_run_makes_it() {
    let dir = fresh("dry");
    let out = once(&dir, &[]);
    let said = String::from_utf8_lossy(&out.stdout).to_string() + &String::from_utf8_lossy(&out.stderr);
    assert!(said.contains("mode=dry-run"), "the program ran as a dry run: {said}");
    assert_eq!(names(&dir), vec!["config.toml"], "a dry run leaves nothing beside the config: {said}");
    let out = once(&dir, &["--write"]);
    let said = String::from_utf8_lossy(&out.stdout).to_string() + &String::from_utf8_lossy(&out.stderr);
    assert!(said.contains("mode=write"), "{said}");
    assert!(dir.join("state").is_dir(), "a real run keeps its state in the directory the config names: {said}");
    let _ = std::fs::remove_dir_all(&dir);
}
