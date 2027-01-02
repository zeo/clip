use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex, OnceLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use windows::core::{implement, Interface, Ref, Result, HRESULT, HSTRING};
use windows::Win32::Devices::FunctionDiscovery::PKEY_Device_FriendlyName;
use windows::Win32::Foundation::{
    CloseHandle, ERROR_INVALID_PARAMETER, ERROR_NOT_FOUND, E_FAIL, FILETIME, STILL_ACTIVE, S_OK,
};
use windows::Win32::Media::Audio::*;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::StructuredStorage::PROPVARIANT;
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, IAgileObject, IAgileObject_Impl, BLOB, CLSCTX_ALL,
    COINIT_MULTITHREADED, STGM_READ,
};
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
};
use windows::Win32::System::Threading::{
    GetExitCodeProcess, GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows::Win32::System::Variant::VT_BLOB;
use windows::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState;

use crate::encode::packet;
use crate::ring::{Clock, Keep, Packet, Ring, SECOND};

pub const RATE: u32 = 48_000;
pub const CHANNELS: u16 = 2;
pub const BLOCK: usize = 2 * CHANNELS as usize;
// 192 kbps, the highest rate the in-box encoder offers
pub const AAC_BYTES_PER_SECOND: u32 = 24_000;
const AAC_FRAME: i64 = 1024 * SECOND / RATE as i64;
// just under an aac frame, as a lane's encoder has nothing new to give any sooner
const POLL: Duration = Duration::from_millis(20);
// room for the poll loop to stall while a new app's capture activates
const DEVICE_BUFFER: i64 = SECOND / 2;
const ACTIVATION_TIMEOUT: Duration = Duration::from_secs(5);
const RESCAN: Duration = Duration::from_secs(2);
const RETRY: Duration = Duration::from_secs(5);
const DISCORD: [&str; 3] = ["discord.exe", "discordptb.exe", "discordcanary.exe"];
// the microphone feed's key, a pid no process can have
const MIC: u32 = 0;

#[derive(Clone, Debug)]
pub enum Source {
    /// one process tree, for as long as it runs
    Process(u32),
    /// every process tree rooted at an exe with one of these lowercase names, followed across restarts
    Named(Vec<String>),
    /// every app playing sound that no other lane claims, mixed into one track
    Rest,
    /// everything outside one process tree as a single feed, system sounds and the game's launcher included
    Except(u32),
    Microphone {
        /// an endpoint id, empty for the default microphone
        device: String,
        /// a virtual key the microphone is only heard while held, 0 for always
        hold: u32,
    },
}

pub struct Lane {
    pub name: String,
    pub source: Source,
    /// percent of the lane's own level
    pub gain: u32,
}

/// The tracks a clip gets: the game, everything else, voice chat if it is running, any app asked
/// for by exe name, and the microphone, each at its volume in `volumes`, 100 when missing.
pub fn lanes(
    game: Option<u32>,
    apps: &[String],
    mic: Option<(String, u32)>,
    volumes: &BTreeMap<String, u32>,
) -> Vec<Lane> {
    let lane = |name: String, source| Lane { gain: volumes.get(&name).map_or(100, |&v| v.min(200)), name, source };
    let mut lanes = Vec::new();
    if let Some(pid) = game {
        lanes.push(lane("game".into(), Source::Process(pid)));
    }
    let processes = Processes::snapshot();
    // the game's own sound is already on its track, a second lane for the same exe would stay silent
    let recorded = game.and_then(|pid| processes.0.get(&pid)).map(|(_, name)| name.as_str());
    let discord: Vec<String> = DISCORD.map(String::from).into();
    let voice = !recorded.is_some_and(|name| DISCORD.contains(&name)) && !processes.roots(&discord).is_empty();
    let apps: Vec<String> = apps
        .iter()
        .map(|app| app.to_ascii_lowercase().trim_end_matches(".exe").to_string())
        .filter(|name| recorded != Some(format!("{name}.exe").as_str()))
        .collect();
    // exclude mode carves out only one tree, so it can stand in for the rest only when no other lane claims one
    let rest =
        if voice || !apps.is_empty() { Source::Rest } else { Source::Except(game.unwrap_or_else(std::process::id)) };
    lanes.push(lane(if game.is_some() { "others" } else { "desktop" }.into(), rest));
    if voice {
        lanes.push(lane("voice".into(), Source::Named(discord)));
    }
    for name in apps {
        lanes.push(lane(name.clone(), Source::Named(vec![format!("{name}.exe")])));
    }
    if let Some((device, hold)) = mic {
        lanes.push(lane("mic".into(), Source::Microphone { device, hold }));
    }
    lanes
}

/// The active microphones' endpoint ids and names.
pub fn mics() -> Result<Vec<(String, String)>> {
    let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
    unsafe {
        let devices: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
        let all = devices.EnumAudioEndpoints(eCapture, DEVICE_STATE_ACTIVE)?;
        (0..all.GetCount()?)
            .map(|i| {
                let device = all.Item(i)?;
                let id = device.GetId()?;
                let text = id.to_string();
                CoTaskMemFree(Some(id.0 as _));
                let name = device.OpenPropertyStore(STGM_READ)?.GetValue(&PKEY_Device_FriendlyName)?.to_string();
                Ok((text?, name))
            })
            .collect()
    }
}

/// The loudest sample a microphone hears over a tenth of a second, 0 to 1, for a level meter.
pub fn mic_peak(device: &str) -> Result<f32> {
    let input = Input::open(&Source::Microphone { device: device.into(), hold: 0 }, MIC)?;
    std::thread::sleep(Duration::from_millis(100));
    let mut peak = 0;
    unsafe {
        while input.capture.GetNextPacketSize()? > 0 {
            let (mut data, mut frames, mut flags) = (std::ptr::null_mut(), 0, 0);
            input.capture.GetBuffer(&mut data, &mut frames, &mut flags, None, None)?;
            if flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 == 0 {
                let pcm = std::slice::from_raw_parts(data, frames as usize * BLOCK);
                let loudest = pcm.as_chunks::<2>().0.iter().map(|s| i16::from_le_bytes(*s).unsigned_abs()).max();
                peak = peak.max(loudest.unwrap_or(0));
            }
            input.capture.ReleaseBuffer(frames)?;
        }
    }
    Ok(peak as f32 / 32768.0)
}

/// The lowercase exe names of apps holding an audio session, Discord aside since it always gets
/// the voice track.
pub fn playing() -> Result<Vec<String>> {
    // whatever thread asks, the session api wants com, and an apartment already set up is fine too
    let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
    let pids = Sessions::new(Arc::new(AtomicBool::new(false)))?.scan()?.pids;
    let own = std::process::id();
    if pids.iter().all(|&pid| pid == own) {
        return Ok(Vec::new());
    }
    let processes = Processes::entries();
    let mut names: Vec<String> = pids
        .into_iter()
        .filter(|&pid| pid != own)
        .filter_map(|pid| processes.get(&pid).map(|(_, name)| name.clone()))
        .filter(|name| !DISCORD.contains(&name.as_str()))
        .collect();
    names.sort_unstable();
    names.dedup();
    Ok(names)
}

/// A running process id for each of these lowercase exe names that has one.
pub fn running(names: &[String]) -> Vec<(String, u32)> {
    if names.is_empty() {
        return Vec::new();
    }
    let processes = Processes::entries();
    let first = |name: &String| processes.iter().find(|(_, (_, exe))| exe == name).map(|(&pid, _)| (name.clone(), pid));
    names.iter().filter_map(first).collect()
}

/// Every running process's parent and lowercase exe name.
struct Processes(HashMap<u32, (u32, String)>);

impl Processes {
    // Preferences only match executable names, never parents. Avoid
    // opening each process to query a start time the UI doesn't need.
    fn entries() -> HashMap<u32, (u32, String)> {
        let mut processes = HashMap::new();
        unsafe {
            let Ok(snapshot) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) else { return processes };
            let mut entry = PROCESSENTRY32W { dwSize: size_of::<PROCESSENTRY32W>() as u32, ..Default::default() };
            let mut more = Process32FirstW(snapshot, &mut entry).is_ok();
            while more {
                let len = entry.szExeFile.iter().position(|&c| c == 0).unwrap_or(entry.szExeFile.len());
                let name = String::from_utf16_lossy(&entry.szExeFile[..len]).to_ascii_lowercase();
                processes.insert(entry.th32ProcessID, (entry.th32ParentProcessID, name));
                more = Process32NextW(snapshot, &mut entry).is_ok();
            }
            let _ = CloseHandle(snapshot);
        }
        processes
    }

    // Only the validated tree can be used to assign recording lanes.
    fn snapshot() -> Self {
        let mut processes = Self::entries();
        let started = processes.keys().filter_map(|&pid| Some((pid, started(pid)?))).collect();
        unlink_reused(&mut processes, &started);
        Self(processes)
    }

    /// the processes `assign` has to know for `sources`. an exclude feed takes every app the one process lane
    /// beside it doesn't, so all that matters is whether that lane's own process still runs
    fn for_lanes(sources: &[Source]) -> Self {
        let mut excludes = false;
        let mut lane = None;
        for source in sources {
            match source {
                Source::Except(_) => excludes = true,
                Source::Process(pid) if lane.is_none() => lane = Some(*pid),
                Source::Microphone { .. } => {}
                _ => return Self::snapshot(),
            }
        }
        if !excludes {
            return Self::snapshot();
        }
        Self(lane.filter(|&pid| runs(pid)).map(|pid| (pid, (0, String::new()))).into_iter().collect())
    }

    // parent ids can loop once a parent exits and its id is reused, so the walk is bounded
    fn ancestors(&self, pid: u32) -> impl Iterator<Item = u32> + '_ {
        let parent = |pid: &u32| self.0.get(pid).map(|p| p.0).filter(|&parent| parent != 0);
        std::iter::successors(parent(&pid), parent).take(64)
    }

    /// The topmost process of every tree of `names`, so a multi-process app is recorded once.
    fn roots(&self, names: &[String]) -> Vec<u32> {
        let named = |pid: &u32| self.0.get(pid).is_some_and(|(_, name)| names.contains(name));
        let mut roots: Vec<u32> =
            self.0.iter().filter(|(pid, (parent, _))| named(pid) && !named(parent)).map(|(&pid, _)| pid).collect();
        roots.sort_unstable();
        roots
    }
}

