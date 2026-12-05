//! The session's numbers: a line per monitor every second, the host's
//! numbers for the client's overlay, the sound at the end.

use std::time::Instant;

use protocol::{ControlMessage, HostStats};

use super::Session;
use crate::streamer::{SessionRate, Stream, Window};

fn pct(v: &mut [f64], p: f64) -> f64 {
    if v.is_empty() {
        return 0.0;
    }
    v.sort_by(f64::total_cmp);
    v[((v.len() - 1) as f64 * p).round() as usize]
}

/// The session's sound, as it went: one line for the log.
pub(super) fn report_audio(a: &crate::audio::AudioStats) {
    let f = &a.framer;
    let ms = |frames: u64| frames * 1000 / u64::from(audio::opus::RATE);
    println!(
        "audio: {} frames, {:.0} kbit/s sent, frame time -> sent min {:+.1} / p50 {:+.1} / max {:+.1} ms; device stream: gaps {} (filled {} ms), overlaps {} ({} frames dropped), restarts {}; silence while the device gave nothing {} ms (sound late for it, dropped: {} ms); device reopened {} times",
        a.frames,
        a.bytes as f64 * 8.0 / (a.frames.max(1) as f64 * 10.0),
        a.latency_min_ms,
        a.latency_p50_ms,
        a.latency_max_ms,
        f.gaps,
        ms(f.filled),
        f.overlaps,
        f.skipped,
        f.restarts,
        ms(f.idled),
        a.late_ms,
        a.reopened
    );
}

impl Session<'_> {
    /// The last second: a line per monitor here (monitor 1's as before, with
    /// the sender's numbers), the numbers to the client (its overlay).
    pub(super) fn report(&mut self) {
        if self.streams.is_empty() {
            self.win_start = Instant::now();
            return;
        }
        let secs = self.win_start.elapsed().as_secs_f64();
        let s = self.sender.stats();
        let pacer = PacerSecond::new(&self.sent_at_start, &s, secs);
        self.sent_at_start = s;
        let mut wins: Vec<Window> = self.streams.iter().map(Stream::take_window).collect();
        let one_shown = self.monitors.shown.count_ones() == 1;
        let stats = host_stats(
            &mut wins,
            secs,
            one_shown,
            self.ceiling.cap_bps,
            &self.shared.rate,
            s.queued,
            pacer.paced_pct(),
        );
        self.send_control(&ControlMessage::HostStats(stats));
        let nominal = self.shared.rate.nominal_bps();
        for (i, w) in wins.iter_mut().enumerate() {
            if i > 0 && w.frames == 0 {
                continue;
            }
            let line = format!(
                "{:.1} fps ({} new images), video {:.1} Mbit/s (encoder set to {:.1}, QP {:.1}, max frame {} KiB), encode p50 {:.2} p99 {:.2} ms, {} IDR, {} recoveries ({} repeat requests ignored)",
                f64::from(w.frames) / secs,
                w.captured,
                w.bytes as f64 * 8.0 / secs / 1e6,
                f64::from(nominal) / 1e6,
                w.qp_sum as f64 / f64::from(w.frames.max(1)),
                w.max_frame / 1024,
                pct(&mut w.encode_ms, 0.5),
                pct(&mut w.encode_ms, 0.99),
                w.keyframes,
                w.recoveries,
                w.ignored_requests,
            );
            let line = match w.skipped {
                0 => line,
                n => format!("{line}, {n} frames skipped (pacer queue too long)"),
            };
            let line = match w.map_delta {
                Some(d) => format!(
                    "{line}, QP map: moving +{d} on {:.1} % of blocks",
                    100.0 * w.moving_share_sum / f64::from(w.frames.max(1))
                ),
                None => line,
            };
            if i == 0 {
                println!(
                    "{line}, sent {} pkts ({} queued, {} errors){}",
                    s.datagrams,
                    s.queued,
                    s.send_errors,
                    pacer.sent_note()
                );
            } else {
                println!("monitor {}: {line}", i + 1);
            }
        }
        if let Some(behind) = pacer.behind_note() {
            println!("{behind}");
        }
        self.win_start = Instant::now();
    }
}

