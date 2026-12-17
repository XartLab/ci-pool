---
name: ci-pool-install
description: Install, repair or update a ci-pool runner pool on this Windows machine (self-hosted GitHub Actions runners in WSL, plus a merge queue). Use when asked to install, set up, check, repair or update ci-pool.
---
# ci-pool: install, repair, update

Run this in PowerShell on the Windows machine that will host the pool, signed in as the account that will own it. Do not write the config by hand: `setup` writes it. A step id is written `id=...` and is a step of `setup`. The line `$repo = ...` in step 1 is the only place that names the repository (the release this file came from fills it in; in the tree it is a placeholder). Every step of `setup` is safe to repeat: after a restart, a kill or a failure, start again from the top. Each command is a separate tool call with a shell of its own: nothing is kept from one to the next, so every path below is a full path, written out.

## What only a person can do (ask for all of it in one message, at the start)
1. Sign in to GitHub, after gh exists (step 1 prints its full path `<gh>`): `& '<gh>' auth login --web --scopes 'repo,workflow'` (it opens their browser).
2. Approve the elevation prompt (UAC) when a step needs an elevated PowerShell: `id=service` (registering the task), `wsl --install --no-distribution`. The elevated prompt must be the same account that will own the pool: run `whoami` in it and in your own shell and compare; they must be equal. `setup --plan` says up front whether your shell is elevated and, if not, the one line to run elevated.
3. Restart the machine after WSL has been enabled; then start again from the top.
4. If a source build lacks Rust or a suitable WSL account, ask the person to provide them or publish a release. Only the upstream repository publishes. Push a tag `vX.Y.Z` matching Cargo.toml on the default branch's history after a completed push run of `ci.yml` passed both `test` and `test-windows` on that commit. If tagged too soon, wait for CI and tag again.
Everything else you do yourself.

## 1. Get the program: the release, checked; the build when there is no release

The release of this repository publishes `ci-pool.exe` (the Linux half embedded), `ci-pool.exe.sha256` (the SHA-256 of `ci-pool.exe`, in the form `sha256sum` writes), `ci-pool.cdx.json` (the SBOM) and this file with its `$repo` line filled in, and attests `ci-pool.exe`, the SBOM and this file with the build provenance of its release workflow. This block finds gh, checks it is signed in, downloads `ci-pool.exe` and its checksum from the latest release, and verifies both the checksum and the attestation (one block, one tool call):
In a checkout replace the placeholder with the trusted repository's owner and name before running the block. Stop if you do not know them.

```powershell
$repo = 'OWNER/ci-pool'   # the only place that names the repository
$ErrorActionPreference = 'Stop'; $ProgressPreference = 'SilentlyContinue'
if ($repo -eq 'owner/ci-pool') { throw 'Set the repository from the trusted checkout first' }
$gh = @((Get-Command gh -ErrorAction SilentlyContinue).Source, "$env:LOCALAPPDATA\Programs\GitHub CLI\gh.exe", "$env:ProgramFiles\GitHub CLI\gh.exe") | Where-Object { $_ -and (Test-Path $_) } | Select-Object -First 1
if (-not $gh) { throw 'gh is not installed: do "If gh is missing" below, put its full path on the $gh line, run this block again' }
"gh: $gh"
& $gh auth status; if ($LASTEXITCODE -ne 0) { throw "gh has no login: the person signs in with: & '$gh' auth login --web --scopes 'repo,workflow'" }
$d = Join-Path $env:TEMP ('ci-pool-' + [guid]::NewGuid().ToString('N')); New-Item -ItemType Directory -Path $d | Out-Null
$count = & $gh api "repos/$repo/releases?per_page=1" --jq length; if ($LASTEXITCODE -or "$count" -notin '0','1') { throw 'Cannot list releases. Check access and the network, then retry. Do not build.' }
if ($count -eq '0') { throw 'NO RELEASE. Use the trusted checkout as described below.' }
$view = & $gh release view --repo $repo --json tagName --jq .tagName; if ($LASTEXITCODE) { throw 'Cannot read the latest stable release. Stop and check access, CI and release status.' }
$tag = "$view".Trim()
if ($tag -cnotmatch '^v(0|[1-9]\d*)\.(0|[1-9]\d*)\.(0|[1-9]\d*)(\+[0-9A-Za-z-]+(\.[0-9A-Za-z-]+)*)?$') { throw 'Invalid stable tag' }
& $gh release download $tag --repo $repo --pattern ci-pool.exe --pattern ci-pool.exe.sha256 --dir $d; if ($LASTEXITCODE -ne 0) { throw "gh release download failed for $tag (exit $LASTEXITCODE): see its message above" }
$want = ((Get-Content "$d\ci-pool.exe.sha256" | Where-Object { $_.Trim() } | Select-Object -First 1).Trim() -split '\s+')[0]
if ((Get-FileHash "$d\ci-pool.exe").Hash -ne $want) { throw 'checksum mismatch: do not run it' }
$commit = & $gh api "repos/$repo/commits/refs/tags/$tag" --jq .sha; if ($LASTEXITCODE -or "$commit" -notmatch '^[0-9a-f]{40}$') { throw 'Cannot resolve the release tag' }
& $gh attestation verify "$d\ci-pool.exe" --repo $repo --signer-workflow "$repo/.github/workflows/release.yml" --source-ref "refs/tags/$tag" --source-digest $commit; if ($LASTEXITCODE -ne 0) { throw 'the attestation did not verify. Do not run this file.' }
"$d\ci-pool.exe"
```

