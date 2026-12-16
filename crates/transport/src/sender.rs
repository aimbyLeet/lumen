//! Background sender: frame datagrams go through a [`Pacer`], control
//! datagrams bypass it and leave immediately.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::net::UdpLink;
use crate::pacing::{Pacer, PacerConfig};

/// Longest sleep between looks at the channel; channel waits are avoided
/// because their timeouts follow the coarse system tick on Windows.
const NAP: Duration = Duration::from_millis(1);
/// The most of a late wake-up the pacer makes up for ([`Pacer::catch_up`]):
/// a Windows tick and some. More is a host too busy to keep any pace; a
/// make-up burst of 20 ms is 375 kB at 150 Mbit/s.
const CATCH_UP: Duration = Duration::from_millis(20);
/// How late a short sleep wakes: Windows wakes a sleeping thread on its timer's
/// 0.5 ms tick (asking for 100-450 µs here woke 230-680 µs late, p50).
const OS_TICK: Duration = Duration::from_micros(600);

/// The bucket the pacer gets: the burst asked for, but at least what the rate
/// earns in one [`OS_TICK`], since the sender sleeps between releases instead
/// of spinning (spinning to each release of 8 KiB bursts at 150 Mbit/s took
/// ~28 % of a core on the host).
fn bucket(cfg: PacerConfig) -> PacerConfig {
    let per_tick = (cfg.rate_bps as u128 * OS_TICK.as_nanos() / 8 / 1_000_000_000) as usize;
    PacerConfig {
        rate_bps: cfg.rate_bps,
        burst_bytes: cfg.burst_bytes.max(per_tick + 1500),
    }
}

/// Numbers (and seals) a paced datagram as it leaves.
pub type SealPaced = Box<dyn FnMut(&mut Vec<u8>) + Send>;

enum Msg {
    /// The datagrams of one frame of video stream (pacer lane) `.0`.
    Paced(u8, Vec<Vec<u8>>),
    Now(Vec<u8>),
    SetRate(u64),
    SetPacing {
        rate_bps: u64,
        burst_bytes: usize,
    },
    Seal(SealPaced),
    /// The sender is dropped: stop even if a [`NowSender`] keeps the channel.
    Quit,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SenderStats {
    pub datagrams: u64,
    pub bytes: u64,
    pub send_errors: u64,
    /// Datagrams still waiting in the pacer at the last update.
    pub queued: usize,
    /// Bytes of frame data (paced) sent.
    pub paced_bytes: u64,
    /// Bits the pace allowed while frame data waited (the bucket when data
    /// came to an empty queue, then the rate times the time the queue was not
    /// empty), never more than the data there was to send: `paced_bytes * 8`
    /// far below it means the sender could not keep up with its own pace (it
    /// woke too late), not the network.
    pub owed_bits: u64,
    /// The pace now, bit/s.
    pub rate_bps: u64,
    /// How late the sender woke for a release it slept for, counted by
    /// [`WAKE_LATE_BOUNDS_MS`]: `[i]` — later than bound `i - 1`, not later
    /// than bound `i` (the last: later than the last bound).
    pub wake_late: [u64; WAKE_LATE_BUCKETS],
}

/// Upper bounds (ms) of the [`SenderStats::wake_late`] buckets but the last.
pub const WAKE_LATE_BOUNDS_MS: [u64; WAKE_LATE_BUCKETS - 1] = [1, 2, 4, 8, 16];
pub const WAKE_LATE_BUCKETS: usize = 6;

fn wake_late_bucket(late: Duration) -> usize {
    let ms = late.as_micros();
    WAKE_LATE_BOUNDS_MS
        .iter()
        .position(|&b| ms <= u128::from(b) * 1000)
        .unwrap_or(WAKE_LATE_BUCKETS - 1)
}

pub struct PacedSender {
    tx: Option<Sender<Msg>>,
    stats: Arc<Mutex<SenderStats>>,
    /// The pacer's [`Pacer::queue_delay`], µs, as of the sender's last look.
    queue_delay_us: Arc<AtomicU64>,
    thread: Option<JoinHandle<()>>,
}

impl PacedSender {
    pub fn new(link: UdpLink, cfg: PacerConfig) -> Self {
        Self::with_thread_init(link, cfg, || {})
    }

    /// As [`new`](Self::new); `init` runs first on the sender's thread (the
    /// host raises its priority there: this crate does not know Windows).
    pub fn with_thread_init(
        link: UdpLink,
        cfg: PacerConfig,
        init: impl FnOnce() + Send + 'static,
    ) -> Self {
        let (tx, rx) = mpsc::channel();
        let stats = Arc::new(Mutex::new(SenderStats::default()));
        let queue_delay_us = Arc::new(AtomicU64::new(0));
        let (st, qd) = (stats.clone(), queue_delay_us.clone());
        let thread = thread::Builder::new()
            .name("paced-sender".into())
            .spawn(move || {
                init();
                run(link, cfg, rx, st, qd)
            })
            .expect("spawn paced-sender");
        PacedSender {
            tx: Some(tx),
            stats,
            queue_delay_us,
            thread: Some(thread),
        }
    }

