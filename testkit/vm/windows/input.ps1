# Mouse and keys on the VM's desktop, by SendInput, as a user's would come:
# each line of C:\src\input-steps.txt a step, "move X Y" (screen pixels, at any scale), "down", "up", "key VK"
# (a virtual-key code, pressed and released), "text STRING", "sleep MS",
# "copy STRING" (onto the clipboard), "paste FILE" (the clipboard's text, to FILE);
# by scan code (set 1, hex, "e0" first for extended keys, as a keyboard sends
# them): "press SC", "release SC", "tap SC"; "lock numlock|capslock on|off";
# "focus TITLE" (the window so titled to the front, with the keys);
# "layout KLID" (the keyboard layout, e.g. 00000407 German, for the window in front).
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
  public static void Right(bool down) { var i = new INPUT { type = 0 }; i.u.m.flags = down ? 8u : 16u; Send(i); }
  public static void Key(ushort vk, bool up) { var i = new INPUT { type = 1 }; i.u.k.vk = vk; i.u.k.flags = up ? 2u : 0u; Send(i); }
  [DllImport("user32.dll")] static extern short GetKeyState(int vk);
  public static void Scan(string sc, bool up) {
    var i = new INPUT { type = 1 };
    bool ext = sc.Length > 2 && sc.StartsWith("e0");
    i.u.k.scan = Convert.ToUInt16(ext ? sc.Substring(2) : sc, 16);
    i.u.k.flags = 8u | (ext ? 1u : 0u) | (up ? 2u : 0u);
    Send(i);
  }
  // A lock key as a keyboard sends it (Num Lock is an extended key: without
  // the flag it reads as Pause).
  static void LockKey(int vk, bool up) {
    var i = new INPUT { type = 1 };
    i.u.k.vk = (ushort)vk;
    i.u.k.scan = (ushort)(vk == 0x90 ? 0x45 : 0x3a);
    i.u.k.flags = (vk == 0x90 ? 1u : 0u) | (up ? 2u : 0u);
    Send(i);
  }
  public static void Lock(int vk, bool on) {
    if (((GetKeyState(vk) & 1) != 0) != on) { LockKey(vk, false); LockKey(vk, true); }
  }
  [DllImport("user32.dll")] static extern IntPtr LoadKeyboardLayout(string klid, uint flags);
  [DllImport("user32.dll")] static extern IntPtr GetForegroundWindow();
  [DllImport("user32.dll")] static extern bool PostMessage(IntPtr w, uint msg, IntPtr wp, IntPtr lp);
  // Loaded, then asked for by the window in front (WM_INPUTLANGCHANGEREQUEST),
  // as switching layouts on the language bar does.
  public static void Layout(string klid) {
    var hkl = LoadKeyboardLayout(klid, 1);
    PostMessage(GetForegroundWindow(), 0x50, IntPtr.Zero, hkl);
  }
  public static void Char(char c, bool up) { var i = new INPUT { type = 1 }; i.u.k.scan = c; i.u.k.flags = 4u | (up ? 2u : 0u); Send(i); }
  [DllImport("user32.dll")] public static extern IntPtr SetThreadDpiAwarenessContext(IntPtr context);
}
"@
# Per-monitor aware (V2), so "move X Y" is the screen's pixels at any scale
# (a DPI-unaware script's are scaled).
[In]::SetThreadDpiAwarenessContext([IntPtr](-4)) | Out-Null
foreach ($step in Get-Content -Encoding UTF8 C:\src\input-steps.txt) {
  $p = "$step".Split(" ", 2)
  switch ($p[0]) {
    "move" { $xy = $p[1].Split(" "); [In]::SetCursorPos([int]$xy[0], [int]$xy[1]) | Out-Null }
    "down" { [In]::Button($true) }
    "up" { [In]::Button($false) }
    "right" { [In]::Right($true); [In]::Right($false) }
    "key" { [In]::Key([uint16]$p[1], $false); [In]::Key([uint16]$p[1], $true) }
    "text" { foreach ($c in $p[1].ToCharArray()) { [In]::Char($c, $false); [In]::Char($c, $true) } }
    "press" { [In]::Scan($p[1], $false) }
    "release" { [In]::Scan($p[1], $true) }
    "tap" { [In]::Scan($p[1], $false); [In]::Scan($p[1], $true) }
    "lock" { $l = $p[1].Split(" "); [In]::Lock($(if ($l[0] -eq "numlock") { 0x90 } else { 0x14 }), $l[1] -eq "on") }
    "layout" { [In]::Layout($p[1]) }
    "focus" { (New-Object -ComObject WScript.Shell).AppActivate($p[1]) | Out-Null }
    "sleep" { Start-Sleep -Milliseconds ([int]$p[1]) }
    "copy" { Set-Clipboard -Value $p[1] }
    "paste" { Get-Clipboard -Raw | Set-Content -Encoding utf8 -NoNewline $p[1] }
  }
  Start-Sleep -Milliseconds 40
}
