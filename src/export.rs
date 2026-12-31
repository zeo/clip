use std::path::Path;
use std::sync::Arc;

use std::sync::atomic::{AtomicBool, Ordering};
use windows::core::{Interface, Result, GUID, HSTRING};

use windows::Win32::Foundation::{E_ABORT, E_FAIL, E_INVALIDARG};
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_COLOR_SPACE_YCBCR_STUDIO_G2084_LEFT_P2020, DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709, DXGI_FORMAT_NV12,
    DXGI_FORMAT_P010, DXGI_SAMPLE_DESC,
};
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::StructuredStorage::PROPVARIANT;

use crate::audio::{audio_type, Aac, AAC_BYTES_PER_SECOND, BLOCK, RATE};
use crate::capture::Converter;
use crate::encode::{Codec, Encoder, Format, Purpose};
use crate::ring::{Packet, SECOND};
use crate::sync::{each_sample, each_sample_while};

pub mod preview;

/// Every audio track of a clip as 16 bit stereo pcm at `RATE` from the clip's start, with its name.
pub fn tracks(path: &Path) -> std::result::Result<Vec<(String, Vec<u8>)>, String> {
    let mut all = Vec::new();
    walk_tracks(path, &[], |reader, stream, name, _| {
        let pcm = decode(reader, stream).map_err(unreadable)?;
        all.push((name, pcm));
        Ok(())
    })?;
    Ok(all)
}

fn unreadable(e: windows::core::Error) -> String {
    format!("can't read the clip's audio: {}", e.message())
}

fn walk_tracks(
    path: &Path,
    tracks: &[usize],
    mut each: impl FnMut(&IMFSourceReader, u32, String, bool) -> std::result::Result<(), String>,
) -> std::result::Result<(), String> {
    let reader = open(path).map_err(unreadable)?;
    let streams = named_streams(&reader, path)?;
    if let Some(i) = tracks.iter().find(|&&i| i >= streams.len()) {
        return Err(format!("the clip has no track {i}"));
    }
    for (i, (stream, name)) in streams.into_iter().enumerate() {
        let selected = tracks.contains(&i);
        if selected || tracks.is_empty() {
            decode_to_pcm(&reader, stream).map_err(unreadable)?;
        }
        each(&reader, stream, name, selected)?;
    }
    Ok(())
}

fn open(path: &Path) -> Result<IMFSourceReader> {
    unsafe { MFCreateSourceReaderFromURL(&HSTRING::from(path.as_os_str()), None) }
}

/// the stream and the name of each of the file's audio tracks, in the file's order
fn named_streams(reader: &IMFSourceReader, path: &Path) -> std::result::Result<Vec<(u32, String)>, String> {
    let names = crate::save::probe(path).map(|probe| probe.tracks).unwrap_or_default();
    let streams = unsafe { audio_streams(reader, path) }.map_err(unreadable)?;
    let name = |i: usize| names.get(i).filter(|name| !name.is_empty()).cloned();
    let named = |(i, stream)| (stream, name(i).unwrap_or_else(|| format!("track {}", i + 1)));
    Ok(streams.into_iter().enumerate().map(named).collect())
}

fn decode_to_pcm(reader: &IMFSourceReader, stream: u32) -> Result<()> {
    unsafe { reader.SetCurrentMediaType(stream, None, &audio_type(MFAudioFormat_PCM)?) }
}

fn decode(reader: &IMFSourceReader, stream: u32) -> Result<Vec<u8>> {
    let mut pcm = Vec::new();
    each_sample(reader, stream, |time, data| {
        let at = (time.max(0) * RATE as i64 / SECOND) as usize * BLOCK;
        if pcm.len() < at {
            pcm.resize(at, 0);
        }
        pcm.extend_from_slice(data);
    })?;
    Ok(pcm)
}

/// how long before a cut its sound is read from, as a decoder's first frames after a jump lack the ones
/// they build on, and their times can round to a sample less
const LEAD: i64 = SECOND;

/// reads the part of `stream` that `spans` lie in, or less once the job is cancelled
fn read_spans(
    job: &Job,
    reader: &IMFSourceReader,
    stream: u32,
    spans: &[(i64, i64)],
    put: &mut dyn FnMut(i64, &[u8]),
) -> Result<()> {
    let from = spans.iter().map(|&(first, _)| first).min().unwrap_or(0);
    let until = spans.iter().map(|&(first, span)| first + span).max().unwrap_or(0);
    let mut start = (from - LEAD).max(0);
    loop {
        // a jump may land anywhere, also past the end, and then the track is read from its start
        let (mut landed, mut done) = (start == 0, false);
        let read = each_sample_while(reader, stream, start, |time, data| {
            landed |= time <= from - LEAD / 2;
            done = !landed || time >= until || job.cancelled();
            if !done {
                put(time, data);
            }
            !done
        });
        if done {
            // no new type or position is taken while this read's requests are still out
            unsafe { reader.Flush(MF_SOURCE_READER_ALL_STREAMS.0 as u32)? };
        }
        if landed {
            return if done { Ok(()) } else { read };
        }
        start = 0;
    }
}

fn pcm_bytes(t: i64) -> usize {
    (t * RATE as i64 / SECOND) as usize * BLOCK
}

const SILENCE: &[u8] = &[0; AUDIO_CHUNK];

fn silent(data: &[u8]) -> bool {
    data.chunks(AUDIO_CHUNK).all(|part| part == &SILENCE[..part.len()])
}

/// Keep the cut as packets arrive. A muted microphone can resume at
/// any point without allocating PCM for the silence before it.
fn kept_samples(spans: &[(i64, i64)], read: impl FnOnce(&mut dyn FnMut(i64, &[u8])) -> Result<()>) -> Result<Cut> {
    let length = spans.iter().map(|&(_, span)| pcm_bytes(span)).sum();
    let mut kept = Cut { length, pages: Vec::new() };
    cut_samples(spans, read, |at, part| kept.write(at, part))?;
    Ok(kept)
}

fn cut_samples(
    spans: &[(i64, i64)],
    read: impl FnOnce(&mut dyn FnMut(i64, &[u8])) -> Result<()>,
    mut write: impl FnMut(usize, &[u8]),
) -> Result<()> {
    let mut length = 0;
    let mut cuts = Vec::with_capacity(spans.len());
    for &(first, span) in spans {
        let (from, size) = (pcm_bytes(first), pcm_bytes(span));
        cuts.push((from, from + size, length));
        length += size;
    }
    // Output offsets preserve the requested order, even when cuts overlap or repeat.
    cuts.sort_unstable();
    let mut pending = cuts.as_slice();
    let mut end = 0;
    read(&mut |time, data| {
        let start = end.max(pcm_bytes(time.max(0)));
        end = start + data.len();
        while pending.first().is_some_and(|&(_, to, _)| to <= start) {
            pending = &pending[1..];
        }
        for &(from, to, out) in pending.iter().take_while(|&&(from, _, _)| from < end) {
            let (lo, hi) = (start.max(from), end.min(to));
            if lo < hi {
                write(out + (lo - from), &data[lo - start..hi - start]);
            }
        }
    })
}

/// The reader's audio streams in the file's track order. The mpeg-4 source numbers its streams in
/// another order than the file's tracks (reversed on windows 11), so each stream is put back in
/// its track's place by the frame sizes it carries.
pub unsafe fn audio_streams(reader: &IMFSourceReader, path: &Path) -> Result<Vec<u32>> {
    let found: Vec<u32> = (0..)
        .map_while(|i| reader.GetCurrentMediaType(i).ok().map(|media| (i, media)))
        .filter(|(_, media)| media.GetGUID(&MF_MT_MAJOR_TYPE).is_ok_and(|major| major == MFMediaType_Audio))
        .map(|(i, _)| i)
        .collect();
    // A single stream is already in order. Don't read its entire compressed track before decoding it.
    if found.len() < 2 {
        return Ok(found);
    }
    let mut tracks = crate::save::frame_sizes(path).unwrap_or_default();
    reader.SetStreamSelection(MF_SOURCE_READER_ALL_STREAMS.0 as u32, false)?;
    for &stream in &found {
        reader.SetStreamSelection(stream, true)?;
    }

    if tracks.is_empty() {
        // Still drain the reader so an error isn't silently swallowed.
        stream_frame_sizes(reader, &found, usize::MAX, |_, _| {})?;
        return Ok(found);
    }
    let enough = if tracks.len() == found.len() { told_apart(&tracks) } else { usize::MAX };
    for track in &mut tracks {
        track.truncate(enough);
    }
    // Include per-app tracks alongside game, desktop, voice and mic.
    // Cap the number of prefix comparisons on unusually wide inputs.
    const LANES: usize = 16;
    if found.len().max(tracks.len()) <= LANES {
        let mut seen = [StreamPrefix { candidates: &tracks, len: 0 }; LANES];
        stream_frame_sizes(reader, &found, enough, |lane, size| seen[lane].push(size))?;
        return Ok(in_track_order(&found, &tracks, |lane| seen[lane].frames()));
    }
    let mut sizes = vec![Vec::new(); found.len()];
    stream_frame_sizes(reader, &found, enough, |lane, size| sizes[lane].push(size))?;
    Ok(in_track_order(&found, &tracks, |lane| Some(&sizes[lane])))
}

/// how many frames from the start tell every two different tracks apart
fn told_apart(tracks: &[Vec<u32>]) -> usize {
    let same = |a: &[u32], b: &[u32]| a.iter().zip(b).take_while(|(a, b)| a == b).count();
    let pairs = tracks.iter().enumerate().flat_map(|(i, a)| tracks[..i].iter().map(move |b| (a, b)));
    pairs.filter(|(a, b)| a != b).map(|(a, b)| same(a, b) + 1).max().unwrap_or(0)
}

