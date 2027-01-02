use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, HashSet};
use std::os::windows::process::CommandExt;
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, UNIX_EPOCH};

use ceri::{AppHandle, CommandCall, MenuItem, NativeHandle, TrayConfig, TrayEvent, WindowConfig, WindowControl};
use serde::{Deserialize, Serialize};
use windows::core::{w, HSTRING, PCWSTR};
use windows::Win32::Foundation::{
    ERROR_FILE_NOT_FOUND, ERROR_NOT_FOUND, ERROR_SUCCESS, HWND, LPARAM, WAIT_TIMEOUT, WPARAM,
};
use windows::Win32::Media::Audio::{PlaySoundW, SND_MEMORY, SND_NODEFAULT};
use windows::Win32::Media::MediaFoundation::{MFStartup, MFSTARTUP_FULL, MF_VERSION};
use windows::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
use windows::Win32::System::Com::{CoInitializeEx, COINIT_MULTITHREADED};
use windows::Win32::System::Diagnostics::Debug::MessageBeep;
use windows::Win32::System::ProcessStatus::K32EmptyWorkingSet;
use windows::Win32::System::Registry::{
    RegDeleteKeyValueW, RegDeleteTreeW, RegSetKeyValueW, HKEY_CURRENT_USER, REG_SZ,
};
use windows::Win32::System::SystemInformation::GetLocalTime;
use windows::Win32::System::Threading::{
    GetCurrentProcess, GetCurrentThread, GetCurrentThreadId, SetPriorityClass, SetThreadPriority,
    BELOW_NORMAL_PRIORITY_CLASS, HIGH_PRIORITY_CLASS, THREAD_PRIORITY_NORMAL, THREAD_PRIORITY_TIME_CRITICAL,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    RegisterHotKey, UnregisterHotKey, HOT_KEY_MODIFIERS, MOD_ALT, MOD_NOREPEAT, VK_F10, VK_F9,
};
use windows::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, GetForegroundWindow, GetMessageW, IsWindow, KillTimer, MessageBoxW, MsgWaitForMultipleObjectsEx,
    PeekMessageW, PostThreadMessageW, SetTimer, MB_ICONERROR, MB_ICONHAND, MSG, MWMO_INPUTAVAILABLE, PM_NOREMOVE,
    QS_ALLINPUT, WM_APP, WM_HOTKEY, WM_TIMER,
};

use crate::art::{self, Art};
use crate::capture::Target;
use crate::focus::{self, Follow};
use crate::library::{self, Clip, Marks};
use crate::ring::{room, Spool, IN_MEMORY, ROOM, SECOND};
use crate::update::{self, Update};
use crate::{hdr, notice, toast, Options, Session, Tape};

// capscr's capture sound
static SAVED: &[u8] = include_bytes!("../assets/saved.wav");
const RUN_KEY: PCWSTR = w!(r"Software\Microsoft\Windows\CurrentVersion\Run");
const WM_RESTART: u32 = WM_APP;
const WM_HOTKEYS: u32 = WM_APP + 1;
// wparam 1 lets go of every hotkey so the keys of one being bound reach the window, 0 takes them back
const WM_HOLD: u32 = WM_APP + 2;
// wparam 1 pauses, 0 resumes
const WM_PAUSE: u32 = WM_APP + 3;
// a game reported a big play, waiting in the plays channel
const WM_PLAY: u32 = WM_APP + 4;
// the window closed
const WM_CLOSED: u32 = WM_APP + 5;
const RECORDER_MS: u32 = 250;
// start-up and a closed window's teardown still touch pages after ceri's own trims, so this
// long after either the working set is trimmed once more while no window is open
const SETTLED_MS: u32 = 10_000;
// the long side and jpeg quality of the window's stills, as Thumb.svelte makes a video's
const STILL_SIDE: u32 = 640;
const STILL_QUALITY: f32 = 0.82;
const WAITING: &str = "waiting for a game";
const PAUSED: &str = "paused";
const SAVE: usize = 1;
const MARK: usize = 2;
const SHOT: usize = 3;
const MIC: usize = 4;
const RECORD: usize = 5;
const REWIND: usize = 6;
// the tail of a whole buffer saved to be cut down, which its cuts drop from their names
const REWOUND: &str = " rewind";
// hotkey ids from here on are indexes into the settings' hotkeys
const HOTKEY: usize = 100;
// a marked clip saves itself this long after the newest mark, so the moment sits mid clip
const LEAD: Duration = Duration::from_secs(15);
// an app left a moment ago keeps recording this long, so alt+tabbing back finds its buffer whole
const GRACE: Duration = Duration::from_secs(60);

#[derive(Serialize, Deserialize, Clone, PartialEq)]
#[serde(default, rename_all = "camelCase")]
pub struct Settings {
    buffer: u32,
    fps: u32,
    height: u32,
    mbps: u32,
    hdr10: bool,
    mic: bool,
    /// exe names that get a track each
    apps: Vec<String>,
    /// exe names recorded in a window too, not only covering a monitor
    record: Vec<String>,
    folder: PathBuf,
    /// other apps' clip folders the library lists and never changes
    sources: Vec<PathBuf>,
    start_with_windows: bool,
    /// whole gigabytes the clips folder may hold, 0 for no limit
    cap: u32,
    /// a steamgriddb api key, for art of games steam doesn't have
    steamgriddb: String,
    #[serde(deserialize_with = "known")]
    hotkeys: Vec<Hotkey>,
    /// track name to volume in percent, 100 when missing
    volumes: BTreeMap<String, u32>,
    /// a capture endpoint id, empty for the default microphone
    mic_device: String,
    /// a virtual key the microphone is only heard while held, 0 for always
    push_to_talk: u32,
    sound: bool,
    /// percent of the saved sound's own level
    sound_volume: u32,
    notify: bool,
    /// days an unstarred clip is kept, 0 for ever
    keep_days: u32,
    open_on_start: bool,
    close_to_tray: bool,
    /// lowercase exe names never recorded
    ignore: Vec<String>,
    /// a note in a corner of the game's screen on saves and key presses
    notice: bool,
    #[serde(deserialize_with = "or_default")]
    notice_corner: notice::Corner,
    /// ids of the games whose big plays save a clip
    auto: Vec<String>,
    /// seconds an auto clip keeps before the first play and after the last
    auto_before: u32,
    auto_after: u32,
    /// what the valve games' cfg proves itself with
    gsi_token: String,
}

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq)]
struct Hotkey {
    action: Action,
    /// MOD_ALT, MOD_CONTROL, MOD_SHIFT and MOD_WIN bits
    #[serde(default)]
    mods: u32,
    /// a virtual key code, 0 for none
    #[serde(default)]
    key: u32,
    /// how much of the buffer a save keeps, 0 for all of it
    #[serde(default)]
    seconds: u32,
}

/// Keeps the entries that parse, so a hotkey of an action clip doesn't know drops alone.
fn known<'de, D: serde::Deserializer<'de>, T: serde::de::DeserializeOwned>(from: D) -> Result<Vec<T>, D::Error> {
    let all = Vec::<serde_json::Value>::deserialize(from)?;
    Ok(all.into_iter().filter_map(|one| serde_json::from_value(one).ok()).collect())
}

fn or_default<'de, D: serde::Deserializer<'de>, T: serde::de::DeserializeOwned + Default>(
    from: D,
) -> Result<T, D::Error> {
    Ok(serde_json::from_value(serde_json::Value::deserialize(from)?).unwrap_or_default())
}

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq)]
#[serde(rename_all = "lowercase")]
enum Action {
    Save,
    Mark,
    Shot,
    Mic,
    Record,
    Rewind,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            buffer: 30,
            fps: 60,
            height: 1080,
            mbps: 20,
            hdr10: false,
            mic: false,
            apps: Vec::new(),
            record: Vec::new(),
            folder: PathBuf::new(),
            sources: Vec::new(),
            start_with_windows: false,
            cap: 0,
            steamgriddb: String::new(),
            hotkeys: vec![
                Hotkey { action: Action::Save, mods: MOD_ALT.0, key: VK_F9.0 as u32, seconds: 0 },
                Hotkey { action: Action::Mark, mods: MOD_ALT.0, key: VK_F10.0 as u32, seconds: 0 },
            ],
            volumes: BTreeMap::new(),
            mic_device: String::new(),
            push_to_talk: 0,
            sound: true,
            sound_volume: 100,
            notify: false,
            keep_days: 0,
            open_on_start: false,
            close_to_tray: true,
            ignore: Vec::new(),
            notice: true,
            notice_corner: notice::Corner::TopRight,
            auto: Vec::new(),
            auto_before: 15,
            auto_after: 5,
            gsi_token: String::new(),
        }
    }
}

impl Settings {
    fn options(&self) -> Options {
        Options {
            buffer: self.buffer.clamp(5, 7200),
            fps: self.fps,
            mbps: self.mbps,
            height: self.height,
            filter: hdr::Filter::Area,
            software: false,
            hdr10: self.hdr10,
            spool: Some(spool(&self.folder)),
        }
    }

    /// Whether moving from `self` to `next` needs a new session.
    fn records_differently(&self, next: &Self) -> bool {
        let audio = |s: &Self| (s.mic, s.apps.clone(), s.volumes.clone(), s.mic_device.clone(), s.push_to_talk);
        (self.buffer, self.fps, self.height, self.mbps, self.hdr10, &self.ignore, audio(self))
            != (next.buffer, next.fps, next.height, next.mbps, next.hdr10, &next.ignore, audio(next))
    }
}

#[derive(Serialize, Clone, Default)]
struct Status {
    recording: bool,
    app: String,
    /// the recorded app's lowercase exe name
    exe: String,
    message: String,
    paused: bool,
    hotkeys: Vec<Bound>,
    mic_muted: bool,
    /// ms since 1970 a long recording started at, 0 when none runs
    taping: u64,
    /// no hardware encoder was found, so the cpu encodes at 720p30
    on_cpu: bool,
    /// the encoder, size, rate and colour being recorded
    summary: String,
}

#[derive(Serialize, Clone)]
struct Bound {
    #[serde(flatten)]
    hotkey: Hotkey,
    /// another app holds the key
    taken: bool,
}

struct Shared {
    settings: Arc<Mutex<Settings>>,
    status: Arc<Mutex<Status>>,
    file: PathBuf,
    marks: Arc<Mutex<Marks>>,
    marks_file: PathBuf,
    videos: Mutex<library::Videos>,
    /// stills and decoded audio for the window, safe to lose
    cache: PathBuf,
    editing: crate::export::preview::Editing,
    /// the run value that starts clip with windows
    login: String,
    /// the app id notifications come from
    identifier: String,
    first: AtomicBool,
    recorder: u32,
    /// made when the quick panel first asks
    meter: Mutex<Option<crate::cost::Meter>>,
    /// why the valve games can't be heard, if they can't
    deaf: Option<String>,
    league: crate::events::LeagueWatch,
    /// files that couldn't be read at start, for the window to say once
    damaged: Mutex<Vec<String>>,
    /// the last update check and the installer to update with
    update: Arc<Mutex<(Update, Option<update::Owner>)>>,
    /// folders clip itself showed or found, the only new ones apply takes, since each opens to the window
    offered: Mutex<Vec<PathBuf>>,
}

static SHARED: OnceLock<Shared> = OnceLock::new();
static APP: OnceLock<AppHandle> = OnceLock::new();

fn shared() -> Result<&'static Shared, String> {
    SHARED.get().ok_or_else(|| "clip is still starting".to_string())
}

fn handle() -> &'static AppHandle {
    APP.get().expect("the app is kept before it runs")
}

/// Runs clip from the tray, keeping the last stretch of the focused app ready to save.
pub fn run(restarted: bool) {
    if let Err(e) = serve(restarted) {
        unsafe { MessageBoxW(None, &HSTRING::from(e), w!("clip"), MB_ICONERROR) };
    }
}

/// `restarted` after a crash, when the window stays hidden so a game in front keeps its screen
fn serve(restarted: bool) -> Result<(), String> {
    // below normal, not background mode, which would also let windows page out the buffer
    let _ = unsafe { SetPriorityClass(GetCurrentProcess(), BELOW_NORMAL_PRIORITY_CLASS) };
    // a profile runs a separate clip beside the usual one, with its own settings, single instance and clips
    // folder; a debug build is dev unless told otherwise, and an empty profile is the usual clip
    let profile = std::env::var("CLIP_PROFILE").ok().or_else(|| cfg!(debug_assertions).then(|| "dev".to_string()));
    let suffix = match profile {
        Some(p) if !p.is_empty() && p.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') => format!("-{p}"),
        _ => String::new(),
    };
    // sfmg, once called clip, holds Clip for its install and library folders, run value and lt.rot.clip, and windows ignores case
    let name = format!("clip-recorder{suffix}");
    let identifier = format!("lt.rot.{name}");
    let menu = vec![
        MenuItem::new("save", "save clip"),
        MenuItem::new("rewind", "rewind the buffer"),
        MenuItem::new("shot", "take screenshot"),
        MenuItem::new("record", "start recording"),
        MenuItem::Separator,
        MenuItem::check("mic", "mute microphone", false),
        MenuItem::check("pause", "pause recording", false),
        MenuItem::new("show", "open clip"),
        MenuItem::new("folder", "open clips folder"),
        MenuItem::Separator,
        MenuItem::new("quit", "quit"),
    ];
    // older releases kept view settings in webview2 storage under the same identifier
    let webview_storage = ceri::dirs::local_data()
        .ok_or("there's no folder for app data")?
        .join(&identifier)
        .join("EBWebView/Default/Local Storage/leveldb");
    let failed = Rc::new(Cell::new(None));
    let app = ceri::App::new()
        .identifier(&identifier)
        .import_local_storage(webview_storage, "http://tauri.localhost")
        .version(env!("CARGO_PKG_VERSION"))
        .icon(include_bytes!("../icons/icon.png"))
        .assets(ceri::embedded_assets!())
        // a debug build loads the pages from `npm run dev` so edits show up live
        .dev_url("http://localhost:1420")
        // the devtools port drives every command, so only a separate profile serves it, as
        // chrome refuses remote debugging on the default profile
        .devtools(!suffix.is_empty())
        .content_security_policy(
            "default-src 'self'; media-src 'self' https://files.ceri.invalid; \
             img-src 'self' data: https://files.ceri.invalid; \
             connect-src 'self' https://files.ceri.invalid; \
             style-src 'self' 'unsafe-inline'; font-src 'self'",
        )
        .capabilities(ceri::Capabilities::new(vec![ceri::Grant {
            windows: vec!["main".into()],
            origins: vec![ceri::APP_ORIGIN.into()],
            commands: vec!["*".into()],
        }]))
        // closing the window only hides clip in the tray
        .keep_running()
        // a second copy would record everything twice, so launching again opens the window instead
        .single_instance(|app, _, _| show(app))
        .tray(
            TrayConfig { tooltip: "clip: starting".into(), menu, ..TrayConfig::default() },
            |app, event| match event {
                TrayEvent::Click | TrayEvent::DoubleClick => show(app),
                TrayEvent::Menu(id) => chosen(app, &id),
            },
        )
        .on_start({
            let failed = failed.clone();
            move |app| {
                if let Err(e) = start_up(app, &name, &identifier, restarted) {
                    failed.set(Some(e));
                    app.exit();
                }
            }
        })
        .on_close_requested(|app, _| {
            remember(app);
            if shared().is_ok_and(|shared| !shared.settings.lock().expect("settings poisoned").close_to_tray) {
                app.exit();
            }
            true
        })
        // a key box focused as the window went holds the hotkeys off, so they come back with it
        .on_closed(|_, _| {
            if let Ok(shared) = shared() {
                post(shared.recorder, WM_HOLD, 0);
                post(shared.recorder, WM_CLOSED, 0);
                drop_audio(shared, None);
            }
        })
        // a long recording only plays once it's closed, so quitting closes it first
        .on_exit(|| {
            let Ok(shared) = shared() else { return };
            drop_audio(shared, None);
            let taping = || shared.status.lock().expect("status poisoned").taping != 0;
            if taping() {
                post(shared.recorder, WM_HOTKEY, RECORD);
                let until = Instant::now() + Duration::from_secs(10);
                while taping() && Instant::now() < until {
                    std::thread::sleep(Duration::from_millis(50));
                }
            }
        });
    let _ = APP.set(app.handle());
    commands(app).run()?;
    failed.take().map_or(Ok(()), Err)
}

