#Requires -Version 7.4
# Exercises the real WinUI event sequence in a private profile. No model is called.
param([Parameter(Mandatory)][string]$Desktop)
$ErrorActionPreference = 'Stop'
. "$PSScriptRoot/fixture-window.ps1"
. "$PSScriptRoot/verify-preview.ps1"
Add-Type -AssemblyName UIAutomationClient, UIAutomationTypes, WindowsBase
$exe = (Resolve-Path -LiteralPath $Desktop).Path
if ([IO.Path]::GetFileName($exe) -ne 'coevon-desktop.exe') { throw 'Expected coevon-desktop.exe' }
foreach ($binary in 'coevon.exe', 'coevon-host.exe') {
    if (!(Test-Path -LiteralPath (Join-Path (Split-Path -Parent $exe) $binary) -PathType Leaf)) {
        throw "Missing $binary"
    }
}
$work = [IO.Directory]::CreateTempSubdirectory('coevon-window-').FullName
$map = Join-Path $work 'default/docs/arch-map.json'
$profileFile = Join-Path $work 'state/workspace.json'
foreach ($folder in 'default/docs', 'second', 'third', 'codex', 'state') {
    [void][IO.Directory]::CreateDirectory((Join-Path $work $folder))
}
foreach ($checkout in 'default', 'second', 'third') {
    $dir = Join-Path $work $checkout
    git init -q -b main $dir
    if ($LASTEXITCODE) { throw "Could not initialize $dir" }
    [IO.File]::WriteAllText((Join-Path $dir 'orders.py'), "def orders(): pass")
}
@{
    schema = 2; project = 'Orders'; root = '.'; start = 'A1'
    stages = @(@{ id = 'A'; name = 'Checkout'; main = $true; nodes = @(
        @{ id = 'A1'; title = 'Orders'; what = 'Read orders'; code = @('orders.py') }
        @{ id = 'A2'; title = 'Returns'; what = 'Read returns'; code = @('orders.py') }
    ) })
    modules = @(@{ id = 'service'; name = 'Service'; group = 'Backend'; kind = 'internal' })
} | ConvertTo-Json -Depth 10 | Set-Content -LiteralPath $map -Encoding utf8NoBOM
$settings = @{
    CODEX_HOME = "$work/codex"; COEVON_HOME = "$work/home"
    ARCHMAP_LANGUAGE = 'en'; ARCHMAP_DESKTOP_STATE = $profileFile
    ARCHMAP_DATA_DIR = "$work/data"; ARCHMAP_LEGACY_DATA_DIR = "$work/legacy"
    ARCHMAP_ACTIVITY_ROOT = "$work/activity"; ARCHMAP_TASK_ROOT = "$work/tasks"
    ARCHMAP_HOST = $null; ARCHMAP_CLI = $null; ARCHMAP_EXTENSIONS = $null
    ARCHMAP_TASK_REPO = $null; ARCHMAP_TASK_MAP = $null
}
$ae = [System.Windows.Automation.AutomationElement]
$desc = [System.Windows.Automation.TreeScope]::Descendants
$invoke = [System.Windows.Automation.InvokePattern]::Pattern
$value = [System.Windows.Automation.ValuePattern]::Pattern

