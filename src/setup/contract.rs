//! What an agent leans on, checked: the install skill names only commands, options and step ids
//! that exist, and the JSON of `setup --plan --json` keeps the shape recorded in
//! `deploy/setup-plan-example.json`.
use clap::CommandFactory;

use super::plan;

const SKILL: &str = include_str!("../../skills/ci-pool-install/SKILL.md");
const EXAMPLE: &str = include_str!("../../deploy/setup-plan-example.json");

/// Commands the skill may name before the program has them (written by work that lands beside
/// this one). Once the command exists the line is parsed like any other.
const NOT_YET: [&str; 0] = [];
/// Options of programs other than ci-pool that the skill names.
const OTHERS: [&str; 16] = ["web", "scopes", "scope", "install", "id", "no-distribution", "repo", "pattern", "dir", "json", "jq", "signer-workflow", "source-ref", "source-digest", "accept-source-agreements", "accept-package-agreements"];
/// The program, as every command after step 1 names it (its full path is pasted over the placeholder).
const PROGRAM: &str = "& '<program>' ";

/// Every `ci-pool ...` command of the file: lines of code blocks and inline code spans.
fn commands(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut fenced = false;
    for line in text.lines() {
        if line.trim_start().starts_with("```") {
            fenced = !fenced;
            continue;
        }
        let spans: Vec<String> = if fenced { vec![line.trim().to_string()] } else { line.split('`').skip(1).step_by(2).map(str::to_string).collect() };
        for s in spans {
            if let Some(rest) = s.strip_prefix(PROGRAM) {
                // A comment or a pipe ends the command.
                let cut = rest.split(" #").next().unwrap_or("").split(" | ").next().unwrap_or("");
                out.push(cut.trim().to_string());
            }
        }
    }
    out
}

fn long_options(cmd: &clap::Command, out: &mut Vec<String>) {
    out.extend(cmd.get_arguments().filter_map(|a| a.get_long().map(str::to_string)));
    for s in cmd.get_subcommands() {
        long_options(s, out);
    }
}

#[test]
fn the_skill_names_only_commands_that_parse() {
    let found = commands(SKILL);
    assert!(found.len() >= 6, "{found:?}");
    // Not one command names the program by its bare name: after step 1 it is always its full path.
    for l in SKILL.lines().filter(|l| !l.starts_with("description:")) {
        assert!(!l.trim_start().starts_with("ci-pool ") && !l.contains("`ci-pool "), "a command with the bare name: {l}");
    }
    for c in &found {
        match crate::cli::testing::p(c) {
            Ok(_) => {}
            Err(e) if e.kind() == clap::error::ErrorKind::InvalidSubcommand && NOT_YET.contains(&c.split(' ').next().unwrap_or("")) => {}
            Err(e) => panic!("`ci-pool {c}` in skills/ci-pool-install/SKILL.md does not parse: {e}"),
        }
    }
}

#[test]
fn every_option_the_skill_names_exists() {
    let mut known = Vec::new();
    long_options(&crate::cli::Cli::command(), &mut known);
    let mut named = 0;
    for w in SKILL.split(|c: char| !(c.is_ascii_alphanumeric() || c == '-')).filter(|w| w.starts_with("--") && w[2..].starts_with(|c: char| c.is_ascii_lowercase())) {
        named += 1;
        let name = &w[2..];
        assert!(known.iter().any(|k| k == name) || OTHERS.contains(&name), "the skill names --{name}, which no command has");
    }
    assert!(named >= 8);
}

#[test]
fn every_step_the_skill_names_is_a_step_of_setup() {
    let ids = super::fake::ids();
    let mut named = Vec::new();
    for (i, _) in SKILL.match_indices("id=") {
        let word: String = SKILL[i + 3..].chars().take_while(|c| c.is_ascii_lowercase() || *c == '-').collect();
        if !word.is_empty() {
            named.push(word);
        }
    }
    assert!(named.len() >= 5, "{named:?}");
    for n in &named {
        assert!(ids.contains(&n.as_str()), "the skill names the step `{n}`; the steps are {ids:?}");
    }
}