/// Cuts every link to a parent that started after its child: the real parent exited and windows
/// gave its id to a later, unrelated process. Processes whose start time can't be read keep their link.
fn unlink_reused(processes: &mut HashMap<u32, (u32, String)>, started: &HashMap<u32, u64>) {
    for (pid, (parent, _)) in processes.iter_mut() {
        if let (Some(child), Some(adult)) = (started.get(pid), started.get(parent)) {
            if adult > child {
                *parent = 0;
            }
        }
    }
}

/// When `pid` started, in 100 ns ticks. Limited query access is all this asks for, the same
/// a task manager uses, so it never reads another process's memory.
fn started(pid: u32) -> Option<u64> {
    unsafe {
        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let [mut created, mut exited, mut kernel, mut user] = [FILETIME::default(); 4];
        let read = GetProcessTimes(process, &mut created, &mut exited, &mut kernel, &mut user);
        let _ = CloseHandle(process);
        read.ok()?;
        Some((created.dwHighDateTime as u64) << 32 | created.dwLowDateTime as u64)
    }
}

/// whether `pid` is still running, as one that can't be opened may well be
fn runs(pid: u32) -> bool {
    unsafe {
        let process = match OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) {
            Ok(process) => process,
            Err(e) => return e.code() != ERROR_INVALID_PARAMETER.to_hresult(),
        };
        let mut code = 0;
        let read = GetExitCodeProcess(process, &mut code);
        let _ = CloseHandle(process);
        read.is_err() || code == STILL_ACTIVE.0 as u32
    }
}

/// The processes each lane opens a feed on. Include capture takes a process and its direct children
/// only (on build 26340 a grandchild's sound never reaches it), so a lane gets a feed on its roots and
/// on every process of its own holding an audio session, unless the parent is already a feed of that
/// lane. Each process belongs to the first lane with a root among it and its ancestors, and the rest
/// lane gets the others. A feed whose direct child belongs elsewhere is skipped rather than leak it.
fn assign(sources: &[Source], processes: &Processes, sessions: &[u32], own: u32) -> Vec<Vec<u32>> {
    let roots: Vec<Vec<u32>> = sources
        .iter()
        .map(|source| match source {
            Source::Process(pid) if processes.0.contains_key(pid) => vec![*pid],
            Source::Named(names) => processes.roots(names),
            _ => Vec::new(),
        })
        .collect();
    let rest = sources.iter().position(|source| matches!(source, Source::Rest));
    let owner: HashMap<u32, Option<usize>> = processes
        .0
        .keys()
        .map(|&pid| {
            let line: Vec<u32> = std::iter::once(pid).chain(processes.ancestors(pid)).collect();
            // clip's own sound stays out of every lane but one asked for by its pid, as the sync test does
            let mine = line.contains(&own);
            let lane = (0..sources.len()).find(|&i| {
                (!mine || matches!(sources[i], Source::Process(_))) && roots[i].iter().any(|r| line.contains(r))
            });
            (pid, lane.or(rest.filter(|_| !mine)))
        })
        .collect();
    let mut wanted: Vec<u32> = roots.concat();
    wanted.extend(sessions.iter().filter(|pid| owner.contains_key(pid)));
    wanted.sort_unstable();
    wanted.dedup();
    wanted.sort_by_key(|&pid| processes.ancestors(pid).count());
    let mut trees: Vec<Vec<u32>> = sources
        .iter()
        .map(|source| match source {
            Source::Microphone { .. } => vec![MIC],
            Source::Except(pid) => vec![*pid],
            _ => Vec::new(),
        })
        .collect();
    // an exclude feed carves out its target's direct children and no deeper, so the lane rooted there keeps
    // to its root and leaves grandchildren to the exclude feed rather than record them twice
    let excepted = sources.iter().find_map(|source| if let Source::Except(pid) = source { Some(*pid) } else { None });
    for pid in wanted {
        let Some(lane) = owner[&pid] else { continue };
        if excepted.is_some_and(|x| roots[lane].contains(&x) && !roots[lane].contains(&pid)) {
            continue;
        }
        let covered = trees[lane].contains(&processes.0[&pid].0);
        let leaks = processes.0.iter().any(|(child, (parent, _))| *parent == pid && owner[child] != Some(lane));
        if !covered && !leaks {
            trees[lane].push(pid);
        }
    }
    trees.iter_mut().for_each(|tree| tree.sort_unstable());
    trees
}

/// Lanes recording on their own thread, each into a ring of AAC packets on the shared clock.
pub struct Recording {
    pub rings: Vec<Arc<Mutex<Ring>>>,
    thread: JoinHandle<Result<()>>,
    /// why the thread ended, when it ended on an error
    died: Arc<OnceLock<String>>,
    warning: Arc<Mutex<Option<&'static str>>>,
}

impl Recording {
    /// Returns once every lane is recording into the `n`th of `ring`, or with the reason one couldn't start.
    pub fn start(
        lanes: &[Lane],
        ring: impl Fn(usize) -> (Ring, Keep),
        clock: Clock,
        stop: Arc<AtomicBool>,
    ) -> Result<Self> {
        let (rings, keeps): (Vec<_>, Vec<_>) =
            (0..lanes.len()).map(&ring).map(|(ring, keep)| (Arc::new(Mutex::new(ring)), keep)).unzip();
        let sources: Vec<(Source, u32)> = lanes.iter().map(|lane| (lane.source.clone(), lane.gain)).collect();
        let (opened, ready) = mpsc::sync_channel(1);
        let died = Arc::new(OnceLock::new());
        let warning = Arc::new(Mutex::new(None));
        let thread = {
            let (rings, died, warning) = (rings.clone(), died.clone(), warning.clone());
            std::thread::spawn(move || {
                let ran = run(&sources, clock, &rings, keeps, &stop, opened, &warning);
                if let Err(e) = &ran {
                    let _ = died.set(e.to_string());
                }
                ran
            })
        };
        match ready.recv() {
            Ok(Ok(())) => Ok(Self { rings, thread, died, warning }),
            Ok(Err(e)) => {
                let _ = thread.join();
                Err(e)
            }
            Err(_) => Err(joined(thread).err().unwrap_or(E_FAIL.into())),
        }
    }

    /// Why the lanes stopped recording, once their thread has ended on its own.
    pub fn dead(&self) -> Option<String> {
        let why = || self.died.get().cloned().unwrap_or_else(|| "the audio thread panicked".into());
        self.thread.is_finished().then(why)
    }

    /// A source is unavailable but the working tracks and the video are still recording.
    pub fn warning(&self) -> Option<&'static str> {
        *self.warning.lock().expect("audio warning poisoned")
    }

    pub fn finish(self) -> Result<()> {
        joined(self.thread)
    }
}

