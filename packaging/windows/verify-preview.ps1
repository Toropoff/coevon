# Shared check for the --shot smoke tests. A file and a zero exit code can
# also be produced by a minimized window or a solid, unpainted surface.
function Assert-CoevonPreview([string]$Path) {
    Add-Type -AssemblyName System.Drawing
    $bitmap = [Drawing.Bitmap]::new($Path)
    try {
        if ($bitmap.Width -lt 640 -or $bitmap.Height -lt 400) {
            throw "Collapsed preview $($bitmap.Width)x$($bitmap.Height) in $Path"
        }
        $colors = [Collections.Generic.HashSet[int]]::new()
        for ($y = 7; $y -lt $bitmap.Height; $y += 13) {
            for ($x = 3; $x -lt $bitmap.Width; $x += 17) {
                [void]$colors.Add($bitmap.GetPixel($x, $y).ToArgb())
                if ($colors.Count -ge 8) { return }
            }
        }
        throw "Unpainted preview in $Path"
    } finally {
        $bitmap.Dispose()
    }
}

function Wait-CoevonPopupTitle([Diagnostics.Process]$Process, [string]$Layout, [string]$Text, [int]$TimeoutMs = 15000) {
    # Navigation can move the dialog between probe ticks. Keep the last
    # visible title, even if closing the window publishes an empty layout.
    $watch = [Diagnostics.Stopwatch]::StartNew()
    $last = $bounds = $null
    do {
        $exited = $Process.WaitForExit(120)
        if (Test-Path -LiteralPath $Layout -PathType Leaf) {
            $json = Get-Content -LiteralPath $Layout -Raw -Encoding utf8
            if ($json -cne $last) {
                $last = $json
                $snapshot = $json | ConvertFrom-Json
                $title = $snapshot.texts | Where-Object { $_.popup -and $_.text -ceq $Text } | Select-Object -First 1
                if ($title) { $bounds = $title }
            }
        }
    } while (!$exited -and $watch.ElapsedMilliseconds -lt $TimeoutMs)
    if (!$exited) { throw "Timed out waiting for preview of '$Text' in $Layout" }
    if (!$bounds) { throw "Missing dialog title '$Text' in $Layout" }
    return $bounds
}

function Assert-CoevonPopup([string]$Path, $Title) {
    # An otherwise valid screenshot can include only the page behind a
    # ContentDialog. Check for text contrast at its actual XAML coordinates.
    if (!$Title -or !$Title.popup -or !$Title.text) { throw 'Missing dialog bounds' }
    $Text = $Title.text
    Add-Type -AssemblyName System.Drawing
    $image = [Drawing.Bitmap]::new($Path)
    try {
        $x0 = [Math]::Max(0, [int][Math]::Floor($title.x))
        $y0 = [Math]::Max(0, [int][Math]::Floor($title.y))
        $x1 = [Math]::Min($image.Width, [int][Math]::Ceiling($title.x + $title.w))
        $y1 = [Math]::Min($image.Height, [int][Math]::Ceiling($title.y + $title.h))
        $lo = 255
        $hi = 0
        for ($y = $y0; $y -lt $y1; $y++) {
            for ($x = $x0; $x -lt $x1; $x++) {
                $point = $image.GetPixel($x, $y)
                $level = [int](($point.R + $point.G + $point.B) / 3)
                $lo = [Math]::Min($lo, $level)
                $hi = [Math]::Max($hi, $level)
            }
        }
        if ($hi - $lo -lt 65) { throw "Preview omitted the dialog title '$Text' in $Path" }
        "PASS dialog title '$Text' rendered at ($x0,$y0) in preview"
    } finally {
        $image.Dispose()
    }
}