/// Below this much owed pace in a second (Mbit/s), a queue that came and
/// went: nothing to tell about the sender.
const OWED_TO_TELL_MBPS: f64 = 1.0;

/// The paced sender over the last second.
struct PacerSecond {
    /// Frame data sent, Mbit/s.
    out_mbps: f64,
    /// What the pace allowed while frame data waited, Mbit/s.
    owed_mbps: f64,
    /// The pace at the end of the second, Mbit/s.
    rate_mbps: f64,
    /// Wake-ups for a release by how late they were (`transport::WAKE_LATE_BOUNDS_MS`).
    wake_late: [u64; transport::WAKE_LATE_BUCKETS],
}

impl PacerSecond {
    fn new(before: &transport::SenderStats, now: &transport::SenderStats, secs: f64) -> Self {
        let secs = secs.max(1e-3);
        let mut wake_late = [0; transport::WAKE_LATE_BUCKETS];
        for (i, w) in wake_late.iter_mut().enumerate() {
            *w = now.wake_late[i].saturating_sub(before.wake_late[i]);
        }
        PacerSecond {
            out_mbps: now.paced_bytes.saturating_sub(before.paced_bytes) as f64 * 8.0 / secs / 1e6,
            owed_mbps: now.owed_bits.saturating_sub(before.owed_bits) as f64 / secs / 1e6,
            rate_mbps: now.rate_bps as f64 / 1e6,
            wake_late,
        }
    }

    /// For the client (`HostStats::paced_pct`): the share of the pace that left.
    fn paced_pct(&self) -> u8 {
        if self.owed_mbps < OWED_TO_TELL_MBPS {
            return HostStats::PACED_IDLE;
        }
        (100.0 * self.out_mbps / self.owed_mbps).round().min(100.0) as u8
    }

    /// For the second's line: what left of what the pace allowed (only when
    /// frame data waited in the queue).
    fn sent_note(&self) -> String {
        if self.owed_mbps < 0.05 {
            return String::new();
        }
        format!(
            ", paced {:.1} of {:.1} Mbit/s allowed",
            self.out_mbps, self.owed_mbps
        )
    }

    /// A line of its own when the sender sent less than half of what its pace
    /// allowed while frames waited: it woke too late (the host short of CPU
    /// time), the network has nothing to do with it.
    fn behind_note(&self) -> Option<String> {
        if self.owed_mbps < OWED_TO_TELL_MBPS || self.out_mbps >= self.owed_mbps * 0.5 {
            return None;
        }
        let wakes: u64 = self.wake_late.iter().sum();
        // Late by more than 4 ms: the buckets past the 4 ms bound.
        let over4: u64 = self.wake_late[3..].iter().sum();
        let latest = match self.wake_late.iter().rposition(|&n| n > 0) {
            Some(i) if i + 1 == transport::WAKE_LATE_BUCKETS => format!(
                "over {} ms",
                transport::WAKE_LATE_BOUNDS_MS[transport::WAKE_LATE_BUCKETS - 2]
            ),
            Some(i) => format!("up to {} ms", transport::WAKE_LATE_BOUNDS_MS[i]),
            None => "-".to_owned(),
        };
        Some(format!(
            "pacer behind its pace: sent {:.1} of {:.1} Mbit/s allowed while frames waited (pace {:.0} Mbit/s); wake-ups late over 4 ms: {over4} of {wakes}, the latest {latest}",
            self.out_mbps, self.owed_mbps, self.rate_mbps
        ))
    }
}

