# Runs a receiver and a tone sender for a wall-clock soak and samples the
# receiver's CPU, memory and thread count once a minute.
#
#   powershell -ExecutionPolicy Bypass -File scripts\soak.ps1 -Seconds 7200
#
# Nothing is installed. Both processes are stopped at the end. The receiver's
# --stats output goes to soak-rx.log, so buffer depth, underruns and resyncs
# can be checked afterwards.

param(
    [int]$Seconds = 7200,
    [int]$Port = 47180,
    [string]$Exe = "$PSScriptRoot\..\target\release\LanAudio.exe"
)

$ErrorActionPreference = 'Stop'
$Exe = (Resolve-Path $Exe).Path
$rxlog = Join-Path $PSScriptRoot 'soak-rx.log'
$txlog = Join-Path $PSScriptRoot 'soak-tx.log'
$summary = Join-Path $PSScriptRoot 'soak-result.txt'

$rx = Start-Process -FilePath $Exe -ArgumentList @('receive', '--port', $Port, '--volume', '0', '--stats') `
    -PassThru -NoNewWindow -RedirectStandardOutput $rxlog -RedirectStandardError "$rxlog.err"
Start-Sleep -Seconds 1
$tx = Start-Process -FilePath $Exe -ArgumentList @('send', '--to', "127.0.0.1:$Port", '--tone', '440') `
    -PassThru -NoNewWindow -RedirectStandardOutput $txlog -RedirectStandardError "$txlog.err"
Start-Sleep -Seconds 2

$rx.Refresh()
$cpu0 = $rx.TotalProcessorTime.TotalSeconds
$t0 = Get-Date
$rows = @()
$left = $Seconds
while ($left -gt 0) {
    $slice = [math]::Min(60, $left)
    Start-Sleep -Seconds $slice
    $left -= $slice
    $rx.Refresh()
    $rows += [pscustomobject]@{
        Seconds = [math]::Round(((Get-Date) - $t0).TotalSeconds, 0)
        WorkingSetMB = [math]::Round($rx.WorkingSet64 / 1MB, 1)
        PrivateMB = [math]::Round($rx.PrivateMemorySize64 / 1MB, 1)
        Threads = $rx.Threads.Count
    }
}

$rx.Refresh()
$cpu1 = $rx.TotalProcessorTime.TotalSeconds
$t1 = Get-Date
$span = ($t1 - $t0).TotalSeconds
$cores = (Get-CimInstance Win32_ComputerSystem).NumberOfLogicalProcessors
$result = [pscustomobject]@{
    Seconds = [math]::Round($span, 1)
    CpuPercentOfCore = [math]::Round(($cpu1 - $cpu0) / $span * 100, 3)
    CpuPercentOfMachine = [math]::Round(($cpu1 - $cpu0) / $span * 100 / $cores, 4)
    WorkingSetMB = [math]::Round($rx.WorkingSet64 / 1MB, 1)
    PrivateMB = [math]::Round($rx.PrivateMemorySize64 / 1MB, 1)
    Threads = $rx.Threads.Count
}
$result | Format-List | Tee-Object $summary

Stop-Process -Id $tx.Id -Force -ErrorAction SilentlyContinue
Stop-Process -Id $rx.Id -Force -ErrorAction SilentlyContinue

Write-Host ''
Write-Host '--- receiver stats, last 10 lines ---'
Get-Content $rxlog | Select-Object -Last 10