"Private window fixture $work"
# Launch with settings that older versions could leave behind. Minimize
# before doing any UI Automation, while WinUI may still be starting up.
function Test-WindowPlacement([string]$Saved, [switch]$Maximize) {
    $profile = $settings.Clone()
    $profile.ARCHMAP_DESKTOP_STATE = "$work/placement/workspace.json"
    $folder = [IO.Directory]::CreateDirectory("$work/placement/window").FullName
    $file = Join-Path $folder 'window.json'
    [IO.File]::WriteAllText($file, $Saved)
    $selection = if ($Maximize) { 'A2--A1' } else { 'A2--service' }
    $expected = if ($Maximize) { 'A1,A2' } else { 'A1' }
    $app = Start-Process -FilePath $exe -Environment $profile -WindowStyle Hidden -PassThru -ArgumentList @(
        '--map', """$map""", '--view', 'graph', '--size', '1080x720', '--select', $selection)
    $handle = [IntPtr]::Zero
    try {
        $handle = Wait-CoevonWindow $app $exe ([DateTime]::UtcNow.AddSeconds(16)) ''
        if ($Maximize) {
            [void][CoevonFixtureWindow]::ShowWindowAsync($handle, 3)
            $until = [DateTime]::UtcNow.AddSeconds(5)
            while (!$app.HasExited -and ![CoevonFixtureWindow]::IsZoomed($handle) -and [DateTime]::UtcNow -lt $until) {
                Start-Sleep -Milliseconds 20
            }
            if (![CoevonFixtureWindow]::IsZoomed($handle)) { throw 'Did not maximize' }
        }
        [void][CoevonFixtureWindow]::ShowWindowAsync($handle, 6)
        $until = [DateTime]::UtcNow.AddSeconds(5)
        while (!$app.HasExited -and ![CoevonFixtureWindow]::IsIconic($handle) -and [DateTime]::UtcNow -lt $until) {
            Start-Sleep -Milliseconds 20
        }
        if (![CoevonFixtureWindow]::IsIconic($handle)) { throw 'Did not minimize' }
        $null = Wait-CoevonWindow $app $exe ([DateTime]::UtcNow.AddSeconds(16)) 'Orders'
        if (![CoevonFixtureWindow]::IsIconic($handle) -or ![CoevonFixtureWindow]::Close($handle, $app.Id) -or
            !$app.WaitForExit(10000) -or $app.ExitCode -ne 0) { throw "Close while minimized failed in $work" }
        $outcome = Get-Content -LiteralPath $file -Raw | ConvertFrom-Json
        if ($outcome.w -lt 760 -or $outcome.h -lt 520 -or $outcome.max -ne $Maximize.IsPresent) {
            throw "Incorrect restore size or maximize flag in $file"
        }
        if (Test-Path -LiteralPath "$folder/app-error.log") { throw "WinUI error in $folder" }
        # A module cannot end a range of steps. A reversed pair of steps can.
        $view = Get-ChildItem "$folder/maps" -File -Filter '*.json' | Get-Content -Raw | ConvertFrom-Json
        if (($view.sel -join ',') -cne $expected) { throw "Wrong selection for $selection" }
        "PASS minimized close preserved $($outcome.w)x$($outcome.h) maximized=$($outcome.max), selection $expected"
    } finally {
        if (!$app.HasExited -and $app.Path -eq $exe) {
            [void][CoevonFixtureWindow]::Close($handle, $app.Id)
            if (!$app.WaitForExit(6000) -and !$app.HasExited -and $app.Path -eq $exe) {
                $app.Kill($true)
                $app.WaitForExit()
            }
        }
    }
}
Test-WindowPlacement '{"w":159,"h":27,"max":false}'
Test-WindowPlacement '[]' -Maximize

# The first-run welcome screen does not load a map. A preview must still
# finish. Reject invalid dimensions without replacing any existing output.
$preview = $settings.Clone()
$preview.ARCHMAP_DESKTOP_STATE = "$work/preview/workspace.json"
$preview.ARCHMAP_SHOT_DELAY = '1200'
$picture = "$work/first-run.png"
foreach ($size in '1200x800', '0x800', '-1x400', 'bad', '2147483647x50', '12000x12000') {
    $argsList = @('--shot', """$picture""", '--size', $size)
    $app = Start-Process -FilePath $exe -Environment $preview -WindowStyle Hidden -PassThru -ArgumentList $argsList
    try {
        if (!$app.WaitForExit(15000)) { throw "Preview timed out at $size in $work" }
        if ($size -eq '1200x800') {
            if ($app.ExitCode -ne 0) { throw 'Could not render the welcome screen' }
            Assert-CoevonPreview $picture
            $digest = (Get-FileHash -LiteralPath $picture).Hash
            [IO.File]::WriteAllText("$picture.error.txt", 'existing file')
        } elseif ($app.ExitCode -ne 1 -or (Get-FileHash -LiteralPath $picture).Hash -cne $digest -or
            [IO.File]::ReadAllText("$picture.error.txt") -cne 'existing file') {
            throw "Invalid size $size returned success or overwrote an existing file"
        }
    } finally {
        if (!$app.HasExited -and $app.Path -eq $exe) {
            $app.Kill($true)
            $app.WaitForExit()
        }
    }
}
'PASS welcome screen, invalid dimensions and protected outputs'

