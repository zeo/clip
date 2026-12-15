//! Editor audio. Keep the decoded samples in the playback cache, not also in memory.
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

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

pub fn tracks(path: &Path, audio: &Path) -> Result<Vec<Track>, String> {
    // Switching clips can start another decode before the previous one finishes.
    // Never let an old writer overwrite a new track or clean up its file.
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let id = NEXT.fetch_add(1, Ordering::Relaxed);
    let mut tracks = Vec::new();
    super::walk_tracks(path, &[], |reader, stream, name, _| {
        let path = audio.join(format!("{id} {}.wav", tracks.len()));
        let peaks = cache(&path, |put| crate::sync::each_sample(reader, stream, put).map_err(super::unreadable))?;
        tracks.push(Track { name, path, peaks });
        Ok(())
    })?;
    Ok(tracks)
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
        let cached = tracks(&source, &dir).unwrap();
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
}
