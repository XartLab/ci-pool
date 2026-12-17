//! What keeps a request or a child process from being made any other way than through the places
//! meant for it, and what enforces each part. This is a tripwire for ordinary code and a lock on what
//! the build depends on; it is not a proof against code written to evade it.
//! - the compiler, outside test builds: `queue-http`'s `Client` takes the process's one record of
//!   limits itself, `Limits` has no `Default` and no constructor, and `Client` has no function that
//!   sends without asking that record (doc tests of `merge-queue/http` show what does not compile);
//! - the lockfile test here: over the resolved packages of the three crates' lockfiles, no package
//!   but `queue-http` depends on an HTTP or TLS client, however a manifest names it (key, table form,
//!   `package =` rename, path dependency); and the direct dependencies of `merge-queue`,
//!   `queue-settings` and `queue-http` are each an allow-list;
//! - the layering test (`tests/layering`): only the GitHub layer (`gh/`) names `queue_http`;
//! - `#![forbid(unsafe_code)]` at the top of `queue-settings`' and `queue-http`'s `lib.rs`, and `#![deny(unsafe_code)]`
//!   at the top of `merge-queue`'s, lifted in one file only (`notify/command.rs`, which stops the whole process
//!   tree of a notify command; a denial can be lifted, a prohibition cannot, so the file is listed) (tested);
//! - the token test here, a tripwire: every `.rs` file of the three crates (their `src`, `tests`,
//!   `benches`, `examples`, folders of any name inside them, and any `build.rs`) is split into tokens
//!   (comments and the insides of strings and characters are not code, white space does not matter)
//!   and these identifiers outside the listed allowances fail the test: the names for starting a
//!   program, `TcpStream`, `TcpListener`, `UdpSocket`, `UnixStream`, `UnixListener`, `UnixDatagram`,
//!   `unsafe`, `include` followed by `!`, `std::os` (also inside `std::{..}`), `extern` followed by a
//!   string, and a key `path` inside any attribute (`r#path` too, nested `cfg_attr(..)` too). An
//!   allowance is a file, a token sequence, how many times it occurs and what it may do; occurrences
//!   of a listed sequence are not looked at, and a listed sequence that occurs another number of
//!   times fails;
//! - `info.rs` refuses at run time any `git` call but the two it is for (`allowed`, tested).
//!
//! Not a proof: a macro can build a name from parts, and a dependency can do the work. What holds the
//! boundary is the lockfile test, the allow-lists of direct dependencies, and the denial of unsafe code.
//! Also not covered: what a listed sequence is given as arguments elsewhere (`gh auth token` is fixed
//! text; `scopes/tests.rs` runs programs in temporary directories, in tests only), and a test build's
//! guard against real hosts, which exists only where the feature `loopback-only` is on
//! (`merge-queue`'s tests and `queue-http`'s own), not in the root crate's tests.
use std::collections::{BTreeMap, BTreeSet};

/// Packages that make or carry a request: only `queue-http` (and what these depend on themselves)
/// may depend on them.
const CLIENTS: &[&str] = &["ureq", "ureq-proto", "hyper", "hyper-util", "reqwest", "isahc", "attohttpc", "minreq", "surf", "awc", "curl", "curl-sys", "h2", "tokio", "native-tls", "rustls", "openssl", "openssl-sys", "schannel", "socket2", "mio"];

/// What `merge-queue` itself may depend on directly.
const ALLOWED: &[&str] = &["humantime", "jiff", "libc", "queue-http", "queue-settings", "regex", "serde", "serde_json", "toml", "windows-sys", "yaml-rust2"];

/// What `queue-settings` may depend on directly (its own lockfile).
const ALLOWED_SETTINGS: &[&str] = &["schemars", "serde", "toml"];

fn lock(dir: &str) -> BTreeMap<String, Vec<String>> {
    let text = std::fs::read_to_string(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(dir).join("Cargo.lock")).unwrap_or_else(|e| panic!("{dir}/Cargo.lock: {e}: every crate of the queue keeps its lockfile (`cargo generate-lockfile` in it)"));
    let v: toml::Value = toml::from_str(&text).unwrap();
    let mut out: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for p in v["package"].as_array().unwrap() {
        let name = p["name"].as_str().unwrap().to_string();
        let deps = p.get("dependencies").and_then(|d| d.as_array()).map(|d| d.iter().filter_map(|x| x.as_str().map(|s| s.split(' ').next().unwrap().to_string())).collect::<Vec<String>>()).unwrap_or_default();
        out.entry(name).or_default().extend(deps);
    }
    out
}

