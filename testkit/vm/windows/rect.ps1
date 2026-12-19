# For scripts/windows-vm.sh golden: where a window's client area is on the
# screen, run on the signed-in desktop (windows of other sessions aren't
# seen). Its argument, the window's title (or part of it), in
# C:\src\rect-args.txt; its answer in C:\src\rect.txt: "X Y WIDTH HEIGHT
# DPI" in the screen's pixels, or "no window TITLE".
$ErrorActionPreference = "Stop"
Add-Type @"
using System;
using System.Text;
using System.Runtime.InteropServices;
[StructLayout(LayoutKind.Sequential)] public struct Rect { public int Left, Top, Right, Bottom; }
[StructLayout(LayoutKind.Sequential)] public struct Point { public int X, Y; }
public static class RectProbe {
  delegate bool EnumProc(IntPtr hwnd, IntPtr lParam);
  [DllImport("user32.dll")] static extern bool EnumWindows(EnumProc f, IntPtr lParam);
  [DllImport("user32.dll", CharSet = CharSet.Unicode)] static extern int GetWindowText(IntPtr hwnd, StringBuilder s, int n);
  [DllImport("user32.dll")] static extern bool IsWindowVisible(IntPtr hwnd);
  [DllImport("user32.dll")] public static extern bool GetClientRect(IntPtr hwnd, out Rect r);
  [DllImport("user32.dll")] public static extern bool ClientToScreen(IntPtr hwnd, ref Point p);
  [DllImport("user32.dll")] public static extern uint GetDpiForWindow(IntPtr hwnd);
  [DllImport("user32.dll")] public static extern bool SetForegroundWindow(IntPtr hwnd);
  [DllImport("user32.dll")] public static extern IntPtr SetThreadDpiAwarenessContext(IntPtr context);
  public static IntPtr Find(string title) {
    IntPtr found = IntPtr.Zero;
    EnumWindows((h, l) => {
      var s = new StringBuilder(512);
      GetWindowText(h, s, 512);
      if (IsWindowVisible(h) && s.ToString().Contains(title)) { found = h; return false; }
      return true;
    }, IntPtr.Zero);
    return found;
  }
}
"@
# Per-monitor aware (V2), so places and sizes are the screen's pixels at
# any scale (a DPI-unaware script is told them scaled).
[RectProbe]::SetThreadDpiAwarenessContext([IntPtr](-4)) | Out-Null
$title = (Get-Content -Encoding UTF8 C:\src\rect-args.txt | Select-Object -First 1).Trim()
$hwnd = [RectProbe]::Find($title)
if ($hwnd -eq [IntPtr]::Zero) {
  Set-Content -Encoding UTF8 C:\src\rect.txt "no window $title"
} else {
  # In front, so nothing covers it when the screen is taken.
  [RectProbe]::SetForegroundWindow($hwnd) | Out-Null
  Start-Sleep -Milliseconds 500
  $r = New-Object Rect
  [RectProbe]::GetClientRect($hwnd, [ref]$r) | Out-Null
  $p = New-Object Point
  [RectProbe]::ClientToScreen($hwnd, [ref]$p) | Out-Null
  Set-Content -Encoding UTF8 C:\src\rect.txt ("{0} {1} {2} {3} {4}" -f $p.X, $p.Y, ($r.Right - $r.Left), ($r.Bottom - $r.Top), [RectProbe]::GetDpiForWindow($hwnd))
}
