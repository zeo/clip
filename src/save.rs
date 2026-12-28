use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap};
use std::fs::OpenOptions;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use windows::core::{Error, Result, GUID, HSTRING};
use windows::Win32::Media::MediaFoundation::*;

use crate::audio::Aac;
use crate::encode::{describe, is_hevc_parameter_set, nal_units, parameter_sets, Codec, Format};
use crate::hdr::Mastering;
use crate::ring::{load, Held, Packet};

/// Writes already encoded packets to an MP4 without re-encoding: the video, then one AAC track per
/// audio lane cut to the video's span and titled with its name, and for hdr10 the screen it was
/// mastered on. The file appears under its final name only once it is complete.
pub fn write_mp4(
    path: &Path,
    packets: &[Arc<Packet>],
    format: Format,
    audio: &[Vec<Arc<Packet>>],
    names: &[&str],
    mastering: Option<Mastering>,
) -> Result<()> {
    let first = packets.first().filter(|p| p.key).ok_or_else(no_keyframe)?;
    let end = packets.iter().map(|p| p.pts + p.duration).max().unwrap_or(first.pts);
    let lanes = clip_lanes(audio, first.pts, end, |p| p.pts);
    let writer = Writer::open(path, first, format, lanes.len(), false)?;
    // The encoder's packets are already resident: borrow them directly, including
    // each stretch of sound, rather than making a second index of the whole clip.
    stretches(packets, lanes, |p| p.pts, Ok, |video, sound| writer.write_media(video.iter().map(Ok), sound))?;
    writer.finish(names, mastering)
}

/// [`write_mp4`] for packets a ring may hold on disk, read back a stretch at a time so a buffer of
/// hours never has to fit in memory.
pub fn write_held(
    path: &Path,
    packets: &[Held],
    format: Format,
    audio: &[Vec<Held>],
    names: &[&str],
    mastering: Option<Mastering>,
) -> Result<()> {
    let io = |e: std::io::Error| windows::core::Error::new(E_READ, e.to_string());
    let first = packets.first().filter(|p| p.key).ok_or_else(no_keyframe)?;
    let end = packets.iter().map(|p| p.pts + p.duration).max().unwrap_or(first.pts);
    let lanes = clip_lanes(audio, first.pts, end, |p| p.pts);
    let writer = Writer::open(path, &*first.load().map_err(io)?, format, lanes.len(), false)?;
    stretches(
        packets,
        lanes,
        |p| p.pts,
        |lane| load(lane).map_err(io),
        |video, sound| writer.write_media(video.iter().map(|p| p.load().map_err(io)), sound),
    )?;
    writer.finish(names, mastering)
}

fn no_keyframe() -> Error {
    Error::new(MF_E_INVALIDREQUEST, "a clip has to start on a keyframe")
}

fn clip_lanes<T>(audio: &[Vec<T>], start: i64, end: i64, pts: impl Fn(&T) -> i64) -> Vec<&[T]> {
    audio
        .iter()
        .map(|lane| &lane[lane.partition_point(|p| pts(p) < start)..lane.partition_point(|p| pts(p) < end)])
        .collect()
}

fn stretches<'a, T, A>(
    packets: &'a [T],
    mut lanes: Vec<&'a [T]>,
    pts: impl Fn(&T) -> i64,
    read: impl Fn(&'a [T]) -> Result<A>,
    mut write: impl FnMut(&'a [T], &[A]) -> Result<()>,
) -> Result<()> {
    let mut stretches = packets.chunks(STRETCH).peekable();
    while let Some(stretch) = stretches.next() {
        // Sound only up to the stretch's newest frame, the rest goes with the next one.
        let upto = match stretches.peek() {
            Some(_) => stretch.iter().map(&pts).max().unwrap_or(i64::MAX),
            None => i64::MAX,
        };
        let sound = lanes
            .iter_mut()
            .map(|lane| {
                let (now, rest) = lane.split_at(lane.partition_point(|p| pts(p) <= upto));
                *lane = rest;
                read(now)
            })
            .collect::<Result<Vec<_>>>()?;
        write(stretch, &sound)?;
    }
    Ok(())
}

/// Video frames per batch of sound, about 10 s at 60 fps. Video itself loads one frame at a time.
const STRETCH: usize = 600;

const E_RENAME: windows::core::HRESULT = windows::core::HRESULT(0x8007_0050_u32 as i32);
const E_LABEL: windows::core::HRESULT = windows::core::HRESULT(0x8007_000D_u32 as i32);
const E_READ: windows::core::HRESULT = windows::core::HRESULT(0x8007_001E_u32 as i32);
const E_WRITE: windows::core::HRESULT = windows::core::HRESULT(0x8007_001D_u32 as i32);

/// An MP4 written a stretch at a time under a .part name, which a writer dropped unfinished deletes.
pub struct Writer {
    sink: Option<Sink>,
    fragments: bool,
    base: i64,
    path: PathBuf,
    partial: PathBuf,
}

enum Sink {
    Media { sink: IMFSinkWriter, video: u32, lanes: Vec<u32> },
    Own(Fragments),
}

impl Writer {
    /// Opens a file for video starting on the keyframe `first`, with `lanes` audio tracks. With
    /// `fragments` it goes down in fragments that a crash leaves playable, see [`recover`]. Media
    /// foundation's fragmented sink refuses hevc, so clip writes those fragments itself.
    pub fn open(path: &Path, first: &Packet, format: Format, lanes: usize, fragments: bool) -> Result<Self> {
        let named = |end: &str| {
            let mut name = path.as_os_str().to_owned();
            name.push(end);
            PathBuf::from(name)
        };
        let partial = named(crate::library::PART);
        let container = match fragments {
            true => MFTranscodeContainerType_FMPEG4,
            false => MFTranscodeContainerType_MPEG4,
        };
        let sink = match (fragments, format.codec) {
            (true, Codec::Hdr10) => {
                let head = named(&format!(".head{}", crate::library::PART));
                Sink::Own(Fragments::open(&partial, &head, first, format, lanes)?)
            }
            _ => {
                let (sink, video, lanes) = media(&partial, first, format, lanes, container)?;
                Sink::Media { sink, video, lanes }
            }
        };
        Ok(Self { sink: Some(sink), fragments, base: first.pts, path: path.into(), partial })
    }

    /// Writes video packets in decode order with each lane's sound, interleaved by time so players
    /// never wait on one track to reach another.
    pub fn write(&mut self, packets: &[Arc<Packet>], audio: &[Vec<Arc<Packet>>]) -> Result<()> {
        if let Some(Sink::Own(own)) = self.sink.as_mut() {
            return own.write(packets, audio, self.base).map_err(|e| Error::new(E_WRITE, e.to_string()));
        }
        self.write_media(packets.iter().map(Ok), audio)
    }

    /// The sink copies each packet before taking the next one. Disk-backed saves can load
    /// just one video frame at a time, keeping the same audio batches as in-memory recordings.
    fn write_media<P: AsRef<Packet>>(
        &self,
        packets: impl Iterator<Item = Result<P>>,
        audio: &[impl AsRef<[Arc<Packet>]>],
    ) -> Result<()> {
        let base = self.base;
        let Some(Sink::Media { sink, video, lanes }) = &self.sink else { unreachable!("media sink") };
        interleave(*video, packets, lanes, audio, base, |stream, p| unsafe { write_sample(sink, stream, p, base) })
    }

    /// Leaves the track names and the hdr10 screen beside a fragmented file, where [`recover`]
    /// finds them after a crash.
    pub fn keep(&self, names: &[String], mastering: Option<Mastering>) {
        if self.fragments {
            // drives without alternate streams, like exfat ones, recover recordings without them
            let _ = std::fs::write(beside(&self.partial, NAMES), names.join("\n"));
            if let Some(m) = mastering {
                let _ = std::fs::write(beside(&self.partial, SCREEN), [mdcv(m), clli(m)].concat());
            }
        }
    }

    /// Closes the file, names its tracks, and moves it to its final name.
    pub fn finish(mut self, names: &[&str], mastering: Option<Mastering>) -> Result<()> {
        let closed = match self.sink.take().expect("open until finished") {
            Sink::Media { sink, .. } => unsafe { sink.Finalize() },
            Sink::Own(mut own) => own.flush().map_err(|e| Error::new(E_WRITE, e.to_string())),
        };
        closed
            .and_then(|()| match self.fragments {
                true => defragment(&self.partial).map_err(|e| Error::new(E_LABEL, e.to_string())),
                false => Ok(()),
            })
            .and_then(|()| label(&self.partial, names, mastering).map_err(|e| Error::new(E_LABEL, e.to_string())))
            .and_then(|()| {
                for kept in [NAMES, SCREEN] {
                    let _ = std::fs::remove_file(beside(&self.partial, kept));
                }
                std::fs::rename(&self.partial, &self.path).map_err(|e| Error::new(E_RENAME, e.to_string()))
            })
    }
}

/// Merge ordered audio lanes directly. Equal timestamps keep their original
/// lane order, as in the stable sort used for out-of-order audio.
fn interleave<P: AsRef<Packet>>(
    video: u32,
    packets: impl Iterator<Item = Result<P>>,
    lanes: &[u32],
    audio: &[impl AsRef<[Arc<Packet>]>],
    base: i64,
    write: impl FnMut(u32, &Packet) -> Result<()>,
) -> Result<()> {
    let lanes = lanes.iter().copied().zip(audio.iter().map(AsRef::as_ref));
    if !lanes.clone().all(|(_, lane)| lane.is_sorted_by_key(|p| p.pts)) {
        let mut sound: Vec<(u32, &Packet)> = Vec::new();
        for (id, lane) in lanes {
            sound.extend(lane.iter().filter(|p| p.pts >= base).map(|p| (id, &**p)));
        }
        sound.sort_by_key(|(_, p)| p.pts);
        return merge(video, packets, sound.into_iter(), write);
    }

    let mut lanes = lanes.map(|(id, lane)| (id, &lane[lane.partition_point(|p| p.pts < base)..]));
    if lanes.len() <= 2 {
        let mut left = lanes.next().unwrap_or((0, &[]));
        let mut right = lanes.next().unwrap_or((0, &[]));
        let sound = std::iter::from_fn(|| {
            let (id, lane) = match (left.1.first(), right.1.first()) {
                (Some(x), Some(y)) if x.pts > y.pts => &mut right,
                (Some(_), _) => &mut left,
                _ => &mut right,
            };
            Some((*id, lane.split_off_first()?.as_ref()))
        });
        return merge(video, packets, sound, write);
    }

    // Only the next timestamp per lane needs sorting. Break ties by
    // position rather than stream id, as in the stable sort above.
    let mut lanes: Vec<_> = lanes.filter(|(_, lane)| !lane.is_empty()).collect();
    let mut heads: BinaryHeap<_> = lanes.iter().enumerate().map(|(i, (_, lane))| Reverse((lane[0].pts, i))).collect();
    let sound = std::iter::from_fn(|| {
        let mut first = heads.peek_mut()?;
        let Reverse((_, i)) = *first;
        let (id, lane) = &mut lanes[i];
        let packet = lane.split_off_first().expect("only nonempty lanes are queued");
        if let Some(next) = lane.first() {
            *first = Reverse((next.pts, i));
        } else {
            std::collections::binary_heap::PeekMut::pop(first);
        }
        Some((*id, packet.as_ref()))
    });
    merge(video, packets, sound, write)
}

/// Load in decode order and release each frame before reading another.
fn merge<'a, P: AsRef<Packet>>(
    video: u32,
    packets: impl Iterator<Item = Result<P>>,
    sound: impl Iterator<Item = (u32, &'a Packet)>,
    mut write: impl FnMut(u32, &Packet) -> Result<()>,
) -> Result<()> {
    let mut sound = sound.peekable();
    for loaded in packets {
        let loaded = loaded?;
        let packet = loaded.as_ref();
        while let Some((lane, p)) = sound.next_if(|(_, p)| p.pts <= packet.pts) {
            write(lane, p)?;
        }
        write(video, packet)?;
    }
    sound.try_for_each(|(lane, p)| write(lane, p))
}

/// Media foundation's sink writer on `partial`, with the video and `lanes` aac streams set up.
fn media(
    partial: &Path,
    first: &Packet,
    format: Format,
    lanes: usize,
    container: GUID,
) -> Result<(IMFSinkWriter, u32, Vec<u32>)> {
    unsafe {
        let mut attributes = None;
        MFCreateAttributes(&mut attributes, 2)?;
        let attributes = attributes.expect("created");
        // the container comes from this attribute, so the part extension is fine
        attributes.SetGUID(&MF_TRANSCODE_CONTAINERTYPE, &container)?;
        attributes.SetUINT32(&MF_READWRITE_DISABLE_CONVERTERS, 1)?;
        let sink = MFCreateSinkWriterFromURL(&HSTRING::from(partial.as_os_str()), None, &attributes)?;
        let video = MFCreateMediaType()?;
        video.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        video.SetGUID(&MF_MT_SUBTYPE, &format.codec.subtype())?;
        video.SetUINT32(&MF_MT_AVG_BITRATE, format.bitrate)?;
        describe(&video, format)?;
        let headers = parameter_sets(format.codec, &first.data);
        if !headers.is_empty() {
            video.SetBlob(&MF_MT_MPEG_SEQUENCE_HEADER, &headers)?;
        }
        let stream = sink.AddStream(&video)?;
        sink.SetInputMediaType(stream, &video, None)?;
        let mut streams = Vec::new();
        if lanes > 0 {
            let aac = Aac::new()?.output_type()?;
            for _ in 0..lanes {
                let lane = sink.AddStream(&aac)?;
                sink.SetInputMediaType(lane, &aac, None)?;
                streams.push(lane);
            }
        }
        sink.BeginWriting()?;
        Ok((sink, stream, streams))
    }
}

/// A fragmented mp4 clip writes itself: a moov with no samples, then a moof and mdat per write
/// holding every track's new samples, laid out the way [`plain`] reads them back.
struct Fragments {
    file: std::fs::File,
    sequence: u32,
    /// the video, then the lanes
    tracks: Vec<Track>,
}

struct Track {
    id: u32,
    /// media time units per second, from the track's mdhd
    scale: u64,
    /// media time of the next sample
    decoded: u64,
    /// the newest sample, written once the next one tells its duration
    held: Option<Pending<Vec<u8>>>,
}

struct Pending<T> {
    pts: i64,
    duration: i64,
    key: bool,
    data: T,
}

impl<T> Pending<T> {
    fn map<U>(self, convert: impl FnOnce(T) -> U) -> Pending<U> {
        Pending { pts: self.pts, duration: self.duration, key: self.key, data: convert(self.data) }
    }
}

type Run<'a> = Vec<(Pending<Payload<'a>>, u32)>;

