//! Run the documented workflow with the real tools in an isolated checkout.
use merge_queue::scopes::gate_all;

mod prog {
    use merge_queue::scopes::GATE_JQ;
    use std::process::Command;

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

    pub fn jq() -> std::io::Result<std::process::Child> {
        Command::new(system_tool("jq"))
            .args(["-r", GATE_JQ])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
    }

    /// Use Git's own Bash on Windows. The first `bash` on PATH can be the WSL launcher.
    #[cfg(test)]
    pub fn bash() -> String {
        if cfg!(windows) {
            let exec = Command::new(system_tool("git"))
                .arg("--exec-path")
                .output()
                .ok()
                .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
                .unwrap_or_default();
            let root = std::path::Path::new(&exec)
                .ancestors()
                .nth(3)
                .map(|p| p.join("bin").join("bash.exe"));
            let found = root.filter(|b| b.exists());
            return found.expect("Git's own bash.exe was not found beside git --exec-path: these tests need Git for Windows, and the first bash on PATH can be the WSL launcher").to_string_lossy().to_string();
        }
        "bash".to_string()
    }

    #[cfg(test)]
    pub fn sh(dir: &std::path::Path, program: &str, args: &[&str]) -> Option<String> {
        let o = Command::new(system_tool(program))
            .args(args)
            .current_dir(dir)
            .output()
            .ok()?;
        o.status
            .success()
            .then(|| String::from_utf8_lossy(&o.stdout).to_string())
    }

    #[cfg(test)]
    pub fn meta_step(
        work: &std::path::Path,
        script: &str,
        refname: &str,
        out: &str,
    ) -> std::io::Result<std::process::ExitStatus> {
        Command::new(system_tool(&bash()))
            .args(["-e", script])
            .current_dir(work)
            .env("REF", refname)
            .env("GITHUB_OUTPUT", out)
            .status()
    }
}

/// Run the documented `jq` program where `jq` is installed, on a note.
fn jq(note: &str) -> Option<String> {
    use std::io::Write;
    let mut c = crate::prog::jq().ok()?;
    c.stdin.take()?.write_all(note.as_bytes()).ok()?;
    Some(
        String::from_utf8(c.wait_with_output().ok()?.stdout)
            .ok()?
            .trim()
            .to_string(),
    )
}

