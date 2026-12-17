# Build the single ci-pool.exe that installs everything: the Linux half is built inside a WSL
# distro that has a Rust toolchain, then embedded into the Windows binary. PowerShell 7.4+.
# Afterwards:  <TargetDir>\release\ci-pool.exe setup
#
# -GuestBin FILE embeds an already built Linux binary instead of building one in WSL (the release
# workflow builds it on a Linux runner and hands it to the Windows job; there is no distro there).
param(
    [string]$GuestBin = '',
    [string]$Distro = 'rocky10',
    [string]$User = 'runner',
    [string]$TargetDir = 'D:\tmp\ci-pool-target'
)
$ErrorActionPreference = 'Stop'
Set-Location (Split-Path -Parent $PSScriptRoot)
New-Item -ItemType Directory -Force $TargetDir | Out-Null
$guest = Join-Path $TargetDir 'ci-pool-guest'

if ($GuestBin) {
    if (-not (Test-Path -LiteralPath $GuestBin -PathType Leaf) -or (Get-Item -LiteralPath $GuestBin).Length -lt 100000) { throw "-GuestBin $GuestBin is not a built guest binary" }
    $guest = (Resolve-Path -LiteralPath $GuestBin).Path
} else {
    # The guest may have no Windows drives mounted, so sources go in and the binary comes out on pipes.
    $build = 'set -e; export PATH=$HOME/.cargo/bin:$PATH CARGO_TARGET_DIR=$HOME/ci-pool-target; rm -rf $HOME/ci-pool-src; mkdir -p $HOME/ci-pool-src; tar -xf - -C $HOME/ci-pool-src; cd $HOME/ci-pool-src; cargo build --release --locked >&2; cp $HOME/ci-pool-target/release/ci-pool /tmp/ci-pool-guest; rm -rf $HOME/ci-pool-src'
    tar -cf - Cargo.toml Cargo.lock rust-toolchain.toml build.rs .cargo src deploy merge-queue/Cargo.toml merge-queue/src merge-queue/settings/Cargo.toml merge-queue/settings/src merge-queue/http/Cargo.toml merge-queue/http/Cargo.lock merge-queue/http/src | wsl.exe -d $Distro -u $User --exec bash -c $build
    if ($LASTEXITCODE) { throw "guest build failed ($LASTEXITCODE)" }
    # cmd does the redirect: PowerShell would re-encode the binary stream.
    cmd /c "wsl.exe -d $Distro -u $User --exec cat /tmp/ci-pool-guest > `"$guest`""
    if ($LASTEXITCODE -or (Get-Item $guest).Length -lt 100000) { throw 'could not copy the guest binary out' }
}

$env:CARGO_TARGET_DIR = $TargetDir
$env:CI_POOL_GUEST_BIN = $guest
cargo build --release --locked
if ($LASTEXITCODE) { throw "host build failed ($LASTEXITCODE)" }
"built $TargetDir\release\ci-pool.exe ($([int]((Get-Item "$TargetDir\release\ci-pool.exe").Length / 1KB)) KB, guest $([int]((Get-Item $guest).Length / 1KB)) KB inside)"