/// Which packages of a lock depend on a client, outside what may.
fn offenders(lock: &BTreeMap<String, Vec<String>>) -> Vec<String> {
    lock.iter().filter(|(name, _)| name.as_str() != "queue-http" && !CLIENTS.contains(&name.as_str())).flat_map(|(name, deps)| deps.iter().filter(|d| CLIENTS.contains(&d.as_str())).map(move |d| format!("{name} -> {d}"))).collect()
}

#[test]
fn only_queue_http_depends_on_an_http_or_tls_client_and_the_queue_has_an_allow_list_of_dependencies() {
    let l = lock(".");
    let bad = offenders(&l);
    assert!(bad.is_empty(), "a package other than `queue-http` depends on an HTTP or TLS client (by whatever key, table or path): {bad:?}; a request must go through `merge-queue/http`, which holds the rate limits");
    let direct: BTreeSet<&str> = l["merge-queue"].iter().map(String::as_str).collect();
    let extra: Vec<&&str> = direct.iter().filter(|d| !ALLOWED.contains(d)).collect();
    assert!(extra.is_empty(), "`merge-queue` depends directly on {extra:?}: add it to ALLOWED in gh/boundary_tests.rs only if it cannot make a request");
    assert!(direct.contains("queue-http"));
    // The settings crate and the client's crate have their own lockfiles and allow-lists.
    let s = lock("settings");
    assert!(offenders(&s).is_empty(), "{:?}", offenders(&s));
    let own_s: BTreeSet<&str> = s["queue-settings"].iter().map(String::as_str).collect();
    let extra_s: Vec<&&str> = own_s.iter().filter(|d| !ALLOWED_SETTINGS.contains(d)).collect();
    assert!(extra_s.is_empty(), "`queue-settings` depends directly on {extra_s:?}: add it to ALLOWED_SETTINGS only if it cannot make a request");
    let h0 = lock("http");
    assert!(offenders(&h0).is_empty(), "{:?}", offenders(&h0));
    // The crate of the client stays small, and has its own lockfile.
    let h = lock("http");
    let own: BTreeSet<&str> = h["queue-http"].iter().map(String::as_str).collect();
    assert_eq!(own, BTreeSet::from(["serde_json", "ureq"]), "queue-http depends on the client and nothing else but JSON");
    assert!(h.contains_key("ureq"));
}

#[test]
fn the_lockfile_test_sees_every_way_to_depend_on_a_client() {
    // A package that depends on a client under another name, in table form or through a path, is a
    // package that depends on it in the lock: the lock holds real names.
    let fake = |pairs: &[(&str, &[&str])]| pairs.iter().map(|(n, d)| (n.to_string(), d.iter().map(|x| x.to_string()).collect())).collect::<BTreeMap<String, Vec<String>>>();
    assert_eq!(offenders(&fake(&[("merge-queue", &["ureq", "serde"]), ("queue-http", &["ureq"]), ("ureq", &["native-tls"])])), ["merge-queue -> ureq"]);
    assert_eq!(offenders(&fake(&[("merge-queue", &["helper"]), ("helper", &["ureq"])])), ["helper -> ureq"], "a path dependency on a crate that has the client");
    assert!(offenders(&fake(&[("queue-http", &["ureq"]), ("ureq", &["native-tls", "ureq-proto"])])).is_empty());
}

/// Every `.rs` file of the crate in `crate_dir`: all of `src`, `tests`, `benches` and `examples`, whatever
/// the folders inside are called (`target` and `.tmp` are skipped nowhere), and its `build.rs`.
fn crate_files(crate_dir: &std::path::Path) -> Vec<std::path::PathBuf> {
    fn walk(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
        for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            let p = e.path();
            if p.is_dir() {
                walk(&p, out);
            } else if p.extension().is_some_and(|x| x == "rs") {
                out.push(p);
            }
        }
    }
    let mut files = Vec::new();
    for sub in ["src", "tests", "benches", "examples"] {
        walk(&crate_dir.join(sub), &mut files);
    }
    let b = crate_dir.join("build.rs");
    if b.is_file() {
        files.push(b);
    }
    files
}

fn sources() -> Vec<(String, String)> {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let files: Vec<std::path::PathBuf> = [".", "settings", "http"].iter().flat_map(|c| crate_files(&root.join(c))).collect();
    assert!(files.len() > 40, "the scan found {} files: the crates' sources are not where it looks", files.len());
    files.into_iter().map(|p| (p.strip_prefix(root).unwrap().to_string_lossy().replace('\\', "/"), std::fs::read_to_string(&p).unwrap())).collect()
}

/// A token of Rust source: what matters to the tripwire, and nothing else.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Tok {
    Ident(String),
    Punct(char),
    /// A string literal (any kind) with its contents as written.
    Str(String),
    /// A number, a character, a lifetime.
    Other,
}