#[test]
fn the_documented_gate_runs_everything_unless_the_note_says_which_scopes_are_touched() {
    let cases: [(Option<&str>, bool); 8] = [
        (None, true),
        (Some("not json"), true),
        (Some(r#"{"scopes":["api"],"all_scopes":false}"#), false),
        (Some(r#"{"scopes":["api"],"all_scopes":true}"#), true),
        (Some(r#"{"scopes":["api"]}"#), true),
        (Some(r#"{"scopes":[],"all_scopes":false}"#), true),
        (Some(r#"{"all_scopes":false}"#), true),
        (
            Some(r#"{"scopes":["api","web"],"all_scopes":false,"pull_requests":[]}"#),
            false,
        ),
    ];
    for (note, all) in cases {
        assert_eq!(gate_all(note), all, "{note:?}");
        // Where jq is installed the program in the doc itself is run too.
        if let Some(n) = note.filter(|n| n.starts_with('{')) {
            if let Some(out) = jq(n) {
                assert_eq!(out == "true", all, "jq on {n}: {out}");
            }
        }
    }
}

/// The `run: |` script of the `meta` step of the workflow in docs/scopes.md, as the shell gets it.
fn documented_meta_step() -> String {
    let doc = include_str!("../../docs/scopes.md").replace("\r\n", "\n");
    let at = doc.find("      - id: meta").expect("the meta step");
    let rest = &doc[at..];
    let run = rest.find("        run: |\n").expect("its run") + "        run: |\n".len();
    rest[run..]
        .lines()
        .take_while(|l| l.trim().is_empty() || l.starts_with("          "))
        .map(|l| l.get(10..).unwrap_or(""))
        .collect::<Vec<_>>()
        .join("\n")
        + "\n"
}

use crate::prog::{bash, sh};

#[test]
fn the_documented_meta_step_runs_everything_unless_it_reads_a_good_note_of_this_commit() {
    let tmp = std::env::temp_dir().join(format!("cp-doc-meta-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).unwrap();
    let have = sh(&tmp, &bash(), &["-c", "command -v git jq && echo tools-ok"])
        .is_some_and(|o| o.contains("tools-ok"));
    if !have {
        assert!(
            std::env::var_os("CIPOOL_REQUIRE_DOC_TOOLS").is_none(),
            "bash, git and jq are required to run the documented workflow"
        );
        {
            // Not `eprintln!`: the test harness would hold that back from the log of a passing test.
            use std::io::Write;
            let _ = writeln!(
                std::io::stderr(),
                "SKIPPED: bash, git or jq is not usable here, so the documented meta step was not run"
            );
        }
        let _ = std::fs::remove_dir_all(&tmp);
        return;
    }
    let slash = |p: &std::path::Path| p.to_str().unwrap().replace('\\', "/");
    let (origin, work) = (tmp.join("origin"), tmp.join("work"));
    std::fs::create_dir_all(&origin).unwrap();
    let g = |d: &std::path::Path, a: &[&str]| {
        let mut full = vec![
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "-c",
            "commit.gpgsign=false",
        ];
        full.extend_from_slice(a);
        sh(d, "git", &full).unwrap_or_else(|| panic!("git {a:?} failed"))
    };
    g(&origin, &["init", "-q", "-b", "main"]);
    g(&origin, &["commit", "-q", "--allow-empty", "-m", "one"]);
    let first = g(&origin, &["rev-parse", "HEAD"]).trim().to_string();
    g(&origin, &["commit", "-q", "--allow-empty", "-m", "two"]);
    g(&tmp, &["clone", "-q", &slash(&origin), &slash(&work)]);
    let script = tmp.join("meta.sh");
    std::fs::write(&script, documented_meta_step()).unwrap();
    let run = |refname: &str| -> String {
        let out = tmp.join("out.txt");
        let _ = std::fs::remove_file(&out);
        std::fs::write(&out, "").unwrap();
        let st = crate::prog::meta_step(&work, &slash(&script), refname, &slash(&out)).unwrap();
        assert!(
            st.success(),
            "the step must never fail the job, whatever the note holds"
        );
        std::fs::read_to_string(&out).unwrap().replace("\r\n", "\n")
    };
    let everything = "queue=true\nscopes=[]\nall=true\n";
    assert_eq!(run("merge-queue/test/main"), everything, "no note at all");
    assert_eq!(
        run("feature"),
        "queue=false\nscopes=[]\nall=true\n",
        "not a queue build"
    );
    // A note on another commit.
    g(
        &origin,
        &[
            "notes",
            "--ref",
            "ci-pool/main",
            "add",
            "-m",
            r#"{"scopes":["api"],"all_scopes":false}"#,
            &first,
        ],
    );
    assert_eq!(
        run("merge-queue/test/main"),
        everything,
        "a note for another commit"
    );
    // A note cut short.
    g(
        &origin,
        &[
            "notes",
            "--ref",
            "ci-pool/main",
            "add",
            "-m",
            r#"{"scopes":["api"],"all_sc"#,
            "HEAD",
        ],
    );
    assert_eq!(run("merge-queue/test/main"), everything, "a truncated note");
    g(
        &origin,
        &[
            "notes",
            "--ref",
            "ci-pool/main",
            "add",
            "-f",
            "-m",
            r#"{"scopes":{"a":1},"all_scopes":false}"#,
            "HEAD",
        ],
    );
    assert_eq!(
        run("merge-queue/test/main"),
        everything,
        "scopes that are not a list"
    );
    g(
        &origin,
        &[
            "notes",
            "--ref",
            "ci-pool/main",
            "add",
            "-f",
            "-m",
            r#"{"scopes":["api","my web"],"all_scopes":false}"#,
            "HEAD",
        ],
    );
    assert_eq!(
        run("merge-queue/test/main"),
        "queue=true\nscopes=[\"api\",\"my web\"]\nall=false\n",
        "a good note, with a space in a name"
    );
    g(
        &origin,
        &[
            "notes",
            "--ref",
            "ci-pool/main",
            "add",
            "-f",
            "-m",
            r#"{"scopes":["api"],"all_scopes":true}"#,
            "HEAD",
        ],
    );
    assert_eq!(
        run("merge-queue/test/main"),
        "queue=true\nscopes=[\"api\"]\nall=true\n",
        "a barrier batch"
    );
    let _ = std::fs::remove_dir_all(&tmp);
}
