//! The guard over the code of `setup` that decides what to do (`steps.rs`, the pure files, and the
//! trait file `machine.rs`). It is a tripwire: it lists what the step code may name, and anything
//! else fails a test with the line, so the usual ways of reaching the machine from there are noticed
//! when they are written. It does not prove that nothing reaches the machine: Rust has other roads
//! than the ones listed. What holds is that `Real` cannot be built in a test build (its constructor
//! is not compiled there), so a test that gives the step code a `Fake` cannot install anything,
//! whatever the step does. The step code reaches the machine through `c.m` (the `Machine` trait in
//! `machine.rs`); only `real.rs` and what is under `real/` act on it.
//!
//! What it checks, on the source with comments and the insides of strings blanked out:
//! - every `use` line is one of the file's profile, exactly;
//! - every path (`a::b::c`) starts with one of the profile's paths;
//! - every macro is one of the profile's;
//! - every attribute is one of `ALLOWED_ATTRIBUTES`; no `unsafe`, `extern`, `static`, or `mod`
//!   other than the one that holds the tests;
//! - no call of a method that reads or runs something on its own (`.exists()`, `.spawn()`...).

use crate::testrules::lex::{is_ident_char, lex, without_tests, Kind, Tok};

/// What one audited file may name: its `use` lines (each exactly), the paths it may start a
/// `::` path with, and its macros.
pub struct Profile {
    pub uses: &'static [&'static str],
    pub paths: &'static [&'static str],
    pub macros: &'static [&'static str],
    /// Macros that may be defined in this file, by name (a definition can paste pieces into paths that
    /// this audit judges only as the tokens they are written as).
    pub defs: &'static [(&'static str, &'static str)],
    /// Child modules of the file that may be declared by name (each is audited as a file of its own).
    pub mods: &'static [&'static str],
}

/// Paths that are only types and constructors of the language.
const BASE_PATHS: &[&str] = &["Self", "Option", "Result", "Vec", "String", "str", "Path", "PathBuf", "HashMap", "State", "Who", "Fix", "Plan", "Report", "Choice", "Gh", "Wsl", "Home", "Prep", "ConfigError", "Facts", "Probe", "Owner", "TaskKey"];

/// The one macro the step code may define, by its body as the lexer joins it.
const STEP_BODY: &str = "{($id:expr,$needs:expr,$check:expr,$apply:expr,$hint:expr)=>{Step{id:$id,needs:$needs,makes:false,refresh:true,fix:SETUP,who:Who::Agent,hint:$hint,look:false,check:$check,apply:Some($apply)}};}";

/// The step code (`steps.rs`).
pub const STEPS: Profile = Profile {
    uses: &[
        "use std::collections::HashMap;",
        "use std::path::{Path, PathBuf};",
        "use super::fix;",
        "use super::machine::Machine;",
        "use super::plan::{self, Choice, Fix, Named, Plan, Report, State, Who};",
        "use super::prereq::{self, Facts, Gh};",
        "use super::{rootfs, Opts};",
        "use config_step::{apply_config, check_config};",
        "use crate::config::Config;",
        "use crate::wsl;",
    ],
    paths: &[
        "plan", "State", "Who", "Gh", "Fix", "Self", "Option", "Result", "Vec", "String", "HashMap", "Path", "PathBuf", "Report", "Line", "Step", "Ctx", "Choice", "fix", "prereq::gh_fix", "prereq::wsl_fix",
        "prereq::missing_scopes", "rootfs::ROCKY", "wsl::PROTO", "super::TEMPLATE", "super::VOLUME", "super::RUNNER", "super::PROVISION",
    ],
    macros: &["format", "println", "vec", "matches", "step"],
    defs: &[("step", STEP_BODY)],
    mods: &["config_step"],
};