fn joined(thread: JoinHandle<Result<()>>) -> Result<()> {
    thread.join().unwrap_or_else(|_| Err(windows::core::Error::new(E_FAIL, "the audio thread panicked")))
}

fn run(
    sources: &[(Source, u32)],
    clock: Clock,
    rings: &[Arc<Mutex<Ring>>],
    mut keeps: Vec<Keep>,
    stop: &AtomicBool,
    opened: mpsc::SyncSender<Result<()>>,
    warning: &Mutex<Option<&'static str>>,
) -> Result<()> {
    unsafe { CoInitializeEx(None, COINIT_MULTITHREADED).ok()? };
    let changed = Arc::new(AtomicBool::new(false));
    let mut sessions = None;
    let mut refresh = |channels: &mut [Channel]| -> Result<()> {
        let next = rescan(
            channels,
            || {
                // A failed enumeration drops the stale enumerator and its notification subscriptions.
                let mut watcher = match sessions.take() {
                    Some(watcher) => watcher,
                    None => Sessions::new(changed.clone())?,
                };
                let scan = watcher.scan()?;
                sessions = Some(watcher);
                Ok(scan)
            },
            Input::open,
        )?;
        *warning.lock().expect("audio warning poisoned") = next;
        Ok(())
    };
    let started = (|| -> Result<Vec<Channel>> {
        let mut channels =
            sources.iter().map(|(source, gain)| Channel::new(source.clone(), *gain)).collect::<Result<Vec<_>>>()?;
        refresh(&mut channels)?;
        Ok(channels)
    })();
    let _ = opened.send(started.as_ref().map(|_| ()).map_err(Clone::clone));
    let mut channels = started?;
    let mut scanned = Instant::now();
    while !stop.load(Ordering::Relaxed) {
        std::thread::sleep(POLL);
        if changed.swap(false, Ordering::Relaxed) || scanned.elapsed() >= RESCAN {
            if let Err(e) = refresh(&mut channels) {
                *warning.lock().expect("audio warning poisoned") = Some("can't check audio sources, retrying");
                crate::log::write(format_args!("couldn't look for new audio apps ({e})"));
            }
            scanned = Instant::now();
        }
        for ((channel, ring), keep) in channels.iter_mut().zip(rings).zip(&mut keeps) {
            let (packets, lost) = channel.poll(&clock)?;
            if lost {
                changed.store(true, Ordering::Relaxed);
            }
            keep.fill(ring, packets);
        }
    }
    for ((channel, ring), keep) in channels.iter_mut().zip(rings).zip(&mut keeps) {
        keep.fill(ring, channel.aac.finish()?);
    }
    Ok(())
}

#[derive(Default, Debug)]
struct SessionScan {
    pids: Vec<u32>,
    incomplete: bool,
}

fn targets(
    sources: &[Source],
    processes: &Processes,
    own: u32,
    active: impl Iterator<Item = u32>,
    scan: impl FnOnce() -> Result<SessionScan>,
) -> Result<(Vec<Vec<u32>>, bool)> {
    // In exclude mode loopback already covers every output. It does not need a physical endpoint.
    let mut found = if sources.iter().any(|s| matches!(s, Source::Except(_))) {
        SessionScan::default()
    } else {
        match scan() {
            Ok(found) => found,
            Err(e) if endpoint_gone(e.code()) => {
                crate::log::write(format_args!("audio outputs unavailable, retrying ({e})"));
                SessionScan { incomplete: true, ..SessionScan::default() }
            }
            Err(e) => return Err(e),
        }
    };
    if found.incomplete {
        // A missing output is not proof its apps stopped. Recheck live feeds against the current
        // process tree, so an exited app is still dropped and no sound moves to two tracks.
        found.pids.extend(active.filter(|&pid| pid != MIC));
    }
    Ok((assign(sources, processes, &found.pids, own), found.incomplete))
}

fn rescan(
    channels: &mut [Channel],
    scan: impl FnOnce() -> Result<SessionScan>,
    mut open: impl FnMut(&Source, u32) -> Result<Input>,
) -> Result<Option<&'static str>> {
    let sources: Vec<Source> = channels.iter().map(|channel| channel.source.clone()).collect();
    let active = channels.iter().flat_map(|channel| channel.feeds.iter().map(|feed| feed.pid));
    let (targets, mut apps) = targets(&sources, &Processes::for_lanes(&sources), std::process::id(), active, scan)?;
    let mut mic = false;
    for (channel, pids) in channels.iter_mut().zip(targets) {
        channel.retarget_with(&pids, &mut open);
        if !channel.failed.is_empty() {
            if matches!(channel.source, Source::Microphone { .. }) {
                mic = true;
            } else {
                apps = true;
            }
        }
    }
    Ok(match (mic, apps) {
        (true, true) => Some("mic and some app audio unavailable, retrying"),
        (true, false) => Some("mic unavailable, retrying"),
        (false, true) => Some("some app audio may be missing, retrying"),
        (false, false) => None,
    })
}

/// One lane: a feed per process tree (or the microphone), mixed onto one timeline and encoded.
struct Channel {
    source: Source,
    feeds: Vec<Feed>,
    failed: Vec<(u32, Instant)>,
    position: i64,
    gain: u32,
    aac: Aac,
}

struct Feed {
    pid: u32,
    input: Input,
    timeline: Timeline,
}

impl Channel {
    fn new(source: Source, gain: u32) -> Result<Self> {
        let aac = Aac::new()
            .map_err(|e| windows::core::Error::new(e.code(), format!("opening the AAC encoder: {}", e.message())))?;
        Ok(Self { source, feeds: Vec::new(), failed: Vec::new(), position: 0, gain, aac })
    }

    fn retarget_with(&mut self, pids: &[u32], mut open: impl FnMut(&Source, u32) -> Result<Input>) {
        self.feeds.retain(|feed| pids.contains(&feed.pid));
        self.failed.retain(|(pid, at)| pids.contains(pid) && at.elapsed() < RETRY);
        for &pid in pids {
            if self.feeds.iter().any(|f| f.pid == pid) || self.failed.iter().any(|f| f.0 == pid) {
                continue;
            }
            match open(&self.source, pid) {
                Ok(input) => self.feeds.push(Feed { pid, input, timeline: Timeline::at(self.position) }),
                Err(e) => {
                    if pid == MIC {
                        crate::log::write(format_args!("can't record microphone ({e})"));
                    } else {
                        crate::log::write(format_args!("can't record audio from process {pid} ({e})"));
                    }
                    self.failed.push((pid, Instant::now()));
                }
            }
        }
    }

    /// The packets encoded since the last poll, and whether a feed was lost and needs reopening.
    fn poll(&mut self, clock: &Clock) -> Result<(Vec<Packet>, bool)> {
        let before = self.feeds.len();
        // a device unplugged or an app gone mid-game should cost that feed its sound, never the clip
        self.feeds.retain_mut(|feed| match feed.input.drain(clock, &mut feed.timeline) {
            Ok(()) => true,
            Err(e) => {
                if feed.pid == MIC {
                    crate::log::write(format_args!("microphone lost ({e})"));
                } else {
                    crate::log::write(format_args!("audio from process {} lost ({e})", feed.pid));
                }
                false
            }
        });
        let lost = self.feeds.len() < before;
        let target = (clock.now() - LAG) * RATE as i64 / SECOND;
        // Most lanes have at most two feeds. Keep their references on the stack.
        let mut many;
        let timelines: &mut [&mut Timeline] = match self.feeds.as_mut_slice() {
            [] => &mut [],
            [one] => &mut [&mut one.timeline],
            [a, b] => &mut [&mut a.timeline, &mut b.timeline],
            feeds => {
                many = feeds.iter_mut().map(|feed| &mut feed.timeline).collect::<Vec<_>>();
                &mut many
            }
        };
        let packets = mix(timelines, &mut self.position, target, self.gain, |pts, pcm| self.aac.encode(pts, pcm))
            .transpose()?
            .unwrap_or_default();
        Ok((packets, lost))
    }
}

/// Silences every microphone feed while set, without reopening a session.
pub static MIC_MUTED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

struct Input {
    client: IAudioClient,
    capture: IAudioCaptureClient,
    /// a virtual key the feed is silent without, 0 for none
    hold: u32,
    mic: bool,
}