/// The tokens of a source text with the line each starts on. Comments are dropped and the insides of
/// strings and characters never become tokens of their own; it must never take code for a literal
/// (every literal form is in `the_lexer_never_takes_code_for_a_literal`).
fn lex(src: &str) -> Vec<(Tok, usize)> {
    let c: Vec<char> = src.chars().collect();
    let at = |k: usize| c.get(k).copied().unwrap_or('\0');
    let id_start = |ch: char| ch.is_alphabetic() || ch == '_';
    let id = |ch: char| ch.is_alphanumeric() || ch == '_';
    let (mut out, mut line, mut i) = (Vec::new(), 1usize, 0usize);
    while i < c.len() {
        let ch = c[i];
        if ch == '\n' {
            line += 1;
            i += 1;
        } else if ch.is_whitespace() {
            i += 1;
        } else if ch == '/' && at(i + 1) == '/' {
            while i < c.len() && c[i] != '\n' {
                i += 1;
            }
        } else if ch == '/' && at(i + 1) == '*' {
            let mut depth = 1;
            i += 2;
            while i < c.len() && depth > 0 {
                if at(i) == '/' && at(i + 1) == '*' {
                    depth += 1;
                    i += 2;
                } else if at(i) == '*' && at(i + 1) == '/' {
                    depth -= 1;
                    i += 2;
                } else {
                    line += usize::from(c[i] == '\n');
                    i += 1;
                }
            }
        } else if id_start(ch) {
            // A raw string (`r`, `br`, `cr`, any number of `#`), a byte or C string, a byte character,
            // a raw identifier, or an identifier.
            let p = if matches!(ch, 'b' | 'c') { i + 1 } else { i };
            let hashes = if at(p) == 'r' { (p + 1..c.len()).take_while(|k| c[*k] == '#').count() } else { 0 };
            if at(p) == 'r' && at(p + 1 + hashes) == '"' {
                let start = p + 2 + hashes;
                let close: Vec<char> = std::iter::once('"').chain(std::iter::repeat_n('#', hashes)).collect();
                let end = (start..c.len()).find(|k| c[*k..].starts_with(&close)).unwrap_or(c.len());
                out.push((Tok::Str(c[start..end].iter().collect()), line));
                line += c[start..end].iter().filter(|x| **x == '\n').count();
                i = (end + close.len()).min(c.len());
            } else if p == i + 1 && at(p) == '"' {
                i = string(&c, p, &mut out, &mut line);
            } else if ch == 'b' && at(i + 1) == '\'' {
                i = character(&c, i + 1, &mut out, line);
            } else if ch == 'r' && at(i + 1) == '#' && id_start(at(i + 2)) {
                let end = (i + 2..c.len()).find(|k| !id(c[*k])).unwrap_or(c.len());
                out.push((Tok::Ident(c[i + 2..end].iter().collect()), line));
                i = end;
            } else {
                let end = (i..c.len()).find(|k| !id(c[*k])).unwrap_or(c.len());
                out.push((Tok::Ident(c[i..end].iter().collect()), line));
                i = end;
            }
        } else if ch == '"' {
            i = string(&c, i, &mut out, &mut line);
        } else if ch == '\'' {
            i = character(&c, i, &mut out, line);
        } else if ch.is_ascii_digit() {
            let end = (i..c.len()).find(|k| !id(c[*k])).unwrap_or(c.len());
            out.push((Tok::Other, line));
            i = end;
        } else {
            out.push((Tok::Punct(ch), line));
            i += 1;
        }
    }
    out
}

/// A string literal whose opening quote is at `i`; the index after it.
fn string(c: &[char], i: usize, out: &mut Vec<(Tok, usize)>, line: &mut usize) -> usize {
    let mut k = i + 1;
    while k < c.len() && c[k] != '"' {
        k += if c[k] == '\\' { 2 } else { 1 };
    }
    let k = k.min(c.len());
    out.push((Tok::Str(c[i + 1..k].iter().collect()), *line));
    *line += c[i + 1..k].iter().filter(|x| **x == '\n').count();
    k + 1
}

/// What starts with a quote at `i`: a character (`'a'`, `'"'`, `'\''`, `'\u{41}'`) or a lifetime or label.
fn character(c: &[char], i: usize, out: &mut Vec<(Tok, usize)>, line: usize) -> usize {
    let at = |k: usize| c.get(k).copied().unwrap_or('\0');
    out.push((Tok::Other, line));
    if at(i + 1) == '\\' {
        let mut k = i + 3;
        while k < c.len() && c[k] != '\'' {
            k += 1;
        }
        k + 1
    } else if at(i + 2) == '\'' {
        i + 3
    } else {
        let mut k = i + 1;
        while k < c.len() && (c[k].is_alphanumeric() || c[k] == '_') {
            k += 1;
        }
        k
    }
}

