//! Editor audio. Keep the decoded samples in the playback cache, not also in memory.
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use windows::Win32::Media::MediaFoundation::IMFSourceReader;
use windows::Win32::System::Com::{CoInitializeEx, COINIT_MULTITHREADED};

use crate::audio::{BLOCK, CHANNELS, RATE};
use crate::ring::SECOND;

#[derive(serde::Serialize)]
pub struct Track {
    name: String,
    path: PathBuf,
    peaks: Vec<f32>,
}

const PEAKS: usize = 800;
const MAX_PAGE: usize = 1024 * BLOCK;
const BATCH: usize = 64 * MAX_PAGE;
const DECODERS: usize = 4;

/// whose tracks are in the cache. commands don't run in order and a window can go while its commands wait,
/// so a page takes a turn before it asks for tracks, and only the latest turn counts
#[derive(Default)]
pub struct Editing {
    turns: AtomicU64,
    /// the last turn to open or be left, and while it's open whether it still wants its tracks
    last: Mutex<(u64, Option<Arc<AtomicBool>>)>,
}

impl Editing {
    /// a number above every one before it, from any window
    pub fn turn(&self) -> u64 {
        self.turns.fetch_add(1, Ordering::Relaxed) + 1
    }

    /// empties `audio` for the tracks of `turn` and stops the decode before it, unless that turn is over
    pub fn open(&self, turn: u64, audio: &Path) -> io::Result<Arc<AtomicBool>> {
        let wanted = Arc::new(AtomicBool::new(true));
        let mut last = self.last.lock().expect("editing poisoned");
        if turn <= last.0 {
            return Err(io::Error::other("the clip was left"));
        }
        if let (_, Some(before)) = std::mem::replace(&mut *last, (turn, Some(wanted.clone()))) {
            before.store(false, Ordering::Relaxed);
        }
        let _ = std::fs::remove_dir_all(audio);
        std::fs::create_dir_all(audio)?;
        Ok(wanted)
    }

    /// stops decoding for `turn`, or for every turn taken so far, and deletes its tracks. a page left for
    /// another clip can say so after that clip's page opened, whose tracks stay
    pub fn leave(&self, turn: Option<u64>, audio: &Path) {
        let mut last = self.last.lock().expect("editing poisoned");
        let turn = turn.unwrap_or_else(|| self.turns.load(Ordering::Relaxed));
        if turn < last.0 {
            return;
        }
        if let (_, Some(wanted)) = std::mem::replace(&mut *last, (turn, None)) {
            wanted.store(false, Ordering::Relaxed);
            let _ = std::fs::remove_dir_all(audio);
        }
    }
}

/// decodes `path`'s tracks to a wav each in `audio`, up to [`DECODERS`] at once, failing at the next packet
/// once `wanted` says no, and a failure leaves none of the wavs behind
pub fn tracks(path: &Path, audio: &Path, wanted: impl Fn() -> bool + Sync) -> Result<Vec<Track>, String> {
    // Switching clips can start another decode before the previous one finishes.
    // Never let an old writer overwrite a new track or clean up its file.
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let id = NEXT.fetch_add(1, Ordering::Relaxed);
    let reader = super::open(path).map_err(super::unreadable)?;
    let streams = super::named_streams(&reader, path)?;
    let next = AtomicUsize::new(0);
    let made = Mutex::new(Vec::new());
    let broken = OnceLock::new();
    let decode = |reader: &IMFSourceReader| {
        while broken.get().is_none() {
            let i = next.fetch_add(1, Ordering::Relaxed);
            let Some((stream, name)) = streams.get(i) else { break };
            let path = audio.join(format!("{id} {i}.wav"));
            let peaks = super::decode_to_pcm(reader, *stream).map_err(super::unreadable).and_then(|()| {
                cache(&path, |put| {
                    crate::sync::each_sample_while(reader, *stream, 0, |time, data| {
                        put(time, data);
                        wanted() && broken.get().is_none()
                    })
                    .map_err(super::unreadable)
                })
            });
            match peaks {
                Ok(peaks) => {
                    made.lock().expect("made poisoned").push((i, Track { name: name.clone(), path, peaks }));
                }
                // the first error stops the other tracks, whose own don't count
                Err(e) => {
                    let _ = broken.set(e);
                }
            }
        }
    };
    let cores = std::thread::available_parallelism().map_or(1, |n| n.get());
    std::thread::scope(|scope| {
        for _ in 1..streams.len().min(cores).min(DECODERS) {
            // a reader stays on its thread, and one that can't open leaves its tracks to the others
            scope.spawn(|| {
                let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
                if let Ok(reader) = super::open(path) {
                    decode(&reader);
                }
            });
        }
        decode(&reader);
    });
    let mut made = made.into_inner().expect("made poisoned");
    if let Some(e) = broken.into_inner() {
        for (_, track) in &made {
            let _ = std::fs::remove_file(&track.path);
        }
        return Err(e);
    }
    made.sort_unstable_by_key(|&(i, _)| i);
    Ok(made.into_iter().map(|(_, track)| track).collect())
}