impl Input {
    fn open(source: &Source, pid: u32) -> Result<Self> {
        unsafe {
            match source {
                Source::Microphone { device, hold } => {
                    let devices: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
                    // A device can disappear at any point between lookup and Start.
                    let open = |endpoint: IMMDevice| Self::start(endpoint.Activate(CLSCTX_ALL, None)?, Some(*hold));
                    let chosen = (!device.is_empty()).then(|| {
                        let endpoint = devices.GetDevice(&HSTRING::from(device.as_str()))?;
                        if endpoint.GetState()? != DEVICE_STATE_ACTIVE {
                            return Err(ERROR_NOT_FOUND.into());
                        }
                        open(endpoint)
                    });
                    capture_client(chosen, |role| open(devices.GetDefaultAudioEndpoint(eCapture, role)?))
                }
                Source::Except(_) => {
                    Self::start(process(pid, PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE)?, None)
                }
                _ => Self::start(process(pid, PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE)?, None),
            }
        }
    }

    fn start(client: IAudioClient, mic_hold: Option<u32>) -> Result<Self> {
        unsafe {
            // the engine converts to our format, so every lane feeds the encoder as is
            let flags = AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
                | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY
                | if mic_hold.is_some() { 0 } else { AUDCLNT_STREAMFLAGS_LOOPBACK };
            client.Initialize(AUDCLNT_SHAREMODE_SHARED, flags, DEVICE_BUFFER, 0, &wave(), None)?;
            let capture = client.GetService()?;
            client.Start()?;
            Ok(Self { client, capture, hold: mic_hold.unwrap_or(0), mic: mic_hold.is_some() })
        }
    }

    fn drain(&self, clock: &Clock, timeline: &mut Timeline) -> Result<()> {
        unsafe {
            while self.capture.GetNextPacketSize()? > 0 {
                let (mut data, mut frames, mut flags, mut qpc) = (std::ptr::null_mut(), 0, 0, 0);
                self.capture.GetBuffer(&mut data, &mut frames, &mut flags, None, Some(&mut qpc))?;
                let length = frames as usize * BLOCK;
                let at = match qpc {
                    0 => clock.now() - frames as i64 * SECOND / RATE as i64,
                    qpc => clock.at(qpc as i64),
                };
                let held = self.hold == 0 || GetAsyncKeyState(self.hold as i32) < 0;
                let muted = self.mic && MIC_MUTED.load(std::sync::atomic::Ordering::Relaxed);
                if flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0 || !held || muted {
                    timeline.push(at, &vec![0; length]);
                } else {
                    timeline.push(at, std::slice::from_raw_parts(data, length));
                }
                self.capture.ReleaseBuffer(frames)?;
            }
            Ok(())
        }
    }
}

impl Drop for Input {
    fn drop(&mut self) {
        let _ = unsafe { self.client.Stop() };
    }
}

fn endpoint_gone(code: HRESULT) -> bool {
    code == ERROR_NOT_FOUND.to_hresult() || code == AUDCLNT_E_DEVICE_INVALIDATED
}

fn capture_client<T>(chosen: Option<Result<T>>, mut get: impl FnMut(ERole) -> Result<T>) -> Result<T> {
    if let Some(result) = chosen {
        match result {
            Err(e) if endpoint_gone(e.code()) => {}
            other => return other,
        }
    }
    for role in [eConsole, eCommunications] {
        match get(role) {
            Err(e) if endpoint_gone(e.code()) => {}
            other => return other,
        }
    }
    get(eMultimedia)
}

/// The processes holding audio sessions on any active output, with `changed` raised whenever an
/// app opens a new session, so its sound is picked up as it starts rather than at the next rescan.
struct Sessions {
    devices: IMMDeviceEnumerator,
    managers: Vec<(String, IAudioSessionManager2)>,
    watch: IAudioSessionNotification,
}

#[implement(IAudioSessionNotification)]
struct Watch {
    changed: Arc<AtomicBool>,
}

impl IAudioSessionNotification_Impl for Watch_Impl {
    fn OnSessionCreated(&self, _: Ref<IAudioSessionControl>) -> Result<()> {
        self.changed.store(true, Ordering::Relaxed);
        Ok(())
    }
}

impl Sessions {
    fn new(changed: Arc<AtomicBool>) -> Result<Self> {
        let devices = unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)? };
        Ok(Self { devices, managers: Vec::new(), watch: Watch { changed }.into() })
    }

    fn scan(&mut self) -> Result<SessionScan> {
        let mut found = SessionScan::default();
        unsafe {
            let endpoints = self.devices.EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE)?;
            let count = endpoints.GetCount()?;
            found.incomplete = count == 0;
            for i in 0..count {
                if let Err(e) = self.endpoint_pids(&endpoints, i, &mut found.pids) {
                    found.incomplete = true;
                    crate::log::write(format_args!("couldn't read audio sessions on output {i} ({e})"));
                }
            }
        }
        Ok(found)
    }

    unsafe fn endpoint_pids(&mut self, endpoints: &IMMDeviceCollection, index: u32, pids: &mut Vec<u32>) -> Result<()> {
        unsafe {
            let device = endpoints.Item(index)?;
            let id = device.GetId()?;
            let key = id.to_string();
            CoTaskMemFree(Some(id.0 as _));
            let key = key?;
            let manager = match self.managers.iter().find(|(k, _)| *k == key) {
                Some((_, manager)) => manager.clone(),
                None => {
                    let manager: IAudioSessionManager2 = device.Activate(CLSCTX_ALL, None)?;
                    manager.RegisterSessionNotification(&self.watch)?;
                    self.managers.push((key.clone(), manager.clone()));
                    manager
                }
            };
            // counting the sessions is also what switches notifications on
            let (sessions, count) = match manager.GetSessionEnumerator().and_then(|sessions| {
                let count = sessions.GetCount()?;
                Ok((sessions, count))
            }) {
                Ok(result) => result,
                Err(e) => {
                    if let Some(pos) = self.managers.iter().position(|(k, _)| *k == key) {
                        let (_, stale) = self.managers.remove(pos);
                        let _ = stale.UnregisterSessionNotification(&self.watch);
                    }
                    return Err(e);
                }
            };
            for j in 0..count {
                let Ok(session) = sessions.GetSession(j) else { continue };
                let Ok(control) = session.cast::<IAudioSessionControl2>() else { continue };
                if control.IsSystemSoundsSession() == S_OK
                    || !matches!(control.GetState(), Ok(state) if state != AudioSessionStateExpired)
                {
                    continue;
                }
                if let Ok(pid) = control.GetProcessId() {
                    pids.push(pid);
                }
            }
            Ok(())
        }
    }
}

impl Drop for Sessions {
    fn drop(&mut self) {
        for (_, manager) in &self.managers {
            let _ = unsafe { manager.UnregisterSessionNotification(&self.watch) };
        }
    }
}

#[implement(IActivateAudioInterfaceCompletionHandler, IAgileObject)]
struct Activated {
    done: mpsc::SyncSender<()>,
}

impl IActivateAudioInterfaceCompletionHandler_Impl for Activated_Impl {
    fn ActivateCompleted(&self, _: Ref<IActivateAudioInterfaceAsyncOperation>) -> Result<()> {
        let _ = self.done.try_send(());
        Ok(())
    }
}

impl IAgileObject_Impl for Activated_Impl {}

/// An audio client on one process tree's output, or on everything but it (Windows build 20348 and later).
unsafe fn process(pid: u32, mode: PROCESS_LOOPBACK_MODE) -> Result<IAudioClient> {
    unsafe {
        let params = AUDIOCLIENT_ACTIVATION_PARAMS {
            ActivationType: AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
            Anonymous: AUDIOCLIENT_ACTIVATION_PARAMS_0 {
                ProcessLoopbackParams: AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS {
                    TargetProcessId: pid,
                    ProcessLoopbackMode: mode,
                },
            },
        };
        // the crate's drop would PropVariantClear the blob, which points at the stack
        let mut variant = std::mem::ManuallyDrop::new(PROPVARIANT::default());
        let inner = &mut variant.Anonymous.Anonymous;
        inner.vt = VT_BLOB;
        inner.Anonymous.blob = BLOB { cbSize: size_of_val(&params) as u32, pBlobData: &params as *const _ as *mut u8 };
        let (done, completed) = mpsc::sync_channel(1);
        let handler: IActivateAudioInterfaceCompletionHandler = Activated { done }.into();
        let operation = ActivateAudioInterfaceAsync(
            VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK,
            &IAudioClient::IID,
            Some(&*variant),
            &handler,
        )?;
        completed
            .recv_timeout(ACTIVATION_TIMEOUT)
            .map_err(|_| windows::core::Error::new(E_FAIL, "audio activation timed out"))?;
        let mut result = HRESULT(0);
        let mut client = None;
        operation.GetActivateResult(&mut result, &mut client)?;
        result.ok()?;
        client.ok_or(windows::core::Error::from(E_FAIL))?.cast()
    }
}