#[test]
fn the_skill_stands_alone_and_is_short() {
    let skill = SKILL.replace("\r\n", "\n");
    assert!(skill.starts_with("---\nname: ci-pool-install\ndescription: "));
    assert!(SKILL.lines().count() < 110, "{} lines", SKILL.lines().count());
    for other in ["AGENTS.md", "docs/", "README", "](", "tools/"] {
        assert!(!SKILL.contains(other), "the skill points at {other}, which is not there when it is pasted alone");
    }
    // The exit codes it tells an agent are the ones `--plan` gives.
    for code in ["0 nothing blocks", "1 the plan could not be made", "2 blocked but you can fix all of it", "3 at least one fix is the person's", "4 `installed, proof failed`"] {
        assert!(SKILL.contains(code), "{code}");
    }
}

fn example() -> plan::Plan {
    super::fake::first_run_plan()
}

#[test]
fn the_json_of_a_plan_is_the_recorded_one() {
    let got = serde_json::to_value(example()).unwrap();
    if std::env::var("CI_POOL_RECORD").is_ok() {
        crate::util::write_atomic(concat!(env!("CARGO_MANIFEST_DIR"), "/deploy/setup-plan-example.json"), (serde_json::to_string_pretty(&example()).unwrap() + "\n").as_bytes()).unwrap();
    }
    let want: serde_json::Value = serde_json::from_str(EXAMPLE).unwrap();
    assert_eq!(got, want, "the plan's JSON changed: if that is meant, rerun this test with CI_POOL_RECORD=1 and tell the skill");
    // What an agent reads: every step has these keys, and a blocked one says who.
    for s in want["steps"].as_array().unwrap() {
        for k in ["id", "state", "detail", "fix", "who"] {
            assert!(s.get(k).is_some(), "{s}");
        }
    }
    let gh = &want["steps"][0];
    assert_eq!((gh["id"].as_str(), gh["state"].as_str(), gh["who"].as_str()), (Some("gh"), Some("blocked"), Some("person")));
    assert_eq!((want["ready"].as_bool(), want["blocked_by"].as_str()), (Some(false), Some("person")));
    assert_eq!(plan::exit_code(&example()), 3);
}

/// The repository the skill downloads from is named in one place, the `$repo = '...'` line, and
/// every address built from it uses the variable: a person or agent changes that one line.
#[test]
fn the_skill_names_its_repository_in_one_place() {
    let text = SKILL.replace("\r\n", "\n");
    let sets: Vec<&str> = text.lines().filter(|l| l.trim_start().starts_with("$repo = '")).collect();
    assert_eq!(sets.len(), 1, "exactly one line sets $repo: {sets:?}");
    assert_eq!(sets[0].split_once("   #").unwrap().0, "$repo = 'OWNER/ci-pool'");
    let code = text.split("```powershell").nth(1).unwrap();
    assert!(code.trim_start().starts_with("$repo = '"), "the line is the first of the code block");
    // The placeholder is on that line and nowhere else, and no address names an account.
    assert_eq!(text.matches("OWNER").count(), 1, "OWNER appears once, on the $repo line");
    assert!(!text.contains("OWNER/NAME"));
    assert!(text.split("github.com/").skip(1).all(|u| u.starts_with("$repo")), "an address names an account instead of $repo");
    assert!(text.contains("--repo $repo"));
}

/// What the release publishes is the file with the one line filled by `ci-pool skill --repo R`
/// (`setup::skill::fill`, a pure function: no process is started here). The text it is given is this file.
#[test]
fn the_release_asset_is_the_skill_with_only_the_repo_line_filled() {
    assert_eq!(super::skill::SKILL, SKILL);
    let out = super::skill::fill(SKILL, "acme/tool").unwrap();
    let want = SKILL.replace("$repo = 'OWNER/ci-pool'", "$repo = 'acme/tool'");
    assert_eq!(out, want);
    assert!(!out.contains("OWNER") && out.matches("$repo = 'acme/tool'").count() == 1);
    for bad in ["", "acme", "a/b/c", "a b/c", "/x", "x/", "a/b;rm", "-x/y", "./b", "../..", "a/..", "a/b'c"] {
        assert!(super::skill::fill(SKILL, bad).is_err(), "{bad:?} is not a repository name");
    }
    // The command the release workflow runs exists, is hidden, and takes the repository.
    assert!(crate::cli::testing::p("skill --repo acme/tool").is_ok());
    assert!(crate::cli::testing::p("skill").is_err());
}