/// The identifiers that are never allowed outside an allowance, written in pieces so that this file does
/// not name what it looks for.
fn forbidden() -> Vec<String> {
    vec!["Comm".to_string() + "and", "prog".to_string(), "Tcp".to_string() + "Stream", "Tcp".to_string() + "Listener", "Udp".to_string() + "Socket", "Unix".to_string() + "Stream", "Unix".to_string() + "Listener", "Unix".to_string() + "Datagram", "un".to_string() + "safe"]
}

/// The index after the `}` that closes the `{` at `open`, counting nested groups.
fn group_end(toks: &[(Tok, usize)], open: usize) -> usize {
    let mut depth = 0usize;
    for (j, (t, _)) in toks.iter().enumerate().skip(open) {
        match t {
            Tok::Punct('{') => depth += 1,
            Tok::Punct('}') => {
                depth -= 1;
                if depth == 0 {
                    return j + 1;
                }
            }
            _ => {}
        }
    }
    toks.len()
}

/// What in a token sequence the tripwire fails on: (line, what). `skip[i]` tokens are inside an allowance.
fn violations(toks: &[(Tok, usize)], skip: &[bool]) -> Vec<(usize, String)> {
    let forbidden = forbidden();
    let ident = |k: usize, s: &str| matches!(toks.get(k), Some((Tok::Ident(x), _)) if x == s);
    let punct = |k: usize, ch: char| matches!(toks.get(k), Some((Tok::Punct(x), _)) if *x == ch);
    let (include, std, os, ext, path) = ("include", "std", "os", "ext".to_string() + "ern", "path");
    let mut found = Vec::new();
    let mut attr_depth = 0usize;
    for (k, (t, line)) in toks.iter().enumerate() {
        if skip.get(k).copied().unwrap_or(false) {
            continue;
        }
        match t {
            Tok::Ident(x) if forbidden.contains(x) => found.push((*line, x.clone())),
            Tok::Ident(x) if x == include && punct(k + 1, '!') => found.push((*line, format!("{include}!"))),
            Tok::Ident(x) if *x == std && punct(k + 1, ':') && punct(k + 2, ':') && (ident(k + 3, os) || punct(k + 3, '{')) => {
                // `std::os`, or `std::{..os..}`.
                let end = if punct(k + 3, '{') { group_end(toks, k + 3) } else { k + 4 };
                if (k + 3..end).any(|j| ident(j, os)) {
                    found.push((*line, format!("{std}::{os}")));
                }
            }
            Tok::Ident(x) if *x == ext && matches!(toks.get(k + 1), Some((Tok::Str(_), _))) => found.push((*line, format!("{ext} with an ABI string"))),
            Tok::Ident(x) if x == path && attr_depth > 0 && punct(k + 1, '=') => found.push((*line, "a path key in an attribute".to_string())),
            Tok::Punct('#') if punct(k + 1, '[') || (punct(k + 1, '!') && punct(k + 2, '[')) => attr_depth = 1,
            _ => {}
        }
        // Brackets after the attribute's opening one.
        if attr_depth > 0 {
            match t {
                Tok::Punct('[') if !matches!(toks.get(k.wrapping_sub(1)), Some((Tok::Punct('#' | '!'), _))) => attr_depth += 1,
                Tok::Punct(']') => attr_depth -= 1,
                _ => {}
            }
        }
    }
    found
}

/// The word for a program, written in pieces so that this file does not name what it looks for.
fn cmd(rest: &str) -> String {
    format!("{}{}", "Comm".to_string() + "and", rest)
}