// Each stream only needs the first track still matching its prefix. A mismatch
// can only move the candidate forward: earlier tracks already differed. Use
// the previous candidate to check the entire prefix, not just the next size.
#[derive(Clone, Copy)]
struct StreamPrefix<'a> {
    candidates: &'a [Vec<u32>],
    len: usize,
}

impl StreamPrefix<'_> {
    // A stream can stop early, so compare just the observed prefix with
    // whole tracks when assigning the first unused match.
    fn frames(&self) -> Option<&[u32]> {
        self.candidates.first()?.get(..self.len)
    }

    fn push(&mut self, size: u32) {
        let Some((track, rest)) = self.candidates.split_first() else { return };
        if track.get(self.len) != Some(&size) {
            let prefix = &track[..self.len];
            self.candidates = rest
                .iter()
                .position(|next| next.get(self.len) == Some(&size) && next.starts_with(prefix))
                .map_or(&[][..], |at| &rest[at..]);
        }
        self.len += 1;
    }
}

/// reads the first `enough` frames of every selected stream, even unmatched ones, and an error past those
/// is left for the decode to find
unsafe fn stream_frame_sizes(
    reader: &IMFSourceReader,
    streams: &[u32],
    enough: usize,
    mut put: impl FnMut(usize, u32),
) -> Result<()> {
    let mut left = vec![enough; streams.len()];
    while left.iter().any(|&left| left > 0) {
        let (mut index, mut flags, mut sample) = (0, 0, None);
        reader.ReadSample(
            MF_SOURCE_READER_ANY_STREAM.0 as u32,
            0,
            Some(&mut index),
            Some(&mut flags),
            None,
            Some(&mut sample),
        )?;
        if flags & MF_SOURCE_READERF_ERROR.0 as u32 != 0 {
            return Err(E_FAIL.into());
        }
        let Some(lane) = streams.iter().position(|&stream| stream == index) else { continue };
        if let Some(sample) = sample.filter(|_| left[lane] > 0) {
            put(lane, sample.GetTotalLength()?);
            left[lane] -= 1;
        }
        if flags & MF_SOURCE_READERF_ENDOFSTREAM.0 as u32 != 0 {
            left[lane] = 0;
        }
    }
    // the reader takes no new type or position while it still has requests out for the other streams
    reader.Flush(MF_SOURCE_READER_ALL_STREAMS.0 as u32)
}

/// The streams reordered so the nth is the one whose frames match the file's nth audio track.
/// Streams that match no track fill the places left, and tracks with the same frames are
/// interchangeable.
fn in_track_order<'a>(streams: &[u32], tracks: &[Vec<u32>], seen: impl Fn(usize) -> Option<&'a [u32]>) -> Vec<u32> {
    let mut taken = vec![false; tracks.len().max(streams.len())];
    let matched: Vec<Option<usize>> = (0..streams.len())
        .map(|lane| {
            let frames = seen(lane)?;
            let track = (0..tracks.len()).find(|&track| !taken[track] && tracks[track] == frames)?;
            taken[track] = true;
            Some(track)
        })
        .collect();
    let mut placed: Vec<(usize, u32)> = matched
        .into_iter()
        .zip(streams)
        .map(|(track, &stream)| {
            let track = track.unwrap_or_else(|| {
                let free = taken.iter().position(|taken| !taken).unwrap_or(0);
                taken[free] = true;
                free
            });
            (track, stream)
        })
        .collect();
    placed.sort_unstable();
    placed.into_iter().map(|(_, stream)| stream).collect()
}

/// How an export is shaped beyond the cut: a size to fit under, a 9:16 window, and a way to hear
/// how far it got and to stop it.
#[derive(Default)]
pub struct Job<'a> {
    pub fit: Option<u64>,
    /// where the middle of the 9:16 window sits across the picture, from 0 to 1
    pub portrait: Option<f64>,
    pub progress: Option<&'a dyn Fn(f64)>,
    pub cancel: Option<&'a AtomicBool>,
}

impl Job<'_> {
    fn cancelled(&self) -> bool {
        self.cancel.is_some_and(|flag| flag.load(Ordering::Relaxed))
    }

    fn check(&self) -> std::result::Result<(), String> {
        if self.cancelled() {
            return Err(CANCELLED.into());
        }
        Ok(())
    }

    fn audio<T>(&self, result: Result<T>) -> std::result::Result<T, String> {
        self.check()?;
        result.map_err(|e| format!("can't encode the audio: {}", e.message()))
    }
}

/// Writes the `ranges` of `source`, in seconds and in order, one after another to `out`, re-encoded
/// on the gpu so each cut lands on the exact frames asked for. Only the audio `tracks` listed are
/// kept, summed into one when `mix`.
/// With a size to fit, the video gets what the audio leaves, the frame rate and then the picture
/// come down when that is too little for them, and a copy that comes out over is encoded again lower.
pub fn trim(
    source: &Path,
    out: &Path,
    ranges: &[(f64, f64)],
    tracks: &[usize],
    mix: bool,
    job: &Job,
) -> std::result::Result<(), String> {
    job.check()?;
    let probe = crate::save::probe(source).map_err(|e| format!("can't read the clip: {e}"))?;
    let whole = matches!(ranges, [(start, end)] if *start <= 0.05 && *end >= probe.seconds - 0.05)
        && tracks.len() == probe.tracks.len();
    let bytes = std::fs::metadata(source).map_or(u64::MAX, |meta| meta.len());
    if whole && probe.tracks.len() <= 1 && job.portrait.is_none() && job.fit.is_some_and(|budget| bytes <= budget) {
        // it already fits, and encoding it again would only lose detail
        std::fs::copy(source, out).map_err(|e| format!("can't copy the clip: {e}"))?;
        return job.check();
    }
    let streams = if mix { tracks.len().min(1) } else { tracks.len() } as u64;
    // aiming a little under covers encoder overshoot and sites that count a megabyte as 2^20
    let goal = job.fit.map(|bytes| bytes / 100 * 97);
    // small budgets keep more for the picture, 96 kbps aac still sounds clean for game audio
    let aac_rate = match job.fit {
        Some(..=50_000_000) => 12_000,
        _ => AAC_BYTES_PER_SECOND,
    };
    let target = match goal {
        Some(bytes) => Some(video_bitrate(
            bytes,
            ranges.iter().map(|(start, end)| end - start).sum(),
            streams * aac_rate as u64 * 8,
        )?),
        None => None,
    };
    let ticks: Vec<(i64, i64)> =
        ranges.iter().map(|(start, end)| ((start * SECOND as f64) as i64, (end * SECOND as f64) as i64)).collect();
    let video_of = |target| {
        job.check()?;
        trim_video(&[(source, &ticks)], target, job).map_err(|e| {
            if e.code() == E_ABORT {
                CANCELLED.to_string()
            } else {
                format!("can't re-encode the video: {}", e.message())
            }
        })
    };
    let (mut video, mut format, spans) = video_of(target)?;
    if video.is_empty() {
        return Err("there are no frames between the start and the end".into());
    }
    // The last video frame need not be the end of the job. A cancelled
    // audio pass must not return success to the caller replacing the source.
    job.check()?;
    // A muted export needs no PCM, even when the source has hours of audio.
    let length = spans.iter().map(|&(_, span)| pcm_bytes(span)).sum();
    let mut all = Vec::new();
    let combine = mix && tracks.len() > 1;
    let wide = combine && Mix::suitable(tracks, length);
    let mut sum = Mix { length, pages: Vec::new() };
    let mut audio: Result<Vec<_>> = Ok(Vec::new());
    if !tracks.is_empty() {
        walk_tracks(source, tracks, |reader, stream, name, selected| {
            job.check()?;
            if !selected || audio.is_err() {
                all.push((name, Cut::default()));
                return Ok(());
            }
            let read = |put: &mut dyn FnMut(i64, &[u8])| read_spans(job, reader, stream, &spans, put);
            if wide {
                let lane = all.len();
                cut_samples(&spans, read, |at, part| sum.add(lane, at, part)).map_err(unreadable)?;
                all.push((name, Cut::default()));
                return job.check();
            }
            let mut pcm = kept_samples(&spans, read).map_err(unreadable)?;
            job.check()?;
            pcm.pad();
            all.push((name, pcm));
            if !combine {
                // Don't retain decoded PCM while reading the next lane.
                encode_ready(&mut audio, tracks, all.len(), |index| {
                    encode_audio(job, aac_rate, |put| separate_chunks(&mut all, tracks, index, put))
                });
            }
            Ok(())
        })?;
    }
    job.check()?;
    if wide {
        audio = encode_audio(job, aac_rate, |put| sum.chunks(put)).map(|packets| vec![packets]);
    } else if combine {
        let parts: Vec<_> = tracks.iter().map(|&i| &all[i].1).collect();
        audio = encode_audio(job, aac_rate, |put| cut_chunks(&parts, length, put)).map(|packets| vec![packets]);
    }
    let audio = job.audio(audio)?;
    // Only keep the names through muxing and any video retries, not the decoded PCM.
    let labels: Vec<_> = all.into_iter().map(|(name, _)| name).collect();
    let chosen: Vec<_> = tracks.iter().map(|&i| labels[i].as_str()).collect();
    let mixed;
    let names = if combine {
        mixed = chosen.join(" + ");
        vec![mixed.as_str()]
    } else {
        chosen
    };
    let mastering = probe.mastering.filter(|_| format.codec == Codec::Hdr10);
    let write = |video: &[Arc<Packet>], format| {
        job.check()?;
        crate::save::write_mp4(out, video, format, &audio, &names, mastering)
            .map_err(|e| format!("can't write {}: {}", out.display(), e.message()))?;
        job.check()
    };
    write(&video, format)?;
    if let (Some(budget), Some(goal)) = (job.fit, goal) {
        // a busy stretch can still push the rate over, each retry aims as far under as the last went over
        for _ in 0..2 {
            let size = std::fs::metadata(out).map_or(u64::MAX, |meta| meta.len());
            if size <= budget {
                break;
            }
            let bitrate = (format.bitrate as f64 * goal as f64 / size as f64 * 0.97) as u32;
            // The previous video is already on disk. Don't keep both encodes at once.
            drop(video);
            (video, format, _) = video_of(Some(bitrate))?;
            write(&video, format)?;
        }
        let size = std::fs::metadata(out).map_or(u64::MAX, |meta| meta.len());
        if size > budget {
            let _ = std::fs::remove_file(out);
            return Err(format!("couldn't get it under {} MB, trim it shorter", budget / 1_000_000));
        }
    }
    Ok(())
}