fn start_up(app: &AppHandle, name: &str, identifier: &str, restarted: bool) -> Result<(), String> {
    let dir = ceri::dirs::config().ok_or("there's no folder for settings")?.join(name);
    let file = dir.join("settings.json");
    let marks_file = dir.join("library.json");
    let cache = ceri::dirs::cache().ok_or("there's no folder for the cache")?.join(name);
    let _ = std::fs::create_dir_all(&dir);
    let _ = std::fs::create_dir_all(&cache);
    crate::log::open(&cache.join("clip.log"));
    crate::crash::guard(&cache);
    // not the whole cache, which holds crash dumps and the log
    for part in ["thumbs", "art", "icons", "app-icons", "audio"] {
        app.files().allow(cache.join(part))?;
    }
    let icon = cache.join("icon.png");
    if let Err(e) = std::fs::write(&icon, include_bytes!("../icons/icon.png"))
        .map_err(|e| e.to_string())
        .and_then(|()| toast::register(identifier, "clip", &icon).map_err(|e| e.to_string()))
    {
        crate::log::write(format_args!("notifications can't show clip's name and icon: {e}"));
    }
    let mut damaged = Vec::new();
    let stored = library::read_json::<Settings>(&file).unwrap_or_else(|e| {
        damaged.push(format!("Settings were reset: {e}"));
        None
    });
    let first = stored.is_none() && damaged.is_empty();
    let had = stored.is_some();
    let mut settings = stored.unwrap_or_default();
    let default_folder = ceri::dirs::videos().ok_or("there's no videos folder")?.join(name);
    if settings.folder.as_os_str().is_empty() {
        settings.folder = default_folder.clone();
    }
    let (mut library, problem) = Marks::load(&marks_file);
    damaged.extend(problem.map(|e| format!("Stars and marks were reset: {e}")));
    library.seed(&default_folder);
    if let Err(e) = library.store(&marks_file) {
        crate::log::write(e);
    }
    damaged.iter().for_each(crate::log::write);
    let marks = Arc::new(Mutex::new(library));
    // a cfg carries the token, so a fresh one each start would leave the games unheard
    if settings.gsi_token.is_empty() {
        settings.gsi_token = crate::events::token();
        // before the first apply there's no file, and no game to hear
        let saved = serde_json::to_string_pretty(&settings).map_err(|e| e.to_string());
        if let Err(e) = saved.and_then(|json| match had {
            true => library::write_json(&file, &json).map_err(|e| e.to_string()),
            false => Ok(()),
        }) {
            crate::log::write(format_args!("can't save the game token: {e}"));
        }
    }
    // the games read their cfg at launch, and a steam library that moved leaves an old one behind
    for game in crate::events::GAMES.iter().filter(|game| settings.auto.iter().any(|id| id == game.id)) {
        if let Err(e) = game.connect(true, &settings.gsi_token) {
            crate::log::write(e);
        }
    }
    for dir in std::iter::once(&settings.folder).chain(&settings.sources) {
        app.files().allow(dir)?;
    }
    if settings.start_with_windows {
        if let Err(e) = run_at_login(name, true) {
            crate::log::write(format_args!("can't start with windows: {e}"));
        }
    }
    let settings = Arc::new(Mutex::new(settings));
    let status = Arc::new(Mutex::new(Status::default()));
    let (ready, recorder) = mpsc::channel();
    let (heard, plays) = mpsc::channel();
    {
        let (app, identifier, settings, status) =
            (app.clone(), identifier.to_string(), settings.clone(), status.clone());
        let library = (marks.clone(), marks_file.clone(), cache.join("thumbs"));
        std::thread::spawn(move || record(&app, &identifier, &settings, &status, &library, ready, plays));
    }
    let open_on_start = settings.lock().expect("settings poisoned").open_on_start;
    let recorder = recorder.recv().map_err(|e| e.to_string())?;
    let send = move |play| {
        if heard.send(play).is_ok() {
            post(recorder, WM_PLAY, 0);
        }
    };
    let deaf = match crate::events::bind() {
        Ok(listener) => {
            let settings = settings.clone();
            let token = move || settings.lock().expect("settings poisoned").gsi_token.clone();
            let send = send.clone();
            crate::events::listen(listener, token, move |game, play| {
                send(crate::events::Highlight::valve(game, play));
            });
            None
        }
        Err(e) => Some(format!("port {} is taken: {e}", crate::events::PORT)),
    };
    let league = {
        let status = status.clone();
        let game = crate::events::game("league").expect("league is listed");
        crate::events::watch_league(move || status.lock().expect("status poisoned").exe == game.exe, send)
    };
    league.apply(&settings.lock().expect("settings poisoned").auto);
    let update = Arc::new(Mutex::new((Update::default(), None)));
    match cfg!(debug_assertions) {
        true => update.lock().expect("update poisoned").0.error = "a dev build doesn't update".into(),
        false => {
            let (update, handle) = (update.clone(), app.clone());
            std::thread::spawn(move || loop {
                let (found, owner) = match update::check() {
                    Ok((found, owner)) => (found, Some(owner)),
                    Err(error) => {
                        crate::log::write(format_args!("update check failed: {error}"));
                        (Update { error, ..Update::default() }, None)
                    }
                };
                let changed = {
                    let mut held = update.lock().expect("update poisoned");
                    std::mem::replace(&mut *held, (found.clone(), owner)).0 != found
                };
                if changed {
                    handle.emit("update", &found);
                }
                std::thread::sleep(update::EVERY);
            });
        }
    }
    let _ = SHARED.set(Shared {
        settings,
        status,
        file,
        marks,
        marks_file,
        videos: Mutex::default(),
        cache,
        editing: Default::default(),
        login: name.into(),
        identifier: identifier.into(),
        first: AtomicBool::new(first),
        recorder,
        meter: Mutex::default(),
        deaf,
        league,
        damaged: Mutex::new(damaged),
        update,
        offered: Mutex::default(),
    });
    if !restarted && (first || open_on_start) {
        show(app);
    }
    Ok(())
}

fn post(thread: u32, message: u32, key: usize) {
    let _ = unsafe { PostThreadMessageW(thread, message, WPARAM(key), LPARAM(0)) };
}

/// What a tray menu item does.
fn chosen(app: &AppHandle, id: &str) {
    if id == "show" {
        return show(app);
    }
    let Ok(shared) = shared() else { return };
    match id {
        "save" => post(shared.recorder, WM_HOTKEY, SAVE),
        "shot" => post(shared.recorder, WM_HOTKEY, SHOT),
        "record" => post(shared.recorder, WM_HOTKEY, RECORD),
        "rewind" => post(shared.recorder, WM_HOTKEY, REWIND),
        "mic" => post(shared.recorder, WM_HOTKEY, MIC),
        "pause" => {
            let paused = shared.status.lock().expect("status poisoned").paused;
            post(shared.recorder, WM_PAUSE, !paused as usize);
        }
        "folder" => {
            let folder = shared.settings.lock().expect("settings poisoned").folder.clone();
            let _ = std::fs::create_dir_all(&folder);
            let _ = Command::new("explorer").arg(folder).spawn();
        }
        "quit" => {
            remember(app);
            app.exit();
        }
        _ => {}
    }
}

/// Brings the window up, opening it if it was closed.
fn show(app: &AppHandle) {
    let Some(windows) = app.windows() else { return };
    ceri::warm_video();
    let mut config = WindowConfig {
        label: "main".into(),
        title: "clip".into(),
        width: 1080,
        height: 700,
        minimum_width: 760,
        minimum_height: 480,
        decorations: false,
        background: [0x12, 0x13, 0x15],
        ..WindowConfig::default()
    };
    match placement() {
        Some(placed) => {
            (config.width, config.height, config.maximized) =
                (placed.width.round() as u32, placed.height.round() as u32, placed.maximized);
            if let Some((x, y)) = placed.x.zip(placed.y).filter(|&(x, y)| on_screen(windows, x, y)) {
                config.position = Some((x.round() as i32, y.round() as i32));
            }
        }
        None => config.maximized = true,
    }
    windows.open(config);
}

/// Where the window was when it last closed, in logical pixels.
#[derive(Serialize, Deserialize, Clone, Copy)]
struct Placement {
    x: Option<f64>,
    y: Option<f64>,
    width: f64,
    height: f64,
    maximized: bool,
}

fn placement_file() -> Option<PathBuf> {
    Some(shared().ok()?.file.with_file_name("window.json"))
}

fn placement() -> Option<Placement> {
    serde_json::from_str(&std::fs::read_to_string(placement_file()?).ok()?).ok()
}

fn remember(app: &AppHandle) {
    let (Some(state), Some(file)) = (app.windows().and_then(|windows| windows.state("main")), placement_file()) else {
        return;
    };
    if state.minimized {
        return;
    }
    let maximized = state.maximized;
    let placed = if maximized {
        // a maximized window's bounds are the monitor's, so the last normal ones are kept for restoring
        let last = placement().unwrap_or(Placement { x: None, y: None, width: 1080.0, height: 700.0, maximized });
        Placement { maximized, ..last }
    } else {
        let scale = state.scale;
        Placement {
            x: Some(f64::from(state.position.0) / scale),
            y: Some(f64::from(state.position.1) / scale),
            width: f64::from(state.size.0) / scale,
            height: f64::from(state.size.1) / scale,
            maximized,
        }
    };
    let json = serde_json::to_string(&placed).expect("a placement is json");
    if let Err(e) = library::write_json(&file, &json) {
        crate::log::write(format_args!("can't keep where the window was: {e}"));
    }
}

/// Whether a window placed at `x`, `y` would have its title bar on a monitor that is still there.
fn on_screen(windows: &WindowControl, x: f64, y: f64) -> bool {
    windows.monitors().iter().any(|monitor| {
        let (left, top) =
            (f64::from(monitor.position.0) / monitor.scale, f64::from(monitor.position.1) / monitor.scale);
        let (width, height) = (f64::from(monitor.size.0) / monitor.scale, f64::from(monitor.size.1) / monitor.scale);
        (left..left + width).contains(&(x + 60.0)) && (top..top + height).contains(&(y + 10.0))
    })
}

