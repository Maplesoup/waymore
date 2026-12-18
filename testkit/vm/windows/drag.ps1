# A Windows program's drags, for the Windows viewer's (scripts/windows-vm.sh
# drag): a window "Windows drags" at screen (900, 100), 480 by 200, whose
# first quarter drags "dragged from Windows" as text and HTML, whose second
# drags the file C:\src\drag-file.txt, and whose right half takes drops of
# text, HTML and files. Each step is a line of C:\src\drag.txt. It closes
# itself after five minutes.
Add-Type -AssemblyName System.Windows.Forms, System.Drawing
$log = "C:\src\drag.txt"
Set-Content -Encoding UTF8 $log "started"
function Say($line) { Add-Content -Encoding UTF8 $log $line }
Set-Content -Encoding UTF8 C:\src\drag-file.txt "a file dragged from Windows"

$form = New-Object Windows.Forms.Form
$form.Text = "Windows drags"
$form.StartPosition = "Manual"
$form.Location = New-Object Drawing.Point(900, 100)
$form.ClientSize = New-Object Drawing.Size(480, 200)
$form.TopMost = $true
$form.AllowDrop = $true
$form.Add_Paint({
  param($s, $e)
  $e.Graphics.FillRectangle([Drawing.Brushes]::SteelBlue, 0, 0, 120, 200)
  $e.Graphics.FillRectangle([Drawing.Brushes]::Goldenrod, 120, 0, 120, 200)
  $e.Graphics.FillRectangle([Drawing.Brushes]::SeaGreen, 240, 0, 240, 200)
})

# CF_HTML, its offsets counted in UTF-8 (as the format says).
function CfHtml($fragment) {
  $before = "<html><body><!--StartFragment-->"
  $after = "<!--EndFragment--></body></html>"
  $head = "Version:0.9`r`nStartHTML:{0:D10}`r`nEndHTML:{1:D10}`r`nStartFragment:{2:D10}`r`nEndFragment:{3:D10}`r`n"
  $headLen = ($head -f 0, 0, 0, 0).Length
  $utf8 = [Text.Encoding]::UTF8
  $sf = $headLen + $utf8.GetByteCount($before)
  $ef = $sf + $utf8.GetByteCount($fragment)
  $eh = $ef + $utf8.GetByteCount($after)
  ($head -f $headLen, $eh, $sf, $ef) + $before + $fragment + $after
}

$script:pressed = $null
$form.Add_MouseDown({ param($s, $e) if ($e.X -lt 240) { $script:pressed = $e.Location } })
$form.Add_MouseUp({ $script:pressed = $null })
$form.Add_MouseMove({
  param($s, $e)
  if ($null -eq $script:pressed) { return }
  if ([Math]::Abs($e.X - $script:pressed.X) + [Math]::Abs($e.Y - $script:pressed.Y) -lt 6) { return }
  $data = New-Object Windows.Forms.DataObject
  if ($script:pressed.X -lt 120) {
    $data.SetData([Windows.Forms.DataFormats]::UnicodeText, "dragged from Windows")
    $data.SetData([Windows.Forms.DataFormats]::Html, (CfHtml "<b>dragged</b> from Windows"))
    Say "dragging text"
  } else {
    $files = New-Object Collections.Specialized.StringCollection
    [void]$files.Add("C:\src\drag-file.txt")
    $data.SetFileDropList($files)
    Say "dragging a file"
  }
  $script:pressed = $null
  $effect = $form.DoDragDrop($data, [Windows.Forms.DragDropEffects]::Copy -bor [Windows.Forms.DragDropEffects]::Move)
  Say "drag ended: $effect"
})

$script:entered = $false
$form.Add_DragEnter({
  param($s, $e)
  $p = $form.PointToClient((New-Object Drawing.Point($e.X, $e.Y)))
  if ($p.X -lt 240) { $e.Effect = "None"; return }
  $e.Effect = "Copy"
  Say ("drag entered: " + (($e.Data.GetFormats() | Where-Object { $_ -in "UnicodeText", "HTML Format", "FileDrop" }) -join " "))
})
$form.Add_DragOver({
  param($s, $e)
  $p = $form.PointToClient((New-Object Drawing.Point($e.X, $e.Y)))
  $e.Effect = $(if ($p.X -lt 240) { "None" } else { "Copy" })
})
$form.Add_DragDrop({
  param($s, $e)
  $text = $e.Data.GetData([Windows.Forms.DataFormats]::UnicodeText)
  Say "dropped text: $text"
  $html = $e.Data.GetData([Windows.Forms.DataFormats]::Html)
  if ($html) {
    $m = [regex]::Match([string]$html, "<!--StartFragment-->(.*)<!--EndFragment-->")
    Say ("dropped html: " + $m.Groups[1].Value)
  }
  # Files (the session's are the viewer's copies, draft 48): each path,
  # and each file under it with its size and SHA-256.
  $files = $e.Data.GetData([Windows.Forms.DataFormats]::FileDrop)
  foreach ($p in @($files)) {
    if (-not $p) { continue }
    Say "dropped file: $p"
    Get-ChildItem -Recurse -File -LiteralPath $p | ForEach-Object {
      $hash = (Get-FileHash -Algorithm SHA256 -LiteralPath $_.FullName).Hash.ToLower()
      Say "  $($_.Name) $($_.Length) $hash"
    }
  }
})

$timer = New-Object Windows.Forms.Timer
$timer.Interval = 300000
$timer.Add_Tick({ $form.Close() })
$timer.Start()
[void]$form.ShowDialog()
Say "closed"