/// Only the last sample of a track outlives a write. The others borrow the encoder's
/// packets until their bytes can go straight into the fragment.
enum Payload<'a> {
    Held(Vec<u8>),
    Audio(&'a [u8]),
    Video(Vec<&'a [u8]>),
}

impl Payload<'_> {
    fn len(&self) -> usize {
        match self {
            Self::Held(bytes) => bytes.len(),
            Self::Audio(bytes) => bytes.len(),
            Self::Video(units) => units.iter().map(|unit| 4 + unit.len()).sum(),
        }
    }

    fn append(&self, out: &mut Vec<u8>) {
        match self {
            Self::Held(bytes) => out.extend_from_slice(bytes),
            Self::Audio(bytes) => out.extend_from_slice(bytes),
            Self::Video(units) => {
                for unit in units {
                    out.extend_from_slice(&(unit.len() as u32).to_be_bytes());
                    out.extend_from_slice(unit);
                }
            }
        }
    }

    fn keep(self) -> Vec<u8> {
        match self {
            Self::Held(bytes) => bytes,
            data => {
                let mut bytes = Vec::with_capacity(data.len());
                data.append(&mut bytes);
                bytes
            }
        }
    }
}

impl Fragments {
    /// Media foundation writes a plain mp4 of just `first` to `head`, and its moov, emptied of
    /// samples, starts the fragmented file. That way its sample descriptions, hvcC and esds
    /// included, are the ones every clip it saves whole carries.
    fn open(partial: &Path, head: &Path, first: &Packet, format: Format, lanes: usize) -> Result<Self> {
        let skeleton = (|| {
            let (sink, video, _) = media(head, first, format, lanes, MFTranscodeContainerType_MPEG4)?;
            unsafe {
                write_sample(&sink, video, first, first.pts)?;
                sink.Finalize()?;
            }
            drop(sink);
            std::fs::read(head).map_err(|e| Error::new(E_READ, e.to_string()))
        })();
        let _ = std::fs::remove_file(head);
        let skeleton = skeleton?;
        let bad = || Error::new(E_LABEL, "media foundation's mp4 has no moov to start from");
        let top = boxes(&skeleton).ok_or_else(bad)?;
        let ftyp = top.iter().find(|(kind, _)| kind == b"ftyp").ok_or_else(bad)?.1;
        let moov = top.iter().find(|(kind, _)| kind == b"moov").ok_or_else(bad)?.1;
        let (moov, tracks) = emptied(moov).ok_or_else(bad)?;
        if tracks.len() != lanes + 1 {
            return Err(bad());
        }
        let start = [boxed(b"ftyp", ftyp), boxed(b"moov", &moov)].concat();
        let file = std::fs::File::create(partial).and_then(|mut file| file.write_all(&start).map(|()| file));
        let file = file.map_err(|e| {
            let _ = std::fs::remove_file(partial);
            Error::new(E_WRITE, e.to_string())
        })?;
        Ok(Self { file, sequence: 0, tracks })
    }

    fn write(&mut self, packets: &[Arc<Packet>], audio: &[Vec<Arc<Packet>>], base: i64) -> std::io::Result<()> {
        let fresh = std::iter::once(packets).chain(audio.iter().map(Vec::as_slice));
        let mut runs = Vec::with_capacity(self.tracks.len());
        for (n, (track, packets)) in self.tracks.iter_mut().zip(fresh).enumerate() {
            let mut run = Vec::new();
            let mut held = track.held.take().map(|sample| sample.map(Payload::Held));
            for p in packets.iter().filter(|p| p.pts >= base) {
                let data = match n {
                    0 => {
                        // Parameter sets stay in the sample entry's hvcC alone.
                        let mut units = nal_units(&p.data);
                        units.retain(|unit| !is_hevc_parameter_set(unit));
                        Payload::Video(units)
                    }
                    _ => Payload::Audio(&p.data),
                };
                let next = Pending { pts: p.pts - base, duration: p.duration, key: p.key, data };
                if let Some(done) = held.replace(next) {
                    if run.is_empty() {
                        run.reserve_exact(packets.len());
                    }
                    let duration = track.at(p.pts - base).saturating_sub(track.at(done.pts));
                    run.push((done, duration as u32));
                }
            }
            track.held = held.map(|sample| sample.map(Payload::keep));
            runs.push(run);
        }
        self.fragment(runs)
    }

    /// Writes the samples still held, each lasting as long as its packet said.
    fn flush(&mut self) -> std::io::Result<()> {
        let runs: Vec<Vec<_>> = (self.tracks.iter_mut())
            .map(|track| {
                let done = track.held.take()?.map(Payload::Held);
                let duration = track.at(done.pts + done.duration) - track.at(done.pts);
                Some((done, duration as u32))
            })
            .map(|done| done.into_iter().collect())
            .collect();
        self.fragment(runs)?;
        self.file.sync_data()
    }

    fn fragment(&mut self, runs: Vec<Run<'_>>) -> std::io::Result<()> {
        if runs.iter().all(Vec::is_empty) {
            return Ok(());
        }
        self.sequence += 1;
        let start = self.file.seek(SeekFrom::End(0))?;
        let fragment = fragment_bytes(start, self.sequence, &self.tracks, &runs)?;
        self.file.write_all(&fragment)?;
        for (track, run) in self.tracks.iter_mut().zip(&runs) {
            track.decoded += run.iter().map(|&(_, duration)| duration as u64).sum::<u64>();
        }
        Ok(())
    }
}

impl Track {
    /// Media time at `pts` in 100 ns units since the first frame. Every sample's time is rounded on
    /// its own, so the durations add up to the recording's length and no frame drifts off its pts.
    fn at(&self, pts: i64) -> u64 {
        ((pts.max(0) as u128 * self.scale as u128 + 5_000_000) / 10_000_000) as u64
    }
}

/// Build both boxes in the same buffer for a single crash-recoverable write.
fn fragment_bytes(start: u64, sequence: u32, tracks: &[Track], runs: &[Run<'_>]) -> std::io::Result<Vec<u8>> {
    let mut fragment = Vec::new();
    let mut offsets = Vec::with_capacity(runs.len());
    let mut bytes = 0usize;
    // Write the moof once. Its length determines where the media starts, so
    // remember the absolute offset fields and fill them once the header is done.
    write_box(&mut fragment, b"moof", |out| {
        write_box(out, b"mfhd", |out| {
            out.extend_from_slice(&[0; 4]);
            out.extend_from_slice(&sequence.to_be_bytes());
            Some(())
        })?;
        for (track, run) in tracks.iter().zip(runs).filter(|(_, run)| !run.is_empty()) {
            write_box(out, b"traf", |out| {
                write_box(out, b"tfhd", |out| {
                    out.extend_from_slice(&[0, 0, 0, 1]);
                    out.extend_from_slice(&track.id.to_be_bytes());
                    offsets.push((out.len(), bytes));
                    out.extend_from_slice(&[0; 8]);
                    Some(())
                })?;
                write_box(out, b"tfdt", |out| {
                    out.extend_from_slice(&[1, 0, 0, 0]);
                    out.extend_from_slice(&track.decoded.to_be_bytes());
                    Some(())
                })?;
                write_box(out, b"trun", |out| {
                    out.extend_from_slice(&[0, 0, 7, 0]);
                    out.extend_from_slice(&(run.len() as u32).to_be_bytes());
                    for (sample, duration) in run {
                        // A keyframe depends on nothing, any other frame is no sync sample.
                        let flags = if sample.key { 0x0200_0000 } else { 0x0101_0000 };
                        let size = sample.data.len();
                        let row = [*duration, size as u32, flags];
                        out.extend_from_slice(row.map(u32::to_be_bytes).as_flattened());
                        bytes = bytes.checked_add(size)?;
                    }
                    Some(())
                })
            })?;
        }
        Some(())
    })
    .ok_or_else(invalid)?;
    let mdat = u32::try_from(bytes.checked_add(8).ok_or_else(invalid)?).map_err(|_| invalid())?;
    let data = start + fragment.len() as u64 + 8;
    for (at, offset) in offsets {
        fragment[at..at + 8].copy_from_slice(&(data + offset as u64).to_be_bytes());
    }
    fragment.reserve_exact(mdat as usize);
    fragment.extend_from_slice(&mdat.to_be_bytes());
    fragment.extend_from_slice(b"mdat");
    for (sample, _) in runs.iter().flatten() {
        sample.data.append(&mut fragment);
    }
    Ok(fragment)
}

/// The moov body of a plain mp4 with its samples taken out and an mvex added, ready for fragments,
/// with its tracks.
fn emptied(moov: &[u8]) -> Option<(Vec<u8>, Vec<Track>)> {
    let u32_at = |data: &[u8], at: usize| Some(u32::from_be_bytes(data.get(at..at + 4)?.try_into().ok()?));
    let (mut out, mut tracks) = (Vec::new(), Vec::new());
    for (kind, body) in boxes(moov)? {
        if &kind != b"trak" {
            out.extend(boxed(&kind, body));
            continue;
        }
        let tkhd = child(body, &[b"tkhd"])?;
        let mdhd = child(body, &[b"mdia", b"mdhd"])?;
        let long = |header: &[u8]| header.first() == Some(&1);
        tracks.push(Track {
            id: u32_at(tkhd, if long(tkhd) { 20 } else { 12 })?,
            scale: u32_at(mdhd, if long(mdhd) { 20 } else { 12 })?.max(1) as u64,
            decoded: 0,
            held: None,
        });
        let stsd = child(body, &[b"mdia", b"minf", b"stbl", b"stsd"])?.to_vec();
        // the first sample's edit no longer applies, the fragments hold every sample from time 0
        let trak: Vec<u8> = boxes(body)?
            .into_iter()
            .filter(|(kind, _)| kind != b"edts")
            .flat_map(|(kind, body)| boxed(&kind, body))
            .collect();
        let empty = |kind: &[u8; 4], words: usize| boxed(kind, &vec![0; 4 * words]);
        let stbl = [boxed(b"stsd", &stsd), empty(b"stts", 2), empty(b"stsc", 2), empty(b"stsz", 3), empty(b"stco", 2)];
        out.extend(boxed(b"trak", &edit(&trak, &[b"mdia", b"minf", b"stbl"], &mut |_| stbl.concat())?));
    }
    // trex: version and flags, track id, sample description 1, then no default duration, size or flags
    let trex = |track: &Track| {
        boxed(b"trex", &[[0; 4], track.id.to_be_bytes(), 1u32.to_be_bytes(), [0; 4], [0; 4], [0; 4]].concat())
    };
    out.extend(boxed(b"mvex", &tracks.iter().flat_map(trex).collect::<Vec<u8>>()));
    Some((out, tracks))
}

impl Drop for Writer {
    fn drop(&mut self) {
        if self.sink.take().is_some() {
            let _ = std::fs::remove_file(&self.partial);
        }
    }
}

unsafe fn write_sample(writer: &IMFSinkWriter, stream: u32, packet: &Packet, base: i64) -> Result<()> {
    unsafe {
        let buffer = MFCreateMemoryBuffer(packet.data.len() as u32)?;
        let mut target = std::ptr::null_mut();
        buffer.Lock(&mut target, None, None)?;
        std::ptr::copy_nonoverlapping(packet.data.as_ptr(), target, packet.data.len());
        buffer.Unlock()?;
        buffer.SetCurrentLength(packet.data.len() as u32)?;
        let sample = MFCreateSample()?;
        sample.AddBuffer(&buffer)?;
        sample.SetSampleTime(packet.pts - base)?;
        sample.SetSampleDuration(packet.duration)?;
        if packet.key {
            sample.SetUINT32(&MFSampleExtension_CleanPoint, 1)?;
        }
        writer.WriteSample(stream, &sample)
    }
}

/// Media foundation's sink writes neither hdr10 mastering boxes nor track names, so they go into the
/// moov afterwards. It sits after the media, so growing it moves no chunk offset.
fn label(path: &Path, names: &[&str], mastering: Option<Mastering>) -> std::io::Result<()> {
    let mut file = OpenOptions::new().read(true).write(true).open(path)?;
    let len = file.metadata()?.len();
    let (at, size) = moov(&mut file, len)?;
    let mut old = vec![0; size as usize];
    file.seek(SeekFrom::Start(at))?;
    file.read_exact(&mut old)?;
    let (_, body) = boxes(&old).and_then(|b| b.into_iter().next()).ok_or_else(invalid)?;
    let new = labelled_moov(body, names, mastering).ok_or_else(invalid)?;
    if at + size == len {
        file.seek(SeekFrom::Start(at))?;
        file.write_all(&new)?;
        file.set_len(at + new.len() as u64)
    } else {
        file.seek(SeekFrom::End(0))?;
        file.write_all(&new)?;
        file.sync_data()?;
        file.seek(SeekFrom::Start(at + 4))?;
        file.write_all(b"free")
    }
}

fn invalid() -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::InvalidData, "the mp4 boxes don't add up")
}