/// The commands the window calls, each answered on a thread of its own.
fn commands(app: ceri::App) -> ceri::App {
    app.blocking_json_command("settings", ceri::command!(|| settings(shared()?)))
        .blocking_json_command("status", ceri::command!(|| status(shared()?)))
        .blocking_json_command("first_run", ceri::command!(|| first_run(shared()?)))
        .blocking_json_command("damaged", ceri::command!(|| damaged(shared()?)))
        .blocking_json_command("log_folder", ceri::command!(|| log_folder(shared()?)))
        .blocking_json_command("system_info", ceri::command!(|| system_info(shared()?)))
        .blocking_json_command("test_encoders", ceri::command!(|| test_encoders()))
        .blocking_json_command("update_state", ceri::command!(|| update_state(shared()?)))
        .blocking_json_command("install_update", ceri::command!(|| install_update(handle(), shared()?)))
        .blocking_json_command(
            "apply",
            ceri::command!(|settings: Settings, sgdb: Option<String>| apply(handle(), shared()?, settings, sgdb)),
        )
        .blocking_json_command("clips", ceri::command!(|| clips(shared()?)))
        .blocking_json_command("save_clip", ceri::command!(|| save_clip(shared()?)))
        .blocking_json_command("mark_clip", ceri::command!(|| mark_clip(shared()?)))
        .blocking_json_command("take_shot", ceri::command!(|| take_shot(shared()?)))
        .blocking_json_command("toggle_mic", ceri::command!(|| toggle_mic(shared()?)))
        .blocking_json_command("toggle_recording", ceri::command!(|| toggle_recording(shared()?)))
        .blocking_json_command("rewind", ceri::command!(|| rewind(shared()?)))
        .blocking_json_command("cost", ceri::command!(|| cost(shared()?)))
        .blocking_json_command("auto_games", ceri::command!(|| auto_games(shared()?)))
        .blocking_json_command("open", ceri::command!(|path: PathBuf| open(shared()?, path)))
        .blocking_json_command("reveal", ceri::command!(|path: PathBuf| reveal(shared()?, path)))
        .blocking_json_command("audio_apps", ceri::command!(|| audio_apps()))
        .blocking_json_command("app_icons", ceri::command!(|exes: Vec<String>| app_icons(shared()?, exes)))
        .blocking_json_command("windowed_apps", ceri::command!(|| windowed_apps()))
        .blocking_json_command(
            "star",
            ceri::command!(|paths: Vec<PathBuf>, on: bool| star(handle(), shared()?, paths, on)),
        )
        .blocking_json_command(
            "rename",
            ceri::command!(|path: PathBuf, name: String| rename(handle(), shared()?, path, name)),
        )
        .blocking_json_command("delete", ceri::command!(|paths: Vec<PathBuf>| delete(handle(), shared()?, paths)))
        .blocking_json_command(
            "set_marks",
            ceri::command!(|path: PathBuf, at: Vec<f64>| set_marks(handle(), shared()?, path, at)),
        )
        .blocking_json_command("save_frame", ceri::command!(|call| save_frame(shared()?, call)))
        .blocking_json_command(
            "copy_files",
            ceri::command!(|call, paths: Vec<PathBuf>| copy_files(&call.window, shared()?, paths)),
        )
        .blocking_json_command(
            "drag_out",
            ceri::command!(|call, paths: Vec<PathBuf>| drag_out(&call.window, shared()?, paths)),
        )
        .blocking_json_command("save_thumb", ceri::command!(|call| save_thumb(shared()?, call)))
        .blocking_json_command("image_still", ceri::command!(|path: PathBuf| image_still(shared()?, path)))
        // answered on the page's own thread, so turns are in the order the pages asked
        .json_command("audio_turn", ceri::command!(|| shared()?.editing.turn()))
        .blocking_json_command(
            "track_audio",
            ceri::command!(|path: PathBuf, turn: u64| track_audio(shared()?, path, turn)),
        )
        .blocking_json_command("drop_audio", ceri::command!(|turn: u64| drop_audio(shared()?, Some(turn))))
        .blocking_json_command(
            "export",
            ceri::command!(|path: PathBuf,
                            ranges: Vec<(f64, f64)>,
                            tracks: Vec<usize>,
                            mix: bool,
                            fit: Option<u64>,
                            portrait: Option<f64>,
                            replace: bool| export(
                handle(),
                shared()?,
                path,
                ranges,
                tracks,
                mix,
                fit,
                portrait,
                replace
            )),
        )
        .blocking_json_command("join", ceri::command!(|paths: Vec<PathBuf>| join(handle(), shared()?, paths)))
        .blocking_json_command("cancel_export", ceri::command!(|| cancel_export()))
        .blocking_json_command(
            "restore_original",
            ceri::command!(|path: PathBuf| restore_original(handle(), shared()?, path)),
        )
        .blocking_json_command("drop_original", ceri::command!(|path: PathBuf| drop_original(shared()?, path)))
        .blocking_json_command("game_art", ceri::command!(|app: String| game_art(handle(), shared()?, app)))
        .blocking_json_command("pause", ceri::command!(|on: bool| pause(shared()?, on)))
        .blocking_json_command("hold_hotkeys", ceri::command!(|on: bool| hold_hotkeys(shared()?, on)))
        .blocking_json_command("key_names", ceri::command!(|| key_names()))
        .blocking_json_command("preview_sound", ceri::command!(|percent: u32| preview_sound(percent)))
        .blocking_json_command("mics", ceri::command!(|| mics()))
        .blocking_json_command("mic_level", ceri::command!(|device: String| mic_level(device)))
        .blocking_json_command("test_notification", ceri::command!(|| test_notification(shared()?)))
        .blocking_json_command("disk", ceri::command!(|folder: PathBuf| disk(folder)))
        .blocking_json_command("other_folders", ceri::command!(|| other_folders(shared()?)))
        .blocking_json_command(
            "pick_folder",
            ceri::command!(|call, from: Option<PathBuf>| pick_folder(&call.window, shared()?, from)),
        )
        .blocking_json_command(
            "import_folder",
            ceri::command!(|source: PathBuf| import_folder(handle(), shared()?, source)),
        )
}

/// A long recording, written as it goes for as long as the session it follows lives.
struct Taping {
    tape: Tape,
    recording: std::rc::Weak<Recording>,
    app: String,
    window: HWND,
    /// where it's written, for the drive's free space
    out: PathBuf,
    checked: Instant,
}

/// A session and the app window it records.
struct Recording {
    session: Session,
    window: HWND,
    app: String,
    exe: String,
}

/// A clip of big plays a game reported, saving itself once `due`.
struct Auto {
    recording: Rc<Recording>,
    marks: Vec<i64>,
    first: Instant,
    due: Instant,
    /// the latest play, which names the clip
    play: String,
    before: u32,
}

impl Auto {
    fn seconds(&self) -> Option<u32> {
        Some(self.before + self.first.elapsed().as_secs_f64().ceil() as u32)
    }

    fn tail(&self) -> String {
        format!(" {}", self.play)
    }
}

/// A clip that saves itself once `due`, holding on to its recording until then.
struct Pending {
    recording: Rc<Recording>,
    /// clock times of the marks
    marks: Vec<i64>,
    first: Instant,
    due: Instant,
}

impl Pending {
    fn mark(&mut self, at: i64, now: Instant) {
        self.marks.push(at);
        self.due = due(self.first, now, Duration::from_secs(self.recording.session.buffer() as u64));
    }

    /// How much the clip keeps: all of a buffer in memory, or of one on disk from a minute before
    /// the first mark, which spares writing out hours for one moment.
    fn seconds(&self) -> Option<u32> {
        (self.recording.session.buffer() > IN_MEMORY).then(|| self.first.elapsed().as_secs() as u32 + 60)
    }
}

/// The hidden folder in the clips folder that a buffer too long for memory goes to.
fn spool(folder: &Path) -> PathBuf {
    folder.join(".buffer")
}

/// When a clip marked first at `first` and last at `now` saves: [`LEAD`] after the newest mark,
/// but never so late that the first would have left a buffer `buffer` long.
fn due(first: Instant, now: Instant, buffer: Duration) -> Instant {
    let lead = LEAD.min(buffer / 2);
    let latest = first + buffer - lead.min(Duration::from_secs(2));
    (now + lead).min(latest).max(now)
}

/// Library paths and stills, shared with the window.
type Library = (Arc<Mutex<Marks>>, PathBuf, PathBuf);

