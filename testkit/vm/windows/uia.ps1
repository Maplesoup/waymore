# What a screen reader sees of a window, through UI Automation (as Narrator
# and NVDA read it): the window's tree, and the live-region changes it
# raises meanwhile (announcements). Run on the desktop by
# scripts/windows-vm.sh uia; its arguments in C:\src\uia-args.txt (the
# window's name, then how long to listen, in ms), its answer in
# C:\src\uia.txt.
Add-Type -AssemblyName UIAutomationClient, UIAutomationTypes
$refs = [System.Windows.Automation.AutomationElement].Assembly.Location, [System.Windows.Automation.ControlType].Assembly.Location
Add-Type -ReferencedAssemblies $refs -TypeDefinition @"
using System;
using System.Collections.Generic;
using System.Threading;
using System.Windows.Automation;

public static class Uia {
    static List<string> lines = new List<string>();

    static void Dump(AutomationElement e, int depth) {
        var c = e.Current;
        string state = c.HasKeyboardFocus ? " focused" : "";
        lines.Add(new string(' ', depth * 2) + c.ControlType.ProgrammaticName.Replace("ControlType.", "") + " \"" + c.Name + "\"" + state);
        var w = TreeWalker.RawViewWalker;
        for (var ch = w.GetFirstChild(e); ch != null; ch = w.GetNextSibling(ch)) Dump(ch, depth + 1);
    }

    public static string Run(string name, int listen) {
        var cond = new PropertyCondition(AutomationElement.NameProperty, name);
        AutomationElement win = null;
        for (int i = 0; i < 50 && win == null; i++) {
            win = AutomationElement.RootElement.FindFirst(TreeScope.Children, cond);
            if (win == null) Thread.Sleep(200);
        }
        if (win == null) return "no window named " + name;
        // The first look starts the viewer's screen reader mode: the
        // session's tree comes after.
        Dump(win, 0);
        lines.Clear();
        Thread.Sleep(2000);
        var heard = new List<string>();
        // UIA_LiveRegionChangedEventId.
        AutomationEventHandler h = (s, a) => {
            try { var n = ((AutomationElement)s).Current.Name; lock (heard) heard.Add(n); } catch (Exception) {}
        };
        if (listen > 0) Automation.AddAutomationEventHandler(AutomationEvent.LookupById(20024), win, TreeScope.Subtree, h);
        Dump(win, 0);
        if (listen > 0) {
            Thread.Sleep(listen);
            Automation.RemoveAllEventHandlers();
            lock (heard) foreach (var n in heard) lines.Add("live: " + n);
        }
        return string.Join("\r\n", lines);
    }
}
"@
$a = Get-Content -Encoding UTF8 C:\src\uia-args.txt
$listen = 0
if ($a.Count -gt 1) { $listen = [int]$a[1] }
[IO.File]::WriteAllText("C:\src\uia.txt", [Uia]::Run($a[0], $listen), [Text.Encoding]::UTF8)