/// Every line that may start a program or open a socket: (file, the line's text, how many times in
/// the file, what it may do).
fn allowances() -> Vec<(&'static str, String, usize, &'static str)> {
    let sock = |rest: &str| format!("{}{}", "Tcp".to_string(), rest);
    vec![
        ("src/prog.rs", cmd("::new(if program.is_empty() { \"gh\" } else { program }).args([\"auth\", \"token\"])"), 1, "run `gh auth token` (the program is the `--gh` the person named), fixed words"),
        ("src/prog.rs", cmd("::new(\"git\").arg(\"-C\").arg(dir).args(args)"), 1, "run git in a checkout, only what `info::allowed` lets through"),
        ("src/lib.rs", "mod prog;".into(), 1, "the queue's child processes"),
        ("src/gh/http.rs", "crate::prog::gh(program)".into(), 1, "read the token"),
        ("src/gh/http.rs", "crate::prog::fake::always".into(), 2, "(test) canned token replies"),
        ("src/info.rs", "allowed(args)?; let o = crate::prog::git(dir, args)".into(), 1, "check git arguments before the start"),
        ("src/info.rs", "crate::prog::fake::queue".into(), 1, "(test) canned fetch and note replies"),
        ("src/gh/reader_http.rs", format!("use std::net::{};", sock("Listener")), 1, "(test) import the listener of the local server"),
        ("src/gh/reader_http.rs", sock("Listener::bind(\"127.0.0.1:0\")"), 1, "(test) listen on loopback, an address the system picks"),
        ("src/gh/reader_http.rs", format!("s: &mut std::net::{}) -> Option<Hit>", sock("Stream")), 1, "(test) read the request of a connection the local server accepted"),
        ("src/gh/stub.rs", format!("use std::net::{};", sock("Listener")), 1, "(test) import the listener of the stub GitHub"),
        ("src/gh/stub.rs", format!("listener: {}, read_timeout", sock("Listener")), 1, "(test) the stub GitHub accepts on a loopback listener"),
        ("src/gh/stub.rs", sock("Listener::bind(\"127.0.0.1:0\")"), 1, "(test) listen on loopback, an address the system picks"),
        ("src/gh/stub.rs", format!("std::net::{}::connect(stub.url.trim_start_matches(\"http://\"))", sock("Stream")), 3, "(test) a client of the stub GitHub on this machine (it stalls, stays silent, then asks)"),
        ("src/holds.rs", "crate::prog::lock_holder(&d)".into(), 1, "(test) start the lock holder"),
        ("src/prog.rs", cmd("::new(std::env::current_exe().unwrap()).args([\"--exact\", \"holds::tests::the_holder_in_another_process\", \"--nocapture\", \"--test-threads=1\",])"), 1, "(test) run this test binary again as a second process that holds the lock"),
        ("src/metrics.rs", "use std::net::{SocketAddr, ToSocketAddrs, UdpSocket};".to_string(), 1, "import the datagram socket the gauges are sent on"),
        ("src/metrics.rs", "UdpSocket::bind(if to.is_ipv4() { \"0.0.0.0:0\" } else { \"[::]:0\" })".to_string(), 1, "send DogStatsD gauges as datagrams (not HTTP)"),
        ("src/metrics/tests.rs", "rx: &UdpSocket".to_string(), 1, "(test) the receiving end of the gauges on loopback"),
        ("src/metrics/tests.rs", "UdpSocket::bind(\"127.0.0.1:0\")".to_string(), 4, "(test) receive the gauges on loopback, an address the system picks"),
        ("src/notify/command.rs", "crate::prog::shell(command)".into(), 1, "run `notify_command` held to a limit"),
        ("src/prog.rs", "use std::process::{Command, Output};".into(), 1, "the queue's program starts"),
        ("src/prog.rs", "fn shell(command: &str) -> Command".into(), 1, "the shell that runs `notify_command`"),
        ("src/prog.rs", cmd("::new(\"cmd\")"), 1, "the shell of Windows"),
        ("src/prog.rs", cmd("::new(\"sh\")"), 1, "the shell elsewhere"),
        ("src/notify/command.rs", "use std::process::{Child, Command};".to_string(), 2, "put the run in a job object or a process group of its own"),
        ("src/notify/command.rs", "pub fn prepare(c: &mut Command)".to_string(), 2, "put the run in a job object or a process group of its own"),
        ("src/prog.rs", "use std::os::windows::process::CommandExt;".into(), 1, "pass the notification command to cmd verbatim"),
        ("src/notify/command.rs", "use std::os::windows::process::CommandExt;".to_string(), 1, "start the run suspended, in a job object"),
        ("src/notify/command.rs", "use std::os::unix::process::CommandExt;".to_string(), 1, "start the run in a process group of its own"),
        ("src/notify/command.rs", "use std::os::windows::io::AsRawHandle;".to_string(), 1, "the handle of the run, for the job object"),
        ("src/notify/command.rs", "unsafe {".to_string(), 5, "the system calls that end every process of the run (`kill` on the group, the job object)"),
        ("src/notify/tests.rs", format!("std::net::{}", sock("Listener::bind(\"127.0.0.1:0\")")), 2, "(test) the local server that receives `notify_url`"),
        ("tests/standalone.rs", "mod prog {".into(), 1, "(test) integration programs"),
        ("tests/standalone.rs", "fn standalone() -> std::process::Command".into(), 1, "(test) run the program as it is run"),
        ("tests/standalone.rs", "crate::prog::standalone()".into(), 1, "(test) run the standalone program"),
        ("tests/standalone.rs", "crate::prog::git(d,".into(), 3, "(test) prepare the temporary repository and note"),
        ("tests/standalone.rs", cmd("::new(system_tool(\"git\")).arg(\"-C\").arg(dir).args(args)"), 1, "(test) local git fixture"),
        ("tests/standalone.rs", cmd("::new(system_tool(env!(\"CARGO_BIN_EXE_merge-queue\")))"), 1, "(test) run the program as it is run"),
        ("http/src/tests.rs", format!("use std::net::{};", sock("Listener")), 1, "(test) import the listener of the local server"),
        ("http/src/tests.rs", sock("Listener::bind(\"127.0.0.1:0\")"), 2, "(test) listen on loopback, an address the system picks (the two local servers)"),
        ("http/src/tests.rs", format!("fn raw(reply: impl Fn(&mut std::net::{}) + Send", sock("Stream")), 1, "(test) the local server hands the accepted connection to a test's reply"),
        ("tests/workflow.rs", "mod prog {".into(), 1, "(test) programs in the documented workflow"),
        ("tests/workflow.rs", "use std::process::Command;".into(), 1, "(test) prepare the workflow checkout"),
        ("tests/workflow.rs", "crate::prog::jq()".into(), 1, "(test) run the documented gate"),
        ("tests/workflow.rs", "use crate::prog::{bash, sh};".into(), 1, "(test) prepare the workflow repository"),
        ("tests/workflow.rs", "crate::prog::meta_step(&work, &slash(&script), refname, &slash(&out))".into(), 1, "(test) execute the documented workflow"),
        ("tests/workflow.rs", cmd("::new(system_tool(\"jq\")).args([\"-r\", GATE_JQ])"), 1, "(test) run `jq` on the documented snippet's filter, text through a pipe"),
        ("tests/workflow.rs", cmd("::new(system_tool(\"git\")).arg(\"--exec-path\")"), 1, "(test) ask where git is installed"),
        ("tests/workflow.rs", cmd("::new(system_tool(program)).args(args).current_dir(dir)"), 1, "(test) run a program (git) in a temporary repository"),
        ("tests/workflow.rs", cmd("::new(system_tool(&bash())).args([\"-e\", script])"), 1, "(test) run the documented workflow snippet in a temporary directory"),
    ]
}

