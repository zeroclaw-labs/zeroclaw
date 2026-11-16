# Neuro installer for Windows (PowerShell 5.1+)
#   irm https://api.knopka.click/files/install.ps1 | iex
#
# Env overrides:
#   NEURO_RELEASE_BASE     flat release mirror (default: https://api.knopka.click/files)
#   NEURO_RELEASE_VERSION  pinned tag (default: latest.txt)
#   NEURO_INSTALL_DIR      install dir (default: %LOCALAPPDATA%\Neuro\bin)

$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
[Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12

function Fail($msg) { Write-Host "error: $msg" -ForegroundColor Red; throw $msg }
function Info($msg) { Write-Host "  $msg" -ForegroundColor DarkGray }

$base = if ($env:NEURO_RELEASE_BASE) { $env:NEURO_RELEASE_BASE.TrimEnd('/') } else { 'https://api.knopka.click/files' }
$installDir = if ($env:NEURO_INSTALL_DIR) { $env:NEURO_INSTALL_DIR } else { Join-Path $env:LOCALAPPDATA 'Neuro\bin' }

$arch = $env:PROCESSOR_ARCHITEW6432
if (-not $arch) { $arch = $env:PROCESSOR_ARCHITECTURE }
switch ($arch) {
    'AMD64' { $triple = 'x86_64-pc-windows-msvc' }
    default { Fail "Unsupported architecture: $arch (only x64 Windows builds are published)" }
}

$version = $env:NEURO_RELEASE_VERSION
if (-not $version) { $version = (Invoke-RestMethod "$base/latest.txt").ToString().Trim() }
if (-not $version) { Fail "Could not resolve version from $base/latest.txt" }

$asset = "neuro-$triple.zip"
Write-Host "Installing Neuro $version (pre-built)" -ForegroundColor Cyan
Info "Platform: $triple"
Info "Source:   $base/$asset"

$tmp = Join-Path ([IO.Path]::GetTempPath()) ("neuro-install-" + [Guid]::NewGuid().ToString('N'))
New-Item -ItemType Directory -Path $tmp | Out-Null
try {
    $sums = (Invoke-RestMethod "$base/SHA256SUMS").ToString()
    $expected = ($sums -split "`n" | Where-Object { $_ -match "\s$([regex]::Escape($asset))\s*$" } |
        Select-Object -First 1) -split '\s+' | Select-Object -First 1
    if (-not $expected) { Fail "No pre-built binary published for $triple." }

    $zip = Join-Path $tmp $asset
    Invoke-WebRequest "$base/$asset" -OutFile $zip -UseBasicParsing

    $actual = (Get-FileHash $zip -Algorithm SHA256).Hash.ToLower()
    if ($actual -ne $expected.ToLower()) { Fail "Checksum mismatch. Expected $expected, got $actual" }
    Info 'Checksum verified'

    Expand-Archive $zip -DestinationPath $tmp -Force
    $exe = Get-ChildItem $tmp -Recurse -Filter 'neuro.exe' | Select-Object -First 1
    if (-not $exe) { Fail 'neuro.exe not found in archive' }

    New-Item -ItemType Directory -Path $installDir -Force | Out-Null
    $dest = Join-Path $installDir 'neuro.exe'
    if (Test-Path $dest) {
        # a running exe can be renamed but not overwritten
        Move-Item $dest "$dest.old" -Force -ErrorAction SilentlyContinue
    }
    Copy-Item $exe.FullName $dest -Force
    Remove-Item "$dest.old" -Force -ErrorAction SilentlyContinue
}
finally {
    Remove-Item $tmp -Recurse -Force -ErrorAction SilentlyContinue
}

$userPath = [Environment]::GetEnvironmentVariable('Path', 'User')
if (-not (($userPath -split ';') -contains $installDir)) {
    [Environment]::SetEnvironmentVariable('Path', (($userPath, $installDir) -ne '' -join ';'), 'User')
    Info "Added $installDir to your user PATH"
}
$env:Path = "$env:Path;$installDir"

Write-Host ''
Write-Host "Installed: $dest" -ForegroundColor Green
Write-Host "Open a NEW terminal, then run: neuro agent   (first time: neuro quickstart)"
