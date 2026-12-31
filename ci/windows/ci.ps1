# The desktop client's lint and tests on Windows, with the flags of ci.yml's
# `desktop` job. When this file and that workflow disagree, the workflow is
# right and this is stale.
#
# It runs on whatever Windows machine it is invoked on and installs nothing.
# For the CI VM, from this working tree and with the cargo target dir kept in
# restic:
#
#   pwsh ci/windows/remote.ps1
#
# The VM shares its physical machine with the Linux box that drives it: never
# run this while a Linux build or test runs there.
#
# `remote.ps1 ci -Package` adds what release.yml's `build-desktop-client-windows`
# job does: the release installer, left in tmp\release. It needs cargo-packager,
# which downloads the WiX toolset itself.
#
# Not here: the scenarios (scripts/desktop/e2e.sh).
#Requires -Version 7
[CmdletBinding()]
param([switch] $Package)
$ErrorActionPreference = 'Stop'

# Invoked over ssh the working directory is the login user's home.
Set-Location (Resolve-Path (Join-Path $PSScriptRoot '..\..')).Path

# The VM has 4 CPUs but 2 GB of memory, which a job for each CPU runs out of.
if (-not $env:CARGO_BUILD_JOBS) { $env:CARGO_BUILD_JOBS = '2' }

# A non-zero exit of a native command is not an error to PowerShell.
function Invoke-Step([string] $Name, [string[]] $Arguments) {
    Write-Host ''
    Write-Host "== $Name =="
    Write-Host "   cargo $($Arguments -join ' ')"
    & cargo @Arguments
    if ($LASTEXITCODE -ne 0) {
        Write-Host ''
        Write-Host "FAILED: $Name (exit $LASTEXITCODE)"
        exit $LASTEXITCODE
    }
}

Write-Host '== toolchain =='
& rustc --version
& cargo --version
& cargo clippy --version
if ($env:CARGO_TARGET_DIR) { Write-Host "   CARGO_TARGET_DIR=$env:CARGO_TARGET_DIR" }

Invoke-Step 'Desktop client: clippy' @('clippy', '--locked', '-p', 'ownplayer-desktop*', '--all-targets', '--features', 'test-driver', '--', '-D', 'warnings')
Invoke-Step 'Desktop client: test' @('test', '--locked', '-p', 'ownplayer-desktop*')

if ($Package) {
    $triple = 'x86_64-pc-windows-msvc'
    # The oldest Visual C++ runtime that will do (windows/vc-runtime.wxs): that of
    # the toolset which links the app.
    $vs = & "${env:ProgramFiles(x86)}\Microsoft Visual Studio\Installer\vswhere.exe" -latest -products * -property installationPath
    $vc = [version](Get-Content "$vs\VC\Auxiliary\Build\Microsoft.VCRedistVersion.default.txt" -Raw).Trim()
    $env:CARGO_PACKAGER_VC_VERSION = "$($vc.Major).$($vc.Minor)"
    Invoke-Step 'Desktop client: release build' @('build', '--release', '--locked', '-p', 'ownplayer-desktop', '--target', $triple)
    # WiX needs a numeric product version. Only the packager's metadata gets it, in
    # this copy of the tree, so the app keeps its full release version.
    $version = [regex]::Match((Get-Content Cargo.toml -Raw), '(?m)^version = "([^"]+)"').Groups[1].Value
    $manifest = 'crates/ownplayer-desktop/Cargo.toml'
    $section = '[package.metadata.packager]'
    (Get-Content $manifest -Raw).Replace($section, "$section`nversion = '$(($version -split '[-+]', 2)[0])'") |
        Set-Content $manifest -NoNewline
    Invoke-Step 'Desktop client: installer' @('packager', '--release', '-p', 'ownplayer-desktop', '--formats', 'wix', '--target', $triple)
    $targetDir = if ($env:CARGO_TARGET_DIR) { $env:CARGO_TARGET_DIR } else { 'target' }
    New-Item -ItemType Directory -Force tmp\release | Out-Null
    Copy-Item "$targetDir\$triple\release\*.msi" tmp\release\ownplayer-desktop-client-windows-amd64.msi
}

Write-Host ''
Write-Host 'all steps passed'
exit 0
