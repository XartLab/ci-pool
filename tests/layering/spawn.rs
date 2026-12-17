//! The program starts the machine's programs in one place.
//!
//! `wsl.exe`, `schtasks`, `diskpart`, `gh`, `git`, `systemctl`, `whoami` and `icacls` are started by
//! `src/prog.rs` and nowhere else: there, a test build does not start the real program unless the test said what it
//! answers (`prog::fake`). A `Command::new` of one of those names anywhere else in `src/`, in program
//! code or in test code, is a way for a test to empty and stop the distro of the machine it runs on.
//! So is a `Command::new` of a program that is not written out as a literal: it can be any of them.
//! Those go through `prog::other(program)`, which refuses a listed program and the test program in a
//! test build. A literal naming some other program (`cmd.exe`, `/bin/bash`, `/usr/bin/mount`) is fine.
//!
//! This reads text, so it is a tripwire for ordinary code and not a wall: a program named by an escape in a literal, or started by
//! a shell the code builds a line for, gets past it. What protects the machine is the panic in `prog.rs` in a test build and the
//! sample config, which names no real distro or drive. Two cheap holes are shut: `process::Command` taken in under another name
//! (`use std::process::Command as C`), and `cmd`, `powershell` or `pwsh` given a line that names one of the listed programs.
//!
//! No baseline: there is nothing to list, the rule holds today and must go on holding.

use crate::rusttext::{blank_noncode, line_of};
use crate::sources::Source;

/// The one file that may start them.
pub const HOME: &str = "src/prog.rs";

/// The one file that may stop the distro (`wsl --terminate`): its function takes the permit that only the hold of the distro gives
/// (`DistroHold::close`), so a stop that the pool did not close the distro for does not compile.
pub const TERMINATE_HOME: &str = "src/wsl.rs";

/// The programs `prog.rs` has a function for, by file stem.
pub const LISTED: [&str; 8] = ["wsl", "schtasks", "diskpart", "gh", "git", "systemctl", "whoami", "icacls"];

/// The file stem of a program path, in lower case: `C:\Windows\System32\WSL.EXE` is `wsl`.
fn stem(program: &str) -> String {
    let p = program.replace('\\', "/").to_lowercase();
    let file = p.rsplit('/').next().unwrap_or("").to_string();
    file.strip_suffix(".exe").map(str::to_string).unwrap_or(file)
}

/// What a `Command::new(` is given.
#[derive(Debug, PartialEq, Eq)]
enum Given {
    /// Exactly one string literal.
    Literal(String),
    /// Anything else (a variable, an expression, `Command::new` taken as a function).
    Computed,
}

fn given(text: &str, code: &str, after_new: usize) -> Given {
    let (t, c) = (text.as_bytes(), code.as_bytes());
    let mut i = after_new;
    while i < c.len() && c[i].is_ascii_whitespace() {
        i += 1;
    }
    if i >= c.len() || c[i] != b'(' {
        return Given::Computed;
    }
    i += 1;
    // In `code` a literal is blanks (and so is the whole of what follows the brackets of a comment): `text` has it.
    while i < t.len() && t[i].is_ascii_whitespace() {
        i += 1;
    }
    let (body_from, body_to, mut j) = if t.get(i) == Some(&b'"') {
        let mut j = i + 1;
        while j < t.len() && t[j] != b'"' {
            j += if t[j] == b'\\' { 2 } else { 1 };
        }
        (i + 1, j, j + 1)
    } else if t.get(i) == Some(&b'r') && matches!(t.get(i + 1), Some(b'"') | Some(b'#')) {
        let hashes = t[i + 1..].iter().take_while(|&&b| b == b'#').count();
        if t.get(i + 1 + hashes) != Some(&b'"') {
            return Given::Computed;
        }
        let from = i + 2 + hashes;
        let closer: Vec<u8> = std::iter::once(b'"').chain(std::iter::repeat_n(b'#', hashes)).collect();
        let to = t[from..].windows(closer.len()).position(|w| w == closer.as_slice()).map_or(t.len(), |p| from + p);
        (from, to, to + closer.len())
    } else {
        return Given::Computed;
    };
    while j < t.len() && t[j].is_ascii_whitespace() {
        j += 1;
    }
    if t.get(j) != Some(&b')') {
        return Given::Computed;
    }
    Given::Literal(String::from_utf8_lossy(&t[body_from..body_to.min(t.len())]).into_owned())
}

