use std::collections::VecDeque;
use std::fs::{File, OpenOptions};
use std::os::windows::fs::{FileExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Instant;

use windows::core::HSTRING;
use windows::Win32::Storage::FileSystem::{
    GetDiskFreeSpaceExW, SetFileAttributesW, FILE_ATTRIBUTE_HIDDEN, FILE_FLAG_DELETE_ON_CLOSE,
};
use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};

/// media foundation time base: 100 ns ticks
pub const SECOND: i64 = 10_000_000;

/// The longest buffer kept in memory, in seconds. Longer ones go to disk.
pub const IN_MEMORY: u32 = 600;

/// How much one of a ring's files on disk holds. Whole files go once they age out.
const SEGMENT: i64 = 60 * SECOND;

/// One timeline for every stream, in ticks since `start` on the performance counter that wasapi
/// stamps packets with and that `Instant` reads on windows.
#[derive(Clone, Copy)]
pub struct Clock {
    epoch: i64,
    pub started: Instant,
}

impl Clock {
    pub fn start() -> Self {
        Self { started: Instant::now(), epoch: counter() }
    }

    pub fn now(&self) -> i64 {
        counter() - self.epoch
    }

    /// Converts a performance counter reading already in 100 ns units, as wasapi reports them.
    pub fn at(&self, counter: i64) -> i64 {
        counter - self.epoch
    }
}

fn counter() -> i64 {
    let (mut count, mut frequency) = (0, 1);
    unsafe {
        let _ = QueryPerformanceCounter(&mut count);
        let _ = QueryPerformanceFrequency(&mut frequency);
    }
    (count as i128 * SECOND as i128 / frequency as i128) as i64
}

#[derive(Debug)]
pub struct Packet {
    pub pts: i64,
    pub duration: i64,
    pub key: bool,
    pub data: Vec<u8>,
}

/// A packet a ring holds, in memory or in one of its files, read back with [`Held::load`].
#[derive(Clone)]
pub struct Held {
    pub pts: i64,
    pub duration: i64,
    pub key: bool,
    pub len: usize,
    body: Body,
}

#[derive(Clone)]
enum Body {
    Memory(Arc<Packet>),
    Disk(Arc<File>, u64),
}

impl From<Arc<Packet>> for Held {
    fn from(packet: Arc<Packet>) -> Self {
        let (pts, duration, key, len) = (packet.pts, packet.duration, packet.key, packet.data.len());
        Self { pts, duration, key, len, body: Body::Memory(packet) }
    }
}

impl From<Packet> for Held {
    fn from(packet: Packet) -> Self {
        Arc::new(packet).into()
    }
}

impl Held {
    pub fn load(&self) -> std::io::Result<Arc<Packet>> {
        let (file, at) = match &self.body {
            Body::Memory(packet) => return Ok(packet.clone()),
            Body::Disk(file, at) => (file, *at),
        };
        let mut data = vec![0; self.len];
        read_at(file, at, &mut data)?;
        Ok(self.packet(data))
    }

    fn packet(&self, data: Vec<u8>) -> Arc<Packet> {
        Arc::new(Packet { pts: self.pts, duration: self.duration, key: self.key, data })
    }
}

fn read_at(file: &File, at: u64, data: &mut [u8]) -> std::io::Result<()> {
    let mut done = 0;
    while done < data.len() {
        match file.seek_read(&mut data[done..], at + done as u64)? {
            0 => return Err(std::io::ErrorKind::UnexpectedEof.into()),
            read => done += read,
        }
    }
    Ok(())
}

pub fn load(mut held: &[Held]) -> std::io::Result<Vec<Arc<Packet>>> {
    // A ten-second stretch contains hundreds of small adjacent AAC packets.
    // Read those together, but don't add an extra copy to large video frames.
    const SMALL: usize = 4096;
    const BATCH: usize = 16 * 1024;
    let mut packets = Vec::with_capacity(held.len());
    while let Some((first, rest)) = held.split_first() {
        if let Body::Disk(file, at) = &first.body {
            let mut size = 0;
            let mut count = 0;
            for sample in held {
                let Body::Disk(other, offset) = &sample.body else { break };
                if sample.len > SMALL || size + sample.len > BATCH {
                    break;
                }
                if !Arc::ptr_eq(file, other) || *offset != *at + size as u64 {
                    break;
                }
                size += sample.len;
                count += 1;
            }
            if count > 1 {
                let mut scratch = [0; BATCH];
                read_at(file, *at, &mut scratch[..size])?;
                let mut bytes = &scratch[..size];
                for sample in &held[..count] {
                    let (data, tail) = bytes.split_at(sample.len);
                    packets.push(sample.packet(data.to_vec()));
                    bytes = tail;
                }
                held = &held[count..];
                continue;
            }
        }
        packets.push(first.load()?);
        held = rest;
    }
    Ok(packets)
}

