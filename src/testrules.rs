//! A test of this crate starts no process by a bare name. Windows finds `bash` in `System32` as
//! the launcher of the default WSL distro, so a unit test that asks for `bash` starts a distro on
//! the machine it runs on. This reads the test code of every file under `src/` and
//! `merge-queue/src` and fails on a `Command::new` or `prog::other` without a full path.
//! A program is run in a test by its full path (built from `SystemRoot`, `ProgramFiles` or
//! `current_exe`), or not at all.
//!
//! What this guards, plainly: a call `Command::new(x)` in test code where `x` is a literal that is an
//! absolute path, an expression whose first word is a path builder (`system_tool(..)`, `current_exe()`,
//! `temp_dir()`), or a name bound by `let` in the same function to one of those. Any other use of
//! `Command::new` (taken as a value, passed to `map`, a computed program) is refused. It does NOT
//! guard the real machine of `setup`: `Real::new` not existing in a test build guards only the
//! `Machine` route, and a test that starts a process by some other road is outside this rule.
use std::path::Path;

/// (file, the bare name, why it is fine). Anything not here fails the test.
const EXCEPTIONS: &[(&str, &str, &str)] = &[
    ("src/winslot.rs", "cmd.exe", "a tool of Windows itself that no launcher stands in for; the test runs a stand-in job through it"),
    ("src/wsl.rs", "cmd.exe", "the same: a stand-in child process for the timeout and output tests"),
    ("src/wsl.rs", "findstr.exe", "the same: a Windows tool that reads standard input"),
    ("src/wsl.rs", "ping.exe", "the same: a Windows tool that takes a while, to test the time limit"),
];

pub mod lex;

use lex::{lex, only_tests, Kind, Tok};

/// Names that build a full path: an argument that goes through one of them is not a bare name.
const PATH_BUILDERS: &[&str] = &["system_tool", "current_exe", "temp_dir", "program_files", "system_root"];

fn test_code(rel: &str, text: &str) -> String {
    let name = rel.rsplit('/').next().unwrap_or(rel);
    if rel.starts_with("tests/") || rel.contains("/tests/") || matches!(name, "tests.rs" | "fake.rs" | "contract.rs" | "guard.rs" | "testrules.rs" | "lex.rs") || name.ends_with("_test.rs") || name.ends_with("_tests.rs") {
        return text.to_string();
    }
    // Test items by token: `#[cfg(test)]` helpers outside the test module count too, and a comment or a
    // string that says `#[cfg(test)]` starts nothing.
    only_tests(text)
}

/// The tokens between the parenthesis that opens at `open` and its mate.
fn call_args(t: &[Tok], open: usize) -> &[Tok] {
    let mut d = 0i32;
    for (k, x) in t.iter().enumerate().skip(open) {
        if x.punct("(") {
            d += 1;
        } else if x.punct(")") {
            d -= 1;
            if d == 0 {
                return &t[open + 1..k];
            }
        }
    }
    &t[(open + 1).min(t.len())..]
}

fn absolute(name: &str) -> bool {
    name.contains(':') || name.starts_with('/') || name.starts_with('\\')
}

/// The token range of the function body that holds token `k` (the smallest one), else the whole text.
fn enclosing_fn(t: &[Tok], k: usize) -> (usize, usize) {
    let mut best = (0, t.len());
    for (f, x) in t.iter().enumerate().filter(|(_, x)| x.ident("fn")) {
        let Some(open) = (f..t.len()).find(|o| t[*o].punct("{") || t[*o].punct(";")).filter(|o| t[*o].punct("{")) else { continue };
        let (mut d, mut close) = (0i32, None);
        for (j, y) in t.iter().enumerate().skip(open) {
            if y.punct("{") {
                d += 1;
            } else if y.punct("}") {
                d -= 1;
                if d == 0 {
                    close = Some(j);
                    break;
                }
            }
        }
        let _ = x;
        if let Some(close) = close.filter(|c| open < k && k < *c) {
            if close - open < best.1 - best.0 {
                best = (open, close);
            }
        }
    }
    best
}

