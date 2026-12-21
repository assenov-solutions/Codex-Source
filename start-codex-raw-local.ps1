[CmdletBinding()]
param(
    [ValidateSet('gpt-5.6-sol', 'gpt-5.6-terra')]
    [string]$Model = 'gpt-5.6-sol',

    [ValidateRange(1, 65535)]
    [int]$Port = 18080,

    [switch]$SkipBuild
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

$codexRsDirectory = Join-Path $PSScriptRoot 'codex-rs'
$cargoManifest = Join-Path $codexRsDirectory 'Cargo.toml'
$targetDirectory = Join-Path ([System.IO.Path]::GetTempPath()) 'codex-raw-creditland-release-target'
$rawExecutable = Join-Path $targetDirectory 'release\codex-raw.exe'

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
        Write-Host "Building the optimized codex-raw binary in $targetDirectory ..."
        & cargo build -p codex-raw --release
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

Write-Host "Checking the isolated Codex Raw login ..."
& $rawExecutable status
if ($LASTEXITCODE -ne 0) {
    throw 'Codex Raw is not logged in. Run .\login-codex-raw.ps1 first.'
}

$listenAddress = "127.0.0.1:$Port"
Write-Host ''
Write-Host "Starting Codex Raw with $Model on http://$listenAddress/v1"
Write-Host 'Keep this PowerShell window open. Press Ctrl+C to stop the server.'
Write-Host ''

& $rawExecutable api-server --listen $listenAddress --model $Model --max-concurrency 8
if ($LASTEXITCODE -ne 0) {
    throw "codex-raw api-server failed with exit code $LASTEXITCODE."
}
