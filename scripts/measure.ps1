# Measures what the receiver and the sender cost while a stream is running.
#
#   powershell -ExecutionPolicy Bypass -File scripts\measure.ps1 -Seconds 60
#
# CPU is the process's own processor time over the wall clock, so 1.0 means one
# whole core. The share of the machine divides that by the number of logical
# processors. Nothing is installed and both processes are stopped at the end.

param(
    [int]$Seconds = 60,
    [int]$Port = 47140,
    [string]$Exe = "$PSScriptRoot\..\target\release\LanAudio.exe",
    # A playback device to capture from, so that the capture side is measured
    # as well. The tone is played into it and captured back out of it, which is
    # the shape of a real two-machine stream.
    [string]$Capture = ''
)

$ErrorActionPreference = 'Stop'
$Exe = (Resolve-Path $Exe).Path
$log = Join-Path $PSScriptRoot 'measure.log'

function Measure-Process($Process, [int]$Seconds) {
    $Process.Refresh()
    $cpu0 = $Process.TotalProcessorTime.TotalSeconds
    $t0 = Get-Date
    Start-Sleep -Seconds $Seconds
    $Process.Refresh()
    $cpu1 = $Process.TotalProcessorTime.TotalSeconds
    $t1 = Get-Date
    $span = ($t1 - $t0).TotalSeconds
    [pscustomobject]@{
        Seconds          = [math]::Round($span, 1)
        CpuPercentOfCore = [math]::Round(($cpu1 - $cpu0) / $span * 100, 3)
        WorkingSetMB     = [math]::Round($Process.WorkingSet64 / 1MB, 1)
        PeakWorkingSetMB = [math]::Round($Process.PeakWorkingSet64 / 1MB, 1)
        Threads          = $Process.Threads.Count
    }
}

$receiver = Start-Process -FilePath $Exe -ArgumentList @('receive', '--port', $Port) `
    -PassThru -NoNewWindow -RedirectStandardOutput $log -RedirectStandardError "$log.err"
Start-Sleep -Seconds 2

if ($Capture) {
    # Start-Process joins the arguments with spaces and does not quote them, so
    # a device name with a space in it has to bring its own quotes.
    $device = '"' + $Capture + '"'
    # Play a tone on the capture device with a receiver, then have a sender
    # capture that device's loopback and forward it. This is the same shape as
    # a browser playing into the default device on the streaming PC.
    $feed = Start-Process -FilePath $Exe `
        -ArgumentList @('receive', '--port', '47149', '--device', $device, '--volume', '0.2') `
        -PassThru -NoNewWindow -RedirectStandardOutput "$log.feed" -RedirectStandardError "$log.feed.err"
    $tone = Start-Process -FilePath $Exe `
        -ArgumentList @('send', '--to', '127.0.0.1:47149', '--tone', '440') `
        -PassThru -NoNewWindow -RedirectStandardOutput "$log.tone" -RedirectStandardError "$log.tone.err"
    Start-Sleep -Seconds 1
    $sender = Start-Process -FilePath $Exe `
        -ArgumentList @('send', '--device', $device, '--to', "127.0.0.1:$Port") `
        -PassThru -NoNewWindow -RedirectStandardOutput "$log.sender" -RedirectStandardError "$log.sender.err"
} else {
    $sender = Start-Process -FilePath $Exe -ArgumentList @('send', '--to', "127.0.0.1:$Port", '--tone', '440') `
        -PassThru -NoNewWindow -RedirectStandardOutput "$log.sender" -RedirectStandardError "$log.sender.err"
}
Start-Sleep -Seconds 3

if ($sender.HasExited) {
    Write-Host "the sender stopped at once:"
    Get-Content "$log.sender.err"
    Stop-Process -Id $receiver.Id -Force
    exit 1
}

$cores = (Get-CimInstance Win32_ComputerSystem).NumberOfLogicalProcessors
Write-Host "logical processors: $cores"

$receiverResult = Measure-Process $receiver $Seconds
$senderResult = Measure-Process $sender 15

Stop-Process -Id $sender.Id -Force
if ($Capture) {
    Stop-Process -Id $tone.Id -Force
    Stop-Process -Id $feed.Id -Force
}
Stop-Process -Id $receiver.Id -Force

foreach ($pair in @(@('receiver', $receiverResult), @('sender', $senderResult))) {
    $name = $pair[0]
    $m = $pair[1]
    $share = [math]::Round($m.CpuPercentOfCore / $cores, 4)
    Write-Host ("{0,-9} {1,6} s  cpu {2,6}% of one core ({3}% of the machine)  working set {4} MB  peak {5} MB  threads {6}" -f `
        $name, $m.Seconds, $m.CpuPercentOfCore, $share, $m.WorkingSetMB, $m.PeakWorkingSetMB, $m.Threads)
}

if ($Capture) {
    Write-Host ''
    Write-Host '--- sender log ---'
    Get-Content "$log.sender"
    Write-Host '--- receiver log ---'
    Get-Content $log
}
