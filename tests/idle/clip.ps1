# Empty, metadata-only, first video preview or screenshot stills on a disposable hosted Windows
# runner. No real clips, games, installer or signed release. The sampler and fixture are from
# zeo/termie@b9801a7bedad517b462f23914fdbf285f30165bc, tests/idle.
param([switch]$Preview, [switch]$Shots, [ValidateSet('0','6000','30000')][int]$Metadata = 0)
$ErrorActionPreference = 'Stop'
. "$PSScriptRoot/process-memory.ps1"

if (!$IsWindows -or $env:GITHUB_ACTIONS -ne 'true' -or $env:RUNNER_ENVIRONMENT -ne 'github-hosted') {
    throw 'Only run this diagnostic on an isolated GitHub-hosted Windows runner'
}
if (Get-Process -Name clip -ErrorAction SilentlyContinue) { throw 'Another Clip instance is running' }

Add-Type @'
using System;
using System.Runtime.InteropServices;
public static class ClipWindow {
    // MainWindowHandle can select winit's visible, zero-size event target
    // even when Clip only has its tray. Match the real windows by process.
    [DllImport("user32.dll", CharSet = CharSet.Unicode)]
    private static extern IntPtr FindWindowEx(IntPtr parent, IntPtr after, string cls, string title);
    [DllImport("user32.dll")] public static extern bool PostMessage(IntPtr hwnd, uint msg, UIntPtr w, IntPtr l);
    private static IntPtr Find(uint pid, string cls, string title) {
        IntPtr h = IntPtr.Zero;
        while ((h = FindWindowEx(IntPtr.Zero, h, cls, title)) != IntPtr.Zero) {
            uint owner;
            GetWindowThreadProcessId(h, out owner);
            if (owner == pid) return h;
        }
        return IntPtr.Zero;
    }
    public static IntPtr Main(uint pid) { return Find(pid, "Window Class", "clip"); }
    public static IntPtr Tray(uint pid) { return Find(pid, "ceri-tray", "ceri tray"); }
    [DllImport("user32.dll", CharSet = CharSet.Unicode)]
    private static extern int GetClassName(IntPtr hwnd, System.Text.StringBuilder cls, int size);
    [DllImport("user32.dll", CharSet = CharSet.Unicode)]
    private static extern int GetWindowText(IntPtr hwnd, System.Text.StringBuilder title, int size);
    public static string Describe(IntPtr h, uint pid) {
        if (h == IntPtr.Zero) return "none";
        uint owner;
        GetWindowThreadProcessId(h, out owner);
        if (owner != pid) return "not owned";
        var cls = new System.Text.StringBuilder(256);
        var title = new System.Text.StringBuilder(256);
        GetClassName(h, cls, cls.Capacity);
        GetWindowText(h, title, title.Capacity);
        var name = title.ToString();
        if (name != "clip" && name != "ceri tray" && name != "Winit Thread Event Target") name = "(other)";
        return String.Format("pid={0} class={1} title={2} visible={3} minimized={4}", owner, cls, name, IsWindowVisible(h), IsIconic(h));
    }
    [StructLayout(LayoutKind.Sequential)] public struct RECT { public int Left, Top, Right, Bottom; }
    [DllImport("user32.dll")] public static extern bool GetWindowRect(IntPtr hwnd, out RECT rect);
    [DllImport("user32.dll")] public static extern bool IsIconic(IntPtr hwnd);
    [DllImport("user32.dll")] public static extern bool IsWindowVisible(IntPtr hwnd);
    [DllImport("user32.dll")] public static extern bool ShowWindowAsync(IntPtr hwnd, int cmd);
    [DllImport("user32.dll")] public static extern uint GetWindowThreadProcessId(IntPtr hwnd, out uint pid);
    [DllImport("user32.dll", CharSet = CharSet.Unicode)]
    private static extern IntPtr SendMessageTimeout(
        IntPtr hwnd, uint msg, UIntPtr w, IntPtr l, uint flags, uint timeout, out UIntPtr result);
    public static bool Ping(IntPtr hwnd) {
        UIntPtr result;
        return SendMessageTimeout(hwnd, 0, UIntPtr.Zero, IntPtr.Zero, 2, 2000, out result) != IntPtr.Zero;
    }
}
'@

