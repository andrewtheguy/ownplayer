<#
.SYNOPSIS
  Build the P2P client core (crates/s3player-p2p) for the Windows app, as a DLL.

.DESCRIPTION
  The Windows counterpart of build-apple.sh: builds the crate as a cdylib and
  stages it as dist\windows\s3player_p2p.dll. Its C interface is the one in
  crates/s3player-p2p/src/ffi.rs.

  The sibling app (..\s3player-windows) calls it through P/Invoke: by default
  the copy a release of this repo publishes (s3player-p2p-windows.dll.zip),
  or this local build when S3PLAYER_LOCAL_DLL=1.

  The crate type is given here and not in the crate's Cargo.toml, so that no
  other build of the crate makes a dynamic library it has no use for.

  The DLL carries the C runtime (crt-static, set for Windows in
  .cargo\config.toml), so the app needs no Visual C++ redistributable beside
  it. A RUSTFLAGS in the environment replaces that setting: the build ends
  with a check, and fails on a DLL that still asks for the runtime.

.PARAMETER Profile
  'release' (default) or 'debug'.

.PARAMETER Target
  Rust target triple. Default x86_64-pc-windows-msvc.

.EXAMPLE
  ./build-windows.ps1
  ./build-windows.ps1 -Profile debug
#>
[CmdletBinding()]
param(
    [ValidateSet('release', 'debug')]
    [string]$Profile = 'release',
    [string]$Target = 'x86_64-pc-windows-msvc'
)

$ErrorActionPreference = 'Stop'
$ScriptDir = Split-Path -Parent $MyInvocation.MyCommand.Path
Set-Location $ScriptDir

$installed = rustup target list --installed
if ($installed -notcontains $Target) {
    Write-Host "Installing Rust target $Target ..."
    rustup target add $Target
}

$cargoFlags = @('-p', 's3player-p2p', '--lib', '--locked', '--crate-type', 'cdylib', '--target', $Target)
if ($Profile -eq 'release') {
    $cargoFlags += '--release'
    $outSubdir = 'release'
} else {
    $outSubdir = 'debug'
}

Write-Host "Building s3player_p2p.dll [$Profile] for $Target ..."
& cargo rustc @cargoFlags
if ($LASTEXITCODE -ne 0) { throw "cargo rustc failed ($LASTEXITCODE)" }

# Where cargo puts the library: CARGO_TARGET_DIR when a CI driver moves the
# build cache out of the checkout, else .\target.
$targetDir = if ($env:CARGO_TARGET_DIR) { $env:CARGO_TARGET_DIR } else { Join-Path $ScriptDir 'target' }
$dllPath = Join-Path $targetDir "$Target\$outSubdir\s3player_p2p.dll"
if (-not (Test-Path $dllPath)) { throw "expected DLL not found: $dllPath" }

# The names of the DLLs it loads are in it as plain text.
$imports = [Text.Encoding]::ASCII.GetString([IO.File]::ReadAllBytes($dllPath))
$runtime = [regex]::Matches($imports, '(?i)\b(vcruntime\d+(_\d+)?|msvcp\d+|ucrtbase|api-ms-win-crt-[a-z0-9-]+)\.dll\b') |
    ForEach-Object { $_.Value.ToLowerInvariant() } | Sort-Object -Unique
if ($runtime) {
    throw "s3player_p2p.dll needs the C runtime beside it ($($runtime -join ', ')): it was not built with crt-static. Is RUSTFLAGS set?"
}

$dist = Join-Path $ScriptDir 'dist\windows'
New-Item -ItemType Directory -Force -Path $dist | Out-Null
Copy-Item $dllPath (Join-Path $dist 's3player_p2p.dll') -Force

Write-Host ''
Write-Host "Staged: $(Join-Path $dist 's3player_p2p.dll')"
Write-Host ''
Write-Host 'To build the app against it:'
Write-Host '    cd ..\s3player-windows'
Write-Host "    `$env:S3PLAYER_LOCAL_DLL = '1'; dotnet publish ..."
