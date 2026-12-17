//! Why a job went red, decided from its log by rules, not by a person reading it.
//!
//! Most failures say what they are in words their tool always uses. Each rule below is one
//! such sentence, what it means, who has to act, and whether running the job again can help.
//! A failure no rule knows is reported as such with its first error line: that line is the
//! candidate for the next rule.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// The machine or the network, not the change. Run it again; nobody is bothered.
    Machine,
    /// Something outside the repository changed or disappeared. Running again will not help.
    Dependency,
    /// The change is wrong. Back to its author (or the fixing agent) with the line.
    Code,
    /// A step of the repository's own workflow said no, in words no rule knows yet.
    Check,
    Unknown,
}

pub struct Rule {
    pub kind: Kind,
    /// Every part must occur in one log line (case-insensitive).
    pub all: &'static [&'static str],
    pub cause: &'static str,
    pub fix: &'static str,
}

const fn r(kind: Kind, all: &'static [&'static str], cause: &'static str, fix: &'static str) -> Rule {
    Rule { kind, all, cause, fix }
}

const CAUSE_FOREIGN_FILES: &str = "files the job before this one left in the slot belong to someone else, so this job cannot change them";
const CAUSE_OTHER_VERSIONS: &str = "installed packages kept in the slot are of other versions than this commit asks for";
const FIX_KEPT: &str = "the pool removes what the slot kept for this repository and runs the failed jobs again once; if it repeats, run `ci-pool doctor`";

/// The failure comes from what a slot kept of an earlier job (installed packages, build
/// state), not from the change: removing what the pool kept for the repository mends it.
pub fn from_kept_state(v: &Verdict) -> bool {
    v.kind == Kind::Machine && (v.cause == CAUSE_FOREIGN_FILES || v.cause == CAUSE_OTHER_VERSIONS)
}

/// Earlier rules win: a job killed for memory also prints compiler noise, never the reverse.
pub const RULES: &[Rule] = &[
    r(Kind::Machine, &["fatal error lnk1318"], "the linker could not write its debug file: the drive was full when this was seen", "free space on the drive Windows jobs build on (`ci-pool clean` lists what the pool keeps there), then run again"),
    r(Kind::Machine, &["no space left on device"], "the disk filled up", "the pool frees space and runs the job again; if it repeats, lower gc.max_used_mb"),
    r(Kind::Machine, &["exit code 137"], "the job was killed for using more memory than its limit", "the pool raises what it has learned for this job and runs it again"),
    r(Kind::Machine, &["signal: 9"], "a process was killed, almost always for memory", "the pool raises what it has learned for this job and runs it again"),
    r(Kind::Machine, &["out of memory"], "a process ran out of memory", "the pool raises what it has learned for this job and runs it again"),
    r(Kind::Machine, &["the runner has received a shutdown signal"], "the runner was stopped under the job", "run again"),
    r(Kind::Machine, &["lost communication with the server"], "the runner lost its connection to GitHub", "run again"),
    r(Kind::Machine, &["runner version", "deprecated"], "GitHub refuses this runner version", "the pool installs the latest runner and runs the job again"),
    r(Kind::Machine, &["unable to locate executable file"], "a tool the job expects is not on the runner", "install it in the distro image, or add a setup step to the workflow"),
    // What the slot kept from an earlier job. These stand above every Dependency rule on
    // purpose: a registry error the job recovered from (a mirror's 404, then the official
    // registry) is printed earlier in the log than the failure that ended it, and rules are
    // taken in this order, not in line order.
    r(Kind::Machine, &["err_pnpm_cmd_shim_chmod"], CAUSE_FOREIGN_FILES, FIX_KEPT),
    r(Kind::Machine, &["expected", ", but found", "@", "/node_modules/"], CAUSE_OTHER_VERSIONS, FIX_KEPT),
    r(Kind::Dependency, &["404", "failed to fetch"], "a locked dependency no longer exists where the lock file points", "update the lock file to a version the index still serves"),
    r(Kind::Dependency, &["err_pnpm_tarball_http_status"], "the registry refused a locked npm package", "check that the registry or mirror still serves the versions in pnpm-lock.yaml"),
    r(Kind::Dependency, &["err_pnpm_fetch_404"], "a locked npm package no longer exists", "update pnpm-lock.yaml"),
    r(Kind::Dependency, &["err_pnpm_outdated_lockfile"], "pnpm-lock.yaml does not match package.json", "run pnpm install locally and commit the lock file"),
    r(Kind::Dependency, &["lock file needs to be updated", "--locked"], "Cargo.lock does not match Cargo.toml", "run cargo update -w locally and commit Cargo.lock"),
    r(Kind::Dependency, &["lockfile", "needs to be updated", "--frozen"], "uv.lock does not match pyproject.toml", "run uv lock locally and commit uv.lock"),
    r(Kind::Dependency, &["npm err!", "eresolve"], "npm cannot resolve the dependency tree", "fix the version ranges in package.json"),
    r(Kind::Check, &["error[e0463]", "can't find crate for `std`"], "the Rust target the build asks for is not installed on the runner", "add a step `rustup target add <target>` to the workflow before the build"),
    r(Kind::Check, &["error[e0463]", "can't find crate for `core`"], "the Rust target the build asks for is not installed on the runner", "add a step `rustup target add <target>` to the workflow before the build"),
    r(Kind::Code, &["error[e"], "the Rust code does not compile", "fix the compile error"),
    r(Kind::Code, &["error ts"], "the TypeScript code does not type-check", "fix the type error"),
    r(Kind::Code, &["test result: failed"], "Rust tests failed", "fix the failing test"),
    r(Kind::Code, &["failed ", "::", " - "], "a Python test failed", "fix the failing test"),
    r(Kind::Code, &["failed", "passed", " in "], "Python tests failed", "fix the failing test"),
    r(Kind::Code, &["assertionerror"], "a test assertion failed", "fix the failing test"),
    r(Kind::Code, &["would reformat"], "the code is not formatted", "run the formatter and commit"),
    r(Kind::Code, &["diff in ", ".rs:"], "the code is not formatted (rustfmt)", "run cargo fmt and commit"),
    r(Kind::Code, &["##[error]", ".spec.", " › "], "an end-to-end test failed", "fix the failing test"),
    r(Kind::Code, &["config.webserver"], "the app under end-to-end test did not start", "start it locally the way the test config does and fix what it prints"),
    r(Kind::Code, &["error:", "clippy"], "clippy found a problem", "fix the lint"),
    r(Kind::Code, &["found", "error", "ruff"], "ruff found a problem", "fix the lint"),
    r(Kind::Machine, &["could not resolve host"], "a name lookup failed", "run again"),
    r(Kind::Machine, &["connection reset by peer"], "a connection dropped", "run again"),
    r(Kind::Machine, &["econnreset"], "a connection dropped", "run again"),
    r(Kind::Machine, &["etimedout"], "a connection timed out", "run again"),
    r(Kind::Machine, &["503 service unavailable"], "a server was briefly unavailable", "run again"),
    r(Kind::Machine, &["502 bad gateway"], "a server was briefly unavailable", "run again"),
];

