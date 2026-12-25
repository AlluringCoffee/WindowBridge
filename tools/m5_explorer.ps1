# Read-only Explorer helpers for M5 (Shell.Application COM + UI Automation). Never sends input.
# -Op find   -Path <dir>            -> {"hwnd":N,"url":...} of the Explorer window showing <dir>
# -Op items  -Hwnd N                -> {"items":[{"name","left","top","right","bottom"}]}  (UIA list items, screen px)
# -Op selected -Hwnd N              -> {"selected":["C:\..."],"url":...}
param([string]$Op, [string]$Path = "", [long]$Hwnd = 0)
$ErrorActionPreference = 'Stop'
function Find-Window([long]$h) {
    $sh = New-Object -ComObject Shell.Application
    foreach ($w in $sh.Windows()) { try { if ([long]$w.HWND -eq $h) { return $w } } catch {} }
    return $null
}
if ($Op -eq 'find') {
    $want = ([System.Uri]("file:///" + ($Path.Replace([string][char]92, '/')))).AbsoluteUri.TrimEnd('/')
    $sh = New-Object -ComObject Shell.Application
    foreach ($w in $sh.Windows()) {
        try {
            $u = [string]$w.LocationURL
            if ($u.TrimEnd('/') -ieq $want) { @{ hwnd = [long]$w.HWND; url = $u } | ConvertTo-Json -Compress; exit 0 }
        } catch {}
    }
    @{ hwnd = 0 } | ConvertTo-Json -Compress; exit 0
}
if ($Op -eq 'selected') {
    $w = Find-Window $Hwnd
    if (-not $w) { @{ error = 'window not found' } | ConvertTo-Json -Compress; exit 0 }
    $sel = @(); foreach ($i in $w.Document.SelectedItems()) { $sel += [string]$i.Path }
    @{ selected = $sel; url = [string]$w.LocationURL } | ConvertTo-Json -Compress; exit 0
}
if ($Op -eq 'items') {
    Add-Type -AssemblyName UIAutomationClient, UIAutomationTypes
    $root = [System.Windows.Automation.AutomationElement]::FromHandle([IntPtr]$Hwnd)
    $cond = New-Object System.Windows.Automation.PropertyCondition([System.Windows.Automation.AutomationElement]::ControlTypeProperty, [System.Windows.Automation.ControlType]::ListItem)
    $out = @()
    foreach ($e in $root.FindAll([System.Windows.Automation.TreeScope]::Descendants, $cond)) {
        $r = $e.Current.BoundingRectangle
        if ($r.IsEmpty) { continue }
        $out += @{ name = $e.Current.Name; left = [int]$r.Left; top = [int]$r.Top; right = [int]$r.Right; bottom = [int]$r.Bottom }
    }
    @{ items = $out } | ConvertTo-Json -Compress -Depth 4; exit 0
}
@{ error = "unknown op" } | ConvertTo-Json -Compress