/// Where the moov box starts in `file` and how long it is.
fn moov(file: &mut std::fs::File, len: u64) -> std::io::Result<(u64, u64)> {
    let (mut at, mut moov) = (0, None);
    while at + 8 <= len {
        let (kind, size) = top(file, at, len)?.ok_or_else(invalid)?;
        if &kind == b"moov" {
            moov = Some((at, size));
        }
        at += size;
    }
    moov.ok_or_else(invalid)
}

/// The kind and size of the top level box at `at`, none when it runs past `len`.
fn top(file: &mut std::fs::File, at: u64, len: u64) -> std::io::Result<Option<([u8; 4], u64)>> {
    if at + 8 > len {
        return Ok(None);
    }
    let mut head = [0; 16];
    file.seek(SeekFrom::Start(at))?;
    file.read_exact(&mut head[..8])?;
    let size = match u32::from_be_bytes([head[0], head[1], head[2], head[3]]) {
        0 => len - at,
        1 if at + 16 <= len => {
            file.read_exact(&mut head[8..])?;
            u64::from_be_bytes(head[8..].try_into().expect("eight bytes"))
        }
        1 => return Ok(None),
        n => n as u64,
    };
    let kind = [head[4], head[5], head[6], head[7]];
    Ok((size >= 8 && size <= len - at).then_some((kind, size)))
}

/// Rebuilds a fragmented recording a crash cut off, see [`defragment`], and gives its tracks the
/// names and hdr10 screen [`Writer::keep`] left beside it.
pub fn recover(path: &Path) -> std::io::Result<()> {
    defragment(path)?;
    let screen = std::fs::read(beside(path, SCREEN)).ok();
    let mastering = screen.as_deref().and_then(|m| read_mastering(child(m, &[b"mdcv"])?, child(m, &[b"clli"])?));
    if let Ok(names) = std::fs::read_to_string(beside(path, NAMES)) {
        let names: Vec<&str> = names.split('\n').collect();
        // a recording that plays without names beats none
        let _ = label(path, &names, mastering);
    }
    for kept in [NAMES, SCREEN] {
        let _ = std::fs::remove_file(beside(path, kept));
    }
    Ok(())
}

/// the track names, one a line
const NAMES: &str = "names";
/// an hdr10 recording's mdcv and clli boxes
const SCREEN: &str = "mastering";

/// An alternate data stream, which moves and goes away with its file.
fn beside(path: &Path, kept: &str) -> PathBuf {
    let mut stream = path.as_os_str().to_owned();
    stream.push(format!(":clip-{kept}"));
    stream.into()
}

/// Turns a fragmented mp4 into a plain one where it lies: the fragments' indexes become one moov
/// at the end, where mfra was, and the first moov and every moof become free boxes, so no sample
/// moves. A file cut off by a crash keeps every fragment that was written whole. A whole plain mp4
/// is left as it is.
pub fn defragment(path: &Path) -> std::io::Result<()> {
    let mut file = OpenOptions::new().read(true).write(true).open(path)?;
    let len = file.metadata()?.len();
    let read = |file: &mut std::fs::File, at: u64, size: u64| -> std::io::Result<Vec<u8>> {
        let mut data = vec![0; size as usize];
        file.seek(SeekFrom::Start(at))?;
        file.read_exact(&mut data)?;
        Ok(data)
    };
    let (mut at, mut end, mut first, mut moof, mut moofs) = (0, 0, None, None, Vec::new());
    let mut rebuilt = false;
    while let Some((kind, size)) = top(&mut file, at, len)? {
        match &kind {
            b"moov" if first.is_none() => {
                first = Some((at, read(&mut file, at, size)?));
                end = at + size;
            }
            // an earlier pass got as far as appending its moov, only some indexes are left to free
            b"moov" => {
                rebuilt = true;
                break;
            }
            b"moof" => moof = Some((at, read(&mut file, at, size)?)),
            b"mdat" => {
                if let Some(whole) = moof.take() {
                    moofs.push(whole);
                    end = at + size;
                }
            }
            // what follows the fragments, mfra or a moov an earlier pass appended, is rebuilt
            _ if moof.is_some() || !moofs.is_empty() => break,
            _ => {}
        }
        at += size;
    }
    drop(moof); // a trailing fragment without a complete mdat
    let (moov_at, moov) = first.ok_or_else(invalid)?;
    let fragmented = child(&moov, &[b"moov", b"mvex"]).is_some();
    if !fragmented && moofs.is_empty() && at == len {
        return Ok(());
    }
    if !rebuilt && (!fragmented || moofs.is_empty()) {
        return Err(invalid());
    }
    if !rebuilt {
        let plain = plain(&moov, &mut moofs, end).ok_or_else(invalid)?;
        file.set_len(end)?;
        file.seek(SeekFrom::End(0))?;
        file.write_all(&plain)?;
        file.sync_data()?;
    }
    // the old indexes go last, so a crash before here leaves a file this can still rebuild
    for at in moofs.iter().map(|(at, _)| *at).chain([moov_at]) {
        file.seek(SeekFrom::Start(at + 4))?;
        file.write_all(b"free")?;
    }
    Ok(())
}

struct Sample {
    offset: u64,
    size: u32,
    duration: u32,
}

struct Entry {
    size: u32,
    duration: u32,
}

// Clip writes no composition offsets, and audio packets are all sync samples.
// Only build the optional columns when a fragment actually needs them.
#[derive(Default)]
struct Samples {
    entries: Vec<Entry>,
    // Store one offset per contiguous chunk, not one per sample.
    offsets: Vec<u64>,
    // Only chunks with more than one sample need an explicit count.
    counts: Vec<(u32, u32)>,
    next: Option<u64>,
    composition: Vec<u32>,
    synced: Option<Vec<u32>>,
}

impl Samples {
    fn push(&mut self, sample: Sample, composition: u32, sync: bool) {
        let i = self.entries.len();
        if composition != 0 || !self.composition.is_empty() {
            if self.composition.is_empty() {
                self.composition.resize(i, 0);
            }
            self.composition.push(composition);
        }
        match (&mut self.synced, sync) {
            // Every preceding sample was a sync sample. stss counts from one.
            (None, false) => self.synced = Some((1..=i as u32).collect()),
            (Some(synced), true) => synced.push(i as u32 + 1),
            _ => {}
        }
        let Sample { offset, size, duration } = sample;
        if self.next != Some(offset) {
            self.offsets.push(offset);
        } else {
            let chunk = self.offsets.len() as u32;
            match self.counts.last_mut() {
                Some((i, count)) if *i == chunk => *count += 1,
                _ => self.counts.push((chunk, 2)),
            }
        }
        self.next = offset.checked_add(u64::from(size));
        self.entries.push(Entry { size, duration });
    }
}

/// The moov a plain mp4 of `moofs`, each with where it starts, needs in place of the fragmented
/// `moov`. `len` is how much of the file they and their media take.
fn plain(moov: &[u8], moofs: &mut [(u64, Vec<u8>)], len: u64) -> Option<Vec<u8>> {
    let u32_at = |data: &[u8], at: usize| Some(u32::from_be_bytes(data.get(at..at + 4)?.try_into().ok()?));
    let moov = child(moov, &[b"moov"])?;
    // trex: track id, then the default description index, duration, size and flags
    let defaults: HashMap<u32, [u32; 3]> = boxes(child(moov, &[b"mvex"])?)?
        .into_iter()
        .filter(|(kind, _)| kind == b"trex")
        .map(|(_, trex)| Some((u32_at(trex, 4)?, [u32_at(trex, 12)?, u32_at(trex, 16)?, u32_at(trex, 20)?])))
        .collect::<Option<_>>()?;
    let mut tracks: HashMap<u32, Samples> = HashMap::new();
    // a run can declare samples without spending a byte on each, but every sample has media
    let mut room = len;
    for (start, moof) in moofs {
        let mut next = *start;
        for (kind, traf) in boxes(child(moof, &[b"moof"])?)? {
            if &kind != b"traf" {
                continue;
            }
            let tfhd = child(traf, &[b"tfhd"])?;
            let flags = u32_at(tfhd, 0)? & 0xff_ffff;
            let id = u32_at(tfhd, 4)?;
            let [mut duration, mut size, mut sample_flags] = *defaults.get(&id)?;
            let mut at = 8;
            let base = match flags {
                f if f & 0x1 != 0 => {
                    at += 8;
                    u64::from_be_bytes(tfhd.get(8..16)?.try_into().ok()?)
                }
                f if f & 0x2_0000 != 0 => *start,
                _ => next,
            };
            at += if flags & 0x2 != 0 { 4 } else { 0 };
            for (bit, field) in [(0x8, &mut duration), (0x10, &mut size), (0x20, &mut sample_flags)] {
                if flags & bit != 0 {
                    *field = u32_at(tfhd, at)?;
                    at += 4;
                }
            }
            let samples = tracks.entry(id).or_default();
            let mut cursor = base;
            for (kind, trun) in boxes(traf)? {
                if &kind != b"trun" {
                    continue;
                }
                let flags = u32_at(trun, 0)? & 0xff_ffff;
                let mut at = 8;
                let mut field = |bit: u32| -> Option<Option<u32>> {
                    if flags & bit == 0 {
                        return Some(None);
                    }
                    at += 4;
                    u32_at(trun, at - 4).map(Some)
                };
                if let Some(offset) = field(0x1)? {
                    cursor = base.checked_add_signed(offset as i32 as i64)?;
                }
                let first_flags = field(0x4)?;
                let count = u32_at(trun, 4)?;
                room = room.checked_sub(u64::from(count))?;
                for i in 0..count {
                    let duration = field(0x100)?.unwrap_or(duration);
                    let size = field(0x200)?.unwrap_or(size);
                    let flags = field(0x400)?.or(first_flags.filter(|_| i == 0)).unwrap_or(sample_flags);
                    let composition = field(0x800)?.unwrap_or(0);
                    // sample_is_non_sync_sample
                    let sync = flags & 0x1_0000 == 0;
                    samples.push(Sample { offset: cursor, size, duration }, composition, sync);
                    cursor = cursor.checked_add(u64::from(size))?;
                }
            }
            next = cursor;
        }
        // All sample metadata is now in tracks. Only the file offset is
        // needed to retire this index after the new moov has been synced.
        *moof = Vec::new();
    }
    let scale_of = |header: &[u8]| Some(u32_at(header, if header.first()? == &1 { 20 } else { 12 })?.max(1) as u128);
    let mvhd = child(moov, &[b"mvhd"])?;
    let scale = scale_of(mvhd)?;
    let mut longest = 0;
    let mut traks = Vec::new();
    let empty = Samples::default();
    for (kind, trak) in boxes(moov)? {
        if &kind != b"trak" {
            continue;
        }
        let tkhd = child(trak, &[b"tkhd"])?;
        // a lane that never got a packet before a crash plays as a silent track
        let id = u32_at(tkhd, if tkhd.first()? == &1 { 20 } else { 12 })?;
        let samples = tracks.get(&id).unwrap_or(&empty);
        let mdhd = child(trak, &[b"mdia", b"mdhd"])?;
        let media: u64 = samples.entries.iter().map(|s| s.duration as u64).sum();
        let shown = (media as u128 * scale / scale_of(mdhd)?) as u64;
        longest = longest.max(shown);
        let stbl = table(child(trak, &[b"mdia", b"minf", b"stbl", b"stsd"])?, samples);
        let (tkhd, mdhd) = (widened(tkhd, 8, shown)?, widened(mdhd, 4, media)?);
        // Widen the small headers before installing the potentially large sample table.
        let trak = edit(trak, &[b"tkhd"], &mut |_| tkhd.clone())?;
        let trak = edit(&trak, &[b"mdia", b"mdhd"], &mut |_| mdhd.clone())?;
        traks.push((trak, stbl));
    }
    drop(tracks);
    let tables: usize = traks.iter().map(|(_, table)| table.len()).sum();
    let mut out = Vec::with_capacity(moov.len() + tables + 8);
    write_box(&mut out, b"moov", |out| {
        out.extend(boxed(b"mvhd", &widened(mvhd, 4, longest)?));
        for (kind, body) in boxes(moov)? {
            if !matches!(&kind, b"mvhd" | b"trak" | b"mvex") {
                out.extend(boxed(&kind, body));
            }
        }
        for (trak, stbl) in traks {
            write_box(out, b"trak", |out| {
                edit_into(out, &trak, &[b"mdia", b"minf", b"stbl"], &mut |out, _| out.extend_from_slice(&stbl))
            })?;
        }
        Some(())
    })?;
    Some(out)
}