#[derive(Debug, PartialEq)]
pub struct Verdict {
    pub kind: Kind,
    pub cause: String,
    pub fix: String,
    /// The log line that decided it, without GitHub's timestamp.
    pub line: String,
}

fn clean(line: &str) -> &str {
    // "2026-12-14T08:00:00.0000000Z text"
    let l = line.trim_end();
    match l.split_once(' ') {
        Some((t, rest)) if t.len() >= 20 && t.ends_with('Z') && t.as_bytes()[4] == b'-' => rest,
        _ => l,
    }
}

pub fn classify(log: &str) -> Verdict {
    let lines: Vec<(&str, String)> = log.lines().map(clean).map(|l| (l, l.to_lowercase())).collect();
    for rule in RULES {
        if let Some((l, _)) = lines.iter().find(|(_, low)| rule.all.iter().all(|p| low.contains(p))) {
            return Verdict { kind: rule.kind, cause: rule.cause.into(), fix: rule.fix.into(), line: l.trim().chars().take(240).collect() };
        }
    }
    // A step that ended with its own exit code and no known words: the repository's check said
    // no. The last thing it printed is the best available reason.
    if let Some(end) = lines.iter().position(|(_, low)| low.contains("##[error]process completed with exit code")) {
        let said = lines[..end].iter().rev().map(|(l, _)| l.trim()).find(|l| !l.is_empty() && !l.starts_with("##[") && !l.starts_with("nox >")).unwrap_or("");
        return Verdict { kind: Kind::Check, cause: "a step of the workflow failed with no failure the rules know".into(), fix: "read the line below; if this kind of failure will come back, it becomes a rule".into(), line: said.chars().take(240).collect() };
    }
    let first = lines.iter().find(|(_, low)| low.contains("##[error]") || low.starts_with("error")).map(|(l, _)| l.trim().chars().take(240).collect()).unwrap_or_default();
    Verdict { kind: Kind::Unknown, cause: "no rule knows this failure".into(), fix: "read the line below; if it is a kind of failure that will come back, it becomes a rule".into(), line: first }
}