Keep `gh: <gh>` and the final path `<program>` for subsequent commands. Stop on any failed download or verification. **No release.** Build only when there is no release and the authenticated list succeeded with zero entries (`NO RELEASE`). Use the trusted checkout, PowerShell 7.4+, Rust on Windows and a WSL distro with Rust. Substitute its distribution and Linux user below. A failed lookup or missing stable release does not authorize a build.

```powershell
$ErrorActionPreference = 'Stop'; Set-Location '<checkout>'
$target = Join-Path $env:LOCALAPPDATA 'ci-pool-target'
pwsh deploy/build.ps1 -Distro '<distro>' -User '<user>' -TargetDir $target
if ($LASTEXITCODE -ne 0) { throw "the build failed (exit $LASTEXITCODE, its messages are above): fix what it says; do not take a program from anywhere else" }
$p = Join-Path $target 'release\ci-pool.exe'
if (-not (Test-Path $p)) { throw "the build left no program at $p" }
$p
```

If gh is missing, ask the person to approve `winget install --id GitHub.cli -e --accept-source-agreements --accept-package-agreements --scope user`. If winget fails or is missing, stop until the person provides GitHub CLI from a trusted package manager. Use the installed full path on the `$gh` line and repeat step 1.

## 2. Ask what this machine lacks (changes nothing)

```powershell
& '<program>' setup --plan --json --gh '<gh>'
```

Exit code: 0 nothing blocks, 1 the plan could not be made (the JSON is `{"error", "fix", "who", "note"}`: read it, usually name the install with `--config`), 2 blocked but you can fix all of it, 3 at least one fix is the person's. The JSON has `choices` (what setup picks by itself and why: home folder, distro name, image folder, owner, and `elevated`: whether this shell is elevated and, when it is not, the one step that needs it with its exact line; `ignored` lists options that do not apply) and `steps`: each `{id, state, detail, fix, who, note}`, `state` one of `done`, `todo`, `blocked`, `skipped`. `fix` is one PowerShell line you can run as it stands (it names the program by its full path), or empty when there is no command; `note` is what goes with it. Override a choice with an option: `--home DIR`, `--distro NAME`, `--distro-dir DIR`, `--rootfs FILE` (an offline root filesystem), `--config FILE`, `--no-verify`.

For each step with `state` `blocked`:
- `who` is `agent`: run its `fix` yourself, for example `id=space` short of room on a drive.
- `id=owners` is a choice of whose repositories the pool serves: when the plan shows it as a choice, ask the person once (name the accounts the plan lists) before you write it.
- `who` is `person`: you cannot. Collect all of them and send the person ONE message: what each `detail` says, the `fix` and the `note`. Examples: `id=wsl`, `id=service` (an elevated PowerShell), `id=installer` (another account installed this pool, or whose it is cannot be read: setup signed in as that account, or the one elevated command it names), an organization that wants single sign-on (the fix opens the page that authorizes the token). Then wait.

**Before step 3, on a first install:** `choices` has the owner setup picked by itself (the login). Ask the person one question, "the pool will serve <login>: also an organization?"; when the answer is an organization, add it after step 3 with `& '<program>' add ORG`.

