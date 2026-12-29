use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::hash::{Hash, Hasher};
use std::os::windows::ffi::OsStringExt;
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::AsRawHandle;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::UNIX_EPOCH;

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use windows::core::PCWSTR;
use windows::Win32::Foundation::HANDLE;
use windows::Win32::Storage::FileSystem::{
    FileFullDirectoryInfo, GetFileInformationByHandleEx, FILE_FLAG_BACKUP_SEMANTICS, FILE_FULL_DIR_INFO,
};
use windows::Win32::UI::Shell::{
    SHFileOperationW, FOF_ALLOWUNDO, FOF_NOCONFIRMATION, FOF_NOERRORUI, FOF_SILENT, FO_DELETE, SHFILEOPSTRUCTW,
};

/// Clips of one app saved less than this far apart belong to one session.
const SESSION_GAP: u64 = 30 * 60 * 1000;

#[derive(Serialize, Clone, Copy, PartialEq, Debug)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Clip,
    /// a screenshot, a saved frame or a gif
    Image,
}

#[derive(Serialize)]
pub struct Clip {
    pub path: PathBuf,
    pub kind: Kind,
    /// the folder name, for clips in another app's folder that clip only reads
    pub source: Option<String>,
    pub app: String,
    pub name: String,
    pub bytes: u64,
    /// milliseconds since the unix epoch
    pub modified: u64,
    pub seconds: f64,
    pub fps: f64,
    /// hevc with hdr10 metadata, which many players and sites can't show
    pub hdr: bool,
    pub starred: bool,
    /// seconds into the clip where alt+f10 was pressed
    pub marks: Vec<f64>,
    pub session: usize,
    pub thumb: Option<PathBuf>,
    /// the app's exe icon, once clip has recorded it
    #[serde(serialize_with = "serialize_icon")]
    pub icon: Option<Arc<PathBuf>>,
}

// Share each app's path for the lifetime of a listing. The UI still gets
// a plain path (or null) with each item.
fn serialize_icon<S: serde::Serializer>(icon: &Option<Arc<PathBuf>>, serializer: S) -> Result<S::Ok, S::Error> {
    icon.as_deref().serialize(serializer)
}

/// What clip remembers about clips beside the files, kept next to the settings.
#[derive(Serialize, Deserialize, Default)]
#[serde(default)]
pub struct Marks {
    // These keys and lists are replaced rather than grown in place.
    // Boxed slices retain no spare capacity while Clip is in the tray.
    /// paths inside the clips folder, with forward slashes
    starred: HashSet<Box<str>>,
    marked: HashMap<Box<str>, Box<[f64]>>,
    /// whole lowercase paths of the files clip wrote, the only ones cleanup may delete
    written: HashSet<Box<str>>,
    /// the files in clip's own default folder were taken as written once
    seeded: bool,
    /// Where this snapshot already exists. Startup seeds and trims on
    /// separate threads; neither needs to rewrite an unchanged library.
    #[serde(skip)]
    saved: Option<PathBuf>,
}

impl Marks {
    /// The library in `file`, or an empty one with what went wrong when it can't be read.
    pub fn load(file: &Path) -> (Self, Option<String>) {
        match read_json::<Self>(file) {
            Ok(Some(mut marks)) => {
                marks.saved = Some(file.to_owned());
                (marks, None)
            }
            Ok(None) => (Self::default(), None),
            // a library that can't be read isn't seeded again, so its clips stay out of cleanup
            Err(e) => (Self { seeded: true, ..Self::default() }, Some(e)),
        }
    }

    pub fn store(&mut self, file: &Path) -> Result<(), String> {
        if self.saved.as_deref() == Some(file) && file.is_file() {
            return Ok(());
        }
        // A star or marker edit rewrites the library. Don't build another
        // full copy of every path and timestamp as a single string.
        replace_json(file, |out| {
            use std::io::Write;
            let entries = self.written.len() + self.starred.len() + self.marked.len();
            let mut buffer = std::io::BufWriter::with_capacity((entries * 64).clamp(128, 128 * 1024), out);
            serde_json::to_writer_pretty(&mut buffer, self)?;
            buffer.flush()
        })
        .map_err(|e| format!("can't save the library: {e}"))?;
        self.saved = Some(file.to_owned());
        Ok(())
    }

    pub fn wrote(&mut self, path: &Path) {
        self.saved = None;
        self.written.insert(whole(path));
    }

    pub fn ours(&self, path: &Path) -> bool {
        self.written.contains(&whole(path))
    }

    /// Takes every clip and image already in `dir` as clip's, once, for clips saved before clip kept count.
    pub fn seed(&mut self, dir: &Path) {
        if !std::mem::replace(&mut self.seeded, true) {
            self.saved = None;
            visit_media(dir, "", |entry, _| {
                self.written.insert(whole(&entry.path()));
            });
        }
    }

    pub fn starred(&self, folder: &Path, path: &Path) -> bool {
        !self.starred.is_empty() && self.starred.contains(key(folder, path).as_ref())
    }

    pub fn star(&mut self, folder: &Path, path: &Path, on: bool) {
        self.saved = None;
        let key = key(folder, path);
        if on {
            self.starred.insert(key.into());
        } else {
            self.starred.remove(key.as_ref());
        }
    }

    pub fn marks(&self, folder: &Path, path: &Path) -> &[f64] {
        self.at(&key(folder, path))
    }

    fn at(&self, key: &str) -> &[f64] {
        self.marked.get(key).map_or(&[], Box::as_ref)
    }

    pub fn mark(&mut self, folder: &Path, path: &Path, at: Vec<f64>) {
        self.saved = None;
        if at.is_empty() {
            self.marked.remove(key(folder, path).as_ref());
        } else {
            self.marked.insert(key(folder, path).into(), at.into_boxed_slice());
        }
    }

    pub fn moved(&mut self, folder: &Path, from: &Path, to: &Path) {
        self.saved = None;
        if self.starred.remove(key(folder, from).as_ref()) {
            self.starred.insert(key(folder, to).into());
        }
        if let Some(at) = self.marked.remove(key(folder, from).as_ref()) {
            self.marked.insert(key(folder, to).into(), at);
        }
        if self.written.remove(&whole(from)) {
            self.written.insert(whole(to));
        }
    }

    pub fn forget(&mut self, folder: &Path, path: &Path) {
        self.saved = None;
        self.starred.remove(key(folder, path).as_ref());
        self.marked.remove(key(folder, path).as_ref());
        self.written.remove(&whole(path));
    }
}

fn key<'a>(folder: &Path, path: &'a Path) -> Cow<'a, str> {
    let key = path.strip_prefix(folder).unwrap_or(path).to_string_lossy();
    if key.contains('\\') {
        Cow::Owned(key.replace('\\', "/"))
    } else {
        key
    }
}

// windows paths match in any case
fn whole(path: &Path) -> Box<str> {
    let path = path.to_string_lossy();
    let lower = if path.contains('/') { path.replace('/', "\\").to_lowercase() } else { path.to_lowercase() };
    lower.into_boxed_str()
}

/// What a json file holds, None when there's none yet. One that won't parse is copied beside itself
/// as `.bad` before clip goes on without it, so writing a fresh one can't lose it.
pub fn read_json<T: DeserializeOwned>(file: &Path) -> Result<Option<T>, String> {
    let text = match std::fs::read_to_string(file) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        text => text.map_err(|e| format!("couldn't read {}: {e}", file.display()))?,
    };
    serde_json::from_str(&text).map(Some).map_err(|e| {
        let bad = sibling(file, ".bad");
        match std::fs::copy(file, &bad) {
            Ok(_) => format!("{} couldn't be read ({e}), a copy is at {}", file.display(), bad.display()),
            Err(copy) => format!("{} couldn't be read ({e}) or copied aside ({copy})", file.display()),
        }
    })
}