/// An stbl body for `track` under the sample descriptions `stsd`, one chunk per run of samples
/// that sit back to back in the file.
fn table(stsd: &[u8], track: &Samples) -> Vec<u8> {
    let samples = &track.entries;
    // Emit fixed-width rows straight into the sample table. The number of
    // runs or chunks isn't known until the iterator reaches the last sample.
    fn rows<const N: usize>(out: &mut Vec<u8>, kind: &[u8; 4], version: u8, entries: impl Iterator<Item = [u32; N]>) {
        let start = out.len();
        out.extend_from_slice(&[0; 4]);
        out.extend_from_slice(kind);
        out.extend_from_slice(&[version, 0, 0, 0]);
        out.extend_from_slice(&[0; 4]);
        let mut count = 0u32;
        for row in entries {
            out.extend_from_slice(row.map(u32::to_be_bytes).as_flattened());
            count += 1;
        }
        let size = (out.len() - start) as u32;
        out[start..start + 4].copy_from_slice(&size.to_be_bytes());
        out[start + 12..start + 16].copy_from_slice(&count.to_be_bytes());
    }

    let mut stbl = boxed(b"stsd", stsd);
    let ticks = samples.chunk_by(|a, b| a.duration == b.duration);
    rows(&mut stbl, b"stts", 0, ticks.map(|run| [run.len() as u32, run[0].duration]));
    if !track.composition.is_empty() {
        // version 1 reads the offsets as signed, as a fragment's version 1 trun holds them
        let offsets = track.composition.chunk_by(|a, b| a == b);
        rows(&mut stbl, b"ctts", 1, offsets.map(|run| [run.len() as u32, run[0]]));
    }
    if let Some(synced) = &track.synced {
        rows(&mut stbl, b"stss", 0, synced.iter().map(|&n| [n]));
    }

    let same = samples.first().map(|s| s.size).filter(|&size| samples.iter().all(|s| s.size == size));
    let sizes = if same.is_some() { 0 } else { samples.len() * 4 };
    stbl.extend_from_slice(&(20 + sizes as u32).to_be_bytes());
    stbl.extend_from_slice(b"stsz");
    stbl.extend_from_slice(&[0; 4]);
    stbl.extend_from_slice(&same.unwrap_or(0).to_be_bytes());
    stbl.extend_from_slice(&(samples.len() as u32).to_be_bytes());
    if same.is_none() {
        for sample in samples {
            stbl.extend_from_slice(&sample.size.to_be_bytes());
        }
    }

    let mut previous = None;
    let mut counts = track.counts.iter().copied().peekable();
    let changes = (1..=track.offsets.len() as u32).filter_map(|i| {
        let count = counts.next_if(|&(chunk, _)| chunk == i).map_or(1, |(_, n)| n);
        (previous.replace(count) != Some(count)).then_some([i, count, 1])
    });
    rows(&mut stbl, b"stsc", 0, changes);
    if track.offsets.last().is_some_and(|&last| last > u32::MAX as u64) {
        rows(&mut stbl, b"co64", 0, track.offsets.iter().map(|&at| [(at >> 32) as u32, at as u32]));
    } else {
        rows(&mut stbl, b"stco", 0, track.offsets.iter().map(|&at| [at as u32]));
    }
    stbl
}

/// An mvhd, tkhd or mdhd body as version 1 with `duration`, the 64 bit form, so hours at a fine
/// timescale fit. `middle` is how many bytes sit between the times and the duration.
fn widened(body: &[u8], middle: usize, duration: u64) -> Option<Vec<u8>> {
    let long = body.first()? == &1;
    let (times, at) = match long {
        true => (body.get(4..20)?.to_vec(), 20),
        false => {
            let time =
                |at: usize| Some((u32::from_be_bytes(body.get(at..at + 4)?.try_into().ok()?) as u64).to_be_bytes());
            ([time(4)?, time(8)?].concat(), 12)
        }
    };
    let rest = body.get(at + middle + if long { 8 } else { 4 }..)?;
    Some([&[1], body.get(1..4)?, &times, body.get(at..at + middle)?, &duration.to_be_bytes(), rest].concat())
}

/// What a clip's moov says about it.
pub struct Probe {
    pub seconds: f64,
    /// frames per second of the video, 0 when the file doesn't say
    pub fps: f64,
    /// the audio tracks' names in order, empty where a track has none
    pub tracks: Vec<String>,
    pub mastering: Option<Mastering>,
}

pub fn probe(path: &Path) -> std::io::Result<Probe> {
    let data = load_moov(path, |file, size| skim_moov(file, size, Fields::Probe), Some)?;
    read_moov(&data).ok_or_else(invalid)
}

/// Every audio track's frame sizes in track order, which tell its stream apart in a demuxer that
/// lists the tracks in another order.
pub fn frame_sizes(path: &Path) -> std::io::Result<Vec<Vec<u32>>> {
    let len = std::fs::metadata(path)?.len();
    load_moov(path, |file, size| skim_frame_sizes(file, size, len), |data| read_frame_sizes(&data, len))
}

#[derive(Clone, Copy)]
enum Fields {
    Probe,
    AudioSizes,
}

#[cfg(test)]
fn moov_of(path: &Path) -> std::io::Result<Vec<u8>> {
    load_moov(path, |_, _| None, Some)
}

fn load_moov<T>(
    path: &Path,
    skim: impl FnOnce(&mut std::fs::File, u64) -> Option<T>,
    full: impl FnOnce(Vec<u8>) -> Option<T>,
) -> std::io::Result<T> {
    let mut file = std::fs::File::open(path)?;
    let len = file.metadata()?.len();
    let (at, size) = moov(&mut file, len)?;
    file.seek(SeekFrom::Start(at))?;
    // A single read is cheaper than extra seeks on ordinary short clips.
    if size >= 256 * 1024 {
        if let Some(data) = skim(&mut file, size) {
            // Seeking over the last table alone wouldn't notice a shrink.
            if file.metadata().is_ok_and(|meta| meta.len() >= at + size) {
                return Ok(data);
            }
        }
        file.seek(SeekFrom::Start(at))?;
    }
    let mut data = vec![0; size as usize];
    file.read_exact(&mut data)?;
    full(data).ok_or_else(invalid)
}

// Keep the metadata used by the library, or just an index of the audio size
// tables. Preserve box order and check sibling sizes, falling back on unusual structures.
fn skim_moov(file: &mut (impl Read + Seek), size: u64, fields: Fields) -> Option<Vec<u8>> {
    let mut reader = std::io::BufReader::with_capacity(4096, file);
    let mut out = Vec::with_capacity(2048);
    // Bound discontiguous reads as well as the metadata we retain.
    let mut jumps = 16;
    skim_boxes(&mut reader, size, 0, &mut out, &mut jumps, fields)?;
    Some(out)
}

fn skim_boxes(
    reader: &mut std::io::BufReader<impl Read + Seek>,
    mut left: u64,
    level: usize,
    out: &mut Vec<u8>,
    jumps: &mut usize,
    fields: Fields,
) -> Option<()> {
    const PATH: [&[u8; 4]; 5] = [b"moov", b"trak", b"mdia", b"minf", b"stbl"];
    const LIMIT: usize = 64 * 1024;
    let mut matching = None;
    while left != 0 {
        if left < 8 || out.len() + 8 > LIMIT {
            return None;
        }
        let mut head = [0; 8];
        reader.read_exact(&mut head).ok()?;
        let kind: &[u8; 4] = head[4..].try_into().ok()?;
        let (size, header) = match u32::from_be_bytes(head[..4].try_into().ok()?) {
            0 => (left, 8),
            1 if left >= 16 => {
                let mut wide = [0; 8];
                reader.read_exact(&mut wide).ok()?;
                (u64::from_be_bytes(wide), 16)
            }
            n => (u64::from(n), 8),
        };
        left = left.checked_sub(size)?;
        let body = size.checked_sub(header)?;
        let start = out.len();
        out.extend_from_slice(&head);
        if PATH.get(level) == Some(&kind) && !(level == 3 && matching == Some(false)) {
            skim_boxes(reader, body, level + 1, out, jumps, fields)?;
        } else {
            let keep = match (fields, level, kind) {
                (Fields::Probe, 1, b"mvhd") => body.min(32),
                (Fields::Probe, 3, b"mdhd") => body.min(24),
                (Fields::Probe, 3, b"hdlr") | (Fields::Probe, 5, b"stsd") => body,
                (Fields::Probe, 5, b"stts") => body.min(16),
                (Fields::AudioSizes, 3, b"hdlr") => body.min(12),
                (Fields::AudioSizes, 5, b"stsz") => {
                    // Index the payload, not a second copy of every audio sample size.
                    if out.len() + 16 > LIMIT {
                        return None;
                    }
                    out.extend_from_slice(&reader.stream_position().ok()?.to_be_bytes());
                    out.extend_from_slice(&body.to_be_bytes());
                    0
                }
                _ => 0,
            };
            if keep != 0 {
                let end = (start + 8).checked_add(usize::try_from(keep).ok()?)?;
                if end > LIMIT {
                    return None;
                }
                out.resize(end, 0);
                reader.read_exact(&mut out[start + 8..]).ok()?;
            }
            // The first handler determines the track type. A minf preceding
            // that handler must still be visited.
            if level == 3 && kind == b"hdlr" && matching.is_none() {
                let wanted = match fields {
                    Fields::Probe => b"vide",
                    Fields::AudioSizes => b"soun",
                };
                matching = Some(out[start + 8..].get(8..12) == Some(wanted));
            }
            let skip = body - keep;
            if skip > reader.buffer().len() as u64 {
                *jumps = jumps.checked_sub(1)?;
            }
            if skip > 0 {
                reader.seek_relative(i64::try_from(skip).ok()?).ok()?;
            }
        }
        let written = out.len() - start;
        out[start..start + 4].copy_from_slice(&(written as u32).to_be_bytes());
    }
    Some(())
}

fn audio_tables(data: &[u8], mut read: impl FnMut(&[u8]) -> Option<Vec<u32>>) -> Option<Vec<Vec<u32>>> {
    let mut tracks = Vec::new();
    for (kind, trak) in boxes(child(data, &[b"moov"])?)? {
        if &kind != b"trak" || child(trak, &[b"mdia", b"hdlr"])?.get(8..12)? != b"soun" {
            continue;
        }
        tracks.push(read(child(trak, &[b"mdia", b"minf", b"stbl", b"stsz"])?)?);
    }
    Some(tracks)
}

fn read_frame_sizes(data: &[u8], file_len: u64) -> Option<Vec<Vec<u32>>> {
    audio_tables(data, |stsz| {
        let (size, count) = size_header(stsz, stsz.len() as u64, file_len)?;
        Some(match size {
            0 => stsz[12..].as_chunks::<4>().0[..count].iter().copied().map(u32::from_be_bytes).collect(),
            size => vec![size; count],
        })
    })
}

// A table with fixed-size samples has no entries after the header, so its samples have to fit the file.
fn size_header(data: &[u8], len: u64, file_len: u64) -> Option<(u32, usize)> {
    let size = u32::from_be_bytes(data.get(4..8)?.try_into().ok()?);
    let count = u32::from_be_bytes(data.get(8..12)?.try_into().ok()?);
    let fits = match size {
        0 => (len.checked_sub(12)?) / 4 >= u64::from(count),
        size => len >= 12 && u64::from(size) * u64::from(count) <= file_len,
    };
    fits.then_some((size, count as usize))
}

fn skim_frame_sizes(file: &mut (impl Read + Seek), size: u64, file_len: u64) -> Option<Vec<Vec<u32>>> {
    let index = skim_moov(file, size, Fields::AudioSizes)?;
    audio_tables(&index, |span| {
        let (at, len) = span.split_at_checked(8)?;
        let len = u64::from_be_bytes(len.try_into().ok()?);
        if len < 12 {
            return None;
        }
        file.seek(SeekFrom::Start(u64::from_be_bytes(at.try_into().ok()?))).ok()?;
        let mut header = [0; 12];
        file.read_exact(&mut header).ok()?;
        let (size, count) = size_header(&header, len, file_len)?;
        if size != 0 {
            return Some(vec![size; count]);
        }
        let mut sizes = Vec::with_capacity(count);
        let mut block = [0; 32 * 1024];
        while sizes.len() < count {
            let bytes = (count - sizes.len()).min(block.len() / 4) * 4;
            file.read_exact(&mut block[..bytes]).ok()?;
            sizes.extend(block[..bytes].as_chunks::<4>().0.iter().copied().map(u32::from_be_bytes));
        }
        Some(sizes)
    })
}