/// Whether the tokens of an argument are a full path: a literal that is absolute, an expression whose
/// first word is a path builder, or a name that every `let` of it in the same function binds to one of
/// those (a parameter, or a name never bound with `let` there, is not resolved).
fn is_full_path(arg: &[Tok], all: &[Tok], scope: (usize, usize), depth: u8) -> bool {
    let arg: Vec<&Tok> = arg.iter().skip_while(|x| x.punct("&") || x.ident("mut") || x.punct("*")).collect();
    match arg.first() {
        None => false,
        Some(x) if x.kind == Kind::Str => arg.len() == 1 && absolute(&x.text),
        // `env!("CARGO_BIN_EXE_<name>")`: Cargo writes the full path of the crate's own program when the test is built.
        Some(x) if x.ident("env") && arg.get(1).is_some_and(|n| n.punct("!")) && arg.iter().any(|y| y.kind == Kind::Str && y.text.starts_with("CARGO_BIN_EXE_")) => true,
        Some(_) if {
            // The callee at the start, through any path (`super::real::system_tool(..)`).
            let mut i = 0;
            while i + 2 < arg.len() && arg[i].kind == Kind::Ident && arg[i + 1].punct("::") {
                i += 2;
            }
            arg[i].kind == Kind::Ident && PATH_BUILDERS.contains(&arg[i].text.as_str()) && arg.get(i + 1).is_some_and(|n| n.punct("("))
        } => true,
        // `std::env::temp_dir().join(..)`: a path that begins at a builder.
        Some(_) if arg.iter().take(8).any(|x| x.kind == Kind::Ident && PATH_BUILDERS.contains(&x.text.as_str())) && arg.iter().take(8).all(|x| x.kind != Kind::Str) => true,
        Some(x) if x.kind == Kind::Ident && depth < 4 && arg.len() == 1 => {
            let name = &x.text;
            let lets: Vec<usize> = (scope.0..scope.1.min(all.len())).filter(|k| all[*k].ident("let")).filter(|k| {
                let j = if all.get(k + 1).is_some_and(|m| m.ident("mut")) { k + 2 } else { k + 1 };
                all.get(j).is_some_and(|n| n.ident(name)) && all.get(j + 1).is_some_and(|n| n.punct("=") || n.punct(":"))
            }).collect();
            !lets.is_empty()
                && lets.iter().all(|k| {
                    let eq = (*k..all.len()).find(|e| all[*e].punct("="));
                    let semi = eq.and_then(|e| (e..all.len()).find(|s| all[*s].punct(";")));
                    matches!((eq, semi), (Some(e), Some(s)) if is_full_path(&all[e + 1..s], all, scope, depth + 1))
                })
        }
        _ => false,
    }
}

/// What a test starts by a name that is not a full path: the literal, or a note that the argument
/// is not one. `Command` may be renamed (`use ... as C`, `type C = Command`), and is found by any path.
pub fn bare_names(text: &str) -> Vec<String> {
    let t = lex(text);
    let mut names: Vec<String> = vec!["Command".into()];
    for (k, x) in t.iter().enumerate() {
        if x.ident("as") && k > 0 && t[k - 1].ident("Command") {
            if let Some(n) = t.get(k + 1).filter(|n| n.kind == Kind::Ident) {
                names.push(n.text.clone());
            }
        }
        if x.ident("type") && t.get(k + 2).is_some_and(|e| e.punct("=")) && t[k + 3..].iter().take(6).any(|y| y.ident("Command")) {
            if let Some(n) = t.get(k + 1).filter(|n| n.kind == Kind::Ident) {
                names.push(n.text.clone());
            }
        }
    }
    let mut out = Vec::new();
    for k in 0..t.len().saturating_sub(2) {
        // `clap::Command` is the argument parser, not a process.
        let clap = k >= 2 && t[k - 1].punct("::") && t[k - 2].ident("clap");
        let constructor = !clap && t[k].kind == Kind::Ident && names.contains(&t[k].text) && t[k + 2].ident("new");
        let wrapper = t[k].ident("prog") && t[k + 2].ident("other");
        if !t[k + 1].punct("::") || !(constructor || wrapper) {
            continue;
        }
        if !t.get(k + 3).is_some_and(|x| x.punct("(")) {
            out.push(format!("<{}::{} used as a value, not called>", t[k].text, t[k + 2].text));
        } else {
            let arg = call_args(&t, k + 3);
            match arg.first() {
                Some(x) if x.kind == Kind::Str && arg.len() == 1 => {
                    if !absolute(&x.text) {
                        out.push(x.text.clone());
                    }
                }
                _ if is_full_path(arg, &t, enclosing_fn(&t, k), 0) => {}
                _ => out.push(format!("<{}>", arg.iter().map(|x| x.text.as_str()).collect::<Vec<_>>().join(" "))),
            }
        }
    }
    out
}