pub fn write_json(file: &Path, text: &str) -> std::io::Result<()> {
    use std::io::Write;
    replace_json(file, |out| out.write_all(text.as_bytes()))
}

/// Finish and sync the sibling before renaming, so a crash or a full drive
/// mid-write leaves the old file whole.
fn replace_json(file: &Path, write: impl FnOnce(&mut std::fs::File) -> std::io::Result<()>) -> std::io::Result<()> {
    let part = sibling(file, ".new");
    let written = std::fs::File::create(&part).and_then(|mut out| {
        write(&mut out)?;
        out.sync_all()
    });
    written.and_then(|()| std::fs::rename(&part, file)).inspect_err(|_| drop(std::fs::remove_file(&part)))
}

fn sibling(file: &Path, tail: &str) -> PathBuf {
    let mut name = file.as_os_str().to_owned();
    name.push(tail);
    name.into()
}

/// What a file is by its extension, if the library shows it.
pub fn kind(path: &Path) -> Option<Kind> {
    let ext = path.extension()?;
    if ext.eq_ignore_ascii_case("mp4") {
        Some(Kind::Clip)
    } else if ext.eq_ignore_ascii_case("png") || ext.eq_ignore_ascii_case("gif") {
        Some(Kind::Image)
    } else {
        None
    }
}

/// The files of `dir` and its app folders, with the app each belongs to. Files straight in `dir` go
/// to `flat`.
fn visit_media(dir: &Path, flat: &str, mut visit: impl FnMut(std::fs::DirEntry, &str)) {
    let entries = |dir: &Path| std::fs::read_dir(dir).into_iter().flatten().flatten();
    for entry in entries(dir) {
        if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            let app = entry.file_name();
            let app = app.to_string_lossy();
            for inner in entries(&entry.path()) {
                if kind(Path::new(&inner.file_name())).is_some() {
                    visit(inner, &app);
                }
            }
        } else if kind(Path::new(&entry.file_name())).is_some() {
            visit(entry, flat);
        }
    }
}

fn scan(dir: &Path, flat: &str) -> Vec<(std::fs::DirEntry, String)> {
    let mut found = Vec::new();
    visit_media(dir, flat, |entry, app| found.push((entry, app.to_owned())));
    found
}

fn folder_name(dir: &Path) -> String {
    dir.file_name().map_or_else(|| dir.display().to_string(), |name| name.to_string_lossy().into_owned())
}

/// Every clip and image in `folder` and its app folders, then in each of `sources` that clip only
/// reads, newest first and grouped into sessions. A file in a source that the clips folder has a copy
/// of, by name and size, shows once. The same pass drops obsolete cached stills. Only videos that aren't
/// in `videos` as they are now get opened, and it's left with the ones listed.
pub fn list_and_prune(
    folder: &Path,
    sources: &[PathBuf],
    marks: &Mutex<Marks>,
    thumbs: &Path,
    videos: &Mutex<Videos>,
) -> Vec<Clip> {
    list_with(folder, sources, marks, thumbs, videos, crate::save::probe)
}

/// what the last listing read from inside each video, by a hash of its path, size and times
pub type Videos = HashMap<u64, Video>;

#[derive(Clone, Copy)]
pub struct Video {
    seconds: f64,
    fps: f64,
    hdr: bool,
}

/// when each video in `dir` last changed in any way, which a program that sets the modified time back
/// after a write leaves alone. empty on drives that don't report it
fn changes(dir: &Path) -> HashMap<OsString, i64> {
    let mut found = HashMap::new();
    let mut open = std::fs::OpenOptions::new();
    let Ok(dir) = open.read(true).custom_flags(FILE_FLAG_BACKUP_SEMANTICS.0).open(dir) else { return found };
    let mut buffer = vec![0u64; 4096];
    let size = size_of_val(buffer.as_slice()) as u32;
    let handle = HANDLE(dir.as_raw_handle());
    while unsafe { GetFileInformationByHandleEx(handle, FileFullDirectoryInfo, buffer.as_mut_ptr().cast(), size) }
        .is_ok()
    {
        let mut at = buffer.as_ptr().cast::<u8>();
        loop {
            let entry = at.cast::<FILE_FULL_DIR_INFO>();
            let (next, changed, name) = unsafe {
                let name = (&raw const (*entry).FileName).cast::<u16>();
                let name = std::slice::from_raw_parts(name, (*entry).FileNameLength as usize / 2);
                ((*entry).NextEntryOffset, (*entry).ChangeTime, OsString::from_wide(name))
            };
            if changed != 0 && kind(Path::new(&name)) == Some(Kind::Clip) {
                found.insert(name, changed);
            }
            if next == 0 {
                break;
            }
            at = unsafe { at.add(next as usize) };
        }
    }
    found
}

fn list_with(
    folder: &Path,
    sources: &[PathBuf],
    marks: &Mutex<Marks>,
    thumbs: &Path,
    videos: &Mutex<Videos>,
    probe: impl Fn(&Path) -> std::io::Result<crate::save::Probe> + Sync,
) -> Vec<Clip> {
    // Snapshot ownership-sensitive file metadata, stars and marks together. Release
    // the lock before opening videos, so saves and star edits needn't wait on them.
    let mut clips = inventory(folder, sources, &marks.lock().expect("marks poisoned"), true);
    read_videos(&mut clips, videos, probe);
    refresh_thumbs(thumbs, &mut clips);
    newest_first(&mut clips);
    assign_sessions_and_icons(&mut clips, |app| {
        let path = icon(thumbs, app);
        path.is_file().then(|| Arc::new(path))
    });
    clips
}

/// the most videos opened at once, which mostly wait on the drive
const PROBES: usize = 8;

/// fills in what only the videos themselves say, from the last listing where a file hasn't changed
fn read_videos(
    clips: &mut [Clip],
    videos: &Mutex<Videos>,
    probe: impl Fn(&Path) -> std::io::Result<crate::save::Probe> + Sync,
) {
    let known = std::mem::take(&mut *videos.lock().expect("videos poisoned"));
    let mut folders = HashMap::new();
    let mut found: Vec<(&mut Clip, Option<u64>, Option<Video>)> = clips
        .iter_mut()
        .filter(|clip| clip.kind == Kind::Clip)
        .map(|clip| {
            // read before the video, so one that changes in between is opened again next time
            let key = clip.path.parent().zip(clip.path.file_name()).and_then(|(dir, name)| {
                let changed = folders.entry(dir.to_owned()).or_insert_with(|| changes(dir)).get(name)?;
                let mut hash = std::hash::DefaultHasher::new();
                (&clip.path, clip.modified, clip.bytes, changed).hash(&mut hash);
                Some(hash.finish())
            });
            (clip, key, key.and_then(|key| known.get(&key).copied()))
        })
        .collect();
    let mut unread: Vec<_> = found.iter_mut().filter(|(.., video)| video.is_none()).collect();
    // a few are read sooner than a thread starts
    let threads = unread.len().div_ceil(16).min(PROBES);
    let unread = Mutex::new(unread.iter_mut());
    let next = || unread.lock().expect("unread poisoned").next();
    let read = || {
        while let Some((clip, _, video)) = next() {
            *video = probe(&clip.path).ok().map(|info| Video {
                seconds: info.seconds,
                fps: info.fps,
                hdr: info.mastering.is_some(),
            });
        }
    };
    std::thread::scope(|scope| {
        for _ in 1..threads {
            scope.spawn(read);
        }
        read();
    });
    let mut listed = Videos::with_capacity(found.len());
    for (clip, key, video) in found {
        if let Some(video) = video {
            (clip.seconds, clip.fps, clip.hdr) = (video.seconds, video.fps, video.hdr);
            listed.extend(key.map(|key| (key, video)));
        }
    }
    *videos.lock().expect("videos poisoned") = listed;
}