/// Lays one feed's timestamped packets onto an unbroken run of samples counted from the clock epoch.
/// Gaps become silence and overlaps are trimmed, so a feed never drifts from video by more than
/// `SLACK`, and a feed that delivers nothing still advances with the clock.
struct Timeline {
    frames: i64,
    pending: Vec<u8>,
}

const SLACK: i64 = RATE as i64 / 100;
// how far behind the clock a quiet feed is filled, comfortably past any packet still in flight
const LAG: i64 = SECOND / 10;

impl Timeline {
    /// A timeline whose first sample is frame `frames`, where its lane's mix has got to.
    fn at(frames: i64) -> Self {
        Self { frames, pending: Vec::new() }
    }

    fn push(&mut self, at: i64, pcm: &[u8]) {
        let offset = at * RATE as i64 / SECOND - self.frames;
        let pcm = if offset > SLACK {
            self.silence(offset);
            pcm
        } else if offset < -SLACK {
            &pcm[(-offset as usize * BLOCK).min(pcm.len())..]
        } else {
            pcm
        };
        self.pending.extend_from_slice(pcm);
        self.frames += (pcm.len() / BLOCK) as i64;
    }

    fn fill(&mut self, frames: i64) {
        let behind = frames - self.frames;
        if behind > SLACK {
            self.silence(behind);
        }
    }

    fn silence(&mut self, frames: i64) {
        self.pending.resize(self.pending.len() + frames as usize * BLOCK, 0);
        self.frames += frames;
    }
}

/// Sums every feed from `position` up to the frame all of them have reached (or up to `target`
/// when the lane has none) at `gain` percent, passing the first sample's time and mixed PCM to
/// `consume`. Every timeline's pending samples start at `position`, before and after.
fn mix<T>(
    timelines: &mut [&mut Timeline],
    position: &mut i64,
    target: i64,
    gain: u32,
    consume: impl FnOnce(i64, &[u8]) -> T,
) -> Option<T> {
    timelines.iter_mut().for_each(|timeline| timeline.fill(target));
    let end = timelines.iter().map(|timeline| timeline.frames).min().unwrap_or(target);
    if end <= *position {
        return None;
    }
    let length = (end - *position) as usize * BLOCK;
    let pts = *position * SECOND / RATE as i64;
    *position = end;
    // Mix a muted lane or a pair at 100% in one input, leaving any queued tail untouched.
    // Two samples can saturate immediately. More feeds have to add up before clamping.
    const SILENCE: &[u8] = &[0; 2048 * BLOCK]; // enough for a missed 20 ms poll
    match timelines {
        [] if length <= SILENCE.len() => return Some(consume(pts, &SILENCE[..length])),
        [] => return Some(consume(pts, &vec![0; length])),
        [one] if gain == 100 => return Some(consume(pts, one.pending.drain(..length).as_slice())),
        [others @ .., last] if gain == 0 => {
            for other in others {
                other.pending.drain(..length);
            }
            last.pending[..length].fill(0);
            return Some(consume(pts, last.pending.drain(..length).as_slice()));
        }
        [a, b] if gain == 100 => {
            let input = a.pending.drain(..length);
            let pcm = b.pending[..length].as_chunks_mut::<2>().0;
            for (sample, &add) in pcm.iter_mut().zip(input.as_slice().as_chunks::<2>().0) {
                *sample = i16::from_le_bytes(*sample).saturating_add(i16::from_le_bytes(add)).to_le_bytes();
            }
            return Some(consume(pts, b.pending.drain(..length).as_slice()));
        }
        _ => {}
    }
    // Bound the wide sum independently of poll length. Reuse just the
    // consumed part of the first feed and clamp after all feeds and gain.
    let (first, rest) = timelines.split_first_mut().expect("empty lanes returned silence");
    const SAMPLES: usize = 512;
    let mut scratch = [0i32; SAMPLES];
    let pcm = first.pending[..length].as_chunks_mut::<2>().0;
    for (i, block) in pcm.chunks_mut(SAMPLES).enumerate() {
        let totals = &mut scratch[..block.len()];
        for (total, sample) in totals.iter_mut().zip(block.iter()) {
            *total = i16::from_le_bytes(*sample) as i32;
        }
        let at = i * SAMPLES * 2;
        for other in rest.iter() {
            let input = other.pending[at..at + block.len() * 2].as_chunks::<2>().0;
            for (total, sample) in totals.iter_mut().zip(input) {
                *total += i16::from_le_bytes(*sample) as i32;
            }
        }
        for (sample, &total) in block.iter_mut().zip(totals.iter()) {
            let value = if gain == 100 { total } else { total * gain as i32 / 100 };
            *sample = (value.clamp(i16::MIN as i32, i16::MAX as i32) as i16).to_le_bytes();
        }
    }
    for other in rest {
        other.pending.drain(..length);
    }
    Some(consume(pts, first.pending.drain(..length).as_slice()))
}

/// The in-box AAC-LC encoder at 48 kHz stereo.
pub struct Aac {
    transform: IMFTransform,
    output_size: u32,
    /// the sample the last drain got no packet in, for the next one
    spare: Option<IMFSample>,
}

impl Aac {
    pub fn new() -> Result<Self> {
        Self::at(AAC_BYTES_PER_SECOND)
    }

    /// One of the rates the encoder takes: 12000, 16000, 20000 or 24000 bytes a second.
    pub fn at(bytes_per_second: u32) -> Result<Self> {
        unsafe {
            let input = MFT_REGISTER_TYPE_INFO { guidMajorType: MFMediaType_Audio, guidSubtype: MFAudioFormat_PCM };
            let output = MFT_REGISTER_TYPE_INFO { guidMajorType: MFMediaType_Audio, guidSubtype: MFAudioFormat_AAC };
            let mut found = std::ptr::null_mut();
            let mut count = 0;
            MFTEnumEx(
                MFT_CATEGORY_AUDIO_ENCODER,
                MFT_ENUM_FLAG_SYNCMFT | MFT_ENUM_FLAG_LOCALMFT | MFT_ENUM_FLAG_SORTANDFILTER,
                Some(&input),
                Some(&output),
                &mut found,
                &mut count,
            )?;
            let activates: Vec<Option<IMFActivate>> =
                (0..count as usize).map(|i| std::ptr::read(found.add(i))).collect();
            windows::Win32::System::Com::CoTaskMemFree(Some(found as _));
            let activate = activates
                .into_iter()
                .flatten()
                .next()
                .ok_or(windows::core::Error::new(MF_E_TOPO_CODEC_NOT_FOUND, "no aac encoder installed"))?;
            let transform: IMFTransform = activate.ActivateObject()?;

            let pcm = audio_type(MFAudioFormat_PCM)?;
            pcm.SetUINT32(&MF_MT_AUDIO_BLOCK_ALIGNMENT, BLOCK as u32)?;
            pcm.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, RATE * BLOCK as u32)?;
            transform.SetInputType(0, &pcm, 0)?;
            let aac = audio_type(MFAudioFormat_AAC)?;
            aac.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, bytes_per_second)?;
            aac.SetUINT32(&MF_MT_AAC_PAYLOAD_TYPE, 0)?;
            transform.SetOutputType(0, &aac, 0)?;
            transform.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
            transform.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
            let output_size = transform.GetOutputStreamInfo(0)?.cbSize.max(8192);
            Ok(Self { transform, output_size, spare: None })
        }
    }

    /// The encoder's output type, which carries the AudioSpecificConfig the muxer needs.
    pub fn output_type(&self) -> Result<IMFMediaType> {
        unsafe { self.transform.GetOutputCurrentType(0) }
    }

    pub fn encode(&mut self, pts: i64, pcm: &[u8]) -> Result<Vec<Packet>> {
        unsafe {
            let buffer = MFCreateMemoryBuffer(pcm.len() as u32)?;
            let mut target = std::ptr::null_mut();
            buffer.Lock(&mut target, None, None)?;
            std::ptr::copy_nonoverlapping(pcm.as_ptr(), target, pcm.len());
            buffer.Unlock()?;
            buffer.SetCurrentLength(pcm.len() as u32)?;
            let sample = MFCreateSample()?;
            sample.AddBuffer(&buffer)?;
            sample.SetSampleTime(pts)?;
            sample.SetSampleDuration((pcm.len() / BLOCK) as i64 * SECOND / RATE as i64)?;
            self.transform.ProcessInput(0, &sample, 0)?;
        }
        self.drain()
    }

    pub fn finish(&mut self) -> Result<Vec<Packet>> {
        unsafe { self.transform.ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN, 0)? };
        self.drain()
    }

    fn drain(&mut self) -> Result<Vec<Packet>> {
        let mut out = Vec::new();
        loop {
            unsafe {
                let sample = match self.spare.take() {
                    Some(sample) => sample,
                    None => {
                        let sample = MFCreateSample()?;
                        sample.AddBuffer(&MFCreateMemoryBuffer(self.output_size)?)?;
                        sample
                    }
                };
                let mut buffer = [MFT_OUTPUT_DATA_BUFFER {
                    dwStreamID: 0,
                    pSample: std::mem::ManuallyDrop::new(Some(sample)),
                    dwStatus: 0,
                    pEvents: std::mem::ManuallyDrop::new(None),
                }];
                let mut status = 0;
                let result = self.transform.ProcessOutput(0, &mut buffer, &mut status);
                let sample = std::mem::ManuallyDrop::take(&mut buffer[0].pSample);
                drop(std::mem::ManuallyDrop::take(&mut buffer[0].pEvents));
                match result {
                    Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => {
                        self.spare = sample;
                        return Ok(out);
                    }
                    Err(e) => return Err(e),
                    Ok(()) => {
                        let sample = sample.ok_or(windows::core::Error::from(E_FAIL))?;
                        out.push(Packet { key: true, ..packet(&sample, AAC_FRAME)? });
                    }
                }
            }
        }
    }
}

