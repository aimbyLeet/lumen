//! The GPU's load as Task Manager shows it (the "GPU Engine" performance
//! counters), for the programs' logs: when frames came late or stopped, was
//! the GPU busy, and was it busy with Lumen or with something else.
//!
//! A user's client dropped its decode queue for 21 minutes and nothing on this
//! side reproduced it (2026-12-14): the next time, the log says what the GPU
//! did. `start` once; a thread samples every `EVERY` (a sample takes the
//! counters of every process: not on a hot path); `now` gives the last sample
//! as a line, `take_summary` the load since the last summary.

use std::collections::HashMap;
use std::sync::{Mutex, Once};
use std::time::{Duration, Instant};

use windows::Win32::System::Performance::{
    PDH_FMT_COUNTERVALUE_ITEM_W, PDH_FMT_DOUBLE, PDH_HCOUNTER, PDH_HQUERY, PDH_MORE_DATA,
    PdhAddEnglishCounterW, PdhCollectQueryData, PdhGetFormattedCounterArrayW, PdhOpenQueryW,
};
use windows::core::{PCWSTR, w};

const EVERY: Duration = Duration::from_secs(2);
/// A sample older than this is not "now" (the sampler stopped or stalls).
const FRESH: Duration = Duration::from_secs(5);
/// 3D at or above this: the GPU is busy.
const BUSY_PCT: f32 = 90.0;

/// One sample, in % of an engine (the busiest engine of each kind, as Task
/// Manager's columns).
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Load {
    pub d3: f32,
    /// The share of `d3` this process takes.
    pub d3_ours: f32,
    pub decode: f32,
    pub encode: f32,
}

impl Load {
    /// "3D 97 % (this program 4 %), video decode 35 %, video encode 0 %".
    pub fn line(&self) -> String {
        format!(
            "3D {:.0} % (this program {:.0} %), video decode {:.0} %, video encode {:.0} %",
            self.d3, self.d3_ours, self.decode, self.encode
        )
    }
}

/// The load since the last summary.
#[derive(Debug, Default)]
struct Summary {
    samples: u32,
    sum: Load,
    max: Load,
    busy: u32,
}

impl Summary {
    fn add(&mut self, l: Load) {
        self.samples += 1;
        self.sum.d3 += l.d3;
        self.sum.d3_ours += l.d3_ours;
        self.sum.decode += l.decode;
        self.sum.encode += l.encode;
        self.max.d3 = self.max.d3.max(l.d3);
        self.max.d3_ours = self.max.d3_ours.max(l.d3_ours);
        self.max.decode = self.max.decode.max(l.decode);
        self.max.encode = self.max.encode.max(l.encode);
        if l.d3 >= BUSY_PCT {
            self.busy += 1;
        }
    }

    fn line(&self) -> Option<String> {
        let n = self.samples as f32;
        (self.samples > 0).then(|| {
            format!(
                "GPU over {} s: 3D average {:.0} %, max {:.0} %, at {BUSY_PCT:.0} % or more for {} s (this program average {:.0} %, max {:.0} %); video decode average {:.0} %, max {:.0} %; video encode average {:.0} %, max {:.0} %",
                self.samples as u64 * EVERY.as_secs(),
                self.sum.d3 / n,
                self.max.d3,
                self.busy as u64 * EVERY.as_secs(),
                self.sum.d3_ours / n,
                self.max.d3_ours,
                self.sum.decode / n,
                self.max.decode,
                self.sum.encode / n,
                self.max.encode
            )
        })
    }
}

struct State {
    last: Option<(Load, Instant)>,
    summary: Summary,
}

const IDLE: Load = Load {
    d3: 0.0,
    d3_ours: 0.0,
    decode: 0.0,
    encode: 0.0,
};
static STATE: Mutex<State> = Mutex::new(State {
    last: None,
    summary: Summary {
        samples: 0,
        sum: IDLE,
        max: IDLE,
        busy: 0,
    },
});
static STARTED: Once = Once::new();

/// Starts sampling (once per process; later calls do nothing). Counters that
/// cannot be read: the lines are simply not there.
pub fn start() {
    STARTED.call_once(|| {
        let _ = std::thread::Builder::new()
            .name("gpu-load".into())
            .spawn(sample_forever);
    });
}

/// The last sample as a line, when there is a fresh one.
pub fn now() -> Option<String> {
    let s = STATE.lock().unwrap();
    let (l, at) = s.last?;
    (at.elapsed() < FRESH).then(|| format!("GPU: {}", l.line()))
}

/// The load since the last summary (or the start), and a new summary begins.
pub fn take_summary() -> Option<String> {
    std::mem::take(&mut STATE.lock().unwrap().summary).line()
}

fn sample_forever() {
    let Some(q) = Query::open() else {
        println!("GPU load: the performance counters cannot be read; not logged");
        return;
    };
    let me = std::process::id();
    loop {
        std::thread::sleep(EVERY);
        let Some(items) = q.sample() else { continue };
        let l = aggregate(items.iter().map(|(n, v)| (n.as_str(), *v)), me);
        let mut s = STATE.lock().unwrap();
        s.last = Some((l, Instant::now()));
        s.summary.add(l);
    }
}

/// Open for the process's life (the sampler never ends): never closed.
struct Query {
    q: PDH_HQUERY,
    c: PDH_HCOUNTER,
}

impl Query {
    fn open() -> Option<Self> {
        let mut q = PDH_HQUERY::default();
        let mut c = PDH_HCOUNTER::default();
        // SAFETY: out-pointers to locals; the path is a static wide string.
        unsafe {
            if PdhOpenQueryW(PCWSTR::null(), 0, &mut q) != 0 {
                return None;
            }
            if PdhAddEnglishCounterW(q, w!("\\GPU Engine(*)\\Utilization Percentage"), 0, &mut c)
                != 0
            {
                return None;
            }
            // A rate needs two samples: this is the first.
            PdhCollectQueryData(q);
        }
        Some(Self { q, c })
    }

