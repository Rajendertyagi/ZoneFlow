# ZoneFlow native UI audit: drives the real window through UI Automation,
# checks for zero-size controls, suspicious sibling overlaps and partially
# clipped controls, and captures one PNG per top-level view.
#
# Usage:
#   powershell -ExecutionPolicy Bypass -File tests-ui/uia-audit.ps1
#   powershell -ExecutionPolicy Bypass -File tests-ui/uia-audit.ps1 -Exe target\debug\screenlayout.exe
#
# Exit code 0 = audit passed, 1 = failures (printed at the end).
param(
    [string]$Exe = "target\release\screenlayout.exe",
    [string]$OutDir = "$env:TEMP\zoneflow-ui-audit"
)

$ErrorActionPreference = 'Stop'
Add-Type -AssemblyName UIAutomationClient
Add-Type -AssemblyName UIAutomationTypes
Add-Type -AssemblyName System.Drawing

Add-Type @"
using System;
using System.Runtime.InteropServices;
public class ZfWin32 {
    [StructLayout(LayoutKind.Sequential)]
    public struct RECT { public int Left, Top, Right, Bottom; }
    [DllImport("user32.dll")] public static extern bool GetWindowRect(IntPtr hWnd, out RECT r);
    [DllImport("user32.dll")] public static extern bool SetForegroundWindow(IntPtr hWnd);
    [DllImport("user32.dll")] public static extern bool ShowWindow(IntPtr hWnd, int cmd);
}
"@

$Exe = (Resolve-Path $Exe).Path
New-Item -ItemType Directory -Force -Path $OutDir | Out-Null

# One instance only: anything already running would hold the hotkeys and the
# single-instance mutex.
Get-Process screenlayout -ErrorAction SilentlyContinue | Stop-Process -Force
Start-Sleep -Milliseconds 400

$proc = Start-Process $Exe -PassThru