fn cache(path: &Path, read: impl FnOnce(&mut dyn FnMut(i64, &[u8])) -> Result<(), String>) -> Result<Vec<f32>, String> {
    let file = File::create_new(path).map_err(|e| e.to_string())?;
    let result = write_wave(file, PEAKS, read);
    if result.is_err() {
        let _ = std::fs::remove_file(path);
    }
    result
}

trait WaveFile: Write + Read + Seek {
    fn try_sparse(&self) -> bool;
}

impl WaveFile for File {
    fn try_sparse(&self) -> bool {
        use std::os::windows::io::AsRawHandle;
        use windows::Win32::Foundation::HANDLE;
        use windows::Win32::System::{Ioctl::FSCTL_SET_SPARSE, IO::DeviceIoControl};

        // Only our newly created playback cache is eligible. The call
        // is synchronous and the file owns the handle for its duration.
        let handle = HANDLE(self.as_raw_handle());
        let mut returned = 0;
        unsafe { DeviceIoControl(handle, FSCTL_SET_SPARSE, None, 0, None, 0, Some(&mut returned), None) }.is_ok()
    }
}

#[cfg(test)]
impl WaveFile for &mut std::io::Cursor<Vec<u8>> {
    fn try_sparse(&self) -> bool {
        false
    }
}

fn write_wave(
    mut file: impl WaveFile,
    count: usize,
    read: impl FnOnce(&mut dyn FnMut(i64, &[u8])) -> Result<(), String>,
) -> Result<Vec<f32>, String> {
    file.write_all(&[0; 44]).map_err(|e| e.to_string())?;
    let mut wave = Wave {
        file,
        size: 0,
        skipped: 0,
        tried_sparse: false,
        pending: Vec::with_capacity(BATCH),
        page_size: 64 * BLOCK,
        pages: Vec::new(),
    };
    let mut result = Ok(());
    read(&mut |time, data| {
        if result.is_ok() {
            result = wave.append(time, data);
        }
    })?;
    result.and_then(|_| wave.finish(count)).map_err(|e| e.to_string())
}

struct Wave<F> {
    file: F,
    size: usize,
    skipped: usize,
    tried_sparse: bool,
    pending: Vec<u8>,
    page_size: usize,
    pages: Vec<u16>,
}

impl<F: WaveFile> Wave<F> {
    fn append(&mut self, time: i64, data: &[u8]) -> io::Result<()> {
        // Match decode: a gap inserts silence; an overlap still appends the whole packet.
        let at = time.max(0).saturating_mul(RATE as i64) / SECOND;
        let start = (self.size as u64).max(at as u64 * BLOCK as u64);
        if start.saturating_add(data.len() as u64) > u64::from(u32::MAX - 36) {
            return Err(io::Error::other("audio track too large for WAV"));
        }
        let start = start as usize;
        let mut silence = start - self.size;
        while silence > 0 {
            let n = silence.min(BATCH - self.pending.len());
            self.pending.resize(self.pending.len() + n, 0);
            silence -= n;
            if self.pending.len() == BATCH {
                self.flush()?;
            }
        }
        let mut rest = data;
        while !rest.is_empty() {
            let n = (BATCH - self.pending.len()).min(rest.len());
            self.pending.extend_from_slice(&rest[..n]);
            rest = &rest[n..];
            if self.pending.len() == BATCH {
                self.flush()?;
            }
        }
        self.size = start + data.len();
        Ok(())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.write_batch()?;
        self.pending.clear();
        Ok(())
    }

    fn skip(&mut self, n: usize) {
        self.skipped += n;
        // Ask just once, and only for a substantial gap. A volume
        // without sparse files still zero-fills writes beyond EOF.
        if !self.tried_sparse && self.skipped >= BATCH / 2 {
            self.file.try_sparse();
            self.tried_sparse = true;
        }
    }

    fn write_batch(&mut self) -> io::Result<()> {
        // Fine pages avoid seeking for most bars of a short clip. As the track grows,
        // merge pairs of maxima in place, up to 4 KiB per page (two bytes per 4 KiB).
        if self.pages.len() >= 32768 && self.page_size < MAX_PAGE {
            for i in 0..self.pages.len() / 2 {
                self.pages[i] = self.pages[2 * i].max(self.pages[2 * i + 1]);
            }
            self.pages.truncate(self.pages.len() / 2);
            self.page_size *= 2;
        }
        // The cache file is always new. A write beyond its end supplies
        // zeros for the gap, including an unmuted mic's silent lead-in.
        if super::silent(&self.pending) {
            self.skip(self.pending.len());
            self.pages.resize(self.pages.len() + self.pending.len().div_ceil(self.page_size), 0);
        } else {
            // A voice burst can start or end partway through a batch.
            // Skip long quiet edges, still writing the middle in one go.
            let prefix =
                self.pending.as_chunks::<MAX_PAGE>().0.iter().take_while(|part| super::silent(&part[..])).count()
                    * MAX_PAGE;
            let suffix = self.pending.rchunks_exact(MAX_PAGE).take_while(|part| super::silent(part)).count() * MAX_PAGE;
            let first = if self.skipped != 0 || prefix >= MAX_PAGE * 4 { prefix } else { 0 };
            let last = self.pending.len() - if suffix >= MAX_PAGE * 4 { suffix } else { 0 };
            self.skip(first);
            if self.skipped != 0 {
                self.file.seek(SeekFrom::Current(self.skipped as i64))?;
                self.skipped = 0;
            }
            self.file.write_all(&self.pending[first..last])?;
            self.skip(self.pending.len() - last);
            self.pages.extend(self.pending.chunks(self.page_size).map(loudest));
        }
        Ok(())
    }