/// Records on this thread's message loop, following the focused game, saving or marking a clip on its
/// hotkeys, and starting over on WM_RESTART.
fn record(
    app: &AppHandle,
    identifier: &str,
    settings: &Mutex<Settings>,
    status: &Mutex<Status>,
    (marks, marks_file, thumbs): &Library,
    ready: mpsc::Sender<u32>,
    plays: mpsc::Receiver<crate::events::Highlight>,
) {
    let mut msg = MSG::default();
    // the queue has to exist before anything is posted to it
    let _ = unsafe { PeekMessageW(&mut msg, None, 0, 0, PM_NOREMOVE) };
    let _ = ready.send(unsafe { GetCurrentThreadId() });
    let (bound, held, paused) = (RefCell::new(Vec::<Bound>::new()), Cell::new(false), Cell::new(false));
    let tray = app.tray().expect("the tray is made before clip starts");
    let taping_since = Cell::new(0u64);
    let settling = Cell::new(unsafe { SetTimer(None, 0, SETTLED_MS, None) });
    let rebind = || {
        let mut bound = bound.borrow_mut();
        for id in HOTKEY..HOTKEY + bound.len() {
            let _ = unsafe { UnregisterHotKey(None, id as i32) };
        }
        let hotkeys = settings.lock().expect("settings poisoned").hotkeys.clone();
        *bound = (hotkeys.into_iter().enumerate())
            .map(|(i, hotkey)| {
                let mods = HOT_KEY_MODIFIERS(hotkey.mods & 0xF) | MOD_NOREPEAT;
                let id = (HOTKEY + i) as i32;
                let taken =
                    !held.get() && hotkey.key != 0 && unsafe { RegisterHotKey(None, id, mods, hotkey.key) }.is_err();
                Bound { hotkey, taken }
            })
            .collect();
    };
    rebind();
    let pressed = |msg: &MSG| match msg.wParam.0 {
        SAVE => Some((Action::Save, 0)),
        MARK => Some((Action::Mark, 0)),
        SHOT => Some((Action::Shot, 0)),
        MIC => Some((Action::Mic, 0)),
        RECORD => Some((Action::Record, 0)),
        REWIND => Some((Action::Rewind, 0)),
        id => bound.borrow().get(id.wrapping_sub(HOTKEY)).map(|bound| (bound.hotkey.action, bound.hotkey.seconds)),
    };
    let mut timer = unsafe { SetTimer(None, 0, RECORDER_MS, None) };
    let media = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED).ok() }
        .and_then(|()| unsafe { MFStartup(MF_VERSION, MFSTARTUP_FULL) })
        .map_err(|e| e.to_string());
    // the icon only dresses up the library, a game without one still records. listing clips drops
    // the icon and art of an app with no clip, so a session coming back within its grace needs them again
    let dress = |recording: &Recording| {
        let pid = focus::pid(recording.window);
        let _ = focus::save_icon(pid, &library::icon(thumbs, &recording.app));
        if let Some(exe) = focus::exe(pid) {
            let _ = art::remember(&exe, &art::dir(thumbs, &recording.app));
        }
    };
    let begin = |window: HWND| -> Result<Rc<Recording>, String> {
        media.clone()?;
        let current = settings.lock().expect("settings poisoned").clone();
        let pid = focus::pid(window);
        let mic = current.mic.then(|| (current.mic_device.clone(), current.push_to_talk));
        let lanes = crate::audio::lanes(Some(pid), &current.apps, mic, &current.volumes);
        let session = Session::start(&current.options(), Target::Window(window), &lanes)?;
        let app = focus::app_name(pid);
        let exe = focus::exe_name(pid).unwrap_or_default();
        let recording = Recording { session, window, app, exe };
        dress(&recording);
        Ok(Rc::new(recording))
    };
    let focused = |recorded, refused| {
        let settings = settings.lock().expect("settings poisoned");
        focus::focused(&settings.record, &settings.ignore, recorded, refused)
    };
    // Both drive and audio availability can change without restarting a recording.
    let warnings = |recording: &Recording| {
        let mut text =
            recording.session.short().map_or_else(String::new, |why| format!(", a longer buffer won't fit: {why}"));
        if let Some(why) = recording.session.sound.as_ref().and_then(crate::audio::Recording::warning) {
            text.push_str(", ");
            text.push_str(why);
        }
        text
    };
    let told = RefCell::new(None);
    let report = |recording: &Result<Rc<Recording>, String>| {
        let message = recording.as_deref().ok().map(warnings);
        let hotkeys = bound.borrow().clone();
        let taken = if hotkeys.iter().any(|bound| bound.taken) { ", a hotkey is taken by another app" } else { "" };
        let (mic_muted, taping) = (crate::audio::MIC_MUTED.load(Ordering::Relaxed), taping_since.get());
        let next = match recording {
            Err(e) => Status {
                message: format!("{e}{taken}"),
                paused: paused.get(),
                hotkeys,
                mic_muted,
                taping,
                ..Status::default()
            },
            Ok(recording) => Status {
                recording: true,
                app: recording.app.clone(),
                exe: recording.exe.clone(),
                message: format!(
                    "keeping the last {}{}{taken}",
                    length(recording.session.buffer()),
                    message.as_deref().unwrap_or_default()
                ),
                paused: false,
                hotkeys,
                mic_muted,
                taping,
                on_cpu: recording.session.on_cpu,
                summary: recording.session.summary.clone(),
            },
        };
        *told.borrow_mut() = message;
        tray.set_checked("pause", next.paused);
        tray.set_checked("mic", next.mic_muted);
        tray.set_text("record", if next.taping == 0 { "start recording" } else { "stop recording" });
        tray.set_tooltip(&match next.recording {
            true => format!("clip: recording {}, {}", next.app, next.message),
            false => format!("clip: {}", next.message),
        });
        app.emit("status", &next);
        *status.lock().expect("status poisoned") = next;
    };
    // nothing shows over clip's own window, where the window says it
    let note = |text: &str, bad: bool, game: HWND| {
        let corner = {
            let settings = settings.lock().expect("settings poisoned");
            settings.notice.then_some(settings.notice_corner)
        };
        if let Some(corner) = corner.filter(|_| !focus::ours(unsafe { GetForegroundWindow() })) {
            let text: String = match text.chars().count() {
                ..=90 => text.into(),
                _ => text.chars().take(89).chain(['\u{2026}']).collect(),
            };
            notice::show(&text, bad, corner, game);
        }
    };
    let feedback = |text: String, bad: bool, game: HWND| {
        let sound = {
            let settings = settings.lock().expect("settings poisoned");
            settings.sound.then_some(settings.sound_volume)
        };
        match (bad, sound) {
            (true, _) => {
                let _ = unsafe { MessageBeep(MB_ICONHAND) };
            }
            (false, Some(volume)) => play_saved(volume),
            (false, None) => {}
        }
        note(&text, bad, game);
        app.emit("saved", (text, bad));
    };
    // writes the buffer into the game's folder with its marks, and lets the library know
    let keep = |recording: &Recording, marked: &[i64], seconds: Option<u32>, tail: &str| {
        let (folder, cap, keep_days) = {
            let settings = settings.lock().expect("settings poisoned");
            (settings.folder.clone(), settings.cap, settings.keep_days)
        };
        let dir = folder.join(&recording.app);
        let (saved, out) = std::fs::create_dir_all(&dir)
            .map_err(|e| format!("can't make {}: {e}", dir.display()))
            .map(|()| free(&dir, tail, "mp4"))
            .and_then(|out| Ok((recording.session.save(&out, seconds)?, out)))?;
        let mut marks = marks.lock().expect("marks poisoned");
        let at: Vec<f64> = marked
            .iter()
            .map(|&at| (at - saved.start) as f64 / SECOND as f64)
            .filter(|at| (0.0..=saved.seconds).contains(at))
            .collect();
        marks.mark(&folder, &out, at);
        marks.wrote(&out);
        trim(&folder, &mut marks, marks_file, cap, keep_days);
        app.emit("clips", ());
        Ok::<_, String>((saved, out))
    };
    let save = |recording: &Recording, marked: &[i64], seconds: Option<u32>, tail: &str| {
        let (sound, notify) = {
            let settings = settings.lock().expect("settings poisoned");
            (settings.sound.then_some(settings.sound_volume), settings.notify)
        };
        let saved = keep(recording, marked, seconds, tail);
        match &saved {
            Ok(_) => {
                if let Some(volume) = sound {
                    play_saved(volume);
                }
            }
            Err(_) => {
                let _ = unsafe { MessageBeep(MB_ICONHAND) };
            }
        }
        if notify {
            let id = identifier;
            let _ = match &saved {
                Ok((saved, out)) => {
                    let body = format!("{}, {:.0} s, {}", recording.app, saved.seconds, size(saved.bytes as u64));
                    toast::show(id, "Clip saved", &body, Some(out), true)
                }
                Err(e) => toast::show(id, "Clip not saved", e, None, true),
            };
        }
        // the window says it too, where a screen reader hears it
        app.emit(
            "saved",
            match &saved {
                Ok((saved, _)) => {
                    (format!("Saved {:.0} s of {}, {}", saved.seconds, recording.app, size(saved.bytes as u64)), false)
                }
                Err(e) => (format!("Clip not saved: {e}"), true),
            },
        );
        match &saved {
            Ok((saved, _)) => {
                note(&format!("Saved {:.0} s of {}", saved.seconds, recording.app), false, recording.window)
            }
            Err(e) => note(&format!("Clip not saved: {e}"), true, recording.window),
        }
        if let Err(e) = saved {
            tray.set_tooltip(&format!("clip: {e}"));
        }
    };
    {
        let (folder, cap, keep_days) = {
            let settings = settings.lock().expect("settings poisoned");
            (settings.folder.clone(), settings.cap, settings.keep_days)
        };
        for path in library::settle(&folder) {
            crate::log::write(format!("rebuilt {} after clip stopped mid-recording", path.display()));
            wrote(marks, marks_file, &path);
        }
        Spool::clear(&spool(&folder));
        trim(&folder, &mut marks.lock().expect("marks poisoned"), marks_file, cap, keep_days);
    }
    let shoot = |recording: &Recording| {
        let folder = settings.lock().expect("settings poisoned").folder.clone();
        let dir = folder.join(&recording.app);
        let still = hurried(|| recording.session.still());
        outrank(false);
        let taken = still.and_then(|still| {
            std::fs::create_dir_all(&dir).map_err(|e| format!("can't make {}: {e}", dir.display()))?;
            let out = free(&dir, "", "png");
            let (width, height) = (still.width, still.height);
            focus::png(width, height, &still.into_bgra(), &out).map_err(|e| e.to_string())?;
            wrote(marks, marks_file, &out);
            Ok((width, height))
        });
        match taken {
            Ok((width, height)) => {
                feedback(format!("Screenshot of {} saved, {width}x{height}", recording.app), false, recording.window);
                app.emit("clips", ());
            }
            Err(e) => feedback(format!("Screenshot not saved: {e}"), true, recording.window),
        }
    };
    let mut taping: Option<Taping> = None;
    let stop_tape = |taping: Taping, why: Option<&str>| {
        outrank(false);
        let Taping { tape, app: game, window, out, .. } = taping;
        taping_since.set(0);
        match tape.finish() {
            Ok(saved) => {
                let length = saved.seconds as u64;
                let length = format!("{}:{:02}", length / 60, length % 60);
                let text = match why {
                    Some(why) => format!("Recording saved, {length} of {game}, {why}"),
                    None => format!("Recording saved, {length} of {game}"),
                };
                feedback(text, false, window);
                let (folder, cap, keep_days) = {
                    let settings = settings.lock().expect("settings poisoned");
                    (settings.folder.clone(), settings.cap, settings.keep_days)
                };
                let mut marks = marks.lock().expect("marks poisoned");
                marks.wrote(&out);
                trim(&folder, &mut marks, marks_file, cap, keep_days);
                app.emit("clips", ());
            }
            Err(e) => feedback(format!("Recording not saved: {e}"), true, window),
        }
    };
    let mut current: Result<Rc<Recording>, String> = Err(WAITING.into());
    let mut previous: Option<(Rc<Recording>, Instant)> = None;
    let mut pending: Option<Pending> = None;
    let mut auto: Option<Auto> = None;
    let mut follow = Follow::default();
    let mut refused = None;
    let mut restart = true;
    // when sessions that ended on their own were started again, at most three a minute
    let mut revived: Vec<Instant> = Vec::new();
    loop {
        if restart {
            restart = false;
            if let Some(early) = pending.take() {
                save(&early.recording, &early.marks, early.seconds(), "");
            }
            if let Some(early) = auto.take() {
                save(&early.recording, &early.marks, early.seconds(), &early.tail());
            }
            // the old sessions let go of the encoder before the new one opens its own
            previous = None;
            drop(std::mem::replace(&mut current, Err(if paused.get() { PAUSED } else { WAITING }.into())));
            refused = None;
            if let Some(window) = focused(None, None).filter(|_| !paused.get()) {
                current = begin(window);
                refused = current.is_err().then_some(window);
            }
            report(&current);
        }
        if !recorder_message(&mut msg, &mut timer, paused.get(), taping.is_some()) {
            break;
        }
        // the notice's own paints and timers
        if !msg.hwnd.is_invalid() {
            unsafe { DispatchMessageW(&msg) };
            continue;
        }
        if msg.message == WM_TIMER {
            if settling.get() != 0 && msg.wParam.0 == settling.get() {
                let _ = unsafe { KillTimer(None, settling.take()) };
                if app.windows().is_some_and(|windows| windows.state("main").is_none()) {
                    let _ = unsafe { K32EmptyWorkingSet(GetCurrentProcess()) };
                }
                continue;
            }
            // KillTimer doesn't remove a tick already in the queue.
            if msg.wParam.0 != timer {
                continue;
            }
            if let Some((why, window)) = current.as_ref().ok().and_then(|r| Some((r.session.dead()?, r.window))) {
                crate::log::write(format_args!("recording ended on its own: {why}"));
                if revive(&mut revived, Instant::now()) {
                    restart = true;
                } else {
                    current = Err(format!("{why}, recording stopped after starting again 3 times in a minute"));
                    refused = Some(window);
                    report(&current);
                }
            }
            if current.as_deref().ok().map(warnings) != *told.borrow() {
                report(&current);
            }
            if let Some(mut running) = taping.take() {
                let gone = running.recording.upgrade().is_none();
                let left = (running.checked.elapsed() > Duration::from_secs(5)).then(|| {
                    running.checked = Instant::now();
                    room(&running.out)
                });
                let why = match running.tape.pull() {
                    Err(e) => Some(e),
                    Ok(()) if left.is_some_and(|left| left < ROOM) => Some("the drive is nearly full".into()),
                    Ok(()) if gone => Some("its recording ended".into()),
                    Ok(()) => None,
                };
                match why {
                    Some(why) => {
                        stop_tape(running, Some(&why));
                        report(&current);
                    }
                    None => taping = Some(running),
                }
            }
        }
        let gone = |w: HWND| !unsafe { IsWindow(Some(w)) }.as_bool();
        let recorded = current.as_ref().ok().map(|r| r.window);
        let back = previous.as_ref().map(|(r, _)| r.window);
        let next = match msg.message {
            WM_RESTART => {
                restart = true;
                None
            }
            WM_HOTKEYS | WM_HOLD => {
                if msg.message == WM_HOLD {
                    held.set(msg.wParam.0 == 1);
                }
                rebind();
                report(&current);
                None
            }
            WM_CLOSED => {
                if settling.get() != 0 {
                    let _ = unsafe { KillTimer(None, settling.get()) };
                }
                settling.set(unsafe { SetTimer(None, 0, SETTLED_MS, None) });
                None
            }
            WM_PAUSE => {
                let on = msg.wParam.0 == 1;
                restart = paused.replace(on) != on;
                None
            }
            WM_PLAY => {
                let (on, before, after) = {
                    let settings = settings.lock().expect("settings poisoned");
                    (settings.auto.clone(), settings.auto_before, settings.auto_after)
                };
                for play in plays.try_iter() {
                    // a play only counts in its own game's recording, while that game is switched on
                    let Some(recording) = current.as_ref().ok().filter(|r| play.applies(&r.exe, &on)) else {
                        continue;
                    };
                    let (now, at) = (Instant::now(), recording.session.clock.now());
                    if let Some(other) = auto.take_if(|a| !Rc::ptr_eq(&a.recording, recording)) {
                        save(&other.recording, &other.marks, other.seconds(), &other.tail());
                    }
                    // plays close together make one clip, named after the last
                    let clip = auto.get_or_insert_with(|| Auto {
                        recording: recording.clone(),
                        marks: Vec::new(),
                        first: now,
                        due: now,
                        play: String::new(),
                        before,
                    });
                    clip.marks.push(at);
                    clip.due = now + Duration::from_secs(after as u64);
                    clip.play = play.name;
                }
                None
            }
            WM_TIMER if paused.get() => None,
            WM_TIMER => {
                if previous.as_ref().is_some_and(|(r, left)| left.elapsed() > GRACE || gone(r.window)) {
                    previous = None;
                }
                let recorded = recorded.filter(|&w| !gone(w));
                if recorded.is_none() && current.is_ok() {
                    current = Err(WAITING.into());
                    report(&current);
                }
                if let Some(due) = pending.take_if(|due| due.due <= Instant::now()) {
                    save(&due.recording, &due.marks, due.seconds(), "");
                }
                if let Some(due) = auto.take_if(|due| due.due <= Instant::now()) {
                    save(&due.recording, &due.marks, due.seconds(), &due.tail());
                }
                let candidate = focused(recorded, refused);
                follow.tick(candidate, recorded, back, Instant::now())
            }
            WM_HOTKEY if pressed(&msg).is_some_and(|(action, _)| action == Action::Shot) => {
                match &current {
                    Ok(recording) => shoot(recording),
                    Err(e) => feedback(format!("Screenshot not taken: {e}"), true, HWND::default()),
                }
                None
            }
            WM_HOTKEY if pressed(&msg).is_some_and(|(action, _)| action == Action::Mic) => {
                let window = current.as_ref().map_or(HWND::default(), |r| r.window);
                if settings.lock().expect("settings poisoned").mic {
                    let muted = !crate::audio::MIC_MUTED.fetch_xor(true, Ordering::Relaxed);
                    note(if muted { "Mic muted" } else { "Mic on" }, false, window);
                    app.emit("saved", (if muted { "Mic muted" } else { "Mic on" }, false));
                    report(&current);
                } else {
                    feedback("The mic isn't recorded, turn it on in Audio".into(), true, window);
                }
                None
            }
            WM_HOTKEY if pressed(&msg).is_some_and(|(action, _)| action == Action::Record) => {
                match (taping.take(), &current) {
                    (Some(running), _) => {
                        if let Some(recording) = running.recording.upgrade() {
                            hurried(|| recording.session.catch_up());
                        }
                        stop_tape(running, None)
                    }
                    (None, Ok(recording)) => {
                        let folder = settings.lock().expect("settings poisoned").folder.clone();
                        let dir = folder.join(&recording.app);
                        let started = std::fs::create_dir_all(&dir)
                            .map_err(|e| format!("can't make {}: {e}", dir.display()))
                            .map(|()| free(&dir, " recording", "mp4"))
                            .and_then(|out| match room(&out) {
                                room if room < ROOM => Err("the drive is nearly full".to_string()),
                                _ => Ok((recording.session.tape(&out)?, out)),
                            });
                        match started {
                            Ok((tape, out)) => {
                                let now = std::time::SystemTime::now()
                                    .duration_since(UNIX_EPOCH)
                                    .map_or(1, |d| d.as_millis() as u64);
                                taping_since.set(now);
                                taping = Some(Taping {
                                    tape,
                                    recording: Rc::downgrade(recording),
                                    app: recording.app.clone(),
                                    window: recording.window,
                                    out,
                                    checked: Instant::now(),
                                });
                                note(&format!("Recording {}", recording.app), false, recording.window);
                                app.emit("saved", (format!("Recording {}", recording.app), false));
                            }
                            Err(e) => feedback(format!("Recording not started: {e}"), true, recording.window),
                        }
                    }
                    (None, Err(e)) => feedback(format!("Recording not started: {e}"), true, HWND::default()),
                }
                report(&current);
                None
            }
            WM_HOTKEY if pressed(&msg).is_some_and(|(action, _)| action == Action::Rewind) => {
                match &current {
                    Ok(recording) => {
                        hurried(|| recording.session.catch_up());
                        let marked = pending.as_ref().filter(|p| Rc::ptr_eq(&p.recording, recording));
                        // a buffer on disk rewinds its last part, the whole one can still be saved
                        let seconds = (recording.session.buffer() > IN_MEMORY).then_some(IN_MEMORY);
                        match keep(recording, marked.map_or(&[], |p| &p.marks), seconds, REWOUND) {
                            Ok((_, out)) => {
                                show(app);
                                app.emit("rewind", out);
                            }
                            Err(e) => feedback(format!("Couldn't rewind: {e}"), true, recording.window),
                        }
                    }
                    Err(e) => feedback(format!("Nothing to rewind: {e}"), true, HWND::default()),
                }
                None
            }
            WM_HOTKEY if pressed(&msg).is_some_and(|(action, _)| action == Action::Mark) => {
                match &current {
                    Ok(recording) => {
                        let (now, at) = (Instant::now(), recording.session.clock.now());
                        // marks in another app's recording make their clip now
                        if let Some(other) = pending.take_if(|p| !Rc::ptr_eq(&p.recording, recording)) {
                            save(&other.recording, &other.marks, other.seconds(), "");
                        }
                        pending
                            .get_or_insert_with(|| Pending {
                                recording: recording.clone(),
                                marks: Vec::new(),
                                first: now,
                                due: now,
                            })
                            .mark(at, now);
                    }
                    Err(_) => {
                        let _ = unsafe { MessageBeep(MB_ICONHAND) };
                    }
                }
                None
            }
            WM_HOTKEY => {
                let seconds = pressed(&msg).map(|(_, seconds)| seconds).filter(|&seconds| seconds > 0);
                // pressed straight after coming back to an app, the clip is of that app
                if let Some(back) = back.filter(|&back| focused(None, None) == Some(back)) {
                    if switch(back, &mut current, &mut previous, &begin, &dress).is_ok() {
                        report(&current);
                    }
                }
                match &current {
                    // a save while a marked clip waits keeps its marks, and the marked clip still comes
                    Ok(recording) => {
                        hurried(|| recording.session.catch_up());
                        let marked = pending.as_ref().filter(|p| Rc::ptr_eq(&p.recording, recording));
                        save(recording, marked.map_or(&[], |p| &p.marks), seconds, "");
                    }
                    Err(e) => {
                        let _ = unsafe { MessageBeep(MB_ICONHAND) };
                        tray.set_tooltip(&format!("clip: {e}"));
                    }
                }
                None
            }
            _ => None,
        };
        if let Some(window) = next {
            match switch(window, &mut current, &mut previous, &begin, &dress) {
                Ok(()) => refused = None,
                Err(e) => {
                    refused = Some(window);
                    // a running recording carries on, only the waiting note gives way to the error
                    if current.is_err() {
                        current = Err(e);
                    }
                }
            }
            report(&current);
        }
    }
}

