# Windows' clipboard, set or read on the VM's desktop (the clipboard is the
# desktop's: an SSH session has its own). Run by scripts/windows-vm.sh clip
# with one step in C:\src\clip-args.txt; what it read goes to C:\src\clip.txt.
#
#   text T    sets text
#   html      sets HTML (a fragment, with its CF_HTML header) and text
#   bitmap    sets a 4 by 2 image as a bitmap only (as Paint copies)
#   png       sets the same image as "PNG" only (as browsers add)
#   dump      what's there: formats, text, HTML's fragment, images' pixels
Add-Type -AssemblyName System.Windows.Forms, System.Drawing
$ErrorActionPreference = "Stop"
$step = (Get-Content -Encoding UTF8 C:\src\clip-args.txt | Select-Object -First 1)
$out = New-Object System.Collections.Generic.List[string]

function Image {
  $b = New-Object System.Drawing.Bitmap 4, 2
  $px = @(@(255, 0, 0), @(0, 255, 0), @(0, 0, 255), @(255, 255, 255), @(0, 0, 0), @(128, 128, 128), @(255, 255, 0), @(0, 255, 255))
  for ($i = 0; $i -lt 8; $i++) { $b.SetPixel($i % 4, [math]::Floor($i / 4), [System.Drawing.Color]::FromArgb(255, $px[$i][0], $px[$i][1], $px[$i][2])) }
  $b
}
function Pixels($img) {
  $b = New-Object System.Drawing.Bitmap $img
  $p = for ($y = 0; $y -lt [math]::Min($b.Height, 2); $y++) { for ($x = 0; $x -lt [math]::Min($b.Width, 4); $x++) { $c = $b.GetPixel($x, $y); "{0},{1},{2},{3}" -f $c.R, $c.G, $c.B, $c.A } }
  "{0}x{1} {2}" -f $b.Width, $b.Height, ($p -join " ")
}

switch -regex ($step) {
  '^text (.*)' { [System.Windows.Forms.Clipboard]::SetText($Matches[1]) }
  '^html' {
    $frag = "<b>copied</b> on <i>Windows</i>"
    $pre = "<html><body><!--StartFragment-->"; $post = "<!--EndFragment--></body></html>"
    $fmt = "Version:0.9`r`nStartHTML:{0:D10}`r`nEndHTML:{1:D10}`r`nStartFragment:{2:D10}`r`nEndFragment:{3:D10}`r`n"
    $hlen = ($fmt -f 0, 0, 0, 0).Length
    $doc = ($fmt -f $hlen, ($hlen + $pre.Length + $frag.Length + $post.Length), ($hlen + $pre.Length), ($hlen + $pre.Length + $frag.Length)) + $pre + $frag + $post
    $d = New-Object System.Windows.Forms.DataObject
    $d.SetData("HTML Format", (New-Object IO.MemoryStream (, [Text.Encoding]::UTF8.GetBytes($doc))))
    $d.SetText("copied on Windows")
    [System.Windows.Forms.Clipboard]::SetDataObject($d, $true)
  }
  '^bitmap' { [System.Windows.Forms.Clipboard]::SetImage((Image)) }
  '^png' {
    $s = New-Object IO.MemoryStream; (Image).Save($s, [System.Drawing.Imaging.ImageFormat]::Png)
    $d = New-Object System.Windows.Forms.DataObject; $d.SetData("PNG", $s)
    [System.Windows.Forms.Clipboard]::SetDataObject($d, $true)
  }
  '^dump' {
    $d = [System.Windows.Forms.Clipboard]::GetDataObject()
    $out.Add("formats: " + ($d.GetFormats() -join ", "))
    if ($d.GetDataPresent("UnicodeText")) { $out.Add("text: " + $d.GetData("UnicodeText")) }
    if ($d.GetDataPresent("HTML Format")) {
      $h = $d.GetData("HTML Format")
      if ($h -is [IO.Stream]) { $h = (New-Object IO.StreamReader $h).ReadToEnd() }
      $m = [regex]::Match($h, '(?s)<!--StartFragment-->(.*)<!--EndFragment-->')
      $out.Add("html: " + $m.Groups[1].Value)
    }
    if ($d.GetDataPresent("PNG")) { $out.Add("png: " + (Pixels ([System.Drawing.Image]::FromStream($d.GetData("PNG"))))) }
    if ($d.GetDataPresent("Bitmap")) { $out.Add("bitmap: " + (Pixels $d.GetData("Bitmap"))) }
  }
}
[IO.File]::WriteAllLines("C:\src\clip.txt", [string[]]$out)