Run this step again until the exit code is 0, or the only blocked step left is `id=service` for want of an elevation (then go on: step 3 does everything else, and the person runs the one line `choices` named from an elevated prompt). If two rounds change nothing, stop and report the `detail` lines.

## 3. Install

A first run downloads a Rocky Linux WSL image (about 150 MB, checked against a pinned SHA-256) when the machine has no distro, and takes 10 to 30 minutes: start it so a tool time limit does not end it. Write a small script beside the program, start it hidden, and read its files (folder `<here>` is the folder of `<program>`):

```powershell
$prog = '<program>'; $here = Split-Path $prog
$q = $here -replace "'","''"
Remove-Item "$here\setup.log","$here\setup.exit","$here\run-setup.ps1" -ErrorAction SilentlyContinue
Set-Content "$here\run-setup.ps1" "& '$($prog -replace "'","''")' setup --gh '<gh>' *> '$q\setup.log'; Set-Content '$q\setup.exit' `$LASTEXITCODE"
Start-Process powershell.exe -WindowStyle Hidden -ArgumentList ('-NoProfile -ExecutionPolicy Bypass -File "{0}\run-setup.ps1"' -f $here)
Start-Sleep -Seconds 30
if (-not (Test-Path "$here\setup.log")) { throw 'the background run did not start: no setup.log after 30 seconds' }
```

If the block says the background run did not start, do not wait: tell the person. Otherwise read `Get-Content '<here>\setup.log' -Tail 30` now and then. It has ended when `<here>\setup.exit` exists: that file holds the exit code. Give up waiting after 45 minutes and tell the person where the log is. A run that is killed is repeated safely: an image import that did not finish is cleaned and redone, and the downloaded image is kept until the import worked. It prints one line per step: `PASS`, `SKIP` (with why) or `FAIL ... | how to fix`. On `FAIL`, apply that fix and run `setup` again. Stop when the exit code is 0, or the only `FAIL` left is `service` with an elevated line for the person to run.

How the output of `setup` ends: `program: '<path>'` means one thing: the program you ran setup with is installed at that path (already quoted); when it is the last line, use that path as `<program>` from now on, for every command. A step that did not pass puts exactly one line `blocked: <step>: <why>` before it (`doctor` finding problems is `blocked: doctor: N problem(s), the FAIL lines above say which`). When the program you ran is not installed (an earlier step blocked; an older install may be in place) the `blocked:` line is the last one, and you keep using the program you started from: it finds the installed pool's config for the commands that only read. `blocked: config: ...` means setup could not read the install at all. After a `blocked:` line apply its fix and run `setup` again with the same program you ran it with. A run that passed everything and has no installed program prints no such line. The build folder is no longer the program once a `program:` line names another, and the repair and update commands below use that path too.

## 4. The proof, and the report

On a first install the last step, `id=proof`, runs a stand-in job through the distro slot (and the Windows slot when its runner package is there); a repair of a pool that already runs skips it unless you add `--prove`. The exit code says how it ended: 0 `READY:` (proven) or `installed, not proven` (the proof was skipped: see its `SKIP` line), 1 problems (a `FAIL` line), 4 `installed, proof failed`: everything else passed and the service is registered and running; only the stand-in job failed. Every exit code has an ending: 0 (`READY` or `installed, not proven`) ends with the `program:` line; 1 always has a `blocked: <step>: ...` line (and the `program:` line after it when this program is installed); 2 is wrong arguments: read the usage line; 4 has `blocked: proof: ...` and then the `program:` line; any other code: report the output to the person and change nothing more. For 4, run `& '<program>' doctor` with the program the last line names, fix what it says, then `& '<program>' setup --prove`, and tell the person it is installed but not yet proven.

Report to the person: the `READY:` line, the `choices` setup made, and the one line a repository writes to join: `runs-on: cp` (`cp-docker` for jobs that start containers, `cp-win` for jobs that need Windows itself). `& '<program>' discover` lists the repositories the pool serves; `& '<program>' add REPO --dry-run`, with REPO a name `discover` printed, shows the pull request that moves its existing self-hosted jobs.

## Repair and update

`& '<program>' doctor` checks the whole chain. Run `setup` again for repairs. MCP tools `doctor` and `setup_plan` give the checks as data. For a release update use `& '<program>' update --wait`. The service lets running jobs finish and judges the new version. If the wait expires, check `doctor` and follow the trial with the same command.