function Wait-WindowControl($Window, [string]$Name, [switch]$Id, [switch]$Edit, $Pattern = $null) {
    $property = if ($Id) { $ae::AutomationIdProperty } else { $ae::NameProperty }
    $match = [System.Windows.Automation.PropertyCondition]::new($property, $Name)
    $until = [DateTime]::UtcNow.AddSeconds(15)
    do {
        foreach ($control in $Window.FindAll($desc, $match)) {
            try {
                if (!$control.Current.IsEnabled) { continue }
                if ($Edit -and $control.Current.ControlType -ne [System.Windows.Automation.ControlType]::Edit) { continue }
                # A label and its actionable parent can share the same name.
                $controlPattern = $null
                if ($Pattern) {
                    if ($control.TryGetCurrentPattern($Pattern, [ref]$controlPattern)) { return $controlPattern }
                    continue
                }
                if (!$Edit -or $control.TryGetCurrentPattern($value, [ref]$controlPattern)) { return $control }
            } catch [System.Windows.Automation.ElementNotAvailableException] {
                # The host can replace a card during a map refresh.
                continue
            }
        }
        Start-Sleep -Milliseconds 90
    } while ([DateTime]::UtcNow -lt $until)
    throw "Missing control $Name in $work"
}

function Test-Window([string]$View, [string]$Checkout, [scriptblock]$Action) {
    $arguments = @('--map', """$map""", '--view', $View)
    if ($Checkout) { $arguments += '--repo', """$work/$Checkout""" }
    $app = Start-Process -FilePath $exe -ArgumentList $arguments -Environment $settings -WindowStyle Hidden -PassThru
    $handle = [IntPtr]::Zero
    try {
        $until = [DateTime]::UtcNow.AddSeconds(25)
        $handle = Wait-CoevonWindow $app $exe $until 'Orders'
        $window = $ae::FromHandle($handle)
        if ($window.Current.ProcessId -ne $app.Id) { throw 'Wrong process' }
        & $Action $window
        # Deliberately do not wait for a text-changed event or a save timer.
        if (![CoevonFixtureWindow]::Close($handle, $app.Id)) { throw 'Window changed before close' }
        if (!$app.WaitForExit(10000) -or $app.ExitCode -ne 0) { throw "Failed to close in $work" }
    } finally {
        if (!$app.HasExited -and $app.Path -eq $exe) {
            [void][CoevonFixtureWindow]::Close($handle, $app.Id)
            if (!$app.WaitForExit(6000) -and !$app.HasExited -and $app.Path -eq $exe) {
                $app.Kill($true)
                $app.WaitForExit()
            }
        }
    }
}

function Get-WindowNote($Window) {
    $panel = Wait-WindowControl $Window 'Write a change order' -Pattern ([System.Windows.Automation.ExpandCollapsePattern]::Pattern)
    if ($panel.Current.ExpandCollapseState -eq 'Collapsed') { $panel.Expand() }
    return Wait-WindowControl $Window 'Notes' -Edit -Pattern $value
}

function Test-OrderDraft([string]$Repo, [string]$Expected, [string]$Write) {
    "Checking checkout '$Repo'"
    Test-Window graph $Repo {
        param($Window)
        $note = Get-WindowNote $Window
        if ($note.Current.Value -cne $Expected) { throw "Unexpected note in checkout '$Repo' under $work" }
        if ($Write) { $note.SetValue($Write) }
    }
}

Test-OrderDraft '' '' 'original'
Test-OrderDraft 'default' 'original' ''
Test-OrderDraft 'second' '' 'another checkout'
Test-OrderDraft 'third' '' 'independent'
Test-OrderDraft 'second' 'another checkout' ''
Test-OrderDraft 'third' 'independent' ''
Test-OrderDraft '' 'original' ''
if (@(Get-ChildItem "$work/state/window/maps" -File -Filter '*.json').Count -ne 3) { throw 'Expected three window files' }
'PASS one map with three checkouts and immediate close'