    /// Queues the datagrams of one frame behind the pacer.
    pub fn send_paced(&self, datagrams: Vec<Vec<u8>>) {
        self.post(Msg::Paced(0, datagrams));
    }

    /// Queues the datagrams of a frame of video stream `stream`: the pacer
    /// takes the streams in turn, a datagram each.
    pub fn send_paced_stream(&self, stream: u8, datagrams: Vec<Vec<u8>>) {
        self.post(Msg::Paced(stream, datagrams));
    }

    /// A handle for another thread to queue frames (as `send_paced_stream`).
    pub fn paced_sender(&self) -> PacedHandle {
        PacedHandle {
            tx: self.tx.clone(),
            queue_delay_us: self.queue_delay_us.clone(),
        }
    }

    /// How long frame data queued now waits before it starts to leave.
    pub fn queue_delay(&self) -> Duration {
        Duration::from_micros(self.queue_delay_us.load(Ordering::Relaxed))
    }

    /// Sends a control datagram ahead of any queued frame data.
    pub fn send_now(&self, datagram: Vec<u8>) {
        self.post(Msg::Now(datagram));
    }

    pub fn set_rate(&self, rate_bps: u64) {
        self.post(Msg::SetRate(rate_bps));
    }

    /// Rate and the largest back-to-back burst for frame data from now on.
    pub fn set_pacing(&self, rate_bps: u64, burst_bytes: usize) {
        self.post(Msg::SetPacing {
            rate_bps,
            burst_bytes,
        });
    }

    /// Paced datagrams are numbered and sealed by `f` as they leave, in the
    /// order they leave (they are queued unsealed, sequence number 0).
    pub fn seal_paced_with(&self, f: SealPaced) {
        self.post(Msg::Seal(f));
    }

    pub fn stats(&self) -> SenderStats {
        *self.stats.lock().unwrap()
    }

    /// A handle for another thread to send datagrams ahead of the queue.
    pub fn now_sender(&self) -> NowSender {
        NowSender(self.tx.clone())
    }

    fn post(&self, m: Msg) {
        if let Some(tx) = &self.tx {
            let _ = tx.send(m);
        }
    }
}

/// Queues frames on a [`PacedSender`] from another thread (a monitor's
/// encoder); does nothing once the sender is gone.
#[derive(Clone)]
pub struct PacedHandle {
    tx: Option<Sender<Msg>>,
    queue_delay_us: Arc<AtomicU64>,
}

impl PacedHandle {
    pub fn send_paced_stream(&self, stream: u8, datagrams: Vec<Vec<u8>>) {
        if let Some(tx) = &self.tx {
            let _ = tx.send(Msg::Paced(stream, datagrams));
        }
    }

    /// Ahead of the queue (control datagrams, cursor).
    pub fn send_now(&self, datagram: Vec<u8>) {
        if let Some(tx) = &self.tx {
            let _ = tx.send(Msg::Now(datagram));
        }
    }