fn read_moov(data: &[u8]) -> Option<Probe> {
    let moov = child(data, &[b"moov"])?;
    let mvhd = child(moov, &[b"mvhd"])?;
    let number = |at: usize, wide: bool| -> Option<u64> {
        Some(match wide {
            true => u64::from_be_bytes(mvhd.get(at..at + 8)?.try_into().ok()?),
            false => u32::from_be_bytes(mvhd.get(at..at + 4)?.try_into().ok()?) as u64,
        })
    };
    let (scale, duration) = match mvhd.first()? {
        1 => (number(20, false)?, number(24, true)?),
        _ => (number(12, false)?, number(16, false)?),
    };
    let mut tracks = Vec::new();
    let mut mastering = None;
    let mut fps = 0.0;
    for (kind, trak) in boxes(moov)? {
        if &kind != b"trak" {
            continue;
        }
        let hdlr = child(trak, &[b"mdia", b"hdlr"])?;
        match hdlr.get(8..12)? {
            b"soun" => {
                let name = hdlr.get(24..).unwrap_or_default();
                let name = &name[..name.iter().position(|&b| b == 0).unwrap_or(name.len())];
                tracks.push(String::from_utf8_lossy(name).into_owned());
            }
            b"vide" => {
                let entry = |last: &[u8; 4]| {
                    [b"hvc1", b"hev1"]
                        .into_iter()
                        .find_map(|e| child(trak, &[b"mdia", b"minf", b"stbl", b"stsd", e, last]))
                };
                if let (Some(mdcv), Some(clli)) = (entry(b"mdcv"), entry(b"clli")) {
                    mastering = read_mastering(mdcv, clli);
                }
                fps = frame_rate(trak).unwrap_or(0.0);
            }
            _ => {}
        }
    }
    Some(Probe { seconds: duration as f64 / scale.max(1) as f64, fps, tracks, mastering })
}

/// The track's timescale over its first sample's duration, which is every frame's in a clip.
fn frame_rate(trak: &[u8]) -> Option<f64> {
    let u32_at = |data: &[u8], at: usize| Some(u32::from_be_bytes(data.get(at..at + 4)?.try_into().ok()?) as f64);
    let mdhd = child(trak, &[b"mdia", b"mdhd"])?;
    let scale = u32_at(mdhd, if mdhd.first()? == &1 { 20 } else { 12 })?;
    let delta = u32_at(child(trak, &[b"mdia", b"minf", b"stbl", b"stts"])?, 12)?;
    (delta > 0.0).then_some(scale / delta)
}

/// The inverse of `mdcv` and `clli`.
fn read_mastering(mdcv: &[u8], clli: &[u8]) -> Option<Mastering> {
    let u16_at = |data: &[u8], at: usize| Some(u16::from_be_bytes(data.get(at..at + 2)?.try_into().ok()?));
    let u32_at = |at: usize| Some(u32::from_be_bytes(mdcv.get(at..at + 4)?.try_into().ok()?));
    let xy = |at: usize| Some([u16_at(mdcv, at)? as f32 * 0.00002, u16_at(mdcv, at + 2)? as f32 * 0.00002]);
    Some(Mastering {
        primaries: [xy(8)?, xy(0)?, xy(4)?, xy(12)?],
        max: u32_at(16)? as f32 / 10_000.0,
        min: u32_at(20)? as f32 / 10_000.0,
        average: u16_at(clli, 2)? as f32,
    })
}

/// The body of the box at `path`, stepping over the fields an stsd or sample entry has first.
fn child<'a>(data: &'a [u8], path: &[&[u8; 4]]) -> Option<&'a [u8]> {
    // Keep the first match, but still reject an invalid sibling anywhere in the box.
    let mut found = None;
    visit_boxes(data, |kind, body| {
        if &kind == path[0] && found.is_none() {
            found = Some(body);
        }
    })?;
    let body = found?;
    match path.len() {
        1 => Some(body),
        _ => child(body.get(header(path[0])..)?, &path[1..]),
    }
}

/// The complete labelled moov, including its header. The first trak is the
/// video, the rest are the audio lanes in order.
fn labelled_moov(body: &[u8], names: &[&str], mastering: Option<Mastering>) -> Option<Vec<u8>> {
    let entries = boxes(body)?;
    let tracks = entries.iter().filter(|(kind, _)| kind == b"trak").count();
    let labels: usize = names.iter().take(tracks.saturating_sub(1)).map(|name| name.len() + 1).sum();
    // Allow room for the moov header and a pair of HDR boxes (32 + 12 bytes).
    let mut out = Vec::with_capacity(8 + body.len() + labels + if mastering.is_some() { 44 } else { 0 });
    let mut track = 0;
    write_box(&mut out, b"moov", |out| {
        for (kind, body) in entries {
            write_box(out, &kind, |out| {
                match (&kind, track, mastering) {
                    (b"trak", 0, Some(m)) => hdr_track(out, body, m)?,
                    (b"trak", n, _) if n > 0 && n <= names.len() => named(out, body, names[n - 1])?,
                    _ => out.extend_from_slice(body),
                }
                Some(())
            })?;
            track += usize::from(&kind == b"trak");
        }
        Some(())
    })?;
    Some(out)
}

fn hdr_track(out: &mut Vec<u8>, trak: &[u8], m: Mastering) -> Option<()> {
    let path = [b"mdia", b"minf", b"stbl", b"stsd"];
    edit_children(out, trak, &path, &mut |out, kind, body| {
        out.extend_from_slice(body);
        if matches!(&kind, b"hvc1" | b"hev1") {
            out.extend(mdcv(m));
            out.extend(clli(m));
        }
    })
}

/// The handler name is what ffmpeg and the players built on it list as the track's name.
fn named(out: &mut Vec<u8>, trak: &[u8], name: &str) -> Option<()> {
    edit_into(out, trak, &[b"mdia", b"hdlr"], &mut |out, hdlr| {
        // version and flags, pre_defined, handler type and three reserved words come before the name
        if hdlr.len() < 24 {
            out.extend_from_slice(hdlr);
        } else {
            out.extend_from_slice(&hdlr[..24]);
            out.extend_from_slice(name.as_bytes());
            out.push(0);
        }
    })
}

/// Rewrites the body at the end of `path` through `f`. An stsd keeps its version and entry count,
/// and a visual sample entry its 78 bytes of fields, ahead of the boxes inside.
fn edit(data: &[u8], path: &[&[u8; 4]], f: &mut dyn FnMut(&[u8]) -> Vec<u8>) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    edit_into(&mut out, data, path, &mut |out, body| out.extend(f(body)))?;
    Some(out)
}

// Fill sizes after the edit so nested boxes need no intermediate copies.
fn write_box(out: &mut Vec<u8>, kind: &[u8; 4], put: impl FnOnce(&mut Vec<u8>) -> Option<()>) -> Option<()> {
    let start = out.len();
    out.extend_from_slice(&[0; 4]);
    out.extend_from_slice(kind);
    put(out)?;
    let size = u32::try_from(out.len() - start).ok()?;
    out[start..start + 4].copy_from_slice(&size.to_be_bytes());
    Some(())
}

fn edit_into(out: &mut Vec<u8>, data: &[u8], path: &[&[u8; 4]], f: &mut impl FnMut(&mut Vec<u8>, &[u8])) -> Option<()> {
    let (parent, leaf) = match path {
        [parent @ .., leaf] => (parent, Some(*leaf)),
        [] => (path, None),
    };
    edit_children(out, data, parent, &mut |out, kind, body| {
        if leaf == Some(&kind) {
            f(out, body);
        } else {
            out.extend_from_slice(body);
        }
    })
}

// Visit the children of each matching container, so hvc1 and hev1 can
// both be labelled without rebuilding the video track twice.
fn edit_children(
    out: &mut Vec<u8>,
    data: &[u8],
    path: &[&[u8; 4]],
    f: &mut impl FnMut(&mut Vec<u8>, [u8; 4], &[u8]),
) -> Option<()> {
    for (kind, body) in boxes(data)? {
        write_box(out, &kind, |out| {
            match path {
                [] => f(out, kind, body),
                [first, rest @ ..] if **first == kind => {
                    let skip = header(&kind);
                    out.extend_from_slice(body.get(..skip)?);
                    edit_children(out, &body[skip..], rest, f)?;
                }
                _ => out.extend_from_slice(body),
            }
            Some(())
        })?;
    }
    Some(())
}

fn header(kind: &[u8; 4]) -> usize {
    match kind {
        b"stsd" => 8,
        b"hvc1" | b"hev1" | b"avc1" => 78,
        _ => 0,
    }
}

fn boxes(data: &[u8]) -> Option<Vec<([u8; 4], &[u8])>> {
    let mut found = Vec::new();
    visit_boxes(data, |kind, body| found.push((kind, body)))?;
    Some(found)
}

fn visit_boxes<'a>(mut data: &'a [u8], mut visit: impl FnMut([u8; 4], &'a [u8])) -> Option<()> {
    while !data.is_empty() {
        let size = u32::from_be_bytes(data.get(..4)?.try_into().ok()?) as usize;
        let kind: [u8; 4] = data.get(4..8)?.try_into().ok()?;
        let (start, size) = match size {
            0 => (8, data.len()),
            1 => (16, u64::from_be_bytes(data.get(8..16)?.try_into().ok()?) as usize),
            n => (8, n),
        };
        visit(kind, data.get(start..size)?);
        data = &data[size..];
    }
    Some(())
}

fn boxed(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
    [&(body.len() as u32 + 8).to_be_bytes(), kind, body].concat()
}

/// Mastering display colour volume: primaries in green, blue, red order as in the hevc sei, in
/// 0.00002 steps of xy, then max and min luminance in 0.0001 nits.
fn mdcv(m: Mastering) -> Vec<u8> {
    let xy = |p: [f32; 2]| p.map(|v| ((v / 0.00002).round() as u16).to_be_bytes()).concat();
    let nits = |v: f32| ((v * 10_000.0).round() as u32).to_be_bytes().to_vec();
    let [red, green, blue, white] = m.primaries;
    boxed(b"mdcv", &[xy(green), xy(blue), xy(red), xy(white), nits(m.max), nits(m.min)].concat())
}

/// Content light level: MaxCLL then MaxFALL in whole nits.
fn clli(m: Mastering) -> Vec<u8> {
    boxed(b"clli", &[(m.max.round() as u16).to_be_bytes(), (m.average.round() as u16).to_be_bytes()].concat())
}

#[cfg(test)]
mod tests {
    use super::*;

    const PANEL: Mastering = Mastering {
        primaries: [[0.68, 0.32], [0.265, 0.69], [0.15, 0.06], [0.3127, 0.329]],
        min: 0.05,
        max: 1000.0,
        average: 400.0,
    };

    #[test]
    fn stretches_borrow_resident_packets_and_keep_the_newest_frame_boundary() {
        let packet = |pts| Arc::new(Packet { pts, duration: 1, key: true, data: vec![7] });
        let pts = |p: &Arc<Packet>| p.pts;
        let mut frames: Vec<_> = (0..STRETCH + 1).map(|_| packet(5)).collect();
        frames[STRETCH - 2] = packet(80);
        frames[STRETCH] = packet(100);
        let audio = vec![[1, 5, 80, 80, 81, 100, 101].map(packet).to_vec()];
        let lanes = clip_lanes(&audio, 5, 101, pts);
        let mut calls = 0;
        stretches(&frames, lanes, pts, Ok, |video, sound| {
            let (expected, heard) = match calls {
                0 => (&frames[..STRETCH], &audio[0][1..4]),
                1 => (&frames[STRETCH..], &audio[0][4..6]),
                _ => panic!("unexpected batch"),
            };
            assert!(std::ptr::eq(video, expected));
            assert!(std::ptr::eq(sound[0], heard));
            assert!(video.iter().chain(heard).all(|p| Arc::strong_count(p) == 1));
            calls += 1;
            Ok(())
        })
        .unwrap();
        assert_eq!(calls, 2);
    }

    #[test]
    fn stretches_stop_before_writing_a_batch_with_a_failed_audio_read() {
        let frames = vec![1; STRETCH + 1];
        let lanes: Vec<&[i64]> = vec![&[1, 3], &[1, 4]];
        let mut batches = 0;
        let result = stretches(
            &frames,
            lanes,
            |&p| p,
            |sound| if sound == [4] { Err(Error::from_hresult(E_READ)) } else { Ok(sound) },
            |_, _| {
                batches += 1;
                Ok(())
            },
        );
        assert_eq!(result.unwrap_err().code(), E_READ);
        assert_eq!(batches, 1);
    }