/// The config step, a child of the step code: it reaches what the step code has by `super`.
pub const STEPS_PART: Profile = Profile {
    uses: &["use super::{fix, fp, plan, sso_words, Ctx, Fix, Gh, State};"],
    paths: &["fix", "sso_words", "super::super::TEMPLATE", "plan", "State", "Who", "Gh", "Fix", "Self", "Option", "Result", "Vec", "String", "Path", "PathBuf", "Ctx", "fp"],
    macros: &["format", "vec", "matches"],
    defs: &[],
    mods: &[],
};

/// The rules and the pure helpers: they read and write nothing, so they name no machine at all.
pub const PURE: Profile = Profile {
    uses: &["use serde::Serialize;", "use super::plan::Fix;", "use crate::config::registered_config;"],
    paths: &["serde", "serde_json", "toml", "toml_edit", "super::plan", "std::iter"],
    macros: &["format", "vec", "matches", "include_str"],
    defs: &[],
    mods: &[],
};

/// The trait that is the only door to the machine: signatures, no bodies.
pub const TRAIT: Profile = Profile {
    uses: &["use std::path::{Path, PathBuf};", "use super::plan::{ConfigError, Probe};", "use super::prereq::Facts;", "use crate::config::Config;"],
    paths: &[],
    macros: &[],
    defs: &[],
    mods: &[],
};

pub const ALLOWED_ATTRIBUTES: &[&str] = &["derive", "cfg", "allow", "serde"];

/// Methods that do something on their own when called on a path or a command, with nothing in
/// the parentheses: the code has no use for them, `Machine` has the ones it needs.
pub const DENIED_METHODS: &[&str] = &[
    "exists", "is_file", "is_dir", "is_symlink", "canonicalize", "metadata", "symlink_metadata", "read_dir", "read_link", "try_exists", "spawn", "output", "status",
];

/// The source with comments removed and the inside of strings and characters blanked (the quotes
/// stay), the same length and the same lines.
pub fn strip(src: &str) -> String {
    let mut out: Vec<char> = src.chars().map(|c| if c == '\n' { '\n' } else { ' ' }).collect();
    let b: Vec<char> = src.chars().collect();
    for t in lex(src) {
        match t.kind {
            Kind::Str => {
                out[t.at] = '"';
                out[t.end - 1] = '"';
                // A prefix (b, r#, br) is kept as it is, then the quote.
                let q = (t.at..t.end).find(|k| b[*k] == '"').unwrap_or(t.at);
                for k in t.at..q {
                    out[k] = b[k];
                }
                out[q] = '"';
            }
            Kind::Char => {
                out[t.at] = '\'';
                out[t.end - 1] = '\'';
            }
            _ => out[t.at..t.end].copy_from_slice(&b[t.at..t.end]),
        }
    }
    out.into_iter().collect()
}

/// Tokens as one string, a space only between two words.
fn joined(t: &[Tok]) -> String {
    let mut s = String::new();
    for x in t {
        if s.chars().next_back().is_some_and(is_ident_char) && x.text.chars().next().is_some_and(is_ident_char) {
            s.push(' ');
        }
        s.push_str(&x.text);
    }
    s
}

/// Everything in `src` that is not allowed, one line each.
pub fn audit(src: &str) -> Vec<String> {
    audit_with(src, &STEPS)
}