try {
$root = [System.Windows.Automation.AutomationElement]::RootElement
$pidCond = New-Object System.Windows.Automation.PropertyCondition(
    [System.Windows.Automation.AutomationElement]::ProcessIdProperty, $proc.Id)

$win = $null
for ($i = 0; $i -lt 30 -and -not $win; $i++) {
    Start-Sleep -Milliseconds 500
    $cands = $root.FindAll([System.Windows.Automation.TreeScope]::Children, $pidCond)
    foreach ($c in $cands) {
        $r = $c.Current.BoundingRectangle
        if ($r.Width -gt 200 -and $r.Height -gt 100) { $win = $c; break }
    }
}
if (-not $win) {
    Stop-Process -Id $proc.Id -Force -ErrorAction SilentlyContinue
    throw "ZoneFlow window did not appear"
}

[ZfWin32]::ShowWindow($win.Current.NativeWindowHandle, 5) | Out-Null
[ZfWin32]::SetForegroundWindow($win.Current.NativeWindowHandle) | Out-Null
Start-Sleep -Milliseconds 600

# AccessKit builds the tree lazily when the first UIA client connects; the
# first query can come back empty. Warm it up before asserting anything.
$warm = 0
for ($i = 0; $i -lt 20; $i++) {
    $warm = $win.FindAll(
        [System.Windows.Automation.TreeScope]::Descendants,
        [System.Windows.Automation.Condition]::TrueCondition
    ).Count
    if ($warm -gt 0) { break }
    Start-Sleep -Milliseconds 500
}
if ($warm -eq 0) { throw "accessibility tree stayed empty" }

$failures = New-Object System.Collections.Generic.List[string]
$warnings = New-Object System.Collections.Generic.List[string]

function Activate-Element([string]$name) {
    $cond = New-Object System.Windows.Automation.PropertyCondition(
        [System.Windows.Automation.AutomationElement]::NameProperty, $name)
    $button = $null
    for ($i = 0; $i -lt 8 -and -not $button; $i++) {
        $button = $win.FindFirst([System.Windows.Automation.TreeScope]::Descendants, $cond)
        if (-not $button) { Start-Sleep -Milliseconds 300 }
    }
    if (-not $button) { throw "button not found: $name" }
    # Tabs expose SelectionItemPattern, not InvokePattern (Task 7.5
    # TabBar); buttons expose InvokePattern. Try in order, non-throwing.
    $pattern = $null
    if ($button.TryGetCurrentPattern([System.Windows.Automation.InvokePattern]::Pattern, [ref]$pattern)) {
        Write-Host "activate '$name' via InvokePattern"
        $pattern.Invoke()
    } elseif ($button.TryGetCurrentPattern([System.Windows.Automation.SelectionItemPattern]::Pattern, [ref]$pattern)) {
        Write-Host "activate '$name' via SelectionItemPattern"
        $pattern.Select()
    } elseif ($button.TryGetCurrentPattern([System.Windows.Automation.TogglePattern]::Pattern, [ref]$pattern)) {
        Write-Host "activate '$name' via TogglePattern"
        $pattern.Toggle()
    } else {
        throw "no activatable pattern on: $name"
    }
    Start-Sleep -Milliseconds 900
}

# Depth-first walk returning (element, depth, ancestorRects) triples via
# the Control view. Ancestor rects let the overlap check recognise
# scroll-clipped content (layout bounds beyond a scroll viewport).
function Get-Tree {
    $items = New-Object System.Collections.Generic.List[object]
    $stack = New-Object System.Collections.Stack
    $stack.Push(@($win, 0, @()))
    while ($stack.Count -gt 0) {
        $pair = $stack.Pop()
        $el = $pair[0]; $depth = $pair[1]; $ancestors = $pair[2]
        $items.Add(@($el, $depth, $ancestors)) | Out-Null
        $childAncestors = @($ancestors) + @(Rect-Of $el)
        $child = [System.Windows.Automation.TreeWalker]::ControlViewWalker.GetFirstChild($el)
        $kids = New-Object System.Collections.Generic.List[object]
        while ($child) {
            $kids.Add($child) | Out-Null
            $child = [System.Windows.Automation.TreeWalker]::ControlViewWalker.GetNextSibling($child)
        }
        for ($k = $kids.Count - 1; $k -ge 0; $k--) { $stack.Push(@($kids[$k], $depth + 1, $childAncestors)) }
    }
    return $items
}

function Rect-Of($el) { return $el.Current.BoundingRectangle }
function Test-Clipped($ancestorRects, $r) {
    foreach ($pr in $ancestorRects) {
        if ($r.Left -lt $pr.Left -or $r.Top -lt $pr.Top -or
            $r.Right -gt $pr.Right -or $r.Bottom -gt $pr.Bottom) { return $true }
    }
    return $false
}
function Area($r) { if ($r.Width -le 0 -or $r.Height -le 0) { return 0 } return $r.Width * $r.Height }
function Intersect-Area($a, $b) {
    $l = [Math]::Max($a.Left, $b.Left); $t = [Math]::Max($a.Top, $b.Top)
    $r = [Math]::Min($a.Right, $b.Right); $b2 = [Math]::Min($a.Bottom, $b.Bottom)
    if ($r -le $l -or $b2 -le $t) { return 0 }
    return ($r - $l) * ($b2 - $t)
}

function Capture-Window([string]$path) {
    $rect = New-Object ZfWin32+RECT
    [ZfWin32]::GetWindowRect($win.Current.NativeWindowHandle, [ref]$rect) | Out-Null
    $w = $rect.Right - $rect.Left
    $h = $rect.Bottom - $rect.Top
    $bmp = New-Object System.Drawing.Bitmap $w, $h
    $g = [System.Drawing.Graphics]::FromImage($bmp)
    $g.CopyFromScreen($rect.Left, $rect.Top, 0, 0, $bmp.Size)
    $bmp.Save($path, [System.Drawing.Imaging.ImageFormat]::Png)
    $g.Dispose(); $bmp.Dispose()
}

$views = @(
    @{ Button = 'Home'; File = 'home.png' },
    @{ Button = 'Editor'; File = 'editor.png' },
    @{ Button = 'Hotkeys'; File = 'hotkeys.png' },
    @{ Button = 'Settings'; File = 'settings.png' }
)
$shots = New-Object System.Collections.Generic.List[string]

foreach ($view in $views) {
    Activate-Element $view.Button
    $windowRect = Rect-Of $win
    $tree = Get-Tree

    foreach ($entry in $tree) {
        $el = $entry[0]; $depth = $entry[1]
        if ($depth -eq 0) { continue }
        $name = $el.Current.Name
        $type = $el.Current.ControlType.ProgrammaticName -replace 'ControlType\.', ''
        $r = Rect-Of $el
        $label = "$($view.Button): $type '$name'"

        if ($name -and $el.Current.ControlType -ne [System.Windows.Automation.ControlType]::Window) {
            if ($r.Width -le 0 -or $r.Height -le 0) {
                $failures.Add("$label has zero size") | Out-Null
            }
        }

        if ($r.Width -gt 0 -and $r.Height -gt 0) {
            $inside = $r.Left -ge $windowRect.Left -and $r.Top -ge $windowRect.Top -and
                      $r.Right -le $windowRect.Right -and $r.Bottom -le $windowRect.Bottom
            $intersects = (Intersect-Area $r $windowRect) -gt 0
            if (-not $inside -and $intersects) {
                $warnings.Add("$label is partially clipped by the window") | Out-Null
            }
        }
    }

    # Sibling overlap: two controls in the same container must not share a
    # significant area (parent/child nesting is not compared).
    $ancestorMap = @{}
    foreach ($e in $tree) { $ancestorMap[($e[0].Current.RuntimeId -join ',')] = $e[2] }
    foreach ($entry in $tree) {
        $parent = $entry[0]
        $siblings = New-Object System.Collections.Generic.List[object]
        $child = [System.Windows.Automation.TreeWalker]::ControlViewWalker.GetFirstChild($parent)
        while ($child) {
            if ($child.Current.Name) { $siblings.Add($child) | Out-Null }
            $child = [System.Windows.Automation.TreeWalker]::ControlViewWalker.GetNextSibling($child)
        }
        for ($i = 0; $i -lt $siblings.Count; $i++) {
            for ($j = $i + 1; $j -lt $siblings.Count; $j++) {
                $a = $siblings[$i]; $b = $siblings[$j]
                $ra = Rect-Of $a; $rb = Rect-Of $b
                $ia = Area $ra; $ib = Area $rb
                if ($ia -eq 0 -or $ib -eq 0) { continue }
                # UIA reports layout bounds for scroll-clipped content:
                # rows below a scroll viewport extend past their scroll
                # container's rect but are not painted there. Skip pairs
                # involving clipped elements (visible ones still checked).
                $aAnc = $ancestorMap[($a.Current.RuntimeId -join ',')]
                $bAnc = $ancestorMap[($b.Current.RuntimeId -join ',')]
                if ((Test-Clipped $aAnc $ra) -or (Test-Clipped $bAnc $rb)) { continue }
                $overlap = Intersect-Area $ra $rb
                if ($overlap -gt 0.25 * [Math]::Min($ia, $ib)) {
                    $failures.Add(
                        "$($view.Button): overlap '$($a.Current.Name)' [$($ra.X),$($ra.Y) $($ra.Width)x$($ra.Height)] and '$($b.Current.Name)' [$($rb.X),$($rb.Y) $($rb.Width)x$($rb.Height)]") | Out-Null
                }
            }
        }
    }

    $shot = Join-Path $OutDir $view.File
    Capture-Window $shot
    $shots.Add($shot) | Out-Null
}

} finally {
    Stop-Process -Id $proc.Id -Force -ErrorAction SilentlyContinue
    Start-Sleep -Milliseconds 300
}

"=== UI audit: $($views.Count) views ==="
foreach ($s in $shots) { "screenshot: $s" }
"failures: $($failures.Count)"
foreach ($f in $failures) { "  FAIL $f" }
"warnings: $($warnings.Count)"
foreach ($w in $warnings) { "  WARN $w" }

if ($failures.Count -gt 0) { exit 1 }
exit 0
