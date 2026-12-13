//! What clip itself costs the machine, for the quick panel.

use std::sync::{Arc, Mutex, Weak};
use std::time::Instant;

use serde::Serialize;
use windows::core::HSTRING;
use windows::Win32::Foundation::FILETIME;
use windows::Win32::System::Performance::{
    PdhAddEnglishCounterW, PdhCloseQuery, PdhCollectQueryData, PdhGetFormattedCounterArrayW, PdhOpenQueryW,
    PDH_CSTATUS_VALID_DATA, PDH_FMT_COUNTERVALUE_ITEM_W, PDH_FMT_DOUBLE, PDH_HCOUNTER, PDH_HQUERY, PDH_MORE_DATA,
};
use windows::Win32::System::ProcessStatus::{
    K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS, PROCESS_MEMORY_COUNTERS_EX,
};
use windows::Win32::System::Threading::{GetCurrentProcess, GetProcessTimes};

#[derive(Serialize)]
pub struct Cost {
    /// share of the whole cpu, in percent, once there is a span to measure over
    cpu: Option<f64>,
    /// bytes clip has committed, which is mostly the buffer
    memory: u64,
    /// how busy the gpu's video encoder is with clip's frames, in percent, while one runs
    encoder: Option<f64>,
}

/// Capture and export can overlap. Only live hardware encoders own a strong reference;
/// the panel can notice a stop and restart even when both happened between two reads.
#[derive(Default)]
pub struct Encoders(Mutex<Weak<()>>);

pub static ENCODERS: Encoders = Encoders(Mutex::new(Weak::new()));

impl Encoders {
    pub fn track(&self, hardware: bool) -> Option<Arc<()>> {
        hardware.then(|| {
            let mut active = self.0.lock().expect("encoders poisoned");
            active.upgrade().unwrap_or_else(|| {
                let session = Arc::new(());
                *active = Arc::downgrade(&session);
                session
            })
        })
    }

    fn active(&self) -> Option<Weak<()>> {
        let active = self.0.lock().expect("encoders poisoned");
        (active.strong_count() != 0).then(|| active.clone())
    }
}

pub struct Meter {
    gpu: Option<Query>,
    last: (Instant, u64),
}

struct Query {
    active: Weak<()>,
    query: PDH_HQUERY,
    counter: PDH_HCOUNTER,
}

// the handles are only used by whoever holds the meter
unsafe impl Send for Query {}

impl Meter {
    pub fn new() -> Self {
        Self { gpu: encoder_query(), last: (Instant::now(), busy()) }
    }

    pub fn read(&mut self) -> Cost {
        let (then, was) = std::mem::replace(&mut self.last, (Instant::now(), busy()));
        let wall = self.last.0 - then;
        let cores = std::thread::available_parallelism().map_or(1, |n| n.get()) as f64;
        let cpu = (wall.as_millis() >= 500).then(|| (self.last.1 - was) as f64 / 1e5 / wall.as_secs_f64() / cores);
        Cost { cpu, memory: memory(), encoder: self.encoder() }
    }

    fn encoder(&mut self) -> Option<f64> {
        if self.gpu.as_ref().is_none_or(|gpu| gpu.active.strong_count() == 0) {
            self.gpu = encoder_query();
        }
        let gpu = self.gpu.as_ref()?;
        let busiest = unsafe { busiest(gpu.query, gpu.counter) };
        // the encoder's engines only show up once a session uses them, so look again next time
        if busiest.is_err() {
            self.gpu = None;
            self.gpu = encoder_query();
        }
        busiest.ok().flatten()
    }
}

impl Drop for Query {
    fn drop(&mut self) {
        unsafe { PdhCloseQuery(self.query) };
    }
}