/// `audit` with the allowances of one profile. It judges the tokens of the source.
pub fn audit_with(src: &str, profile: &Profile) -> Vec<String> {
    let t = lex(src);
    let mut bad: Vec<String> = Vec::new();
    let mut skip = vec![false; t.len()];
    let allowed_uses: Vec<String> = profile.uses.iter().map(|u| joined(&lex(u))).collect();

    // `use` statements: each, whole, must be one of the allowed ones; they are then taken out.
    let mut i = 0;
    while i < t.len() {
        if t[i].ident("use") {
            let end = (i..t.len()).find(|k| t[*k].punct(";")).map(|k| k + 1).unwrap_or(t.len());
            let stmt = joined(&t[i..end]);
            if !allowed_uses.contains(&stmt) {
                bad.push(format!("line {}: `{stmt}` is not one of the imports the step code may have", t[i].line));
            }
            skip[i..end].iter_mut().for_each(|s| *s = true);
            i = end;
        } else {
            i += 1;
        }
    }

    let mut i = 0;
    while i < t.len() {
        if skip[i] || t[i].kind != Kind::Ident {
            i += 1;
            continue;
        }
        // A path: ident (:: ident)*.
        let start = i;
        let mut path = t[i].text.clone();
        let mut j = i + 1;
        while j + 1 < t.len() && t[j].punct("::") && t[j + 1].kind == Kind::Ident {
            path.push_str("::");
            path.push_str(&t[j + 1].text);
            j += 2;
        }
        let last = &t[j - 1];
        let next = t.get(j);
        let prev = start.checked_sub(1).map(|p| &t[p]);
        let prev_dot = prev.is_some_and(|p| p.punct("."));
        let line = t[start].line;
        if prev.is_some_and(|p| p.punct("::")) && !start.checked_sub(2).map(|p| &t[p]).is_some_and(|p| p.kind == Kind::Ident) {
            bad.push(format!("line {line}: the path `::{path}` begins at the crate root of another crate"));
        }
        if path == "macro_rules" && next.is_some_and(|n| n.punct("!")) {
            // A definition is refused unless the profile names it: its body is pasted into code that is judged as written.
            let name = t.get(j + 1).map(|n| n.text.as_str()).unwrap_or("");
            match profile.defs.iter().find(|d| d.0 == name) {
                None => bad.push(format!("line {line}: the macro definition `{name}` is not allowed here (its pieces could be pasted into a path this audit does not see)")),
                Some((_, pinned)) => {
                    // An allowed definition is pinned by its text: a body that builds a path from fragments is another macro.
                    let open = (j..t.len()).find(|k| t[*k].punct("{"));
                    let close = open.and_then(|o| {
                        let mut d = 0i32;
                        (o..t.len()).find(|k| {
                            d += t[*k].punct("{") as i32 - t[*k].punct("}") as i32;
                            d == 0
                        })
                    });
                    let body = match (open, close) {
                        (Some(o), Some(c)) => joined(&t[o..=c]),
                        _ => String::new(),
                    };
                    if body != *pinned {
                        bad.push(format!("line {line}: the macro `{name}` differs from the one this audit allows (its body is pinned; actual: {body})"));
                    }
                }
            }
        } else if next.is_some_and(|n| n.punct("!") && n.at == last.end) && !prev_dot && !matches!(path.as_str(), "if" | "while" | "match" | "return" | "in" | "else") {
            if !profile.macros.contains(&path.as_str()) {
                bad.push(format!("line {line}: the macro `{path}!` is not allowed"));
            }
        } else if matches!(path.as_str(), "unsafe" | "extern" | "static" | "asm") {
            bad.push(format!("line {line}: `{path}` is not allowed"));
        } else if path == "mod" {
            // Only the module that holds the tests, declared from a file of its own.
            let name_ok = t.get(j).is_some_and(|n| n.ident("tests")) && t.get(j + 1).is_some_and(|n| n.punct(";"));
            let cfg_before = start >= 7 && joined(&t[start - 7..start]) == "#[cfg(test)]";
            let child = t.get(j).is_some_and(|n| profile.mods.contains(&n.text.as_str())) && t.get(j + 1).is_some_and(|n| n.punct(";"));
            if !(name_ok && cfg_before) && !child {
                bad.push(format!("line {line}: a module other than the test module is declared here"));
            }
        } else if path.contains("::") && !prev_dot {
            let allowed = profile.paths.iter().chain(BASE_PATHS.iter()).any(|a| path == *a || path.starts_with(&format!("{a}::")));
            if !allowed {
                bad.push(format!("line {line}: the path `{path}` is not one the step code may name (it reaches the machine another way than `c.m`)"));
            }
            // A method called with the path syntax (`Path::exists(p)`) reads or runs the same as the dot form.
            // Taken as a value (`.any(Path::is_file)`, `let g = Path::read_dir;`) it is the same call made elsewhere.
            if DENIED_METHODS.contains(&last.text.as_str()) {
                bad.push(format!("line {line}: `{path}` reads or runs something itself (called or taken as a value): ask the machine"));
            }
        }
        if prev_dot && DENIED_METHODS.contains(&path.as_str()) && next.is_some_and(|n| n.punct("(")) && t.get(j + 1).is_some_and(|n| n.punct(")")) {
            bad.push(format!("line {line}: `.{path}()` reads or runs something itself: ask the machine"));
        }
        i = j;
    }

    // Attributes: `#[name...]`, and no inner attribute.
    for (k, x) in t.iter().enumerate() {
        if !x.punct("#") {
            continue;
        }
        match (t.get(k + 1), t.get(k + 2)) {
            (Some(b), Some(n)) if b.punct("[") && n.kind == Kind::Ident => {
                if !ALLOWED_ATTRIBUTES.contains(&n.text.as_str()) {
                    bad.push(format!("line {}: the attribute `#[{}]` is not allowed", x.line, n.text));
                }
            }
            (Some(b), _) if b.punct("!") => bad.push("an inner attribute (`#![...]`) is not allowed".into()),
            (Some(b), _) if b.punct("[") => bad.push(format!("line {}: an attribute that is not a name is not allowed", x.line)),
            _ => {}
        }
    }
    bad
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::path::{Path, PathBuf};

    fn setup_dir() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("src").join("setup")
    }

    /// Every `.rs` file under `src/setup`, by its path below it with forward slashes.
    fn files() -> Vec<(String, String)> {
        fn walk(dir: &Path, base: &Path, out: &mut Vec<(String, String)>) {
            for e in std::fs::read_dir(dir).unwrap().flatten() {
                let p = e.path();
                if p.is_dir() {
                    walk(&p, base, out);
                } else if p.extension().is_some_and(|x| x == "rs") {
                    let rel = p.strip_prefix(base).unwrap().to_string_lossy().replace('\\', "/");
                    out.push((rel, std::fs::read_to_string(&p).unwrap().replace("\r\n", "\n")));
                }
            }
        }
        let mut out = Vec::new();
        walk(&setup_dir(), &setup_dir(), &mut out);
        out
    }

    /// The code of a file without its test items (cut by token, at item level: a comment or a string
    /// that says `#[cfg(test)]` cuts nothing, and what follows a test item is still code).
    fn code_of(text: &str) -> String {
        without_tests(text)
    }

    /// Names every `fn` that has a body.
    pub fn bodies(src: &str) -> Vec<String> {
        let code = strip(src);
        let mut out = Vec::new();
        let mut from = 0;
        while let Some(k) = code[from..].find("fn ") {
            let at = from + k;
            from = at + 3;
            if code[..at].chars().next_back().is_some_and(is_ident_char) {
                continue;
            }
            let (mut depth, mut end) = (0i32, None);
            for (j, c) in code[at..].char_indices() {
                match c {
                    '(' | '[' => depth += 1,
                    ')' | ']' => depth -= 1,
                    ';' if depth == 0 => break,
                    '{' if depth == 0 => {
                        end = Some(j);
                        break;
                    }
                    _ => {}
                }
            }
            if end.is_some() {
                out.push(code[at..].lines().next().unwrap_or("").trim().to_string());
            }
        }
        out
    }

    #[test]
    fn every_file_of_setup_is_audited_or_is_the_real_machine_or_is_test_only() {
        let mut bad = Vec::new();
        let mut seen = 0;
        for (name, text) in files() {
            let exempt = name == "real.rs" || name.starts_with("real/") || matches!(name.as_str(), "guard.rs" | "fake.rs" | "contract.rs" | "steps/tests.rs");
            if exempt {
                continue;
            }
            let profile = match name.as_str() {
                "steps.rs" => &STEPS,
                "steps/config_step.rs" => &STEPS_PART,
                "machine.rs" => &TRAIT,
                "plan.rs" | "prereq.rs" | "rootfs.rs" | "skill.rs" | "fix.rs" => &PURE,
                other => {
                    bad.push(format!("{other}: a file of setup/ that is neither audited nor named as the real machine or a test: add it to the guard, or put it under real/"));
                    continue;
                }
            };
            seen += 1;
            let code = code_of(&text);
            bad.extend(audit_with(&code, profile).into_iter().map(|b| format!("{name}: {b}")));
            if name == "machine.rs" {
                bad.extend(bodies(&code).into_iter().map(|b| format!("{name}: a method with a body (a default would be a way round the machine): {b}")));
            }
        }
        assert!(seen == 8, "{seen} audited files");
        assert!(bad.is_empty(), "the code of setup names what it may not:\n{}", bad.join("\n"));
    }

    #[test]
    fn a_default_body_in_the_trait_is_found_and_a_signature_is_not() {
        assert_eq!(bodies("pub trait M { fn a(&self) -> Option<u8>; fn b(&self, x: &[&str]) -> Result<(), String> { Ok(()) } }").len(), 1);
        assert!(bodies("pub trait M { fn a(&self, p: &Path) -> bool; fn b(&self) -> Vec<(char, Vec<&'static str>)>; }").is_empty());
    }

    #[test]
    fn no_file_of_setup_redirects_a_module_with_path() {
        let setup_rs = std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("src").join("setup.rs")).unwrap();
        let mut all = files();
        all.push(("../setup.rs".into(), setup_rs));
        let found: Vec<String> = all.iter().filter(|(_, t)| strip(t).lines().any(|l| l.trim_start().starts_with("#[path") || l.contains("#[path"))).map(|(n, _)| n.clone()).collect();
        assert!(found.is_empty(), "#[path] redirects a module to a file the guard does not read: {found:?}");
    }

    #[test]
    fn a_pure_file_that_reads_the_machine_is_stopped() {
        assert!(!audit_with("use std::fs;\nfn f() { let _ = fs::read(\"a\"); }", &PURE).is_empty());
        assert!(!audit_with("fn f() { std::process::Command::new(\"x\"); }", &PURE).is_empty());
        assert!(!audit_with("fn f() { crate::winsys::wsl_distros(); }", &PURE).is_empty());
        assert!(audit_with("use serde::Serialize;\nfn f() { let _ = serde_json::from_str::<u8>(\"1\"); }", &PURE).is_empty());
        // What follows a test module is code again and is audited.
        assert!(!audit_with(&code_of("fn a() {}\n#[cfg(test)]\nmod tests {\n    fn t() {}\n}\nfn sneaky() { std::fs::read(\"x\"); }\n"), &STEPS).is_empty());
        assert!(audit_with(&code_of("fn a() {}\n#[cfg(test)]\nmod tests {\n    fn t() { std::fs::read(\"x\"); }\n}\n"), &STEPS).is_empty());
    }

    fn fails(snippet: &str, why: &str) {
        let bad = audit(snippet);
        assert!(!bad.is_empty(), "this was not stopped ({why}): {snippet}");
    }

    #[test]
    fn every_way_round_the_machine_is_stopped() {
        // The ones a deny list of strings let through.
        fails("use std::{fs, process};\nfn f() { fs::write(\"a\", \"b\").unwrap(); }", "grouped import");
        fails("use std::fs;\nfn f() { let _ = fs::read(\"a\"); }", "import of fs");
        fails("use std::fs as f;", "renamed import");
        fails("use std::*;", "glob import");
        fails("use std::process::Command as C;", "renamed command");
        fails("fn f() { std::fs::write(\"a\", \"b\").unwrap(); }", "full path");
        fails("fn f() { ::std::fs::write(\"a\", \"b\").unwrap(); }", "leading ::");
        fails("fn f() { std :: fs :: write(\"a\", \"b\").unwrap(); }", "spaces in the path");
        fails("fn f() { crate::util::write_atomic(\"a\", b\"b\").unwrap(); }", "state write");
        fails("fn f() { super::root(\"d\", &[], None, 1).ok(); }", "the one that runs in a distro");
        fails("fn f() { crate::wsl::run_with(c, None, d).ok(); }", "wsl run");
        fails("fn f() { prereq::gather(); }", "gather");
        fails("fn f() { super::verify::prove(&c, \"p\").ok(); }", "the proof");
        fails("fn f() { ureq::get(\"https://x\").call().ok(); }", "network");
        fails("fn f() { std::net::TcpStream::connect(\"x\").ok(); }", "socket");
        fails("fn f() { upkeep::distro_disk(\"x\"); }", "upkeep");
        fails("fn f() { supervisor::doctor(&c); }", "supervisor");
        fails("fn f() { let p = Path::new(\"x\"); if p.exists() {} }", "method on a path");
        fails("fn f(p: &Path) { let _ = p.canonicalize(); }", "canonicalize");
        fails("fn f(c: Command) { c.spawn().ok(); }", "spawn");
        fails("fn f() { let _ = include_str!(\"x\"); }", "include");
        fails("fn f() { let _ = env!(\"X\"); }", "env macro");
        fails("fn f() { unsafe { } }", "unsafe");
        fails("extern \"C\" { fn x(); }", "extern");
        fails("#[path = \"../real.rs\"]\nmod r;", "another module by path");
        fails("mod other { pub fn f() {} }", "an inline module");
        fails("#[no_mangle]\nfn f() {}", "attribute");
        fails("fn f() { type T = std::fs::File; }", "type alias");
        fails("fn f() { let r = Real::new(); }", "the real machine by a bare name");
        fails("fn f() { let m = real::Real::new(); }", "the real machine by path");
        fails("macro_rules! m { ($a:ident, $b:ident, $c:ident) => { $a::$b::$c } }", "a macro that builds a path from fragments");
        fails("macro_rules! step2 { () => {} }", "a macro definition under a name the profile does not list");
        // Hiding it in a place the scan skips does not help: strings and comments are not code, but
        // a path after them is still a path.
        fails("// ok\nfn f() { let _ = \"x\"; std::fs::remove_dir_all(\"x\").ok(); }", "after a string");
        fails("fn f() { /* c */ std::process::exit(1); }", "after a comment");
        fails("fn f() { let _ = r#\"x\"#; std::process::exit(1); }", "after a raw string");
        // The four ways round the first version of this guard.
        fails("fn f(p: &Path) { let _ = Path::exists(p); }", "a method called with the path syntax on an allowed head");
        fails("fn f(p: &Path) { let _ = PathBuf::metadata(p); }", "the same on PathBuf");
        fails("use\tstd::fs;\nfn f() {}", "a tab after use");
        fails("use\nstd::fs;\nfn f() {}", "a line break after use");
        fails("use super::plan::{self as p, Fix};", "a brace-grouped alias");
        fails("use std::path::{Path as P, PathBuf};", "an alias inside braces");
        fails("fn f() { let _ = br\"x\"; std::process::exit(1); }", "after a raw byte string");
        fails("fn f() { let _ = br#\"x\"y\"#; std::process::exit(1); }", "after a raw byte string with marks");
        fails("// #[cfg(test)]\nfn f() { std::process::exit(1); }", "a comment that says cfg(test) does not cut the file");
        fails(&code_of("/* #[cfg(test)] */\nfn f() { std::process::exit(1); }\n"), "a block comment that says cfg(test)");
        fails(&code_of("fn g() { let _ = \"#[cfg(test)]\"; }\nfn f() { std::process::exit(1); }\n"), "a string that says cfg(test)");
    }

    #[test]
    fn only_the_macro_the_profile_names_may_be_defined() {
        let real = format!("macro_rules! step {STEP_BODY}");
        assert!(audit(&real).is_empty(), "{:?}", audit(&real));
        assert!(!audit_with(&real, &PURE).is_empty());
        // The name is the allowed one but the body is another: refused (a body that pastes fragments into a path).
        assert!(audit("macro_rules! step { ($a:ident, $b:ident) => { $a::$b } }").iter().any(|m| m.contains("differs")));
        assert!(audit("macro_rules! step { ($id:expr, $needs:expr, $check:expr, $apply:expr, $hint:expr) => { Step { id: $id, needs: $needs, makes: false, refresh: true, fix: SETUP, who: Who::Agent, hint: $hint, look: false, check: $check, apply: Some($apply) } }; (x) => {} }").iter().any(|m| m.contains("differs")));
        // A denied method taken as a value is refused like the call.
        for code in ["fn f(v: &[String]) -> bool { v.iter().any(Path::is_file) }", "fn f() { let g = Path::read_dir; }"] {
            assert!(audit(code).iter().any(|m| m.contains("taken as a value")), "{code}");
        }
    }

    #[test]
    fn what_the_steps_need_is_allowed_and_text_in_strings_and_comments_is_not_read_as_code() {
        let ok = "use std::path::{Path, PathBuf};\nuse super::plan::{self, Choice, Fix, Named, Plan, Report, State, Who};\n// std::fs::write(\"x\") is only a comment\nfn f(c: &mut Ctx) -> State {\n    let s = \"std::fs::write and .exists() in a string\";\n    let r = r#\"crate::util::write_atomic\"#;\n    if c.m.is_file(\"p\") { return State::Done(format!(\"{s}{r}\")); }\n    let q = 'a';\n    let _ = plan::NEW_DISTRO;\n    State::Todo(String::new())\n}\n";
        let bad = audit(ok);
        assert!(bad.is_empty(), "{bad:?}");
    }

    #[test]
    fn no_test_names_a_path_with_a_drive_letter() {
        // A test that writes a drive path is one slip from touching that drive. Paths are built from
        // a folder made for the test, or are plain data without a drive.
        let mut all = files();
        all.push(("../setup.rs".into(), std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("src").join("setup.rs")).unwrap().replace("\r\n", "\n")));
        let mut found = Vec::new();
        for (name, text) in &all {
            // Test code: all of the files that only hold tests, and what follows `#[cfg(test)]` in the others.
            let tests = match name.as_str() {
                "fake.rs" | "contract.rs" | "steps/tests.rs" | "guard.rs" => text.as_str(),
                _ => text.find("#[cfg(test)]\nmod tests").map(|i| &text[i..]).unwrap_or(""),
            };
            for (n, line) in tests.lines().enumerate().filter(|(_, l)| !l.contains("drive_path(")) {
                if let Some(w) = drive_path(line) {
                    found.push(format!("{name}:{}: {w}", n + 1));
                }
            }
        }
        assert!(found.is_empty(), "a test names a drive path:\n{}", found.join("\n"));
    }

    /// The first place in a line where a lone letter, a colon and a slash or backslash follow one
    /// another, the letter not continuing a word. This function's own text is not caught: it writes the colon as a char.
    fn drive_path(line: &str) -> Option<String> {
        let b: Vec<char> = line.chars().collect();
        for i in 1..b.len().saturating_sub(1) {
            if b[i] == ':' && b[i - 1].is_ascii_alphabetic() && (i < 2 || !is_ident_char(b[i - 2])) && (b[i + 1] == '/' || b[i + 1] == '\\') {
                // `https://` and the like: a word of more than one letter before the colon is not a drive.
                return Some(b[i - 1..(i + 3).min(b.len())].iter().collect());
            }
        }
        None
    }

    #[test]
    fn the_drive_path_scan_finds_what_it_is_for() {
        assert!(drive_path("let p = \"E:/ci-pool\";").is_some());
        assert!(drive_path("let p = r\"d:\\x\";").is_some());
        assert!(drive_path("let u = \"https://github.com\";").is_none());
        assert!(drive_path("format!(\"{l}:/ci-pool\")").is_none());
        assert!(drive_path("a::b::c").is_none());
    }
}
