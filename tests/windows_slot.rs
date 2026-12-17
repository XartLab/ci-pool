#![cfg(windows)]

use std::fs;
use std::io::Write;
use std::os::windows::fs::OpenOptionsExt;
use std::process::{Command, Stdio};

#[test]
fn windows_pushes_cannot_reuse_a_private_checkout_after_publication() {
    let exe = env!("CARGO_BIN_EXE_ci-pool");
    let id = std::process::id().to_string();
    let dir = std::env::temp_dir().join(format!("cipool-win-push-{id}"));
    let bin = dir.join("runner/1/bin");
    fs::create_dir_all(&bin).unwrap();
    fs::copy(exe, bin.join("Runner.Listener.exe")).unwrap();
    fs::write(dir.join("runner/current.txt"), "1").unwrap();
    fs::write(dir.join("hook.ps1"), "exit 0").unwrap();
    let push = |public: bool, code| {
        let mut command = Command::new(exe);
        command.args(["win-slot", "--id", &id, "--repo", "o/r", "--max-slots", "1", "--max-secs", "20", "--targets", "1", "--dir"]).arg(&dir);
        if public {
            command.arg("--public");
        }
        command.env("CI_POOL_STANDIN", "pass").env("GITHUB_EVENT_NAME", "push").env("GITHUB_REPOSITORY", "o/r");
        let mut child = command.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
        let mut input = child.stdin.take().unwrap();
        input.write_all(b"stand-in\n").unwrap();
        let out = child.wait_with_output().unwrap();
        assert_eq!(out.status.code(), Some(code), "{out:?}");
        let stdout = String::from_utf8(out.stdout).unwrap();
        assert_eq!(stdout.contains("Running job: stand-in"), code == 0, "{stdout}");
        if code == 0 {
            assert!(stdout.contains("slot=0 "), "{stdout}");
        } else {
            assert!(stdout.contains("CIPOOL_REFUSED ") && stdout.contains("_work"), "{stdout}");
        }
    };
    let slot = dir.join("slots/o_r/0");
    let work = slot.join("runner/_work/r/r");
    let private = work.join("private");
    push(false, 0);
    fs::create_dir_all(&work).unwrap();
    fs::write(&private, "private").unwrap();
    push(true, 0);
    assert!(!private.try_exists().unwrap(), "public push inherited the private checkout");
    push(false, 0);
    fs::create_dir_all(&work).unwrap();
    fs::write(&private, "held").unwrap();
    let held = fs::OpenOptions::new().read(true).share_mode(1).open(&private).unwrap();
    push(true, 70);
    assert_eq!(fs::read_to_string(slot.join("domain")).unwrap(), "private");
    drop(held);
    push(true, 0);
    assert!(!private.try_exists().unwrap());
    assert_eq!(fs::read_to_string(slot.join("domain")).unwrap(), "public");
    fs::remove_dir_all(dir).unwrap();
}
