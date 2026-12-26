# What this repo builds for Windows: the P2P client core (crates/s3player-p2p)
# as the DLL the Windows app (..\s3player-windows) loads. The server itself is
# not built for Windows.
#
# This runs natively on whatever Windows machine it is invoked on: the CI VM
# (see ci\windows\remote.ps1, which hands it a CARGO_TARGET_DIR restored from
# devtools' restic build cache) or a dev box. It installs nothing beyond what
# build-windows.ps1 does (a missing rustup target). The DLL is left in
# dist\windows, where the app's S3PLAYER_LOCAL_DLL=1 build reads it.
#
# A non-zero exit from a native command is not an error to PowerShell on its
# own, whatever $ErrorActionPreference says, so every step checks
# $LASTEXITCODE by hand.
$ErrorActionPreference = 'Stop'

# Invoked over ssh the working directory is the login user's home, not the
# checkout, so anchor to the repo root this script sits in.
Set-Location (Resolve-Path (Join-Path $PSScriptRoot '..\..')).Path

function Invoke-Step([string] $Name, [scriptblock] $Body) {
    Write-Host ''
    Write-Host "== $Name =="
    $clock = [Diagnostics.Stopwatch]::StartNew()
    $global:LASTEXITCODE = 0
    try { & $Body } catch { Write-Host $_.Exception.Message; $global:LASTEXITCODE = 1 }
    Write-Host ("   {0} took {1:n0}s" -f $Name, $clock.Elapsed.TotalSeconds)
    if ($LASTEXITCODE -ne 0) {
        Write-Host ''
        Write-Host "FAILED: $Name (exit $LASTEXITCODE)"
        exit $LASTEXITCODE
    }
}

Write-Host '== toolchain =='
& cmd /c ver
& rustc --version
& cargo --version
if ($env:CARGO_TARGET_DIR) { Write-Host "   CARGO_TARGET_DIR=$env:CARGO_TARGET_DIR" }

Invoke-Step 'Clippy (P2P core)' { & cargo clippy -p s3player-p2p --all-targets --locked -- -D warnings }
Invoke-Step 'Test (P2P core)' { & cargo test -p s3player-p2p --locked }
Invoke-Step 'Build s3player_p2p.dll (release)' { & .\build-windows.ps1 -Profile release }

Write-Host ''
Write-Host 'all steps passed'
exit 0
