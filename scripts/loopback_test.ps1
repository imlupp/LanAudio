# Runs a receiver and a sender on this one machine, then takes the sender away
# and brings it back, so that silence, the idle stop and the resume can be seen.
#
#   powershell -ExecutionPolicy Bypass -File scripts\loopback_test.ps1
#
# Both processes are stopped at the end. Nothing is installed and nothing is
# written outside this folder.

param(
    [int]$Port = 47130,
    [int]$Seconds = 8,
    [string]$Exe = "$PSScriptRoot\..\target\release\LanAudio.exe"
)

$ErrorActionPreference = 'Stop'
$Exe = (Resolve-Path $Exe).Path
$here = $PSScriptRoot
$receiverLog = Join-Path $here 'receiver.log'
$senderLog = Join-Path $here 'sender.log'

function Start-LanAudio([string[]]$Arguments, [string]$Log) {
    Start-Process -FilePath $Exe -ArgumentList $Arguments -PassThru -NoNewWindow `
        -RedirectStandardOutput $Log -RedirectStandardError "$Log.err"
}

Write-Host "receiver: $receiverLog"
$receiver = Start-LanAudio @('receive', '--port', $Port, '--stats') $receiverLog
Start-Sleep -Seconds 1

Write-Host "sender:   $senderLog"
$sender = Start-LanAudio @('send', '--to', "127.0.0.1:$Port", '--tone', '440', '--stats') $senderLog
Start-Sleep -Seconds $Seconds

Write-Host 'stopping the sender: the receiver should go silent and let the device go'
Stop-Process -Id $sender.Id -Force
Start-Sleep -Seconds 4

Write-Host 'starting it again: the receiver should pick the stream up'
$sender = Start-LanAudio @('send', '--to', "127.0.0.1:$Port", '--tone', '440', '--stats') $senderLog
Start-Sleep -Seconds 5
Stop-Process -Id $sender.Id -Force
Stop-Process -Id $receiver.Id -Force

Write-Host ''
Write-Host '--- receiver ---'
Get-Content $receiverLog
Write-Host ''
Write-Host '--- sender ---'
Get-Content $senderLog
