# Office fixtures (Windows, needs Microsoft Office): written once into crates/fixtures/static/
# and committed; `make-fixtures tests/fixtures docs` copies them into tests/fixtures/docs/.
#   powershell -ExecutionPolicy Bypass -File scripts\make-office-fixtures.ps1
# Protected files use the password "spindle". The macro document needs "Trust access to the
# VBA project object model" (Word > Options > Trust Center > Macro Settings) for this run
# only; without it that file is skipped.
$ErrorActionPreference = "Stop"
$dest = Join-Path $PSScriptRoot "..\crates\fixtures\static" | Resolve-Path
# Office saves straight to the cloud inside a OneDrive folder (`https://d.docs.live.net/...`):
# work in a local temp folder, copy at the end.
$out = Join-Path $env:TEMP "spindle-office-fixtures"
New-Item -ItemType Directory -Force $out | Out-Null
$hindi = [string]::Concat([char[]](0x0939, 0x093F, 0x0902, 0x0926, 0x0940))  # Hindi, without relying on this file's encoding

function Release($o) { if ($o) { [void][Runtime.InteropServices.Marshal]::ReleaseComObject($o) } }

# --- Word: report.docx (headings, list, table, Hindi), report.odt, letter.rtf, protected.docx
$w = New-Object -ComObject Word.Application
$w.Visible = $false; $w.DisplayAlerts = 0
try {
    $d = $w.Documents.Add()
    $r = $d.Content
    $r.Text = "Quarterly report"; $r.Style = -2  # wdStyleHeading1
    $r.InsertParagraphAfter()
    $p = $d.Paragraphs.Last.Range; $p.Text = "Summary in English and $hindi."; $p.Style = -1
    $p.InsertParagraphAfter()
    $p = $d.Paragraphs.Last.Range; $p.Text = "Details"; $p.Style = -3
    $p.InsertParagraphAfter()
    $t = $d.Tables.Add($d.Paragraphs.Last.Range, 3, 2)
    $t.Cell(1, 1).Range.Text = "Item"; $t.Cell(1, 2).Range.Text = "Qty"
    $t.Cell(2, 1).Range.Text = "Tea"; $t.Cell(2, 2).Range.Text = "2"
    $t.Cell(3, 1).Range.Text = $hindi; $t.Cell(3, 2).Range.Text = "5"
    $d.SaveAs2("$out\report.docx", 16)
    $d.SaveAs2("$out\report.odt", 23)
    $d.SaveAs2("$out\letter.rtf", 6)
    $d.SaveAs2("$out\protected.docx", 16, $false, "spindle")
    $d.Close(0)
    # Macro document: AutoOpen writes a marker next to itself; it must never run.
    try {
        $m = $w.Documents.Add()
        $m.Content.Text = "This document has an AutoOpen macro."
        $code = "Sub AutoOpen()`r`n  Open ActiveDocument.Path & ""\spindle-macro-ran.txt"" For Output As #1`r`n  Print #1, ""ran""`r`n  Close #1`r`nEnd Sub"
        $m.VBProject.VBComponents.Item(1).CodeModule.AddFromString($code)
        $m.SaveAs2("$out\macro.docm", 13)  # wdFormatXMLDocumentMacroEnabled
        $m.Close(0)
        "macro.docm written"
    } catch {
        "macro.docm skipped (allow VBA project access for this run): $($_.Exception.Message)"
        try { $m.Close(0) } catch {}
    }
} finally { $w.Quit(); Release $w }

# --- PowerPoint: deck.pptx (2 slides, Hindi), deck.odp, protected.pptx
$pp = New-Object -ComObject PowerPoint.Application
try {
    $pres = $pp.Presentations.Add(0)
    $s = $pres.Slides.Add(1, 1)
    $s.Shapes.Item(1).TextFrame.TextRange.Text = "Spindle"
    $s.Shapes.Item(2).TextFrame.TextRange.Text = "Slide one, $hindi"
    $s = $pres.Slides.Add(2, 2)
    $s.Shapes.Item(1).TextFrame.TextRange.Text = "Second"
    $s.Shapes.Item(2).TextFrame.TextRange.Text = "Point A`rPoint B"
    $pres.SaveAs("$out\deck.pptx", 24)
    $pres.SaveAs("$out\deck.odp", 35)
    $pres.Password = "spindle"
    $pres.SaveAs("$out\protected.pptx", 24)
    $pres.Close()
} finally { $pp.Quit(); Release $pp }

Copy-Item "$out\*" $dest -Force
Remove-Item -Recurse -Force $out
Get-ChildItem $dest | Select-Object Name, Length | Format-Table -AutoSize