fn files(dir: &Path, base: &Path, out: &mut Vec<(String, String)>) {
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    for e in rd.flatten() {
        let p = e.path();
        if p.is_dir() {
            files(&p, base, out);
        } else if p.extension().is_some_and(|x| x == "rs") {
            let rel = p.strip_prefix(base).unwrap_or(&p).to_string_lossy().replace('\\', "/");
            out.push((rel, std::fs::read_to_string(&p).unwrap_or_default().replace("\r\n", "\n")));
        }
    }
}

#[test]
fn no_test_starts_a_process_by_a_bare_name() {
    let base = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut all = Vec::new();
    for dir in ["src", "merge-queue/src", "tests", "merge-queue/tests"] {
        files(&base.join(dir), base, &mut all);
    }
    assert!(all.len() > 100, "{} files read", all.len());
    let mut found = Vec::new();
    let mut used = vec![false; EXCEPTIONS.len()];
    for (rel, text) in all.iter().filter(|(r, _)| r != "src/testrules.rs") {
        for name in bare_names(&test_code(rel, text)) {
            match EXCEPTIONS.iter().position(|(f, n, _)| f == rel && *n == name) {
                Some(k) => used[k] = true,
                None => found.push(format!("{rel}: program {name} in test code: a bare name finds whatever Windows puts first (bash is the WSL launcher), and an argument that is not a full path is no better; build the full path from SystemRoot, ProgramFiles or current_exe (`system_tool(..)`), or do not start a process")),
            }
        }
    }
    let stale: Vec<&str> = EXCEPTIONS.iter().zip(&used).filter(|(_, u)| !**u).map(|(e, _)| e.1).collect();
    assert!(found.is_empty(), "{}", found.join("\n"));
    assert!(stale.is_empty(), "an exception that no test uses any more: {stale:?}");
}

#[test]
fn the_scan_finds_a_bare_name_and_not_a_full_path() {
    assert_eq!(bare_names("Command::new(\"bash\"); Command::new( \"sh\" )"), ["bash", "sh"]);
    assert!(bare_names("Command::new(\"C:/Windows/System32/cmd.exe\"); Command::new(\"/usr/bin/env\")").is_empty());
    let src = "fn real() { Command::new(\"wsl.exe\"); }\n#[cfg(test)]\nfn helper() {}\nfn also_real() { Command::new(\"gh\"); }\n#[cfg(test)]\nmod tests { fn t() { Command::new(\"bash\"); } }\n";
    assert_eq!(bare_names(&test_code("src/x.rs", src)), ["bash"]);
}

#[test]
fn the_crates_own_program_by_cargo_is_a_full_path_and_another_env_value_is_not() {
    assert!(bare_names("fn f() { Command::new(env!(\"CARGO_BIN_EXE_merge-queue\")); }").is_empty());
    assert_eq!(bare_names("fn f() { Command::new(env!(\"PROGRAM\")); }"), ["<env ! ( PROGRAM )>"]);
}