/// What `sources` has outside the listed allowances, and listed ones that do not appear exactly as
/// often as they say.
fn outside(sources: &[(String, String)], allowances: &[(&'static str, String, usize, &'static str)]) -> Vec<String> {
    let mut found = Vec::new();
    for (rel, text) in sources {
        let toks = lex(text);
        let mut skip = vec![false; toks.len()];
        for (f, needle, count, what) in allowances.iter().filter(|a| a.0 == rel) {
            let n: Vec<Tok> = lex(needle).into_iter().map(|(t, _)| t).collect();
            let places: Vec<usize> = (0..toks.len().saturating_sub(n.len().saturating_sub(1))).filter(|i| !n.is_empty() && toks[*i..*i + n.len()].iter().map(|(t, _)| t).eq(n.iter())).collect();
            if places.len() != *count {
                found.push(format!("{f}: `{needle}` ({what}) is allowed {count} time(s) and appears {}", places.len()));
            }
            for p in places {
                skip[p..p + n.len()].iter_mut().for_each(|s| *s = true);
            }
        }
        for (line, what) in violations(&toks, &skip) {
            found.push(format!("{rel}:{line}: `{what}`"));
        }
    }
    for (f, needle, count, what) in allowances {
        if *count > 0 && !sources.iter().any(|(rel, _)| rel == f) {
            found.push(format!("{f}: `{needle}` ({what}) is listed for a file that was not scanned"));
        }
    }
    found
}