# Add an empty order. Editing the text leaves its card in place, so the
# remove button must look up the new value before deciding to confirm.
Test-Window graph '' {
    param($Window)
    $note = Get-WindowNote $Window
    $note.SetValue('')
    (Wait-WindowControl $Window 'Add to to-do' -Pattern $invoke).Invoke()
    $until = [DateTime]::UtcNow.AddSeconds(12)
    do {
        if (Test-Path -LiteralPath $profileFile) {
            $rows = (Get-Content -LiteralPath $profileFile -Raw | ConvertFrom-Json -AsHashtable).Values
            if ($rows | Where-Object { $_.todos.Count -eq 1 }) { break }
        }
        Start-Sleep -Milliseconds 100
    } while ([DateTime]::UtcNow -lt $until)
}
Test-Window todo '' {
    param($Window)
    $note = Wait-WindowControl $Window 'Change note for A1' -Edit -Pattern $value
    if ($note.Current.Value) { throw 'Expected an empty order' }
    $note.SetValue('keep this order')
    (Wait-WindowControl $Window 'Remove A1 from the list' -Pattern $invoke).Invoke()
    (Wait-WindowControl $Window 'CloseButton' -Id -Pattern $invoke).Invoke()
    if ($note.Current.Value -cne 'keep this order') { throw 'Cancel lost the edit' }
    $note.SetValue('last edit')
}
$rows = (Get-Content -Raw -LiteralPath $profileFile | ConvertFrom-Json -AsHashtable).Values
$orders = @($rows | ForEach-Object { $_.todos } | Where-Object { $_ })
if ($orders.Count -ne 1 -or $orders[0].note -cne 'last edit' -or $orders[0].legacy_item.note -cne 'last edit') {
    throw "The order did not survive immediate close in $work"
}
"PASS latest note, confirmation and both persisted copies in $work"

# Refreshing the map replaces action keys, but the user is still editing the
# same handwritten order. The host protocol tests exercise the exact ordering.
Test-Window todo '' {
    param($Window)
    $null = Wait-WindowControl $Window 'Change note for A1' -Edit
    $doc = Get-Content -Raw -LiteralPath $map | ConvertFrom-Json
    $doc.stages[0].nodes[0].title = 'Revised orders'
    $doc | ConvertTo-Json -Depth 10 | Set-Content -LiteralPath "$map.next" -Encoding utf8NoBOM
    [IO.File]::Move("$map.next", $map, $true)
    $box = Wait-WindowControl $Window 'Change note for A1' -Edit
    $box.SetFocus()
    $box.GetCurrentPattern($value).SetValue('during refresh')
    $null = Wait-WindowControl $Window 'Revised orders'
    $until = [DateTime]::UtcNow.AddSeconds(10)
    do {
        $rows = (Get-Content -Raw -LiteralPath $profileFile | ConvertFrom-Json -AsHashtable).Values
        $orders = @($rows | ForEach-Object { $_.todos } | Where-Object { $_ })
        if ($orders.Count -eq 1 -and $orders[0].note -ceq 'during refresh' -and $orders[0].legacy_item.note -ceq 'during refresh') { break }
        Start-Sleep -Milliseconds 80
    } while ([DateTime]::UtcNow -lt $until)
    $box = Wait-WindowControl $Window 'Change note for A1' -Edit
    if ($orders.Count -ne 1 -or $orders[0].note -cne 'during refresh' -or $orders[0].legacy_item.note -cne 'during refresh' -or $box.GetCurrentPattern($value).Current.Value -cne 'during refresh') {
        throw "Lost pending edit during a map reload in $work"
    }
    # Keep an accessibility provider on the outgoing card. If the OS
    # keeps it callable, a later notification must not replace newer text.
    $oldNote = $box.GetCurrentPattern($value)
    $doc.stages[0].nodes[0].title = 'Revised a second time'
    $doc | ConvertTo-Json -Depth 10 | Set-Content -LiteralPath "$map.next" -Encoding utf8NoBOM
    [IO.File]::Move("$map.next", $map, $true)
    $null = Wait-WindowControl $Window 'Revised a second time'
    $latest = Wait-WindowControl $Window 'Change note for A1' -Edit -Pattern $value
    $latest.SetValue('newer edit')
    try { $oldNote.SetValue('obsolete edit') }
    catch [System.Windows.Automation.ElementNotAvailableException] { 'The outgoing control is no longer callable' }
    if ($latest.Current.Value -cne 'newer edit') { throw 'A late notification replaced a newer edit' }
}
$rows = (Get-Content -Raw -LiteralPath $profileFile | ConvertFrom-Json -AsHashtable).Values
$orders = @($rows | ForEach-Object { $_.todos } | Where-Object { $_ })
if ($orders.Count -ne 1 -or $orders[0].note -cne 'newer edit' -or $orders[0].legacy_item.note -cne 'newer edit') {
    throw "Stale edit on disk in $work"
}
'PASS map reload retained the pending order edit and protected a newer edit'