/// Cleanup uses the same files, metadata and newest-first ordering as the library, but
/// doesn't need to open the videos or look up thumbnails, icons, marks or sessions.
pub fn trim_folder(folder: &Path, marks: &Marks, cap: u64, before: u64) -> Vec<PathBuf> {
    let mut clips = inventory(folder, &[], marks, false);
    newest_first(&mut clips);
    trim(&clips, marks, cap, before)
}

fn inventory(folder: &Path, sources: &[PathBuf], marks: &Marks, include_marks: bool) -> Vec<Clip> {
    let item = |entry: std::fs::DirEntry, app: String, source: Option<String>| {
        let meta = entry.metadata().ok().filter(|meta| meta.is_file())?;
        let modified = meta.modified().ok()?.duration_since(UNIX_EPOCH).ok()?.as_millis() as u64;
        let path = entry.path();
        let kind = kind(&path)?;
        let name = path.file_stem()?.to_string_lossy().into_owned();
        let (starred, at) = if include_marks && !marks.marked.is_empty() {
            let key = key(folder, &path);
            (marks.starred.contains(key.as_ref()), marks.at(&key).to_vec())
        } else {
            (marks.starred(folder, &path), Vec::new())
        };
        let bytes = meta.len();
        Some(Clip {
            path,
            kind,
            source,
            app,
            name,
            bytes,
            modified,
            seconds: 0.0,
            fps: 0.0,
            hdr: false,
            starred,
            marks: at,
            session: 0,
            thumb: None,
            icon: None,
        })
    };
    // Files at the root predate app folders and belong to the desktop.
    // Without external folders there's no need to retain directory entries
    // for duplicate detection. Build the listing directly during the walk.
    if sources.is_empty() {
        let mut clips = Vec::new();
        visit_media(folder, "desktop", |entry, app| clips.extend(item(entry, app.to_owned(), None)));
        return clips;
    }
    external_inventory(folder, sources)
        .into_iter()
        .filter_map(|(entry, app, source)| item(entry, app, source))
        .collect()
}

fn external_inventory(folder: &Path, sources: &[PathBuf]) -> Vec<(std::fs::DirEntry, String, Option<String>)> {
    let mut found: Vec<_> = scan(folder, "desktop").into_iter().map(|(entry, app)| (entry, app, None)).collect();
    let mut seen: HashSet<PathBuf> = found.iter().map(|(entry, ..)| entry.path()).collect();
    let mut copies: HashSet<(String, u64)> = found
        .iter()
        .filter_map(|(entry, ..)| {
            Some((entry.file_name().to_string_lossy().to_lowercase(), entry.metadata().ok()?.len()))
        })
        .collect();
    for source in sources {
        let name = folder_name(source);
        for (entry, app) in scan(source, &name) {
            let copy =
                (entry.file_name().to_string_lossy().to_lowercase(), entry.metadata().map_or(0, |meta| meta.len()));
            if seen.insert(entry.path()) && copies.insert(copy) {
                found.push((entry, app, Some(name.clone())));
            }
        }
    }
    found
}

fn newest_first(clips: &mut [Clip]) {
    // Stable ties matter for sessions and cleanup. Sort compact indices
    // rather than allocating a second buffer of full Clip records.
    let key = |clip: &Clip| std::cmp::Reverse(clip.modified);
    if !clips.is_sorted_by_key(key) {
        clips.sort_by_cached_key(key);
    }
}

/// Number sessions newest first. Check each app's icon once per listing,
/// so clips from different folders agree even if the cache changes.
fn assign_sessions_and_icons(clips: &mut [Clip], mut find: impl FnMut(&str) -> Option<Arc<PathBuf>>) {
    struct App {
        icon: Option<Arc<PathBuf>>,
        session: Option<(usize, u64)>,
    }
    let mut apps = HashMap::new();
    let mut next = 0;
    for clip in clips {
        let app = apps.entry(clip.app.as_str()).or_insert_with(|| App { icon: find(&clip.app), session: None });
        clip.icon = app.icon.clone();
        let session = match app.session {
            Some((session, oldest)) if oldest.saturating_sub(clip.modified) < SESSION_GAP => session,
            _ => {
                next += 1;
                next - 1
            }
        };
        app.session = Some((session, clip.modified));
        clip.session = session;
    }
}

/// Where a clip's still lives, named after what would change if the clip did.
pub fn thumb(thumbs: &Path, path: &Path, modified: u64, bytes: u64) -> PathBuf {
    let hash = thumb_hash(path, modified, bytes);
    thumbs.join(format!("{hash:016x}{THUMB_SUFFIX}"))
}

// The size is in the name so stills from a smaller long side get made again.
const THUMB_SUFFIX: &str = "-640.jpg";

fn thumb_hash(path: &Path, modified: u64, bytes: u64) -> u64 {
    let mut hash = std::hash::DefaultHasher::new();
    (path, modified, bytes).hash(&mut hash);
    hash.finish()
}

// Exactly the names thumb() generates, including padding and lowercase.
// Keep the expected hashes in the index, not a string per possible still.
fn cached_hash(name: &str) -> Option<u64> {
    let hex = name.strip_suffix(THUMB_SUFFIX)?;
    if hex.len() != 16 || !hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
        return None;
    }
    u64::from_str_radix(hex, 16).ok()
}

/// Where an app's exe icon lives, beside the stills.
pub fn icon(thumbs: &Path, app: &str) -> PathBuf {
    thumbs.with_file_name("icons").join(format!("{app}.png"))
}