#[test]
fn the_ways_round_the_scan_are_closed() {
    assert_eq!(bare_names(r#"crate::prog::other("cmd.exe"); prog::other(args[0]);"#), ["cmd.exe", "<args [ 0 ]>"]);
    assert!(bare_names(r#"crate::prog::other(system_tool("cmd.exe"));"#).is_empty());
    // A space before the parenthesis, a path to Command, raw strings and byte strings.
    assert_eq!(bare_names("Command::new (\"bash\"); std::process::Command :: new(r\"sh\"); Command::new(r#\"zsh\"#)"), ["bash", "sh", "zsh"]);
    // A rename of Command, by use and by type.
    assert_eq!(bare_names("use std::process::Command as C;\nfn f() { C::new(\"bash\"); }"), ["bash"]);
    assert_eq!(bare_names("type P = std::process::Command;\nfn f() { P::new(\"bash\"); }"), ["bash"]);
    // A non-literal argument is a full path only when it goes through a builder or is bound to one.
    assert!(bare_names("fn f() { Command::new(system_tool(\"wsl.exe\")); Command::new(std::env::temp_dir().join(\"x\")); }").is_empty());
    assert!(bare_names("fn f() { let exe = system_tool(\"wsl.exe\"); Command::new(&exe); let p: String = \"C:/x\".into(); let q = \"D:/y\"; Command::new(q); }").is_empty());
    assert_eq!(bare_names("fn f(name: &str) { Command::new(name); }").len(), 1);
    assert!(bare_names("fn f(name: &str) { clap::Command::new(name); }").is_empty());
    assert_eq!(bare_names("fn f() { let n = \"bash\"; Command::new(n); }").len(), 1);
    assert_eq!(bare_names("fn f() { Command::new(format!(\"{x}\")); }").len(), 1);
    // The ways found round the first scan: the constructor taken as a value, a computed program, a name
    // that is bound somewhere else (another function, or a parameter), and a name bound twice.
    assert_eq!(bare_names("fn f() { let g = Command::new; g(\"bash\"); }").len(), 1);
    assert_eq!(bare_names("fn f() { let v = [\"bash\"]; v.iter().map(Command::new); }").len(), 1);
    assert_eq!(bare_names("fn f() { Command::new([\"ba\", \"sh\"].join(\"\")); }").len(), 1);
    assert_eq!(bare_names("fn a() { let exe = system_tool(\"x\"); }\nfn b() { Command::new(&exe); }").len(), 1);
    assert_eq!(bare_names("fn f() { let exe = system_tool(\"x\"); let exe = \"bash\"; Command::new(&exe); }").len(), 1);
    assert_eq!(bare_names("fn f() { Command::new(base.join(\"x\")); }").len(), 1);
    // A string that says Command::new(...) is not a call; a helper marked cfg(test) outside the test module is test code.
    assert!(bare_names("fn f() { let s = \"Command::new(\\\"bash\\\")\"; }").is_empty());
    assert!(test_code("src/x.rs", "// #[cfg(test)]\nfn f() { Command::new(\"bash\"); }\n").trim().is_empty());
    assert_eq!(bare_names(&test_code("src/x.rs", "#[cfg(test)]\nfn helper() { Command::new(\"bash\"); }\nfn code() {}\n")), ["bash"]);
}

/// The names of the readings of the machine's free memory. The supervisor asks for it through `HostMem` (`supervisor/reclaim.rs`), which a
/// test build fills with a fixed number.
const REAL_MEMORY_READINGS: &[&str] = &["avail_mem_mb", "GlobalMemoryStatusEx"];

/// What in `text` names a real memory reading.
pub fn real_memory_readings(text: &str) -> Vec<String> {
    lex(text).into_iter().filter(|x| x.kind == Kind::Ident && REAL_MEMORY_READINGS.contains(&x.text.as_str())).map(|x| x.text).collect()
}

#[test]
fn no_test_reads_how_much_memory_the_machine_has_free() {
    let base = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut all = Vec::new();
    for dir in ["src", "merge-queue/src", "tests", "merge-queue/tests"] {
        files(&base.join(dir), base, &mut all);
    }
    assert!(all.len() > 100, "{} files read", all.len());
    let found: Vec<String> = all
        .iter()
        .filter(|(r, _)| r != "src/testrules.rs")
        .flat_map(|(rel, text)| real_memory_readings(&test_code(rel, text)).into_iter().map(move |n| format!("{rel}: test code reaches {n}, the free memory of the machine that runs the tests (the pool runs there too, so the suite goes red whenever the machine is busy): a `Pool` of a test build already has a fixed number (`HostMem`, `TEST_HOST_MEM_MB` in src/supervisor/reclaim.rs); to try another number set `pool.reclaim.host_mem = HostMem(Box::new(|| Some(1234)))` instead of reading the machine")))
        .collect();
    assert!(found.is_empty(), "{}", found.join("\n"));
}

#[test]
fn the_scan_for_memory_readings_finds_them_in_test_code_only() {
    assert_eq!(real_memory_readings("fn t() { crate::winsys::avail_mem_mb(); let f = winsys::avail_mem_mb; GlobalMemoryStatusEx(&mut m); }"), ["avail_mem_mb", "avail_mem_mb", "GlobalMemoryStatusEx"]);
    assert!(real_memory_readings("// avail_mem_mb\nfn t() { let s = \"avail_mem_mb\"; }").is_empty());
    let src = "fn real() { winsys::avail_mem_mb(); }\n#[cfg(not(test))]\nfn m() { winsys::avail_mem_mb(); }\n#[cfg(test)]\nmod tests { fn t() { winsys::avail_mem_mb(); } }\n";
    assert_eq!(real_memory_readings(&test_code("src/x.rs", src)).len(), 1);
}
