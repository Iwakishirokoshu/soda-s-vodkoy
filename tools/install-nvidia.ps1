# Windows PowerShell 5.1. Called from launch.ps1 or manually with -Archive.
[CmdletBinding(DefaultParameterSetName='Ask')]
param(
    [Parameter(Mandatory, ParameterSetName='Local')][string]$Archive,
    [Parameter(Mandatory, ParameterSetName='Online')][switch]$Download
)
$ErrorActionPreference = 'Stop'
$manifest = Get-Content -Raw -LiteralPath (Join-Path $PSScriptRoot 'nvidia-runtime.json') | ConvertFrom-Json
$release = $manifest.url
$archiveHash = $manifest.sha256
$files = [ordered]@{}
foreach ($item in $manifest.files.PSObject.Properties) {
    if ($item.Name -notmatch '^(dlss|streamline)/[a-z0-9_.-]+\.(dll|txt|md)$') {
        throw 'Invalid NVIDIA runtime filename.'
    }
    $files[$item.Name] = $item.Value
}

function Test-SodaHash([string]$Path, [string]$Expected) {
    if (-not [IO.File]::Exists($Path)) { return $false }
    $stream = [IO.File]::OpenRead($Path)
    try {
        $sha = [Security.Cryptography.SHA256]::Create()
        try {
            $hex = [BitConverter]::ToString($sha.ComputeHash($stream)).Replace('-', '')
            return $hex -eq $Expected
        } finally { $sha.Dispose() }
    } finally { $stream.Dispose() }
}

$pending = @()
$changed = @()
foreach ($name in $files.Keys) {
    $target = Join-Path $PSScriptRoot $name
    if (Test-SodaHash $target $files[$name]) { continue }
    $pending += $name
    if ([IO.File]::Exists($target)) { $changed += $name }
}
if ($pending.Count -eq 0) { return }

if ($PSCmdlet.ParameterSetName -eq 'Ask') {
    Write-Host 'soda uses NVIDIA Streamline 2.14.16 and DLSS 310.9.16 for NVIDIA graphics features.'
    Write-Host "Download source $release"
    Write-Host 'NVIDIA terms apply. See https://github.com/NVIDIA/DLSS/blob/main/LICENSE.txt'
    if ($changed.Count) {
        Write-Warning "These files differ from the pinned versions and will be replaced: $($changed -join ', ')"
    }
    $answer = Read-Host 'Download and verify the NVIDIA package (276 MB) now? [y/N]'
    if ($answer -notmatch '^(y|yes)$') {
        if ($changed.Count) { throw 'NVIDIA file hash mismatch. Launch cancelled. No files replaced.' }
        Write-Host 'Skipping NVIDIA setup for this launch. You can use FSR instead.'
        return
    }
}

# Verify the entire ZIP and all staged files before changing the installation.
Add-Type -AssemblyName System.IO.Compression.FileSystem
$stage = Join-Path $PSScriptRoot ('.soda-nvidia-' + [guid]::NewGuid().ToString('N'))
$null = [IO.Directory]::CreateDirectory($stage)
try {
    if ($PSCmdlet.ParameterSetName -eq 'Local') {
        $path = (Get-Item -LiteralPath $Archive).FullName
    } else {
        $path = Join-Path $stage 'nvidia.zip'
        Write-Host 'Downloading the NVIDIA x64 SDK from GitHub (276 MB)...'
        $ProgressPreference = 'SilentlyContinue'
        [Net.ServicePointManager]::SecurityProtocol = [Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12
        Invoke-WebRequest -UseBasicParsing -Uri $release -OutFile $path -TimeoutSec 600
    }
    if (-not (Test-SodaHash $path $archiveHash)) {
        throw 'NVIDIA archive SHA-256 mismatch. No files installed.'
    }
    $zip = [IO.Compression.ZipFile]::OpenRead($path)
    try {
        foreach ($name in $pending) {
            $member = switch ($name) {
                'streamline/streamline.license.txt' { 'license.txt' }
                'streamline/3rd-party-licenses.md'  { '3rd-party-licenses.md' }
                default { 'bin/x64/' + [IO.Path]::GetFileName($name) }
            }
            $entry = $zip.GetEntry($member)
            if (-not $entry) { throw "Missing NVIDIA file $member" }
            $temp = Join-Path $stage $name
            $null = [IO.Directory]::CreateDirectory([IO.Path]::GetDirectoryName($temp))
            [IO.Compression.ZipFileExtensions]::ExtractToFile($entry, $temp)
            if (-not (Test-SodaHash $temp $files[$name])) {
                throw "NVIDIA file SHA-256 mismatch for $name. No files installed."
            }
        }
    } finally {
        $zip.Dispose()
    }

    foreach ($name in $pending) {
        $target = Join-Path $PSScriptRoot $name
        $temp = Join-Path $stage $name
        $null = [IO.Directory]::CreateDirectory([IO.Path]::GetDirectoryName($target))
        if ([IO.File]::Exists($target)) {
            [IO.File]::Replace($temp, $target, "$temp.bak")
        } else {
            [IO.File]::Move($temp, $target)
        }
    }
    Write-Host 'NVIDIA Streamline and DLSS installed. SHA-256 checks passed.'
} finally {
    if ([IO.Path]::GetDirectoryName([IO.Path]::GetFullPath($stage)) -eq $PSScriptRoot -and
        [IO.Path]::GetFileName($stage) -match '^\.soda-nvidia-[0-9a-f]{32}$') {
        Remove-Item -LiteralPath $stage -Recurse -Force -ErrorAction SilentlyContinue
    }
}
