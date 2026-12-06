param(
    [Parameter(Mandatory = $true)][string]$Exe,
    [Parameter(Mandatory = $true)][string]$Label,
    [int]$Seconds = 30,
    [int]$Port = 47170
)

$ErrorActionPreference = 'Stop'
$exe = (Resolve-Path $Exe).Path
$toneExe = (Resolve-Path 'target\release\LanAudio.exe').Path
$rx = Start-Process -FilePath $exe -ArgumentList @('receive', '--port', $Port, '--volume', '0') -PassThru -NoNewWindow -RedirectStandardOutput 'cli-perf-rx.log' -RedirectStandardError 'cli-perf-rx.err'
Start-Sleep 2
$tone = Start-Process -FilePath $toneExe -ArgumentList @('send', '--to', "127.0.0.1:$Port", '--tone', '440') -PassThru -NoNewWindow -RedirectStandardOutput 'cli-perf-tone.log' -RedirectStandardError 'cli-perf-tone.err'
Start-Sleep 2
$rx.Refresh()
$c0 = $rx.TotalProcessorTime.TotalSeconds
$t0 = Get-Date
Start-Sleep -Seconds $Seconds
$rx.Refresh()
$c1 = $rx.TotalProcessorTime.TotalSeconds
$span = ((Get-Date) - $t0).TotalSeconds
$cores = (Get-CimInstance Win32_ComputerSystem).NumberOfLogicalProcessors
[pscustomobject]@{
    Label = $Label
    Seconds = [math]::Round($span, 1)
    CpuCore = [math]::Round(($c1 - $c0) / $span * 100, 3)
    CpuMachine = [math]::Round(($c1 - $c0) / $span * 100 / $cores, 4)
    WorkingSetMB = [math]::Round($rx.WorkingSet64 / 1MB, 1)
    PrivateMB = [math]::Round($rx.PrivateMemorySize64 / 1MB, 1)
    Threads = $rx.Threads.Count
    Handles = $rx.HandleCount
} | Format-List
Stop-Process -Id $tone.Id -Force -ErrorAction SilentlyContinue
Stop-Process -Id $rx.Id -Force -ErrorAction SilentlyContinue