/// 16 bit stereo pcm at `RATE`, the format every lane is captured and encoded in
pub fn wave() -> WAVEFORMATEX {
    WAVEFORMATEX {
        wFormatTag: WAVE_FORMAT_PCM as u16,
        nChannels: CHANNELS,
        nSamplesPerSec: RATE,
        nAvgBytesPerSec: RATE * BLOCK as u32,
        nBlockAlign: BLOCK as u16,
        wBitsPerSample: 16,
        cbSize: 0,
    }
}

pub fn audio_type(subtype: windows::core::GUID) -> Result<IMFMediaType> {
    unsafe {
        let media = MFCreateMediaType()?;
        media.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
        media.SetGUID(&MF_MT_SUBTYPE, &subtype)?;
        media.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)?;
        media.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, RATE)?;
        media.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, CHANNELS as u32)?;
        Ok(media)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: i64 = SECOND / 1000;
    const PER_MS: i64 = RATE as i64 / 1000;

    fn tone(ms: i64, value: i16) -> Vec<u8> {
        value.to_le_bytes().repeat((ms * PER_MS) as usize * CHANNELS as usize)
    }

    fn samples(pts: i64, pcm: &[u8]) -> (i64, Vec<i16>) {
        (pts, pcm.as_chunks::<2>().0.iter().map(|&s| i16::from_le_bytes(s)).collect())
    }

    fn mixed(timelines: &mut [&mut Timeline], position: &mut i64, target_ms: i64) -> (i64, Vec<i16>) {
        mix(timelines, position, target_ms * PER_MS, 100, samples).unwrap()
    }

    fn values(ms: i64) -> usize {
        (ms * PER_MS) as usize * CHANNELS as usize
    }

    #[test]
    fn a_late_first_packet_is_preceded_by_silence() {
        let mut timeline = Timeline::at(0);
        timeline.push(50 * MS, &tone(10, 1));
        let (pts, pcm) = mixed(&mut [&mut timeline], &mut 0, 0);
        assert_eq!((pts, pcm.len()), (0, values(60)));
        assert!(pcm[..values(50)].iter().all(|&s| s == 0) && pcm[values(50)..].iter().all(|&s| s == 1));
    }

    #[test]
    fn jitter_within_slack_stays_contiguous() {
        let mut timeline = Timeline::at(0);
        timeline.push(0, &tone(10, 1));
        timeline.push(13 * MS, &tone(10, 1));
        timeline.push(18 * MS, &tone(10, 1));
        let (pts, pcm) = mixed(&mut [&mut timeline], &mut 0, 0);
        assert_eq!((pts, pcm.len()), (0, values(30)));
        assert!(pcm.iter().all(|&s| s == 1));
    }

    #[test]
    fn overlap_beyond_slack_is_trimmed() {
        let mut timeline = Timeline::at(0);
        timeline.push(0, &tone(100, 1));
        timeline.push(50 * MS, &tone(100, 1));
        assert_eq!(mixed(&mut [&mut timeline], &mut 0, 0).1.len(), values(150));
    }

    #[test]
    fn a_quiet_feed_keeps_pace_with_the_clock() {
        let mut timeline = Timeline::at(0);
        let mut position = 0;
        assert_eq!(mixed(&mut [&mut timeline], &mut position, 900).1.len(), values(900));
        assert!(mix(&mut [&mut timeline], &mut position, 905 * PER_MS, 100, samples).is_none());
        timeline.push(990 * MS, &tone(10, 1));
        let (pts, pcm) = mixed(&mut [&mut timeline], &mut position, 905);
        assert_eq!((pts, pcm.len()), (900 * MS, values(100)));
    }

    #[test]
    fn feeds_are_summed_and_clipped() {
        let (mut a, mut b) = (Timeline::at(0), Timeline::at(0));
        let mut position = 0;
        a.push(0, &tone(10, 30_000));
        b.push(0, &tone(10, 30_000));
        assert!(mixed(&mut [&mut a, &mut b], &mut position, 0).1.iter().all(|&s| s == i16::MAX));
        a.push(10 * MS, &tone(10, 100));
        b.push(10 * MS, &tone(10, -40));
        let (pts, pcm) = mixed(&mut [&mut a, &mut b], &mut position, 0);
        assert_eq!(pts, 10 * MS);
        assert!(pcm.iter().all(|&s| s == 60));
    }

    #[test]
    fn a_lane_plays_at_its_volume_and_clips() {
        let mut timeline = Timeline::at(0);
        timeline.push(0, &tone(10, 1000));
        let quiet = mix(&mut [&mut timeline], &mut 0, 0, 50, samples).unwrap().1;
        assert!(quiet.iter().all(|&s| s == 500));
        let mut timeline = Timeline::at(0);
        timeline.push(0, &tone(10, -20_000));
        let loud = mix(&mut [&mut timeline], &mut 0, 0, 200, samples).unwrap().1;
        assert!(loud.iter().all(|&s| s == i16::MIN));
    }

    #[test]
    fn a_lane_gets_its_volume_by_name() {
        let volumes = BTreeMap::from([("others".to_string(), 40), ("mic".to_string(), 900)]);
        let lanes = lanes(None, &[], Some((String::new(), 0)), &volumes);
        let gains: Vec<(&str, u32)> = lanes.iter().map(|lane| (lane.name.as_str(), lane.gain)).collect();
        assert_eq!(gains.first(), Some(&("desktop", 100)));
        assert_eq!(gains.last(), Some(&("mic", 200)));
    }

    #[test]
    fn a_feed_joining_late_lines_up_with_the_mix() {
        let mut a = Timeline::at(0);
        let mut position = 0;
        a.push(0, &tone(20, 1));
        mixed(&mut [&mut a], &mut position, 0);
        let mut b = Timeline::at(position);
        b.push(15 * MS, &tone(15, 2));
        a.push(20 * MS, &tone(10, 1));
        let (pts, pcm) = mixed(&mut [&mut a, &mut b], &mut position, 0);
        assert_eq!((pts, pcm.len()), (20 * MS, values(10)));
        assert!(pcm.iter().all(|&s| s == 3));
    }

    #[test]
    fn a_single_feed_reuses_its_pcm_even_if_encoding_fails() {
        let mut position = 10 * PER_MS;
        let mut timeline = Timeline::at(position);
        let bytes = [i16::MIN, i16::MAX, -1, 0].map(i16::to_le_bytes).concat();
        timeline.push(10 * MS, &bytes);
        let buffer = timeline.pending.as_ptr();
        let result = mix(&mut [&mut timeline], &mut position, 0, 100, |pts, pcm| {
            assert_eq!(pts, 10 * MS);
            assert_eq!(pcm, bytes);
            assert_eq!(pcm.as_ptr(), buffer);
            Err::<(), _>("encoder failed")
        });
        assert_eq!(result, Some(Err("encoder failed")));
        assert_eq!(position, 10 * PER_MS + 2);
        assert!(timeline.pending.is_empty());
        assert_eq!(timeline.pending.as_ptr(), buffer);
        assert!(mix(&mut [&mut timeline], &mut position, 0, 100, samples).is_none());
        timeline.push(10 * MS, &[1, 0, 2, 0]);
        assert_eq!(mixed(&mut [&mut timeline], &mut position, 0).1, [1, 2]);
    }

    #[test]
    fn muting_and_mixing_reuse_only_the_consumed_samples() {
        for (gain, value) in [(0, 0), (100, i16::MAX)] {
            let (mut a, mut b) = (Timeline::at(0), Timeline::at(0));
            let mut position = 0;
            a.push(0, &tone(10, 20_000));
            b.push(0, &tone(20, 19_997));
            let buffer = b.pending.as_ptr();
            let result = mix(&mut [&mut a, &mut b], &mut position, 0, gain, |_, pcm| {
                assert_eq!(pcm.as_ptr(), buffer);
                assert_eq!(pcm, tone(10, value));
                Err::<(), _>("encoder failed")
            });
            assert_eq!(result, Some(Err("encoder failed")));
            assert!(a.pending.is_empty());
            assert_eq!(b.pending, tone(10, 19_997));
            assert_eq!(mixed(&mut [&mut b], &mut position, 0), (10 * MS, vec![19_997; values(10)]));
        }
    }

    #[test]
    fn gain_reuses_the_consumed_prefix_and_leaves_the_tail_unscaled() {
        let (mut a, mut b, mut c) = (Timeline::at(0), Timeline::at(0), Timeline::at(0));
        let mut position = 0;
        a.push(0, &tone(20, 25_000));
        b.push(0, &tone(10, 25_000));
        c.push(0, &tone(10, -19_999));
        let buffer = a.pending.as_ptr();
        let result = mix(&mut [&mut a, &mut b, &mut c], &mut position, 0, 50, |pts, pcm| {
            assert_eq!(pts, 0);
            assert_eq!(pcm.as_ptr(), buffer);
            assert_eq!(pcm, tone(10, 15_000));
            Err::<(), _>("encoder failed")
        });
        assert_eq!(result, Some(Err("encoder failed")));
        assert_eq!(position, 10 * PER_MS);
        assert!(b.pending.is_empty() && c.pending.is_empty());
        assert_eq!(a.pending, tone(10, 25_000));
        assert_eq!(mixed(&mut [&mut a], &mut position, 0), (10 * MS, vec![25_000; values(10)]));
    }

    #[test]
    fn three_feeds_only_clip_after_the_last_sample() {
        let (mut a, mut b, mut c) = (Timeline::at(0), Timeline::at(0), Timeline::at(0));
        a.push(0, &tone(10, 25_000));
        b.push(0, &tone(10, 25_000));
        c.push(0, &tone(10, -20_000));
        let (_, pcm) = mixed(&mut [&mut a, &mut b, &mut c], &mut 0, 0);
        assert_eq!(pcm, vec![30_000; values(10)]);
    }

    #[test]
    fn switching_to_one_feed_keeps_the_unmixed_tail_in_sync() {
        let (mut a, mut b) = (Timeline::at(0), Timeline::at(0));
        let mut position = 0;
        a.push(0, &tone(20, -400));
        b.push(0, &tone(10, 500));
        assert_eq!(mixed(&mut [&mut a, &mut b], &mut position, 0), (0, vec![100; values(10)]));
        assert_eq!(mixed(&mut [&mut a], &mut position, 0), (10 * MS, vec![-400; values(10)]));
        assert_eq!(mixed(&mut [], &mut position, 30), (20 * MS, vec![0; values(10)]));
    }

    #[test]
    fn a_lane_with_no_feeds_records_silence() {
        let mut position = 0;
        for (start, end) in [(0, 10), (10, 30), (30, 101)] {
            let (pts, pcm) = mixed(&mut [], &mut position, end);
            assert_eq!(pts, start * MS);
            assert_eq!(pcm, vec![0; values(end - start)]);
        }
    }

    fn processes(list: &[(u32, u32, &str)]) -> Processes {
        Processes(list.iter().map(|&(pid, parent, name)| (pid, (parent, name.to_string()))).collect())
    }

    #[test]
    fn lanes_never_share_a_process_tree() {
        let running = processes(&[
            (1, 0, "explorer.exe"),
            (10, 1, "steam.exe"),
            (11, 10, "steamwebhelper.exe"),
            (20, 10, "game.exe"),
            (21, 20, "game-helper.exe"),
            (30, 1, "discord.exe"),
            (31, 30, "discord.exe"),
            (40, 1, "chrome.exe"),
            (41, 40, "chrome.exe"),
            (50, 1, "clip.exe"),
        ]);
        let sources = [
            Source::Process(20),
            Source::Rest,
            Source::Named(vec!["discord.exe".into()]),
            Source::Named(vec!["steam.exe".into()]),
            Source::Microphone { device: String::new(), hold: 0 },
        ];
        let trees = assign(&sources, &running, &[11, 21, 31, 41, 40, 10, 50, 99], 50);
        // steam is the game's parent, so its lane can't record steam itself, only the web helper under it
        assert_eq!(trees, vec![vec![20], vec![40], vec![30], vec![11], vec![MIC]]);
    }

    // fortnite as it runs here: epic's launcher holds a session four levels above the game
    fn fortnite() -> Processes {
        processes(&[
            (1, 0, "explorer.exe"),
            (9, 1, "epicgameslauncher.exe"),
            (10, 9, "fortnitebootstrapper.exe"),
            (11, 10, "fortnitelauncher.exe"),
            (12, 11, "fortniteclient-win64-shipping_eac_eos.exe"),
            (13, 12, "fortniteclient-win64-shipping.exe"),
            (14, 13, "crashreporter.exe"),
            (15, 14, "crashreporter.exe"),
        ])
    }

    #[test]
    fn a_sound_two_levels_below_a_feed_gets_its_own_feed() {
        assert_eq!(assign(&[Source::Rest], &fortnite(), &[9, 13], 7), vec![vec![9, 13]]);
        // a direct child is already in its parent's feed
        assert_eq!(assign(&[Source::Rest], &fortnite(), &[9, 10, 13, 14], 7), vec![vec![9, 13]]);
    }

    #[test]
    fn a_launcher_above_the_game_s_parent_is_recorded_and_the_game_s_grandchild_stays_in_its_lane() {
        let trees = assign(&[Source::Process(13), Source::Rest], &fortnite(), &[9, 13, 15], 7);
        assert_eq!(trees, vec![vec![13, 15], vec![9]]);
        // the game's direct parent can't be recorded without the game
        assert_eq!(assign(&[Source::Process(13), Source::Rest], &fortnite(), &[12], 7), vec![vec![13], vec![]]);
    }

    #[test]
    fn clip_s_parent_stays_out_but_its_grandparent_is_recorded() {
        let running =
            processes(&[(1, 0, "explorer.exe"), (2, 1, "terminal.exe"), (3, 2, "shell.exe"), (50, 3, "clip.exe")]);
        assert_eq!(assign(&[Source::Rest], &running, &[1, 2, 3, 50], 50), vec![vec![1]]);
    }

    #[test]
    fn a_reused_parent_id_stops_pulling_its_new_owner_into_the_game_tree() {
        // the game's launcher (20) exited and chrome now has its id, younger than the game it "parents"
        let mut running = processes(&[(1, 0, "explorer.exe"), (20, 1, "chrome.exe"), (21, 20, "game.exe")]).0;
        unlink_reused(&mut running, &HashMap::from([(1, 5), (20, 300), (21, 200)]));
        let trees = assign(&[Source::Process(21), Source::Rest], &Processes(running), &[20, 21], 7);
        assert_eq!(trees, vec![vec![21], vec![20]]);
    }

    #[test]
    fn a_child_with_a_lower_id_stays_in_the_feed_of_a_parent_whose_link_was_cut() {
        // windows lists the idle process as 0, its own parent, which is where a cut link points
        let running = processes(&[(0, 0, "[system process]"), (50, 0, "game.exe"), (40, 50, "game-audio.exe")]);
        assert_eq!(assign(&[Source::Rest], &running, &[40, 50], 7), vec![vec![50]]);
    }

    #[test]
    fn a_parent_older_than_its_child_keeps_the_link() {
        let mut running = processes(&[(1, 0, "explorer.exe"), (20, 1, "steam.exe"), (21, 20, "game.exe")]).0;
        unlink_reused(&mut running, &HashMap::from([(1, 5), (20, 100), (21, 200)]));
        assert_eq!(running[&21].0, 20);
    }

    #[test]
    fn only_a_pid_lane_takes_clip_itself() {
        let running = processes(&[(1, 0, "explorer.exe"), (50, 1, "clip.exe")]);
        let sources = [Source::Named(vec!["clip.exe".into()]), Source::Process(50), Source::Rest];
        assert_eq!(assign(&sources, &running, &[50], 50), vec![vec![], vec![50], vec![]]);
    }

    #[test]
    fn an_except_lane_keeps_its_one_feed_whatever_else_runs() {
        let running = processes(&[(1, 0, "explorer.exe"), (10, 1, "steam.exe"), (20, 10, "game.exe")]);
        let trees = assign(&[Source::Process(20), Source::Except(20)], &running, &[10, 20], 7);
        assert_eq!(trees, vec![vec![20], vec![20]]);
        let trees = assign(&[Source::Process(13), Source::Except(13)], &fortnite(), &[9, 13, 15], 7);
        assert_eq!(trees, vec![vec![13], vec![13]]);
        assert_eq!(assign(&[Source::Except(20)], &processes(&[]), &[], 7), vec![vec![20]]);
    }

    #[test]
    fn an_exclude_feed_needs_no_other_process_listed() {
        let own = std::process::id();
        let mut child = std::process::Command::new("cmd")
            .args(["/c", "pause"])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let mic = Source::Microphone { device: String::new(), hold: 0 };
        for pid in [own, child.id()] {
            let sources = [Source::Process(pid), Source::Except(pid), mic.clone()];
            let needed = Processes::for_lanes(&sources);
            assert_eq!(needed.0.keys().collect::<Vec<_>>(), [&pid]);
            let trees = assign(&sources, &needed, &[], own);
            assert_eq!(trees, vec![vec![pid], vec![pid], vec![MIC]]);
            assert_eq!(trees, assign(&sources, &Processes::snapshot(), &[], own));
        }
        // the handle kept here holds on to the id of a process that's gone
        child.kill().unwrap();
        child.wait().unwrap();
        let gone = [Source::Process(child.id()), Source::Except(child.id())];
        assert!(Processes::for_lanes(&gone).0.is_empty() && !runs(0));
        assert!(Processes::for_lanes(&[Source::Except(own), mic.clone()]).0.is_empty());
        // lanes that follow apps still get the whole tree
        for source in [Source::Rest, Source::Named(vec!["discord.exe".into()])] {
            assert!(Processes::for_lanes(&[Source::Process(own), source]).0.len() > 1);
        }
        assert!(Processes::for_lanes(&[Source::Process(own), mic]).0.len() > 1);
    }

    #[test]
    fn a_game_that_exits_leaves_its_lane_empty() {
        let running = processes(&[(1, 0, "explorer.exe"), (40, 1, "chrome.exe")]);
        assert_eq!(assign(&[Source::Process(20), Source::Rest], &running, &[40], 7), vec![vec![], vec![40]]);
    }

    #[test]
    fn a_missing_microphone_starts_silent_and_retries_after_cooldown() {
        let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        unsafe { MFStartup(MF_VERSION, MFSTARTUP_FULL) }.unwrap();
        let mut channel = Channel::new(Source::Microphone { device: String::new(), hold: 0 }, 100).unwrap();
        assert!(channel.feeds.is_empty());

        let mut attempts = 0;
        let fail = |_: &Source, pid: u32| -> Result<Input> {
            assert_eq!(pid, MIC);
            attempts += 1;
            capture_client(None, |_| Err(ERROR_NOT_FOUND.into()))
        };
        let warning = rescan(std::slice::from_mut(&mut channel), || Ok(SessionScan::default()), fail).unwrap();
        assert_eq!(warning, Some("mic unavailable, retrying"));
        assert_eq!(attempts, 1);
        assert!(channel.feeds.is_empty());
        assert_eq!(channel.failed.len(), 1);
        assert_eq!(channel.failed[0].0, MIC);

        // A failed source is retried only after the cooldown.
        channel.retarget_with(&[MIC], |_, _| {
            attempts += 1;
            Err(ERROR_NOT_FOUND.into())
        });
        assert_eq!(attempts, 1);

        // polling without a feed still advances the timeline with silence
        let clock = Clock::start();
        std::thread::sleep(Duration::from_millis(160));
        let (mut packets, lost) = channel.poll(&clock).unwrap();
        assert!(!lost);
        assert!(channel.position > 0);

        // once cooldown elapses, retarget retries opening the microphone
        channel.failed[0].1 -= RETRY;
        channel.retarget_with(&[MIC], |_, _| {
            attempts += 1;
            Err(ERROR_NOT_FOUND.into())
        });
        assert_eq!(attempts, 2);

        packets.extend(channel.aac.finish().unwrap());
        assert!(!packets.is_empty());
    }

    #[test]
    fn game_and_exclude_loopback_need_no_output_enumerator() {
        let sources = [Source::Process(20), Source::Except(20), Source::Microphone { device: String::new(), hold: 0 }];
        let running = processes(&[(20, 1, "game.exe")]);
        let (feeds, partial) =
            targets(&sources, &running, 7, std::iter::empty(), || panic!("unexpected scan")).unwrap();
        assert_eq!(feeds, [vec![20], vec![20], vec![MIC]]);
        assert!(!partial);
    }

    #[test]
    fn missing_outputs_keep_live_feeds_until_a_complete_scan() {
        let sources = [Source::Process(20), Source::Rest, Source::Named(vec!["chat.exe".into()])];
        let running = processes(&[(20, 1, "game.exe"), (30, 1, "chat.exe"), (40, 1, "music.exe"), (50, 1, "web.exe")]);
        let plan = |scan| targets(&sources, &running, 7, [20, 30, 40, 99, MIC].into_iter(), || scan);
        for code in [ERROR_NOT_FOUND.to_hresult(), AUDCLNT_E_DEVICE_INVALIDATED] {
            let (feeds, partial) = plan(Err(code.into())).unwrap();
            assert!(partial);
            assert_eq!(feeds, [vec![20], vec![40], vec![30]]);
        }
        let (feeds, partial) = plan(Ok(SessionScan { pids: vec![50], incomplete: true })).unwrap();
        assert!(partial);
        assert_eq!(feeds, [vec![20], vec![40, 50], vec![30]]);
        let (feeds, partial) = plan(Ok(SessionScan { pids: vec![50], incomplete: false })).unwrap();
        assert!(!partial);
        assert_eq!(feeds, [vec![20], vec![50], vec![30]]);
        assert_eq!(plan(Err(E_FAIL.into())).unwrap_err().code(), E_FAIL);
    }

    #[test]
    fn missing_outputs_on_startup_still_open_named_and_microphone_feeds() {
        let sources = [
            Source::Process(20),
            Source::Rest,
            Source::Named(vec!["chat.exe".into()]),
            Source::Microphone { device: String::new(), hold: 0 },
        ];
        let running = processes(&[(20, 1, "game.exe"), (30, 1, "chat.exe")]);
        let (feeds, partial) =
            targets(&sources, &running, 7, std::iter::empty(), || Err(ERROR_NOT_FOUND.into())).unwrap();
        assert!(partial);
        assert_eq!(feeds, [vec![20], vec![], vec![30], vec![MIC]]);
    }

    #[test]
    fn microphone_activation_recovers_from_a_stale_endpoint_but_not_unrelated_errors() {
        let selected = capture_client(Some(Ok("chosen")), |_| panic!("unexpected fallback"));
        assert_eq!(selected.unwrap(), "chosen");
        let mut roles = Vec::new();
        let picked = capture_client(Some(Err(AUDCLNT_E_DEVICE_INVALIDATED.into())), |role| {
            roles.push(role);
            if role == eMultimedia {
                Ok("media")
            } else {
                Err(ERROR_NOT_FOUND.into())
            }
        });
        assert_eq!(picked.unwrap(), "media");
        assert_eq!(roles, vec![eConsole, eCommunications, eMultimedia]);
        let denied = capture_client::<&str>(Some(Err(E_FAIL.into())), |_| panic!("unexpected fallback"));
        assert_eq!(denied.unwrap_err().code(), E_FAIL);
    }

    #[test]
    fn default_capture_falls_back_to_communications_only_on_not_found() {
        let mut roles = Vec::new();
        let picked = capture_client(None, |role| {
            roles.push(role);
            if role == eConsole {
                Err(ERROR_NOT_FOUND.into())
            } else {
                Ok("comm")
            }
        });
        assert_eq!(picked.unwrap(), "comm");
        assert_eq!(roles, vec![eConsole, eCommunications]);

        let mut roles = Vec::new();
        let err = capture_client::<&str>(None, |role| {
            roles.push(role);
            Err(E_FAIL.into())
        });
        assert_eq!(err.unwrap_err().code(), E_FAIL);
        assert_eq!(roles, vec![eConsole]);
    }
}
