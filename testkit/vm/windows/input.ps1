# Mouse and keys on the VM's desktop, by SendInput, as a user's would come:
# each line of C:\src\input-steps.txt a step, "move X Y" (screen pixels), "down", "up", "key VK"
# (a virtual-key code, pressed and released), "text STRING", "sleep MS",
# "copy STRING" (onto the clipboard), "paste FILE" (the clipboard's text, to FILE).
# Run hidden on the signed-in desktop (scripts/windows-vm.sh input); its
# window still takes the keys as it starts, so begin with a click.
Add-Type -TypeDefinition @"
using System;
using System.Runtime.InteropServices;
public static class In {
  [StructLayout(LayoutKind.Sequential)] struct MOUSEINPUT { public int dx, dy; public uint data, flags, time; public IntPtr extra; }
  [StructLayout(LayoutKind.Sequential)] struct KEYBDINPUT { public ushort vk, scan; public uint flags, time; public IntPtr extra; }
  [StructLayout(LayoutKind.Explicit)] struct U { [FieldOffset(0)] public MOUSEINPUT m; [FieldOffset(0)] public KEYBDINPUT k; }
  [StructLayout(LayoutKind.Sequential)] struct INPUT { public uint type; public U u; }
  [DllImport("user32.dll")] static extern uint SendInput(uint n, INPUT[] i, int size);
  [DllImport("user32.dll")] public static extern bool SetCursorPos(int x, int y);
  static void Send(INPUT i) { SendInput(1, new[] { i }, Marshal.SizeOf(typeof(INPUT))); }
  public static void Button(bool down) { var i = new INPUT { type = 0 }; i.u.m.flags = down ? 2u : 4u; Send(i); }
  public static void Key(ushort vk, bool up) { var i = new INPUT { type = 1 }; i.u.k.vk = vk; i.u.k.flags = up ? 2u : 0u; Send(i); }
  public static void Char(char c, bool up) { var i = new INPUT { type = 1 }; i.u.k.scan = c; i.u.k.flags = 4u | (up ? 2u : 0u); Send(i); }
}
"@
foreach ($step in Get-Content -Encoding UTF8 C:\src\input-steps.txt) {
  $p = "$step".Split(" ", 2)
  switch ($p[0]) {
    "move" { $xy = $p[1].Split(" "); [In]::SetCursorPos([int]$xy[0], [int]$xy[1]) | Out-Null }
    "down" { [In]::Button($true) }
    "up" { [In]::Button($false) }
    "key" { [In]::Key([uint16]$p[1], $false); [In]::Key([uint16]$p[1], $true) }
    "text" { foreach ($c in $p[1].ToCharArray()) { [In]::Char($c, $false); [In]::Char($c, $true) } }
    "sleep" { Start-Sleep -Milliseconds ([int]$p[1]) }
    "copy" { Set-Clipboard -Value $p[1] }
    "paste" { Get-Clipboard -Raw | Set-Content -Encoding utf8 -NoNewline $p[1] }
  }
  Start-Sleep -Milliseconds 40
}