/// Paused recorders only need posted messages, except for a long recording's last pull
/// and finish after the session drops. The notice owns a separate window timer.
fn recorder_message(msg: &mut MSG, timer: &mut usize, paused: bool, taping: bool) -> bool {
    if paused && !taping {
        if *timer != 0 && unsafe { KillTimer(None, *timer) }.is_ok() {
            *timer = 0;
        }
    } else if *timer == 0 {
        *timer = unsafe { SetTimer(None, 0, RECORDER_MS, None) };
        // If Windows can't allocate a new timer on resume, still follow games and retry.
        if *timer == 0
            && unsafe { MsgWaitForMultipleObjectsEx(None, RECORDER_MS, QS_ALLINPUT, MWMO_INPUTAVAILABLE) }
                == WAIT_TIMEOUT
        {
            *msg = MSG { message: WM_TIMER, ..Default::default() };
            return true;
        }
    }
    outrank(true);
    let more = unsafe { GetMessageW(msg, None, 0, 0) }.0 > 0;
    if msg.message != WM_HOTKEY {
        outrank(false);
    }
    more
}

/// puts this thread ahead of every ordinary one, or back to clip's below normal. the recorder waits ahead and
/// stays there from a press until it has the moment: with a game on every core windows can leave a below normal
/// thread without one for seconds, and the press would get whatever is in the buffer by then
pub fn outrank(on: bool) {
    let priority = if on { THREAD_PRIORITY_TIME_CRITICAL } else { THREAD_PRIORITY_NORMAL };
    let _ = unsafe { SetThreadPriority(GetCurrentThread(), priority) };
}

/// does `work` with every thread of clip ahead of ordinary programs, for what a press needs from the threads that
/// capture and encode
fn hurried<T>(work: impl FnOnce() -> T) -> T {
    let _ = unsafe { SetPriorityClass(GetCurrentProcess(), HIGH_PRIORITY_CLASS) };
    let done = work();
    let _ = unsafe { SetPriorityClass(GetCurrentProcess(), BELOW_NORMAL_PRIORITY_CLASS) };
    done
}

/// Whether a session that ended on its own starts again, which it does three times a minute at most.
fn revive(revived: &mut Vec<Instant>, now: Instant) -> bool {
    revived.retain(|&at| now.duration_since(at) < Duration::from_secs(60));
    let again = revived.len() < 3;
    if again {
        revived.push(now);
    }
    again
}

/// Moves recording to `window`, leaving the app it was on recording for a while in case focus
/// comes straight back.
fn switch(
    window: HWND,
    current: &mut Result<Rc<Recording>, String>,
    previous: &mut Option<(Rc<Recording>, Instant)>,
    begin: &impl Fn(HWND) -> Result<Rc<Recording>, String>,
    dress: &impl Fn(&Recording),
) -> Result<(), String> {
    let next = match previous.take() {
        Some((recording, _)) if recording.window == window => {
            dress(&recording);
            recording
        }
        // two sessions at most, so the older one goes first
        _ => begin(window)?,
    };
    let left = std::mem::replace(current, Ok(next));
    *previous =
        left.ok().filter(|left| unsafe { IsWindow(Some(left.window)) }.as_bool()).map(|left| (left, Instant::now()));
    Ok(())
}

/// A path in `dir` named after the time and `tail`, numbered when one from the same second is there.
fn free(dir: &Path, tail: &str, ext: &str) -> PathBuf {
    let t = unsafe { GetLocalTime() };
    let stamp = format!("{}-{:02}-{:02} {:02}-{:02}-{:02}", t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond);
    (1..)
        .map(|n| match n {
            1 => dir.join(format!("{stamp}{tail}.{ext}")),
            n => dir.join(format!("{stamp}{tail} {n}.{ext}")),
        })
        .find(|out| !out.exists())
        .expect("some name is free")
}

/// Records `out` as a file clip wrote, which cleanup may delete later.
fn wrote(marks: &Mutex<Marks>, marks_file: &Path, out: &Path) {
    let mut marks = marks.lock().expect("marks poisoned");
    marks.wrote(out);
    if let Err(e) = marks.store(marks_file) {
        crate::log::write(e);
    }
}

/// Deletes the oldest unstarred clips past `cap` GB or older than `keep_days`, 0 being no limit, then
/// stores the library without them.
fn trim(folder: &Path, marks: &mut Marks, marks_file: &Path, cap: u32, keep_days: u32) {
    if cap != 0 || keep_days != 0 {
        let now = std::time::SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |now| now.as_millis() as u64);
        let before = match keep_days {
            0 => 0,
            days => now.saturating_sub(days as u64 * 86_400_000),
        };
        // gigabytes as explorer and the window count them
        let cap = if cap == 0 { u64::MAX } else { (cap as u64) << 30 };
        for gone in library::trim_folder(folder, marks, cap, before) {
            marks.forget(folder, &gone);
        }
    }
    if let Err(e) = marks.store(marks_file) {
        crate::log::write(e);
    }
}

/// Plays the saved sound at `percent` of its level, on a thread of its own that keeps the scaled copy.
fn play_saved(percent: u32) {
    let wav = louder(SAVED, percent.min(150));
    std::thread::spawn(move || unsafe {
        let _ = PlaySoundW(PCWSTR(wav.as_ptr().cast()), None, SND_MEMORY | SND_NODEFAULT);
    });
}

/// A 16 bit pcm wav with its samples scaled to `percent`, clipping instead of wrapping.
fn louder(wav: &[u8], percent: u32) -> Vec<u8> {
    let mut out = wav.to_vec();
    let mut at = 12;
    while at + 8 <= out.len() {
        let size = u32::from_le_bytes(out[at + 4..at + 8].try_into().expect("four bytes")) as usize;
        let body = at + 8..(at + 8 + size).min(out.len());
        if &out[at..at + 4] == b"data" {
            for sample in out[body].as_chunks_mut::<2>().0 {
                let scaled = i16::from_le_bytes(*sample) as i32 * percent as i32 / 100;
                sample.copy_from_slice(&(scaled.clamp(i16::MIN.into(), i16::MAX.into()) as i16).to_le_bytes());
            }
            break;
        }
        // chunks are padded to an even length
        at = body.end + (size & 1);
    }
    out
}

/// What the rot installer runs before it removes clip: the run value, the notification id and the games' cfgs.
pub fn uninstall() -> Result<(), String> {
    let name = "clip-recorder";
    let mut failed = Vec::new();
    if let Err(e) = run_at_login(name, false) {
        failed.push(format!("can't remove the start with windows value: {e}"));
    }
    let id = HSTRING::from(toast::key(&format!("lt.rot.{name}")));
    match unsafe { RegDeleteTreeW(HKEY_CURRENT_USER, &id) } {
        ERROR_SUCCESS | ERROR_FILE_NOT_FOUND => {}
        other => failed.push(format!("can't remove the notification id: {}", other.to_hresult().message())),
    }
    failed.extend(crate::events::GAMES.iter().filter_map(|game| game.connect(false, "").err()));
    match failed.is_empty() {
        true => Ok(()),
        false => Err(failed.join("\n")),
    }
}

fn run_at_login(name: &str, on: bool) -> windows::core::Result<()> {
    let name = HSTRING::from(name);
    let result = if on {
        let exe = std::env::current_exe()?;
        let value = HSTRING::from(format!("\"{}\"", exe.display()));
        unsafe {
            RegSetKeyValueW(
                HKEY_CURRENT_USER,
                RUN_KEY,
                &name,
                REG_SZ.0,
                Some(value.as_ptr().cast()),
                ((value.len() + 1) * 2) as u32,
            )
        }
    } else {
        match unsafe { RegDeleteKeyValueW(HKEY_CURRENT_USER, RUN_KEY, &name) } {
            ERROR_FILE_NOT_FOUND => return Ok(()),
            other => other,
        }
    };
    result.ok()
}

/// The settings as the window sees them, without the keys clip keeps to itself.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Shown {
    #[serde(flatten)]
    settings: Settings,
    has_sgdb_key: bool,
}

fn settings(shared: &Shared) -> Shown {
    let mut settings = shared.settings.lock().expect("settings poisoned").clone();
    let has_sgdb_key = !std::mem::take(&mut settings.steamgriddb).is_empty();
    settings.gsi_token.clear();
    Shown { settings, has_sgdb_key }
}

fn status(shared: &Shared) -> Status {
    shared.status.lock().expect("status poisoned").clone()
}

fn first_run(shared: &Shared) -> bool {
    shared.first.load(Ordering::Relaxed)
}

/// What couldn't be read at start, said once.
fn damaged(shared: &Shared) -> Vec<String> {
    std::mem::take(&mut *shared.damaged.lock().expect("damaged poisoned"))
}

fn log_folder(shared: &Shared) -> Result<(), String> {
    Command::new("explorer").arg(&shared.cache).spawn().map(drop).map_err(|e| e.to_string())
}

/// clip's version, the windows build, the gpu and its encoders, and what's being recorded, for a bug report.
fn system_info(shared: &Shared) -> Result<String, String> {
    let summary = shared.status.lock().expect("status poisoned").summary.clone();
    let machine = blocking(|| crate::machine().map_err(|e| e.message()));
    let mut lines = vec![format!("clip {}", env!("CARGO_PKG_VERSION")), windows_build()];
    lines.extend(machine.unwrap_or_else(|e| vec![format!("no gpu: {e}")]));
    lines.push(match summary.is_empty() {
        true => "not recording".into(),
        false => format!("recording {summary}"),
    });
    Ok(lines.join("\n"))
}

/// The self test's lines: a short synthetic clip through each encoder this machine has, saved, cut and read back.
fn test_encoders() -> Result<Vec<String>, String> {
    blocking(|| {
        let mut lines = Vec::new();
        if let Err(e) = crate::self_test(|line| lines.push(line)) {
            lines.push(e.message());
        }
        Ok(lines)
    })
}

fn update_state(shared: &Shared) -> Update {
    shared.update.lock().expect("update poisoned").0.clone()
}

/// Quits clip for the installer, which opens it again once it's updated.
fn install_update(app: &AppHandle, shared: &Shared) -> Result<(), String> {
    let owner = {
        let held = shared.update.lock().expect("update poisoned");
        held.1.clone().filter(|_| held.0.available)
    };
    update::install(&owner.ok_or("there's no update to install")?)?;
    app.exit();
    Ok(())
}

fn windows_build() -> String {
    use windows::Win32::System::Registry::{RegGetValueW, HKEY_LOCAL_MACHINE, RRF_RT_REG_DWORD, RRF_RT_REG_SZ};
    let key = w!("SOFTWARE\\Microsoft\\Windows NT\\CurrentVersion");
    let text = |name| {
        let mut value = [0u16; 128];
        let mut size = (value.len() * 2) as u32;
        let read = unsafe {
            RegGetValueW(
                HKEY_LOCAL_MACHINE,
                key,
                name,
                RRF_RT_REG_SZ,
                None,
                Some(value.as_mut_ptr().cast()),
                Some(&mut size),
            )
        };
        match read.is_ok() {
            true => String::from_utf16_lossy(&value[..(size as usize / 2).saturating_sub(1)]),
            false => String::new(),
        }
    };
    let mut ubr = 0u32;
    let mut size = 4u32;
    let _ = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            key,
            w!("UBR"),
            RRF_RT_REG_DWORD,
            None,
            Some((&raw mut ubr).cast()),
            Some(&mut size),
        )
    };
    format!("windows {} build {}.{ubr}", text(w!("DisplayVersion")), text(w!("CurrentBuild")))
}

/// `sgdb` replaces the steamgriddb key, or clears it when empty; without it the key stays.
fn apply(app: &AppHandle, shared: &Shared, mut settings: Settings, sgdb: Option<String>) -> Result<(), String> {
    let (was, token, key) = {
        let current = shared.settings.lock().expect("settings poisoned");
        let offered = shared.offered.lock().expect("offered poisoned");
        let known = |dir: &PathBuf| *dir == current.folder || current.sources.contains(dir) || offered.contains(dir);
        if let Some(stranger) = std::iter::once(&settings.folder).chain(&settings.sources).find(|dir| !known(dir)) {
            return Err(format!("{} wasn't picked in clip", stranger.display()));
        }
        (current.auto.clone(), current.gsi_token.clone(), current.steamgriddb.clone())
    };
    // the token is clip's own and the key stays out of the window, so neither comes back from it
    settings.gsi_token = token;
    settings.steamgriddb = sgdb.map_or(key, |k| k.trim().to_string());
    if settings.folder.as_os_str().is_empty() || !settings.folder.is_absolute() {
        return Err("pick a folder for clips".into());
    }
    std::fs::create_dir_all(&settings.folder).map_err(|e| format!("can't make {}: {e}", settings.folder.display()))?;
    if let Some(bad) = settings.sources.iter().find(|dir| !dir.is_absolute()) {
        return Err(format!("{} isn't a whole path", bad.display()));
    }
    // clip's own files can be deleted by cleanup, so a folder inside it can't be read only
    let low = |dir: &Path| format!("{}\\", dir.to_string_lossy().trim_end_matches(['\\', '/']).to_lowercase());
    if let Some(inside) = settings.sources.iter().find(|dir| low(dir).starts_with(&low(&settings.folder))) {
        return Err(format!("{} is in the clips folder, so it's listed already", inside.display()));
    }
    if !(5..=60).contains(&settings.auto_before) || settings.auto_after > 30 {
        return Err("auto clips keep 5 to 60 seconds before a play and up to 30 after".into());
    }
    let save = |settings: &Settings| {
        let json = serde_json::to_string_pretty(settings).map_err(|e| e.to_string())?;
        library::write_json(&shared.file, &json).map_err(|e| format!("can't save settings: {e}"))
    };
    save(&settings)?;
    let mut failed = Vec::new();
    for game in &crate::events::GAMES {
        let on = settings.auto.iter().any(|id| id == game.id);
        if on != was.iter().any(|id| id == game.id) {
            if let Err(e) = game.connect(on, &settings.gsi_token) {
                failed.push(e);
                // a game whose cfg can't change keeps its old switch, so the setting says what's on disk
                match on {
                    true => settings.auto.retain(|id| id != game.id),
                    false => settings.auto.push(game.id.into()),
                }
            }
        }
    }
    if !failed.is_empty() {
        save(&settings)?;
    }
    run_at_login(&shared.login, settings.start_with_windows)
        .map_err(|e| format!("can't change start with windows: {e}"))?;
    for dir in std::iter::once(&settings.folder).chain(&settings.sources) {
        app.files().allow(dir)?;
    }
    shared.first.store(false, Ordering::Relaxed);
    let (restart, rebind) = {
        let mut current = shared.settings.lock().expect("settings poisoned");
        let changed = (current.records_differently(&settings), current.hotkeys != settings.hotkeys);
        *current = settings;
        shared.league.apply(&current.auto);
        changed
    };
    if rebind {
        post(shared.recorder, WM_HOTKEYS, 0);
    }
    if restart {
        post(shared.recorder, WM_RESTART, 0);
    }
    app.emit("clips", ());
    match failed.is_empty() {
        true => Ok(()),
        false => Err(failed.join("; ")),
    }
}