    #[test]
    fn interleaving_skips_early_audio_and_preserves_every_tie_in_lane_order() {
        let packet = |pts, id| Arc::new(Packet { pts, duration: 1, key: true, data: vec![id] });
        let run = |audio: &[Vec<Arc<Packet>>]| {
            let mut ids = Vec::new();
            interleave(0, std::iter::once(Ok(packet(3, 5))), &[8, 2, 1], audio, 3, |lane, p| {
                ids.push((lane, p.data[0]));
                Ok(())
            })
            .unwrap();
            ids
        };
        let mut audio = vec![vec![packet(1, 0), packet(3, 1), packet(3, 2)], vec![packet(3, 3), packet(4, 6)]];
        let expected = [(8, 1), (8, 2), (2, 3), (0, 5), (2, 6)];
        assert_eq!(run(&audio), expected);
        audio[0].rotate_left(1); // out of order, so use the stable sort
        audio[1].reverse();
        assert_eq!(run(&audio), expected);
        audio[1].reverse();
        audio[0].rotate_right(1);
        audio.push(vec![packet(3, 4)]);
        assert_eq!(run(&audio), [(8, 1), (8, 2), (2, 3), (1, 4), (0, 5), (2, 6)]);
    }

    #[test]
    fn wide_merge_uses_lane_order_even_after_a_tie_or_empty_lane() {
        let lane = |times: &[i64]| {
            times.iter().map(|&pts| Arc::new(Packet { pts, duration: 1, key: true, data: vec![] })).collect::<Vec<_>>()
        };
        let audio = [lane(&[1, 4, 4, 6]), lane(&[1]), lane(&[]), lane(&[3, 4, 6]), lane(&[4, 4, 7])];
        let mut written = Vec::new();
        interleave(0, lane(&[4]).into_iter().map(Ok), &[9, 8, 7, 6, 5], &audio, 2, |id, packet| {
            written.push((id, packet.pts));
            Ok(())
        })
        .unwrap();
        assert_eq!(written, [(6, 3), (9, 4), (9, 4), (6, 4), (5, 4), (5, 4), (0, 4), (9, 6), (6, 6), (5, 7)]);
    }

    #[test]
    fn interleaving_releases_each_frame_before_loading_the_next() {
        let packet = |pts| Packet { pts, duration: 1, key: true, data: vec![7] };
        let mut last = std::sync::Weak::new();
        let video = [0, 2, 4].into_iter().map(|pts| {
            assert!(last.upgrade().is_none());
            let frame = Arc::new(packet(pts));
            last = Arc::downgrade(&frame);
            Ok(frame)
        });
        let sound = [vec![Arc::new(packet(2))], vec![Arc::new(packet(1)), Arc::new(packet(2)), Arc::new(packet(5))]];
        let mut written = Vec::new();
        interleave(0, video, &[1, 2], &sound, 0, |lane, p| {
            written.push((lane, p.pts));
            Ok(())
        })
        .unwrap();
        assert!(last.upgrade().is_none());
        assert_eq!(written, [(0, 0), (2, 1), (1, 2), (2, 2), (0, 2), (0, 4), (2, 5)]);

        // A failed read must not flush the remaining sound or request another frame.
        let frames = [Ok(Arc::new(packet(0))), Err(Error::from_hresult(E_READ))];
        let video = frames.into_iter().chain(std::iter::from_fn(|| panic!("read past failure")));
        let mut written = Vec::new();
        let error = interleave(0, video, &[1], &sound[..1], 0, |lane, p| {
            written.push((lane, p.pts));
            Ok(())
        })
        .unwrap_err();
        assert_eq!(error.code(), E_READ);
        assert_eq!(written, [(0, 0)]);
    }

    #[test]
    fn a_failed_finish_keeps_the_recording_for_recovery() {
        let partial = std::env::temp_dir().join(format!("clip-finish-{}.mp4.clip-part", std::process::id()));
        // no such folder, so the final rename fails
        let path = partial.with_extension("missing").join("clip.mp4");
        std::fs::write(&partial, boxed(b"moov", &[])).unwrap();
        let file = OpenOptions::new().write(true).open(&partial).unwrap();
        let sink = Sink::Own(Fragments { file, sequence: 0, tracks: Vec::new() });
        let writer = Writer { sink: Some(sink), fragments: true, base: 0, path, partial: partial.clone() };
        assert_eq!(writer.finish(&[], None).unwrap_err().code(), E_RENAME);
        recover(&partial).unwrap();
        std::fs::remove_file(partial).unwrap();
    }

