//! The paced sender while every core is busy (the host at 100 % CPU, 2026-12-04:
//! it sent ~9 of 60 Mbit/s and the picture went black), at normal priority and
//! as the host runs it (`desktop::priority::time_critical_thread`). Ignored: it
//! loads every core for seconds.
//! Run: `cargo test --release -p desktop --test pacer_load -- --ignored --nocapture`.
#![cfg(windows)]

use std::net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use transport::{PacedSender, PacerConfig, SenderStats, UdpLink, WAKE_LATE_BOUNDS_MS};

fn pair() -> (UdpLink, UdpLink) {
    let lo = |p| SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), p);
    let ra = UdpSocket::bind(lo(0)).unwrap();
    let rb = UdpSocket::bind(lo(0)).unwrap();
    let (aa, ab) = (ra.local_addr().unwrap(), rb.local_addr().unwrap());
    drop((ra, rb));
    (
        UdpLink::bind_connect(aa, ab, 8 << 20).unwrap(),
        UdpLink::bind_connect(ab, aa, 8 << 20).unwrap(),
    )
}

/// Sends with a queue that never empties for `secs`, `burners` threads
/// spinning meanwhile; the share of the pace that left.
fn run(burners: usize, secs: f64, critical: bool) -> f64 {
    const RATE: u64 = 60_000_000;
    let (a, b) = pair();
    let stop = Arc::new(AtomicBool::new(false));
    // Drains the receiving side, so the loopback never pushes back.
    let rx = {
        let stop = stop.clone();
        thread::spawn(move || {
            let mut buf = [0u8; 2048];
            while !stop.load(Ordering::Relaxed) {
                let _ = b.recv_timeout(&mut buf, Duration::from_millis(50));
            }
        })
    };
    let burn: Vec<_> = (0..burners)
        .map(|_| {
            let stop = stop.clone();
            thread::spawn(move || {
                let mut x = 0u64;
                while !stop.load(Ordering::Relaxed) {
                    x = x.wrapping_mul(6364136223846793005).wrapping_add(1);
                    std::hint::black_box(x);
                }
            })
        })
        .collect();
    thread::sleep(Duration::from_millis(200));
    // As the client asks at 60 Mbit/s: bursts of 8 KiB.
    let sender = PacedSender::with_thread_init(
        a,
        PacerConfig {
            rate_bps: RATE,
            burst_bytes: 8 << 10,
        },
        move || {
            if critical {
                assert!(desktop::priority::time_critical_thread());
            }
        },
    );
    // More than the pace sends in `secs`: the queue stays full.
    let n = (RATE as f64 * (secs + 1.0) / 8.0 / 1200.0) as usize;
    sender.send_paced((0..n).map(|_| vec![0u8; 1200]).collect());
    let t0 = Instant::now();
    let s0 = sender.stats();
    thread::sleep(Duration::from_secs_f64(secs));
    let s1 = sender.stats();
    let wall = t0.elapsed().as_secs_f64();
    stop.store(true, Ordering::Relaxed);
    for t in burn {
        t.join().unwrap();
    }
    rx.join().unwrap();
    drop(sender);
    report(burners, critical, wall, &s0, &s1)
}

fn report(burners: usize, critical: bool, wall: f64, s0: &SenderStats, s1: &SenderStats) -> f64 {
    let out = (s1.paced_bytes - s0.paced_bytes) as f64 * 8.0;
    let owed = (s1.owed_bits - s0.owed_bits) as f64;
    let late: Vec<u64> = (0..s1.wake_late.len())
        .map(|i| s1.wake_late[i] - s0.wake_late[i])
        .collect();
    let share = out / owed.max(1.0);
    println!(
        "{burners:>2} burners, {}: paced {:.1} Mbit/s of {:.1} allowed ({:.0} %); wake-ups late by ms (bounds {:?}, last: more): {late:?}",
        if critical {
            "time-critical"
        } else {
            "normal priority"
        },
        out / wall / 1e6,
        owed / wall / 1e6,
        share * 100.0,
        WAKE_LATE_BOUNDS_MS,
    );
    share
}

#[test]
#[ignore = "loads every core for seconds"]
fn the_pace_holds_with_every_core_busy() {
    let cores = thread::available_parallelism().map_or(4, |n| n.get());
    let mut worst = 1.0f64;
    for critical in [false, true] {
        for burners in [0, cores, cores * 2] {
            let share = run(burners, 3.0, critical);
            if critical {
                worst = worst.min(share);
            }
        }
    }
    // As the host runs it.
    assert!(
        worst >= 0.9,
        "time-critical: {:.0} % of the pace",
        worst * 100.0
    );
}
