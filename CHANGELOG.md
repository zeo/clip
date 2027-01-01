# changelog

dates are release-tag dates.

## [0.1.11] - 2027-01-02

### changes
- a hotkey is answered at once while a game keeps every core busy. clip runs at high priority for up to half a second to take a save and up to 1.5 s for a screenshot, which can cost the game a few frames
- exports and joins read the sound only from a second before the cut to its end, and only in the tracks that go in, so a short cut from a long clip finishes much sooner
- opening a clip reads its tracks side by side, so sound and export are ready sooner
- the first clip list after clip starts reads eight videos at a time
- while recording, clip looks only at the game's own process unless Discord or a picked app has a track of its own

### fixes
- leaving a clip, closing the window or quitting deletes the audio decoded for the editor, which took 23 MB for a 30 second clip with four tracks
- stepping quickly between clips, or reopening the window, no longer leaves the open clip without sound
- cancel stops an export or a join while its sound is being read
- a muted track that can't be read no longer fails the export
- a program's sound is no longer recorded twice when the program that started it is gone
- a broken mp4 can't make clip ask for an impossible amount of memory or read the file forever

## [0.1.10] - 2026-12-27

### fixes
- setup installs over clip while it is still open: when Windows holds on to a file for a few seconds after it closes, setup tries again for up to 10 seconds instead of failing
- setup no longer downloads WebView2, which clip does not use

## [0.1.9] - 2026-12-27

### changes
- long clip lists hold only the cards near the view, so arrow keys, hover and search stay quick with thousands of clips
- a save, star, mark or rename opens only new or changed videos and redraws only the cards that changed
- a minimized window rests while a game is recorded, and catches up when it comes back
- while recording, the display is read again only when Windows says one changed; HDR displays are still read once a second
- screenshot and GIF stills are made outside the window, and game art, logos and screenshots no longer stay in memory at full size until the window closes
- muting or soloing a track in the editor leaves the other tracks playing
- the editor's and Settings' styles load with their pages

### fixes
- the editor steps past files that are gone, and stepping between clips and looping stay consistent
- an exported image is always the frame you captured
- settings you edit while others are being applied are kept, and the drive space shown belongs to the folder you picked
- clips you select while a join runs stay selected
- saved clip dates follow your local calendar day
- keyboard focus comes back when you leave a game

## [0.1.8] - 2026-12-17

### changes
- the library loads only the pages, shelves and cards in view: Settings, the clip page, screenshots, the tour and the keys sheet load when first opened, and far cards lay out as a name and an empty still
- thumbnails and hover video are released when they scroll away or their preview ends, and the window trims its memory again once it has been closed
- library search narrows within the current results as you type and keeps rows when an edit changes nothing
- trims, joins and separate-track exports stream their audio in pages instead of holding whole tracks, and silent stretches take no memory
- MP4 indexes are read and rebuilt without keeping the whole movie index
- GIF exports build palettes and changed regions with less work and stop retrying once extra bytes can't change the size
- Steam's 600x900 cover is fetched before the 2x one

### fixes
- Cancel now stops a GIF export waiting on a media event, and trims and joins honor cancellation after the final video frame
- vertical and Page key navigation work again in clip lists, and the focused clip comes back after its session reloads
- thumbnails refresh when their file changes
- the first-run tour no longer saves settings twice
- dismissed microphone tests stop, and hidden status timers pause

## [0.1.7] - 2026-12-13

### changes
- the top-right hotkey confirmation now matches clip's interface
- GIF exports keep less temporary frame data when changes are far apart, such as a timer and subtitles
- the clip library does less work on refresh, when sorting by name, and when formatting file sizes
- HDR screenshots, disk-backed clip saves, and audio trims use less temporary memory
- paused recording and disabled League auto-clips no longer wake their background loops unnecessarily

## [0.1.6] - 2026-12-12

### fixes
- a missing microphone no longer stops a recording with “Element not found” (0x80070490). clip keeps the video and the tracks it can hear, and retries the mic automatically
- if an audio output disappears, the other tracks keep recording. the tray and recording button tooltips warn when sound may be missing and clear the warning when it returns
- a GIF keeps the end of the cut even when it falls between frames, and progress reaches 100% on still scenes too
- a mark where two cuts meet is kept only once. renaming a replaced clip no longer leaves the original behind
- a long recording that can't be finished or recovered stays on disk for another recovery attempt

## [0.1.5] - 2026-11-22