    #[test]
    fn a_crash_before_freeing_the_old_moov_keeps_the_new_labels() {
        let path = std::env::temp_dir().join(format!("clip-label-{}.mp4", std::process::id()));
        let sound = boxed(b"mdia", &boxed(b"hdlr", &[0; 24]));
        let tracks = [boxed(b"trak", &[]), boxed(b"trak", &sound)].concat();
        let old = boxed(b"moov", &tracks);
        let media = boxed(b"mdat", &[1, 2, 3]);
        std::fs::write(&path, [old.clone(), media.clone()].concat()).unwrap();
        label(&path, &["game"], None).unwrap();
        let new = labelled_moov(&tracks, &["game"], None).unwrap();
        let labelled = std::fs::read(&path).unwrap();
        assert_eq!(&labelled[4..8], b"free");
        std::fs::write(&path, [old, media, new.clone()].concat()).unwrap();
        assert_eq!(moov_of(&path).unwrap(), new);
        recover(&path).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), labelled);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn child_keeps_the_first_match_and_checks_the_rest() {
        let first = boxed(b"hdlr", b"first");
        let last = boxed(b"hdlr", b"last");
        let both = [first, last].concat();
        let path = &[b"mdia", b"hdlr"];
        assert_eq!(child(&boxed(b"mdia", &both), path), Some(&b"first"[..]));
        let short = &both[..both.len() - 1];
        assert_eq!(child(&boxed(b"mdia", short), path), None);
        let mut trailing = boxed(b"mdia", &both);
        trailing.push(0);
        assert_eq!(child(&trailing, path), None);
    }

    #[test]
    fn nested_edits_patch_every_size_without_touching_siblings() {
        let entry = |v: &[u8]| boxed(b"hvc1", &[&[7; 78][..], &boxed(b"hvcC", v), &boxed(b"skip", b"v")].concat());
        let pair = |a: &[u8], b: &[u8]| boxed(b"stsd", &[&[0, 0, 0, 0, 0, 0, 0, 2][..], &entry(a), &entry(b)].concat());
        let path = [b"stsd", b"hvc1", b"hvcC"];
        let mut out = boxed(b"free", b"before");
        let mut expected = out.clone();
        expected.extend(pair(b"one!", b"two!"));
        edit_into(&mut out, &pair(b"one", b"two"), &path, &mut |out, data| {
            out.extend_from_slice(data);
            out.push(b'!');
        })
        .unwrap();
        assert_eq!(out, expected);
        let short = boxed(b"stsd", &[&[0; 8][..], &boxed(b"hvc1", &[0; 77])].concat());
        assert!(edit(&short, &path, &mut |_| Vec::new()).is_none());
    }

    #[test]
    fn labels_cover_both_hevc_entries_but_not_avc() {
        let entries = [b"hvc1", b"avc1", b"hev1"].map(|kind| boxed(kind, &[0; 78]));
        let stsd = boxed(b"stsd", &[&[0, 0, 0, 0, 0, 0, 0, 3][..], &entries.concat()].concat());
        let video = boxed(b"mdia", &boxed(b"minf", &boxed(b"stbl", &stsd)));
        let file = labelled_moov(&boxed(b"trak", &video), &[], Some(PANEL)).unwrap();
        let stsd = child(&file, &[b"moov", b"trak", b"mdia", b"minf", b"stbl", b"stsd"]).unwrap();
        let entries = boxes(&stsd[8..]).unwrap();
        assert_eq!(entries.len(), 3);
        let hdr = [mdcv(PANEL), clli(PANEL)].concat();
        assert_eq!(&entries[0].1[78..], hdr);
        assert_eq!(entries[1].1, [0; 78]);
        assert_eq!(&entries[2].1[78..], hdr);
    }

    #[test]
    fn labels_land_in_the_right_boxes() {
        let hdlr = |kind: &[u8; 4]| boxed(b"hdlr", &[&[0; 8][..], kind, &[0; 12], b"Handler\0"].concat());
        let entry = boxed(b"hvc1", &[&[0; 78][..], &boxed(b"hvcC", &[1, 2, 3])].concat());
        let stsd = boxed(b"stsd", &[&[0, 0, 0, 0, 0, 0, 0, 1][..], &entry].concat());
        let video = boxed(b"mdia", &[hdlr(b"vide"), boxed(b"minf", &boxed(b"stbl", &stsd))].concat());
        let sound = boxed(b"mdia", &hdlr(b"soun"));
        let moov = [boxed(b"mvhd", &[0; 4]), boxed(b"trak", &video), boxed(b"trak", &sound)].concat();

        let out = labelled_moov(&moov, &["game"], Some(PANEL)).unwrap();
        let traks: Vec<_> = boxes(&out[8..]).unwrap().into_iter().filter(|(kind, _)| kind == b"trak").collect();
        let entry =
            |last: &'static [u8; 4]| child(traks[0].1, &[b"mdia", b"minf", b"stbl", b"stsd", b"hvc1", last]).unwrap();
        assert_eq!(entry(b"hvcC"), [1, 2, 3]);
        let mdcv = entry(b"mdcv");
        // green x comes first, max luminance follows the four points
        assert_eq!(u16::from_be_bytes([mdcv[0], mdcv[1]]), 13250);
        assert_eq!(u32::from_be_bytes([mdcv[16], mdcv[17], mdcv[18], mdcv[19]]), 10_000_000);
        assert_eq!(entry(b"clli"), [0x03, 0xE8, 0x01, 0x90]);
        assert_eq!(&child(traks[1].1, &[b"mdia", b"hdlr"]).unwrap()[24..], b"game\0");
        assert_eq!(&child(traks[0].1, &[b"mdia", b"hdlr"]).unwrap()[24..], b"Handler\0");
    }

    #[test]
    fn probe_reads_back_what_labels_wrote() {
        let be = |v: u32| v.to_be_bytes();
        let hdlr = |kind: &[u8; 4]| boxed(b"hdlr", &[&[0; 8][..], kind, &[0; 12], b"Handler\0"].concat());
        let entry = boxed(b"hvc1", &[0; 78]);
        let stsd = boxed(b"stsd", &[&[0, 0, 0, 0, 0, 0, 0, 1][..], &entry].concat());
        let stts = boxed(b"stts", &[&[0; 4][..], &be(1), &be(300), &be(1500)].concat());
        let mdhd = boxed(b"mdhd", &[&[0; 12][..], &be(90_000), &be(450_000)].concat());
        let minf = boxed(b"minf", &boxed(b"stbl", &[stsd, stts].concat()));
        let video = boxed(b"mdia", &[mdhd, hdlr(b"vide"), minf].concat());
        let sound = || boxed(b"trak", &boxed(b"mdia", &hdlr(b"soun")));
        let mvhd = boxed(b"mvhd", &[&[0; 12][..], &be(1000), &be(5500)].concat());
        let moov = [mvhd, boxed(b"trak", &video), sound(), sound()].concat();

        let labelled = labelled_moov(&moov, &["game", "voice"], Some(PANEL)).unwrap();
        let probe = read_moov(&labelled).unwrap();
        assert_eq!(probe.seconds, 5.5);
        assert_eq!(probe.fps, 60.0);
        assert_eq!(probe.tracks, ["game", "voice"]);
        let mastering = probe.mastering.unwrap();
        assert!((mastering.max - PANEL.max).abs() < 0.01 && (mastering.average - PANEL.average).abs() < 0.5);
        assert!((mastering.primaries[1][0] - PANEL.primaries[1][0]).abs() < 0.0001);
    }

    #[test]
    fn large_probes_skip_sample_tables_without_losing_metadata_or_reordering_handlers() {
        let be = |v: u32| v.to_be_bytes();
        let hdlr = |kind: &[u8; 4]| boxed(b"hdlr", &[&[0; 8][..], kind, &[0; 12], b"mic\0extra"].concat());
        let entry = boxed(b"hev1", &[&[0; 78][..], &mdcv(PANEL), &clli(PANEL)].concat());
        let stsd = boxed(b"stsd", &[&[0; 8][..], &entry].concat());
        let stts = boxed(b"stts", &[&[0; 12][..], &be(1500), &vec![1; 128 * 1024]].concat());
        let sizes = boxed(b"stsz", &vec![2; 256 * 1024]);
        let table = boxed(b"stbl", &[stts, sizes, stsd].concat());
        let mdhd = boxed(b"mdhd", &[&[0; 12][..], &be(90_000)].concat());
        let media = boxed(b"mdia", &[mdhd, boxed(b"minf", &table), hdlr(b"vide")].concat());
        let video = boxed(b"trak", &media);
        let audio = boxed(b"trak", &boxed(b"mdia", &[hdlr(b"soun"), hdlr(b"vide"), boxed(b"minf", &table)].concat()));
        let mut mvhd = [0; 20];
        mvhd[0] = 1;
        let movie = boxed(b"mvhd", &[&mvhd[..], &be(1000), &5500u64.to_be_bytes()].concat());
        let data = boxed(b"moov", &[movie, video, audio].concat());
        let small = skim_moov(&mut std::io::Cursor::new(&data), data.len() as u64, Fields::Probe).unwrap();
        assert!(small.len() < 1024);
        for bytes in [&data, &small] {
            let probe = read_moov(bytes).unwrap();
            assert_eq!(probe.seconds, 5.5);
            assert_eq!(probe.fps, 60.0);
            assert_eq!(probe.tracks, ["mic"]);
            assert!((probe.mastering.unwrap().max - PANEL.max).abs() < 0.01);
        }
    }

    #[test]
    fn skimming_preserves_an_empty_first_match_and_falls_back_on_unusual_boxes() {
        let skim = |data: &[u8]| skim_moov(&mut std::io::Cursor::new(data), data.len() as u64, Fields::Probe);
        let duplicate = boxed(b"moov", &[boxed(b"mvhd", &[]), boxed(b"mvhd", &[0; 32])].concat());
        assert!(read_moov(&skim(&duplicate).unwrap()).is_none());
        let bad = boxed(b"moov", &[&boxed(b"mvhd", &[0; 32])[..], &[0]].concat());
        assert!(skim(&bad).is_none());
        let crowded = boxed(b"moov", &boxed(b"free", &[0; 8192]).repeat(20));
        assert!(skim(&crowded).is_none());
    }

    #[test]
    fn audio_frame_sizes_keep_track_order_and_require_every_declared_entry() {
        let track = |kind: &[u8; 4], words: &[u32]| {
            let handler = boxed(b"hdlr", &[&[0; 8][..], kind, &[0; 12], b"game\0"].concat());
            let body: Vec<_> = words.iter().flat_map(|x| x.to_be_bytes()).collect();
            let table = boxed(b"minf", &boxed(b"stbl", &boxed(b"stsz", &body)));
            boxed(b"trak", &boxed(b"mdia", &[handler, table].concat()))
        };
        let video = track(b"vide", &[0, 0, 1, 6000]);
        let variable = track(b"soun", &[0, 0, 3, 250, 257, 521, 900]);
        let fixed = track(b"soun", &[0, 300, 2]);
        let empty = track(b"soun", &[0, 0, 0]);
        let movie = boxed(b"moov", &[variable, video, fixed, empty].concat());
        assert_eq!(read_frame_sizes(&movie, 600).unwrap(), [vec![250, 257, 521], vec![300, 300], vec![]]);
        let short = boxed(b"moov", &track(b"soun", &[0, 0, 2, 250]));
        assert!(read_frame_sizes(&short, 600).is_none());
        // two samples of 300 bytes don't fit a file of 599
        assert!(read_frame_sizes(&movie, 599).is_none());
        let huge = boxed(b"moov", &track(b"soun", &[0, 1, u32::MAX]));
        assert!(read_frame_sizes(&huge, 600).is_none());
        for data in [&movie, &short, &huge] {
            for len in [599, 600] {
                let skimmed = skim_frame_sizes(&mut std::io::Cursor::new(data), data.len() as u64, len);
                assert_eq!(skimmed, read_frame_sizes(data, len));
            }
        }
    }

    #[test]
    fn a_box_longer_than_the_file_is_refused() {
        let path = std::env::temp_dir().join(format!("clip-long-box-{}.mp4", std::process::id()));
        // the second size brings the walk back to the start of the file if it wraps
        for size in [u64::MAX - 8, u64::MAX - 15, 1 << 40] {
            for kind in [b"moov", b"free"] {
                let wide = [&1u32.to_be_bytes()[..], kind, &size.to_be_bytes()].concat();
                std::fs::write(&path, [boxed(b"free", &[0; 8]), wide].concat()).unwrap();
                assert!(probe(&path).is_err());
                assert!(frame_sizes(&path).is_err());
                assert!(defragment(&path).is_err());
            }
        }
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn large_audio_tables_read_from_their_own_offsets_in_track_order() {
        let handler = |kind: &[u8; 4]| boxed(b"hdlr", &[&[0; 8][..], kind, &[0; 12]].concat());
        let table = |entries: &[u8]| boxed(b"minf", &boxed(b"stbl", entries));
        let video =
            boxed(b"trak", &boxed(b"mdia", &[handler(b"vide"), table(&boxed(b"stsz", &vec![0; 300_000]))].concat()));
        let count = 32_771u32;
        let mut entries = vec![0; 8];
        entries.extend(count.to_be_bytes());
        for size in 0..count {
            entries.extend(size.to_be_bytes());
        }
        // Extended size header, late handler, and a duplicate stsz that must not win.
        let mut wide = [1u32.to_be_bytes(), *b"stsz"].concat();
        wide.extend((16 + entries.len() as u64).to_be_bytes());
        wide.extend(entries);
        wide.extend(boxed(b"stsz", &[]));
        let sound = boxed(b"trak", &boxed(b"mdia", &[table(&wide), handler(b"soun"), handler(b"vide")].concat()));
        let body = boxed(b"moov", &[video, sound].concat());
        let mut file = std::io::Cursor::new([vec![0; 55], body.clone()].concat());
        file.set_position(55);
        let index = skim_moov(&mut file, body.len() as u64, Fields::AudioSizes).unwrap();
        assert!(index.len() < 512);
        file.set_position(55);
        let sizes = skim_frame_sizes(&mut file, body.len() as u64, u64::MAX).unwrap();
        assert_eq!(sizes, read_frame_sizes(&body, u64::MAX).unwrap());
        assert_eq!(sizes, [(0..count).collect::<Vec<_>>()]);
        let path = std::env::temp_dir().join(format!("clip-audio-tables-{}.mp4", std::process::id()));
        std::fs::write(&path, [boxed(b"free", &[0; 47]), body].concat()).unwrap();
        assert_eq!(frame_sizes(&path).unwrap(), sizes);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn sample_table_backfills_implicit_offsets_and_sync_samples_when_needed() {
        let mut samples = Samples::default();
        let sample = |offset| Sample { offset, size: 1, duration: 1 };
        for i in 0..3 {
            samples.push(sample(i), 0, true);
        }
        let stbl = table(b"desc", &samples);
        assert!(child(&stbl, &[b"ctts"]).is_none());
        assert!(child(&stbl, &[b"stss"]).is_none());
        samples.push(sample(3), 9, false);
        samples.push(sample(4), 0, true);
        let stbl = table(b"desc", &samples);
        let words = |kind: &[u8; 4]| -> Vec<u32> {
            child(&stbl, &[kind]).unwrap()[4..].as_chunks::<4>().0.iter().map(|&w| u32::from_be_bytes(w)).collect()
        };
        assert_eq!(words(b"ctts"), [3, 3, 0, 1, 9, 1, 0]);
        assert_eq!(words(b"stss"), [4, 1, 2, 3, 5]);
    }

    #[test]
    fn sample_table_stores_one_offset_per_run_and_counts_only_longer_runs() {
        let mut samples = Samples::default();
        for offset in [0, 5, 10, 11, 12, 20, 21, 22, 30, 40, 41] {
            samples.push(Sample { offset, size: 1, duration: 10 }, 0, true);
        }
        assert_eq!(samples.offsets, [0, 5, 10, 20, 30, 40]);
        assert_eq!(samples.counts, [(3, 3), (4, 3), (6, 2)]);
        let stbl = table(b"desc", &samples);
        let chunks = child(&stbl, &[b"stsc"]).unwrap();
        let words: Vec<_> = chunks[4..].as_chunks::<4>().0.iter().map(|&w| u32::from_be_bytes(w)).collect();
        assert_eq!(words, [4, 1, 1, 1, 3, 3, 1, 5, 1, 1, 6, 2, 1]);
    }

    #[test]
    fn sample_table_keeps_signed_offsets_and_wide_chunk_runs() {
        let start = u32::MAX as u64 - 4;
        let mut samples = Samples::default();
        let mut add = |delta, duration, offset: i32, sync| {
            samples.push(Sample { offset: start + delta, size: 2, duration }, offset as u32, sync);
        };
        add(0, 3, -1, false);
        add(2, 3, -1, true);
        add(6, 2, 0, true);
        add(8, 2, 5, false);
        add(14, 3, 5, false);
        let stbl = table(b"desc", &samples);
        let words = |kind: &[u8; 4]| -> Vec<u32> {
            child(&stbl, &[kind]).unwrap()[4..].as_chunks::<4>().0.iter().map(|&w| u32::from_be_bytes(w)).collect()
        };
        assert_eq!(child(&stbl, &[b"stsd"]).unwrap(), b"desc");
        assert_eq!(words(b"stts"), [3, 2, 3, 2, 2, 1, 3]);
        assert_eq!(child(&stbl, &[b"ctts"]).unwrap()[0], 1);
        assert_eq!(words(b"ctts"), [3, 2, u32::MAX, 1, 0, 2, 5]);
        assert_eq!(words(b"stss"), [2, 2, 3]);
        assert_eq!(words(b"stsz"), [2, 5]);
        assert_eq!(words(b"stsc"), [2, 1, 2, 1, 3, 1, 1]);
        assert_eq!(words(b"co64"), [3, 0, u32::MAX - 4, 1, 1, 1, 9]);
        assert!(child(&stbl, &[b"stco"]).is_none());
    }

    #[test]
    fn defragment_turns_whole_fragments_into_a_plain_mp4() {
        let be = |v: u32| v.to_be_bytes();
        let full = |kind: &[u8; 4], flags: u32, body: &[u8]| boxed(kind, &[&be(flags)[..], body].concat());
        let hdlr = |kind: &[u8; 4]| boxed(b"hdlr", &[&[0; 8][..], kind, &[0; 12], b"Handler\0"].concat());
        let trak = |id: u32, kind: &[u8; 4], entry: &[u8; 4], scale: u32| {
            let tkhd = full(b"tkhd", 0, &[&[0; 8][..], &be(id), &[0; 68]].concat());
            let mdhd = full(b"mdhd", 0, &[&[0; 8][..], &be(scale), &[0; 8]].concat());
            let stsd = full(b"stsd", 0, &[&be(1)[..], &boxed(entry, &[0; 78])].concat());
            let minf = boxed(b"minf", &boxed(b"stbl", &stsd));
            boxed(b"trak", &[tkhd, boxed(b"mdia", &[mdhd, hdlr(kind), minf].concat())].concat())
        };
        let trex = |id: u32, duration: u32, size: u32, flags: u32| {
            full(b"trex", 0, &[be(id), be(1), be(duration), be(size), be(flags)].concat())
        };
        let (sync, later) = (0x0200_0000, 0x1_0000);
        let mvex = boxed(b"mvex", &[trex(1, 1000, 0, later), trex(2, 1024, 9, sync)].concat());
        let mvhd = full(b"mvhd", 0, &[&[0; 8][..], &be(1000), &[0; 84]].concat());
        let moov = boxed(
            b"moov",
            &[mvhd, trak(1, b"vide", b"avc1", 30_000), trak(2, b"soun", b"mp4a", 48_000), mvex].concat(),
        );
        let mut file = [boxed(b"ftyp", b"isom"), moov].concat();
        let fill = |sizes: &[u32], first: u8| -> Vec<u8> {
            sizes.iter().zip(first..).flat_map(|(&size, byte)| vec![byte; size as usize]).collect()
        };
        // as media foundation writes them: absolute offsets and every field in the trun
        let moof = |base: u64| {
            let video = [
                full(b"tfhd", 0x1, &[&be(1)[..], &base.to_be_bytes()].concat()),
                full(
                    b"trun",
                    0xf01,
                    &[be(2), be(0), be(1000), be(3), be(sync), be(0), be(1000), be(4), be(later), be(500)].concat(),
                ),
            ];
            let sound = [
                full(b"tfhd", 0x1, &[&be(2)[..], &(base + 7).to_be_bytes()].concat()),
                full(b"trun", 0x301, &[be(3), be(0), be(1024), be(5), be(1024), be(6), be(1024), be(7)].concat()),
            ];
            let trafs = [boxed(b"traf", &video.concat()), boxed(b"traf", &sound.concat())];
            boxed(b"moof", &[full(b"mfhd", 0, &be(1)), trafs.concat()].concat())
        };
        let start = file.len() as u64;
        let base = start + moof(0).len() as u64 + 8;
        let media = [fill(&[3, 4], 0x10), fill(&[5, 6, 7], 0x40)].concat();
        file.extend([moof(base), boxed(b"mdat", &media)].concat());
        // the other way: offsets from the moof, sizes and flags from the trex defaults
        let moof = |into: u32| {
            let video = [
                full(b"tfhd", 0x2_0000, &be(1)),
                full(b"trun", 0x205, &[be(2), be(into), be(sync), be(2), be(3)].concat()),
            ];
            let sound = [full(b"tfhd", 0x2_0000, &be(2)), full(b"trun", 0x1, &[be(2), be(into + 5)].concat())];
            let trafs = [boxed(b"traf", &video.concat()), boxed(b"traf", &sound.concat())];
            boxed(b"moof", &[full(b"mfhd", 0, &be(2)), trafs.concat()].concat())
        };
        let into = moof(0).len() as u32 + 8;
        let media = [fill(&[2, 3], 0x12), fill(&[9, 9], 0x43)].concat();
        file.extend([moof(into), boxed(b"mdat", &media)].concat());
        let path = std::env::temp_dir().join(format!("clip-endless-run-{}.mp4", std::process::id()));
        let run = [full(b"tfhd", 0x2_0000, &be(2)), full(b"trun", 0, &be(u32::MAX))].concat();
        let endless = boxed(b"moof", &boxed(b"traf", &run));
        std::fs::write(&path, [&file[..start as usize], &endless, &boxed(b"mdat", &[0; 8])].concat()).unwrap();
        assert!(defragment(&path).is_err(), "more samples than the file has bytes");
        std::fs::remove_file(&path).unwrap();

        // Consuming earlier indexes in memory must never retire them on disk
        // if a complete later fragment has a malformed index.
        let path = std::env::temp_dir().join(format!("clip-defragment-{}.mp4", std::process::id()));
        let broken = [file.as_slice(), &boxed(b"moof", b"bad"), &boxed(b"mdat", &media)].concat();
        std::fs::write(&path, &broken).unwrap();
        assert!(defragment(&path).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), broken);

        // cut off mid fragment, as a crash leaves it
        file.extend(&moof(into)[..]);
        file.extend(&boxed(b"mdat", &media)[..12]);

        std::fs::write(&path, &file[..start as usize + 20]).unwrap();
        assert!(defragment(&path).is_err(), "no whole fragment to keep");
        std::fs::write(&path, &file).unwrap();
        defragment(&path).unwrap();
        let data = std::fs::read(&path).unwrap();
        let kinds: Vec<[u8; 4]> = boxes(&data).unwrap().into_iter().map(|(kind, _)| kind).collect();
        assert_eq!(kinds, [*b"ftyp", *b"free", *b"free", *b"mdat", *b"free", *b"mdat", *b"moov"]);
        let probe = probe(&path).unwrap();
        assert_eq!((probe.seconds, probe.fps), (0.133, 30.0));
        assert_eq!(frame_sizes(&path).unwrap(), [[5, 6, 7, 9, 9]]);

        let moov = moov_of(&path).unwrap();
        let moov = child(&moov, &[b"moov"]).unwrap();
        assert!(child(moov, &[b"mvex"]).is_none());
        let words = |stbl: &[u8], kind: &[u8; 4]| -> Vec<u32> {
            child(stbl, &[kind]).unwrap()[4..].chunks(4).map(|w| u32::from_be_bytes(w.try_into().unwrap())).collect()
        };
        let traks: Vec<_> = boxes(moov).unwrap().into_iter().filter(|(kind, _)| kind == b"trak").collect();
        let mut firsts = Vec::new();
        for (_, trak) in &traks {
            let stbl = child(trak, &[b"mdia", b"minf", b"stbl"]).unwrap();
            let (stco, stsc, stsz) = (words(stbl, b"stco"), words(stbl, b"stsc"), words(stbl, b"stsz"));
            let sizes = match stsz[0] {
                0 => stsz[2..].to_vec(),
                size => vec![size; stsz[1] as usize],
            };
            let mut sizes = sizes.into_iter();
            for (chunk, &offset) in stco[1..].iter().enumerate() {
                let row = stsc[1..].chunks(3).rfind(|row| row[0] as usize <= chunk + 1).unwrap();
                let mut at = offset as usize;
                for size in sizes.by_ref().take(row[1] as usize) {
                    assert!(data[at..at + size as usize].iter().all(|&b| b == data[at]));
                    firsts.push(data[at]);
                    at += size as usize;
                }
            }
        }
        assert_eq!(firsts, [0x10, 0x11, 0x12, 0x13, 0x40, 0x41, 0x42, 0x43, 0x44]);
        let video = child(traks[0].1, &[b"mdia", b"minf", b"stbl"]).unwrap();
        assert_eq!(words(video, b"stss"), [2, 1, 3]);
        assert_eq!(words(video, b"ctts"), [3, 1, 0, 1, 500, 2, 0]);

        defragment(&path).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), data, "a plain mp4 is left alone");
        // a crash after the new moov landed but before the old indexes were freed
        let mut cut = data.clone();
        let mut at = 0;
        for (i, (_, body)) in boxes(&data).unwrap().into_iter().enumerate() {
            match i {
                1 => cut[at + 4..at + 8].copy_from_slice(b"moov"),
                2 | 4 => cut[at + 4..at + 8].copy_from_slice(b"moof"),
                _ => {}
            }
            at += body.len() + 8;
        }
        std::fs::write(&path, &cut).unwrap();
        defragment(&path).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), data, "the next start finishes freeing them");

        std::fs::write(&path, &file).unwrap();
        std::fs::write(beside(&path, NAMES), "game").unwrap();
        recover(&path).unwrap();
        assert_eq!(super::probe(&path).unwrap().tracks, ["game"]);
        assert!(!beside(&path, NAMES).exists(), "the names go once they're in the moov");
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn fragment_offsets_span_four_gib_and_skip_empty_tracks() {
        let tracks = [6, 8, 11].map(|id| Track { id, scale: 48_000, decoded: 1 << 36, held: None });
        let sample = |data| Pending { pts: 0, duration: 1, key: true, data };
        let video = Payload::Video(vec![&[0x26, 1, 7], &[2, 1]]);
        let runs = [
            vec![(sample(Payload::Held(vec![4, 5])), 9), (sample(video), 11)],
            Vec::new(),
            vec![(sample(Payload::Audio(&[8, 9, 10])), 3)],
        ];
        let start = (1u64 << 32) - 16;
        let fragment = fragment_bytes(start, 42, &tracks, &runs).unwrap();
        let top = boxes(&fragment).unwrap();
        let [(moof, header), (mdat, data)] = top[..] else { panic!("expected one moof and mdat") };
        assert_eq!((&moof, &mdat), (b"moof", b"mdat"));
        assert_eq!(data, [4, 5, 0, 0, 0, 3, 0x26, 1, 7, 0, 0, 0, 2, 2, 1, 8, 9, 10]);
        let base = start + (fragment.len() - data.len()) as u64;
        let mut offsets = Vec::new();
        for (kind, body) in boxes(header).unwrap() {
            if &kind == b"traf" {
                let tfhd = child(body, &[b"tfhd"]).unwrap();
                let id = u32::from_be_bytes(tfhd[4..8].try_into().unwrap());
                let at = u64::from_be_bytes(tfhd[8..16].try_into().unwrap());
                offsets.push((id, at));
                assert_eq!(child(body, &[b"tfdt"]).unwrap()[4..], (1u64 << 36).to_be_bytes());
            }
        }
        assert_eq!(offsets, [(6, base), (11, base + 15)]);
    }

    #[test]
    fn own_fragments_rebuild_into_the_samples_written() {
        let be = |v: u32| v.to_be_bytes();
        let full = |kind: &[u8; 4], body: &[u8]| boxed(kind, &[&[0; 4][..], body].concat());
        let hdlr = |kind: &[u8; 4]| boxed(b"hdlr", &[&[0; 8][..], kind, &[0; 12], b"Handler\0"].concat());
        // as media foundation leaves a plain mp4 of one frame
        let trak = |id: u32, kind: &[u8; 4], entry: &[u8; 4], scale: u32| {
            let tkhd = full(b"tkhd", &[&[0; 8][..], &be(id), &[0; 68]].concat());
            let edts = boxed(b"edts", &full(b"elst", &[0; 16]));
            let mdhd = full(b"mdhd", &[&[0; 8][..], &be(scale), &[0; 8]].concat());
            let stsd = full(b"stsd", &[&be(1)[..], &boxed(entry, &[0; 78])].concat());
            let stts = full(b"stts", &[be(1), be(1), be(1000)].concat());
            let minf = boxed(b"minf", &boxed(b"stbl", &[stsd, stts].concat()));
            boxed(b"trak", &[tkhd, edts, boxed(b"mdia", &[mdhd, hdlr(kind), minf].concat())].concat())
        };
        let mvhd = full(b"mvhd", &[&[0; 8][..], &be(1000), &[0; 84]].concat());
        let moov = [mvhd, trak(1, b"vide", b"hvc1", 30_000), trak(2, b"soun", b"mp4a", 48_000)].concat();
        let moov = [moov, trak(3, b"soun", b"mp4a", 48_000)].concat();
        let (moov, tracks) = emptied(&moov).unwrap();
        let found: Vec<(u32, u64)> = tracks.iter().map(|t| (t.id, t.scale)).collect();
        assert_eq!(found, [(1, 30_000), (2, 48_000), (3, 48_000)]);
        assert!(child(&moov, &[b"trak", b"edts"]).is_none());
        assert_eq!(child(&moov, &[b"mvex", b"trex"]).unwrap()[4..8], be(1));

        let path = std::env::temp_dir().join(format!("clip-fragments-{}.mp4", std::process::id()));
        std::fs::write(&path, [boxed(b"ftyp", b"isom"), boxed(b"moov", &moov)].concat()).unwrap();
        let file = OpenOptions::new().read(true).write(true).open(&path).unwrap();
        let mut own = Fragments { file, sequence: 0, tracks };
        let (frame, tick) = (333_334, 213_333);
        let packet = |pts: i64, duration: i64, key: bool, data: &[u8]| {
            Arc::new(Packet { pts: 1_000 + pts, duration, key, data: data.to_vec() })
        };
        // the vps leaves the keyframe, the access unit delimiter and slices stay
        let video = [
            packet(0, frame, true, &[0, 0, 0, 1, 0x40, 1, 7, 0, 0, 0, 1, 0x46, 1, 0x50, 0, 0, 1, 0x26, 1, 5, 5]),
            packet(frame, frame, false, &[0, 0, 0, 1, 0x02, 1, 9]),
            packet(2 * frame, frame, false, &[0, 0, 1, 0x02, 1, 8, 8]),
        ];
        let sound: Vec<_> = (0..5).map(|i| packet(i * tick, tick, true, &vec![i as u8; 6 + i as usize])).collect();
        own.write(&video[..2], &[sound[..2].to_vec(), Vec::new()], 1_000).unwrap();
        own.write(&video[2..], &[sound[2..4].to_vec(), Vec::new()], 1_000).unwrap();

        let crashed = path.with_extension("crashed.mp4");
        std::fs::copy(&path, &crashed).unwrap();
        std::fs::write(beside(&crashed, NAMES), "game\nvoice").unwrap();
        std::fs::write(beside(&crashed, SCREEN), [mdcv(PANEL), clli(PANEL)].concat()).unwrap();
        recover(&crashed).unwrap();
        let probe = super::probe(&crashed).unwrap();
        assert_eq!((probe.tracks, probe.fps), (vec!["game".to_string(), "voice".to_string()], 30.0));
        assert!((probe.mastering.unwrap().max - PANEL.max).abs() < 0.01);
        assert_eq!(frame_sizes(&crashed).unwrap(), [vec![6, 7, 8], vec![]], "the newest sample waits for the next");
        std::fs::remove_file(&crashed).unwrap();

        own.write(&[], &[sound[4..].to_vec(), Vec::new()], 1_000).unwrap();
        own.flush().unwrap();
        drop(own);
        // Complete mdat boxes contain the video before the audio, including the final flush.
        let fragmented = std::fs::read(&path).unwrap();
        let data: Vec<_> = boxes(&fragmented)
            .unwrap()
            .into_iter()
            .filter_map(|(kind, data)| (&kind == b"mdat").then_some(data))
            .collect();
        assert_eq!(data.len(), 4);
        assert_eq!(data[0], [&[0, 0, 0, 3, 0x46, 1, 0x50, 0, 0, 0, 4, 0x26, 1, 5, 5][..], &[0; 6]].concat());
        assert_eq!(data[1], [&[0, 0, 0, 3, 0x02, 1, 9][..], &[1; 7], &[2; 8]].concat());
        assert_eq!(data[2], [3; 9]);
        assert_eq!(data[3], [&[0, 0, 0, 4, 0x02, 1, 8, 8][..], &[4; 10]].concat());
        defragment(&path).unwrap();
        assert_eq!(frame_sizes(&path).unwrap(), [vec![6, 7, 8, 9, 10], vec![]]);
        let moov = moov_of(&path).unwrap();
        let stbl = child(&moov, &[b"moov", b"trak", b"mdia", b"minf", b"stbl"]).unwrap();
        let words = |kind: &[u8; 4]| -> Vec<u32> {
            child(stbl, &[kind]).unwrap()[4..].chunks(4).map(|w| u32::from_be_bytes(w.try_into().unwrap())).collect()
        };
        assert_eq!(words(b"stts"), [1, 3, 1000], "a frame is 1000 units at 30000 a second");
        assert_eq!(words(b"stss"), [1, 1]);
        assert_eq!(words(b"stsz"), [0, 3, 15, 7, 8]);
        let data = std::fs::read(&path).unwrap();
        let at = words(b"stco")[1] as usize;
        assert_eq!(data[at..at + 15], [0, 0, 0, 3, 0x46, 1, 0x50, 0, 0, 0, 4, 0x26, 1, 5, 5], "length prefixed");
        std::fs::remove_file(&path).unwrap();
    }
}