fn clips(shared: &Shared) -> Vec<Clip> {
    let (folder, sources) = {
        let settings = shared.settings.lock().expect("settings poisoned");
        (settings.folder.clone(), settings.sources.clone())
    };
    let thumbs = shared.cache.join("thumbs");
    let clips = library::list_and_prune(&folder, &sources, &shared.marks, &thumbs, &shared.videos);
    // a folder that's away for a moment lists nothing, which mustn't drop every game's art
    if folder.is_dir() {
        let live = shared.status.lock().expect("status poisoned").app.clone();
        library::prune_apps(&thumbs, clips.iter().map(|clip| clip.app.as_str()).chain([live.as_str()]));
    }
    clips
}

fn marked(shared: &Shared, change: impl FnOnce(&mut Marks, &Path)) -> Result<(), String> {
    let folder = shared.settings.lock().expect("settings poisoned").folder.clone();
    let mut marks = shared.marks.lock().expect("marks poisoned");
    change(&mut marks, &folder);
    marks.store(&shared.marks_file)
}

fn star(app: &AppHandle, shared: &Shared, paths: Vec<PathBuf>, on: bool) -> Result<(), String> {
    paths.iter().try_for_each(|path| listed(shared, path))?;
    marked(shared, |marks, folder| paths.iter().for_each(|path| marks.star(folder, path, on)))?;
    app.emit("clips", ());
    Ok(())
}

fn rename(app: &AppHandle, shared: &Shared, path: PathBuf, name: String) -> Result<PathBuf, String> {
    clip_in_folder(shared, &path)?;
    let to = rename_clip(&path, &name, library::recycle)?;
    marked(shared, |marks, folder| marks.moved(folder, &path, &to))?;
    app.emit("clips", ());
    Ok(to)
}

fn rename_clip(
    path: &Path,
    name: &str,
    recycle: impl FnOnce(&[PathBuf]) -> Result<(), String>,
) -> Result<PathBuf, String> {
    let to = library::renamed(path, name)?;
    discard_original(path, recycle)?;
    std::fs::rename(path, &to).map_err(|e| format!("couldn't rename: {e}"))?;
    Ok(to)
}

fn delete(app: &AppHandle, shared: &Shared, paths: Vec<PathBuf>) -> Result<(), String> {
    paths.iter().try_for_each(|path| saved_in_folder(shared, path))?;
    let recycled = library::recycle(&paths);
    // a cancelled operation can still have moved some of them
    let gone = paths.iter().filter(|path| !path.exists());
    marked(shared, |marks, folder| gone.for_each(|path| marks.forget(folder, path)))?;
    app.emit("clips", ());
    recycled
}

fn set_marks(app: &AppHandle, shared: &Shared, path: PathBuf, mut at: Vec<f64>) -> Result<(), String> {
    listed(shared, &path)?;
    at.retain(|t| t.is_finite() && *t >= 0.0);
    at.sort_by(f64::total_cmp);
    at.dedup_by(|a, b| (*a - *b).abs() < 0.05);
    marked(shared, |marks, folder| marks.mark(folder, &path, at))?;
    app.emit("clips", ());
    Ok(())
}

/// Saves the png the webview drew of a paused frame, or the gif it made of a cut, beside its clip.
/// The body is the image, so a 4k frame isn't sent as a json list of numbers, and the headers say
/// which clip and from when.
fn save_frame(shared: &Shared, call: &CommandCall) -> Result<PathBuf, String> {
    let header =
        |name: &str| call.header(name).and_then(unescape).ok_or_else(|| format!("the frame came without its {name}"));
    let path = PathBuf::from(header("clip")?);
    let at: f64 = header("at")?.parse().map_err(|_| "the frame's time isn't a number")?;
    listed(shared, &path)?;
    let dir = home(shared, &path)?;
    let Some(image) = &call.body else {
        return Err("the frame has to come as bytes".into());
    };
    let kind = match image.as_slice() {
        [0x89, b'P', b'N', b'G', b'\r', b'\n', 0x1a, b'\n', ..] => "png",
        [b'G', b'I', b'F', b'8', b'9', b'a', ..] => "gif",
        _ => return Err("a frame has to be a png or a gif".into()),
    };
    let stem = path.file_stem().unwrap_or_default().to_string_lossy().into_owned();
    let (minutes, seconds) = ((at / 60.0).floor(), at % 60.0);
    let out = (1..)
        .map(|n| match n {
            1 => dir.join(format!("{stem} {minutes}m{seconds:05.2}s.{kind}")),
            n => dir.join(format!("{stem} {minutes}m{seconds:05.2}s {n}.{kind}")),
        })
        .find(|out| !out.exists())
        .expect("some name is free");
    std::fs::write(&out, image).map_err(|e| format!("couldn't save the {kind}: {e}"))?;
    wrote(&shared.marks, &shared.marks_file, &out);
    Ok(out)
}

/// Undoes the webview's encodeURIComponent, which is how a path fits in a header.
fn unescape(text: &str) -> Option<String> {
    let mut bytes = Vec::with_capacity(text.len());
    let mut rest = text.as_bytes();
    while let [first, tail @ ..] = rest {
        if *first == b'%' {
            let hex = std::str::from_utf8(tail.get(..2)?).ok()?;
            bytes.push(u8::from_str_radix(hex, 16).ok()?);
            rest = &tail[2..];
        } else {
            bytes.push(*first);
            rest = tail;
        }
    }
    String::from_utf8(bytes).ok()
}

fn copy_files(window: &str, shared: &Shared, paths: Vec<PathBuf>) -> Result<(), String> {
    paths.iter().try_for_each(|path| listed(shared, path))?;
    crate::clipboard::copy_files(HWND(hwnd(window)? as _), &paths)
}

/// The native handle of one of clip's windows, which isn't Send while its value is.
fn hwnd(window: &str) -> Result<isize, String> {
    match handle().windows().and_then(|windows| windows.state(window)).and_then(|state| state.handle) {
        Some(NativeHandle::Win32 { hwnd }) => Ok(hwnd),
        _ => Err("the window has closed".into()),
    }
}

/// Hands the files to windows to drag out, from a dragstart in the library while the button is still down.
fn drag_out(window: &str, shared: &Shared, paths: Vec<PathBuf>) -> Result<(), String> {
    paths.iter().try_for_each(|path| listed(shared, path))?;
    let owner = hwnd(window)?;
    let (done, dropped) = mpsc::channel();
    // ole drags run on the thread that owns the window
    handle().windows().ok_or("the window has closed")?.run_on_loop(move || {
        let _ = done.send(crate::clipboard::drag_files(HWND(owner as _), &paths));
    });
    dropped.recv().map_err(|e| e.to_string())?
}

fn save_thumb(shared: &Shared, call: &CommandCall) -> Result<PathBuf, String> {
    let path = call.header("clip").and_then(unescape).map(PathBuf::from).ok_or("the still came without its clip")?;
    let jpeg = call.body.as_deref().ok_or("the still has to come as bytes")?;
    if !jpeg.starts_with(&[0xFF, 0xD8, 0xFF]) {
        return Err("a still has to be a jpeg".into());
    }
    let thumb = thumb_for(shared, &path)?;
    std::fs::write(&thumb, jpeg).map_err(|e| e.to_string())?;
    Ok(thumb)
}

/// The still of a screenshot or GIF, scaled here so the window never holds its full-size pixels.
fn image_still(shared: &Shared, path: PathBuf) -> Result<PathBuf, String> {
    let thumb = thumb_for(shared, &path)?;
    blocking(|| focus::still(&path, STILL_SIDE, STILL_QUALITY, &thumb).map_err(|e| e.to_string()))?;
    Ok(thumb)
}

/// Where the still of the library file at `path` goes, as it is now.
fn thumb_for(shared: &Shared, path: &Path) -> Result<PathBuf, String> {
    listed(shared, path)?;
    let meta = std::fs::metadata(path).map_err(|e| e.to_string())?;
    let modified = meta.modified().map_err(|e| e.to_string())?;
    let modified = modified.duration_since(UNIX_EPOCH).map_err(|e| e.to_string())?.as_millis() as u64;
    let thumbs = shared.cache.join("thumbs");
    std::fs::create_dir_all(&thumbs).map_err(|e| e.to_string())?;
    Ok(library::thumb(&thumbs, path, modified, meta.len()))
}

/// A game's cover, hero and logo as far as they're on disk. Missing ones are fetched in the background
/// and arrive in an `art` event.
fn game_art(handle: &'static AppHandle, shared: &Shared, app: String) -> Result<Art, String> {
    let mut parts = Path::new(&app).components();
    if !matches!((parts.next(), parts.next()), (Some(Component::Normal(_)), None)) {
        return Err(format!("{app} is not an app"));
    }
    let dir = art::dir(&shared.cache.join("thumbs"), &app);
    let have = art::cached(&dir, &app);
    let key = shared.settings.lock().expect("settings poisoned").steamgriddb.trim().to_string();
    if art::due(&dir, &have, &key) {
        std::thread::spawn(move || {
            if let Some(art) = art::fetch(&dir, &app, &key) {
                handle.emit("art", &art);
            }
        });
    }
    Ok(have)
}

/// Decodes every audio track of a clip to its own wav, since the webview only plays the first.
fn track_audio(shared: &Shared, path: PathBuf, turn: u64) -> Result<Vec<crate::export::preview::Track>, String> {
    listed(shared, &path)?;
    let audio = shared.cache.join("audio");
    let wanted = shared.editing.open(turn, &audio).map_err(|e| e.to_string())?;
    blocking(move || crate::export::preview::tracks(&path, &audio, || wanted.load(Ordering::Relaxed)))
}

fn drop_audio(shared: &Shared, turn: Option<u64>) {
    shared.editing.leave(turn, &shared.cache.join("audio"));
}

// one export runs at a time, the window waits on it before starting another
static CANCEL: AtomicBool = AtomicBool::new(false);

/// Saves `start` to `end` seconds of a clip with only the `tracks` asked for, mixed into one or
/// kept apart. With `fit` it comes in under that many bytes, with `portrait` it is cut to a 9:16
/// window centred that far across, and with `replace` it takes the clip's place while the clip
/// waits beside it as `.orig` for an undo. Sends `export-progress` in percent as it goes.
#[allow(clippy::too_many_arguments)] // each is a field of the request the webview sends
fn export(
    app: &AppHandle,
    shared: &Shared,
    path: PathBuf,
    ranges: Vec<(f64, f64)>,
    tracks: Vec<usize>,
    mix: bool,
    fit: Option<u64>,
    portrait: Option<f64>,
    replace: bool,
) -> Result<PathBuf, String> {
    match replace {
        true => clip_in_folder(shared, &path)?,
        false => listed(shared, &path)?,
    }
    let dir = home(shared, &path)?;
    if ranges.is_empty() || ranges.iter().any(|&(start, end)| !(start >= 0.0 && end > start)) {
        return Err("each part has to end after it starts".into());
    }
    if ranges.windows(2).any(|pair| pair[1].0 < pair[0].1) {
        return Err("the parts have to be in order and apart".into());
    }
    if fit.is_some_and(|bytes| bytes < 1_000_000) {
        return Err("the size has to be at least 1 MB".into());
    }
    CANCEL.store(false, Ordering::Relaxed);
    let progress = app.clone();
    let parts = ranges.clone();
    let out = blocking(move || {
        let stem = path.file_stem().unwrap_or_default().to_string_lossy().into_owned();
        let kind = match (fit, portrait) {
            (Some(bytes), Some(_)) => format!("{} MB 9x16", bytes / 1_000_000),
            (Some(bytes), None) => format!("{} MB", bytes / 1_000_000),
            (None, Some(_)) => "9x16".into(),
            (None, None) => "trimmed".into(),
        };
        let base = match stem.strip_suffix(REWOUND) {
            Some(base) if kind == "trimmed" => base.to_string(),
            Some(base) => format!("{base} {kind}"),
            None => format!("{stem} {kind}"),
        };
        let out = (1..)
            .map(|n| match n {
                1 => dir.join(format!("{base}.mp4")),
                n => dir.join(format!("{base} {n}.mp4")),
            })
            .find(|out| !out.exists())
            .expect("some name is free");
        let sent = Cell::new(u32::MAX);
        let report = |done: f64| {
            let percent = (done.clamp(0.0, 1.0) * 100.0) as u32;
            if sent.replace(percent) != percent {
                progress.emit("export-progress", percent);
            }
        };
        let job = crate::export::Job { fit, portrait, progress: Some(&report), cancel: Some(&CANCEL) };
        if let Err(e) = crate::export::trim(&path, &out, &parts, &tracks, mix || fit.is_some(), &job) {
            let _ = std::fs::remove_file(&out);
            return Err(e);
        }
        if replace {
            take_place(&path, &out)?;
            return Ok((path.clone(), path));
        }
        Ok((path, out))
    })
    .and_then(|(path, out)| {
        marked(shared, |marks, folder| {
            marks.mark(folder, &out, carried(marks.marks(folder, &path), &ranges));
            // a replace keeps the clip's place and whether clip wrote it
            if out != path {
                marks.wrote(&out);
            }
        })?;
        Ok(out)
    });
    app.emit("clips", ());
    out
}

/// Joins `paths` in order into one new clip beside the first, with every clip's marks moved along.
fn join(app: &AppHandle, shared: &Shared, paths: Vec<PathBuf>) -> Result<PathBuf, String> {
    if paths.len() < 2 {
        return Err("pick two clips or more to join".into());
    }
    paths.iter().try_for_each(|path| in_folder(shared, path, &["mp4"], true))?;
    let dir = home(shared, &paths[0])?;
    CANCEL.store(false, Ordering::Relaxed);
    let progress = app.clone();
    let clips = paths.clone();
    let joined = blocking(move || {
        let out = free(&dir, " joined", "mp4");
        let sent = Cell::new(u32::MAX);
        let report = |done: f64| {
            let percent = (done.clamp(0.0, 1.0) * 100.0) as u32;
            if sent.replace(percent) != percent {
                progress.emit("export-progress", percent);
            }
        };
        let job = crate::export::Job { progress: Some(&report), cancel: Some(&CANCEL), ..Default::default() };
        match crate::export::join(&clips, &out, &job) {
            Ok(starts) => Ok((out, starts)),
            Err(e) => {
                let _ = std::fs::remove_file(&out);
                Err(e)
            }
        }
    })
    .and_then(|(out, starts)| {
        marked(shared, |marks, folder| {
            let moved = paths
                .iter()
                .zip(starts)
                .flat_map(|(path, start)| marks.marks(folder, path).iter().map(move |&at| start + at));
            let moved = moved.collect();
            marks.mark(folder, &out, moved);
            marks.wrote(&out);
        })?;
        Ok(out)
    });
    app.emit("clips", ());
    joined
}