function Show-Probes([string]$Label) {
    $app.Refresh()
    $seeded = Test-Path -LiteralPath (Join-Path $dir 'library.json')
    $cached = Test-Path -LiteralPath (Join-Path $cache 'icon.png')
    $bad = Test-Path -LiteralPath (Join-Path $dir 'settings.json.bad')
    $pending = Test-Path -LiteralPath (Join-Path $thumbs 'idle-probe.jpg')
    Write-Host "${Label}: library=$seeded icon=$cached settingsRejected=$bad libraryProbePending=$pending"
    Write-Host "Generic: $([ClipWindow]::Describe($app.MainWindowHandle, $app.Id))"
    Write-Host "Main: $([ClipWindow]::Describe([ClipWindow]::Main($app.Id), $app.Id))"
    Write-Host "Tray: $([ClipWindow]::Describe([ClipWindow]::Tray($app.Id), $app.Id))"
}

function Wait-For([string]$What, [scriptblock]$Ready, [int]$PollMs = 100) {
    $clock = [Diagnostics.Stopwatch]::StartNew()
    do {
        $app.Refresh()
        if ($app.HasExited) { throw "Clip exited while waiting for $What (exit: $($app.ExitCode))" }
        if (& $Ready) { return }
        if ($clock.Elapsed.TotalSeconds -gt 40) {
            Show-Probes $What
            throw "Timed out: $What"
        }
        Start-Sleep -Milliseconds $PollMs
    } while ($true)
}

function Test-Phase([string]$State) {
    $app.Refresh()
    if ($app.HasExited) { return $false }
    $tray = [ClipWindow]::Tray($app.Id)
    if ($tray -eq [IntPtr]::Zero) { return $false }
    $hwnd = [ClipWindow]::Main($app.Id)
    if ($State -eq 'tray') { return $hwnd -eq [IntPtr]::Zero -and [ClipWindow]::Ping($tray) }
    return $hwnd -ne [IntPtr]::Zero -and [ClipWindow]::IsWindowVisible($hwnd) -and
        [ClipWindow]::IsIconic($hwnd) -eq ($State -eq 'minimized') -and [ClipWindow]::Ping($hwnd)
}

function Record-Idle([string]$Label, [string]$State) {
    Show-Probes $Label
    Start-Sleep -Seconds 15
    $report = Measure-IdleMemory -RootId $app.Id -Phase $Label -Verify {
        if (!(Test-Phase $State)) { throw "Window left expected state: $State" }
    }
    # Don't silently omit a detached Clip / Ceri process from our totals.
    $related = @(Get-Process -Name clip,ceri* -ErrorAction SilentlyContinue)
    foreach ($sample in $report.samples) {
        foreach ($process in $related) {
            if ($process.Id -notin $sample.members.id) { throw "Unaccounted helper: $($process.Name)" }
        }
    }
    $report | ConvertTo-Json -Depth 9 -Compress
}

# A left click at a point of the window's client area, in its CSS pixels at 100% scaling. winit
# takes the pointer's place from the move, then the press and release.
function Click-At([int]$X, [int]$Y) {
    $main = [ClipWindow]::Main($app.Id)
    $at = [IntPtr](($Y -shl 16) -bor $X)
    if (![ClipWindow]::PostMessage($main, 0x200, [UIntPtr]::Zero, $at) -or
        ![ClipWindow]::PostMessage($main, 0x201, [UIntPtr]::new([uint32]1), $at) -or
        ![ClipWindow]::PostMessage($main, 0x202, [UIntPtr]::Zero, $at)) { throw 'Click failed' }
    Start-Sleep -Milliseconds 500
}