/// Step 1 of the file is what the release workflow makes, sentence by sentence: the assets it names are the ones the workflow
/// uploads, the file it says is attested is attested, the checksum file is in the form the workflow writes and the program
/// reads, and the attestation it verifies is pinned to the workflow file, the tag and the repository the way
/// `ci-pool update` pins it (`trust::verify_args`).
#[test]
fn step_one_of_the_file_is_what_the_release_workflow_publishes() {
    let text = SKILL.replace("\r\n", "\n");
    let wf = include_str!("../../.github/workflows/release.yml").replace("\r\n", "\n");
    let step = text.split("## 1.").nth(1).unwrap().split("## 2.").next().unwrap();
    // The files uploaded to the release, and what is attested.
    let files = wf.lines().find(|l| l.contains("files=(")).expect("the workflow lists the release files");
    for asset in ["ci-pool.exe", "ci-pool.exe.sha256", "ci-pool.cdx.json"] {
        assert!(files.contains(&format!("out/{asset}")), "{asset} is not a release file");
        assert!(step.contains(asset), "step 1 does not name {asset}");
    }
    assert!(files.contains("out/SKILL.md") && step.contains("this file with its `$repo` line filled in"));
    let attested = wf.split("  publish:").nth(1).unwrap().split("subject-path: |").nth(1).unwrap().split("- name:").next().unwrap();
    for subject in ["out/ci-pool.exe", "out/ci-pool.cdx.json", "out/SKILL.md"] {
        assert!(attested.contains(subject), "the workflow does not attest {subject}");
    }
    assert!(step.contains("attests `ci-pool.exe`, the SBOM and this file"));
    // The checksum file: `<hash>  ci-pool.exe`, the first word of its first line.
    assert!(wf.contains("\"$hash  ci-pool.exe`n\"") && step.contains("in the form `sha256sum` writes") && step.contains("-split '\\s+')[0]"));
    // The release is made by the tag, by this workflow file.
    assert!(wf.contains("tags: ['v*']"));
    assert!(wf.contains("gh release create \"$GITHUB_REF_NAME\""));
    // The attestation check is the one the program makes before it runs a download.
    let args = crate::update::trust::verify_args("R/x", "1.2.3", "commit");
    assert_eq!(args, ["--repo", "R/x", "--signer-workflow", "R/x/.github/workflows/release.yml", "--source-ref", "refs/tags/v1.2.3", "--source-digest", "commit"]);
    assert!(step.contains("--repo $repo --signer-workflow \"$repo/.github/workflows/release.yml\" --source-ref \"refs/tags/$tag\""));
    // And the workflow's own file is where it says.
    assert!(std::path::Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/.github/workflows/release.yml")).is_file());
    // The program the workflow builds carries the command that makes the asset.
    assert!(wf.contains("skill --repo \"$env:GITHUB_REPOSITORY\""));
}

const RELEASE: &str = include_str!("../../.github/workflows/release.yml");
const GUIDE: &str = include_str!("../../AGENTS.md");

#[test]
fn a_moved_tag_fails_publication_and_both_install_recipes() {
    for text in [SKILL, GUIDE] {
        assert!(text.contains("commits/refs/tags/") && text.contains("--source-digest"));
    }
    let publish = RELEASE.split("  publish:").nth(1).unwrap();
    assert!(publish.find("commits/$GITHUB_REF").unwrap() < publish.find("gh release create").unwrap());
    assert!(publish.contains("= \"$GITHUB_SHA\""));
}

#[test]
fn an_untrusted_zip_cannot_supply_the_verifier() {
    assert!(!SKILL.contains("Expand-Archive") && !SKILL.contains("gh.zip"));
    assert!(SKILL.contains("trusted package manager"));
}

#[test]
fn a_guest_download_is_verified_before_execution_and_embedding() {
    let guest = RELEASE.split("  guest:").nth(1).unwrap().split("  check-guest:").next().unwrap();
    assert!(guest.contains("subject-path: ci-pool-guest") && guest.contains("sha256sum ci-pool-guest"));
    for (name, use_at) in [("check-guest", "--version"), ("windows", "-GuestBin")] {
        let job = RELEASE.split(&format!("  {name}:")).nth(1).unwrap().split(use_at).next().unwrap();
        for pin in ["needs.guest.outputs.sha", "attestation verify", "--repo", "--signer-workflow", "--source-ref", "--source-digest"] {
            assert!(job.contains(pin), "{name} missing {pin}");
        }
    }
}

#[test]
fn only_an_upstream_tag_on_tested_default_history_can_publish() {
    assert!(RELEASE.contains("github.event.repository.fork == false"));
    assert!(!RELEASE.contains("workflow_dispatch") && RELEASE.contains("identical | behind"));
    let mut run_indent = None;
    for line in RELEASE.lines().filter(|l| !l.trim().is_empty()) {
        let indent = line.len() - line.trim_start().len();
        if run_indent.is_some_and(|n| indent <= n) { run_indent = None; }
        if line.trim_start_matches([' ', '-']).starts_with("run:") { run_indent = Some(indent); }
        assert!(run_indent.is_none() || !line.contains("${{"), "{line}");
        if let Some((_, action)) = line.split_once("uses: ") {
            let sha = action.split_once('@').unwrap().1.split_whitespace().next().unwrap();
            assert!(sha.len() == 40 && sha.bytes().all(|b| b.is_ascii_hexdigit()));
        }
    }
}

#[test]
fn release_permissions_match_the_operations_of_each_job() {
    assert!(!RELEASE.contains("artifact-metadata:"));
    let check = RELEASE.split("  check-guest:").nth(1).unwrap().split("  windows:").next().unwrap();
    assert!(check.contains("attestations: read") && !check.contains("contents:"));
}

#[test]
fn a_lookup_error_or_placeholder_never_authorizes_a_build() {
    let block = &fences(SKILL)[0];
    assert!(block.find("$repo -eq").unwrap() < block.find("& $gh ").unwrap());
    assert!(block.contains("releases?per_page=1") && block.contains("$count -eq '0'"));
    assert!(GUIDE.find("gh auth login").unwrap() < GUIDE.find("Download `ci-pool.exe`").unwrap());
}

#[test]
fn a_source_build_uses_the_selected_user_and_target_on_any_drive() {
    for text in [&fences(SKILL)[1][..], GUIDE] {
        assert!(text.contains("-User ") && text.contains("-TargetDir $target") && text.contains("Join-Path $target"));
    }
}

#[test]
fn release_requires_completed_ci_and_a_nonempty_attested_skill() {
    for text in [GUIDE, SKILL] {
        assert!(text.contains("completed push") && text.contains("test-windows") && text.contains("tag again"));
    }
    assert!(RELEASE.contains(".status == \"completed\"") && RELEASE.contains(".event == \"push\"") && RELEASE.contains(".name == \"test-windows\""));
    assert!(RELEASE.contains("test -s out/SKILL.md") && !RELEASE.contains("steps.skill.outputs"));
}

#[test]
fn updates_use_the_draining_service_path() {
    assert!(SKILL.split("## Repair and update").nth(1).unwrap().contains("& '<program>' update --wait"));
}

fn fences(text: &str) -> Vec<String> {
    text.replace("\r\n", "\n").split("```powershell\n").skip(1).map(|b| b.split("```").next().unwrap_or("").to_string()).collect()
}

/// What an agent that reads only this file, on a clean machine, needs to be true of it.
#[test]
fn the_install_file_can_be_followed_by_an_agent_on_a_clean_machine() {
    let text = SKILL.replace("\r\n", "\n");
    let blocks = fences(&text);
    // Step 1 is two blocks, each ONE tool call that stops on any error and uses full paths: the release (the `$repo` line is the
    // first of the code, then gh is found, whose line `gh: <gh>` is printed, and the last line is the path of the downloaded
    // program), and the build for a repository with no release, whose last line is the path of the program.
    let (first, build) = (&blocks[0], &blocks[1]);
    assert!(first.contains("$ErrorActionPreference = 'Stop'") && first.contains("[guid]::NewGuid()") && first.contains("New-Item -ItemType Directory") && first.contains("\"gh: $gh\""));
    assert_eq!(first.trim_end().lines().last(), Some("\"$d\\ci-pool.exe\""));
    assert!(first.contains("release view --repo $repo --json tagName") && first.contains("NO RELEASE") && first.contains("Cannot list releases") && first.contains("Do not build"));
    assert!(build.contains("$ErrorActionPreference = 'Stop'") && build.contains("Set-Location '<checkout>'") && build.contains("pwsh deploy/build.ps1") && build.contains("$LASTEXITCODE"));
    assert_eq!(build.trim_end().lines().last(), Some("$p"));
    assert!(build.contains("$p = Join-Path $target 'release\\ci-pool.exe'\n") && build.contains("-TargetDir $target"));
    assert!(text.contains("No release.") && text.contains("Build only when there is no release"));
    // The verification cannot be skipped, and failing it stops: the program is never run.
    assert!(!text.contains("no-attestation") && !text.contains("--skip") && !text.contains("-SkipAttestation"));
    assert!(first.contains("--pattern ci-pool.exe") && first.contains("Get-FileHash") && first.contains("checksum mismatch") && first.contains("throw 'the attestation did not verify"));
    // Nothing later uses what an earlier tool call set.
    for b in &blocks[2..] {
        if !b.contains("$g = ") {
            assert!(!b.contains("$d") && !b.contains("$gh") && !b.contains("$p =") && !b.contains("$repo"), "a block uses a variable of another call: {b}");
        }
    }
    assert!(!text.contains("$env:PATH"));
    // What only a person can do is listed once, before the first command.
    let person = text.find("## What only a person can do").unwrap();
    assert!(person < text.find("```powershell").unwrap());
    for item in ["auth login --web", "elevation prompt", "Restart the machine"] {
        assert_eq!(text.matches(item).count() >= 1, true, "{item}");
        assert!(text.find(item).unwrap() > person && text.find(item).unwrap() < text.find("## 1.").unwrap(), "{item} is not in the list at the top");
    }
    assert!(text.contains("`whoami`"));
    // A missing gh requires a trusted installer.
    assert!(text.contains("winget install --id GitHub.cli -e --accept-source-agreements --accept-package-agreements --scope user"));
    // Every native command of the first block is followed by a check of its exit code with its own message.
    let lines: Vec<&str> = first.lines().collect();
    for (i, l) in lines.iter().enumerate().filter(|(_, l)| l.contains("& $gh ")) {
        let next = lines.get(i + 1).copied().unwrap_or("");
        assert!(l.contains("$LASTEXITCODE") || (next.contains("$LASTEXITCODE") && next.contains("throw")), "no exit-code check after: {l}");
    }
    // gh that is not on PATH is passed on: the plan and the install both get it, and the sign-in names the full path.
    assert!(text.contains("setup --plan --json --gh '<gh>'") && text.contains("setup --gh '<gh>'") && text.contains("auth login --web --scopes 'repo,workflow'"));
    assert!(text.contains("& '<gh>' auth login"));
    // The program it installed is the last line of setup, and later commands use it.
    assert!(text.contains("`program: '<path>'`") && text.contains("setup.exit") && text.contains("45 minutes"));
    assert!(text.contains("stop until the person provides GitHub CLI") && !text.contains("Invoke-WebRequest") && !text.contains("Invoke-RestMethod"));
    assert!(first.contains("release download"), "the program comes from the release");
    // No native command has its error output redirected: under `Stop`, Windows PowerShell 5.1 stops at the
    // first redirected error line, before the exit code is read. The exit code alone is judged.
    assert!(!text.contains("2>"), "a redirect of error output in the file");
    // The background form: one -ArgumentList string with the path in quotes (a folder with a space), and an end
    // when the log does not appear.
    let bg = blocks.iter().find(|b| b.contains("Start-Process")).expect("a background block");
    for l in bg.lines().filter(|l| l.contains("-ArgumentList")) {
        assert!(l.contains("-ArgumentList (") && l.contains("-File \"{0}\\run-setup.ps1\"") && l.contains("-f $here") && !l.contains("','"), "an unquoted or list ArgumentList: {l}");
    }
    // A second run must not read the first one's exit code: the files are removed before the start.
    let rm = bg.find("Remove-Item").expect("the old files are removed");
    assert!(rm < bg.find("Start-Process").unwrap() && ["setup.log", "setup.exit", "run-setup.ps1"].iter().all(|f| bg[rm..].lines().next().unwrap().contains(f)));
    // Step 3 shows ONE form of the command: the background one.
    let step3 = text.split("## 3. Install").nth(1).unwrap().split("## 4.").next().unwrap();
    assert_eq!(step3.matches("```powershell").count(), 1, "one form of the command in step 3");
    assert!(bg.contains("Start-Sleep -Seconds 30") && bg.contains("did not start") && bg.contains("Test-Path \"$here\\setup.log\""));
    // Which paths are quoted inside the script it writes: the program and the log and exit files.
    assert!(bg.contains("'$q\\setup.log'") && bg.contains("'$q\\setup.exit'"));
    assert!(text.contains("winget install --id GitHub.cli -e") && text.contains("trusted package manager"));
    assert!(!text.contains("_checksums.txt") && !text.contains("gh.zip") && !text.contains("Expand-Archive"));
}


/// How `setup` ends, as the file and `AGENTS.md` say it: their sentences are bound to `closing_lines` through
/// the forms of the two lines, and to the order (`blocked:` before `program:`).
#[test]
fn the_endings_in_the_files_are_the_ones_closing_lines_gives() {
    use crate::setup::plan::{Fix, State};
    use crate::setup::steps::Line;
    let text = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/skills/ci-pool-install/SKILL.md")).unwrap().replace("\r\n", "\n");
    let sentence = text.split("How the output of `setup` ends").nth(1).expect("the sentence about the end").split("The folder of the temporary copy").next().unwrap();
    for must in ["`program: '<path>'` means one thing", "exactly one line `blocked: <step>: <why>` before it", "`blocked: doctor: N problem(s)", "the `blocked:` line is the last one", "you keep using the program you started from", "`blocked: config: ...`", "run `setup` again with the same program you ran it with"] {
        assert!(sentence.contains(must), "the file does not say {must:?}: {sentence}");
    }
    // Every exit code step 4 names has its ending.
    for must in ["0 (`READY` or `installed, not proven`) ends with the `program:` line", "1 always has a `blocked: <step>: ...` line", "2 is wrong arguments: read the usage line", "4 has `blocked: proof: ...` and then the `program:` line", "any other code: report the output to the person and change nothing more"] {
        assert!(text.contains(must), "step 4 does not say {must:?}");
    }
    let agents = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/AGENTS.md")).unwrap().replace("\r\n", "\n");
    for must in ["`program: '<path>'` as the last line means the program that ran setup is installed there", "exactly one line `blocked: <step>: <why>` before it", "exit 1 always has a `blocked:` line", "the `blocked:` line is the last and the agent keeps the program it started from"] {
        assert!(agents.contains(must), "AGENTS.md does not say {must:?}");
    }
    let line = |id, state| Line { id, state, applied: false, failed: false };
    let proof = vec![line("binary", State::Done("ok".into())), line("proof", State::Blocked("the job failed".into(), Fix::by_hand("x")))];
    let program = Some("program: '//host/p/ci-pool.exe'".to_string());
    // Installed and blocked: blocked first, program LAST. Not installed: blocked last, no program. Doctor: its own blocked line.
    assert_eq!(crate::setup::closing_lines(&proof, program.clone(), 0), vec!["blocked: proof: the job failed".to_string(), program.clone().unwrap()]);
    assert_eq!(crate::setup::closing_lines(&proof[1..], program.clone(), 0), vec!["blocked: proof: the job failed".to_string()]);
    assert_eq!(crate::setup::closing_lines(&proof[..1], program.clone(), 0), vec![program.clone().unwrap()]);
    assert!(crate::setup::closing_lines(&proof[..1], program, 1)[0].starts_with("blocked: doctor: 1 problem(s)"));
}