/// Where a session's long buffer goes: a hidden folder of files that windows deletes as soon as
/// clip lets go of them, also when it crashes.
#[derive(Clone)]
pub struct Spool {
    dir: PathBuf,
    session: String,
    /// why the drive stopped taking packets, for every ring of the session at once
    failed: Arc<OnceLock<String>>,
}

impl Spool {
    /// Opens `dir` for a buffer that needs `need` bytes, as long as the drive keeps [`ROOM`] free
    /// beside it.
    pub fn open(dir: &Path, need: u64) -> Result<Self, String> {
        static SESSIONS: AtomicU32 = AtomicU32::new(0);
        let free = room(dir);
        if free < need.saturating_add(ROOM) {
            let gb = |bytes: u64| (bytes as f64 / (1u64 << 30) as f64).ceil();
            return Err(format!("it needs {} GB and the drive has {} GB free", gb(need + ROOM), gb(free)));
        }
        std::fs::create_dir_all(dir).map_err(|e| format!("can't make {}: {e}", dir.display()))?;
        let _ = unsafe { SetFileAttributesW(&HSTRING::from(dir), FILE_ATTRIBUTE_HIDDEN) };
        let session = format!("{}.{}", std::process::id(), SESSIONS.fetch_add(1, Ordering::Relaxed));
        Ok(Self { dir: dir.into(), session, failed: Arc::default() })
    }

    pub fn failed(&self) -> Option<&str> {
        self.failed.get().map(String::as_str)
    }