/// The shells whose line can name a program: `cmd /C wsl ...`.
const SHELLS: [&str; 3] = ["cmd", "powershell", "pwsh"];

/// The listed program a shell is given in the statement that starts at `from` (up to its `;`), if one is named as a word.
fn named_in_statement(text: &str, from: usize) -> Option<&'static str> {
    let rest = &text[from.min(text.len())..];
    let statement = &rest[..rest.find(';').unwrap_or(rest.len())];
    statement.split(|c: char| !(c.is_alphanumeric() || c == '.' || c == '_' || c == '-')).find_map(|word| {
        let w = stem(word);
        LISTED.iter().find(|p| **p == w).copied()
    })
}

/// Every start that is not `prog.rs`'s own and starts a listed program or an unknown one, with its fix.
pub fn check(files: &[Source]) -> Vec<String> {
    let mut problems = Vec::new();
    for f in files.iter().filter(|f| f.path.starts_with("src/") && f.path != HOME) {
        let code = blank_noncode(&f.text);
        // `Command` taken in under another name: what is then started is not found by its name.
        let mut at_as = 0;
        while let Some(p) = code[at_as..].find("Command") {
            let at = at_as + p;
            at_as = at + "Command".len();
            let (before, after) = (&code[..at], code[at_as..].trim_start());
            let word_before = before.chars().next_back().is_some_and(|c| c.is_alphanumeric() || c == '_');
            if !word_before && after.starts_with("as ") && !before.trim_end().ends_with("clap::") {
                problems.push(format!(
                    "{}:{}: `Command as ...` takes `process::Command` in under another name, so the starts of it are not found by name | use `std::process::Command` as it is, and start listed programs through `crate::prog` (src/prog.rs)",
                    f.path,
                    line_of(&f.text, at)
                ));
            }
        }
        if f.path != TERMINATE_HOME {
            if let Some(at) = f.text.find("\"--terminate\"") {
                problems.push(format!(
                    "{}:{}: `\"--terminate\"` stops the distro without the pool having closed it to jobs first | call `wsl::terminate_distro(cfg, &closed)` with the permit `DistroHold::close` gives (src/wsl.rs)",
                    f.path,
                    line_of(&f.text, at)
                ));
            }
        }
        // What setup can know when it stops the distro is not what the supervisor knows: it does not borrow it.
        if !matches!(f.path.as_str(), "src/wsl.rs" | "src/setup.rs") {
            if let Some(at) = code.find("after_the_supervisor_left") {
                problems.push(format!(
                    "{}:{}: `after_the_supervisor_left` is the facts of `ci-pool setup` (no supervisor runs: it checked) | ask `wsl::may_stop_distro` with what this code knows (`Pool::stop_facts`)",
                    f.path,
                    line_of(&f.text, at)
                ));
            }
        }
        let mut from = 0;
        while let Some(p) = code[from..].find("Command::new") {
            let at = from + p;
            from = at + "Command::new".len();
            // `clap::Command::new("ci-pool")` builds a command line parser, not a process.
            if code[..at].ends_with("clap::") {
                continue;
            }
            // `OtherCommand::new`: another type.
            if code[..at].chars().next_back().is_some_and(|c| c.is_alphanumeric() || c == '_') {
                continue;
            }
            let line = line_of(&f.text, at);
            match given(&f.text, &code, from) {
                Given::Literal(name) if LISTED.contains(&stem(&name).as_str()) => problems.push(format!(
                    "{}:{line}: `Command::new(\"{name}\")` starts {} directly, so a test that gets here runs the real one | start it with `crate::prog::{}()` (src/prog.rs); a test says what it answers with `prog::fake`",
                    f.path,
                    stem(&name),
                    stem(&name)
                )),
                Given::Literal(name) if SHELLS.contains(&stem(&name).as_str()) && named_in_statement(&f.text, from).is_some() => problems.push(format!(
                    "{}:{line}: `Command::new(\"{name}\")` is given a line that names {}, so a test that gets here runs the real one | start it with `crate::prog::{}()` (src/prog.rs); a test says what it answers with `prog::fake`",
                    f.path,
                    named_in_statement(&f.text, from).unwrap_or(""),
                    named_in_statement(&f.text, from).unwrap_or("")
                )),
                Given::Literal(_) => {}
                Given::Computed => problems.push(format!(
                    "{}:{line}: `Command::new` is not given a program written out, so it can be `wsl.exe` or any other listed program | start it with `crate::prog::other(program)` (src/prog.rs), which a test build refuses for them and for the test program itself",
                    f.path
                )),
            }
        }
    }
    problems
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sources::src;

    fn problems(path: &str, text: &str) -> Vec<String> {
        check(&[src(path, text)])
    }

    #[test]
    fn a_listed_program_started_anywhere_else_is_caught_with_its_line_and_the_fix() {
        let p = problems("src/winslot.rs", "fn a() {}\nfn b() {\n    let c = std::process::Command::new(\"wsl.exe\");\n}\n");
        assert_eq!(p.len(), 1, "{p:?}");
        assert!(p[0].starts_with("src/winslot.rs:3:") && p[0].contains("crate::prog::wsl()") && p[0].contains("prog::fake"), "{p:?}");
        for name in ["schtasks.exe", "diskpart", "gh", "git", "systemctl", "whoami", "icacls.exe", "/usr/bin/systemctl", "C:\\\\Windows\\\\System32\\\\WSL.EXE"] {
            let p = problems("src/x.rs", &format!("fn f() {{ Command::new(\"{name}\"); }}"));
            assert_eq!(p.len(), 1, "{name}: {p:?}");
        }
        assert_eq!(problems("src/x.rs", "fn f() { Command::new(r#\"C:\\Windows\\System32\\wsl.exe\"#); }").len(), 1, "a raw literal");
    }

    #[test]
    fn test_code_is_held_to_it_too() {
        let p = problems("src/x.rs", "#[cfg(test)]\nmod tests {\n    #[test]\n    fn t() {\n        Command::new(\"git\").arg(\"status\").output().unwrap();\n    }\n}\n");
        assert_eq!(p.len(), 1, "{p:?}");
        assert!(p[0].contains(":5:"), "{p:?}");
    }

    #[test]
    fn a_program_that_is_not_written_out_is_caught() {
        for text in [
            "fn f(exe: &Path) { Command::new(exe); }",
            "fn f(exe: &Path) { Command::new(&exe).arg(1); }",
            "fn f() { Command::new(args[0]); }",
            "fn f() { Command::new(\"w\".to_string() + \"sl\"); }",
            "fn f() { Command::new(&format!(\"{}\", 1)); }",
            "fn f() { let new = Command::new; new(\"x\"); }",
            "fn f() { names.iter().map(Command::new); }",
        ] {
            let p = problems("src/x.rs", text);
            assert_eq!(p.len(), 1, "{text}: {p:?}");
            assert!(p[0].contains("crate::prog::other(program)"), "{p:?}");
        }
    }

    #[test]
    fn another_program_written_out_the_parser_and_prog_rs_itself_are_not() {
        for (path, text) in [
            ("src/x.rs", "fn f() { Command::new(\"cmd.exe\"); Command::new(\"/bin/bash\"); std::process::Command::new(\"/usr/bin/mount\"); }"),
            ("src/x.rs", "fn f() { Command::new(\"gitx\"); Command::new(\"ghost.exe\"); Command::new(\"/opt/git-tools/tool\"); }"),
            ("src/cli.rs", "fn f() { clap::Command::new(\"ci-pool\"); clap::Command::new(name); }"),
            ("src/x.rs", "fn f() { MyCommand::new(x); }"),
            ("src/x.rs", "// Command::new(\"wsl.exe\") in a comment\nfn f() { let s = \"Command::new(wsl.exe)\"; }"),
            ("src/prog.rs", "fn f() { Command::new(p.name()); Command::new(\"wsl.exe\"); }"),
            ("merge-queue/src/gh.rs", "fn f() { Command::new(\"gh\"); }"),
        ] {
            let p = problems(path, text);
            assert!(p.is_empty(), "{path}: {text}: {p:?}");
        }
    }

    #[test]
    fn the_distro_is_stopped_only_by_wsl_rs_through_the_permit_of_its_hold() {
        let p = problems("src/setup.rs", "fn f() {\n    let mut c = crate::prog::wsl();\n    c.args([\"--terminate\", &d]);\n}\n");
        assert_eq!(p.len(), 1, "{p:?}");
        assert!(p[0].starts_with("src/setup.rs:3:") && p[0].contains("terminate_distro"), "{p:?}");
        assert!(problems("src/wsl.rs", "fn f() { c.args([\"--terminate\", d]); }").is_empty());
        assert!(problems("src/x.rs", "// wsl --terminate in words\nfn f() { let s = \"wsl --terminate {}\"; }").is_empty());
    }

    #[test]
    fn the_facts_of_setup_are_not_borrowed_by_the_supervisor_to_get_a_permit() {
        let p = problems("src/supervisor/guest.rs", "fn f() {\n    let facts = wsl::Facts::after_the_supervisor_left(now());\n}\n");
        assert_eq!(p.len(), 1, "{p:?}");
        assert!(p[0].starts_with("src/supervisor/guest.rs:2:") && p[0].contains("Pool::stop_facts"), "{p:?}");
        assert!(problems("src/setup.rs", "fn f() { wsl::Facts::after_the_supervisor_left(1); }").is_empty() && problems("src/wsl.rs", "fn f() { Facts::after_the_supervisor_left(1); }").is_empty());
    }

    #[test]
    fn command_taken_in_under_another_name_is_caught() {
        for text in ["use std::process::Command as C;\nfn f() { C::new(\"wsl.exe\"); }", "use std::process::{Child, Command as Cmd};", "use std :: process :: Command  as  X ;"] {
            let p = problems("src/x.rs", text);
            assert_eq!(p.len(), 1, "{text}: {p:?}");
            assert!(p[0].contains("under another name") && p[0].starts_with("src/x.rs:"), "{p:?}");
        }
        // The parser's own `Command` and a name that only ends in it are not that.
        for (path, text) in [("src/cli.rs", "use clap::Command as Cmd;"), ("src/x.rs", "use a::MyCommand as M;"), ("src/prog.rs", "use std::process::Command as C;"), ("src/x.rs", "fn f() { // Command as C\n }")] {
            assert!(problems(path, text).is_empty(), "{path}: {text}");
        }
    }

    #[test]
    fn a_shell_given_a_line_that_names_a_listed_program_is_caught_and_one_that_does_not_is_not() {
        for text in [
            "fn f() { Command::new(\"cmd\").args([\"/C\", \"wsl -d x -- ls\"]); }",
            "fn f() { Command::new(\"cmd.exe\").arg(\"/c\").arg(\"git\").output(); }",
            "fn f() { Command::new(\"powershell\").args([\"-Command\", \"& 'C:\\\\x\\\\Diskpart.exe' /s a.txt\"]); }",
            "fn f() { Command::new(\"pwsh\").arg(\"-c\").arg(\"schtasks /query\"); }",
        ] {
            let p = problems("src/x.rs", text);
            assert_eq!(p.len(), 1, "{text}: {p:?}");
            assert!(p[0].contains("is given a line that names"), "{p:?}");
        }
        for text in [
            "fn f() { Command::new(\"cmd.exe\").args([\"/C\", \"echo up > x.txt\"]); }",
            "fn f() { Command::new(\"cmd\").arg(\"/C\").arg(\"gitx\").output(); }",
            "fn f() { Command::new(\"cmd\"); wsl_args(); }",
            "fn f() { Command::new(\"powershell\").arg(\"-NoProfile\"); let g = \"git\"; }",
        ] {
            let p = problems("src/x.rs", text);
            assert!(p.is_empty(), "{text}: {p:?}");
        }
    }

    #[test]
    fn the_start_is_found_through_whitespace_and_a_path_prefix() {
        let p = problems("src/x.rs", "fn f() { std::process::Command::new (\n    \"git\"\n  ); }");
        assert_eq!(p.len(), 1, "{p:?}");
    }
}