    /// As [`PacedSender::queue_delay`].
    pub fn queue_delay(&self) -> Duration {
        Duration::from_micros(self.queue_delay_us.load(Ordering::Relaxed))
    }
}

/// Sends through a [`PacedSender`] ahead of its queue (as `send_now`), from
/// any thread; does nothing once the sender is gone.
#[derive(Clone)]
pub struct NowSender(Option<Sender<Msg>>);

impl NowSender {
    pub fn send(&self, datagram: Vec<u8>) {
        if let Some(tx) = &self.0 {
            let _ = tx.send(Msg::Now(datagram));
        }
    }
}

impl Drop for PacedSender {
    fn drop(&mut self) {
        self.post(Msg::Quit);
        self.tx = None;
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

fn run(
    link: UdpLink,
    cfg: PacerConfig,
    rx: Receiver<Msg>,
    stats: Arc<Mutex<SenderStats>>,
    queue_delay_us: Arc<AtomicU64>,
) {
    // What was asked for: the bucket follows from it.
    let mut asked = cfg;
    let mut pacer = Pacer::new(bucket(asked));
    let mut local = SenderStats::default();
    let mut seal: Option<SealPaced> = None;
    let send = |d: &[u8], local: &mut SenderStats| match link.send(d) {
        Ok(()) => {
            local.datagrams += 1;
            local.bytes += d.len() as u64;
        }
        Err(_) => local.send_errors += 1,
    };
    let handle = |m: Msg,
                  pacer: &mut Pacer,
                  asked: &mut PacerConfig,
                  local: &mut SenderStats,
                  seal: &mut Option<SealPaced>| {
        let new = match m {
            Msg::Seal(f) => return *seal = Some(f),
            Msg::Paced(lane, ds) => {
                return ds
                    .into_iter()
                    .for_each(|d| pacer.push_lane(usize::from(lane), d));
            }
            Msg::Now(d) => return send(&d, local),
            Msg::Quit => return,
            Msg::SetRate(rate_bps) => PacerConfig { rate_bps, ..*asked },
            Msg::SetPacing {
                rate_bps,
                burst_bytes,
            } => PacerConfig {
                rate_bps,
                burst_bytes,
            },
        };
        *asked = new;
        let b = bucket(new);
        let now = Instant::now();
        pacer.set_rate_at(now, b.rate_bps);
        pacer.set_burst_at(now, b.burst_bytes);
    };
    // Frame data waited since `.0` at rate `.1` (bit/s): the pace owes it.
    let mut busy: Option<(Instant, u64)> = None;
    // The release the sender last slept for.
    let mut due: Option<Instant> = None;
    loop {
        loop {
            match rx.try_recv() {
                Ok(Msg::Quit) => return,
                Ok(m) => handle(m, &mut pacer, &mut asked, &mut local, &mut seal),
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => return,
            }
        }
        let now = Instant::now();
        // The pace cannot owe more than what waits: a frame of 1 KiB to an
        // empty queue owed the whole bucket (12.7 KiB at 150 Mbit/s), and a
        // still desktop read as a sender at 13 % of its pace (2026-12-15).
        let waiting = pacer.queued_bytes() as u64 * 8;
        match busy.take() {
            Some((since, rate)) => {
                let ns = now.saturating_duration_since(since).as_nanos();
                local.owed_bits += ((u128::from(rate) * ns / 1_000_000_000) as u64).min(waiting);
            }
            // Frame data after an empty queue: the bucket's content may leave at once.
            None if pacer.queued_packets() > 0 => {
                local.owed_bits += pacer.available_bits(now).min(waiting)
            }
            None => {}
        }
        if let Some(t) = due.take()
            && now >= t
        {
            local.wake_late[wake_late_bucket(now - t)] += 1;
            pacer.catch_up(t, now, CATCH_UP);
        }
        while let Some(mut d) = pacer.poll(now) {
            if let Some(f) = seal.as_mut() {
                f(&mut d);
            }
            local.paced_bytes += d.len() as u64;
            send(&d, &mut local);
        }
        if pacer.queued_packets() > 0 {
            busy = Some((now, pacer.rate_bps()));
        }
        local.rate_bps = pacer.rate_bps();
        local.queued = pacer.queued_packets();
        *stats.lock().unwrap() = local;
        queue_delay_us.store(
            pacer.queue_delay().as_micros().min(u128::from(u64::MAX)) as u64,
            Ordering::Relaxed,
        );

        match pacer.next_release(now) {
            // Idle: block until there is something to send.
            None => match rx.recv() {
                Ok(Msg::Quit) | Err(_) => return,
                Ok(m) => handle(m, &mut pacer, &mut asked, &mut local, &mut seal),
            },
            // Wakes up to an OS tick late; the bucket holds what it earns meanwhile.
            Some(t) => {
                due = Some(t);
                thread::sleep(t.saturating_duration_since(Instant::now()).min(NAP));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket};

    fn pair() -> (UdpLink, UdpLink) {
        let lo = |p| SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), p);
        let ra = UdpSocket::bind(lo(0)).unwrap();
        let rb = UdpSocket::bind(lo(0)).unwrap();
        let (aa, ab) = (ra.local_addr().unwrap(), rb.local_addr().unwrap());
        drop((ra, rb));
        (
            UdpLink::bind_connect(aa, ab, 4 << 20).unwrap(),
            UdpLink::bind_connect(ab, aa, 4 << 20).unwrap(),
        )
    }

    /// A still desktop (the user's log, 2026-12-15): frames of 1 KiB at 60 fps
    /// under a pace of 150 Mbit/s all leave at once. What the pace "allowed"
    /// is no more than there was to send: the sender is not behind.
    #[test]
    fn small_frames_owe_no_more_than_they_hold() {
        let (a, _b) = pair();
        let sender = PacedSender::new(
            a,
            PacerConfig {
                rate_bps: 150_000_000,
                burst_bytes: 8 << 10,
            },
        );
        for _ in 0..30 {
            sender.send_paced(vec![vec![0u8; 1024]]);
            thread::sleep(Duration::from_millis(16));
        }
        thread::sleep(Duration::from_millis(50));
        let s = sender.stats();
        assert_eq!(s.paced_bytes, 30 * 1024);
        let share = s.paced_bytes as f64 * 8.0 / s.owed_bits.max(1) as f64;
        assert!(
            share >= 0.9,
            "sent {} bits of {} owed ({:.0} %)",
            s.paced_bytes * 8,
            s.owed_bits,
            share * 100.0
        );
    }
}