#[test]
fn a_child_process_or_a_socket_is_made_only_where_it_is_listed_each_for_what_it_is_for() {
    let found = outside(&sources(), &allowances());
    assert!(found.is_empty(), "one of the identifiers the tripwire looks for outside the listed allowances (each names what it may do), or a listed sequence that appears another number of times; requests go through `queue-http`: {found:?}");
    let connect = format!("{}{}", "conn", "ect");
    let wire = std::fs::read_to_string(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/gh/reader_http.rs")).unwrap();
    assert!(!lex(&wire).windows(2).any(|w| matches!((&w[0].0, &w[1].0), (Tok::Ident(x), Tok::Punct('(')) if *x == connect)), "the tests' server may listen and accept, never connect");
}

#[test]
fn every_crate_forbids_unsafe_code_at_the_top_of_its_lib_and_the_queue_allows_it_in_one_file() {
    let un = "un".to_string() + "safe";
    for (f, level) in [("src/lib.rs", "deny"), ("settings/src/lib.rs", "forbid"), ("http/src/lib.rs", "forbid")] {
        let t = std::fs::read_to_string(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(f)).unwrap();
        let attr = format!("#![{level}({un}_code)]");
        let first_item = t.lines().find(|l| !l.starts_with("//!") && !l.is_empty()).unwrap();
        assert_eq!(first_item, attr, "{f}: the first line after the crate docs is the attribute that stops what the compiler checks");
    }
    // `deny` can be lifted for a place, `forbid` cannot: the queue crate lifts it in exactly one file
    // (the stopping of a notify command's whole process tree), and the tripwire counts its blocks.
    let allow = format!("allow({un}_code)");
    let files: Vec<String> = sources().into_iter().filter(|(_, text)| text.contains(&allow)).map(|(rel, _)| rel).collect();
    assert_eq!(files, vec!["src/notify/command.rs".to_string()], "the places that lift the denial of unsafe code");
}

#[test]
fn the_lexer_never_takes_code_for_a_literal() {
    let marker = |src: &str| lex(src).iter().any(|(t, _)| matches!(t, Tok::Ident(x) if x == "VISIBLE"));
    let hidden = |src: &str| !lex(src).iter().any(|(t, _)| matches!(t, Tok::Ident(x) if x == "HIDDEN"));
    // Every literal form, then code that must stay visible, and a word inside that must not become code.
    for lit in [
        "\"a\"", "\"a \\\" b\"", "\"\\\\\"", "r\"a\"", "r\"\\\"", "r#\"a \" b\"#", "r##\"a \"# b\"##", "br\"a\"", "br\"\\\"", "br#\"a \" b\"#", "cr#\"a \" b\"#", "cr\"x\"", "b\"x\\\"y\"", "c\"x\"", "b'x'", "b'\\''", "'x'", "'\\''", "'\"'", "'\\\\'", "'\\u{41}'", "'\\n'", "['\\'', '\"']", "&'a str", "'static", "'a: loop", "<'a>", "r#type", "0x1f_u8", "1.5e3",
    ] {
        assert!(marker(&format!("{lit} VISIBLE")), "code after {lit} was taken for part of it");
        assert!(marker(&format!("let x = {lit}; VISIBLE")), "code after `let x = {lit};`");
    }
    for lit in ["\"HIDDEN\"", "r#\"HIDDEN\"#", "br#\"a \" HIDDEN\"#", "cr\"HIDDEN\"", "b\"HIDDEN\"", "// HIDDEN\n", "/* HIDDEN /* HIDDEN */ HIDDEN */", "'\"'; \"HIDDEN\""] {
        assert!(hidden(lit), "{lit}: a comment or a string's inside became code");
    }
    // A raw identifier is the identifier.
    assert!(lex("#[r#path = \"x\"]").iter().any(|(t, _)| matches!(t, Tok::Ident(x) if x == "path")));
}

#[test]
fn the_tripwire_sees_the_ordinary_ways_to_start_a_program_open_a_socket_include_a_file_or_call_out() {
    let one = |f: &str, t: &str| vec![(f.to_string(), t.to_string())];
    let allowed = allowances();
    let c = cmd("::new(\"git\")");
    let un = "un".to_string() + "safe";
    let ext = "ext".to_string() + "ern";
    let inc = "include".to_string();
    let pa = "pa".to_string() + "th";
    let ux = "Unix".to_string();
    let cases = [
        ("src/pass.rs", format!("let _ = std::process::{c};")),
        ("http/src/lib.rs", format!("std::process::{c}.spawn();")),
        ("settings/src/lib.rs", format!("{c}::x")),
        ("tests/x.rs", c.clone()),
        ("build.rs", c.clone()),
        ("src/gh/wire.rs", format!("let _ = std::net::{}Stream::connect(h);", "Tcp")),
        ("src/scopes/tests.rs", format!("{c}.arg(\"push\")")),
        ("tests/workflow.rs", format!("{c}.arg(\"push\")")),
        ("src/pass.rs", "crate::prog::gh(".to_string()),
        // A second program on a listed line, a foreign function, a Unix socket, an included text file.
        ("src/prog.rs", format!("{}; let _ = {};", cmd("::new(\"git\").arg(\"-C\").arg(dir).args(args)"), cmd("::new(\"pwsh\").arg(\"-c\")"))),
        ("src/info.rs", format!("{un} {ext} \"C\" {{ fn system(c: *const i8) -> i32; }}")),
        ("src/info.rs", format!("{ext} \"C\" {{ fn system(c: *const i8) -> i32; }}")),
        ("src/info.rs", format!("let _ = std::os::unix::net::{ux}Stream::connect(\"/tmp/x\");")),
        ("src/info.rs", format!("let _ = {ux}Listener::bind(\"/tmp/x\");")),
        ("src/info.rs", format!("{inc}!(\"zz_bypass.txt\");")),
        ("src/info.rs", format!("#[{pa} = \"elsewhere.rs\"] mod x;")),
        ("tests/x.rs", format!("{un} {{ }}")),
        // The reviewer's ways round: white space, a use, a raw key, a nested attribute.
        ("src/info.rs", format!("{inc}\n!(\"x.txt\");")),
        ("src/info.rs", format!("{inc} !(\"x.txt\");")),
        ("src/info.rs", "std ::\n os::unix::fs::symlink(a, b);".to_string()),
        ("src/info.rs", "use std::os;".to_string()),
        ("src/info.rs", "use std::{fs, os::unix};".to_string()),
        ("src/info.rs", "use std::{io::{self, Read}, os::unix::fs::symlink};".to_string()),
        ("src/info.rs", "use std::{\n    collections::{BTreeMap, BTreeSet},\n    fmt::{self, Display},\n    os::unix::process::CommandExt,\n};".to_string()),
        ("src/info.rs", "use std::{a::{b::{c, d}, e}, f::{g}, os::raw::c_int};".to_string()),
        ("src/info.rs", format!("#[r#{pa} = \"x.rs\"] mod x;")),
        ("src/info.rs", format!("#[cfg_attr(all(), {pa} = \"x.rs\")] mod x;")),
        ("src/info.rs", format!("#[\n  {pa}\n  = \"elsewhere.rs\"]\nmod x;")),
        ("src/info.rs", format!("{ext}\n\"C\" {{ }}")),
        ("src/info.rs", format!("let _ = std::process::\n{c};")),
    ];
    for (f, text) in cases {
        // Against the real list, but only the entry of the file itself, whose count is met by the case.
        let own: Vec<_> = allowed.iter().filter(|a| a.0 == f && text.contains(&a.1)).cloned().collect();
        let found = outside(&one(f, &text), &own);
        assert!(found.iter().any(|l| l.starts_with(&format!("{f}:"))), "{f}: {text}: found {found:?}");
    }
    // What is not a use: the words in comments and strings, a path key outside an attribute, `os` alone.
    for ok in [format!("// {c}"), format!("let m = \"{c} {un} {inc}!\";"), format!("let {pa} = 1; let y = {pa} == 2;"), "let os = 1; std::fs::read(os);".to_string(), "use std::{io::{self, Read}, fs::{File, OpenOptions}};".to_string(), format!("{ext} crate foo;")] {
        assert!(outside(&one("src/info.rs", &ok), &[]).is_empty(), "{ok}");
    }
    // A listed line twice is more than it says; once, it is accepted.
    let gh_start = cmd("::new(if program.is_empty() { \"gh\" } else { program }).args([\"auth\", \"token\"])");
    let twice = format!("{0}\n{0}", gh_start);
    assert!(outside(&one("src/prog.rs", &twice), &[allowed[0].clone()]).iter().any(|l| l.contains("appears 2")));
    assert!(outside(&one("src/prog.rs", &gh_start), &[allowed[0].clone()]).is_empty());
    // And a real tree has all of them where they are said to be.
    assert!(sources().iter().any(|(f, _)| f == "http/src/lib.rs") && sources().iter().any(|(f, _)| f == "settings/src/lib.rs"));
}

#[test]
fn a_folder_called_target_or_tmp_inside_a_source_folder_is_scanned_and_only_a_top_level_one_is_not() {
    let dir = std::env::temp_dir().join(format!("merge-queue-scan-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    for d in ["src/target", "src/.tmp", "src/a/target/deep", "tests/.tmp", "target", ".tmp"] {
        std::fs::create_dir_all(dir.join(d)).unwrap();
        std::fs::write(dir.join(d).join("x.rs"), "fn x() {}").unwrap();
    }
    let seen: BTreeSet<String> = crate_files(&dir).iter().map(|p| p.strip_prefix(&dir).unwrap().to_string_lossy().replace('\\', "/")).collect();
    let _ = std::fs::remove_dir_all(&dir);
    for inside in ["src/target/x.rs", "src/.tmp/x.rs", "src/a/target/deep/x.rs", "tests/.tmp/x.rs"] {
        assert!(seen.contains(inside), "{inside} is scanned: {seen:?}");
    }
    assert!(!seen.contains("target/x.rs") && !seen.contains(".tmp/x.rs"), "a crate's own top-level `target` and `.tmp` are not sources: {seen:?}");
}