/// The video encode engines this process uses, one instance per engine.
fn encoder_query() -> Option<Query> {
    // The first PDH query can load several MB even when there is no GPU encoder.
    let active = ENCODERS.active()?;
    let mut query = PDH_HQUERY::default();
    let path = format!("\\GPU Engine(pid_{}_*engtype_VideoEncode)\\Utilization Percentage", std::process::id());
    unsafe {
        if PdhOpenQueryW(None, 0, &mut query) != 0 {
            return None;
        }
        let mut gpu = Query { active, query, counter: PDH_HCOUNTER::default() };
        if PdhAddEnglishCounterW(query, &HSTRING::from(path), 0, &mut gpu.counter) != 0 {
            return None;
        }
        PdhCollectQueryData(query);
        Some(gpu)
    }
}

/// The busiest engine since the last call, `Err` while there are none to read.
unsafe fn busiest(query: PDH_HQUERY, counter: PDH_HCOUNTER) -> Result<Option<f64>, u32> {
    let status = unsafe { PdhCollectQueryData(query) };
    if status != 0 {
        return Err(status);
    }
    let (mut size, mut count) = (0, 0);
    let status = unsafe { PdhGetFormattedCounterArrayW(counter, PDH_FMT_DOUBLE, &mut size, &mut count, None) };
    if status != PDH_MORE_DATA {
        return Err(status);
    }
    let mut items =
        vec![PDH_FMT_COUNTERVALUE_ITEM_W::default(); size as usize / size_of::<PDH_FMT_COUNTERVALUE_ITEM_W>() + 1];
    let status = unsafe {
        PdhGetFormattedCounterArrayW(counter, PDH_FMT_DOUBLE, &mut size, &mut count, Some(items.as_mut_ptr()))
    };
    if status != 0 {
        return Err(status);
    }
    let valid = items[..count as usize].iter().filter(|item| item.FmtValue.CStatus == PDH_CSTATUS_VALID_DATA);
    Ok(valid.map(|item| unsafe { item.FmtValue.Anonymous.doubleValue }).reduce(f64::max))
}

/// Cpu time this process has used, in 100 ns ticks.
fn busy() -> u64 {
    let ticks = |time: FILETIME| (time.dwHighDateTime as u64) << 32 | time.dwLowDateTime as u64;
    let (mut created, mut exited, mut kernel, mut user) = Default::default();
    let read = unsafe { GetProcessTimes(GetCurrentProcess(), &mut created, &mut exited, &mut kernel, &mut user) };
    read.map_or(0, |()| ticks(kernel) + ticks(user))
}

fn memory() -> u64 {
    let mut counters =
        PROCESS_MEMORY_COUNTERS_EX { cb: size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32, ..Default::default() };
    let ok = unsafe {
        K32GetProcessMemoryInfo(GetCurrentProcess(), (&raw mut counters).cast::<PROCESS_MEMORY_COUNTERS>(), counters.cb)
    };
    if ok.as_bool() {
        counters.PrivateUsage as u64
    } else {
        0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_overlapping_hardware_encoders_share_a_query_lifetime() {
        let encoders = Encoders::default();
        assert!(encoders.track(false).is_none());
        assert!(encoders.active().is_none());

        let capture = encoders.track(true).unwrap();
        let first = encoders.active().unwrap();
        let export = encoders.track(true).unwrap();
        drop(capture);
        assert!(first.ptr_eq(&encoders.active().unwrap()));
        drop(export);
        assert!(encoders.active().is_none());

        let _resume = encoders.track(true).unwrap();
        assert_eq!(first.strong_count(), 0);
        assert!(!first.ptr_eq(&encoders.active().unwrap()));
    }

    #[test]
    fn reads_its_own_cost() {
        let mut meter = Meter::new();
        let spin = Instant::now();
        while spin.elapsed().as_millis() < 600 {
            std::hint::black_box(0u64);
        }
        let cost = meter.read();
        assert!(cost.cpu.is_some_and(|cpu| cpu > 0.0 && cpu <= 100.0), "{:?}", cost.cpu);
        assert!(cost.memory > 1 << 20);
        // nothing encodes in a test
        assert_eq!(cost.encoder, None);
        assert!(meter.gpu.is_none());
    }
}
