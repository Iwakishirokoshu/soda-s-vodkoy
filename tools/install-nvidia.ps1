# Windows PowerShell 5.1. Called from launch.ps1 or manually with -Archive.
[CmdletBinding(DefaultParameterSetName='Ask')]
param(
    [Parameter(Mandatory, ParameterSetName='Local')][string]$Archive,
    [Parameter(Mandatory, ParameterSetName='Online')][switch]$Download
)
$ErrorActionPreference = 'Stop'
$release = 'https://github.com/NVIDIA-RTX/Streamline/releases/download/v2.14.16/streamline-sdk-v2.14.16.zip'
$archiveHash = '32041E51DB0CAB709A271B72A352281B690C2ABBD669A827809401A5DD23956B'

# Exact production files from the x64 asset. DLSS-G is needed by both loaders.
$files = [ordered]@{
    'dlss/nvngx_dlss.dll'     = 'D00B5B0AB29C3CA101B70C3A5ECB3A01B7EF33766A3383A28A18623083E6123E'
    'dlss/nvngx_dlssd.dll'    = 'B49435AE346F227FEAFE7BBE937D88277EA0EE7323975EC06488F377FDB46CEE'
    'dlss/nvngx_dlssg.dll'    = '8D59D49B36410DD6B62FEF2503A5871D347415BD85D943FA0848563A95DD50C7'
    'streamline/sl.common.dll'     = '38EEA3B4209AFC455636EA372B5933D65FCC13BECEC6C84D101DCFC4D8648F75'
    'streamline/sl.dlss_g.dll'     = '3ED9538DF724993BEA8A050195A6A78B9C8C8A566D5B05ADE477AAB3C390E90F'
    'streamline/sl.interposer.dll' = 'B1D7395AEBD7B9722841D64DCF7433680020B6A8E421F851C16D5BA0C2182EDF'
    'streamline/sl.pcl.dll'        = '5698C38E722318681F215C9FE68E45B9BEDD51378ACC699D8EEE26E961E57770'
    'streamline/sl.reflex.dll'     = '443577E869352436FF7EC8F4D9C90418D3E95368436CE219261E0F4F07A38122'
    'streamline/streamline.license.txt' = '7B6F23E7D6F3AD6292F9308D2B42CDC3D82AE4E9B2ABB55F230279D83BEDD43D'
    'streamline/nvngx_dlss.license.txt' = '3027F23CA5A46DD9CB8183FBD522983A86F64D7DAAC5982912BF9F214671F294'
    'streamline/reflex.license.txt'     = 'EBF83C07FB3B2939908C3795D887AFDE3161C89A28BA391724EFC784CE1BDABE'
    'streamline/3rd-party-licenses.md'  = 'CB251639994465F31D2178C16ACEDF1FF4F9CEF1C370A09782ED36D4C86C1DCA'
}
$files['streamline/nvngx_dlssg.dll'] = $files['dlss/nvngx_dlssg.dll']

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