#[cfg(test)]
fn append_span(lane: &mut Vec<u8>, pcm: &[u8], (first, length): (i64, i64)) {
    let from = pcm_bytes(first).min(pcm.len());
    let bytes = pcm_bytes(length);
    let end = lane.len() + bytes;
    lane.reserve(bytes);
    lane.extend_from_slice(&pcm[from..(from + bytes).min(pcm.len())]);
    lane.resize(end, 0);
}

// Keep whole 100 ms encoder chunks together. Cuts use shorter pages
// to skip gaps between bursts of voice; joins append longer stretches.
const AUDIO_CHUNK: usize = RATE as usize / 10 * BLOCK;
const JOIN_BLOCK: usize = 30 * AUDIO_CHUNK;

#[derive(Debug, Default)]
struct Pages<const N: usize> {
    pages: Vec<Vec<u8>>,
    length: usize,
}

type Cut = Pages<AUDIO_CHUNK>;
type Joined = Pages<JOIN_BLOCK>;

impl<const N: usize> Pages<N> {
    fn write(&mut self, mut at: usize, mut data: &[u8]) {
        while !data.is_empty() {
            let index = at / N;
            let offset = at % N;
            let (part, rest) = data.split_at(data.len().min(N - offset));
            data = rest;
            at += part.len();
            // The output ranges never overlap. Missing bytes already mean zero.
            if silent(part) {
                continue;
            }
            if self.pages.len() <= index {
                self.pages.resize_with(index + 1, Vec::new);
            }
            let page = &mut self.pages[index];
            if page.is_empty() {
                page.reserve_exact(N.min(self.length - index * N));
            }
            if page.len() == offset {
                page.extend_from_slice(part);
            } else {
                // Out-of-order cuts can fill an earlier gap on the same page.
                let end = offset + part.len();
                if page.len() < end {
                    page.resize(end, 0);
                }
                page[offset..end].copy_from_slice(part);
            }
        }
    }
}

impl Joined {
    fn append(
        &mut self,
        base: usize,
        (first, length): (i64, i64),
        read: impl FnOnce(&mut dyn FnMut(i64, &[u8])) -> Result<()>,
    ) -> Result<()> {
        let from = pcm_bytes(first);
        let until = from + pcm_bytes(length);
        let mut end = 0;
        read(&mut |time, data| {
            // As in decode, a later packet leaves silence and an overlap appends.
            let start = end.max(pcm_bytes(time.max(0)));
            end = start + data.len();
            let lo = start.max(from);
            let hi = end.min(until);
            if lo < hi {
                self.write(base + (lo - from), &data[lo - start..hi - start]);
            }
        })
    }
}

impl<const N: usize> Pages<N> {
    fn chunks(self, mut put: impl FnMut(i64, &[u8]) -> Result<()>) -> Result<()> {
        let mut pages = self.pages.into_iter();
        let mut page = Vec::new();
        for at in (0..self.length).step_by(AUDIO_CHUNK) {
            let offset = at % N;
            if offset == 0 {
                page = pages.next().unwrap_or_default();
                if !page.is_empty() {
                    page.resize(N.min(self.length - at), 0);
                }
            }
            let n = AUDIO_CHUNK.min(self.length - at);
            let pcm = if page.is_empty() { &SILENCE[..n] } else { &page[offset..offset + n] };
            put((at / BLOCK) as i64 * SECOND / RATE as i64, pcm)?;
        }
        Ok(())
    }
}

/// Writes the `clips` whole, one after another, to `out` in the first one's format, re-encoded on the
/// gpu. Tracks go together by name, silent where a clip has none of that name. Returns where each
/// clip starts in the joined one, in seconds.
pub fn join(clips: &[std::path::PathBuf], out: &Path, job: &Job) -> std::result::Result<Vec<f64>, String> {
    job.check()?;
    let ends: Vec<[(i64, i64); 1]> = clips
        .iter()
        .map(|clip| match crate::save::probe(clip) {
            // past the end the reader stops at the last frame
            Ok(probe) => Ok([(0, (probe.seconds * SECOND as f64) as i64 + SECOND)]),
            Err(e) => Err(format!("can't read {}: {e}", clip.display())),
        })
        .collect::<std::result::Result<_, _>>()?;
    let cuts: Vec<(&Path, &[(i64, i64)])> =
        clips.iter().zip(&ends).map(|(clip, end)| (clip.as_path(), &end[..])).collect();
    let (video, format, spans) = trim_video(&cuts, None, job).map_err(|e| match e.code() {
        E_ABORT => CANCELLED.to_string(),
        E_INVALIDARG => format!("{}, join clips recorded alike", e.message()),
        _ => format!("can't re-encode the video: {}", e.message()),
    })?;
    let length = spans.iter().map(|&(_, span)| pcm_bytes(span)).sum();
    let mut lanes: Vec<(String, Joined)> = Vec::new();
    let mut base = 0;
    for (clip, span) in clips.iter().zip(&spans) {
        job.check()?;
        let mut taken = Vec::new();
        walk_tracks(clip, &[], |reader, stream, name, _| {
            job.check()?;
            let lane = lanes.iter().enumerate().position(|(i, (named, _))| *named == name && !taken.contains(&i));
            let lane = lane.unwrap_or_else(|| {
                lanes.push((name, Joined { pages: Vec::new(), length }));
                lanes.len() - 1
            });
            let read = |put: &mut dyn FnMut(i64, &[u8])| read_spans(job, reader, stream, &[*span], put);
            lanes[lane].1.append(base, *span, read).map_err(unreadable)?;
            taken.push(lane);
            Ok(())
        })?;
        base += pcm_bytes(span.1);
    }
    // Read every input before encoding. Release each PCM page as the encoder consumes it.
    let mut audio = Vec::with_capacity(lanes.len());
    let mut labels = Vec::with_capacity(lanes.len());
    for (name, lane) in lanes {
        job.check()?;
        let packets = job.audio(encode_audio(job, AAC_BYTES_PER_SECOND, |put| lane.chunks(put)))?;
        audio.push(packets);
        labels.push(name);
    }
    job.check()?;
    let names: Vec<_> = labels.iter().map(String::as_str).collect();
    let mastering =
        crate::save::probe(&clips[0]).ok().and_then(|probe| probe.mastering).filter(|_| format.codec == Codec::Hdr10);
    crate::save::write_mp4(out, &video, format, &audio, &names, mastering)
        .map_err(|e| format!("can't write {}: {}", out.display(), e.message()))?;
    job.check()?;
    let starts = spans.iter().scan(0, |at, &(_, kept)| Some(std::mem::replace(at, *at + kept) as f64 / SECOND as f64));
    Ok(starts.collect())
}

pub const CANCELLED: &str = "the export was cancelled";

// room for the mp4's boxes and sample tables, a few tens of kB for a minute at 60 fps
const OVERHEAD: u64 = 200_000;

/// The video bitrate that leaves room for `audio` bits per second when `seconds` of clip has to
/// fit in `bytes`.
fn video_bitrate(bytes: u64, seconds: f64, audio: u64) -> std::result::Result<u32, String> {
    let video = (bytes.saturating_sub(OVERHEAD) as f64 * 8.0 * 0.95 / seconds) - audio as f64;
    if video < 300_000.0 {
        return Err(format!("{seconds:.0} s is too long for that size, trim it shorter or pick a bigger one"));
    }
    Ok(video as u32)
}

// bits for each pixel of each frame: under the first a smooth half rate beats a smeared full one,
// under the second a smaller sharp picture beats a big blocky one
const FLUID: f64 = 0.06;
const SHARP: f64 = 0.04;

/// The tallest picture and how many source frames make one kept frame for `bitrate` to cover a
/// `shown` picture at `fps`.
fn ladder(bitrate: u32, shown: (u32, u32), fps: u32) -> (u32, u32) {
    let density = |(width, height): (u32, u32), fps: u32| bitrate as f64 / (width as f64 * height as f64 * fps as f64);
    let step = if fps >= 50 && density(shown, fps) < FLUID { (fps / 30).max(2) } else { 1 };
    let rate = fps / step;
    let tallest = [shown.1, 1080, 720, 540, 360]
        .into_iter()
        .filter(|&height| height <= shown.1)
        .find(|&height| density(crate::capture::output_size(shown, height), rate) >= SHARP)
        .unwrap_or(shown.1.min(360));
    (tallest, step)
}

/// The left edge and width of a 9:16 window centred at `middle` across a `shown` picture, both
/// even as nv12 and p010 need.
fn window(shown: (u32, u32), middle: f64) -> (u32, u32) {
    let width = ((shown.1 as f64 * 9.0 / 16.0).round() as u32).min(shown.0) & !1;
    let left =
        (middle.clamp(0.0, 1.0) * shown.0 as f64 - width as f64 / 2.0).round().clamp(0.0, (shown.0 - width) as f64);
    (left as u32 & !1, width)
}

