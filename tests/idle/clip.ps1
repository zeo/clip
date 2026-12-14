# Empty-library baseline on a disposable hosted Windows runner. No real clips,
# games, installer or signed release. The sampler and fixture are from
# zeo/termie@b9801a7bedad517b462f23914fdbf285f30165bc, tests/idle.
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

function Wait-For([string]$What, [scriptblock]$Ready) {
    $clock = [Diagnostics.Stopwatch]::StartNew()
    do {
        $app.Refresh()
        if ($app.HasExited) { throw "Clip exited while waiting for $What (exit: $($app.ExitCode))" }
        if (& $Ready) { return }
        if ($clock.Elapsed.TotalSeconds -gt 40) {
            throw "Timed out: $What. Window handle: $($app.MainWindowHandle). Check runtime and profile initialization."
        }
        Start-Sleep -Milliseconds 100
    } while ($true)
}

function Test-Phase([string]$State) {
    $app.Refresh()
    if ($app.HasExited) { return $false }
    $hwnd = $app.MainWindowHandle
    if ($State -eq 'tray') { return $hwnd -eq [IntPtr]::Zero }
    if ($hwnd -eq [IntPtr]::Zero -or $app.MainWindowTitle -ne 'clip') { return $false }
    $owner = [uint32]0
    $null = [ClipWindow]::GetWindowThreadProcessId($hwnd, [ref]$owner)
    return $owner -eq $app.Id -and [ClipWindow]::IsWindowVisible($hwnd) -and
        [ClipWindow]::IsIconic($hwnd) -eq ($State -eq 'minimized') -and [ClipWindow]::Ping($hwnd)
}

function Record-Idle([string]$Label, [string]$State) {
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
    }
    Write-Output "Responsive window and library refresh (ms, includes relaunch): $($timer.ElapsedMilliseconds)"
}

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
    Record-Idle 'cold-tray' 'tray'
    Open-Clip
    Record-Idle 'visible' 'visible'

    if (![ClipWindow]::ShowWindowAsync($app.MainWindowHandle, 6)) { throw 'Minimize request failed' }
    Wait-For 'minimized' { Test-Phase 'minimized' }
    Record-Idle 'minimized' 'minimized'

    if (![ClipWindow]::ShowWindowAsync($app.MainWindowHandle, 9)) { throw 'Restore request failed' }
    Wait-For 'restored' { Test-Phase 'visible' }
    Record-Idle 'restored' 'visible'

    if (!$app.CloseMainWindow()) { throw 'Close request failed' }
    Wait-For 'close to tray' { (Test-Phase 'tray') -and (Test-Path -LiteralPath (Join-Path $dir 'window.json')) }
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