# A rough picture of the window in the log, 120x40 cells: space and . dark, + mid, # bright,
# @ strongly coloured (the screenshots' gradients are; clip's own chrome isn't).
function Show-Screen {
    Add-Type -AssemblyName System.Drawing
    $rect = [ClipWindow+RECT]::new()
    if (![ClipWindow]::GetWindowRect([ClipWindow]::Main($app.Id), [ref]$rect)) { Write-Host 'screen: no window'; return }
    $width = $rect.Right - $rect.Left
    $height = $rect.Bottom - $rect.Top
    $bitmap = [System.Drawing.Bitmap]::new($width, $height)
    $graphics = [System.Drawing.Graphics]::FromImage($bitmap)
    try {
        $graphics.CopyFromScreen($rect.Left, $rect.Top, 0, 0, $bitmap.Size)
        Write-Host "screen: ${width}x${height}"
        for ($y = 0; $y -lt 40; ++$y) {
            $line = [Text.StringBuilder]::new()
            for ($x = 0; $x -lt 120; ++$x) {
                $p = $bitmap.GetPixel([int](($x + 0.5) * $width / 120), [int](($y + 0.5) * $height / 40))
                $high = [Math]::Max($p.R, [Math]::Max($p.G, $p.B))
                $low = [Math]::Min($p.R, [Math]::Min($p.G, $p.B))
                $cell = if ($high - $low -gt 60) { '@' } elseif ($high -gt 140) { '#' } elseif ($high -gt 60) { '+' } elseif ($high -gt 25) { '.' } else { ' ' }
                [void]$line.Append($cell)
            }
            Write-Host "screen: |$line|"
        }
    } finally {
        $graphics.Dispose()
        $bitmap.Dispose()
    }
}

function Close-Clip {
    $main = [ClipWindow]::Main($app.Id)
    if ($main -eq [IntPtr]::Zero -or ![ClipWindow]::PostMessage($main, 0x10, [UIntPtr]::Zero, [IntPtr]::Zero)) {
        throw 'Close request failed'
    }
    Wait-For 'close to tray' { (Test-Phase 'tray') -and (Test-Path -LiteralPath (Join-Path $dir 'window.json')) }
}

function Open-Clip {
    # Verify a real renderer-to-host round trip, not just a responsive blank
    # window. App.svelte requests clips on mount; only that command prunes
    # orphan thumbnails. This empty marker belongs to this new profile alone.
    $marker = Join-Path $thumbs 'idle-probe.jpg'
    New-Item -ItemType File -Path $marker | Out-Null
    $timer = [Diagnostics.Stopwatch]::StartNew()
    $second = [Diagnostics.Process]::Start($info)
    try {
        if (!$second.WaitForExit(15000) -or $second.ExitCode -ne 0) { throw 'Single-instance launch failed' }
    } finally {
        if (!$second.HasExited) { $second.Kill($true) }
        $second.Dispose()
    }
    Wait-For 'responsive Clip window and library IPC' {
        (Test-Phase 'visible') -and !(Test-Path -LiteralPath $marker)
    } -PollMs 10
    Write-Output "Responsive window and library refresh (ms, includes relaunch): $($timer.ElapsedMilliseconds)"

    if ($Preview) {
        # The real Thumb.svelte path must load the video, seek to 1s, draw it
        # and call save_thumb. A blank image or the first frame is not success.
        Wait-For 'first video preview' {
            @(Get-ChildItem -LiteralPath $thumbs -Filter '*-640.jpg' -File).Count -eq 1
        } -PollMs 10
        $elapsed = $timer.ElapsedMilliseconds
        $jpeg = (Get-ChildItem -LiteralPath $thumbs -Filter '*-640.jpg' -File).FullName
        Start-Sleep -Milliseconds 100 # file creation precedes the last write
        Add-Type -AssemblyName System.Drawing
        $bitmap = [System.Drawing.Bitmap]::new($jpeg)
        try {
            $pixel = $bitmap.GetPixel(320,180)
            if ($bitmap.Width -ne 640 -or $bitmap.Height -ne 360 -or
                $pixel.G -lt 180 -or $pixel.R -gt 70 -or $pixel.B -gt 70) {
                throw 'Expected the green frame after seek'
            }
        } finally {
            $bitmap.Dispose()
        }
        if (!(Test-Phase 'visible')) { throw 'Preview window is no longer responsive' }
        Write-Output "Verified green first preview (ms, includes relaunch): $elapsed"
    }
}