/// The size of the picture shown, smaller than the coded frame when the encoder padded it, as
/// hevc pads 720 rows to 736.
pub fn picture(media: &IMFMediaType) -> Result<(u32, u32)> {
    let mut area = MFVideoArea::default();
    let blob = unsafe { std::slice::from_raw_parts_mut((&raw mut area).cast(), size_of::<MFVideoArea>()) };
    match unsafe { media.GetBlob(&MF_MT_MINIMUM_DISPLAY_APERTURE, blob, None) } {
        Ok(()) if area.Area.cx > 0 && area.Area.cy > 0 => Ok((area.Area.cx as u32, area.Area.cy as u32)),
        _ => {
            let size = unsafe { media.GetUINT64(&MF_MT_FRAME_SIZE)? };
            Ok(((size >> 32) as u32, size as u32))
        }
    }
}

/// Feed one tenth of a second at a time to the encoder. A single track can be
/// borrowed directly. For a mix, clamp only after adding every track.
fn audio_chunks(parts: &[&[u8]], mixed: &mut Vec<u8>, mut put: impl FnMut(i64, &[u8]) -> Result<()>) -> Result<()> {
    fn clamped(value: i32) -> [u8; 2] {
        (value.clamp(i16::MIN as i32, i16::MAX as i32) as i16).to_le_bytes()
    }

    // The usual game, desktop, voice and microphone tracks span the whole cut.
    // Sum their samples together, without a second buffer of running totals.
    fn direct<const N: usize>(parts: [&[u8]; N], at: usize, mixed: &mut [u8]) {
        let end = at + mixed.len();
        let lanes = parts.map(|part| part[at..end].as_chunks::<2>().0);
        for (i, out) in mixed.as_chunks_mut::<2>().0.iter_mut().enumerate() {
            *out = clamped(lanes.iter().map(|lane| i16::from_le_bytes(lane[i]) as i32).sum());
        }
    }

    // More lanes or an uneven tail: add in track order, treating missing samples
    // as silence. Bound the scratch space rather than holding a whole chunk of i32s.
    fn general(parts: &[&[u8]], at: usize, mixed: &mut [u8]) {
        const SAMPLES: usize = 256;
        for (i, block) in mixed.as_chunks_mut::<2>().0.chunks_mut(SAMPLES).enumerate() {
            let from = at + i * SAMPLES * 2;
            let mut totals = [0i32; SAMPLES];
            let sums = &mut totals[..block.len()];
            for part in parts {
                let tail = part.get(from..).unwrap_or_default();
                for (sum, &sample) in sums.iter_mut().zip(tail.as_chunks::<2>().0) {
                    *sum += i16::from_le_bytes(sample) as i32;
                }
            }
            for (out, &value) in block.iter_mut().zip(sums.iter()) {
                *out = clamped(value);
            }
        }
    }

    let chunk = AUDIO_CHUNK;
    let pts = |at: usize| (at / BLOCK) as i64 * SECOND / RATE as i64;
    if let [pcm] = parts {
        for (i, part) in pcm.chunks(chunk).enumerate() {
            put(pts(i * chunk), part)?;
        }
        return Ok(());
    }

    let common = parts.iter().map(|part| part.len()).min().unwrap_or(0);
    let length = parts.iter().map(|part| part.len() / 2 * 2).max().unwrap_or(0);
    for at in (0..length).step_by(chunk) {
        let end = (at + chunk).min(length);
        mixed.resize(end - at, 0);
        match parts {
            [a, b] if end <= common => direct([a, b], at, mixed),
            [a, b, c] if end <= common => direct([a, b, c], at, mixed),
            [a, b, c, d] if end <= common => direct([a, b, c, d], at, mixed),
            _ => general(parts, at, mixed),
        }
        put(pts(at), mixed)?;
    }
    Ok(())
}

impl Cut {
    fn pad(&mut self) {
        for (i, page) in self.pages.iter_mut().enumerate() {
            if !page.is_empty() {
                page.resize(AUDIO_CHUNK.min(self.length - i * AUDIO_CHUNK), 0);
            }
        }
    }
}

/// Mix only lanes carrying samples on this page. Keep feeding the
/// encoder timestamped 100 ms chunks even when every lane is silent.
fn cut_chunks(parts: &[&Cut], length: usize, mut put: impl FnMut(i64, &[u8]) -> Result<()>) -> Result<()> {
    let mut active = Vec::with_capacity(parts.len());
    let mut mixed = Vec::new();
    for (i, start) in (0..length).step_by(AUDIO_CHUNK).enumerate() {
        let pts = (start / BLOCK) as i64 * SECOND / RATE as i64;
        active.clear();
        active.extend(parts.iter().filter_map(|p| p.pages.get(i)).filter(|p| !p.is_empty()).map(Vec::as_slice));
        match active.as_slice() {
            [] => put(pts, &SILENCE[..AUDIO_CHUNK.min(length - start)])?,
            [pcm] => put(pts, pcm)?,
            _ => audio_chunks(&active, &mut mixed, |_, data| put(pts, data))?,
        }
    }
    Ok(())
}

// A page stays in 16-bit PCM until a second lane contributes. From
// then on use an unclamped sum, independent of how many tracks follow.
enum MixPage {
    One(usize, Vec<u8>),
    Sum(Vec<i32>),
}

struct Mix {
    length: usize,
    pages: Vec<Option<MixPage>>,
}

impl Mix {
    fn suitable(tracks: &[usize], length: usize) -> bool {
        // Direct addition is faster on short cuts of up to four lanes.
        // Keep duplicate weighting and unusually wide lists on the old path.
        (3..=16).contains(&tracks.len())
            && (tracks.len() > 4 || length >= pcm_bytes(30 * SECOND))
            && tracks.iter().enumerate().all(|(i, t)| !tracks[..i].contains(t))
    }

    fn add(&mut self, lane: usize, mut at: usize, mut data: &[u8]) {
        while !data.is_empty() {
            let index = at / AUDIO_CHUNK;
            let offset = at % AUDIO_CHUNK;
            let (part, rest) = data.split_at(data.len().min(AUDIO_CHUNK - offset));
            data = rest;
            at += part.len();
            if silent(part) {
                continue;
            }
            if self.pages.len() <= index {
                self.pages.resize_with(index + 1, || None);
            }
            let n = AUDIO_CHUNK.min(self.length - index * AUDIO_CHUNK);
            let page = self.pages[index].get_or_insert_with(|| MixPage::One(lane, vec![0; n]));
            if let MixPage::One(first, pcm) = page {
                if lane == *first {
                    pcm[offset..offset + part.len()].copy_from_slice(part);
                    continue;
                }
                *page = MixPage::Sum(pcm.as_chunks::<2>().0.iter().map(|&v| i16::from_le_bytes(v) as i32).collect());
            }
            if let MixPage::Sum(samples) = page {
                // A split sample contributes an unsigned low byte and a
                // signed high byte, even if the decoder delivers them apart.
                let first = offset / 2;
                let odd = offset % 2;
                if odd != 0 {
                    samples[first] += (part[0] as i8 as i32) << 8;
                }
                let (pairs, tail) = part[odd..].as_chunks::<2>();
                let target = &mut samples[first + odd..];
                for (sum, &pair) in target.iter_mut().zip(pairs) {
                    *sum += i16::from_le_bytes(pair) as i32;
                }
                if let [low] = tail {
                    target[pairs.len()] += *low as i32;
                }
            }
        }
    }

    fn chunks(self, mut put: impl FnMut(i64, &[u8]) -> Result<()>) -> Result<()> {
        let mut pages = self.pages.into_iter();
        let mut pcm = Vec::new();
        for at in (0..self.length).step_by(AUDIO_CHUNK) {
            let pts = (at / BLOCK) as i64 * SECOND / RATE as i64;
            let n = AUDIO_CHUNK.min(self.length - at);
            match pages.next().flatten() {
                None => put(pts, &SILENCE[..n])?,
                Some(MixPage::One(_, part)) => put(pts, &part)?,
                Some(MixPage::Sum(values)) => {
                    pcm.resize(n, 0);
                    for (dst, &value) in pcm.as_chunks_mut::<2>().0.iter_mut().zip(&values) {
                        *dst = (value.clamp(i16::MIN as i32, i16::MAX as i32) as i16).to_le_bytes();
                    }
                    put(pts, &pcm)?;
                }
            }
        }
        Ok(())
    }
}

// Keep encoder and output order even for repeated and reordered selections.
fn encode_ready<T>(
    result: &mut Result<Vec<T>>,
    tracks: &[usize],
    decoded: usize,
    mut encode: impl FnMut(usize) -> Result<T>,
) {
    while let Ok(ready) = result {
        let index = ready.len();
        if tracks.get(index).is_none_or(|&lane| lane >= decoded) {
            break;
        }
        match encode(index) {
            Ok(packets) => ready.push(packets),
            Err(error) => *result = Err(error),
        }
    }
}

// Keep a reused lane until its last occurrence. Otherwise give the
// encoder ownership so each PCM page drops as its packets accumulate.
fn separate_chunks(
    all: &mut [(String, Cut)],
    tracks: &[usize],
    index: usize,
    put: impl FnMut(i64, &[u8]) -> Result<()>,
) -> Result<()> {
    let track = tracks[index];
    let lane = &mut all[track].1;
    if tracks[index + 1..].contains(&track) {
        cut_chunks(&[lane], lane.length, put)
    } else {
        std::mem::take(lane).chunks(put)
    }
}