/// Where `marks` land once only the `ranges` are kept, one after another.
fn carried(marks: &[f64], ranges: &[(f64, f64)]) -> Vec<f64> {
    let mut before = 0.0;
    let mut kept = Vec::new();
    let mut previous = None;
    for &(start, end) in ranges {
        let inside = |&&at: &&f64| (start..=end).contains(&at) && previous != Some(at);
        kept.extend(marks.iter().filter(inside).map(|at| before + at - start));
        previous = Some(end);
        before += end - start;
    }
    kept
}

/// Puts `trimmed` where `clip` was, with its date, and keeps the clip beside it as `.orig`.
fn take_place(clip: &Path, trimmed: &Path) -> Result<(), String> {
    let original = clip.with_extension("mp4.orig");
    // a second replace inside the undo keeps only the newest original
    if original.exists() {
        library::recycle(std::slice::from_ref(&original))?;
    }
    let modified = std::fs::metadata(clip).and_then(|meta| meta.modified());
    let failed = |e: std::io::Error| {
        let _ = std::fs::remove_file(trimmed);
        format!("can't replace {}: {e}", clip.display())
    };
    std::fs::rename(clip, &original).map_err(failed)?;
    if let Err(e) = std::fs::rename(trimmed, clip) {
        let _ = std::fs::rename(&original, clip);
        return Err(failed(e));
    }
    // the library keeps a replaced clip in its place by date
    if let Ok(modified) = modified {
        let _ = std::fs::File::options().write(true).open(clip).and_then(|file| file.set_modified(modified));
    }
    Ok(())
}

fn cancel_export() {
    CANCEL.store(true, Ordering::Relaxed);
}

/// Undoes a replace: the trimmed clip goes to the recycle bin and the original takes its place again.
fn restore_original(app: &AppHandle, shared: &Shared, path: PathBuf) -> Result<(), String> {
    clip_in_folder(shared, &path)?;
    let original = path.with_extension("mp4.orig");
    if !original.is_file() {
        return Err("the original is gone already".into());
    }
    library::recycle(std::slice::from_ref(&path))?;
    std::fs::rename(&original, &path).map_err(|e| format!("can't put the original back: {e}"))?;
    app.emit("clips", ());
    Ok(())
}

/// Sends a replaced clip's original to the recycle bin once its undo has run out.
fn drop_original(shared: &Shared, path: PathBuf) -> Result<(), String> {
    clip_in_folder(shared, &path)?;
    discard_original(&path, library::recycle)
}

fn discard_original(path: &Path, recycle: impl FnOnce(&[PathBuf]) -> Result<(), String>) -> Result<(), String> {
    let original = path.with_extension("mp4.orig");
    match original.is_file() {
        true => recycle(&[original]),
        false => Ok(()),
    }
}

/// Runs media foundation work on a command's own thread.
fn blocking<T>(work: impl FnOnce() -> Result<T, String>) -> Result<T, String> {
    unsafe { CoInitializeEx(None, COINIT_MULTITHREADED).ok() }.map_err(|e| e.to_string())?;
    work()
}

fn pause(shared: &Shared, on: bool) {
    post(shared.recorder, WM_PAUSE, on as usize);
}

fn hold_hotkeys(shared: &Shared, on: bool) {
    post(shared.recorder, WM_HOLD, on as usize);
}

/// What the punctuation keys print on this keyboard layout, which differs from the us names.
fn key_names() -> BTreeMap<u32, String> {
    use windows::Win32::UI::Input::KeyboardAndMouse::{GetKeyboardLayout, MapVirtualKeyExW, MAPVK_VK_TO_CHAR};
    use windows::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowThreadProcessId};
    // a command runs on a thread of its own, whose layout is not the one being typed in
    let layout = unsafe { GetKeyboardLayout(GetWindowThreadProcessId(GetForegroundWindow(), None)) };
    (0xba..=0xc0)
        .chain(0xdb..=0xdf)
        .chain([0xe2])
        .filter_map(|vk| {
            // a dead key sets the top bit, and its low bits still hold the accent
            let printed = unsafe { MapVirtualKeyExW(vk, MAPVK_VK_TO_CHAR, Some(layout)) } & 0xffff;
            char::from_u32(printed).filter(|c| !c.is_control()).map(|c| (vk, c.to_uppercase().collect()))
        })
        .collect()
}

fn preview_sound(percent: u32) {
    play_saved(percent);
}

fn test_notification(shared: &Shared) -> Result<(), String> {
    let body = "Saved clips show up like this";
    toast::show(&shared.identifier, "Clip saved", body, None, true)
}

#[derive(Serialize)]
struct Disk {
    free: u64,
    total: u64,
}

/// Space on the drive a folder is on, which may not exist yet.
fn disk(folder: PathBuf) -> Result<Disk, String> {
    let found =
        folder.ancestors().find(|dir| dir.is_dir()).ok_or_else(|| format!("{} is on no drive", folder.display()))?;
    let (mut free, mut total) = (0, 0);
    unsafe { GetDiskFreeSpaceExW(&HSTRING::from(found), Some(&mut free), Some(&mut total), None) }
        .map_err(|e| e.to_string())?;
    Ok(Disk { free, total })
}

/// Seconds the way the settings say them: 30 s, 10 min, 2 h.
fn length(seconds: u32) -> String {
    match seconds {
        0..60 => format!("{seconds} s"),
        60..3600 => format!("{} min", seconds as f64 / 60.0),
        _ => format!("{} h", seconds as f64 / 3600.0),
    }
}

fn size(bytes: u64) -> String {
    match bytes {
        0x4000_0000.. => format!("{:.2} GB", bytes as f64 / (1u64 << 30) as f64),
        _ => format!("{:.1} MB", bytes as f64 / (1u64 << 20) as f64),
    }
}

fn save_clip(shared: &Shared) {
    post(shared.recorder, WM_HOTKEY, SAVE);
}

fn mark_clip(shared: &Shared) {
    post(shared.recorder, WM_HOTKEY, MARK);
}

fn take_shot(shared: &Shared) {
    post(shared.recorder, WM_HOTKEY, SHOT);
}

fn toggle_mic(shared: &Shared) {
    post(shared.recorder, WM_HOTKEY, MIC);
}

fn toggle_recording(shared: &Shared) {
    post(shared.recorder, WM_HOTKEY, RECORD);
}

fn auto_games(shared: &Shared) -> Vec<crate::events::Found> {
    crate::events::GAMES.iter().map(|game| game.found(shared.deaf.as_deref())).collect()
}

fn cost(shared: &Shared) -> crate::cost::Cost {
    shared.meter.lock().expect("meter poisoned").get_or_insert_with(crate::cost::Meter::new).read()
}

fn rewind(shared: &Shared) {
    post(shared.recorder, WM_HOTKEY, REWIND);
}

/// A clip in the clips folder, which clip may change.
fn clip_in_folder(shared: &Shared, path: &Path) -> Result<(), String> {
    in_folder(shared, path, &["mp4"], false)
}

/// A clip, or an image saved from a game or a clip, in the clips folder.
fn saved_in_folder(shared: &Shared, path: &Path) -> Result<(), String> {
    in_folder(shared, path, &["mp4", "png", "gif"], false)
}

/// Anything the library lists, also from other apps' folders, which clip only reads. Only these get
/// handed to explorer, which would run anything else.
fn listed(shared: &Shared, path: &Path) -> Result<(), String> {
    in_folder(shared, path, &["mp4", "png", "gif"], true)
}

fn in_folder(shared: &Shared, path: &Path, kinds: &[&str], sources: bool) -> Result<(), String> {
    let (folder, others) = {
        let settings = shared.settings.lock().expect("settings poisoned");
        (settings.folder.clone(), settings.sources.clone())
    };
    within(&folder, &others, path, kinds, sources)
}

fn within(folder: &Path, others: &[PathBuf], path: &Path, kinds: &[&str], sources: bool) -> Result<(), String> {
    // the real paths, so a link or a differently cased root can't stand in for one inside
    let real = |p: &Path| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    let file = real(path);
    let parent = file.parent();
    let under = |root: &Path| {
        let root = real(root);
        parent == Some(&*root) || parent.and_then(Path::parent) == Some(&*root)
    };
    let shown = !path.components().any(|part| part == Component::ParentDir)
        && file.extension().is_some_and(|e| kinds.iter().any(|kind| e.eq_ignore_ascii_case(kind)))
        && file.is_file();
    // A validated file in Clip's own library doesn't depend on any of
    // the other apps' folders being online, even for a bulk operation.
    if shown && under(folder) {
        return Ok(());
    }
    if shown && others.iter().any(|root| under(root)) {
        if sources {
            return Ok(());
        }
        return Err(format!("{} is in another app's folder, clip only reads it", path.display()));
    }
    Err(format!("{} is not a clip", path.display()))
}

/// The folder files made from `path` go in, made if it's new.
fn home(shared: &Shared, path: &Path) -> Result<PathBuf, String> {
    let folder = shared.settings.lock().expect("settings poisoned").folder.clone();
    let dir = library::home(&folder, path);
    std::fs::create_dir_all(&dir).map_err(|e| format!("can't make {}: {e}", dir.display()))?;
    Ok(dir)
}

#[derive(Serialize)]
struct Found {
    name: &'static str,
    path: PathBuf,
}

// Opening Preferences offers the same folders on every visit. Keep
// each path just once for the lifetime of the tray process.
fn remember_folder(offered: &Mutex<Vec<PathBuf>>, path: &Path) {
    let mut known = offered.lock().expect("offered poisoned");
    if !known.iter().any(|dir| dir == path) {
        known.push(path.to_owned());
    }
}

/// The folders other clipping apps save to by default that this pc has.
fn other_folders(shared: &Shared) -> Vec<Found> {
    let (videos, documents) = (ceri::dirs::videos().unwrap_or_default(), ceri::dirs::documents().unwrap_or_default());
    let medal =
        [PathBuf::from(r"C:\Medal\Clips"), PathBuf::from(r"C:\Medal"), videos.join("Medal"), documents.join("Medal")];
    let real = |dir: &PathBuf| dir.is_absolute() && dir.is_dir();
    [
        ("Medal", medal.into_iter().find(real)),
        ("Outplayed", Some(videos.join("Overwolf").join("Outplayed"))),
        ("Xbox Game Bar", Some(videos.join("Captures"))),
        ("NVIDIA App", Some(videos)),
    ]
    .into_iter()
    .filter_map(|(name, path)| Some(Found { name, path: path.filter(real)? }))
    .inspect(|found| remember_folder(&shared.offered, &found.path))
    .collect()
}

/// A folder picked in windows' own dialog, which apply then takes.
fn pick_folder(window: &str, shared: &Shared, from: Option<PathBuf>) -> Result<Option<PathBuf>, String> {
    let owner = handle().windows().and_then(|windows| windows.state(window)).and_then(|state| state.handle);
    let dialog = ceri::FileDialog { default_path: from, owner, ..ceri::FileDialog::default() };
    let Some(picked) = dialog.open_folders()?.and_then(|mut picked| picked.pop()) else { return Ok(None) };
    remember_folder(&shared.offered, &picked);
    Ok(Some(picked))
}

/// Copies the clips and images of one of the other folders into the clips folder, sending
/// `import-progress` in percent. Returns how many were copied.
fn import_folder(app: &AppHandle, shared: &Shared, source: PathBuf) -> Result<usize, String> {
    let folder = {
        let settings = shared.settings.lock().expect("settings poisoned");
        if !settings.sources.contains(&source) {
            return Err(format!("{} isn't one of the other folders", source.display()));
        }
        settings.folder.clone()
    };
    let progress = app.clone();
    let copied = blocking(move || {
        library::import(&source, &folder, |done, total| {
            progress.emit("import-progress", done * 100 / total.max(1));
        })
    });
    app.emit("clips", ());
    copied
}

fn open(shared: &Shared, path: PathBuf) -> Result<(), String> {
    listed(shared, &path)?;
    Command::new("explorer").arg(&path).spawn().map(drop).map_err(|e| e.to_string())
}

fn reveal(shared: &Shared, path: PathBuf) -> Result<(), String> {
    listed(shared, &path)?;
    // explorer reads /select, with the path quoted after the comma, which std's quoting can't produce
    Command::new("explorer")
        .raw_arg(format!("/select,\"{}\"", path.display()))
        .spawn()
        .map(drop)
        .map_err(|e| e.to_string())
}

fn audio_apps() -> Result<Vec<String>, String> {
    crate::audio::playing().map_err(|e| e.to_string())
}

// A warm cache needs no running-app lookup. save_icon checks again
// in case another request populated the icon in the meantime.
fn missing_icons(dir: &Path, exes: &[String]) -> Vec<String> {
    exes.iter().filter(|exe| !dir.join(format!("{exe}.png")).exists()).cloned().collect()
}

/// Each exe's icon, saved from a running copy the first time and kept for when it isn't running.
fn app_icons(shared: &Shared, exes: Vec<String>) -> Result<BTreeMap<String, PathBuf>, String> {
    let dir = shared.cache.join("app-icons");
    let kept: Vec<String> = {
        let settings = shared.settings.lock().expect("settings poisoned");
        settings.apps.iter().chain(&settings.record).chain(&settings.ignore).map(|exe| exe.to_lowercase()).collect()
    };
    blocking(move || {
        // the names become file names, so only bare ones are taken
        let exes: Vec<String> = (exes.into_iter().map(|exe| exe.to_lowercase()))
            .filter(|exe| Path::new(exe).file_name().is_some_and(|name| name == exe.as_str()))
            .collect();
        // icons nothing asks for and no setting names are only made again once that app runs
        let keep: HashSet<String> = exes.iter().chain(&kept).map(|exe| format!("{exe}.png")).collect();
        for entry in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
            if !keep.contains(&entry.file_name().to_string_lossy().to_lowercase()) {
                let _ = std::fs::remove_file(entry.path());
            }
        }
        let missing = missing_icons(&dir, &exes);
        for (exe, pid) in crate::audio::running(&missing) {
            // an exe without an icon just shows the plain one
            let _ = focus::save_icon(pid, &dir.join(format!("{exe}.png")));
        }
        let icon =
            |exe: String| Some(dir.join(format!("{exe}.png"))).filter(|icon| icon.is_file()).map(|icon| (exe, icon));
        Ok(exes.into_iter().filter_map(icon).collect())
    })
}

#[derive(Serialize)]
struct Mic {
    id: String,
    name: String,
}

