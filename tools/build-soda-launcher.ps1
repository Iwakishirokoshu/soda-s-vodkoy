# Windows x64. Produce an overlay for the bin folder of a Soda FULL installation.
[CmdletBinding()]
param([switch]$DevBuild)
$ErrorActionPreference = 'Stop'
$repo = Split-Path -Parent $PSScriptRoot
$profile = if ($DevBuild) { 'debug' } else { 'release' }
$flags = @('build', '--locked')
if (!$DevBuild) { $flags += '--release' }
$oldBuild = $env:VODKA_BUILD_ID
$oldShaders = $env:SODA_SHADER_DIR
Push-Location $repo
try {
    $commit = git rev-parse --short=12 HEAD
    if ($commit -match '^[0-9a-f]{12}$') { $env:VODKA_BUILD_ID = "$commit-$(Get-Date -Format yyyyMMddHHmmss)" }
    $core = Join-Path $repo 'target'
    $ui = Join-Path $repo 'launcher/src-tauri/target'
    cargo @flags --target-dir $core -p larp --bin larp
    if ($LASTEXITCODE) { throw 'Soda build failed' }
    $env:SODA_SHADER_DIR = Join-Path $core 'shader-replace'
    Push-Location launcher
    try {
        pnpm install --frozen-lockfile
        if ($LASTEXITCODE) { throw 'pnpm install failed' }
        pnpm build
        if ($LASTEXITCODE) { throw 'Frontend build failed' }
        cargo @flags --manifest-path src-tauri/Cargo.toml --target-dir $ui
        if ($LASTEXITCODE) { throw 'Launcher build failed' }
    } finally { Pop-Location }
    # Stage into a new directory so an older build cannot leave stale shaders.
    $out = Join-Path $core ("soda-" + $profile + "-" + [Guid]::NewGuid().ToString('N').Substring(0,8))
    $bin = New-Item -ItemType Directory -Path (Join-Path $out 'bin') -Force
    Copy-Item -LiteralPath (Join-Path $core "$profile/larp.exe") -Destination $bin.FullName
    Copy-Item -LiteralPath (Join-Path $ui "$profile/larp-launcher.exe") -Destination (Join-Path $bin.FullName 'Soda-Launcher.exe')
    Copy-Item -LiteralPath $env:SODA_SHADER_DIR -Destination $bin.FullName -Recurse
    New-Item -ItemType File -Path (Join-Path $bin.FullName 'soda-portable.txt') | Out-Null
    Compress-Archive -LiteralPath $bin.FullName -DestinationPath (Join-Path $core "soda-launcher-$profile.zip") -Force
    Write-Host "Built $out and target/soda-launcher-$profile.zip"
} finally {
    $env:VODKA_BUILD_ID = $oldBuild
    $env:SODA_SHADER_DIR = $oldShaders
    Pop-Location
}