    fn finish(mut self, count: usize) -> io::Result<Vec<f32>> {
        let tail = self.size - self.pending.len();
        self.write_batch()?;
        if self.skipped != 0 {
            // Seeking alone doesn't set the length, so materialize the last byte.
            self.file.seek(SeekFrom::Current(self.skipped as i64 - 1))?;
            self.file.write_all(&[0])?;
        }
        let width = self.page_size;
        self.file.rewind()?;
        self.file.write_all(&header(self.size as u32))?;
        // Only now do we know the exact bin boundaries. Use the saved page maxima for
        // whole pages and read back just the pages split by an edge, at most one per bar.
        let per = (self.size / BLOCK / count).max(1) * BLOCK;
        let mut peaks = Vec::with_capacity(count);
        let mut buffer = [0; MAX_PAGE];
        let mut cached = None;
        let mut pos: usize = 0;
        for i in 1..=count {
            let end = (i * per).min(self.size);
            let left = pos.checked_next_multiple_of(width).unwrap_or(end).min(end);
            let right = left.max(end / width * width);
            let mut peak = self.pages[left / width..right / width].iter().copied().max().unwrap_or(0);
            for edge in [pos..left, right..end] {
                let page = edge.start / width;
                // The whole page is an upper bound on this edge; often no read is needed.
                if edge.is_empty() || self.pages[page] <= peak {
                    continue;
                }
                let start = page * width;
                let data = if start >= tail {
                    &self.pending[edge.start - tail..edge.end - tail]
                } else {
                    if cached != Some(page) {
                        self.file.seek(SeekFrom::Start(44 + start as u64))?;
                        self.file.read_exact(&mut buffer[..width])?;
                        cached = Some(page);
                    }
                    &buffer[edge.start - start..edge.end - start]
                };
                peak = peak.max(loudest(data));
            }
            pos = end;
            peaks.push(f32::from(peak) / 32768.0);
        }
        Ok(peaks)
    }
}

fn loudest(part: &[u8]) -> u16 {
    part.as_chunks::<2>().0.iter().map(|&s| i16::from_le_bytes(s).unsigned_abs()).max().unwrap_or(0)
}