# Synthetic historical records, not recordings. Always use the same path
# lengths, stars and markers regardless of the runner or profile's name.
function Write-LibraryFixture([string]$File, [int]$Count) {
    $written = [Collections.Generic.List[string]]::new()
    $starred = [Collections.Generic.List[string]]::new()
    $marked = [ordered]@{}
    for ($i = 0; $i -lt $Count; ++$i) {
        $path = "Racing Game ð $($i % 16)/Ranked - 2026-10-12 13-15-23 #$i.mp4"
        $written.Add(('C:\Users\Example\Videos\Clips\' + $path.Replace('/', '\')).ToLowerInvariant())
        if ($i % 7 -eq 0) { $starred.Add($path) }
        if ($i % 3 -eq 0) {
            $marked[$path] = @(1.25)
            if ($i % 8 -eq 0) { $marked[$path] = @(1.0,12.5,23.0) }
        }
    }
    [ordered]@{starred = $starred; marked = $marked; written = $written; seeded = $true} |
        ConvertTo-Json -Depth 5 | Set-Content -LiteralPath $File -Encoding utf8NoBOM
}

if ($Metadata -and ($Preview -or $Shots)) { throw 'Metadata is a cold tray test only' }
if ($Preview -and $Shots) { throw 'Run the preview and screenshot tests separately' }
$id = 'idle-' + [guid]::NewGuid().ToString('N')
$name = 'clip-recorder-' + $id
$dir = Join-Path ([Environment]::GetFolderPath('ApplicationData')) $name
$cache = Join-Path ([Environment]::GetFolderPath('LocalApplicationData')) $name
$folder = Join-Path $env:RUNNER_TEMP $name
$thumbs = Join-Path $cache 'thumbs'
# Refuse to reuse a profile, even if a generated name happens to collide.
foreach ($path in @($dir, $cache, $folder, $thumbs)) {
    New-Item -ItemType Directory -Path $path | Out-Null
}
if ($Preview) {
    # Synthetic H.264, 24fps: red 0–0.5s, lime 0.5–2s. No personal media.
    Copy-Item -LiteralPath "$PSScriptRoot/preview.mp4" -Destination $folder
}
if ($Shots) {
    # Synthetic 2560x1440 screenshots, a gradient each. No personal media. The window makes a
    # 640 px still of each, which is what this samples: what decoding them leaves behind.
    Add-Type -AssemblyName System.Drawing
    $whole = [System.Drawing.Rectangle]::new(0, 0, 2560, 1440)
    for ($i = 0; $i -lt 6; ++$i) {
        $bitmap = [System.Drawing.Bitmap]::new($whole.Width, $whole.Height)
        $graphics = [System.Drawing.Graphics]::FromImage($bitmap)
        $from = [System.Drawing.Color]::FromArgb(40 * $i, 90, 160)
        $to = [System.Drawing.Color]::FromArgb(200, 30 * $i, 40)
        $brush = [System.Drawing.Drawing2D.LinearGradientBrush]::new($whole, $from, $to, [single](15 * $i))
        try {
            $graphics.FillRectangle($brush, $whole)
            $bitmap.Save((Join-Path $folder "Shot $i.png"), [System.Drawing.Imaging.ImageFormat]::Png)
        } finally {
            $brush.Dispose()
            $graphics.Dispose()
            $bitmap.Dispose()
        }
    }
}
if ($Metadata) {
    $library = Join-Path $dir 'library.json'
    Write-LibraryFixture $library $Metadata
    $digest = (Get-FileHash -LiteralPath $library).Hash
}
$settings = @{
    folder = $folder; startWithWindows = $false; openOnStart = $false; closeToTray = $true
    auto = @(); sources = @(); mic = $false; record = @(); hotkeys = @()
    ignore = @(Get-Process | ForEach-Object { $_.ProcessName.ToLowerInvariant() + '.exe' } | Sort-Object -Unique)
}
$settings | ConvertTo-Json | Set-Content -LiteralPath (Join-Path $dir 'settings.json') -Encoding utf8NoBOM
$info = [Diagnostics.ProcessStartInfo]::new()
$info.FileName = (Resolve-Path "$PSScriptRoot/../../target/release/clip.exe").Path
$info.UseShellExecute = $false
$info.Environment['CLIP_PROFILE'] = $id

$app = [Diagnostics.Process]::Start($info)
try {
    Wait-For 'seeded library and tray startup' {
        (Test-Path -LiteralPath (Join-Path $dir 'library.json')) -and
        (Test-Path -LiteralPath (Join-Path $cache 'icon.png')) -and (Test-Phase 'tray')
    }
    if (Test-Path -LiteralPath (Join-Path $dir 'settings.json.bad')) { throw 'Seed settings were rejected' }
    if ($Metadata) {
        Record-Idle "cold-tray-$Metadata" 'tray'
        if ((Test-Path -LiteralPath "$library.bad") -or (Get-FileHash -LiteralPath $library).Hash -ne $digest) {
            throw 'Rejected or rewritten metadata fixture'
        }
        Write-Output "Verified $Metadata unchanged synthetic metadata entries; fixture SHA256: $digest"
        return
    }
    if ($Preview) {
        Start-Sleep -Seconds 2
        Open-Clip
        Record-Idle 'visible-with-video' 'visible'
        Close-Clip
        Record-Idle 'closed-after-video' 'tray'
        return
    }
    if ($Shots) {
        Start-Sleep -Seconds 2
        Open-Clip
        # screenshots show only on the Library's Screenshots and GIFs shelf: the rail's Library
        # button, then that shelf in the side list (rows 28 px tall under the Games row)
        Click-At 28 120
        Click-At 150 200
        try {
            Wait-For 'stills of all six screenshots' {
                @(Get-ChildItem -LiteralPath $thumbs -Filter '*-640.jpg' -File).Count -eq 6
            }
        } catch {
            # say how far it got, from names this test made, and what clip logged
            Write-Host "Stills: $(@(Get-ChildItem -LiteralPath $thumbs -Filter '*-640.jpg' -File).Count) of 6"
            Get-ChildItem -LiteralPath $folder -File | ForEach-Object { Write-Host "In the folder: $($_.Name), $($_.Length) bytes" }
            Show-Screen
            $log = Join-Path $cache 'clip.log'
            if (Test-Path -LiteralPath $log) { Get-Content -LiteralPath $log -Tail 20 | ForEach-Object { Write-Host "log: $_" } }
            throw
        }
        Show-Screen
        Record-Idle 'visible-with-shots' 'visible'
        Close-Clip
        Record-Idle 'closed-after-shots' 'tray'
        return
    }
    Record-Idle 'cold-tray' 'tray'
    Open-Clip
    Record-Idle 'visible' 'visible'

    if (![ClipWindow]::ShowWindowAsync([ClipWindow]::Main($app.Id), 6)) { throw 'Minimize request failed' }
    Wait-For 'minimized' { Test-Phase 'minimized' }
    Record-Idle 'minimized' 'minimized'

    if (![ClipWindow]::ShowWindowAsync([ClipWindow]::Main($app.Id), 9)) { throw 'Restore request failed' }
    Wait-For 'restored' { Test-Phase 'visible' }
    Record-Idle 'restored' 'visible'

    Close-Clip
    Record-Idle 'closed-to-tray' 'tray'
    Open-Clip
    Record-Idle 'reopened' 'visible'
    if (Get-ChildItem -LiteralPath $folder -File -Recurse) { throw 'Unexpected media in empty test profile' }
} finally {
    # Closing normally returns to the tray. Terminate only the instance this
    # diagnostic started; the disposable runner owns its temporary profile.
    if (!$app.HasExited) {
        $app.Kill($true)
        if (!$app.WaitForExit(10000)) { throw 'Clip did not stop' }
    }
    $app.Dispose()
}
Write-Output ("Binary SHA256: {0}; Windows: {1}" -f (Get-FileHash $info.FileName).Hash, [Environment]::OSVersion.Version)
