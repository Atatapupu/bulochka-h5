[CmdletBinding()]
param(
    [switch]$Open,
    [switch]$SkipUi,
    [switch]$CleanInstall
)

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest
$root = Split-Path -Parent $PSScriptRoot

$pathAdditions = @()
$cargoBin = Join-Path $env:USERPROFILE '.cargo\bin'
if (Test-Path $cargoBin) {
    $pathAdditions += $cargoBin
}
$winLibs = Get-ChildItem -Path (Join-Path $env:LOCALAPPDATA 'Microsoft\WinGet\Packages\BrechtSanders.WinLibs*') -Directory -ErrorAction SilentlyContinue |
    Sort-Object LastWriteTime -Descending |
    Select-Object -First 1
if ($winLibs) {
    $mingwBin = Join-Path $winLibs.FullName 'mingw64\bin'
    if (Test-Path $mingwBin) {
        $pathAdditions += $mingwBin
    }
}
if ($pathAdditions.Count -gt 0) {
    $env:PATH = (($pathAdditions + $env:PATH) -join ';')
}

function Assert-Command {
    param([string]$Name)

    if (-not (Get-Command $Name -ErrorAction SilentlyContinue)) {
        throw "Required command '$Name' was not found. See docs/DEVELOPMENT.md for prerequisites."
    }
}

function Invoke-Native {
    param(
        [string]$Command,
        [string[]]$Arguments
    )

    & $Command @Arguments
    if ($LASTEXITCODE -ne 0) {
        throw "$Command $($Arguments -join ' ') failed with exit code $LASTEXITCODE"
    }
}

$needCmds = @('cargo', 'gcc', 'windres')
if (-not $SkipUi) {
    $needCmds += @('npm', 'npx')
}
foreach ($command in $needCmds) {
    Assert-Command $command
}

Push-Location $root
try {
    Write-Host '=== Documenting the Rust workspace ==='
    Invoke-Native cargo @('doc', '--workspace', '--lib', '--no-deps')

    Write-Host '=== Documenting the standalone desktop crate ==='
    Invoke-Native cargo @('doc', '--manifest-path', 'crates/pd-desktop/Cargo.toml', '--no-deps', '--target-dir', 'target/docs/desktop')

    Write-Host '=== Documenting the standalone installer crate ==='
    Invoke-Native cargo @('doc', '--manifest-path', 'crates/pd-installer/Cargo.toml', '--no-deps', '--target-dir', 'target/docs/installer')

    if (-not $SkipUi) {
        Write-Host '=== Generating TypeDoc UI documentation on demand ==='
        $uiDir = Join-Path $root 'ui'
        Push-Location $uiDir
        try {
            if ($CleanInstall -or -not (Test-Path (Join-Path $uiDir 'node_modules'))) {
                Invoke-Native npm @('ci')
            }
            Invoke-Native npx @('--yes', 'typedoc@0.28.20', '--options', 'typedoc.json')
        } finally {
            Pop-Location
        }
    }

    $docsDir = Join-Path $root 'target\docs'
    New-Item -ItemType Directory -Force -Path $docsDir | Out-Null
    $uiSection = if ($SkipUi) {
        '<p>UI documentation skipped (<code>-SkipUi</code>).</p>'
    } else {
        '<ul><li><a href="ui/index.html">React + TypeScript UI</a></li></ul>'
    }
    $index = @"
<!doctype html>
<html lang="en">
<head>
  <meta charset="utf-8">
  <meta name="viewport" content="width=device-width, initial-scale=1">
  <title>Bulochka-h5 source documentation</title>
  <style>
    body { max-width: 960px; margin: 3rem auto; padding: 0 1.5rem; font: 16px/1.6 system-ui, sans-serif; color: #202124; }
    h1 { line-height: 1.2; }
    li { margin: .4rem 0; }
    code { background: #f2f2f2; padding: .15rem .3rem; }
  </style>
</head>
<body>
  <h1>Bulochka-h5 source documentation</h1>
  <p>Generated locally from the current checkout. Rust dependencies are excluded.</p>
  <h2>Frontend</h2>
  $uiSection
  <h2>Rust workspace</h2>
  <ul>
    <li><a href="../doc/pd_model/index.html">pd-model &mdash; domain model</a></li>
    <li><a href="../doc/pd_equity/index.html">pd-equity &mdash; hand evaluation</a></li>
    <li><a href="../doc/pd_parsers/index.html">pd-parsers &mdash; hand-history parsers</a></li>
    <li><a href="../doc/pd_storage/index.html">pd-storage &mdash; local storage</a></li>
    <li><a href="../doc/pd_stats/index.html">pd-stats &mdash; statistics compiler</a></li>
    <li><a href="../doc/pd_h2n/index.html">pd-h2n &mdash; compatibility importers</a></li>
    <li><a href="../doc/pd_antifraud/index.html">pd-antifraud &mdash; screening profiles</a></li>
    <li><a href="../doc/pd_ffi/index.html">pd-ffi &mdash; C ABI / Python SDK bridge</a></li>
    <li><a href="../doc/pd_server/index.html">pd-server &mdash; local HTTP/WebSocket API</a></li>
  </ul>
  <h2>Standalone Windows crates</h2>
  <ul>
    <li><a href="desktop/doc/Bulochka_h5/index.html">pd-desktop &mdash; native WebView2 application</a></li>
    <li><a href="installer/doc/pd_pack/index.html">pd-installer &mdash; packaging and signing tools</a></li>
  </ul>
</body>
</html>
"@
    $indexPath = Join-Path $docsDir 'index.html'
    Set-Content -Path $indexPath -Value $index -Encoding utf8

    $requiredFiles = @(
        (Join-Path $root 'target\doc\pd_model\index.html'),
        (Join-Path $docsDir 'desktop\doc\Bulochka_h5\index.html'),
        (Join-Path $docsDir 'installer\doc\pd_pack\index.html')
    )
    if (-not $SkipUi) {
        $requiredFiles += (Join-Path $docsDir 'ui\index.html')
    }
    foreach ($requiredFile in $requiredFiles) {
        if (-not (Test-Path $requiredFile)) {
            throw "Expected documentation file was not generated: $requiredFile"
        }
    }

    Write-Host "Documentation ready: $indexPath"
    if ($Open) {
        Start-Process $indexPath
    }
} finally {
    Pop-Location
}
