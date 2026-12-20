# Empty, metadata-only, first video preview or screenshot stills on a disposable hosted Windows
# runner. No real clips, games, installer or signed release. The sampler and fixture are from
# zeo/termie@b9801a7bedad517b462f23914fdbf285f30165bc, tests/idle.
param([switch]$Preview, [switch]$Shots, [switch]$MediaList, [ValidateSet('0','6000','30000')][int]$Metadata = 0)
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
    [StructLayout(LayoutKind.Sequential)] public struct POINT { public int X, Y; }
    [DllImport("user32.dll")] public static extern bool GetClientRect(IntPtr hwnd, out RECT rect);
    [DllImport("user32.dll")] public static extern bool ClientToScreen(IntPtr hwnd, ref POINT point);
    [DllImport("user32.dll")] public static extern bool IsIconic(IntPtr hwnd);
    [DllImport("user32.dll")] public static extern bool IsWindowVisible(IntPtr hwnd);
    [DllImport("user32.dll")] public static extern bool ShowWindowAsync(IntPtr hwnd, int cmd);
    [DllImport("user32.dll")] public static extern uint GetWindowThreadProcessId(IntPtr hwnd, out uint pid);
    [DllImport("user32.dll", CharSet = CharSet.Unicode)]
    private static extern IntPtr SendMessageTimeout(
        IntPtr hwnd, uint msg, UIntPtr w, IntPtr l, uint flags, uint timeout, out UIntPtr result);
    [StructLayout(LayoutKind.Sequential)] public struct IO_COUNTERS {
        public ulong ReadOperationCount, WriteOperationCount, OtherOperationCount;
        public ulong ReadTransferCount, WriteTransferCount, OtherTransferCount;
    }
    [DllImport("kernel32.dll")] public static extern bool GetProcessIoCounters(IntPtr process, out IO_COUNTERS counters);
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
function Click-At([int]$X, [int]$Y, [int]$SettleMs = 500) {
    $main = [ClipWindow]::Main($app.Id)
    $at = [IntPtr](($Y -shl 16) -bor $X)
    if (![ClipWindow]::PostMessage($main, 0x200, [UIntPtr]::Zero, $at) -or
        ![ClipWindow]::PostMessage($main, 0x201, [UIntPtr]::new([uint32]1), $at) -or
        ![ClipWindow]::PostMessage($main, 0x202, [UIntPtr]::Zero, $at)) { throw 'Click failed' }
    if ($SettleMs) { Start-Sleep -Milliseconds $SettleMs }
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

# The fixture PNGs each have a different pair of colours along the middle.
# Read at 20% and 80% of the viewer, not a thumbnail: the left point lies
# over the sidebar on the shelf. Compare two pixels as the bilinear fit
# and placement on the screen can change the exact edge between gradients.
function Read-ViewerColors {
    $main = [ClipWindow]::Main($app.Id)
    $client = [ClipWindow+RECT]::new()
    $origin = [ClipWindow+POINT]::new()
    if (![ClipWindow]::GetClientRect($main, [ref]$client) -or
        ![ClipWindow]::ClientToScreen($main, [ref]$origin)) { throw 'Cannot locate the viewer' }
    # The fixture runs at 100%: 56px rail, 320px inspector, 38px bar and
    # 40px toolbar. Its 16:9 image fits the width with room above and below.
    $width = $client.Right - 56 - 320
    if ($width -lt 400 -or $client.Bottom -lt 78 + ($width * 9 / 16)) {
        throw 'The fixture viewport does not match the viewer probe'
    }
    $left = 56 + [int]($width / 5)
    $right = 56 + [int](4 * $width / 5)
    $y = [int](($client.Bottom + 78) / 2)
    $row = [Drawing.Bitmap]::new($right - $left + 1, 1)
    $graphics = [Drawing.Graphics]::FromImage($row)
    try {
        $graphics.CopyFromScreen($origin.X + $left, $origin.Y + $y, 0, 0, $row.Size)
        $row.GetPixel(0, 0)
        $row.GetPixel($row.Width - 1, 0)
    } finally {
        $graphics.Dispose()
        $row.Dispose()
    }
}

function Test-ColorPair([Drawing.Color[]]$Left, [Drawing.Color[]]$Right, [int]$Tolerance = 8) {
    for ($i = 0; $i -lt 2; ++$i) {
        if ([Math]::Abs([int]$Left[$i].R - [int]$Right[$i].R) -gt $Tolerance -or
            [Math]::Abs([int]$Left[$i].G - [int]$Right[$i].G) -gt $Tolerance -or
            [Math]::Abs([int]$Left[$i].B - [int]$Right[$i].B) -gt $Tolerance) { return $false }
    }
    return $true
}

function Measure-ShotViewer {
    $fixtures = @(Get-ChildItem -LiteralPath $folder -Filter 'Shot *.png' -File | ForEach-Object {
        $bitmap = [Drawing.Bitmap]::new($_.FullName)
        try {
            [pscustomobject]@{
                name = $_.Name
                colors = @($bitmap.GetPixel([int]($bitmap.Width / 5), [int]($bitmap.Height / 2)),
                           $bitmap.GetPixel([int](4 * $bitmap.Width / 5), [int]($bitmap.Height / 2)))
            }
        } finally {
            $bitmap.Dispose()
        }
    })
    if ($fixtures.Count -ne 6) { throw 'Expected six generated screenshots' }
    for ($i = 0; $i -lt $fixtures.Count; ++$i) {
        for ($j = 0; $j -lt $i; ++$j) {
            if (Test-ColorPair $fixtures[$i].colors $fixtures[$j].colors 16) {
                throw 'Fixture gradients are not far enough apart for the viewer probe'
            }
        }
    }

    $seen = [Collections.Generic.HashSet[string]]::new()
    $app.Refresh()
    $startCpu = $app.TotalProcessorTime.TotalMilliseconds
    $time = [Diagnostics.Stopwatch]::StartNew()
    # Open the first tile, then use the viewer's Right Arrow binding.
    Click-At 480 230 0
    for ($i = 0; $i -lt $fixtures.Count; ++$i) {
        if ($i) {
            $main = [ClipWindow]::Main($app.Id)
            # WM_KEYDOWN/UP, VK_RIGHT, extended scan code 0x4d.
            $right = [UIntPtr]::new([uint32]0x27)
            if (![ClipWindow]::PostMessage($main, 0x100, $right, [IntPtr](0x014d0001)) -or
                ![ClipWindow]::PostMessage($main, 0x101, $right, [IntPtr](0xc14d0001))) { throw 'Next screenshot key failed' }
        }
        Wait-For "distinct screenshot in the viewer ($($i + 1) of 6)" {
            $pixels = @(Read-ViewerColors)
            foreach ($fixture in $fixtures) {
                if (!$seen.Contains($fixture.name) -and (Test-ColorPair $pixels $fixture.colors)) {
                    [void]$seen.Add($fixture.name)
                    return $true
                }
            }
            return $false
        } -PollMs 25
    }
    $elapsed = $time.ElapsedMilliseconds
    $app.Refresh()
    [pscustomobject]@{
        phase = 'open-six-full-viewer-screenshots'
        distinct = $seen.Count
        clipCpuMs = [Math]::Round($app.TotalProcessorTime.TotalMilliseconds - $startCpu, 2)
        wallMs = $elapsed
    } | ConvertTo-Json -Compress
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
if ($MediaList -and ($Preview -or $Shots -or $Metadata)) { throw 'Run the generated-media pilot separately' }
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
$sources = @()
if ($MediaList) {
    $mediaRoot = $folder
    node "$PSScriptRoot/library-media.mjs" seed $mediaRoot
    if ($LASTEXITCODE) { throw 'Could not seed the generated-media pilot' }
    $folder = Join-Path $mediaRoot 'owned'
    $sources = @(Join-Path $mediaRoot 'external')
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
    auto = @(); sources = $sources; mic = $false; record = @(); hotkeys = @()
    ignore = @(Get-Process | ForEach-Object { $_.ProcessName.ToLowerInvariant() + '.exe' } | Sort-Object -Unique)
}
if ($MediaList) { $settings.keepDays = 0; $settings.cap = 0 }
$settings | ConvertTo-Json | Set-Content -LiteralPath (Join-Path $dir 'settings.json') -Encoding utf8NoBOM
$info = [Diagnostics.ProcessStartInfo]::new()
$info.FileName = (Resolve-Path "$PSScriptRoot/../../target/release/clip.exe").Path
$info.UseShellExecute = $false
$info.Environment['CLIP_PROFILE'] = $id

$stagePort = 0
if ($Shots -or $MediaList) {
    # Ceri enables its loopback inspector only for this disposable profile.
    $socket = [Net.Sockets.TcpListener]::new([Net.IPAddress]::Loopback, 0)
    $socket.Start()
    try { $stagePort = $socket.LocalEndpoint.Port } finally { $socket.Stop() }
    $info.Arguments = "--remote-debugging-port=$stagePort"
}
$app = [Diagnostics.Process]::Start($info)
# Open-Clip's secondary launch only wakes this same native instance.
$info.Arguments = ''
try {
    Wait-For 'seeded library and tray startup' {
        (Test-Path -LiteralPath (Join-Path $dir 'library.json')) -and
        (Test-Path -LiteralPath (Join-Path $cache 'icon.png')) -and (Test-Phase 'tray')
    }
    if (Test-Path -LiteralPath (Join-Path $dir 'settings.json.bad')) { throw 'Seed settings were rejected' }
    if ($MediaList) {
        Wait-For 'isolated library inspector' {
            @(Get-NetTCPConnection -LocalAddress 127.0.0.1 -LocalPort $stagePort -State Listen -ErrorAction SilentlyContinue |
                Where-Object OwningProcess -eq $app.Id).Count -eq 1
        }
        Open-Clip
        # The initial app list ran while opening the window. Measure repeated
        # real refreshes on these warm generated files, not cold disk seeking.
        $app.Refresh()
        $cpu = $app.TotalProcessorTime.TotalMilliseconds
        $before = [ClipWindow+IO_COUNTERS]::new()
        if (![ClipWindow]::GetProcessIoCounters($app.Handle, [ref]$before)) { throw 'Cannot sample fixture I/O' }
        node "$PSScriptRoot/library-media.mjs" baseline $mediaRoot $stagePort
        if ($LASTEXITCODE) { throw 'Generated-media baseline failed' }
        $app.Refresh()
        $after = [ClipWindow+IO_COUNTERS]::new()
        if (![ClipWindow]::GetProcessIoCounters($app.Handle, [ref]$after)) { throw 'Cannot resample fixture I/O' }
        [pscustomobject]@{
            phase = 'generated-mp4-warm-library-process-delta'
            clipCpuMs = [Math]::Round($app.TotalProcessorTime.TotalMilliseconds - $cpu, 2)
            readOperations = $after.ReadOperationCount - $before.ReadOperationCount
            readBytes = $after.ReadTransferCount - $before.ReadTransferCount
            scope = 'whole fixture process across inspector connection and seven clips calls; not file-open counts'
        } | ConvertTo-Json -Compress
        node "$PSScriptRoot/library-media.mjs" freshness $mediaRoot $stagePort
        if ($LASTEXITCODE) { throw 'Generated-media freshness checks failed' }
        Close-Clip
        return
    }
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
        try {
            Measure-ShotViewer
        } catch {
            Show-Screen
            throw
        }
        Record-Idle 'visible-after-six-full-viewer-screenshots' 'visible'
        Close-Clip
        Record-Idle 'closed-after-shots' 'tray'

        # Keep the stage probe separate from the verified full-viewer run above.
        # Reopen the disposable profile; its disk caches and process are warm.
        Wait-For 'isolated fixture inspector' {
            @(Get-NetTCPConnection -LocalAddress 127.0.0.1 -LocalPort $stagePort -State Listen -ErrorAction SilentlyContinue |
                Where-Object OwningProcess -eq $app.Id).Count -eq 1
        }
        Open-Clip
        Click-At 28 120
        Click-At 150 200
        Click-At 480 230 0
        node --disable-warning=ExperimentalWarning "$PSScriptRoot/screenshot-stages.mjs" $stagePort $folder
        if ($LASTEXITCODE) { throw 'The separate screenshot stage probe failed' }
        Close-Clip
    } else {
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
    }
} finally {
    # Closing normally returns to the tray. Terminate only the instance this
    # diagnostic started; the disposable runner owns its temporary profile.
    if (!$app.HasExited) {
        $app.Kill($true)
        if (!$app.WaitForExit(10000)) { throw 'Clip did not stop' }
    }
    $app.Dispose()
}
if ($Shots) {
    # The screenshot profile has stopped. Use a fresh generated library so
    # measuring MP4 refresh does not change any screenshot baseline above.
    & pwsh -NoLogo -NoProfile -File $PSCommandPath -MediaList
    if ($LASTEXITCODE) { throw 'The separate generated-media pilot failed' }
}
Write-Output ("Binary SHA256: {0}; Windows: {1}" -f (Get-FileHash $info.FileName).Hash, [Environment]::OSVersion.Version)