fn encode_audio(
    job: &Job,
    bytes_per_second: u32,
    read: impl FnOnce(&mut dyn FnMut(i64, &[u8]) -> Result<()>) -> Result<()>,
) -> Result<Vec<Arc<Packet>>> {
    let mut encoder = Aac::at(bytes_per_second)?;
    let mut packets = Vec::new();
    read(&mut |pts, part| {
        if job.cancelled() {
            return Err(E_ABORT.into());
        }
        packets.extend(encoder.encode(pts, part)?);
        Ok(())
    })?;
    packets.extend(encoder.finish()?);
    Ok(packets.into_iter().map(Arc::new).collect())
}

/// For each range, where its first kept frame was in the source and how long its kept frames last.
type Spans = Vec<(i64, i64)>;

/// The codec, picture and frame rate of a clip's video.
fn shape(native: &IMFMediaType) -> Result<(Codec, (u32, u32), u32)> {
    let codec = match unsafe { native.GetGUID(&MF_MT_SUBTYPE)? } {
        subtype if subtype == MFVideoFormat_HEVC => Codec::Hdr10,
        _ => Codec::H264,
    };
    let rate = unsafe { native.GetUINT64(&MF_MT_FRAME_RATE)? };
    let fps = ((rate >> 32) as f64 / (rate & 0xffff_ffff).max(1) as f64).round().max(1.0) as u32;
    Ok((codec, picture(native)?, fps))
}

