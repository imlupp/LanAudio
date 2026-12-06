param(
    [int]$Seconds = 30,
    [int]$Port = 47160
)

$ErrorActionPreference = 'Stop'
$exe = (Resolve-Path 'target\release\LanAudioTray.exe').Path
$cli = (Resolve-Path 'target\release\LanAudio.exe').Path

Add-Type @'
using System;
using System.Runtime.InteropServices;
public class LanAudioGui {
    [DllImport("user32.dll")] public static extern IntPtr GetDlgItem(IntPtr h, int id);
    [DllImport("user32.dll")] public static extern IntPtr SendMessageW(IntPtr h, uint m, IntPtr w, IntPtr l);
    [DllImport("user32.dll")] public static extern bool PostMessageW(IntPtr h, uint m, IntPtr w, IntPtr l);
    [DllImport("user32.dll")] public static extern bool IsWindowVisible(IntPtr h);
    [DllImport("user32.dll")] public static extern bool SetForegroundWindow(IntPtr h);
}
'@

function Set-ControlText([IntPtr]$window, [int]$id, [string]$text) {
    $control = [LanAudioGui]::GetDlgItem($window, $id)
    $bytes = [Text.Encoding]::Unicode.GetBytes($text + [char]0)
    $pinned = [Runtime.InteropServices.GCHandle]::Alloc($bytes, [Runtime.InteropServices.GCHandleType]::Pinned)
    [LanAudioGui]::SendMessageW($control, 0x000C, [IntPtr]::Zero, $pinned.AddrOfPinnedObject()) | Out-Null
    $pinned.Free()
}

function Command([IntPtr]$window, [int]$id) {
    [LanAudioGui]::SendMessageW($window, 0x0111, [IntPtr]$id, [IntPtr]::Zero) | Out-Null
}

function Measure-Process([Diagnostics.Process]$process, [int]$seconds, [string]$label) {
    $process.Refresh()
    $cpu0 = $process.TotalProcessorTime.TotalSeconds
    $t0 = Get-Date
    Start-Sleep -Seconds $seconds
    $process.Refresh()
    $cpu1 = $process.TotalProcessorTime.TotalSeconds
    $span = ((Get-Date) - $t0).TotalSeconds
    $cores = (Get-CimInstance Win32_ComputerSystem).NumberOfLogicalProcessors
    [pscustomobject]@{
        Label = $label
        Seconds = [math]::Round($span, 1)
        CpuCore = [math]::Round(($cpu1 - $cpu0) / $span * 100, 3)
        CpuMachine = [math]::Round(($cpu1 - $cpu0) / $span * 100 / $cores, 4)
        WorkingSetMB = [math]::Round($process.WorkingSet64 / 1MB, 1)
        PrivateMB = [math]::Round($process.PrivateMemorySize64 / 1MB, 1)
        Threads = $process.Threads.Count
        Handles = $process.HandleCount
    }
}

$gui = Start-Process -FilePath $exe -PassThru
for ($i = 0; $i -lt 30 -and $gui.MainWindowHandle -eq 0; $i++) {
    Start-Sleep -Milliseconds 200
    $gui.Refresh()
}
if ($gui.MainWindowHandle -eq 0) { throw 'the GUI did not create a window' }
$h = $gui.MainWindowHandle
[LanAudioGui]::SetForegroundWindow($h) | Out-Null

# Receiver, default device, volume 0 so the tone is not audible.
Command $h 110
Set-ControlText $h 122 $Port
$trackbar = [LanAudioGui]::GetDlgItem($h, 128)
[LanAudioGui]::SendMessageW($trackbar, 0x0405, [IntPtr]1, [IntPtr]0) | Out-Null
[LanAudioGui]::SendMessageW($h, 0x0114, [IntPtr]::Zero, $trackbar) | Out-Null
Command $h 170
Start-Sleep 2

$tone = Start-Process -FilePath $cli -ArgumentList @('send', '--to', "127.0.0.1:$Port", '--tone', '440') -PassThru -NoNewWindow -RedirectStandardOutput 'gui-perf-tone.log' -RedirectStandardError 'gui-perf-tone.err'
Start-Sleep 2

$visible = Measure-Process $gui $Seconds 'V0.3 tray, window visible, receiving'
[LanAudioGui]::PostMessageW($h, 0x0010, [IntPtr]::Zero, [IntPtr]::Zero) | Out-Null
Start-Sleep 1
$hidden = Measure-Process $gui $Seconds 'V0.3 tray, window hidden, receiving'
$wp = [IntPtr]((300 -shl 16) -bor 300)
[LanAudioGui]::PostMessageW($h, 0x8001, $wp, [IntPtr]0x0202) | Out-Null
Start-Sleep 1

Stop-Process -Id $tone.Id -Force
Start-Sleep 1
$idle = Measure-Process $gui $Seconds 'V0.3 tray, receiver listening, no audio'
Command $h 170
Start-Sleep 1
$stopped = Measure-Process $gui $Seconds 'V0.3 tray, stopped'

# Sender: play a tone into Realtek with a separate receiver, then capture it
# with the GUI sender. The feed processes are not part of the measured process.
$feed = Start-Process -FilePath $cli -ArgumentList @('receive', '--port', '47161', '--device', 'Realtek(R) Audio', '--volume', '0.2') -PassThru -NoNewWindow -RedirectStandardOutput 'gui-perf-feed.log' -RedirectStandardError 'gui-perf-feed.err'
$feedTone = Start-Process -FilePath $cli -ArgumentList @('send', '--to', '127.0.0.1:47161', '--tone', '440') -PassThru -NoNewWindow -RedirectStandardOutput 'gui-perf-feed-tone.log' -RedirectStandardError 'gui-perf-feed-tone.err'
Start-Sleep 1
Command $h 111
Set-ControlText $h 142 '127.0.0.1'
Set-ControlText $h 144 '47162'
Command $h 170
Start-Sleep 2
$sending = Measure-Process $gui $Seconds 'V0.3 tray, sender, sending'
Command $h 170
Start-Sleep 1
Command $h 2005
Start-Sleep 1
Stop-Process -Id $feedTone.Id -Force -ErrorAction SilentlyContinue
Stop-Process -Id $feed.Id -Force -ErrorAction SilentlyContinue

$visible, $hidden, $idle, $stopped, $sending | Format-Table -AutoSize