/// Match stills in the directory walk already needed for pruning, rather
/// than asking the filesystem about every possible thumbnail first.
fn refresh_thumbs(thumbs: &Path, clips: &mut [Clip]) {
    let check = |clip: &mut Clip| {
        let path = thumb(thumbs, &clip.path, clip.modified, clip.bytes);
        clip.thumb = path.is_file().then_some(path);
    };
    let mut entries = match std::fs::read_dir(thumbs) {
        Ok(entries) => entries.peekable(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return,
        Err(_) => return clips.iter_mut().for_each(check),
    };
    if entries.peek().is_none() {
        return;
    }
    let mut expected = HashMap::with_capacity(clips.len());
    for (i, clip) in clips.iter_mut().enumerate() {
        let hash = thumb_hash(&clip.path, clip.modified, clip.bytes);
        if let std::collections::hash_map::Entry::Vacant(slot) = expected.entry(hash) {
            slot.insert(i);
        } else {
            // Different paths can hash to the same cache name.
            check(clip);
        }
    }
    for entry in entries {
        let Ok(entry) = entry else { return clips.iter_mut().for_each(check) };
        let name = entry.file_name();
        if let Some(&i) = name.to_str().and_then(cached_hash).and_then(|hash| expected.get(&hash)) {
            let path = entry.path();
            if entry.file_type().is_ok_and(|kind| kind.is_file()) || path.is_file() {
                clips[i].thumb = Some(path);
            }
        } else {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// Drops the art and icons of apps no clip is from any more.
pub fn prune_apps<'a>(thumbs: &Path, apps: impl IntoIterator<Item = &'a str>) {
    let kept: HashSet<String> = apps.into_iter().map(str::to_lowercase).collect();
    let gone = |name: &str| !kept.contains(&name.to_lowercase());
    for entry in std::fs::read_dir(thumbs.with_file_name("art")).into_iter().flatten().flatten() {
        if gone(&entry.file_name().to_string_lossy()) {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
    for entry in std::fs::read_dir(thumbs.with_file_name("icons")).into_iter().flatten().flatten() {
        let path = entry.path();
        if path.file_stem().is_some_and(|app| gone(&app.to_string_lossy())) {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// A new name for a clip, kept in its folder.
pub fn renamed(path: &Path, name: &str) -> Result<PathBuf, String> {
    let name = name.trim();
    if name.is_empty() || crate::focus::folder_safe(name) != name {
        return Err(format!("\"{name}\" can't be a file name"));
    }
    let to = path.with_file_name(format!("{name}.mp4"));
    if to.exists() {
        return Err(format!("{name} already exists"));
    }
    Ok(to)
}

/// Moves clips to the recycle bin in one operation, so one undo brings them all back.
pub fn recycle(paths: &[PathBuf]) -> Result<(), String> {
    use std::os::windows::ffi::OsStrExt;
    if paths.is_empty() {
        return Ok(());
    }
    // shell file operations take a list of paths, each ending in a nul and the list in another
    let from: Vec<u16> = paths.iter().flat_map(|path| path.as_os_str().encode_wide().chain([0])).chain([0]).collect();
    let mut operation = SHFILEOPSTRUCTW {
        wFunc: FO_DELETE,
        pFrom: PCWSTR(from.as_ptr()),
        fFlags: (FOF_ALLOWUNDO | FOF_NOCONFIRMATION | FOF_SILENT | FOF_NOERRORUI).0 as u16,
        ..Default::default()
    };
    match unsafe { SHFileOperationW(&mut operation) } {
        0 if !operation.fAnyOperationsAborted.as_bool() => Ok(()),
        code => {
            let what = match paths {
                [path] => path.display().to_string(),
                _ => format!("{} clips", paths.len()),
            };
            Err(format!("couldn't move {what} to the recycle bin ({code:#x})"))
        }
    }
}

/// What clip's own unfinished writes end in, so a start clears only those and never another app's
/// `.part` download beside them.
pub const PART: &str = ".clip-part";

// Keep root entries ahead of each app's, as the recovery pass expects.
// Ordinary files need no path construction or extra directory probe.
fn unfinished(folder: &Path) -> (Vec<PathBuf>, Vec<PathBuf>) {
    let entries = |dir: &Path| std::fs::read_dir(dir).into_iter().flatten().flatten();
    let (mut parts, mut originals) = (Vec::new(), Vec::new());
    let mut check = |entry: &std::fs::DirEntry| {
        let name = entry.file_name();
        let name = name.as_encoded_bytes();
        let ends =
            |suffix: &str| name[name.len().saturating_sub(suffix.len())..].eq_ignore_ascii_case(suffix.as_bytes());
        if ends(PART) {
            parts.push(entry.path());
        } else if ends(".mp4.orig") {
            originals.push(entry.path());
        }
    };
    let mut dirs = Vec::new();
    for entry in entries(folder) {
        check(&entry);
        // Keep the existing directory check for links and unknown file types.
        if !entry.file_type().is_ok_and(|kind| kind.is_file()) {
            let path = entry.path();
            if path.is_dir() {
                dirs.push(path);
            }
        }
    }
    for dir in dirs {
        for entry in entries(&dir) {
            check(&entry);
        }
    }
    (parts, originals)
}

/// Settles every replace that was waiting out its undo when clip last stopped: the trimmed clip
/// stays and its original goes to the recycle bin, or the original comes back if the trimmed one
/// never landed. A long recording cut off by a crash is rebuilt into a playable clip up to its last
/// fragment; those are returned.
pub fn settle(folder: &Path) -> Vec<PathBuf> {
    let (parts, originals) = unfinished(folder);
    let lower = |path: &Path| path.to_string_lossy().to_ascii_lowercase();
    // any other write cut off by a crash or power loss can't be played, its index is only written at the end
    let mut recovered = Vec::new();
    for part in parts {
        let out = part.with_extension("");
        if lower(&part).ends_with(&format!(".mp4{PART}")) {
            match crate::save::recover(&part) {
                Ok(()) => {
                    if matches!(out.try_exists(), Ok(false)) && std::fs::rename(&part, &out).is_ok() {
                        recovered.push(out);
                    }
                    continue;
                }
                Err(e) if e.kind() != std::io::ErrorKind::InvalidData => continue,
                Err(_) => {}
            }
        }
        let _ = std::fs::remove_file(part);
    }
    let (kept, lost): (Vec<PathBuf>, Vec<PathBuf>) =
        originals.into_iter().partition(|path| path.with_extension("").exists());
    for path in lost {
        let _ = std::fs::rename(&path, path.with_extension(""));
    }
    let _ = recycle(&kept);
    recovered
}

/// Deletes the oldest unstarred clips clip wrote, never the newest, until they take at most `cap`
/// bytes and none is older than `before`, in ms since 1970. Images, clips clip didn't write and
/// clips in other apps' folders are never touched. Returns the paths deleted.
pub fn trim(clips: &[Clip], marks: &Marks, cap: u64, before: u64) -> Vec<PathBuf> {
    let ours: Vec<&Clip> = (clips.iter())
        .filter(|clip| clip.kind == Kind::Clip && clip.source.is_none() && marks.ours(&clip.path))
        .collect();
    let mut total: u64 = ours.iter().map(|clip| clip.bytes).sum();
    let mut deleted = Vec::new();
    for clip in ours.into_iter().skip(1).rev().filter(|clip| !clip.starred) {
        if total <= cap && clip.modified >= before {
            break;
        }
        if std::fs::remove_file(&clip.path).is_ok() {
            total -= clip.bytes;
            deleted.push(clip.path.clone());
        }
    }
    deleted
}

/// Where files made from a clip go: beside it when it's in the clips folder, or in the clips folder
/// under its app when it's in another app's folder.
pub fn home(folder: &Path, path: &Path) -> PathBuf {
    let dir = path.parent().unwrap_or(folder);
    if dir == folder || dir.parent() == Some(folder) {
        dir.to_path_buf()
    } else {
        folder.join(folder_name(dir))
    }
}

/// Copies the clips and images of another app's folder into the clips folder under the same app
/// names, leaving the originals and skipping any already there. Returns how many were copied.
pub fn import(source: &Path, folder: &Path, progress: impl Fn(usize, usize)) -> Result<usize, String> {
    let found = scan(source, &folder_name(source));
    // windows paths match in any case, which Path::starts_with doesn't
    let low = |dir: &Path| dir.to_string_lossy().to_lowercase();
    let own = format!("{}\\", low(folder).trim_end_matches(['\\', '/']));
    let mut copied = 0;
    for (i, (entry, app)) in found.iter().enumerate() {
        progress(i, found.len());
        let dir = folder.join(crate::focus::folder_safe(app));
        let to = dir.join(entry.file_name());
        // a folder holding the clips folder, like Videos, would hand clip its own files back
        if to.exists() || low(&entry.path()).starts_with(&own) || !entry.file_type().is_ok_and(|kind| kind.is_file()) {
            continue;
        }
        let mut part = to.clone().into_os_string();
        part.push(PART);
        // a copy cut off half way is left as a part, which the next start clears
        std::fs::create_dir_all(&dir)
            .and_then(|()| std::fs::copy(entry.path(), &part))
            .and_then(|_| std::fs::rename(&part, &to))
            .map_err(|e| {
                let _ = std::fs::remove_file(&part);
                format!("couldn't copy {}: {e}", entry.path().display())
            })?;
        copied += 1;
    }
    progress(found.len(), found.len());
    Ok(copied)
}

#[cfg(test)]
mod tests {
    use super::*;

    const MIN: u64 = 60 * 1000;

    #[test]
    fn unfinished_matches_only_recovery_suffixes_at_the_first_two_levels() {
        let root = std::env::temp_dir().join(format!("clip-unfinished-{}", std::process::id()));
        std::fs::create_dir(&root).unwrap();
        std::fs::create_dir_all(root.join("Game/deeper")).unwrap();
        let files = [
            "root.PNG.CLIP-PART",
            "Game/é.Mp4.clip-part",
            "root.MP4.OrIg",
            "Game/c.mp4.orig",
            "Game/deeper/too-deep.mp4.orig",
            "a.mp4.part",
            "b.mp4.orig.bak",
            "b.png.orig",
            "a.clip-part2",
            "x",
        ];
        for file in files {
            std::fs::write(root.join(file), b"fixture").unwrap();
        }
        let (parts, originals) = unfinished(&root);
        assert_eq!(parts, [root.join(files[0]), root.join(files[1])]);
        assert_eq!(originals, [root.join(files[2]), root.join(files[3])]);
        assert!(files.iter().all(|f| root.join(f).is_file()));
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_start_clears_clip_s_own_unfinished_writes_and_brings_back_a_lost_original() {
        let dir = std::env::temp_dir().join(format!("clip-settle-{}", std::process::id()));
        let game = dir.join("Fortnite");
        std::fs::create_dir_all(&game).unwrap();
        let file = |path: PathBuf| {
            std::fs::write(&path, "x").unwrap();
            path
        };
        let (ours, deeper) = (file(dir.join(format!("a.mp4{PART}"))), file(game.join(format!("b.png{PART}"))));
        let download = file(dir.join("movie.mp4.part"));
        let original = file(game.join("c.mp4.orig"));
        assert!(settle(&dir).is_empty(), "a cut off plain write isn't rebuilt");
        assert!(!ours.exists() && !deeper.exists());
        assert!(download.exists(), "another app's download stays");
        assert!(!original.exists() && game.join("c.mp4").exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn settle_retries_a_recording_after_a_conflict_or_a_locked_file() {
        use std::os::windows::fs::OpenOptionsExt;
        use windows::Win32::Storage::FileSystem::{FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE};

        let dir = std::env::temp_dir().join(format!("clip-retry-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let part = dir.join(format!("a.mp4{PART}"));
        let out = dir.join("a.mp4");
        let data = b"\0\0\0\x08moov";
        std::fs::write(&part, data).unwrap();
        std::fs::write(&out, "original").unwrap();
        assert!(settle(&dir).is_empty());
        assert_eq!(std::fs::read_to_string(&out).unwrap(), "original");
        std::fs::remove_file(&out).unwrap();
        for share in [FILE_SHARE_DELETE, FILE_SHARE_READ | FILE_SHARE_WRITE] {
            let lock = std::fs::OpenOptions::new().read(true).share_mode(share.0).open(&part).unwrap();
            assert!(settle(&dir).is_empty());
            drop(lock);
            assert_eq!(std::fs::read(&part).unwrap(), data);
        }
        assert_eq!(settle(&dir), std::slice::from_ref(&out));
        assert_eq!(std::fs::read(out).unwrap(), data);
        std::fs::remove_dir_all(dir).unwrap();
    }

    fn sessions(input: &[(&str, u64)]) -> Vec<usize> {
        let mut clips: Vec<_> = input
            .iter()
            .map(|&(app, modified)| Clip {
                app: app.into(),
                modified,
                session: usize::MAX,
                ..clip("session", 1, false)
            })
            .collect();
        assign_sessions_and_icons(&mut clips, |_| None);
        clips.into_iter().map(|clip| clip.session).collect()
    }

    #[test]
    fn sessions_split_on_a_long_gap_and_per_app() {
        let clips = [
            ("Fortnite", 200 * MIN),
            ("Discord", 195 * MIN),
            ("Fortnite", 190 * MIN),
            ("Discord", 170 * MIN),
            // 31 minutes before the fortnite clip above
            ("Fortnite", 159 * MIN),
        ];
        assert_eq!(sessions(&clips), [0, 1, 0, 1, 2]);
    }

    #[test]
    fn a_session_chains_through_short_gaps() {
        let clips = [("a", 100 * MIN), ("a", 75 * MIN), ("a", 50 * MIN), ("a", 25 * MIN), ("a", 0)];
        assert_eq!(sessions(&clips), [0; 5]);
    }

    #[test]
    fn marks_follow_a_rename_and_go_with_a_delete() {
        let folder = Path::new(r"C:\clips");
        let (from, to) = (folder.join(r"a\one.mp4"), folder.join(r"a\two.mp4"));
        let mut marks = Marks::default();
        marks.mark(folder, &from, vec![12.5]);
        marks.star(folder, &from, true);
        marks.moved(folder, &from, &to);
        assert!(marks.marks(folder, &from).is_empty());
        assert_eq!(marks.marks(folder, &to), [12.5]);
        marks.forget(folder, &to);
        assert!(marks.marks(folder, &to).is_empty() && !marks.starred(folder, &to));
    }

    #[test]
    fn renaming_refuses_what_windows_would() {
        let path = Path::new(r"C:\clips\Fortnite\2026-11-06 14-02-11.mp4");
        assert!(renamed(path, "clutch 1v4").is_ok_and(|to| to.ends_with(r"Fortnite\clutch 1v4.mp4")));
        for bad in ["", "  ", "a/b", r"..\up", "what?", "CON", "trailing."] {
            assert!(renamed(path, bad).is_err(), "{bad:?} was allowed");
        }
    }

    fn clip(name: &str, bytes: u64, starred: bool) -> Clip {
        Clip {
            path: std::env::temp_dir().join(format!("clip-trim-{}-{name}.mp4", std::process::id())),
            kind: Kind::Clip,
            source: None,
            app: "a".into(),
            name: name.into(),
            bytes,
            modified: 0,
            seconds: 0.0,
            fps: 0.0,
            hdr: false,
            starred,
            marks: Vec::new(),
            session: 0,
            thumb: None,
            icon: None,
        }
    }

    fn ours(clips: &[Clip]) -> Marks {
        let mut marks = Marks::default();
        clips.iter().for_each(|clip| marks.wrote(&clip.path));
        marks
    }

    #[test]
    fn newest_first_preserves_directory_order_for_tied_times() {
        let mut clips = [("a", 1), ("b", u64::MAX), ("c", 1), ("d", u64::MAX), ("e", 0)]
            .map(|(name, modified)| Clip { modified, ..clip(name, 0, false) });
        // Both the sorting path and an already sorted listing keep the same newest file.
        for _ in 0..2 {
            newest_first(&mut clips);
            assert_eq!(clips.each_ref().map(|c| c.name.as_str()), ["b", "d", "a", "c", "e"]);
        }
    }

    #[test]
    fn video_probes_allow_edits_without_mixing_two_mark_snapshots() {
        let folder = std::env::temp_dir().join(format!("clip-snapshot-{}", std::process::id()));
        std::fs::create_dir(&folder).unwrap();
        let paths = [folder.join("a.mp4"), folder.join("b.mp4")];
        for path in &paths {
            std::fs::write(path, b"clip").unwrap();
        }
        let marks = Mutex::new(Marks::default());
        let thumbs = folder.join("thumbs");
        let shown = list_with(&folder, &[], &marks, &thumbs, &Mutex::default(), |_| {
            let mut edit = marks.try_lock().expect("probe blocked a mark edit");
            for path in &paths {
                edit.star(&folder, path, true);
                edit.mark(&folder, path, vec![1.0]);
            }
            Ok(crate::save::Probe { seconds: 2.0, fps: 60.0, tracks: Vec::new(), mastering: None })
        });
        assert_eq!(shown.len(), 2);
        assert!(shown.iter().all(|c| !c.starred && c.marks.is_empty() && c.seconds == 2.0 && c.fps == 60.0));
        let next = list_and_prune(&folder, &[], &marks, &thumbs, &Mutex::default());
        assert_eq!(next.len(), 2);
        assert!(next.iter().all(|c| c.starred && c.marks == [1.0] && c.seconds == 0.0));
        std::fs::remove_dir_all(&folder).unwrap();
    }

    #[test]
    fn listing_again_opens_only_videos_that_changed() {
        let folder = std::env::temp_dir().join(format!("clip-videos-{}", std::process::id()));
        let game = folder.join("Game");
        std::fs::create_dir_all(&game).unwrap();
        let (kept, edited, broken) = (game.join("kept.mp4"), folder.join("edited.MP4"), game.join("broken.mp4"));
        for path in [&kept, &edited, &game.join("shot.png")] {
            std::fs::write(path, b"1").unwrap();
        }
        std::fs::write(&broken, b"x").unwrap();
        let (videos, thumbs) = (Mutex::default(), folder.join("thumbs"));
        // the videos opened, and the length each listed one has
        let list = || {
            let opened = Mutex::new(Vec::new());
            let clips = list_with(&folder, &[], &Mutex::default(), &thumbs, &videos, |path| {
                opened.lock().unwrap().push(path.to_owned());
                let seconds = std::fs::read_to_string(path)?.parse().map_err(std::io::Error::other)?;
                Ok(crate::save::Probe { seconds, fps: 60.0, tracks: Vec::new(), mastering: None })
            });
            let mut opened = opened.into_inner().unwrap();
            opened.sort();
            let length = |path: &Path| clips.iter().find(|clip| clip.path == path).map(|clip| clip.seconds);
            (opened, [length(&kept), length(&edited), length(&broken)])
        };
        assert_eq!(list(), (vec![broken.clone(), kept.clone(), edited.clone()], [Some(1.0), Some(1.0), Some(0.0)]));
        // one that couldn't be read is tried again
        assert_eq!(list(), (vec![broken.clone()], [Some(1.0), Some(1.0), Some(0.0)]));
        std::fs::remove_file(&broken).unwrap();

        // the same name, size and modified time with something else inside, written in place and moved over
        let modified = std::fs::metadata(&edited).and_then(|meta| meta.modified()).unwrap();
        for (path, text, length) in [(&edited, "2", 2.0), (&game.join("new.mp4.part"), "3", 3.0)] {
            // past the clock tick files get their times from
            std::thread::sleep(std::time::Duration::from_millis(50));
            let mut file = std::fs::File::options().write(true).create(true).truncate(false).open(path).unwrap();
            std::io::Write::write_all(&mut file, text.as_bytes()).unwrap();
            file.set_modified(modified).unwrap();
            drop(file);
            if path != &edited {
                std::fs::rename(path, &edited).unwrap();
            }
            assert_eq!(list(), (vec![edited.clone()], [Some(1.0), Some(length), None]));
            assert_eq!(list().0, Vec::<PathBuf>::new());
        }

        std::fs::remove_file(&edited).unwrap();
        assert_eq!(list(), (Vec::new(), [Some(1.0), None, None]));
        assert_eq!(videos.lock().unwrap().len(), 1, "a deleted video isn't kept");
        std::fs::remove_dir_all(&folder).unwrap();
    }

    #[test]
    fn a_long_first_listing_opens_several_videos_at_once_and_a_short_one_doesn_t() {
        let folder = std::env::temp_dir().join(format!("clip-probes-{}", std::process::id()));
        std::fs::create_dir(&folder).unwrap();
        let mut made = 0;
        let mut list = |count: usize| {
            for i in made..count {
                std::fs::write(folder.join(format!("{i}.mp4")), i.to_string()).unwrap();
            }
            made = count;
            let threads = Mutex::new(HashSet::new());
            let videos = Mutex::default();
            let clips = list_with(&folder, &[], &Mutex::default(), &folder.join("thumbs"), &videos, |path| {
                threads.lock().unwrap().insert(std::thread::current().id());
                // long enough for every thread to get one
                std::thread::sleep(std::time::Duration::from_millis(5));
                let seconds: f64 = std::fs::read_to_string(path)?.parse().map_err(std::io::Error::other)?;
                if seconds == 7.0 {
                    return Err(std::io::ErrorKind::InvalidData.into());
                }
                Ok(crate::save::Probe { seconds, fps: 60.0, tracks: Vec::new(), mastering: None })
            });
            assert_eq!(clips.len(), count);
            for clip in &clips {
                let i: f64 = clip.name.parse().unwrap();
                let read = if i == 7.0 { (0.0, 0.0) } else { (i, 60.0) };
                assert_eq!((clip.seconds, clip.fps), read);
            }
            assert_eq!(videos.lock().unwrap().len(), count - 1, "one that can't be read isn't kept");
            threads.into_inner().unwrap()
        };
        assert_eq!(list(16), HashSet::from([std::thread::current().id()]));
        let threads = list(300);
        assert!((2..=PROBES).contains(&threads.len()), "{} threads", threads.len());
        std::fs::remove_dir_all(&folder).unwrap();
    }

    #[test]
    fn only_exact_thumbnail_names_match_the_cache() {
        assert_eq!(cached_hash("000000000000000a-640.jpg"), Some(10));
        assert_eq!(cached_hash("ffffffffffffffff-640.jpg"), Some(u64::MAX));
        for other in [
            "a-640.jpg",
            "000000000000000A-640.jpg",
            "+00000000000000a-640.jpg",
            "000000000000000a-320.jpg",
            "000000000000000a-640.JPG",
        ] {
            assert_eq!(cached_hash(other), None);
        }
    }

    #[test]
    fn the_cache_walk_keeps_current_stills_and_forgets_changed_or_deleted_images() {
        let root = std::env::temp_dir().join(format!("clip-stills-{}", std::process::id()));
        std::fs::create_dir(&root).unwrap();
        let folder = root.join("library");
        let thumbs = root.join("thumbs");
        std::fs::create_dir(&folder).unwrap();
        let shot = folder.join("frame.png");
        std::fs::write(&shot, b"old").unwrap();
        let read = || list_and_prune(&folder, &[], &Mutex::default(), &thumbs, &Mutex::default());
        let old = read().pop().unwrap();
        assert!(old.thumb.is_none());
        std::fs::create_dir(&thumbs).unwrap();
        assert!(read()[0].thumb.is_none());
        let cached = thumb(&thumbs, &old.path, old.modified, old.bytes);
        let stale = thumbs.join("old-320.jpg");
        std::fs::write(&cached, b"current").unwrap();
        std::fs::write(&stale, b"orphan").unwrap();
        assert_eq!(read()[0].thumb.as_ref(), Some(&cached));
        assert!(!stale.exists());
        let mut same_name = [old, read().pop().unwrap()];
        same_name[1].thumb = None;
        refresh_thumbs(&thumbs, &mut same_name);
        assert!(same_name.iter().all(|clip| clip.thumb.as_ref() == Some(&cached)));
        std::fs::write(&shot, b"different length").unwrap();
        let new = read().pop().unwrap();
        assert!(new.thumb.is_none() && !cached.exists());
        let current = thumb(&thumbs, &new.path, new.modified, new.bytes);
        std::fs::create_dir(&current).unwrap();
        assert!(read()[0].thumb.is_none());
        std::fs::remove_dir(&current).unwrap();
        std::fs::write(&current, b"new").unwrap();
        assert_eq!(read()[0].thumb.as_ref(), Some(&current));
        std::fs::remove_file(shot).unwrap();
        assert!(read().is_empty() && !current.exists());
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn icons_follow_each_refresh_across_app_folders() {
        let root = std::env::temp_dir().join(format!("clip-icons-{}", std::process::id()));
        std::fs::create_dir(&root).unwrap();
        let folder = root.join("library");
        let external = root.join("external");
        let thumbs = root.join("thumbs");
        let icon = icon(&thumbs, "Game");
        std::fs::create_dir(root.join("icons")).unwrap();
        for (index, dir) in [&folder, &external].into_iter().enumerate() {
            for app in ["Game", "Other"] {
                std::fs::create_dir_all(dir.join(app)).unwrap();
                for n in 0..2 {
                    std::fs::write(dir.join(app).join(format!("{app}-{index}-{n}.png")), b"image").unwrap();
                }
            }
        }

        let check = |present| {
            let shown =
                list_and_prune(&folder, std::slice::from_ref(&external), &Mutex::default(), &thumbs, &Mutex::default());
            assert_eq!(shown.len(), 8);
            let shared = shown.iter().find_map(|clip| clip.icon.as_ref());
            for item in &shown {
                let expected = (present && item.app == "Game").then_some(&icon);
                assert_eq!(item.icon.as_deref(), expected);
                if let Some(path) = &item.icon {
                    assert!(Arc::ptr_eq(path, shared.unwrap()));
                }
                assert_eq!(serde_json::to_value(item).unwrap()["icon"], serde_json::json!(expected));
            }
        };
        check(false);
        std::fs::write(&icon, b"icon").unwrap();
        check(true);
        std::fs::remove_file(icon.as_path()).unwrap();
        check(false);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn seeding_and_listing_agree_on_flat_and_nested_media_among_sidecars() {
        let root = std::env::temp_dir().join(format!("clip-media-{}", std::process::id()));
        std::fs::create_dir_all(root.join("Game/deeper")).unwrap();
        for path in
            ["flat.GIF", "Game/movie.Mp4", "Game/still.pNg", "meta.json", "Game/live.mp4.part", "Game/deeper/skip.mp4"]
        {
            std::fs::write(root.join(path), b"fixture").unwrap();
        }
        let mut marks = Marks::default();
        marks.seed(&root);
        let mut paths: Vec<_> = scan(&root, "desktop")
            .into_iter()
            .map(|(entry, app)| {
                assert!(marks.ours(&entry.path()));
                (entry.file_name(), app)
            })
            .collect();
        paths.sort();
        assert_eq!(
            paths,
            [
                ("flat.GIF".into(), "desktop".into()),
                ("movie.Mp4".into(), "Game".into()),
                ("still.pNg".into(), "Game".into()),
            ]
        );
        assert_eq!(marks.written.len(), 3);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn cleanup_inventory_keeps_the_library_order_and_protections() {
        let folder = std::env::temp_dir().join(format!("clip-inventory-{}", std::process::id()));
        std::fs::create_dir(&folder).unwrap();
        let game = folder.join("Game");
        let thumbs = folder.join("thumbs");
        std::fs::create_dir(&game).unwrap();
        let starred = game.join("first.MP4");
        let other = folder.join("other.mp4");
        let mut marks = Marks::default();
        for path in [&starred, &other, &game.join("next.mp4"), &game.join("shot.png")] {
            std::fs::write(path, b"clip").unwrap();
            if path != &other {
                marks.wrote(path);
            }
        }
        std::fs::File::options().write(true).open(&starred).unwrap().set_modified(UNIX_EPOCH).unwrap();
        marks.star(&folder, &starred, true);
        marks.mark(&folder, &starred, vec![1.0]);
        std::fs::write(game.join(format!("live.mp4{PART}")), b"open").unwrap();

        let locked = Mutex::new(marks);
        let shown = list_and_prune(&folder, &[], &locked, &thumbs, &Mutex::default());
        let marks = locked.into_inner().unwrap();
        let mut cleanup = inventory(&folder, &[], &marks, false);
        newest_first(&mut cleanup);
        let keys = |clips: &[Clip]| {
            clips.iter().map(|c| (c.path.clone(), c.bytes, c.modified, c.kind, c.starred)).collect::<Vec<_>>()
        };
        assert_eq!(cleanup.len(), 4);
        assert_eq!(keys(&cleanup), keys(&shown));
        assert!(shown.iter().any(|c| c.starred && c.marks == [1.0]));
        assert!(cleanup.iter().all(|c| c.marks.is_empty()));
        assert!(trim_folder(&folder, &marks, 0, u64::MAX).is_empty());
        assert!(cleanup.iter().all(|c| c.path.is_file()));
        std::fs::remove_dir_all(&folder).unwrap();
    }

    #[test]
    fn trimming_spares_stars_and_the_newest() {
        let clips =
            [clip("newest", 50, false), clip("starred", 50, true), clip("mid", 50, false), clip("old", 50, false)];
        for clip in &clips {
            std::fs::write(&clip.path, b"x").unwrap();
        }
        let deleted = trim(&clips, &ours(&clips), 120, 0);
        assert_eq!(deleted, [clips[3].path.clone(), clips[2].path.clone()]);
        assert!(clips[0].path.exists() && clips[1].path.exists());
        let kept = trim(&clips[..2], &ours(&clips), u64::MAX, u64::MAX);
        assert!(kept.is_empty(), "the newest and the starred stay at any age");
        let _ = std::fs::remove_file(&clips[0].path);
        let _ = std::fs::remove_file(&clips[1].path);
    }

    #[test]
    fn trimming_by_age_keeps_the_newer_clips() {
        let mut clips = [clip("age-new", 1, false), clip("age-mid", 1, false), clip("age-old", 1, false)];
        for (clip, at) in clips.iter_mut().zip([300, 200, 100]) {
            clip.modified = at;
            std::fs::write(&clip.path, b"x").unwrap();
        }
        assert_eq!(trim(&clips, &ours(&clips), u64::MAX, 150), [clips[2].path.clone()]);
        clips.iter().for_each(|clip| drop(std::fs::remove_file(&clip.path)));
    }

    #[test]
    fn trimming_leaves_images_and_other_apps_folders_alone() {
        let mut clips = [clip("kept-new", 1, false), clip("kept-shot", 1, false), clip("kept-medal", 1, false)];
        clips[1].kind = Kind::Image;
        clips[2].source = Some("Medal".into());
        for clip in &clips {
            std::fs::write(&clip.path, b"x").unwrap();
        }
        assert!(trim(&clips, &ours(&clips), 0, u64::MAX).is_empty());
        assert!(clips.iter().all(|clip| clip.path.exists()));
        clips.iter().for_each(|clip| drop(std::fs::remove_file(&clip.path)));
    }

    #[test]
    fn trimming_deletes_only_what_clip_wrote() {
        let clips = [clip("trim-ours-new", 1, false), clip("trim-obs", 1, false), clip("trim-ours-old", 1, false)];
        for clip in &clips {
            std::fs::write(&clip.path, b"x").unwrap();
        }
        let mut marks = Marks::default();
        marks.wrote(&clips[0].path);
        // a path cased differently is the same file to windows
        marks.wrote(&PathBuf::from(clips[2].path.to_string_lossy().to_uppercase()));
        assert_eq!(trim(&clips, &marks, 0, u64::MAX), [clips[2].path.clone()]);
        assert!(clips[1].path.exists(), "a file clip didn't write stays at any size or age");
        clips.iter().for_each(|clip| drop(std::fs::remove_file(&clip.path)));
    }

    #[test]
    fn written_files_follow_a_rename_and_seed_once() {
        let root = std::env::temp_dir().join(format!("clip-seed-{}", std::process::id()));
        std::fs::create_dir_all(root.join("Fortnite")).unwrap();
        std::fs::write(root.join(r"Fortnite\old.mp4"), b"1").unwrap();
        let mut marks = Marks::default();
        marks.seed(&root);
        assert!(marks.ours(&root.join(r"Fortnite\old.mp4")));
        std::fs::write(root.join(r"Fortnite\later.mp4"), b"1").unwrap();
        marks.seed(&root);
        assert!(!marks.ours(&root.join(r"Fortnite\later.mp4")), "seeding happens once");
        let (old, new) = (root.join(r"Fortnite\old.mp4"), root.join(r"Fortnite\renamed.mp4"));
        marks.moved(&root, &old, &new);
        assert!(marks.ours(&new) && !marks.ours(&old));
        marks.forget(&root, &new);
        assert!(!marks.ours(&new));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_broken_file_is_kept_aside_and_a_write_replaces_whole() {
        let root = std::env::temp_dir().join(format!("clip-json-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let file = root.join("library.json");
        assert_eq!(read_json::<Marks>(&file).map(|m| m.is_none()), Ok(true), "no file yet is no error");
        std::fs::write(&file, b"{\"starred\": [").unwrap();
        let (mut marks, problem) = Marks::load(&file);
        assert!(problem.is_some_and(|e| e.contains("library.json.bad")));
        assert!(marks.seeded, "a library that couldn't be read isn't seeded over");
        assert_eq!(std::fs::read(root.join("library.json.bad")).unwrap(), b"{\"starred\": [");
        marks.store(&file).unwrap();
        assert!(Marks::load(&file).1.is_none() && !root.join("library.json.new").exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn existing_library_paths_and_mark_arrays_round_trip_without_format_changes() {
        let json = r#"{
            "starred": ["Game/first.mp4"],
            "marked": {"Game/first.mp4": [0.25, 30.0], "second.mp4": [8.0]},
            "written": ["clips\\game\\first.mp4"],
            "seeded": true
        }"#;
        let mut marks: Marks = serde_json::from_str(json).unwrap();
        let folder = Path::new("clips");
        let path = folder.join("Game/first.mp4");
        assert!(marks.ours(&path) && marks.starred(folder, &path));
        assert_eq!(marks.marks(folder, &path), [0.25, 30.0]);
        assert_eq!(serde_json::to_value(&marks).unwrap(), serde_json::from_str::<serde_json::Value>(json).unwrap());
        marks.mark(folder, &path, vec![1.0]);
        assert_eq!(marks.marks(folder, &path), [1.0]);
        marks.mark(folder, &path, Vec::new());
        assert!(marks.marks(folder, &path).is_empty());
    }

    #[test]
    fn unchanged_startup_skips_the_write_but_failed_edits_retry() {
        let root = std::env::temp_dir().join(format!("clip-snap-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let file = root.join("library.json");
        // Old profiles may be valid but not seeded yet.
        write_json(&file, "{}").unwrap();
        let (mut marks, _) = Marks::load(&file);
        marks.seed(&root);
        marks.store(&file).unwrap();
        assert!(Marks::load(&file).0.seeded);
        // An existing directory in place of the temporary file fails any write attempt.
        let part = sibling(&file, ".new");
        std::fs::create_dir(&part).unwrap();
        let (mut marks, _) = Marks::load(&file);
        marks.seed(&root);
        marks.store(&file).unwrap();
        let old = root.join("first.mp4");
        let new = root.join("last.mp4");
        marks.wrote(&old);
        assert!(marks.store(&file).is_err());
        assert!(!Marks::load(&file).0.ours(&old));
        std::fs::remove_dir(&part).unwrap();
        marks.store(&file).unwrap();
        assert!(Marks::load(&file).0.ours(&old));
        marks.star(&root, &old, true);
        marks.store(&file).unwrap();
        assert!(Marks::load(&file).0.starred(&root, &old));
        marks.mark(&root, &old, vec![1.5]);
        marks.store(&file).unwrap();
        assert_eq!(Marks::load(&file).0.marks(&root, &old), [1.5]);
        marks.moved(&root, &old, &new);
        marks.store(&file).unwrap();
        assert!(Marks::load(&file).0.ours(&new));
        marks.forget(&root, &new);
        marks.store(&file).unwrap();
        assert!(!Marks::load(&file).0.ours(&new));
        std::fs::remove_file(&file).unwrap();
        marks.store(&file).unwrap();
        assert!(file.is_file());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_large_snapshot_matches_pretty_json_and_keeps_the_old_file_on_a_late_error() {
        use std::io::Write;
        let root = std::env::temp_dir().join(format!("clip-stream-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let file = root.join("library.json");
        let mut marks = Marks::default();
        for i in 0..2000 {
            let path = root.join(format!("Racing Game/Žaidimas {i}.mp4"));
            marks.wrote(&path);
            marks.mark(&root, &path, vec![0.25, 30.0]);
        }
        let expected = serde_json::to_vec_pretty(&marks).unwrap();
        marks.store(&file).unwrap();
        assert_eq!(std::fs::read(&file).unwrap(), expected);
        let write = replace_json(&file, |out| {
            out.write_all(b"partial")?;
            Err(std::io::Error::other("late error"))
        });
        assert!(write.is_err());
        assert!(!sibling(&file, ".new").exists());
        assert_eq!(std::fs::read(&file).unwrap(), expected);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn art_and_icons_go_with_the_last_clip_of_their_app() {
        let root = std::env::temp_dir().join(format!("clip-prune-{}", std::process::id()));
        for dir in ["art/Fortnite", "art/Old Game", "icons"] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
        }
        for file in ["art/Fortnite/cover.jpg", "icons/Fortnite.png", "icons/Old Game.png"] {
            std::fs::write(root.join(file), b"1").unwrap();
        }
        prune_apps(&root.join("thumbs"), ["fortnite"]);
        assert!(root.join("art/Fortnite/cover.jpg").exists() && root.join("icons/Fortnite.png").exists());
        assert!(!root.join("art/Old Game").exists() && !root.join("icons/Old Game.png").exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn other_apps_clips_list_once_and_copy_in() {
        let root = std::env::temp_dir().join(format!("clip-sources-{}", std::process::id()));
        let (folder, medal) = (root.join("clips"), root.join("Medal"));
        let write = |path: PathBuf, bytes: &[u8]| {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, bytes).unwrap();
        };
        write(folder.join(r"Fortnite\ours.mp4"), b"1");
        write(medal.join(r"Fortnite\theirs.mp4"), b"22");
        write(medal.join(r"Fortnite\ours.mp4"), b"1");
        write(medal.join("loose.png"), b"333");
        write(medal.join("notes.txt"), b"4");
        let thumbs = root.join("thumbs");
        let listed = |sources: &[PathBuf]| {
            let mut names: Vec<_> = list_and_prune(&folder, sources, &Mutex::default(), &thumbs, &Mutex::default())
                .into_iter()
                .map(|clip| (clip.name, clip.app, clip.source, clip.kind))
                .collect();
            names.sort_by(|a, b| a.0.cmp(&b.0));
            names
        };
        let medal_name = Some("Medal".to_string());
        assert_eq!(
            listed(std::slice::from_ref(&medal)),
            [
                ("loose".into(), "Medal".into(), medal_name.clone(), Kind::Image),
                ("ours".into(), "Fortnite".into(), None, Kind::Clip),
                ("theirs".into(), "Fortnite".into(), medal_name, Kind::Clip),
            ]
        );
        assert_eq!(listed(&[folder.clone(), medal.clone(), medal.clone()]).len(), 3, "overlapping folders list once");
        assert_eq!(home(&folder, &medal.join(r"Fortnite\theirs.mp4")), folder.join("Fortnite"));
        assert_eq!(home(&folder, &medal.join("loose.png")), folder.join("Medal"));
        assert_eq!(home(&folder, &folder.join(r"Fortnite\ours.mp4")), folder.join("Fortnite"));

        assert_eq!(import(&medal, &folder, |_, _| {}), Ok(2));
        assert_eq!(std::fs::read(folder.join(r"Fortnite\ours.mp4")).unwrap(), b"1", "a clip already there stays");
        assert!(folder.join(r"Fortnite\theirs.mp4").is_file() && folder.join(r"Medal\loose.png").is_file());
        assert!(medal.join(r"Fortnite\theirs.mp4").is_file(), "the originals stay");
        assert!(
            listed(std::slice::from_ref(&medal)).iter().all(|(.., source, _)| source.is_none()),
            "copies show once"
        );
        assert_eq!(import(&medal, &folder, |_, _| {}), Ok(0));
        write(folder.join("desktop.mp4"), b"55555");
        assert_eq!(
            import(&root, &folder, |_, _| {}),
            Ok(0),
            "a folder around the clips folder copies none of its files"
        );
        assert!(!folder.join("clips").exists());
        let shouted = PathBuf::from(folder.to_string_lossy().to_uppercase());
        assert_eq!(import(&root, &shouted, |_, _| {}), Ok(0), "the clips folder is found in any case");
        let _ = std::fs::remove_dir_all(&root);
    }
}
