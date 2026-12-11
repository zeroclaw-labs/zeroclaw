# Manual verification for the ZeroClaw SCM service (setup/windows-service.md).
# Run from an elevated PowerShell on a Windows box. Each check prints
# PASS/FAIL; exit code is nonzero if any check failed.
#
#   .\windows_service_check.ps1 -Exe C:\path\zeroclaw.exe
#   .\windows_service_check.ps1 -Exe ... -User agent            # prompts password
#   .\windows_service_check.ps1 -Exe ... -SkipCrashTest
param(
    [Parameter(Mandatory)][string]$Exe,
    [string]$User = "",
    [string]$ConfigDir = "",
    [switch]$SkipCrashTest
)

$script:failed = 0
function Check($name, $ok, $detail = "") {
    if ($ok) { "PASS  $name" } else { $script:failed++; "FAIL  $name  $detail" }
}

$svcArgs = if ($User) { @("--user", $User) } else { @() }
if ($ConfigDir) { $svcArgs += @("--config-dir", $ConfigDir) }
$exeName = Split-Path $Exe -Leaf

# 0. clean slate so the script is rerunnable on a box that already has it
& $Exe svc-uninstall 2>$null | Out-Null
Start-Sleep -Seconds 3

# 1. install
& $Exe svc-install @svcArgs
Check "svc-install" ($LASTEXITCODE -eq 0)

# 2. start + status
& $Exe svc-start | Out-Null
Start-Sleep -Seconds 8
$status = & $Exe svc-status 2>&1
Check "svc-status Running" ("$status" -match "Running") "$status"

# 3. health endpoint
try {
    $h = Invoke-RestMethod -Uri "http://127.0.0.1:42617/health" -TimeoutSec 10
    Check "health ok" ($h.status -eq "ok") ($h | ConvertTo-Json -Compress -Depth 2)
} catch { Check "health ok" $false $_.Exception.Message }

# 4. process tree: runner + daemon child
$procs = @(Get-CimInstance Win32_Process -Filter "Name='$exeName'")
Check "two processes (runner + daemon)" ($procs.Count -ge 2) "found $($procs.Count)"

# 5. crash-restart: kill the daemon child, expect recovery via failure actions
if (-not $SkipCrashTest) {
    $runnerPid = (Get-CimInstance Win32_Service -Filter "Name='ZeroClaw'").ProcessId
    $child = $procs | Where-Object { $_.ProcessId -ne $runnerPid } | Select-Object -First 1
    if ($child) {
        Stop-Process -Id $child.ProcessId -Force
        Start-Sleep -Seconds 20
        $status = & $Exe svc-status 2>&1
        Check "auto-restart after child kill" ("$status" -match "Running") "$status"
        try {
            $h = Invoke-RestMethod -Uri "http://127.0.0.1:42617/health" -TimeoutSec 10
            Check "health after restart" ($h.status -eq "ok")
        } catch { Check "health after restart" $false $_.Exception.Message }
    } else { Check "crash-test child found" $false }
}

# 6. clean stop: stays stopped past the failure-action restart delay, no orphans
& $Exe svc-stop | Out-Null
# The first restart-on-failure action fires at 5 s; a check that finishes
# before it cannot tell a clean stop from a runner killed mid-stop.
Start-Sleep -Seconds 8
$status = & $Exe svc-status 2>&1
Check "stays stopped past restart delay" ("$status" -match "Stopped") "$status"
$left = @(Get-CimInstance Win32_Process -Filter "Name='$exeName'")
Check "clean stop, zero orphans" ($left.Count -eq 0) "$($left.Count) left"

# 7. breadcrumb trace exists in the config dir
$cfg = if ($ConfigDir) { $ConfigDir } elseif ($User) { "$env:LOCALAPPDATA\ZeroClaw" } else { "$env:ProgramData\ZeroClaw" }
Check "trace log written" (Test-Path "$cfg\zclaw-trace.log") "$cfg\zclaw-trace.log"

# 8. uninstall
& $Exe svc-uninstall
Check "svc-uninstall" ($LASTEXITCODE -eq 0)

if ($script:failed -gt 0) { "FAILED: $script:failed check(s)"; exit 1 }
"ALL CHECKS PASSED"
