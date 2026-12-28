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
# Not here: the scenarios (scripts/desktop/e2e.sh) and packaging.
#Requires -Version 7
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

Invoke-Step 'Desktop client: clippy' @('clippy', '--locked', '-p', 's3player-desktop', '--all-targets', '--features', 'test-driver', '--', '-D', 'warnings')
Invoke-Step 'Desktop client: test' @('test', '--locked', '-p', 's3player-desktop')

Write-Host ''
Write-Host 'all steps passed'
exit 0
