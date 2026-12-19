# For scripts/windows-vm.sh scale: the display's scale, set as Settings
# sets it (SystemParametersInfo's SPI_SETLOGICALDPIOVERRIDE, undocumented:
# steps of 25% from the display's recommended scale, 100% at the VM's
# 1280 by 800), live: per-monitor-aware windows are sent WM_DPICHANGED.
# Run on the signed-in desktop. Its argument, the percentage, in
# C:\src\scale-args.txt; its answer in C:\src\scale.txt: the DPI a new
# per-monitor-aware window sees then.
$ErrorActionPreference = "Stop"
Add-Type @"
using System;
using System.Runtime.InteropServices;
public static class Scale {
  [DllImport("user32.dll")] public static extern bool SystemParametersInfo(uint action, int param, IntPtr p, uint ini);
  [DllImport("user32.dll")] public static extern IntPtr SetThreadDpiAwarenessContext(IntPtr context);
  [DllImport("user32.dll")] public static extern uint GetDpiForSystem();
  [DllImport("user32.dll")] public static extern IntPtr MonitorFromPoint(long pt, uint flags);
  [DllImport("shcore.dll")] public static extern int GetDpiForMonitor(IntPtr monitor, int type, out uint x, out uint y);
}
"@
$percent = [int](Get-Content C:\src\scale-args.txt | Select-Object -First 1).Trim()
# SPI_SETLOGICALDPIOVERRIDE, steps from the recommended; SPIF_UPDATEINIFILE.
[Scale]::SystemParametersInfo(0x9F, [int](($percent - 100) / 25), [IntPtr]::Zero, 1) | Out-Null
Start-Sleep -Milliseconds 1500
# Per-monitor aware (V2), to read the monitor's real DPI.
[Scale]::SetThreadDpiAwarenessContext([IntPtr](-4)) | Out-Null
$x = 0; $y = 0
[Scale]::GetDpiForMonitor([Scale]::MonitorFromPoint(0, 1), 0, [ref]$x, [ref]$y) | Out-Null
Set-Content -Encoding UTF8 C:\src\scale.txt "$x"