/// Decodes the frames of each clip's ranges on the gpu and encodes them again one after another from
/// time 0, at the first clip's bitrate and size or at most the `target` bitrate, cut to the job's
/// 9:16 window. Returns the packets, their format and what each range kept.
fn trim_video(
    cuts: &[(&Path, &[(i64, i64)])],
    target: Option<u32>,
    job: &Job,
) -> Result<(Vec<Arc<Packet>>, Format, Spans)> {
    let gpu = crate::capture::gpu()?;
    unsafe {
        let mut token = 0;
        let mut manager = None;
        MFCreateDXGIDeviceManager(&mut token, &mut manager)?;
        let manager = manager.ok_or(windows::core::Error::from(E_FAIL))?;
        manager.ResetDevice(&gpu.device, token)?;
        let mut attributes = None;
        MFCreateAttributes(&mut attributes, 2)?;
        let attributes = attributes.ok_or(windows::core::Error::from(E_FAIL))?;
        attributes.SetUnknown(&MF_SOURCE_READER_D3D_MANAGER, &manager)?;
        attributes.SetUINT32(&MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS, 1)?;
        let stream = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;
        let open = |source: &Path| -> Result<(IMFSourceReader, IMFMediaType)> {
            let reader = MFCreateSourceReaderFromURL(&HSTRING::from(source.as_os_str()), &attributes)?;
            reader.SetStreamSelection(MF_SOURCE_READER_ALL_STREAMS.0 as u32, false)?;
            reader.SetStreamSelection(stream, true)?;
            let native = reader.GetNativeMediaType(stream, 0)?;
            Ok((reader, native))
        };
        let [(source, _), ..] = cuts else { return Err(windows::core::Error::from(E_INVALIDARG)) };
        let (reader, native) = open(source)?;
        let (codec, full, fps) = shape(&native)?;
        let (left, width) = job.portrait.map_or((0, full.0), |middle| window(full, middle));
        let shown = (width, full.1);
        let bytes = std::fs::metadata(source).map_or(0, |meta| meta.len());
        let seconds = crate::save::probe(source).map_or(0.0, |probe| probe.seconds).max(1.0);
        let bitrate = native.GetUINT32(&MF_MT_AVG_BITRATE).unwrap_or((bytes as f64 * 8.0 / seconds) as u32);
        // a narrower window needs fewer bits for the same detail
        let bitrate = (bitrate as u64 * shown.0 as u64 / full.0.max(1) as u64) as u32;
        let (bitrate, (width, height), step) = match target {
            Some(most) => {
                let (tallest, step) = ladder(most, shown, fps);
                (bitrate.min(most), crate::capture::output_size(shown, tallest), step)
            }
            None => (bitrate, shown, 1),
        };
        let format = Format { width, height, fps: fps / step, bitrate, codec };

        let (subtype, texture_format, space) = match codec {
            Codec::H264 => (MFVideoFormat_NV12, DXGI_FORMAT_NV12, DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709),
            Codec::Hdr10 => (MFVideoFormat_P010, DXGI_FORMAT_P010, DXGI_COLOR_SPACE_YCBCR_STUDIO_G2084_LEFT_P2020),
        };
        let decoded = MFCreateMediaType()?;
        decoded.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        decoded.SetGUID(&MF_MT_SUBTYPE, &subtype)?;
        // the source reader's own video processor lifts pq black from 64 to 93, so the picture is
        // shrunk by one told the same color space on both sides
        let mut shrink = ((width, height) != shown)
            .then(|| Converter::new(&gpu, shown, (width, height), fps, texture_format, (space, space)))
            .transpose()?;

        let choices = crate::encode::encoders(codec, Some(gpu.adapter))?;
        let mut encoder = choices
            .iter()
            .find_map(|choice| Encoder::open(choice, &gpu.device, format, Purpose::Export).ok())
            .ok_or(windows::core::Error::new(MF_E_TOPO_CODEC_NOT_FOUND, "no encoder opened"))?;

        let desc = D3D11_TEXTURE2D_DESC {
            Width: shown.0,
            Height: shown.1,
            MipLevels: 1,
            ArraySize: 1,
            Format: texture_format,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        // the encoder may still be reading a frame when the next is decoded
        let mut targets = Vec::new();
        for _ in 0..4 {
            let mut texture = None;
            gpu.device.CreateTexture2D(&desc, None, Some(&mut texture))?;
            targets.push(texture.ok_or(windows::core::Error::from(E_FAIL))?);
        }
        // decoders pad the coded height to a multiple of 16, so only the picture is copied
        let picture = D3D11_BOX { left, top: 0, front: 0, right: left + shown.0, bottom: shown.1, back: 1 };

        let total = cuts.iter().flat_map(|(_, ranges)| *ranges).map(|(start, end)| end - start).sum::<i64>().max(1);
        let (mut packets, mut spans, mut kept, mut seen, mut done) = (Vec::new(), Vec::new(), 0i64, 0u32, 0);
        let mut opened = Some(reader);
        for &(source, ranges) in cuts {
            let reader = match opened.take() {
                Some(reader) => reader,
                None => {
                    let (reader, native) = open(source)?;
                    if shape(&native)? != (codec, full, fps) {
                        return Err(windows::core::Error::new(
                            E_INVALIDARG,
                            "the clips differ in size, frame rate or hdr",
                        ));
                    }
                    reader
                }
            };
            reader.SetCurrentMediaType(stream, None, &decoded)?;
            for &(start, end) in ranges {
                reader.SetCurrentPosition(&GUID::zeroed(), &PROPVARIANT::from(start))?;
                let (mut first, began) = (None, kept);
                loop {
                    if job.cancelled() {
                        return Err(windows::core::Error::from(E_ABORT));
                    }
                    let (mut flags, mut time, mut sample) = (0, 0, None);
                    reader.ReadSample(stream, 0, None, Some(&mut flags), Some(&mut time), Some(&mut sample))?;
                    if flags & MF_SOURCE_READERF_ENDOFSTREAM.0 as u32 != 0 || time >= end {
                        break;
                    }
                    let Some(sample) = sample.filter(|_| time >= start) else { continue };
                    seen += 1;
                    if (seen - 1) % step != 0 {
                        continue;
                    }
                    if let Some(progress) = job.progress {
                        progress((done + time - start) as f64 / total as f64);
                    }
                    let buffer = sample.GetBufferByIndex(0)?.cast::<IMFDXGIBuffer>().map_err(|_| {
                        windows::core::Error::new(MF_E_UNSUPPORTED_D3D_TYPE, "the gpu can't decode this clip")
                    })?;
                    let mut decoded = std::ptr::null_mut();
                    buffer.GetResource(&ID3D11Texture2D::IID, &mut decoded)?;
                    let decoded = ID3D11Texture2D::from_raw(decoded);
                    let target = &targets[kept as usize % targets.len()];
                    gpu.context.CopySubresourceRegion(
                        target,
                        0,
                        0,
                        0,
                        0,
                        &decoded,
                        buffer.GetSubresourceIndex()?,
                        Some(&picture),
                    );
                    let frame = match &mut shrink {
                        Some(shrink) => shrink.convert(target, shown, fps)?,
                        None => target.clone(),
                    };
                    packets.extend(encoder.encode(&frame, format.time(kept))?);
                    first.get_or_insert(time);
                    kept += 1;
                }
                spans.push((first.unwrap_or(start), format.time(kept) - format.time(began)));
                done += end - start;
            }
        }
        packets.extend(encoder.finish()?);
        Ok((packets.into_iter().map(Arc::new).collect(), format, spans))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn order(streams: &[u32], frames: &[Vec<u32>], tracks: &[Vec<u32>]) -> Vec<u32> {
        let mut seen = vec![StreamPrefix { candidates: tracks, len: 0 }; streams.len()];
        for (prefix, sizes) in seen.iter_mut().zip(frames) {
            for &size in sizes {
                prefix.push(size);
            }
        }
        in_track_order(streams, tracks, |lane| seen[lane].frames())
    }

    #[test]
    fn streams_go_back_to_their_tracks_by_frame_sizes() {
        let tracks = [vec![9, 8, 7], vec![6, 6, 6], vec![5, 4, 3]];
        let seen = [tracks[2].clone(), tracks[1].clone(), tracks[0].clone()];
        assert_eq!(order(&[1, 2, 3], &seen, &tracks), [3, 2, 1]);
        assert_eq!(order(&[1, 2], &[vec![1], vec![2]], &[]), [1, 2]);
        assert_eq!(order(&[4, 5], &[vec![1], tracks[0].clone()], &tracks), [5, 4]);
    }

    #[test]
    fn streams_match_entire_prefixes_and_claim_duplicate_tracks_in_order() {
        let tracks = [vec![6, 6, 3], vec![7, 6, 4], vec![6, 6, 4], vec![6, 6, 4]];
        let seen = [tracks[2].clone(), tracks[2].clone(), vec![6, 6, 2], tracks[0].clone()];
        assert_eq!(order(&[1, 2, 3, 4], &seen, &tracks), [4, 3, 1, 2]);

        let tracks = [vec![6, 6, 3], vec![6, 6], vec![]];
        let seen = [vec![], vec![6, 6], vec![6, 6, 3]];
        assert_eq!(order(&[1, 2, 3], &seen, &tracks), [3, 2, 1]);
    }

    #[test]
    fn individual_app_tracks_can_diverge_late_or_end_early() {
        let mut tracks = vec![vec![6; 1000]; 16];
        for (i, track) in tracks.iter_mut().enumerate() {
            track.push(100 + i as u32);
        }
        let streams: Vec<_> = (1..=16).collect();
        let mut seen: Vec<_> = tracks.iter().rev().cloned().collect();
        seen[2].pop();
        seen[11].push(7);
        let mut expected: Vec<_> = (1..=16).rev().collect();
        // Unmatched inputs take free slots in stream order.
        expected.swap(4, 13);
        assert_eq!(order(&streams, &seen, &tracks), expected);
        assert_eq!(order(&streams, &seen, &[]), streams);
    }

    #[test]
    fn tracks_are_told_apart_by_the_first_frames_that_differ() {
        assert_eq!(told_apart(&[]), 0);
        assert_eq!(told_apart(&[vec![6, 6, 6]]), 0);
        // a silent track is as good as another silent one of the same length, and one that ends early is not
        assert_eq!(told_apart(&[vec![6; 9], vec![6; 9]]), 0);
        assert_eq!(told_apart(&[vec![6; 9], vec![6; 7]]), 8);
        assert_eq!(told_apart(&[vec![6; 9], vec![]]), 1);

        let mut tracks = vec![vec![6; 900]; 5];
        tracks[0][0] = 9;
        tracks[2][40] = 7;
        tracks[4][300] = 8;
        let enough = told_apart(&tracks);
        assert_eq!(enough, 301);
        // the streams come in another order, and the two that never differ keep theirs
        let seen: Vec<_> = [4, 3, 2, 1, 0].map(|i: usize| tracks[i][..enough].to_vec()).into();
        let cut: Vec<_> = tracks.iter().map(|track| track[..enough].to_vec()).collect();
        assert_eq!(order(&[1, 2, 3, 4, 5], &seen, &cut), [5, 2, 3, 4, 1]);
    }

    #[test]
    fn a_tighter_budget_drops_the_frame_rate_and_then_the_picture() {
        let shape = |megabytes: u64, seconds: f64| {
            let bitrate = video_bitrate(megabytes * 970_000, seconds, 96_000).unwrap();
            ladder(bitrate, (1920, 1080), 60)
        };
        assert_eq!(shape(1000, 120.0), (1080, 1));
        assert_eq!(shape(100, 30.0), (1080, 1));
        assert_eq!(shape(50, 30.0), (1080, 1));
        assert_eq!(shape(20, 30.0), (1080, 2));
        assert_eq!(shape(20, 60.0), (720, 2));
        assert_eq!(shape(20, 120.0), (720, 2));
        assert_eq!(shape(20, 300.0), (360, 2));
        assert!(video_bitrate(20 * 970_000, 900.0, 96_000).is_err());
        assert_eq!(ladder(2_000_000, (1280, 720), 30), (720, 1));
        assert_eq!(ladder(1_000_000, (2560, 1440), 144), (540, 4));
    }

    #[test]
    fn kept_sound_follows_the_spans_and_pads_past_the_end_with_silence() {
        let second = RATE as usize * BLOCK;
        let pcm: Vec<u8> = (0..2 * second).map(|i| (i / second + 1) as u8).collect();
        let mut kept = Vec::new();
        append_span(&mut kept, &pcm, (SECOND, SECOND / 2));
        append_span(&mut kept, &pcm, (SECOND + SECOND / 2, SECOND));
        assert_eq!(kept.len(), second * 3 / 2);
        assert!(kept[..second].iter().all(|&b| b == 2));
        assert!(kept[second..].iter().all(|&b| b == 0));
    }

    #[test]
    fn joining_a_late_lane_keeps_earlier_silence_and_appends_only_its_span() {
        let frame = |n: i64| (n * SECOND + RATE as i64 - 1) / RATE as i64;
        let mut lane = vec![0; BLOCK * 2];
        let pcm = [[1; BLOCK], [2; BLOCK], [3; BLOCK]].concat();
        append_span(&mut lane, &pcm, (frame(1), frame(1)));
        append_span(&mut lane, &pcm, (frame(5), frame(2)));
        append_span(&mut lane, &pcm, (0, 0));
        assert_eq!(lane, [[0; BLOCK], [0; BLOCK], [2; BLOCK], [0; BLOCK], [0; BLOCK]].concat());
    }

    #[test]
    fn joined_pages_cross_boundaries_and_keep_gaps_and_overlaps_sample_exact() {
        let length = JOIN_BLOCK * 4 + BLOCK * 7;
        let mut lane = Joined { pages: Vec::new(), length };
        let base = JOIN_BLOCK * 2 - BLOCK;
        let mut expected = vec![0; length];
        let first = [[1; BLOCK], [2; BLOCK], [3; BLOCK]].concat();
        let tick = |frames: i64| (frames * SECOND + RATE as i64 - 1) / RATE as i64;
        lane.append(base, (tick(1), tick(7)), |put| {
            put(-1, &first);
            put(tick(5), &[4; BLOCK]);
            put(tick(4), &first);
            Ok(())
        })
        .unwrap();
        expected[base..base + 2 * BLOCK].copy_from_slice(&first[BLOCK..]);
        expected[base + 4 * BLOCK..base + 5 * BLOCK].fill(4);
        expected[base + 5 * BLOCK..base + 7 * BLOCK].copy_from_slice(&first[..2 * BLOCK]);
        assert!(lane.pages[0].is_empty());
        assert_eq!(lane.pages.len(), 3);

        let mut at = 0;
        lane.chunks(|pts, data| {
            assert_eq!(pts, (at / BLOCK) as i64 * SECOND / RATE as i64);
            assert_eq!(data.len(), (length - at).min(RATE as usize / 10 * BLOCK));
            assert_eq!(data, &expected[at..at + data.len()]);
            at += data.len();
            Ok(())
        })
        .unwrap();
        assert_eq!(at, length);
    }

    #[test]
    fn joined_silent_packets_stay_sparse_until_the_first_sound_in_each_page() {
        let length = 3 * JOIN_BLOCK + BLOCK;
        let mut lane = Joined { pages: Vec::new(), length };
        let zeros = vec![0; JOIN_BLOCK + BLOCK];
        lane.append(0, (0, 3 * SECOND), |put| {
            put(0, &zeros);
            Ok(())
        })
        .unwrap();
        assert_eq!(lane.pages.capacity(), 0);

        // A nonzero frame at the end of one page followed by silence on
        // the next mustn't allocate both. Keep the final partial chunk too.
        let mut packet = vec![3; BLOCK];
        packet.extend_from_slice(&zeros);
        lane.write(2 * JOIN_BLOCK - BLOCK, &packet);
        assert_eq!(lane.pages.len(), 2);
        assert!(lane.pages[0].is_empty());
        let mut at = 0;
        lane.chunks(|pts, data| {
            assert_eq!(pts, (at / BLOCK) as i64 * SECOND / RATE as i64);
            if at + data.len() == 2 * JOIN_BLOCK {
                assert!(silent(&data[..data.len() - BLOCK]));
                assert_eq!(&data[data.len() - BLOCK..], &[3; BLOCK]);
            } else {
                assert!(silent(data));
            }
            at += data.len();
            Ok(())
        })
        .unwrap();
        assert_eq!(at, length);
    }

    #[test]
    fn failed_join_read_does_not_reserve_the_whole_lane_or_stop_at_the_cut() {
        let mut lane = Joined { pages: Vec::new(), length: JOIN_BLOCK * 200 };
        let result = lane.append(0, (0, SECOND), |put| {
            put(0, &[7; 4096]);
            put(2 * SECOND, &[1; BLOCK]);
            Err(E_FAIL.into())
        });
        assert_eq!(result.unwrap_err().code(), E_FAIL);
        assert_eq!(lane.pages.len(), 1);
        assert_eq!(lane.pages[0], [7; 4096]);
        assert!(lane.pages[0].capacity() <= JOIN_BLOCK);
        let error = lane.chunks(|_, _| Err(E_ABORT.into())).unwrap_err();
        assert_eq!(error.code(), E_ABORT);
    }

    #[test]
    fn cut_audio_avoids_doubling_past_the_end() {
        let span = SECOND / 10;
        let kept = kept_samples(&[(0, 9 * span)], |put| {
            let packet = vec![42; pcm_bytes(span)];
            for i in 0..9 {
                put(i * span, &packet);
            }
            Ok(())
        })
        .unwrap();
        assert_eq!(kept.pages.iter().map(Vec::len).sum::<usize>(), pcm_bytes(9 * span));
        assert!(kept.pages.iter().flatten().all(|&b| b == 42));
        assert!(kept.pages.iter().map(Vec::capacity).sum::<usize>() < 10 * pcm_bytes(span));

        // Don't preallocate an entire long cut for a short or failed decode.
        let short = kept_samples(&[(0, 60 * SECOND)], |put| {
            put(0, &[7; 1024]);
            Ok(())
        })
        .unwrap();
        assert_eq!(short.pages[0].len(), 1024);
        assert!(short.pages.iter().map(Vec::capacity).sum::<usize>() < pcm_bytes(SECOND));
    }

    #[test]
    fn cut_audio_matches_full_decode_across_gaps_repeats_and_overlaps() {
        let frame = |n: i64| (n * SECOND + RATE as i64 - 1) / RATE as i64;
        let cuts = [(frame(7), frame(4)), (0, frame(8)), (frame(2), frame(3)), (0, frame(8))];
        let mut kept = kept_samples(&cuts, |put| {
            put(-1, &[1; BLOCK * 3]);
            put(frame(2), &[2; BLOCK * 2]);
            put(frame(7), &[3; BLOCK * 2]);
            Ok(())
        })
        .unwrap();
        let full = [&[1; BLOCK * 3][..], &[2; BLOCK * 2], &[0; BLOCK * 2], &[3; BLOCK * 2]].concat();
        kept.pad();
        let mut expected = Vec::new();
        for span in cuts {
            append_span(&mut expected, &full, span);
        }
        assert_eq!(kept.pages.concat(), expected);
        let late = kept_samples(&[(0, frame(1))], |put| {
            put(0, &[1; BLOCK * 3]);
            Err(E_FAIL.into())
        });
        assert_eq!(late.unwrap_err().code(), E_FAIL);
    }

    #[cfg(windows)]
    #[test]
    fn separate_tracks_can_encode_while_the_source_reader_stays_open() {
        use windows::Win32::System::Com::{CoInitializeEx, COINIT_MULTITHREADED};

        let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        unsafe { MFStartup(MF_VERSION, MFSTARTUP_FULL) }.unwrap();
        let dir = std::env::temp_dir().join(format!("clip-aac-lanes-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let source = dir.join("tones.mp4");
        // A 64x64 black H.264 keyframe (SPS, PPS, IDR), so the real MP4
        // source and two AAC transforms need neither a GPU nor a capture.
        let black = [
            0, 0, 0, 1, 103, 66, 192, 10, 220, 66, 108, 4, 64, 0, 0, 3, 0, 64, 0, 0, 15, 3, 196, 137, 224, 0, 0, 0, 1,
            104, 206, 15, 200, 0, 0, 1, 101, 136, 132, 58, 38, 40, 0, 9, 2, 201, 201, 201, 215, 93, 117, 215, 93, 117,
            215, 93, 117, 224,
        ];
        let format = Format { width: 64, height: 64, fps: 30, bitrate: 300_000, codec: Codec::H264 };
        let video: Vec<_> = (0..60)
            .map(|i| {
                Arc::new(Packet { pts: format.time(i), duration: format.frame(), key: true, data: black.to_vec() })
            })
            .collect();
        let tones = [crate::tone(440.0).unwrap(), crate::tone(660.0).unwrap()];
        crate::save::write_mp4(&source, &video, format, &tones, &["low", "high"], None).unwrap();

        let mut encoded = Vec::new();
        walk_tracks(&source, &[0, 1], |reader, stream, name, selected| {
            assert!(selected);
            let lane = kept_samples(&[(0, 2 * SECOND)], |put| each_sample(reader, stream, put)).unwrap();
            let packets = encode_audio(&Job::default(), AAC_BYTES_PER_SECOND, |put| lane.chunks(put)).unwrap();
            assert!(packets.len() >= 90);
            encoded.push((name, packets));
            Ok(())
        })
        .unwrap();
        assert_eq!(encoded.len(), 2);
        assert_eq!((&*encoded[0].0, &*encoded[1].0), ("low", "high"));
        assert!(encoded[0].1.iter().zip(&encoded[1].1).any(|(a, b)| a.data != b.data));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn cancellation_stops_the_next_aac_chunk() {
        use windows::Win32::System::Com::{CoInitializeEx, COINIT_MULTITHREADED};

        let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        unsafe { MFStartup(MF_VERSION, MFSTARTUP_FULL) }.unwrap();
        let flag = AtomicBool::new(false);
        let job = Job { cancel: Some(&flag), ..Default::default() };
        let mut sent = 0;
        let result = encode_audio(&job, AAC_BYTES_PER_SECOND, |put| {
            for i in 0..10 {
                put(i * SECOND / 10, SILENCE)?;
                sent += 1;
                flag.store(true, Ordering::Relaxed);
            }
            Ok(())
        });
        assert_eq!(sent, 1);
        assert_eq!(result.as_ref().err().map(|e| e.code()), Some(E_ABORT));
        assert_eq!(job.audio(result).err().as_deref(), Some(CANCELLED));
    }

    #[test]
    fn cancelled_jobs_stop_even_without_a_video_frame() {
        let flag = AtomicBool::new(true);
        let job = Job { cancel: Some(&flag), ..Default::default() };
        let missing = Path::new("");
        assert_eq!(trim(missing, missing, &[], &[], false, &job).unwrap_err(), CANCELLED);
        assert_eq!(join(&[missing.to_owned()], missing, &job).unwrap_err(), CANCELLED);
        assert_eq!(job.audio::<()>(Err(E_ABORT.into())).unwrap_err(), CANCELLED);
        flag.store(false, Ordering::Relaxed);
        assert!(job.check().is_ok());
    }

    #[test]
    fn short_direct_mixes_and_repeated_lanes_keep_the_original_path() {
        let half_minute = pcm_bytes(30 * SECOND);
        assert!(Mix::suitable(&[2, 0, 1], half_minute));
        assert!(Mix::suitable(&[4, 0, 1, 2, 3], BLOCK));
        assert!(!Mix::suitable(&[1, 2, 0, 3], half_minute - BLOCK));
        assert!(!Mix::suitable(&[1, 2, 0, 1], half_minute));
        assert!(!Mix::suitable(&[0, 1], half_minute));
    }

    #[test]
    fn a_wide_mix_promotes_only_overlap_and_clamps_once_after_split_samples() {
        let length = 2 * AUDIO_CHUNK + BLOCK;
        let mut sum = Mix { length, pages: Vec::new() };
        let stereo = |v: i16| [v, -v].map(i16::to_le_bytes).concat();
        sum.add(0, length - BLOCK, &stereo(1));
        sum.add(0, AUDIO_CHUNK - BLOCK, &stereo(30_000));
        sum.add(1, AUDIO_CHUNK - BLOCK, &stereo(20_000));
        sum.add(1, AUDIO_CHUNK, &[0; BLOCK]);
        let negative = stereo(-25_000);
        sum.add(2, AUDIO_CHUNK - BLOCK, &negative[..1]);
        sum.add(2, AUDIO_CHUNK - BLOCK + 1, &negative[1..3]);
        sum.add(2, AUDIO_CHUNK - 1, &negative[3..]);
        assert!(matches!(sum.pages[0], Some(MixPage::Sum(_))));
        assert!(sum.pages[1].is_none());
        assert!(matches!(sum.pages[2], Some(MixPage::One(0, _))));
        let mut count = 0;
        sum.chunks(|pts, data| {
            assert_eq!(pts, count * SECOND / 10);
            match count {
                0 => {
                    assert!(silent(&data[..AUDIO_CHUNK - BLOCK]));
                    assert_eq!(&data[AUDIO_CHUNK - BLOCK..], stereo(25_000));
                }
                1 => assert_eq!(data, SILENCE),
                2 => assert_eq!(data, stereo(1)),
                _ => panic!("extra chunk"),
            }
            count += 1;
            Ok(())
        })
        .unwrap();
        assert_eq!(count, 3);
    }

    #[test]
    fn separate_encodes_wait_only_for_the_next_selected_lane_and_stop_on_error() {
        let tracks = [1, 0, 1, 3];
        let mut audio = Ok(Vec::new());
        for (decoded, expected) in [(1, 0), (2, 3), (3, 3), (4, 4)] {
            encode_ready(&mut audio, &tracks, decoded, |i| Ok(tracks[i]));
            assert_eq!(audio.as_deref().unwrap(), &tracks[..expected]);
        }
        let mut failed = Ok(Vec::new());
        encode_ready(&mut failed, &tracks, 2, |i| if i == 1 { Err(E_FAIL.into()) } else { Ok(i) });
        encode_ready(&mut failed, &tracks, 4, |_| panic!("encoded after failure"));
        assert_eq!(failed.unwrap_err().code(), E_FAIL);
    }

    #[test]
    fn separate_exports_consume_pcm_only_on_the_final_use_of_each_lane() {
        let length = 2 * AUDIO_CHUNK + BLOCK;
        let lane = |value| {
            let mut lane = Cut { pages: Vec::new(), length };
            lane.write(0, &[value; BLOCK]);
            lane.write(length - BLOCK, &[value; BLOCK]);
            lane.pad();
            (value.to_string(), lane)
        };
        let mut all = [lane(1), lane(2)];
        let tracks = [1, 0, 1];
        for (index, &track) in tracks.iter().enumerate() {
            let mut chunks = 0;
            separate_chunks(&mut all, &tracks, index, |pts, part| {
                assert_eq!(pts, chunks * SECOND / 10);
                assert_eq!(part.len(), if chunks == 2 { BLOCK } else { AUDIO_CHUNK });
                let value = if chunks == 1 { 0 } else { track as u8 + 1 };
                assert_eq!(&part[..BLOCK], &[value; BLOCK]);
                assert!(silent(&part[BLOCK..]));
                chunks += 1;
                Ok(())
            })
            .unwrap();
            assert_eq!(chunks, 3);
            assert_eq!(all[track].1.pages.is_empty(), index != 0);
        }
        assert_eq!((&*all[0].0, &*all[1].0), ("1", "2"));
        let error = separate_chunks(&mut [lane(1)], &[0], 0, |_, _| Err(E_ABORT.into())).unwrap_err();
        assert_eq!(error.code(), E_ABORT);
    }

    #[test]
    fn speech_after_a_long_gap_keeps_only_the_pages_with_sound() {
        let mut voice = kept_samples(&[(0, 60 * SECOND)], |put| {
            put(0, &[1; BLOCK]);
            put(59 * SECOND, &[2; BLOCK]);
            Ok(())
        })
        .unwrap();
        voice.pad();
        assert_eq!(voice.pages.iter().map(Vec::capacity).sum::<usize>(), 2 * AUDIO_CHUNK);
        let mut chunks = 0;
        cut_chunks(&[&voice], voice.length, |pts, data| {
            assert_eq!(pts, chunks * SECOND / 10);
            let value = match chunks {
                0 => 1,
                590 => 2,
                _ => 0,
            };
            assert_eq!(data.len(), AUDIO_CHUNK);
            assert_eq!(&data[..BLOCK], &[value; BLOCK]);
            assert!(silent(&data[BLOCK..]));
            chunks += 1;
            Ok(())
        })
        .unwrap();
        assert_eq!(chunks, 600);
    }

    #[test]
    fn silent_cuts_store_no_pcm_but_keep_their_full_duration() {
        let spans = [(0, 60 * SECOND)];
        let silent = kept_samples(&spans, |put| {
            let packet = [0; 4096];
            for _ in 0..3000 {
                put(0, &packet);
            }
            Ok(())
        })
        .unwrap();
        assert_eq!(silent.pages.capacity(), 0);
        let length = 2 * AUDIO_CHUNK + BLOCK;
        for parts in [&[&silent][..], &[&silent, &silent][..]] {
            let mut chunks = 0;
            cut_chunks(parts, length, |pts, data| {
                assert_eq!(pts, chunks * SECOND / 10);
                assert_eq!(data.len(), if chunks < 2 { AUDIO_CHUNK } else { BLOCK });
                assert!(data.iter().all(|&b| b == 0));
                chunks += 1;
                Ok(())
            })
            .unwrap();
            assert_eq!(chunks, 3);
            let error = cut_chunks(parts, length, |_, _| Err(E_ABORT.into())).unwrap_err();
            assert_eq!(error.code(), E_ABORT);
        }
    }

    #[test]
    fn short_and_muted_tails_keep_their_chunk_boundaries_and_timestamps() {
        let span = 5 * SECOND / 10 + SECOND / 100;
        let length = pcm_bytes(span);
        let mut lane = kept_samples(&[(0, span)], |put| {
            put(0, &[17; BLOCK]);
            for _ in 0..6 {
                put(0, SILENCE);
            }
            Ok(())
        })
        .unwrap();
        assert_eq!(lane.pages[0].len(), BLOCK);
        lane.pad();
        assert_eq!(lane.pages.len(), 1);
        assert_eq!(lane.pages[0].len(), AUDIO_CHUNK);
        let mute = Cut { pages: Vec::new(), length };
        let mut other = Cut { pages: Vec::new(), length };
        other.write(0, &vec![3; 2 * AUDIO_CHUNK]);
        other.pad();
        let mut chunks = 0;
        cut_chunks(&[&lane, &mute, &other], length, |pts, data| {
            assert_eq!(pts, chunks * SECOND / 10);
            assert_eq!(data.len(), if chunks == 5 { AUDIO_CHUNK / 10 } else { AUDIO_CHUNK });
            match chunks {
                0 => {
                    assert_eq!(&data[..BLOCK], &[20; BLOCK]);
                    assert_eq!(&data[BLOCK..], &other.pages[0][BLOCK..AUDIO_CHUNK]);
                }
                1 => assert_eq!(data, &other.pages[1][..AUDIO_CHUNK]),
                _ => assert!(silent(data)),
            }
            chunks += 1;
            Ok(())
        })
        .unwrap();
        assert_eq!(chunks, 6);
        let result =
            cut_chunks(
                &[&lane, &other],
                length,
                |pts, _| {
                    if pts == SECOND / 10 {
                        Err(E_ABORT.into())
                    } else {
                        Ok(())
                    }
                },
            );
        assert_eq!(result.unwrap_err().code(), E_ABORT);
    }

    #[test]
    fn silence_before_sound_preserves_cut_order_and_does_not_change_the_mix() {
        let step = SECOND / 10;
        let cuts = [(step, step), (0, 2 * step), (step, step)];
        let mut lane = kept_samples(&cuts, |put| {
            put(0, &vec![0; AUDIO_CHUNK]);
            put(step, &vec![31; AUDIO_CHUNK]);
            Ok(())
        })
        .unwrap();
        let mut expected = vec![31; AUDIO_CHUNK * 4];
        expected[AUDIO_CHUNK..2 * AUDIO_CHUNK].fill(0);
        lane.pad();
        let mute = Cut { pages: Vec::new(), length: lane.length };
        let mut mixed = Vec::new();
        cut_chunks(&[&mute, &lane, &mute], lane.length, |_, part| {
            mixed.extend_from_slice(part);
            Ok(())
        })
        .unwrap();
        assert_eq!(mixed, expected);
    }

    #[test]
    fn a_mix_adds_the_tracks_and_clamps() {
        let pcm = |samples: &[i16]| samples.iter().flat_map(|s| s.to_le_bytes()).collect::<Vec<u8>>();
        let mut mixed = Vec::new();
        audio_chunks(&[&pcm(&[100, 30000, -30000]), &pcm(&[-50, 30000])], &mut Vec::new(), |_, part| {
            mixed.extend_from_slice(part);
            Ok(())
        })
        .unwrap();
        assert_eq!(mixed, pcm(&[50, i16::MAX, -30000]));
    }

    #[test]
    fn mixed_chunks_clamp_after_all_tracks_and_keep_the_final_timestamp() {
        let chunk = RATE as usize / 10 * BLOCK;
        let mut a = vec![0; chunk + BLOCK];
        let mut b = a.clone();
        let mut c = a.clone();
        for (samples, value) in [(&mut a, 30000i16), (&mut b, 30000), (&mut c, -28000)] {
            samples[chunk - 2..chunk].copy_from_slice(&value.to_le_bytes());
        }
        a[chunk..chunk + 2].copy_from_slice(&i16::MIN.to_le_bytes());
        b[chunk..chunk + 2].copy_from_slice(&(-1i16).to_le_bytes());
        let mut calls = Vec::new();
        audio_chunks(&[&a, &b, &c], &mut Vec::new(), |pts, data| {
            calls.push((pts, data.to_vec()));
            Ok(())
        })
        .unwrap();
        assert_eq!(calls.len(), 2);
        assert_eq!((calls[0].0, calls[0].1.len()), (0, chunk));
        assert_eq!(&calls[0].1[chunk - 2..], &32000i16.to_le_bytes());
        assert_eq!(calls[1].0, SECOND / 10);
        assert_eq!(calls[1].1, [0, 128, 0, 0]);
    }

    #[test]
    fn mixed_chunks_clamp_once_across_overlap_and_uneven_tails() {
        let stereo = |left: i16, right: i16| [left.to_le_bytes(), right.to_le_bytes()].concat();
        let lane = |value: i16| stereo(value, -value).repeat(2 * AUDIO_CHUNK / BLOCK + 1);
        let (a, b, c, d) = (lane(30000), lane(30000), lane(-28000), lane(-31000));
        let parts = [a.as_slice(), b.as_slice(), c.as_slice(), &d[..AUDIO_CHUNK]];
        let clipped = stereo(i16::MAX, i16::MIN);
        let three = stereo(32000, -32000);
        for (n, first, second) in [(2, &clipped, &clipped), (3, &three, &three), (4, &stereo(1000, -1000), &three)] {
            let mut calls = 0;
            let result = audio_chunks(&parts[..n], &mut Vec::new(), |pts, bytes| {
                calls += 1;
                let expected = if calls == 1 { first } else { second };
                assert_eq!(pts, (calls - 1) * SECOND / 10);
                assert_eq!(bytes, expected.repeat(AUDIO_CHUNK / BLOCK));
                if calls == 2 {
                    Err(E_FAIL.into())
                } else {
                    Ok(())
                }
            });
            assert_eq!(result.unwrap_err().code(), E_FAIL);
            assert_eq!(calls, 2);
        }
    }

    #[test]
    fn audio_chunks_borrow_unmixed_pcm_and_stop_on_encoder_error() {
        let pcm = vec![1; RATE as usize * BLOCK];
        let mut count = 0;
        let result = audio_chunks(&[&pcm], &mut Vec::new(), |pts, data| {
            count += 1;
            assert_eq!(pts, 0);
            assert_eq!(data.as_ptr(), pcm.as_ptr());
            Err(E_FAIL.into())
        });
        assert_eq!(result.unwrap_err().code(), E_FAIL);
        assert_eq!(count, 1);
    }

    #[test]
    fn the_portrait_window_is_even_and_stays_on_the_picture() {
        assert_eq!(window((1920, 1080), 0.5), (656, 608));
        assert_eq!(window((1920, 1080), 0.0), (0, 608));
        assert_eq!(window((1920, 1080), 1.0), (1312, 608));
        assert_eq!(window((1920, 1080), 0.71), (1058, 608));
        assert_eq!(window((2560, 1440), 0.5), (874, 810));
        assert_eq!(window((600, 1080), 0.5), (0, 600));
    }
}
