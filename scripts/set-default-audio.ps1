# Test helper: change the per-user default playback endpoint.
#
#   powershell -ExecutionPolicy Bypass -File scripts\set-default-audio.ps1 -DeviceId '{0.0.0...}'
#
# This is not part of LanAudio and is never called by it. It exists so that the
# "sender follows the Windows default device" test can be repeated on a single
# machine. Use `LanAudio devices` to find an id, and set the default back when
# the test is over. It does not need administrator rights.

param(
    [Parameter(Mandatory = $true)]
    [string]$DeviceId,
    # 0 = Console, 1 = Multimedia, 2 = Communications.
    [int]$Role = 0
)

$ErrorActionPreference = 'Stop'

if (-not ('LanAudioPolicyConfig' -as [type])) {
    Add-Type -TypeDefinition @'
using System;
using System.Runtime.InteropServices;

[ComImport, Guid("870AF99C-171D-4F9E-AF0D-E63DF40C2BC9")]
public class CPolicyConfigClient { }

[ComImport, Guid("F8679F50-850A-41CF-9C72-430F290290C8"),
 InterfaceType(ComInterfaceType.InterfaceIsIUnknown)]
public interface IPolicyConfig
{
    [PreserveSig] int GetMixFormat(string device, out IntPtr format);
    [PreserveSig] int GetDeviceFormat(string device, bool isDefault, out IntPtr format);
    [PreserveSig] int ResetDeviceFormat(string device);
    [PreserveSig] int SetDeviceFormat(string device, IntPtr endpointFormat, IntPtr mixFormat);
    [PreserveSig] int GetProcessingPeriod(string device, bool isDefault, out long defaultPeriod, out long minimumPeriod);
    [PreserveSig] int SetProcessingPeriod(string device, ref long period);
    [PreserveSig] int GetShareMode(string device, out IntPtr mode);
    [PreserveSig] int SetShareMode(string device, IntPtr mode);
    [PreserveSig] int GetPropertyValue(string device, IntPtr key, IntPtr value);
    [PreserveSig] int SetPropertyValue(string device, IntPtr key, IntPtr value);
    [PreserveSig] int SetDefaultEndpoint(string device, int role);
    [PreserveSig] int SetEndpointVisibility(string device, bool visible);
}

public static class LanAudioPolicyConfig
{
    public static int SetDefault(string id, int role)
    {
        var policy = (IPolicyConfig)new CPolicyConfigClient();
        return policy.SetDefaultEndpoint(id, role);
    }
}
'@
}

$hr = [LanAudioPolicyConfig]::SetDefault($DeviceId, $Role)
if ($hr -ne 0) {
    throw ("SetDefaultEndpoint failed: 0x{0:X8}" -f $hr)
}
Write-Host "default playback endpoint (role $Role) is now $DeviceId"
