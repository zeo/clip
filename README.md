<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/banner-dark.png">
    <img src="docs/banner.png" alt="clip" width="360">
  </picture>
</p>

clip is a replay recorder for games on Windows 11. It keeps the last stretch of the game in focus and saves it when you press a key. Every sound source gets its own track, and you can trim, mark, join and shrink clips for Discord in the same app. It doesn't inject anything into the game: video comes from Windows Graphics Capture and audio from per-process loopback.

![A clip open for cutting, with its tracks and export panel](docs/screenshot.png)

You need Windows 11 and a GPU with a hardware H.264 encoder (NVIDIA, AMD or Intel). Without one, clip records on the CPU at 720p and 30 fps.

## install

Run `clip-<version>-online-setup.exe` from the [releases page](https://github.com/zeo/clip/releases). The setup isn't code signed, so SmartScreen may stop it: click More info, then Run anyway. It downloads clip, checks the download's signature, and adds a Start menu entry and an uninstaller.

The first start asks for the two hotkeys, the microphone and where clips go. After that clip sits in the tray.

clip checks for an update every 6 hours and shows it in Settings, under About, where one click installs it. Updating restarts clip, which drops what the buffer holds. Uninstalling removes the start with Windows value and the auto clips files in game folders. Your clips, settings and the cache folder stay.

## privacy

There is no telemetry and no account, and clips stay on your pc. clip goes online for two things: update checks, and game art from Steam's store CDN or, if you paste a key, SteamGridDB. Auto clips only talk to the game on this pc, over 127.0.0.1.

Errors go to `clip.log` in clip's cache folder, kept to about 1 MB. A crash leaves a `crash-<time>.dmp` beside it, and the last 3 are kept. Settings > About opens that folder, and Copy system info puts the version, Windows build, GPU and encoders on the clipboard for a bug report.

## recording

| Action | Default key |
|---|---|
| save the last 30 seconds | `Alt+F9` |
| mark a moment and save the clip around it | `Alt+F10` |
| screenshot of the game, saved as a PNG | none |
| mute the microphone | none |
| start or stop a long recording | none |

Settings rebinds these and adds more, and each save key can have its own length. A key clip registers is taken from every game, which is why three of them start unbound. The hotkeys page can also copy the keys Medal, the NVIDIA App, SteelSeries Moments or AMD Software use.

Clips land in `Videos\clip-recorder\<game>`. When one is written, clip plays a sound and shows a notice in a corner of the game's monitor for 2.5 seconds. The notice doesn't take focus or appear in clips. If a save fails, the Windows error sound plays and the notice says why.

A long recording also stops when the game's recording ends or the drive has less than 2 GB free. Rewind opens what the buffer holds while recording goes on, so you can save only the part you want.

### which app is recorded

clip follows the focused window once it covers its whole monitor, as fullscreen and borderless games do. Maximized windows don't count. Settings lists the open apps, and any you switch on there are recorded in a window too. Games you switch off are never recorded.

Recording moves to a new game once it has had focus for a second. The one you left keeps recording for a minute, so its buffer is whole if you alt-tab back in that time. While both run, the buffer takes twice the RAM Settings shows. When the recorded window closes, clip waits for the next game.

### the buffer

The buffer holds from 15 seconds to 2 hours. Up to 10 minutes it stays in RAM, about 150 MB a minute at the default 20 Mbps. Longer buffers go to a hidden `.buffer` folder in the clips folder, about 9 GB an hour. Windows deletes those files when clip closes, even after a crash.

If the drive has less free space than the buffer needs plus 2 GB, or a write fails, clip goes back to 10 minutes in RAM and the top bar says why. With the buffer on disk, a marked clip starts a minute before its first mark, and rewind opens the last 10 minutes.

### marks

Marking a moment saves the clip 15 seconds later, or after half the buffer when that is shorter. Marking again during the wait moves the save on, but never so far that the first mark would fall out of the buffer. `Alt+F9` during the wait saves at once, and the marked clip still follows.

Marks show on the clip's timeline. `M` adds one at the current position and `Delete` removes the one in focus.

### auto clips

Three games can report their own big plays. Each is switched on from the auto clips page in Settings, and none of them has its memory read.

- Counter-Strike 2: 3 or more kills in a round, and aces
- Dota 2: triple kills, ultra kills and rampages
- League of Legends: multi-kills, first blood, aces, and baron, dragon and herald steals

For Counter-Strike 2 and Dota 2, clip writes `gamestate_integration_clip.cfg` into the game's cfg folder. The game reads it at start and posts its state to `127.0.0.1:41877` with a random token from the file, and clip ignores posts without it. Switching the game off removes the file. For League, clip asks Riot's live client data on `127.0.0.1:2999` once a second while the game is being recorded.

A play saves the 15 seconds before it and the 5 after, and both can be changed. Plays that come close together share one clip with a mark at each.

## library

Clips are grouped by session under the game's cover art: clips from one app saved less than 30 minutes apart go together. You can star, rename, copy and delete them, alone or several at once, and drag them into a folder, a Discord chat or a browser upload. A grid and a sortable list are both available. Screenshots, saved frames and GIFs have their own shelf.

Join writes two or more clips into one file, oldest first, with matching tracks and marks kept. It refuses clips that differ in size, frame rate or HDR.

A delete can be undone for 8 seconds, then the files go to the Recycle Bin.

Settings can limit the folder to a number of GB and clips to a number of days. Past a limit, clip deletes the oldest unstarred clips **for good**, not to the Recycle Bin, since that would not free the space. This only touches files clip wrote. On the first start, everything already in the default `Videos\clip-recorder` is taken as clip's.

The clips page in Settings can add folders from other apps, such as Medal, Outplayed, Xbox Game Bar or the NVIDIA App. clip only reads those folders, and Copy into clip copies their files across.

Steam games get their art without a key. Other games need a SteamGridDB API key, pasted on the game art page.

## editing and exporting

Opening a clip shows the video above a timeline with trim handles and one lane per audio track, each with mute and solo. `I` and `O` set the cut and `S` splits it, so one export can keep several parts. The paused frame can be saved as a PNG.

The export panel writes an MP4 or a GIF, whole or cropped to 9:16 for phones. Pick original quality, a size in MB, or a Discord limit: 20 MB without Nitro, 50 MB for Nitro Basic or a server at boost level 2, 100 MB for boost level 3, 1 GB for Nitro. The export is saved beside the clip or replaces it. When you pick a size, the finished file also goes on the clipboard.

- Audible tracks are mixed into one or kept apart. Exports to a size are always mixed, since Discord plays only the first track.
- To reach a size, clip lowers the bitrate first, then drops 60 fps to 30 and steps the picture down as far as 360p.
- 9:16 from 1080p comes out at 608x1080.
- HDR10 clips export as HEVC, which Discord may not play.
- GIFs run up to 15 seconds at 480 px on the long edge, and are made smaller if they miss the chosen size.

## keyboard and accessibility

Everything works from the keyboard, and `?` lists the keys anywhere in clip. `Ctrl+=` and `Ctrl+-` scale the window from 90 to 150%. Text meets WCAG AA contrast, screen readers announce saves, exports and errors, and clip follows Windows contrast themes and the reduced motion setting.

## audio

Each source gets its own 192 kbps AAC track:

- `game`: the captured window's process and everything it launched
- `others`: every other app playing sound (`desktop` when a whole monitor is captured)
- `voice`: Discord, when it's running
- one track per app switched on in Settings, or per `--app EXE`, named after the exe
- `mic`, when switched on in Settings or with `--mic`

Settings gives each track a volume from 0 to 200%, picks the microphone and offers push to talk. If a microphone or an app's audio is unavailable, only that track goes silent. clip retries on its own, and the tray tooltip shows the problem until it recovers.

A process belongs to one track only, so nothing is heard twice. With no `voice` or app track, `others` is a single capture of everything outside the game, so it also records Windows system sounds and the launcher that started the game.

Windows only gives a per-app capture the app's own sound and that of its direct children. clip therefore opens a capture on every process with an audio session that isn't already covered. A game several processes below its launcher, like Fortnite under the Epic Games Launcher, still reaches a track that way.

## hdr

On an HDR display, clip tonemaps to SDR with the shaders from [hdrkit](https://github.com/zeo/hdrkit). SDR content keeps its normal brightness wherever the Windows SDR brightness slider is set, and highlights roll off to white at the panel's peak. `--hdr10` keeps HDR instead, as HEVC Main10 with PQ and BT.2020. On an SDR display, or without an HEVC Main10 encoder, clip records SDR.

Switching HDR or moving the slider while recording carries into the clip. The last good frame repeats during the switch, so the frame rate holds.

## performance

clip runs at below normal CPU priority, apart from the moment it takes to answer a hotkey, and lowers its GPU thread priority, so a busy GPU schedules the game first. Closing the window destroys it instead of hiding it. The quick controls, opened from the top bar, show clip's CPU share, memory and video encoder use.

## command line

The same exe records from the command line:

```
clip capture [--monitor N | --window TEXT] [--buffer SECONDS] [--for SECONDS]
               [--fps N] [--mbps N] [--height N] [--scale FILTER] [--software] [--hdr10] [--mic] [--app EXE]... [--out FILE]
clip encoders
clip sync
clip self-test [--live]
clip uninstall
```

`capture` records for `--for` seconds (10 by default) and saves the last `--buffer` seconds (30) to `--out` (`clip.mp4`). The default output is 1080p60 H.264 at 20 Mbps. Saving copies the encoded packets into the MP4 without re-encoding, and every clip starts on a keyframe.

`encoders` lists the H.264 and HEVC Main10 encoders Media Foundation offers on the GPU clip captures with. `uninstall` removes what clip leaves outside its folder (the start with Windows value, its notification id and the auto clips files), and the uninstaller runs it.

## build from source

```
npm ci
npm run build
cargo build --release
```

Needs Rust 1.93 or newer and Node 24. The exe lands in `target\release\clip.exe` with the built page compiled in. A debug build loads the page from the Vite dev server instead, so run `npm run dev` next to `cargo run` and page edits apply without a rebuild. Only Windows 11 build 26340 with an NVIDIA GPU is tested.

## tests

`cargo test` needs no GPU. `clip self-test` runs the tonemap, HDR10 and scaling shaders against known values. It encodes two seconds of a moving pattern with every hardware and software encoder it finds, switches HDR halfway through, muxes the result with two audio tracks and reads it back. `--live` adds the sync test.

`clip sync` measures A/V sync on the real capture path. A nearly transparent window under every other window flashes six times, and a click plays at -72 dBFS with each flash. It records at the display's refresh rate unless `--fps` says otherwise. The test then finds both in the saved clip and prints how far apart they landed. It never takes focus.

`node tests/bench-gif.mjs` times the GIF encoder on frames generated in memory. Pass the path to an older checkout's `web/src/gif.ts` to compare the two revisions and check that their output bytes match.

## limits

- Store (UWP) apps sit inside an Application Frame Host window. clip names the clip folder after that host and puts the app's sound in `others`, not `game`. Untested.
- Apps running as administrator are untested: Windows may refuse capture and per-app audio to a non-elevated clip.
- AMD (AMF) and Intel (QSV) encoders are untested. The only GPU here is NVIDIA, so the software encoder and WARP stand in for them.
- An app muted or turned down in the Windows volume mixer is muted in its track as well, because process loopback taps the stream after per-app volume.
- With a `voice` or `--app` track running, Windows system sounds are left out: their audio session reports no process, so there is nothing to open a per-app capture on.
- In that case a launcher that is the game's direct parent, Steam for example, is also left out of `others`, since capturing it would record the game a second time. So is the process that started clip.
- Per-app capture reaching only direct children was measured on Windows build 26340. Microsoft's documentation says "child processes" without saying how deep. On a build that captured whole trees, a process with sound two levels below another one would be heard twice.
- Sync is measured to one display refresh, 8 ms at 120 Hz, since a flash only reaches the clip on the frame it was shown.
- The test click peaks at -72 dBFS. With headphones and the volume near maximum it may still be faintly audible.
- Auto clips are untested in a live match. The parsers are tested on saved posts shaped after Valve's game state integration and Riot's live client data documentation, not captured from the games.
- The notice, screenshot key, mic mute and long recordings are untested with a real game, since that needs live capture. The notice is kept out of captures with `WDA_EXCLUDEFROMCAPTURE`, which needs Windows 10 2004 or later.
- A screenshot waits up to 1.5 seconds for the game to draw a new frame. A game showing a still screen may draw none, and the notice says so.
- A long recording in H.264 is written as fragments of about a quarter second, and the next start rebuilds a crashed one into a playable clip up to its last whole fragment, without its track names. An HDR10 long recording's index is still written only when it stops, so a crash loses it: Windows' fragmented MP4 writer refuses HEVC.
- Other apps' folders are read one level deep: a folder inside one is a game, and folders below that are skipped. The Medal and NVIDIA App folders offered are their usual defaults, found by name only.
- The NVIDIA App hotkey preset uses the keys most guides give, and guides disagree.
- Mastering values in HDR10 files are whatever the display driver reports.
- Switching HDR was tested on a real display on build 26340 with an NVIDIA GPU. Each switch freezes the clip for about 0.4 s. After switching HDR on, Windows composes the first frames with SDR white at 80 nits, so they come out at a third of their linear brightness. That lasted from 0.13 s to 0.8 s across six switches at 60 and 120 fps. For about 1.5 s the driver reports a lower peak, which makes highlights roll off a little early.

## license

MIT or Apache-2.0, at your option. The fonts, the save sound and the Rust crates built in carry their own licenses, listed in [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md).