pub fn who(kind: Kind) -> &'static str {
    match kind {
        Kind::Machine => "the pool (run again, nobody is asked)",
        Kind::Dependency => "the repository's maintainers (running again will not help)",
        Kind::Code => "the author of the change",
        Kind::Check => "the author of the change (the step named above decides)",
        Kind::Unknown => "a person, once",
    }
}

#[cfg(windows)]
pub mod net {
    use super::*;
    use crate::gh::Gh;
    use serde_json::Value;

    fn json(gh: &Gh, path: &str) -> Result<Value, String> {
        serde_json::from_slice(gh.get(path)?.body()).map_err(|e| format!("{path}: {e}"))
    }

    /// `ci-pool why <owner/name> [--runs N]`: the last failed runs of a repository, each failed
    /// job with its reason. Reads only.
    pub fn cmd(config: &str, repo: String, runs: u32) -> i32 {
        let Some(repo) = Some(repo.clone()).filter(|x| x.matches('/').count() == 1) else {
            eprintln!("usage: ci-pool why <owner/name> [--runs N]");
            return 2;
        };
        let run = || -> Result<(), String> {
            let program = crate::config::gh_of(config);
            let gh = Gh::for_program(crate::gh::token(&program)?, &program);
            let cfg = crate::settings::load_cfg(config).ok();
            let explain = cfg.as_ref().map(|c| &c.explain).filter(|e| crate::explain::on(e, &repo));
            let runs = json(&gh, &format!("/repos/{repo}/actions/runs?status=failure&per_page={}", runs))?;
            let mut tally: Vec<(Kind, usize)> = Vec::new();
            for run in runs["workflow_runs"].as_array().map(Vec::as_slice).unwrap_or(&[]) {
                let Some(id) = run["id"].as_u64() else { continue };
                let jobs = json(&gh, &format!("/repos/{repo}/actions/runs/{id}/jobs?per_page=100"))?;
                for j in jobs["jobs"].as_array().map(Vec::as_slice).unwrap_or(&[]).iter().filter(|j| j["conclusion"].as_str() == Some("failure")) {
                    let Some(jid) = j["id"].as_u64() else { continue };
                    let step = j["steps"].as_array().and_then(|s| s.iter().find(|s| s["conclusion"].as_str() == Some("failure"))).and_then(|s| s["name"].as_str()).unwrap_or("?");
                    let mut said = None;
                    let v = if j["runner_name"].as_str().unwrap_or("").is_empty() {
                        Verdict { kind: Kind::Machine, cause: "no runner took the job".into(), fix: "run again once a runner for its label is online".into(), line: String::new() }
                    } else {
                        match gh.get(&format!("/repos/{repo}/actions/jobs/{jid}/logs")) {
                        Ok(g) => {
                            let log = String::from_utf8_lossy(g.body()).into_owned();
                            let v = classify(&log);
                            if let Some(e) = explain.filter(|_| crate::explain::wants(&v)) {
                                said = Some(crate::explain::net::ask(e, &log).map(|s| crate::explain::line(&e.model, &crate::explain::net::look(s))).unwrap_or_else(|err| format!("no sentence from the model: {err}")));
                            }
                            v
                        }
                        Err(e) if e.contains(": 404") => Verdict { kind: Kind::Unknown, cause: "the job left no log: it ended before a runner ran a step, or the log has expired".into(), fix: "open the run page; its annotations say why it never started".into(), line: String::new() },
                        Err(e) => Verdict { kind: Kind::Unknown, cause: format!("the log could not be read ({})", e.chars().take(80).collect::<String>()), fix: String::new(), line: String::new() },
                        }
                    };
                    println!("{} #{} {} / {} / step {step}", run["created_at"].as_str().unwrap_or(""), run["run_number"], run["name"].as_str().unwrap_or(""), j["name"].as_str().unwrap_or(""));
                    println!("  {:?}: {}\n  for: {}\n  fix: {}\n  line: {}", v.kind, v.cause, who(v.kind), v.fix, v.line);
                    if let Some(s) = said {
                        println!("  {s}");
                    }
                    match tally.iter_mut().find(|t| t.0 == v.kind) {
                        Some(t) => t.1 += 1,
                        None => tally.push((v.kind, 1)),
                    }
                }
            }
            println!("{}", tally.iter().map(|(k, n)| format!("{k:?} {n}")).collect::<Vec<_>>().join(", "));
            Ok(())
        };
        match run() {
            Ok(()) => 0,
            Err(e) => {
                eprintln!("why: {e}");
                1
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_kind_is_told_apart_and_the_line_is_kept() {
        let v = classify("2026-12-14T08:00:00.0000000Z   cause: Failed to fetch: https://x/simple/a.whl\n2026-12-14T08:00:01.0000000Z   cause: HTTP status client error (404 Not Found) for url (https://x/a.whl) Failed to fetch\n");
        assert_eq!(v.kind, Kind::Dependency);
        assert!(v.line.starts_with("cause: HTTP status") && !v.line.contains("2026-12-14T"), "{}", v.line);
        assert_eq!(classify("error[E0433]: failed to resolve\n").kind, Kind::Code);
        // A missing target is the workflow's to install, not a compile error of the change.
        let t = classify("error[E0463]: can't find crate for `std`\n  = note: the `wasm32-unknown-unknown` target may not be installed\n");
        assert!(t.kind == Kind::Check && t.cause.contains("target") && t.fix.contains("rustup target add"));
        assert_eq!(classify("==== 2 failed, 310 passed in 41.2s ====\n").kind, Kind::Code);
        assert_eq!(classify("curl: (6) Could not resolve host: github.com\n").kind, Kind::Machine);
        assert_eq!(classify("FAILED tests/unit/test_a.py::test_b - ProcessLookupError: [Errno 3]\n").kind, Kind::Code);
        assert_eq!(classify("Diff in /w/src/a.rs:12:\n##[error]Process completed with exit code 1.\n").kind, Kind::Code);
        let c = classify("STATUS: 2\n\n##[group]Run exit 1\n##[error]Process completed with exit code 3.\n");
        assert_eq!((c.kind, c.line.as_str()), (Kind::Check, "STATUS: 2"));
        let u = classify("##[error]The operation was canceled.\n");
        assert_eq!((u.kind, u.line.as_str()), (Kind::Unknown, "##[error]The operation was canceled."));
    }

    #[test]
    fn what_a_slot_kept_is_named_even_when_an_earlier_error_was_recovered_from() {
        let log = "2026-12-14T08:00:00.0000000Z  ERR_PNPM_TARBALL_HTTP_STATUS  GET https://mirror.example/pkg/-/pkg-1.0.0.tgz: Unexpected HTTP response status: 404\n\
2026-12-14T08:00:01.0000000Z retrying on the official registry\n\
2026-12-14T08:00:09.0000000Z  ERR_PNPM_CMD_SHIM_CHMOD  Failed to chmod \"/ci/w/_work/app/app/packages/market/node_modules/.bin/tool\": Operation not permitted (os error 1)\n\
2026-12-14T08:00:10.0000000Z ##[error]Process completed with exit code 1.\n";
        let v = classify(log);
        assert!(v.kind == Kind::Machine && v.cause.contains("left in the slot") && v.fix.contains("removes what the slot kept"), "{v:?}");
        assert!(v.line.starts_with("ERR_PNPM_CMD_SHIM_CHMOD") && from_kept_state(&v), "{}", v.line);
        // Without the later failure the 404 is what it always was.
        let only404 = classify("ERR_PNPM_TARBALL_HTTP_STATUS  GET https://mirror.example/pkg.tgz: 404\n");
        assert!(only404.kind == Kind::Dependency && !from_kept_state(&only404));

        let log = "ERR_PNPM_TARBALL_HTTP_STATUS  GET https://mirror.example/pkg.tgz: 404\n\
Error: Failed to resolve vite command: Expected @acme/core@1.4.0, but found @acme/core@1.6.0 at /__w/app/app/node_modules/.pnpm/@acme+core@1.6.0/node_modules/@acme/core\n\
Error: config.webServer was not able to start\n";
        let v = classify(log);
        assert!(v.kind == Kind::Machine && v.cause.contains("other versions") && from_kept_state(&v), "{v:?}");
        assert!(v.line.starts_with("Error: Failed to resolve vite command"), "{}", v.line);
        // Another sentence with the same words is not a slot's leftover.
        assert!(!from_kept_state(&classify("error TS2345: Expected 1 argument, but found 2 in src/a.ts\n")));
    }

    #[test]
    fn a_job_killed_for_memory_is_the_machine_even_when_the_compiler_complains() {
        let v = classify("error[E0000]: something\nerror: could not compile (signal: 9, SIGKILL: kill)\n##[error]Process completed with exit code 137.\n");
        assert_eq!(v.kind, Kind::Machine);
    }
}
