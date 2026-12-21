[CmdletBinding()]
param(
    [switch]$SkipBuild
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

$codexRsDirectory = Join-Path $PSScriptRoot 'codex-rs'
$cargoManifest = Join-Path $codexRsDirectory 'Cargo.toml'
$targetDirectory = Join-Path ([System.IO.Path]::GetTempPath()) 'codex-raw-creditland-target'
$rawExecutable = Join-Path $targetDirectory 'debug\codex-raw.exe'

if (-not (Test-Path -LiteralPath $cargoManifest -PathType Leaf)) {
    throw "Cannot find the codex-rs workspace next to this script: $cargoManifest"
}

if (-not $SkipBuild) {
    if (-not (Get-Command cargo -ErrorAction SilentlyContinue)) {
        throw 'cargo is not available on PATH.'
    }

    $previousCargoTargetDirectory = [Environment]::GetEnvironmentVariable(
        'CARGO_TARGET_DIR',
        'Process'
    )

    Push-Location $codexRsDirectory
    try {
        $env:CARGO_TARGET_DIR = $targetDirectory
        Write-Host "Building codex-raw in $targetDirectory ..."
        & cargo build -p codex-raw
        if ($LASTEXITCODE -ne 0) {
            throw "cargo build failed with exit code $LASTEXITCODE."
        }
    }
    finally {
        Pop-Location
        if ($null -eq $previousCargoTargetDirectory) {
            Remove-Item Env:CARGO_TARGET_DIR -ErrorAction SilentlyContinue
        }
        else {
            $env:CARGO_TARGET_DIR = $previousCargoTargetDirectory
        }
    }
}

if (-not (Test-Path -LiteralPath $rawExecutable -PathType Leaf)) {
    throw "codex-raw.exe was not found: $rawExecutable. Run without -SkipBuild first."
}

Write-Host ''
Write-Host "Starting isolated Raw login with $rawExecutable"
Write-Host 'Complete the ChatGPT sign-in in the browser. Do not paste tokens into the terminal.'
Write-Host ''

& $rawExecutable login
if ($LASTEXITCODE -ne 0) {
    throw "codex-raw login failed with exit code $LASTEXITCODE."
}

Write-Host ''
& $rawExecutable status
if ($LASTEXITCODE -ne 0) {
    throw "codex-raw status failed with exit code $LASTEXITCODE."
}