    /// (instance, %) of every engine of every process now.
    fn sample(&self) -> Option<Vec<(String, f64)>> {
        // SAFETY: the buffer is sized by the first call and 8-aligned (u64),
        // as PDH_FMT_COUNTERVALUE_ITEM_W needs; names point into it.
        unsafe {
            if PdhCollectQueryData(self.q) != 0 {
                return None;
            }
            let (mut size, mut n) = (0u32, 0u32);
            if PdhGetFormattedCounterArrayW(self.c, PDH_FMT_DOUBLE, &mut size, &mut n, None)
                != PDH_MORE_DATA
            {
                return None;
            }
            let mut buf = vec![0u64; (size as usize).div_ceil(8)];
            let items = buf.as_mut_ptr().cast::<PDH_FMT_COUNTERVALUE_ITEM_W>();
            if PdhGetFormattedCounterArrayW(self.c, PDH_FMT_DOUBLE, &mut size, &mut n, Some(items))
                != 0
            {
                return None;
            }
            let mut out = Vec::with_capacity(n as usize);
            for i in 0..n as usize {
                let it = &*items.add(i);
                if it.FmtValue.CStatus != 0 || it.szName.is_null() {
                    continue;
                }
                let Ok(name) = it.szName.to_string() else {
                    continue;
                };
                out.push((name, it.FmtValue.Anonymous.doubleValue));
            }
            Some(out)
        }
    }
}

/// Instances look like `pid_1234_luid_0x0_0xD1C2_phys_0_eng_3_engtype_VideoDecode`:
/// (pid, the engine — `luid…eng_3` —, its kind).
fn parse(name: &str) -> Option<(u32, &str, &str)> {
    let rest = name.strip_prefix("pid_")?;
    let (pid, rest) = rest.split_once('_')?;
    let (engine, kind) = rest.split_once("_engtype_")?;
    Some((pid.parse().ok()?, engine, kind))
}

/// Per engine, the processes' shares add up; per kind, the busiest engine.
fn aggregate<'a>(items: impl Iterator<Item = (&'a str, f64)>, me: u32) -> Load {
    let mut engines: HashMap<(&str, &str), (f64, f64)> = HashMap::new();
    for (name, v) in items {
        let Some((pid, engine, kind)) = parse(name) else {
            continue;
        };
        let e = engines.entry((engine, kind)).or_default();
        e.0 += v;
        if pid == me {
            e.1 += v;
        }
    }
    let mut l = Load::default();
    for ((_, kind), (all, ours)) in engines {
        let (all, ours) = (all.min(100.0) as f32, ours.min(100.0) as f32);
        match kind {
            "3D" => {
                if all > l.d3 {
                    l.d3 = all;
                    l.d3_ours = ours;
                }
            }
            "VideoDecode" => l.decode = l.decode.max(all),
            "VideoEncode" => l.encode = l.encode.max(all),
            _ => {}
        }
    }
    l
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn engines_add_up_per_engine_and_the_busiest_counts() {
        let items = [
            ("pid_10_luid_0x0_0xA_phys_0_eng_0_engtype_3D", 60.0),
            ("pid_20_luid_0x0_0xA_phys_0_eng_0_engtype_3D", 30.0),
            ("pid_20_luid_0x0_0xA_phys_0_eng_5_engtype_3D", 5.0),
            ("pid_20_luid_0x0_0xA_phys_0_eng_3_engtype_VideoDecode", 40.0),
            ("pid_20_luid_0x0_0xA_phys_0_eng_4_engtype_VideoDecode", 10.0),
            ("pid_10_luid_0x0_0xA_phys_0_eng_7_engtype_Copy", 99.0),
            ("not an engine", 50.0),
        ];
        let l = aggregate(items.into_iter(), 20);
        assert_eq!(
            l,
            Load {
                d3: 90.0,
                d3_ours: 30.0,
                decode: 40.0,
                encode: 0.0
            }
        );
        assert_eq!(
            parse("pid_7_luid_0x0_0x1_phys_0_eng_2_engtype_VideoEncode"),
            Some((7, "luid_0x0_0x1_phys_0_eng_2", "VideoEncode"))
        );
    }

    #[test]
    fn a_summary_says_averages_maxima_and_busy_time() {
        let mut s = Summary::default();
        assert_eq!(s.line(), None);
        s.add(Load {
            d3: 100.0,
            d3_ours: 2.0,
            decode: 20.0,
            encode: 0.0,
        });
        s.add(Load {
            d3: 50.0,
            d3_ours: 4.0,
            decode: 40.0,
            encode: 0.0,
        });
        let line = s.line().unwrap();
        assert!(line.starts_with("GPU over 4 s: 3D average 75 %, max 100 %, at 90 % or more for 2 s (this program average 3 %, max 4 %)"), "{line}");
    }
}

/// `cargo test -p desktop --release gpu::live -- --ignored --nocapture`: this machine's counters.
#[cfg(test)]
mod live {
    #[test]
    #[ignore]
    fn reads_this_machines_counters() {
        let q = super::Query::open().expect("the GPU Engine counters");
        for _ in 0..3 {
            std::thread::sleep(super::EVERY);
            let items = q.sample().expect("a sample");
            let l = super::aggregate(
                items.iter().map(|(n, v)| (n.as_str(), *v)),
                std::process::id(),
            );
            println!("{} instances: {}", items.len(), l.line());
        }
    }
}
