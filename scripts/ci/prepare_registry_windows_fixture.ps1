# Build the native argv recorder from the checked-out candidate. Cargo's JSON
# identifies the executable; do not rely on an example left in the cache.
$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest
if ($env:OS -ne 'Windows_NT') { throw 'Native Windows is required.' }
if (-not $env:GITHUB_ENV) { throw 'GITHUB_ENV is required.' }
$messages = @(& cargo build --locked -p zeroclaw-plugins --example registry_argv_fixture --message-format=json)
if ($LASTEXITCODE -ne 0) { throw 'Registry argv recorder build failed.' }
$executables = @($messages | ForEach-Object {
    $message = $_ | ConvertFrom-Json
    if ($message.reason -eq 'compiler-artifact' -and
        $message.target.name -eq 'registry_argv_fixture' -and
        $null -ne $message.executable) { $message.executable }
})
if ($executables.Count -ne 1) { throw 'Expected exactly one registry argv recorder executable.' }
$fixture = (Resolve-Path -LiteralPath $executables[0]).Path
if ([IO.Path]::GetExtension($fixture) -ne '.exe') { throw 'Expected a Windows recorder executable.' }
"ZEROCLAW_REGISTRY_ARGV_FIXTURE=$fixture" | Out-File -FilePath $env:GITHUB_ENV -Encoding utf8 -Append
Write-Host "Candidate registry argv recorder: $fixture"
