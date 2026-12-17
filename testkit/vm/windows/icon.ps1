# For scripts/windows-vm.sh icon: a window's icons as the taskbar and title
# bar take them (WM_GETICON's small and big), run on the signed-in desktop
# (windows of other sessions aren't seen). Its argument, the window's title
# (or part of it), in C:\src\icon-args.txt; its answer in C:\src\icon.txt:
# for each of small and big, the icon's size and its centre pixel as ARGB,
# or "none".
$ErrorActionPreference = "Stop"
Add-Type -AssemblyName System.Drawing
Add-Type @"
using System;
using System.Text;
using System.Runtime.InteropServices;
public static class IconProbe {
  delegate bool EnumProc(IntPtr hwnd, IntPtr lParam);
  [DllImport("user32.dll")] static extern bool EnumWindows(EnumProc f, IntPtr lParam);
  [DllImport("user32.dll", CharSet = CharSet.Unicode)] static extern int GetWindowText(IntPtr hwnd, StringBuilder s, int n);
  [DllImport("user32.dll")] static extern bool IsWindowVisible(IntPtr hwnd);
  [DllImport("user32.dll")] public static extern IntPtr SendMessage(IntPtr hwnd, uint msg, IntPtr w, IntPtr l);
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
$title = (Get-Content -Encoding UTF8 C:\src\icon-args.txt | Select-Object -First 1).Trim()
$out = @()
$hwnd = [IconProbe]::Find($title)
if ($hwnd -eq [IntPtr]::Zero) {
  $out += "no window $title"
} else {
  foreach ($which in @(@("small", 0), @("big", 1))) {
    $h = [IconProbe]::SendMessage($hwnd, 0x7F, [IntPtr]$which[1], [IntPtr]::Zero)
    if ($h -eq [IntPtr]::Zero) { $out += "$($which[0]) none"; continue }
    $bitmap = [System.Drawing.Icon]::FromHandle($h).ToBitmap()
    $c = $bitmap.GetPixel([int]($bitmap.Width / 2), [int]($bitmap.Height / 2))
    $out += "{0} {1} {2} {3:X2}{4:X2}{5:X2}{6:X2}" -f $which[0], $bitmap.Width, $bitmap.Height, $c.A, $c.R, $c.G, $c.B
  }
}
[IO.File]::WriteAllLines("C:\src\icon.txt", $out)