fn header(size: u32) -> Vec<u8> {
    let mut wav = Vec::with_capacity(44);
    wav.extend_from_slice(b"RIFF");
    wav.extend_from_slice(&(36 + size).to_le_bytes());
    wav.extend_from_slice(b"WAVEfmt ");
    wav.extend_from_slice(&16u32.to_le_bytes());
    wav.extend_from_slice(&1u16.to_le_bytes());
    wav.extend_from_slice(&CHANNELS.to_le_bytes());
    wav.extend_from_slice(&RATE.to_le_bytes());
    wav.extend_from_slice(&(RATE * BLOCK as u32).to_le_bytes());
    wav.extend_from_slice(&(BLOCK as u16).to_le_bytes());
    wav.extend_from_slice(&16u16.to_le_bytes());
    wav.extend_from_slice(b"data");
    wav.extend_from_slice(&size.to_le_bytes());
    wav
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn render(pcm: &[u8], count: usize) -> Vec<f32> {
        let mut file = Cursor::new(Vec::new());
        let peaks = write_wave(&mut file, count, |put| {
            for packet in pcm.chunks(4093) {
                put(0, packet);
            }
            Ok(())
        })
        .unwrap();
        let wav = file.into_inner();
        assert_eq!(&wav[..4], b"RIFF");
        assert_eq!(&wav[4..8], &(36 + pcm.len() as u32).to_le_bytes());
        assert_eq!(&wav[8..16], b"WAVEfmt ");
        assert_eq!(&wav[36..40], b"data");
        assert_eq!(&wav[40..44], &(pcm.len() as u32).to_le_bytes());
        assert_eq!(&wav[44..], pcm);
        peaks
    }

    #[test]
    fn peaks_take_the_loudest_sample_of_each_stretch_and_pad_a_short_track() {
        let pcm = |samples: &[i16]| samples.iter().flat_map(|s| s.to_le_bytes()).collect::<Vec<u8>>();
        let frames = pcm(&[0, 16384, -100, 50, i16::MIN, 0, 1, 2, 3, 4, 5, 6]);
        assert_eq!(render(&frames, 3), [0.5, 1.0, 6.0 / 32768.0]);
        assert_eq!(render(&frames[..8], 3), [0.5, 100.0 / 32768.0, 0.0]);
        assert_eq!(render(&[], 3), [0.0; 3]);
    }

    #[test]
    fn exact_bars_across_batches_page_merges_and_a_partial_tail() {
        // Cross the first coarsening threshold. Put maxima on both sides of
        // unaligned bar boundaries, plus an even louder sample past the last bar.
        let mut pcm = vec![0; BATCH * 33 + 1308];
        let per = pcm.len() / BLOCK / PEAKS * BLOCK;
        let mut expected = Vec::new();
        for i in 0..PEAKS {
            let at = i * per + if i % 2 == 0 { 0 } else { per - 2 };
            let sample = -(i as i16) - 1;
            pcm[at..at + 2].copy_from_slice(&sample.to_le_bytes());
            expected.push(f32::from(-sample) / 32768.0);
        }
        pcm[PEAKS * per..PEAKS * per + 2].copy_from_slice(&i16::MIN.to_le_bytes());
        assert_eq!(render(&pcm, PEAKS), expected);
    }

    #[test]
    fn timestamp_gaps_are_silent_and_overlaps_append_even_for_large_packets() {
        let mut file = Cursor::new(Vec::new());
        let packet = vec![7; BATCH + 4];
        write_wave(&mut file, PEAKS, |put| {
            put(-1, &[1; BLOCK]);
            put(2 * SECOND, &packet);
            put(SECOND, &[2; BLOCK]);
            Ok(())
        })
        .unwrap();
        let pcm = &file.get_ref()[44..];
        let start = 2 * RATE as usize * BLOCK;
        assert_eq!(&pcm[..BLOCK], &[1; BLOCK]);
        assert!(pcm[BLOCK..start].iter().all(|&b| b == 0));
        assert_eq!(&pcm[start..start + packet.len()], &packet);
        assert_eq!(&pcm[start + packet.len()..], &[2; BLOCK]);
    }

    #[test]
    fn quiet_edges_across_batches_keep_both_sides_of_voice_bursts() {
        let mut file = Cursor::new(Vec::new());
        let mut pcm = vec![0; BATCH * 2 + MAX_PAGE * 12];
        for i in [MAX_PAGE + BLOCK, BATCH / 2, BATCH + BATCH / 4, 2 * BATCH + MAX_PAGE] {
            pcm[i..i + 2].copy_from_slice(&i16::MIN.to_le_bytes());
        }
        let peaks = write_wave(&mut file, PEAKS, |put| {
            for part in pcm.chunks(4093) {
                put(0, part);
            }
            Ok(())
        })
        .unwrap();
        assert_eq!(&file.get_ref()[44..], pcm);
        assert_eq!(peaks.iter().filter(|&&peak| peak == 1.0).count(), 4);
    }

    #[test]
    fn skipped_silence_preserves_wave_length_samples_and_peaks() {
        let path = std::env::temp_dir().join(format!("clip-silence-{}.wav", std::process::id()));
        for tail in [0, BLOCK] {
            let mut pcm = vec![0; BATCH * 4 + tail];
            pcm[BATCH..BATCH + 2].copy_from_slice(&i16::MIN.to_le_bytes());
            let peaks = cache(&path, |put| {
                for part in pcm.chunks(4093) {
                    put(0, part);
                }
                Ok(())
            })
            .unwrap();
            let wav = std::fs::read(&path).unwrap();
            assert_eq!(wav[..44], header(pcm.len() as u32));
            assert_eq!(wav[44..], pcm);
            assert_eq!(peaks.iter().copied().fold(0.0, f32::max), 1.0);
            std::fs::remove_file(&path).unwrap();
        }
    }

    #[cfg(windows)]
    #[test]
    fn muted_editor_track_uses_less_disk_on_sparse_volumes() {
        use std::os::windows::fs::MetadataExt;
        use windows::core::HSTRING;
        use windows::Win32::Storage::FileSystem::{GetCompressedFileSizeW, FILE_ATTRIBUTE_SPARSE_FILE};

        let path = std::env::temp_dir().join(format!("clip-muted-{}.wav", std::process::id()));
        let supported = File::create_new(&path).unwrap().try_sparse();
        std::fs::remove_file(&path).unwrap();
        let peaks = cache(&path, |put| {
            put(60 * SECOND, &[0; BLOCK]);
            Ok(())
        })
        .unwrap();
        let info = std::fs::metadata(&path).unwrap();
        assert_eq!(info.len(), 44 + (60 * RATE as u64 + 1) * BLOCK as u64);
        assert!(peaks.iter().all(|&peak| peak == 0.0));
        if supported {
            assert_ne!(info.file_attributes() & FILE_ATTRIBUTE_SPARSE_FILE.0, 0);
            let bytes = unsafe { GetCompressedFileSizeW(&HSTRING::from(path.as_os_str()), None) };
            assert!(u64::from(bytes) < info.len());
        }
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn a_failed_decode_cleans_up_only_its_own_partial_wave() {
        let path = std::env::temp_dir().join(format!("clip-audio-{}.wav", std::process::id()));
        let failed = cache(&path, |put| {
            put(2 * SECOND, &[1; BLOCK]);
            Err("decode failed".into())
        });
        assert_eq!(failed.unwrap_err(), "decode failed");
        assert!(!path.exists());
        assert!(cache(&path, |put| {
            put(i64::MAX, &[]);
            Ok(())
        })
        .is_err());
        assert!(!path.exists());
        cache(&path, |_| Ok(())).unwrap();
        assert!(cache(&path, |_| Ok(())).is_err());
        assert_eq!(std::fs::metadata(&path).unwrap().len(), 44);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn leaving_a_clip_deletes_its_audio_but_not_the_next_one_s() {
        let audio = std::env::temp_dir().join(format!("clip-leaving-{}", std::process::id()));
        let editing = Editing::default();
        let [one, two, three] = std::array::from_fn(|_| editing.turn());
        let first = editing.open(one, &audio).unwrap();
        std::fs::write(audio.join("0 0.wav"), b"first").unwrap();
        let second = editing.open(two, &audio).unwrap();
        assert!(!first.load(Ordering::Relaxed) && second.load(Ordering::Relaxed));
        assert_eq!(std::fs::read_dir(&audio).unwrap().count(), 0);
        let track = audio.join("1 0.wav");
        std::fs::write(&track, b"second").unwrap();
        // the first page's leave arrives after the second page opened
        editing.leave(Some(one), &audio);
        assert!(second.load(Ordering::Relaxed) && track.is_file());
        editing.leave(Some(two), &audio);
        assert!(!second.load(Ordering::Relaxed) && !audio.exists());
        // closing the window leaves any page
        let third = editing.open(three, &audio).unwrap();
        editing.leave(None, &audio);
        assert!(!third.load(Ordering::Relaxed) && !audio.exists());
        editing.leave(None, &audio);
    }

    #[test]
    fn a_clip_opened_after_it_was_left_is_refused() {
        let audio = std::env::temp_dir().join(format!("clip-late-{}", std::process::id()));
        let editing = Editing::default();
        let [one, two, three, four] = std::array::from_fn(|_| editing.turn());
        // the only page is left before its open arrives
        editing.leave(Some(one), &audio);
        assert!(editing.open(one, &audio).is_err() && !audio.exists());
        let third = editing.open(three, &audio).unwrap();
        let track = audio.join("0 0.wav");
        std::fs::write(&track, b"third").unwrap();
        assert!(editing.open(two, &audio).is_err());
        editing.leave(Some(two), &audio);
        assert!(third.load(Ordering::Relaxed) && track.is_file());
        // a page left while the one before it is still open takes that one's tracks along
        editing.leave(Some(four), &audio);
        assert!(!third.load(Ordering::Relaxed) && !audio.exists());
        assert!(editing.open(three, &audio).is_err() && editing.open(four, &audio).is_err());
    }

    #[test]
    fn a_window_that_is_gone_can_t_touch_the_next_one_s_audio() {
        let audio = std::env::temp_dir().join(format!("clip-gone-{}", std::process::id()));
        let editing = Editing::default();
        let [open, late, left] = std::array::from_fn(|_| editing.turn());
        let before = editing.open(open, &audio).unwrap();
        // the window loads again without having closed, and its first clip opens
        let again = editing.open(editing.turn(), &audio).unwrap();
        let track = audio.join("0 0.wav");
        std::fs::write(&track, b"again").unwrap();
        assert!(!before.load(Ordering::Relaxed));
        assert!(editing.open(late, &audio).is_err());
        editing.leave(Some(left), &audio);
        editing.leave(Some(open), &audio);
        assert!(again.load(Ordering::Relaxed) && track.is_file());

        // the window closes with a clip whose request is still on its way
        let late = editing.turn();
        editing.leave(None, &audio);
        assert!(!again.load(Ordering::Relaxed) && !audio.exists());
        assert!(editing.open(late, &audio).is_err() && !audio.exists());
        let reopened = editing.open(editing.turn(), &audio).unwrap();
        editing.leave(Some(late), &audio);
        assert!(reopened.load(Ordering::Relaxed) && audio.exists());
        editing.leave(None, &audio);
    }

    #[cfg(windows)]
    #[test]
    fn editor_cache_matches_media_foundation_decoding() {
        use windows::Win32::Media::MediaFoundation::{MFStartup, MFSTARTUP_FULL, MF_VERSION};
        use windows::Win32::System::Com::{CoInitializeEx, COINIT_MULTITHREADED};

        let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        unsafe { MFStartup(MF_VERSION, MFSTARTUP_FULL) }.unwrap();
        let dir = std::env::temp_dir().join(format!("clip-editor-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        // Exercise the real source reader without needing a GPU or a user's recording.
        let source = dir.join("input.wav");
        let mut pcm = [1u8, 2, 3, 4].repeat(2 * RATE as usize);
        pcm.resize(pcm.len() + 4 * RATE as usize * BLOCK, 0);
        pcm.extend([4u8, 3, 2, 1].repeat(RATE as usize));
        std::fs::write(&source, [header(pcm.len() as u32), pcm].concat()).unwrap();
        let reference = crate::export::tracks(&source).unwrap();
        let cached = tracks(&source, &dir, || true).unwrap();
        assert_eq!(cached.len(), 1);
        assert_eq!(cached[0].name, reference[0].0);
        let wav = std::fs::read(&cached[0].path).unwrap();
        assert!(wav.len() > BATCH);
        assert_eq!(&wav[44..], &reference[0].1);
        assert_eq!(cached[0].peaks.len(), PEAKS);
        assert!(cached[0].peaks[..200].iter().all(|&p| p > 0.0));
        assert!(cached[0].peaks[300..600].iter().all(|&p| p == 0.0));
        assert!(cached[0].peaks[700..].iter().all(|&p| p > 0.0));
        let replay = crate::export::tracks(&cached[0].path).unwrap();
        assert_eq!(replay[0].1, reference[0].1);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(windows)]
    mod cancellation_probe {
        use super::*;
        use std::sync::Arc;
        use windows::Win32::Foundation::E_ABORT;
        use windows::Win32::Media::MediaFoundation::*;
        use windows::Win32::System::Com::{CoInitializeEx, COINIT_MULTITHREADED};

        struct Scratch(PathBuf);

        impl Drop for Scratch {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }

        #[derive(Default)]
        struct Work {
            packets: usize,
            pcm: usize,
            first_lane: usize,
        }

        // The same small black keyframe used by the native export test. The
        // decode receives two real AAC tracks without a GPU or a user's file.
        const BLACK: [u8; 58] = [
            0, 0, 0, 1, 103, 66, 192, 10, 220, 66, 108, 4, 64, 0, 0, 3, 0, 64, 0, 0, 15, 3, 196, 137, 224, 0, 0, 0, 1,
            104, 206, 15, 200, 0, 0, 1, 101, 136, 132, 58, 38, 40, 0, 9, 2, 201, 201, 201, 215, 93, 117, 215, 93, 117,
            215, 93, 117, 224,
        ];

        fn seed(path: &Path) {
            use crate::encode::{Codec, Format};
            use crate::ring::Packet;

            let format = Format { width: 64, height: 64, fps: 30, bitrate: 300_000, codec: Codec::H264 };
            let video: Vec<_> = (0..900)
                .map(|i| {
                    Arc::new(Packet { pts: format.time(i), duration: format.frame(), key: true, data: BLACK.to_vec() })
                })
                .collect();
            let audio = [440.0, 660.0].map(|hz| {
                let tone = crate::tone(hz).unwrap();
                let tail = tone.last().unwrap();
                let span = tail.pts + tail.duration - tone[0].pts;
                assert!(span >= SECOND);
                let mut lane = Vec::with_capacity(tone.len() * 16);
                for i in 0..16 {
                    lane.extend(tone.iter().map(|p| {
                        Arc::new(Packet {
                            pts: p.pts - tone[0].pts + span * i,
                            duration: p.duration,
                            key: p.key,
                            data: p.data.clone(),
                        })
                    }));
                }
                lane
            });
            crate::save::write_mp4(path, &video, format, &audio, &["low", "high"], None).unwrap();
        }

        // a decoder may dither, a few steps of the 8000 the tones reach
        fn alike(a: &[u8], b: &[u8]) -> bool {
            let samples =
                |pcm: &[u8]| pcm.as_chunks::<2>().0.iter().map(|&s| i16::from_le_bytes(s)).collect::<Vec<_>>();
            a.len() == b.len() && samples(a).iter().zip(samples(b)).all(|(a, b)| a.abs_diff(b) <= 4)
        }

        #[test]
        fn a_cut_s_sound_is_read_only_around_it_and_only_in_its_tracks() {
            use crate::export::{append_span, kept_samples, pcm_bytes, read_spans, walk_tracks, Job};

            let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
            unsafe { MFStartup(MF_VERSION, MFSTARTUP_FULL) }.unwrap();
            let scratch = Scratch(std::env::temp_dir().join(format!("clip-cut-audio-{}", std::process::id())));
            std::fs::create_dir(&scratch.0).unwrap();
            let source = scratch.0.join("generated.mp4");
            seed(&source);
            let stop = AtomicBool::new(false);
            let job = Job { cancel: Some(&stop), ..Default::default() };
            // whether each track is read, and that it gives what the whole one holds in `spans`
            let check = |source: &Path, chosen: &[usize], spans: &[(i64, i64)]| {
                let full = crate::export::tracks(source).unwrap();
                let mut read = Vec::new();
                walk_tracks(source, chosen, |reader, stream, name, selected| {
                    let i = read.len();
                    assert_eq!((name, selected), (full[i].0.clone(), chosen.contains(&i)));
                    read.push(0);
                    if !selected {
                        return Ok(());
                    }
                    let mut kept = kept_samples(spans, |put| {
                        read_spans(&job, reader, stream, spans, &mut |time, data| {
                            read[i] += data.len();
                            put(time, data);
                        })
                    })
                    .unwrap();
                    kept.pad();
                    let mut expected = Vec::new();
                    spans.iter().for_each(|&span| append_span(&mut expected, &full[i].1, span));
                    let mut heard = Vec::new();
                    kept.chunks(|_, data| {
                        heard.extend_from_slice(data);
                        Ok(())
                    })
                    .unwrap();
                    assert!(alike(&heard, &expected), "changed samples in track {i}");
                    assert_eq!(crate::export::silent(&heard), full[i].1.len() < pcm_bytes(spans[0].0));
                    Ok(())
                })
                .unwrap();
                read
            };
            // a tone sounds every other second, and the seconds between are silent
            let early = check(&source, &[0, 1], &[(5 * SECOND, SECOND / 2), (SECOND, 3 * SECOND / 2)]);
            assert!(early.iter().all(|&read| read < pcm_bytes(6 * SECOND)));
            let late = check(&source, &[1], &[(24 * SECOND, 5 * SECOND / 2)]);
            assert!(late[0] == 0 && late[1] > 0 && late[1] < pcm_bytes(6 * SECOND));

            // a track that ends long before the cut
            let short = scratch.0.join("short.wav");
            let pcm = [7u8, 1, 2, 3].repeat(2 * RATE as usize);
            std::fs::write(&short, [header(pcm.len() as u32), pcm].concat()).unwrap();
            check(&short, &[0], &[(24 * SECOND, SECOND)]);
            assert_eq!(walk_tracks(&source, &[0, 2], |_, _, _, _| Ok(())).unwrap_err(), "the clip has no track 2");

            // a cancel doesn't wait for the end of the track
            walk_tracks(&source, &[0], |reader, stream, _, selected| {
                let mut packets = 0;
                if selected {
                    read_spans(&job, reader, stream, &[(0, 30 * SECOND)], &mut |_, _| {
                        packets += 1;
                        stop.store(packets == 3, Ordering::Relaxed);
                    })
                    .unwrap();
                    assert_eq!(packets, 3);
                }
                Ok(())
            })
            .unwrap();
        }

        fn measure(source: &Path, dir: &Path, budget: Option<usize>) -> (Result<Vec<Track>, String>, Work) {
            let mut work = Work::default();
            let mut made = Vec::new();
            let result = crate::export::walk_tracks(source, &[], |reader, stream, name, _| {
                let path = dir.join(format!("lane-{}.wav", made.len()));
                let peaks = cache(&path, |put| {
                    let mut visit = |time, data: &[u8]| {
                        work.packets += 1;
                        work.pcm += data.len();
                        put(time, data);
                        budget.is_none_or(|limit| work.pcm < limit)
                    };
                    let decoded = if budget.is_some() {
                        crate::sync::each_sample_while(reader, stream, 0, visit)
                    } else {
                        crate::sync::each_sample(reader, stream, |time, data| {
                            visit(time, data);
                        })
                    };
                    decoded.map_err(|error| {
                        if budget.is_some() && error.code() == E_ABORT {
                            "probe cancelled".into()
                        } else {
                            crate::export::unreadable(error)
                        }
                    })
                })?;
                if made.is_empty() {
                    work.first_lane = work.pcm;
                }
                made.push(Track { name, path, peaks });
                Ok(())
            });
            if result.is_err() {
                for lane in &made {
                    std::fs::remove_file(&lane.path).unwrap();
                }
            }
            (result.map(|()| made), work)
        }

        fn assert_same(a: &[Track], b: &[Track]) {
            assert_eq!(a.len(), 2);
            assert_eq!(b.len(), 2);
            for (a, b) in a.iter().zip(b) {
                assert_eq!(a.name, b.name);
                assert_eq!(a.peaks.len(), PEAKS);
                assert_eq!(a.peaks, b.peaks);
                let raw = std::fs::read(&a.path).unwrap();
                assert!(raw.len() > BLOCK * RATE as usize * 20);
                assert!(raw == std::fs::read(&b.path).unwrap(), "changed WAV for {}", a.name);
            }
        }

        #[test]
        fn native_editor_audio_can_stop_between_packets_and_reacquire() {
            let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
            unsafe { MFStartup(MF_VERSION, MFSTARTUP_FULL) }.unwrap();
            let scratch = Scratch(std::env::temp_dir().join(format!("clip-audio-probe-{}", std::process::id())));
            std::fs::create_dir(&scratch.0).unwrap();
            let source = scratch.0.join("generated.mp4");
            seed(&source);
            let normal_dir = scratch.0.join("normal");
            let probe_dir = scratch.0.join("probe");
            let production_dir = scratch.0.join("production");
            std::fs::create_dir(&production_dir).unwrap();
            std::fs::create_dir(&normal_dir).unwrap();
            std::fs::create_dir(&probe_dir).unwrap();
            let unrelated = probe_dir.join("unrelated.wav");
            std::fs::write(&unrelated, b"not ours").unwrap();

            let (normal, baseline) = measure(&source, &normal_dir, None);
            let normal = normal.unwrap();
            assert_same(&tracks(&source, &production_dir, || true).unwrap(), &normal);
            assert_eq!((&*normal[0].name, &*normal[1].name), ("low", "high"));
            assert!(std::fs::read(&normal[0].path).unwrap() != std::fs::read(&normal[1].path).unwrap());

            // telling the tracks apart reads no further than it has to, and what's decoded after it is what a
            // reader that never did gives. every reader has to number the streams alike
            let sizes = crate::save::frame_sizes(&source).unwrap();
            assert!(crate::export::told_apart(&sizes) < sizes[0].len() / 4);
            let streams = crate::export::named_streams(&crate::export::open(&source).unwrap(), &source).unwrap();
            let mut turns = Vec::new();
            for ((stream, _), track) in streams.iter().zip(&normal) {
                let reader = crate::export::open(&source).unwrap();
                crate::export::decode_to_pcm(&reader, *stream).unwrap();
                let pcm = crate::export::decode(&reader, *stream).unwrap();
                assert!(pcm == std::fs::read(&track.path).unwrap()[44..], "changed samples for {}", track.name);
                let left: Vec<_> =
                    pcm.as_chunks::<BLOCK>().0.iter().map(|s| i16::from_le_bytes([s[0], s[1]])).collect();
                turns.push(left.windows(2).filter(|pair| pair[0] < 0 && pair[1] >= 0).count());
            }
            // tracks with the same frame sizes can't be told apart, and don't have to be
            assert!(sizes[0] == sizes[1] || turns[1] > turns[0] * 5 / 4, "660 hz isn't the second track: {turns:?}");
            for _ in 0..4 {
                let reader = crate::export::open(&source).unwrap();
                assert_eq!(crate::export::named_streams(&reader, &source).unwrap(), streams);
            }

            // Cancel during the first track, after enough data was decoded to
            // enter the WAV writer's batch path. Do not retain unfinished WAVs.
            let (stopped, cancelled) = measure(&source, &probe_dir, Some(2 * BATCH));
            assert_eq!(stopped.err().as_deref(), Some("probe cancelled"));
            assert!(cancelled.pcm >= 2 * BATCH && cancelled.pcm < baseline.pcm / 4);
            assert!(cancelled.packets > 0 && cancelled.packets < baseline.packets / 4);
            assert_eq!(std::fs::read_dir(&probe_dir).unwrap().count(), 1);
            assert_eq!(std::fs::read(&unrelated).unwrap(), b"not ours");

            // The same ownership rule also drops our first, completed lane
            // when cancellation happens while decoding the second.
            let (stopped, late) = measure(&source, &probe_dir, Some(baseline.first_lane + 2 * BATCH));
            assert_eq!(stopped.err().as_deref(), Some("probe cancelled"));
            assert_eq!(late.first_lane, baseline.first_lane);
            assert!(late.pcm >= baseline.first_lane + 2 * BATCH && late.pcm < baseline.pcm);
            assert_eq!(std::fs::read_dir(&probe_dir).unwrap().count(), 1);
            assert_eq!(std::fs::read(&unrelated).unwrap(), b"not ours");

            // the editor's own decode stops in both tracks once its page is left, at the last packet too,
            // and takes a finished one with it
            for limit in [64, baseline.packets / 2 + 64, baseline.packets - 1] {
                let seen = AtomicUsize::new(0);
                let stopped = tracks(&source, &probe_dir, || seen.fetch_add(1, Ordering::Relaxed) < limit);
                assert!(stopped.is_err());
                assert!((limit + 1..=limit + 2).contains(&seen.into_inner()));
                assert_eq!(std::fs::read_dir(&probe_dir).unwrap().count(), 1);
            }

            // reopened right away with the same cache names, the whole decode is exact
            let (again, reopened) = measure(&source, &probe_dir, Some(usize::MAX));
            assert_same(&normal, &again.unwrap());
            assert_eq!(reopened.pcm, baseline.pcm);
            assert_eq!(reopened.packets, baseline.packets);
            assert_eq!(reopened.first_lane, baseline.first_lane);
            assert_eq!(std::fs::read(&unrelated).unwrap(), b"not ours");

            // Counts are PCM callbacks after stream ordering, not the
            // compressed prepass, file I/O, or the user's open/close latency.
            // Write directly so passing cargo tests expose the fixture counts.
            writeln!(
                std::io::stdout().lock(),
                "editor audio cancellation feasibility: {} -> {} packets; {} -> {} decoded PCM bytes",
                baseline.packets,
                cancelled.packets,
                baseline.pcm,
                cancelled.pcm
            )
            .unwrap();
        }
    }
}