    /// Deletes what a power cut left behind, while no session of this run has files there.
    pub fn clear(dir: &Path) {
        for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

// a long recording stops before the drive fills up, and a long buffer won't start that close
pub const ROOM: u64 = 2_000_000_000;

/// Free bytes on the drive `path` is on, or as many as it takes when the drive can't say.
pub fn room(path: &Path) -> u64 {
    let found = path.ancestors().find(|dir| dir.is_dir());
    let mut free = u64::MAX;
    if let Some(dir) = found {
        let _ = unsafe { GetDiskFreeSpaceExW(&HSTRING::from(dir), Some(&mut free), None, None) };
    }
    free
}

/// A ring's files in a spool, a new one every [`SEGMENT`] from a keyframe on.
struct Disk {
    spool: Spool,
    name: String,
    files: u32,
    /// the file being written, the pts it starts at and where the next packet goes
    open: Option<(Arc<File>, i64, u64)>,
}

impl Disk {
    fn write(&mut self, packet: &Packet) -> std::io::Result<Held> {
        if self.open.as_ref().is_none_or(|(_, started, _)| packet.key && packet.pts - started >= SEGMENT) {
            let path = self.spool.dir.join(format!("{}-{}-{}", self.spool.session, self.name, self.files));
            self.files += 1;
            let file = OpenOptions::new()
                .read(true)
                .write(true)
                .create_new(true)
                .custom_flags(FILE_FLAG_DELETE_ON_CLOSE.0)
                .open(path)?;
            self.open = Some((Arc::new(file), packet.pts, 0));
        }
        let (file, _, at) = self.open.as_mut().expect("opened above");
        let mut done = 0;
        while done < packet.data.len() {
            match file.seek_write(&packet.data[done..], *at + done as u64)? {
                0 => return Err(std::io::ErrorKind::WriteZero.into()),
                wrote => done += wrote,
            }
        }
        let body = Body::Disk(file.clone(), *at);
        *at += done as u64;
        Ok(Held { pts: packet.pts, duration: packet.duration, key: packet.key, len: done, body })
    }
}

/// Where one stream's packets go before its ring holds them: memory, or files in a spool. Written
/// by the stream's own thread, so the ring's lock is never held through disk writes.
pub struct Keep {
    disk: Option<Disk>,
    /// the spool failed since the ring was last filled
    fell: bool,
}

impl Keep {
    pub fn memory() -> Self {
        Self { disk: None, fell: false }
    }

    /// Keeps packets in files in `spool` named after `name`.
    pub fn spooled(spool: Spool, name: &str) -> Self {
        Self { disk: Some(Disk { spool, name: name.into(), files: 0, open: None }), fell: false }
    }

    // a drive that fills up or goes away keeps what it holds, and memory takes the rest
    pub fn hold(&mut self, packet: Packet) -> Held {
        if let Some(disk) = &mut self.disk {
            if disk.spool.failed().is_none() {
                match disk.write(&packet) {
                    Ok(held) => return held,
                    Err(e) => {
                        crate::log::write(format_args!("the long buffer's drive failed ({e}), keeping it in memory"));
                        let _ = disk.spool.failed.set(e.to_string());
                    }
                }
            }
            self.disk = None;
            self.fell = true;
        }
        packet.into()
    }

    /// Writes `packets` out, then hands them to `ring`.
    pub fn fill(&mut self, ring: &Mutex<Ring>, packets: Vec<Packet>) {
        let held: Vec<Held> = packets.into_iter().map(|packet| self.hold(packet)).collect();
        let mut ring = ring.lock().expect("ring poisoned");
        if std::mem::take(&mut self.fell) {
            ring.span = ring.span.min(IN_MEMORY as i64 * SECOND);
        }
        held.into_iter().for_each(|held| ring.push(held));
    }
}

/// Encoded packets covering at least `span` of the most recent stream, always starting on a keyframe.
/// Whole GOPs are evicted from the front so any snapshot decodes on its own.
pub struct Ring {
    packets: VecDeque<Held>,
    /// Live keys in the initial run of keyframes. For AAC, the packet queue is the entire index.
    prefix: std::ops::Range<usize>,
    /// Keys after the first non-key packet.
    keys: VecDeque<i64>,
    span: i64,
    /// Highest timestamp ever followed by an earlier packet in this ring.
    ordered_after: i64,
}

impl Ring {
    pub fn new(span: i64) -> Self {
        Self { packets: VecDeque::new(), prefix: 0..0, keys: VecDeque::new(), span, ordered_after: i64::MIN }
    }

    pub fn push(&mut self, packet: impl Into<Held>) {
        let held = packet.into();
        match self.packets.back() {
            None if !held.key => return,
            Some(last) if last.pts > held.pts => self.ordered_after = self.ordered_after.max(last.pts),
            _ => {}
        }
        if held.key {
            if self.prefix.end == self.packets.len() {
                self.prefix.end += 1;
            } else {
                self.keys.push_back(held.pts);
            }
        }
        let end = held.pts + held.duration;
        self.packets.push_back(held);
        while let Some(at) = self.second_key() {
            if end - at < self.span {
                break;
            }
            if self.prefix.is_empty() {
                self.keys.pop_front();
            } else {
                self.prefix.start += 1;
            }
            // Equal or reordered timestamps can keep an expired key's packet in the queue.
            let before = self.packets.len();
            while self.packets.front().is_some_and(|p| p.pts < at) {
                self.packets.pop_front();
            }
            let removed = before - self.packets.len();
            self.prefix.start = self.prefix.start.saturating_sub(removed);
            self.prefix.end = self.prefix.end.saturating_sub(removed);
        }
    }

    fn second_key(&self) -> Option<i64> {
        match self.prefix.len() {
            0 => self.keys.get(1).copied(),
            1 => self.keys.front().copied(),
            _ => Some(self.packets[self.prefix.start + 1].pts),
        }
    }

    /// Packets from the last keyframe at or before `since` through the newest one.
    pub fn since(&self, since: i64) -> Vec<Held> {
        // At MIN, either a MIN key matches or we fall back to the first live key.
        // Eviction leaves the front packet at or above the first live key's timestamp.
        if since == i64::MIN {
            return self.packets.iter().cloned().collect();
        }
        let prefix = self.packets.range(self.prefix.clone()).map(|p| p.pts);
        let mut keys = prefix.chain(self.keys.iter().copied());
        let Some(start) = keys.clone().rfind(|&k| k <= since).or_else(|| keys.next()) else {
            return Vec::new();
        };
        // Above every backwards step, the lower bound is safe to find by bisection.
        let from = if start > self.ordered_after {
            self.packets.partition_point(|p| p.pts < start)
        } else {
            self.packets.iter().take_while(|p| p.pts < start).count()
        };
        self.packets.range(from..).cloned().collect()
    }

    pub fn end(&self) -> Option<i64> {
        self.packets.back().map(|p| p.pts + p.duration)
    }
}

/// Packets for the next recording batch, with `after < pts <= upto`.
/// Once `after` covers every backwards step, packets above it form a sorted
/// suffix. Snapping back to a keyframe would only add already written packets.
/// Leave the lock before loading any packets, including those held on disk.
pub fn fresh(ring: &Mutex<Ring>, after: i64, upto: i64) -> Vec<Held> {
    let ring = ring.lock().expect("ring poisoned");
    if after < ring.ordered_after {
        // Preserve the keyframe selection and decode order for reordered packets.
        let held = ring.since(after);
        drop(ring);
        return held.into_iter().filter(|p| p.pts > after && p.pts <= upto).collect();
    }
    let packets = &ring.packets;
    if upto <= after || packets.back().is_none_or(|p| p.pts <= after) {
        return Vec::new();
    }
    let past = |pts| packets.iter().rposition(|p| p.pts <= pts).map_or(0, |i| i + 1);
    let start = past(after);
    let end = past(upto);
    packets.range(start..end).cloned().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const FRAME: i64 = SECOND / 10;

    fn feed(ring: &mut Ring, frames: i64, gop: i64) {
        for i in 0..frames {
            ring.push(Packet { pts: i * FRAME, duration: FRAME, key: i % gop == 0, data: vec![0; 100] });
        }
    }

    #[test]
    fn keeps_at_least_the_span_and_starts_on_a_keyframe() {
        let mut ring = Ring::new(3 * SECOND);
        feed(&mut ring, 100, 10);
        let all = ring.since(i64::MIN);
        assert!(all[0].key);
        let covered = ring.end().unwrap() - all[0].pts;
        assert!(covered >= 3 * SECOND, "covered {covered}");
        assert!(covered < 4 * SECOND, "kept a whole extra gop: {covered}");
    }

    #[test]
    fn drops_packets_before_the_first_keyframe() {
        let mut ring = Ring::new(SECOND);
        ring.push(Packet { pts: 0, duration: FRAME, key: false, data: vec![1] });
        assert!(ring.since(i64::MIN).is_empty());
        ring.push(Packet { pts: FRAME, duration: FRAME, key: true, data: vec![2] });
        assert_eq!(ring.since(i64::MIN).len(), 1);
    }

    #[test]
    fn small_spool_reads_stop_at_gaps_segments_and_resident_packets() {
        let dir = std::env::temp_dir().join(format!("clip-spool-batch-{}", std::process::id()));
        let mut keep = Keep::spooled(Spool::open(&dir, 0).unwrap(), "lane");
        let packet = |i: i64, size| Packet { pts: i * SECOND, duration: FRAME, key: true, data: vec![i as u8; size] };
        let resident = Arc::new(packet(4, 3));
        let mut held = vec![keep.hold(packet(0, 3)), keep.hold(packet(1, 23))];
        drop(keep.hold(packet(2, 10))); // an omitted packet between reads
        held.push(keep.hold(packet(3, 5)));
        held.push(resident.clone().into());
        for (i, size) in [(5, 0), (6, 40), (7, 8192), (8, 19), (60, 7), (61, 8)] {
            held.push(keep.hold(packet(i, size)));
        }
        let read = load(&held).unwrap();
        assert_eq!(read.len(), held.len());
        assert!(Arc::ptr_eq(&read[3], &resident));
        for (actual, expected) in read.iter().zip(&held) {
            let wanted = expected.load().unwrap();
            assert_eq!((actual.pts, actual.duration, actual.key), (wanted.pts, wanted.duration, wanted.key));
            assert_eq!(actual.data, wanted.data);
        }
        held.last_mut().unwrap().len += 1;
        assert_eq!(load(&held).unwrap_err().kind(), std::io::ErrorKind::UnexpectedEof);
        drop((held, keep));
        std::fs::remove_dir(&dir).unwrap();
    }

    #[test]
    fn a_spooled_ring_reads_back_what_memory_holds_and_lets_old_files_go() {
        let dir = std::env::temp_dir().join(format!("clip-spool-{}", std::process::id()));
        let (mut memory, mut disk) = (Ring::new(150 * SECOND), Ring::new(150 * SECOND));
        let mut keep = Keep::spooled(Spool::open(&dir, 0).unwrap(), "video");
        for i in 0..3000 {
            let packet =
                || Packet { pts: i * FRAME, duration: FRAME, key: i % 10 == 0, data: i.to_le_bytes().repeat(9) };
            memory.push(packet());
            disk.push(keep.hold(packet()));
        }
        let (kept, read) = (load(&memory.since(i64::MIN)).unwrap(), load(&disk.since(i64::MIN)).unwrap());
        assert_eq!(kept.len(), read.len());
        assert!(kept.iter().zip(&read).all(|(a, b)| (a.pts, a.key, &a.data) == (b.pts, b.key, &b.data)));
        let files = || std::fs::read_dir(&dir).unwrap().count();
        // 150 s back from 300 s reaches into the file started at 120 s
        assert_eq!(files(), 3);
        let snapshot = disk.since(i64::MIN);
        drop((disk, keep));
        assert_eq!(files(), 3, "a snapshot keeps its files");
        drop(snapshot);
        assert_eq!(files(), 0);
        std::fs::remove_dir(&dir).unwrap();
    }

    #[test]
    fn when_one_stream_s_drive_fails_every_ring_of_the_session_goes_back_to_memory() {
        let dir = std::env::temp_dir().join(format!("clip-spool-fail-{}", std::process::id()));
        let spool = Spool::open(&dir, 0).unwrap();
        let rings = [Mutex::new(Ring::new(2000 * SECOND)), Mutex::new(Ring::new(2000 * SECOND))];
        let mut keeps = [Keep::spooled(spool.clone(), "video"), Keep::spooled(spool.clone(), "lane0")];
        let packet = |i: i64| Packet { pts: i * FRAME, duration: FRAME, key: true, data: vec![7; 10] };
        keeps[0].fill(&rings[0], vec![packet(0)]);
        keeps[1].fill(&rings[1], vec![packet(0)]);
        // the video stream's file stops taking writes
        let stuck = dir.join("stuck");
        std::fs::write(&stuck, b"").unwrap();
        keeps[0].disk.as_mut().unwrap().open = Some((Arc::new(File::open(&stuck).unwrap()), 0, 0));
        keeps[0].fill(&rings[0], vec![packet(1)]);
        assert!(spool.failed().is_some());
        keeps[1].fill(&rings[1], vec![packet(1)]);
        for (keep, ring) in keeps.iter().zip(&rings) {
            assert!(keep.disk.is_none());
            let ring = ring.lock().unwrap();
            assert_eq!(ring.span, IN_MEMORY as i64 * SECOND);
            assert_eq!(load(&ring.since(i64::MIN)).unwrap().len(), 2, "nothing is lost on the way");
        }
        drop((rings, keeps));
        std::fs::remove_file(&stuck).unwrap();
        std::fs::remove_dir(&dir).unwrap();
    }

    #[test]
    fn recording_ranges_match_filtered_snapshots_across_eviction_and_reordering() {
        let ring = Mutex::new(Ring::new(12 * FRAME));
        let ids = |held: &[Held]| load(held).unwrap().iter().map(|p| p.data[0]).collect::<Vec<_>>();
        for i in 0..96 {
            let time = match i {
                9 | 49 => i - 1,
                15 | 41 => i - 7,
                51 => i + 8,
                _ => i,
            };
            let pts = time * FRAME;
            let packet = Packet { pts, duration: FRAME, key: i % 5 == 1, data: vec![i as u8] };
            ring.lock().unwrap().push(packet);
            for (after, upto) in [
                (i64::MIN, i64::MAX),
                (pts, i64::MAX),
                (pts - FRAME, pts),
                (pts - 8 * FRAME, pts - FRAME),
                (pts, pts - FRAME),
            ] {
                let snapshot = ring.lock().unwrap().since(after);
                let old: Vec<_> = snapshot.into_iter().filter(|p| p.pts > after && p.pts <= upto).collect();
                assert_eq!(ids(&fresh(&ring, after, upto)), ids(&old));
            }
        }
    }

    #[test]
    fn adjacent_keys_share_the_packet_index_until_the_first_non_key() {
        let mut ring = Ring::new(3);
        let push = |ring: &mut Ring, pts, key| ring.push(Packet { pts, duration: 1, key, data: vec![] });
        let times = |ring: &Ring, since| ring.since(since).iter().map(|p| p.pts).collect::<Vec<_>>();
        for pts in [0, 1, 1, 2] {
            push(&mut ring, pts, true);
        }
        assert_eq!(ring.keys.capacity(), 0);
        push(&mut ring, 3, false);
        assert_eq!(times(&ring, 1), [1, 1, 2, 3]);
        push(&mut ring, 4, true);
        assert_eq!(times(&ring, 3), [2, 3, 4]);
        push(&mut ring, 5, false);
        push(&mut ring, 3, true);
        assert_eq!(times(&ring, 4), [3, 4, 5, 3]);
        push(&mut ring, 6, false);
        assert_eq!(times(&ring, i64::MIN), [4, 5, 3, 6]);
        assert_eq!(ring.keys.len(), 1);
    }

    #[test]
    fn since_snaps_back_to_the_previous_keyframe() {
        let mut ring = Ring::new(10 * SECOND);
        feed(&mut ring, 50, 10);
        let clip = ring.since(25 * FRAME);
        assert_eq!(clip[0].pts, 20 * FRAME);
        assert!(clip[0].key);
        assert_eq!(clip.len(), 30);
        assert_eq!(ring.since(-5).first().unwrap().pts, 0);
    }
}
