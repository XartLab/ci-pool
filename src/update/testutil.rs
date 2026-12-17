//! The one place a test of the update code starts a Windows program of the system (`cmd.exe`,
//! `ping.exe`): it is copied into a folder under the temp directory first and started from there, so
//! a test never runs a program from a place that belongs to the machine, and never names a real
//! install's files. A test that needs a stand-in process calls `copy_of`; nothing else here starts one.
use std::path::{Path, PathBuf};

/// The full path of a program of the system folder (`System32\<rel>`), built from `SystemRoot`: a bare name
/// would find whatever Windows puts first.
pub fn system_tool(rel: &str) -> PathBuf {
    Path::new(&std::env::var("SystemRoot").unwrap_or_else(|_| "C:\\Windows".into())).join("System32").join(rel)
}

/// A copy of the test program itself at `dir\test-program.exe`: a test that needs another process to run
/// one of its tests starts the copy (`prog::other` refuses the test program under its own name, which is
/// a test that started the whole suite again by mistake).
pub fn copy_of_test_program(dir: &Path) -> PathBuf {
    let to = dir.join("test-program.exe");
    std::fs::copy(std::env::current_exe().unwrap(), &to).unwrap_or_else(|e| panic!("copy the test program to {}: {e}", to.display()));
    to
}

/// A copy of the system program `name` at `into` (a file name under `dir`); returns its path.
pub fn copy_of(name: &str, dir: &Path, into: &str) -> PathBuf {
    let from = system_tool(name);
    let to = dir.join(into);
    std::fs::copy(&from, &to).unwrap_or_else(|e| panic!("copy {} to {}: {e}", from.display(), to.display()));
    to
}

/// A command that runs the copy of the system program `name` made in `dir`.
pub fn command_of(name: &str, dir: &Path) -> std::process::Command {
    crate::prog::other(copy_of(name, dir, name))
}