### changes
- clip runs on [ceri](https://github.com/zeo/ceri) instead of tauri: its own engine draws the app, so it no longer needs WebView2 and runs as one process instead of seven, with about half the memory (179 MB working set against 376 MB) and no CPU at all while idle. every screen looks the same as before at 100%, 150% and 200% scaling
- your view settings carry over from the tauri build on the first start
- double clicking the tray icon shows the window, as a single click does

## [0.1.4] - 2026-11-13

### fixes
- a game you alt-tab back to within a minute keeps its icon and art in the library; before, it could lose them if its first clip came after another game's

## [0.1.3] - 2026-11-12

### fixes
- HDR10 long recordings survive a crash too: clip writes their fragments itself, since Windows' fragmented mp4 writer refuses HEVC, and the next start turns them into a playable clip with its track names and HDR10 screen

## [0.1.2] - 2026-11-12

### fixes
- clip's unfinished writes end in `.clip-part`, and a start clears only those, so another app's `.part` download in the clips folder is left alone
- the editor's export waits for the clip's tracks to be read, so an export started too soon no longer comes out silent and then recycles the original or discards the rest of a rewind
- a clip whose tracks can't play in the editor exports with all of them instead of none
- after a replace or its undo, the editor reads the new file's tracks instead of playing the old ones
- a second replace inside the undo's 8 seconds no longer lets the first one's timer recycle the newer original
- two quick switches in the top bar's menu (recording an app, the microphone) both stick instead of the second undoing the first
- when the long buffer's drive fails, every track goes back to memory together, the top bar says why, and plays stop waiting for a buffer that's gone; before, a failing audio track kept a longer span than the video and the status kept the old length
- writing the long buffer to disk no longer holds up a save or a rewind
- a recording whose capture or audio fails partway (a driver reset, an encoder error) starts again by itself, up to 3 times a minute, and the top bar and clip.log say why; before, the top bar kept saying it was recording while the buffer stood still
- when the encoder lets more than 2 seconds pass without a keyframe, clip asks it for one, so a save never has to reach further back than that
- an encoder that reports an error mid-stream counts as failed instead of being waited on until it stalls
- each crash leaves its own `crash-<time>.dmp` (the last 3 are kept) with the memory the stacks point into, the open handles and thread details, and releases ship `clip.pdb`, so a dump can be read back to source lines
- every encoder clip opens is shut down when it's done with, so the GPU's encoder sessions and worker threads don't pile up across recordings, exports and switches between games
- clip no longer crashes a moment after it closes an NVIDIA encoder (seen after hours of recording and when testing encoders over and over): the driver could still be running one last task inside the encoder after clip freed it, so clip now lets go of it a second later
- a crash on the audio thread no longer stops clip from recording anything until it's restarted
- the editor streams a clip's tracks instead of decoding them whole, and draws their waveforms from peaks clip works out as it reads them, so opening an hour-long recording no longer takes gigabytes of memory or a long wait
- a second shift click redraws the range from where the first started, so it can shrink as well as grow, and shift with the arrows starts from the clip in focus
- a clip whose preview never loads stops holding up the previews after it
- the library can no longer fall back to an older list when two refreshes cross
- a star shows the moment it's pressed, so pressing S or Star twice in quick succession turns it back off; before, the second press could land before the library was read again and star the clip a second time
- the window never gets the SteamGridDB key or the game state token back (the key field offers replace and clear), a folder joins the library only once picked in Windows' folder dialog or found by clip, and a link in the clips folder that leads elsewhere no longer counts as inside it
- a debug build runs as the `dev` profile unless `CLIP_PROFILE` says otherwise (empty for none), and each profile's clips folder defaults to its own name, so a build from source leaves the installed clip's settings, single instance and clips alone
- the update check asks the next rot installer when one can read clip's install but can't look clip up, so a shared installer in Program Files no longer fails every check (`http: empty string` in clip.log) while the per-user one would have answered
- Settings > About has a Test encoders button that runs the same encode, mix and save checks as `clip self-test` and adds their lines to Copy system info
- the release build runs without the signing key, which only reaches a separate signing job that runs for `v*` tags and builds the installer tools from a pinned commit
- a long recording in H.264 survives a crash or power loss: it's written in fragments of about a quarter second, and the next start turns what was written whole into a playable clip with its track names (on NTFS drives, where clip keeps them beside the unfinished file); HDR10 long recordings are still lost, since Windows' fragmented mp4 writer refuses HEVC

## [0.1.1] - 2026-11-11

The first public release.

### recording
- the game in focus is recorded from Windows Graphics Capture, with no injection, on the GPU's NVENC, AMF or QSV encoder; with none, the CPU records at 720p, 30 fps and SDR and the top bar says so
- the buffer runs from 15 seconds to 2 hours, in RAM up to 10 minutes and in self-deleting files on disk past that
- every sound source gets its own AAC track: the game, everything else, Discord, the microphone and any app switched on
- HDR displays are tonemapped to SDR, or kept as HEVC HDR10
- Alt+F9 saves, Alt+F10 marks and saves around the mark; screenshot, mic mute, push to talk, long recording and rewind keys can be bound

### auto clips
- Counter-Strike 2 and Dota 2 clip their own big plays through game state integration, and League of Legends through Riot's live client data; plays close together make one clip named after the last

### library
- clips grouped by session, with Steam or SteamGridDB art, stars, marks, renames, a strip of each session and drag-out to Discord or a folder
- trim, split, join, 9:16 crops and exports sized for Discord, as MP4 or GIF
- cleanup by size or age deletes only files clip wrote

### app
- a three-step tour on the first start
- Settings > About checks for updates every 6 hours through the rot installer, opens the logs folder and copies system info for a bug report
- settings and the library are written whole or not at all, and a file that doesn't read is kept as `.bad`
- uninstalling takes away the start with Windows value, the notification id and the auto clips files in game folders (`clip uninstall`)
- a failed update check is written to `clip.log`

## [0.1.0] - 2026-11-11

Tagged, never published.