fn mics() -> Result<Vec<Mic>, String> {
    let mics = crate::audio::mics().map_err(|e| e.to_string())?;
    Ok(mics.into_iter().map(|(id, name)| Mic { id, name }).collect())
}

/// How loud a microphone is right now, 0 to 1, from an empty id's default one.
fn mic_level(device: String) -> Result<f32, String> {
    blocking(move || {
        crate::audio::mic_peak(&device).map_err(|e| {
            if e.code() == ERROR_NOT_FOUND.to_hresult() {
                "no microphone is available".into()
            } else {
                e.to_string()
            }
        })
    })
}

fn windowed_apps() -> Vec<String> {
    focus::windowed()
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::System::Threading::{
        GetPriorityClass, GetThreadPriority, NORMAL_PRIORITY_CLASS, PROCESS_CREATION_FLAGS,
    };

    #[test]
    fn revisiting_preferences_keeps_one_copy_of_each_offered_folder() {
        let offered = Mutex::default();
        for _ in 0..10 {
            remember_folder(&offered, Path::new("one"));
            remember_folder(&offered, Path::new("two"));
        }
        let known = offered.lock().unwrap();
        assert_eq!(*known, [Path::new("one"), Path::new("two")]);
        assert!(!known.contains(&PathBuf::from("other")));
    }

    #[test]
    fn only_uncached_app_icons_need_a_running_copy() {
        let dir = std::env::temp_dir().join(format!("clip-preferences-icons-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let apps = ["a.exe".to_owned(), "b.exe".to_owned()];
        assert_eq!(missing_icons(&dir, &apps), apps);
        std::fs::write(dir.join("a.exe.png"), b"icon").unwrap();
        assert_eq!(missing_icons(&dir, &apps), ["b.exe"]);
        std::fs::write(dir.join("b.exe.png"), b"icon").unwrap();
        assert!(missing_icons(&dir, &apps).is_empty());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_clip_counts_by_where_it_really_is() {
        let base = std::env::temp_dir().join(format!("clip-within-{}", std::process::id()));
        let (folder, outside) = (base.join("clips"), base.join("outside"));
        std::fs::create_dir_all(folder.join("game")).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        for file in [folder.join("game").join("a.mp4"), folder.join("a.exe"), outside.join("b.mp4")] {
            std::fs::write(file, "").unwrap();
        }
        let made =
            Command::new("cmd").arg("/C").arg("mklink").arg("/J").arg(folder.join("link")).arg(&outside).output();
        assert!(made.unwrap().status.success());
        let cased = PathBuf::from(folder.to_string_lossy().to_uppercase());
        let mp4 = ["mp4"];
        let others = [base.join("missing"), outside.clone()];
        assert!(within(&cased, &others, &folder.join("game/a.mp4"), &mp4, false).is_ok());
        assert!(within(&folder, &others, &folder.join("link/b.mp4"), &mp4, false).is_err());
        assert!(within(&folder, &others, &folder.join("link/b.mp4"), &mp4, true).is_ok());
        assert!(within(&cased, &[], &folder.join("game").join("a.mp4"), &mp4, false).is_ok());
        assert!(within(&folder, &[], &folder.join("a.exe"), &mp4, false).is_err());
        assert!(within(&folder, &[], &folder.join("link").join("b.mp4"), &mp4, false).is_err());
        assert!(within(&folder, &[], &folder.join("game").join("..").join("game").join("a.mp4"), &mp4, false).is_err());
        assert!(within(&folder, std::slice::from_ref(&outside), &outside.join("b.mp4"), &mp4, false).is_err());
        assert!(within(&folder, std::slice::from_ref(&outside), &outside.join("b.mp4"), &mp4, true).is_ok());
        std::fs::remove_dir(folder.join("link")).unwrap();
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn unescape_reads_what_encode_uri_component_writes() {
        assert_eq!(unescape("D%3A%5Cclips%5Cpython%20%C3%A9.mp4").as_deref(), Some(r"D:\clips\python é.mp4"));
        assert_eq!(unescape("50%"), None);
        assert_eq!(unescape("%zz"), None);
        assert_eq!(unescape("%C3"), None);
    }

    #[test]
    fn marks_follow_their_part_and_drop_with_the_cut() {
        assert_eq!(carried(&[0.5, 2.5, 4.5], &[(0.0, 1.0), (4.0, 5.0)]), [0.5, 1.5]);
        assert_eq!(carried(&[3.0], &[(1.0, 4.0)]), [2.0]);
    }

    #[test]
    fn touching_ranges_keep_a_shared_mark_once() {
        assert_eq!(carried(&[2.0, 5.0, 8.0], &[(2.0, 5.0), (5.0, 8.0)]), [0.0, 3.0, 6.0]);
    }

    #[test]
    fn a_marked_clip_saves_after_the_newest_mark_while_it_still_holds_the_first() {
        let (first, s) = (Instant::now(), Duration::from_secs(1));
        let buffer = 30 * s;
        assert_eq!(due(first, first, buffer), first + 15 * s);
        assert_eq!(due(first, first + 10 * s, buffer), first + 25 * s);
        assert_eq!(due(first, first + 20 * s, buffer), first + 28 * s);
        assert_eq!(due(first, first + 29 * s, buffer), first + 29 * s);
        assert_eq!(due(first, first, 10 * s), first + 5 * s);
    }

    #[test]
    fn pause_keeps_the_last_tape_tick_and_resume_rearms_the_recorder() {
        let mut msg = MSG::default();
        let _ = unsafe { PeekMessageW(&mut msg, None, 0, 0, PM_NOREMOVE) };
        let mut timer = 0;
        let mut step = |paused, taping| {
            // A posted message must still wake the paused recorder with no timer.
            unsafe { PostThreadMessageW(GetCurrentThreadId(), WM_PAUSE, WPARAM(0), LPARAM(0)) }.unwrap();
            assert!(recorder_message(&mut msg, &mut timer, paused, taping));
            assert_eq!(msg.message, WM_PAUSE);
            timer
        };
        let active = step(false, false);
        assert_ne!(active, 0);
        assert_eq!(step(false, true), active);
        assert_eq!(step(true, true), active);
        assert_eq!(step(true, false), 0);
        assert_eq!(step(true, false), 0);
        assert_ne!(step(false, false), 0);
        assert_eq!(step(true, false), 0);
    }

    /// a session with no threads, whose rings only hold what a test puts in
    fn silent_session(lanes: usize) -> Session {
        let codec = crate::encode::Codec::H264;
        let ring = || Arc::new(Mutex::new(crate::ring::Ring::new(60 * SECOND)));
        Session {
            clock: crate::ring::Clock::start(),
            summary: String::new(),
            on_cpu: false,
            buffer: 1,
            short: None,
            spool: None,
            format: crate::encode::Format { width: 2, height: 2, fps: 1, bitrate: 1, codec },
            mastering: None,
            names: vec![String::new(); lanes],
            ring: ring(),
            rings: (0..lanes).map(|_| ring()).collect(),
            stop: Default::default(),
            shots: Default::default(),
            video: None,
            died: Default::default(),
            sound: None,
        }
    }

    fn packet(pts: i64) -> crate::ring::Packet {
        crate::ring::Packet { pts, duration: SECOND / 60, key: true, data: vec![0] }
    }

    #[test]
    fn a_press_waits_for_sound_that_is_behind_the_picture() {
        let session = silent_session(2);
        let put = |ring: &Mutex<crate::ring::Ring>, pts| {
            crate::ring::Keep::memory().fill(ring, vec![packet(pts)]);
        };
        let now = session.clock.now();
        put(&session.ring, now);
        put(&session.rings[0], now);
        // the last lane's thread had no core for two seconds
        put(&session.rings[1], now - 2 * SECOND);
        let end = std::thread::scope(|scope| {
            scope.spawn(|| {
                std::thread::sleep(Duration::from_millis(50));
                put(&session.rings[1], now);
            });
            session.catch_up();
            session.rings[1].lock().unwrap().end()
        });
        assert!(end > Some(now));
        // a quiet source trails that much all the time, and a press doesn't wait for it
        let session = silent_session(1);
        let now = session.clock.now();
        put(&session.ring, now);
        put(&session.rings[0], now - SECOND / 5);
        let asked = Instant::now();
        session.catch_up();
        assert!(asked.elapsed() < Duration::from_millis(100));
    }

    #[test]
    fn a_press_runs_ahead_of_ordinary_threads_until_its_moment_is_taken() {
        let priority = || unsafe { GetThreadPriority(GetCurrentThread()) };
        let (mut msg, mut timer) = (MSG::default(), 0);
        let mut next = |message| {
            unsafe { PostThreadMessageW(GetCurrentThreadId(), message, WPARAM(SAVE), LPARAM(0)) }.unwrap();
            assert!(recorder_message(&mut msg, &mut timer, true, false));
            assert_eq!(msg.message, message);
            priority()
        };
        let _ = unsafe { PeekMessageW(&mut MSG::default(), None, 0, 0, PM_NOREMOVE) };
        assert_eq!(next(WM_RESTART), THREAD_PRIORITY_NORMAL.0);
        // kept from before the wait, as a thread without a core can't raise itself
        assert_eq!(next(WM_HOTKEY), THREAD_PRIORITY_TIME_CRITICAL.0);

        let session = silent_session(0);
        crate::ring::Keep::memory().fill(&session.ring, vec![packet(-2 * SECOND)]);
        // neither can write a file there, which they only try once they have the moment
        let nowhere = Path::new("no such folder/clip.mp4");
        assert!(session.save(nowhere, None).is_err());
        assert_eq!(priority(), THREAD_PRIORITY_NORMAL.0);
        assert_eq!(next(WM_HOTKEY), THREAD_PRIORITY_TIME_CRITICAL.0);
        assert!(session.tape(nowhere).is_err());
        assert_eq!(priority(), THREAD_PRIORITY_NORMAL.0);

        // a capture that had no core for two seconds gives what it owes before the press goes on
        let class = || PROCESS_CREATION_FLAGS(unsafe { GetPriorityClass(GetCurrentProcess()) });
        let owed = session.clock.now();
        let end = std::thread::scope(|scope| {
            scope.spawn(|| {
                std::thread::sleep(Duration::from_millis(50));
                crate::ring::Keep::memory().fill(&session.ring, vec![packet(owed)]);
            });
            hurried(|| {
                assert_eq!(class(), HIGH_PRIORITY_CLASS);
                session.catch_up();
                session.ring.lock().unwrap().end()
            })
        });
        assert!(end > Some(owed));
        assert_eq!(class(), BELOW_NORMAL_PRIORITY_CLASS);
        unsafe { SetPriorityClass(GetCurrentProcess(), NORMAL_PRIORITY_CLASS) }.unwrap();
    }

    #[test]
    fn a_recording_that_keeps_dying_starts_again_three_times_a_minute() {
        let (start, s) = (Instant::now(), Duration::from_secs(1));
        let mut revived = Vec::new();
        assert!([0, 10, 20].iter().all(|&at| revive(&mut revived, start + at * s)));
        assert!(!revive(&mut revived, start + 30 * s));
        assert!(revive(&mut revived, start + 61 * s), "the first one is a minute old");
        assert!(!revive(&mut revived, start + 62 * s));
    }

    #[test]
    fn older_settings_keep_the_defaults_for_what_they_miss_and_drop_what_clip_no_longer_knows() {
        let old = r#"{"buffer": 120, "noticeCorner": "middle", "gone": 1,
            "hotkeys": [{"action": "save", "mods": 1, "key": 120}, {"action": "teleport", "key": 1}]}"#;
        let settings: Settings = serde_json::from_str(old).unwrap();
        let default = Settings::default();
        assert_eq!(settings.buffer, 120);
        assert_eq!(settings.fps, default.fps);
        assert!(settings.notice_corner == notice::Corner::TopRight);
        assert!(settings.hotkeys == [Hotkey { action: Action::Save, mods: 1, key: 120, seconds: 0 }]);
        assert!(serde_json::from_str::<Settings>("{}").unwrap() == default);
    }

    #[test]
    fn renaming_a_replacement_leaves_no_original_to_restore() {
        let dir = std::env::temp_dir().join(format!("clip-rename-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let clip = dir.join("a.mp4");
        std::fs::write(&clip, "cut").unwrap();
        std::fs::write(clip.with_extension("mp4.orig"), "whole").unwrap();
        let renamed =
            rename_clip(&clip, "b", |paths| std::fs::remove_file(&paths[0]).map_err(|e| e.to_string())).unwrap();
        library::settle(&dir);
        assert!(!clip.exists());
        assert_eq!(std::fs::read_to_string(renamed).unwrap(), "cut");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_replace_keeps_the_original_beside_it_with_the_clip_s_date() {
        let dir = std::env::temp_dir().join(format!("clip-replace-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (clip, trimmed) = (dir.join("a.mp4"), dir.join("a trimmed.mp4"));
        std::fs::write(&clip, "whole").unwrap();
        let date = std::time::SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        std::fs::File::options().write(true).open(&clip).unwrap().set_modified(date).unwrap();
        std::fs::write(&trimmed, "cut").unwrap();
        take_place(&clip, &trimmed).unwrap();
        assert_eq!(std::fs::read_to_string(&clip).unwrap(), "cut");
        assert_eq!(std::fs::read_to_string(clip.with_extension("mp4.orig")).unwrap(), "whole");
        assert_eq!(std::fs::metadata(&clip).unwrap().modified().unwrap(), date);
        assert!(!trimmed.exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_replace_that_can_t_land_puts_the_clip_back() {
        let dir = std::env::temp_dir().join(format!("clip-replace-back-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let clip = dir.join("a.mp4");
        std::fs::write(&clip, "whole").unwrap();
        assert!(take_place(&clip, &dir.join("missing.mp4")).is_err());
        assert_eq!(std::fs::read_to_string(&clip).unwrap(), "whole");
        assert!(!clip.with_extension("mp4.orig").exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_saved_sound_scales_and_clips() {
        let wav = |samples: &[i16]| {
            let data: Vec<u8> = samples.iter().flat_map(|s| s.to_le_bytes()).collect();
            let mut wav = b"RIFF\0\0\0\0WAVEfmt \x02\0\0\0abLIST\x03\0\0\0xyz\0data".to_vec();
            wav.extend((data.len() as u32).to_le_bytes());
            wav.extend(data);
            wav
        };
        let input = wav(&[1000, -1000, 30000, -30000]);
        assert_eq!(louder(&input, 100), input);
        assert_eq!(louder(&input, 50), wav(&[500, -500, 15000, -15000]));
        assert_eq!(louder(&input, 150), wav(&[1500, -1500, i16::MAX, i16::MIN]));
    }
}