/// The host's numbers of the last second for the client's overlay: the
/// monitors together (frames per second: the busiest monitor's; with one
/// shown at a time, all of theirs: a switch splits the second between two,
/// and the overlay said the host gave fewer frames, 2026-10-30).
fn host_stats(
    wins: &mut [Window],
    secs: f64,
    one_shown: bool,
    cap_bps: u32,
    rate: &SessionRate,
    queued: usize,
    paced_pct: u8,
) -> HostStats {
    let kbps = |bps: f64| (bps / 1e3).round() as u32;
    let frames: u32 = wins.iter().map(|w| w.frames).sum();
    let max_frames = if one_shown {
        frames
    } else {
        wins.iter().map(|w| w.frames).max().unwrap_or(0)
    };
    let bytes: u64 = wins.iter().map(|w| w.bytes).sum();
    let qp_sum: u64 = wins.iter().map(|w| w.qp_sum).sum();
    let mut encode_ms: Vec<f64> = wins.iter().flat_map(|w| w.encode_ms.clone()).collect();
    HostStats {
        fps_x10: (f64::from(max_frames) / secs * 10.0).round() as u16,
        video_kbps: kbps(bytes as f64 * 8.0 / secs),
        encoder_kbps: kbps(f64::from(rate.nominal_bps())),
        cap_kbps: kbps(f64::from(cap_bps)),
        qp_x10: (qp_sum as f64 / f64::from(frames.max(1)) * 10.0).round() as u16,
        encode_p50_us: (pct(&mut encode_ms, 0.5) * 1e3) as u32,
        encode_max_us: (encode_ms.iter().copied().fold(0.0, f64::max) * 1e3) as u32,
        queued: queued as u32,
        paced_pct,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn win(frames: u32) -> Window {
        Window {
            frames,
            ..Window::default()
        }
    }

    fn sent(paced_bytes: u64, owed_bits: u64, wake_late: [u64; 6]) -> transport::SenderStats {
        transport::SenderStats {
            paced_bytes,
            owed_bits,
            rate_bps: 60_000_000,
            wake_late,
            ..Default::default()
        }
    }

    #[test]
    fn pacer_behind_only_when_it_sent_under_half_its_pace() {
        let zero = transport::SenderStats::default();
        // The log of 2026-12-04: 60 Mbit/s allowed, ~8.6 left.
        let slow = PacerSecond::new(
            &zero,
            &sent(1_075_000, 60_000_000, [10, 5, 0, 30, 80, 2]),
            1.0,
        );
        let line = slow.behind_note().expect("behind");
        assert!(line.contains("sent 8.6 of 60.0 Mbit/s"), "{line}");
        assert!(
            line.contains("over 4 ms: 112 of 127, the latest over 16 ms"),
            "{line}"
        );
        assert_eq!(slow.sent_note(), ", paced 8.6 of 60.0 Mbit/s allowed");
        assert_eq!(slow.paced_pct(), 14);
        // Kept up.
        let fine = PacerSecond::new(
            &zero,
            &sent(7_000_000, 60_000_000, [500, 0, 0, 0, 0, 0]),
            1.0,
        );
        assert_eq!(fine.behind_note(), None);
        // Nothing waited: nothing to say.
        let idle = PacerSecond::new(&zero, &sent(1000, 0, [0; 6]), 1.0);
        assert_eq!(idle.behind_note(), None);
        assert_eq!(idle.sent_note(), "");
        assert_eq!(idle.paced_pct(), HostStats::PACED_IDLE);
        // Differences of the counters, not their totals.
        let before = sent(1_000_000, 60_000_000, [10, 0, 0, 0, 0, 0]);
        let after = sent(8_000_000, 120_000_000, [20, 0, 0, 0, 0, 0]);
        assert_eq!(PacerSecond::new(&before, &after, 1.0).behind_note(), None);
    }

    #[test]
    fn a_switch_between_monitors_does_not_halve_the_frame_rate() {
        let rate = SessionRate::new(None);
        // Mode 2: monitor 1 for half the second, then monitor 2.
        let mut wins = [win(30), win(30), win(0)];
        assert_eq!(
            host_stats(&mut wins, 1.0, true, 0, &rate, 0, 0).fps_x10,
            600
        );
        // Mode 1: every monitor at once, the busiest one counts.
        let mut wins = [win(60), win(58), win(59)];
        assert_eq!(
            host_stats(&mut wins, 1.0, false, 0, &rate, 0, 0).fps_x10,
            600
        );
    }
}
