//! A stream's thread: capture → P010 → NVENC → FEC → the session's paced sender.

use std::fs::File;
use std::io::{BufWriter, Write};
use std::sync::atomic::Ordering;
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use capture::qpmap::StaticQpMap;
use gpu_convert::raw;
use nvenc::{Codec, Encoder, EncoderConfig, InputHandle};
use protocol::{Flags, PacketKind};
use transport::{FecConfig, Packetizer, wall_clock_us};

use super::cursor::send_cursor;
use super::{Cmd, Progress, Screen, Setup, Shared, Stage, Window};
use crate::source::Source;

/// Encoder reference buffer: how far back a recovery can reach (266 ms at 60 fps).
pub(crate) const REF_FRAMES: u32 = 16;
/// A frame is not encoded while the pacer's queue takes longer than this to
/// leave: the link is slower than the video, frames would wait there for
/// seconds (and their losses ask for IDRs that wait behind them). Frame
/// numbers go on without a gap: the client sees a lower frame rate, not a
/// loss. A 4K frame at the cap's VBV (≈ 625 KB at 100 Mbit/s) takes ≈ 85 ms
/// at the slowest pacing (60 Mbit/s), so one big frame alone does not skip.
const MAX_QUEUE_DELAY: Duration = Duration::from_millis(100);
/// After an IDR, a request that would need another one is ignored this long
/// (plus the pacer's queue delay) unless the client already has that IDR: it
/// is still on its way, and the client repeats its request every 150 ms. A
/// VPN client at RTT 110 ms got 14 IDRs of ~1 MB in 4 s for one loss
/// (2026-12-04): each one queued behind the others.
const IDR_HOLD: Duration = Duration::from_millis(300);
/// A hidden stream looks at its commands this often.
const HIDDEN_NAP: Duration = Duration::from_millis(20);

/// A stream's state on its thread.
pub(super) struct Worker {
    stream: u8,
    shared: Shared,
    cmds: Receiver<Cmd>,
    win: Arc<Mutex<Window>>,
    encode: Encode,
    wire: Wire,
    clock: Clock,
    frame: u32,
    refresh: Refresh,
    au: Vec<u8>,
    dump: Option<BufWriter<File>>,
    progress: Arc<Progress>,
    /// Checks: when to hang in the encode, and how long (`--sim-stream-hang`).
    hang: Option<(Instant, Duration)>,
}

/// `--sim-stream-hang` hangs once per process: the session after it streams.
static HUNG: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// The encoder, its registered input, the static QP map and the rate it is set to.
pub(super) struct Encode {
    pub(super) encoder: Encoder,
    pub(super) input: InputHandle,
    pub(super) static_map: Option<StaticQpMap>,
    /// What this encoder is set to now, bit/s (follows `SessionRate`), and
    /// the cap its VBV is counted from.
    pub(super) encoder_bps: u32,
    pub(super) vbv_bps: u32,
}

/// What goes out: the packetizer (FEC) and the pacer lane.
pub(super) struct Wire {
    pub(super) packetizer: Packetizer,
    pub(super) lane: u8,
}

/// When frames are made: shown or not, the frame interval and the next slot.
pub(super) struct Clock {
    pub(super) shown: bool,
    pub(super) interval: Duration,
    pub(super) next_tick: Instant,
}

/// Keyframes and recoveries: what the next frame must be, the last ones sent.
pub(super) struct Refresh {
    pub(super) force_idr: bool,
    pub(super) last_idr: Option<u32>,
    /// When `last_idr` was sent.
    pub(super) idr_at: Option<Instant>,
    /// The next frame starts a recovery; the last frame that did.
    pub(super) recover_next: bool,
    pub(super) last_recovery: Option<u32>,
}

impl Worker {
    pub(super) fn new(
        stream: u8,
        screen: &mut Screen,
        setup: Setup,
        shared: Shared,
        cmds: Receiver<Cmd>,
        win: Arc<Mutex<Window>>,
        progress: Arc<Progress>,
    ) -> Result<Self> {
        let mut encoder = unsafe {
            Encoder::new(
                raw(&screen.gpu().device),
                EncoderConfig {
                    codec: Codec::Hevc,
                    width: screen.width,
                    height: screen.height,
                    fps: setup.fps,
                    preset: setup.preset,
                    rate_control: setup.rate_control,
                    ref_frames: REF_FRAMES,
                    qp_map: setup.static_map.is_some(),
                },
            )
        }
        .context("NVENC init")?;
        let static_map = setup
            .static_map
            .map(|p| StaticQpMap::new(screen.width, screen.height, encoder.qp_map_block(), p));
        let input = unsafe { encoder.register_d3d11_p010(raw(&screen.converter.output)) }?;
        let mut packetizer = Packetizer::with_seq(
            FecConfig {
                parity_ratio: setup.parity,
                ..FecConfig::default()
            },
            shared.session,
            shared.seq.clone(),
        )?;
        // Numbered and sealed as they leave the pacer (the session's sender).
        packetizer.defer_seq();
        // As `Setup::rate_control` opened it: nominal = cap, VBV from the cap.
        let encoder_bps = shared.rate.nominal_bps();
        let vbv_bps = shared.rate.cap_bps();
        Ok(Worker {
            stream,
            shared,
            cmds,
            win,
            encode: Encode {
                encoder,
                input,
                static_map,
                encoder_bps,
                vbv_bps,
            },
            wire: Wire {
                packetizer,
                lane: setup.lane,
            },
            clock: Clock {
                shown: true,
                interval: Duration::from_secs_f64(1.0 / f64::from(setup.fps)),
                next_tick: Instant::now(),
            },
            frame: setup.first_frame,
            refresh: Refresh {
                force_idr: true,
                last_idr: None,
                idr_at: None,
                recover_next: false,
                last_recovery: None,
            },
            au: Vec::with_capacity(4 << 20),
            dump: setup.dump,
            progress,
            hang: setup.hang.map(|(after, len)| (Instant::now() + after, len)),
        })
    }

    /// Log lines of monitor 2 and on say which one (monitor 1's as before).
    fn say(&self, what: std::fmt::Arguments) {
        match self.stream {
            0 => println!("{what}"),
            s => println!("monitor {}: {what}", s + 1),
        }
    }

    /// Frames until the session stops the streams; how it ended, and the
    /// number of the next frame.
    pub(super) fn run(mut self, screen: &mut Screen) -> (Result<()>, u32) {
        let r = self.frames(screen);
        (r, self.frame)
    }

    fn frames(&mut self, screen: &mut Screen) -> Result<()> {
        let r = self.each_frame(screen);
        self.progress.enter(Stage::Done);
        r
    }

    fn each_frame(&mut self, screen: &mut Screen) -> Result<()> {
        while !self.shared.stop.load(Ordering::Relaxed) {
            if !self.clock.shown {
                self.progress.enter(Stage::Hidden);
            }
            if self.clock.shown {
                while let Ok(cmd) = self.cmds.try_recv() {
                    self.on_cmd(cmd);
                }
            } else {
                match self.cmds.recv_timeout(HIDDEN_NAP) {
                    Ok(cmd) => self.on_cmd(cmd),
                    Err(RecvTimeoutError::Timeout) => {}
                    Err(RecvTimeoutError::Disconnected) => break,
                }
            }
            if self.clock.shown {
                self.frame(screen)?;
            }
        }
        if let Some(d) = self.dump.as_mut() {
            d.flush()?;
        }
        Ok(())
    }

    fn on_cmd(&mut self, cmd: Cmd) {
        let frame = self.frame;
        match cmd {
            Cmd::Idr => self.refresh.force_idr = true,
            // An IDR sent after the lost frame is already on its way: the
            // client keeps repeating the request until it arrives. If that
            // IDR is lost too, the client reports a newer lost frame.
            Cmd::Keyframe { frame }
                if self.refresh.last_idr.is_some_and(|k| k > frame) || self.idr_in_flight(None) =>
            {
                self.win.lock().unwrap().ignored_requests += 1;
            }
            Cmd::Keyframe { frame } => {
                self.say(format_args!(
                    "keyframe requested (client lost frame {frame})"
                ));
                self.refresh.force_idr = true;
            }
            // Same idea: a recovery (or IDR) newer than the lost frame is in flight.
            Cmd::Recovery { lost, .. }
                if self.refresh.last_idr.is_some_and(|k| k > lost)
                    || self.refresh.last_recovery.is_some_and(|r| r > lost) =>
            {
                self.win.lock().unwrap().ignored_requests += 1;
            }
            Cmd::Recovery { last_good, lost } => self.recover(last_good, lost, frame),
            Cmd::Fec(ratio) => self.wire.packetizer.set_parity_ratio(ratio),
            Cmd::Show(on) if on == self.clock.shown => {}
            Cmd::Show(on) => {
                self.say(format_args!("{}", if on { "shown" } else { "hidden" }));
                self.clock.shown = on;
                // Frames resume from an IDR, on the clock from now.
                self.refresh.force_idr = true;
                self.clock.next_tick = Instant::now();
            }
        }
    }

    /// Whether the last IDR may still be on its way to a client whose newest
    /// whole frame is `last_good` (`None`: it does not say).
    fn idr_in_flight(&self, last_good: Option<u32>) -> bool {
        let r = &self.refresh;
        let sent = r.last_idr.zip(r.idr_at);
        idr_in_flight(
            sent,
            last_good,
            Instant::now(),
            IDR_HOLD + self.shared.out.queue_delay(),
        )
    }

    /// The client lost frame `lost`; `last_good` is its newest whole one.
    /// Frames `last_good`+1 ..= `frame`-1 are suspect there: invalidated, the
    /// next frame references an older one — or an IDR, if out of reach.
    fn recover(&mut self, last_good: u32, lost: u32, frame: u32) {
        if last_good >= frame || frame - last_good > REF_FRAMES {
            if self.idr_in_flight(Some(last_good)) {
                self.win.lock().unwrap().ignored_requests += 1;
                return;
            }
            self.say(format_args!(
                "recovery: frame {last_good} is out of the reference buffer (now {frame}), sending an IDR"
            ));
            self.refresh.force_idr = true;
        } else if let Err(e) = (last_good + 1..frame)
            .try_for_each(|f| self.encode.encoder.invalidate_ref_frame(u64::from(f)))
        {
            self.say(format_args!("recovery: {e}, sending an IDR"));
            self.refresh.force_idr = true;
        } else {
            self.say(format_args!(
                "recovery: client lost frame {lost}, referencing frame {last_good} or older"
            ));
            self.refresh.recover_next = true;
        }
    }

    /// Waits for the next frame's slot, then captures, encodes and sends it
    /// (unless the pacer's queue is too long: `MAX_QUEUE_DELAY`).
    fn frame(&mut self, screen: &mut Screen) -> Result<()> {
        self.progress.enter(Stage::Capture);
        let captured = self.capture(screen)?;
        let capture_us = wall_clock_us();
        self.progress.enter(Stage::Pointer);
        self.send_pointer(screen)?;
        if self.shared.out.queue_delay() > MAX_QUEUE_DELAY {
            // The image and its changes (the QP map's) wait for the next slot;
            // a pending IDR or recovery stays pending.
            {
                let mut w = self.win.lock().unwrap();
                w.skipped += 1;
                w.captured += u32::from(captured);
            }
            self.next_slot();
            return Ok(());
        }

        self.progress.enter(Stage::Convert);
        // The map for this frame, from what changed since the last one.
        let mut map = None;
        if let (Some(m), Some(out)) = (
            self.encode.static_map.as_mut(),
            self.encode.encoder.qp_map_mut(),
        ) {
            map = Some(m.update(&screen.source.take_changes(), out));
        }

        let t_enc = Instant::now();
        let gpu = screen.source.gpu();
        screen.converter.convert(&gpu.context, &screen.src_srv);
        self.au.clear();
        self.progress.enter(Stage::Encode);
        if let Some((at, len)) = self.hang
            && Instant::now() >= at
        {
            self.hang = None;
            if !HUNG.swap(true, Ordering::Relaxed) {
                self.say(format_args!(
                    "hangs {len:?} in its encode (--sim-stream-hang)"
                ));
                std::thread::sleep(len);
            }
        }
        let enc = self.encode.encoder.encode(
            self.encode.input,
            u64::from(self.frame),
            self.refresh.force_idr,
            &mut self.au,
        )?;
        let encode_ms = t_enc.elapsed().as_secs_f64() * 1e3;
        self.refresh.force_idr = false;
        if let Some(d) = self.dump.as_mut() {
            d.write_all(&self.au)?;
        }
        let recovery = std::mem::take(&mut self.refresh.recover_next) && !enc.is_keyframe;
        self.progress.enter(Stage::Send);
        self.send_frame(enc.is_keyframe, recovery, capture_us)?;
        {
            let mut w = self.win.lock().unwrap();
            w.encode_ms.push(encode_ms);
            w.count(self.au.len(), enc.is_keyframe, recovery, enc.avg_qp);
            w.captured += u32::from(captured);
            if let Some(m) = map {
                w.map_delta = Some(m.delta);
                w.moving_share_sum += m.moving_share();
            }
        }
        // With the map the controller sees the encoder's base QP.
        let qp = match self.encode.static_map.as_mut() {
            Some(m) => m.observe(enc.avg_qp).round() as u32,
            None => enc.avg_qp,
        };
        self.steer_rate(qp)?;
        if enc.is_keyframe {
            self.refresh.last_idr = Some(self.frame);
            self.refresh.idr_at = Some(Instant::now());
        }
        if recovery {
            self.refresh.last_recovery = Some(self.frame);
        }
        self.frame += 1;
        self.next_slot();
        Ok(())
    }

    fn next_slot(&mut self) {
        self.clock.next_tick += self.clock.interval;
        if Instant::now() > self.clock.next_tick + self.clock.interval {
            self.clock.next_tick = Instant::now(); // fell behind: don't burst to catch up
        }
    }

    /// The next frame's image, at its slot; whether it is a new one. The
    /// pointer's moves until then go out on their own.
    fn capture(&mut self, screen: &mut Screen) -> Result<bool> {
        let (stream, origin) = (self.stream, (screen.place.left, screen.place.top));
        let shared = &self.shared;
        let packetizer = &mut self.wire.packetizer;
        let captured = screen.source.grab(
            self.frame,
            &screen.frame_tex,
            self.clock.next_tick,
            self.clock.interval,
            |pointer| {
                // The pointer moved but the image did not: no frame, only the position.
                let update = shared
                    .cursor
                    .lock()
                    .unwrap()
                    .desktop(pointer, stream, origin);
                if let Some(u) = update {
                    send_cursor(shared, packetizer, u)?;
                }
                Ok(())
            },
        )?;
        if let Source::Desktop(d) = &screen.source
            && d.size_differs()
        {
            shared.stale.store(true, Ordering::Relaxed);
        }
        Ok(captured)
    }

    /// The pointer as this frame's capture saw it.
    fn send_pointer(&mut self, screen: &Screen) -> Result<()> {
        let (stream, origin) = (self.stream, (screen.place.left, screen.place.top));
        let shared = &self.shared;
        let packetizer = &mut self.wire.packetizer;
        let update = match &screen.source {
            Source::Desktop(d) => shared
                .cursor
                .lock()
                .unwrap()
                .desktop(&d.pointer, stream, origin),
            Source::Synthetic(_) if stream == 0 => Some(shared.cursor.lock().unwrap().synthetic(
                self.frame,
                screen.width,
                screen.height,
            )),
            Source::Synthetic(_) => None,
        };
        if let Some(u) = update {
            send_cursor(shared, packetizer, u)?;
        }
        Ok(())
    }

    /// The encoded frame (`au`), fragmented with FEC and paced out in this
    /// stream's lane (the sender numbers and seals it as it leaves).
    fn send_frame(&mut self, keyframe: bool, recovery: bool, capture_us: u64) -> Result<()> {
        let mut flags = Flags::empty();
        flags.set(Flags::KEYFRAME, keyframe);
        flags.set(Flags::RECOVERY, recovery);
        let mut dgrams = Vec::new();
        self.wire.packetizer.packetize(
            PacketKind::Video,
            self.stream,
            self.frame,
            flags,
            capture_us,
            &self.au,
            &mut dgrams,
        )?;
        self.shared.out.send_paced_stream(self.wire.lane, dgrams);
        Ok(())
    }

    /// The session's controller sees this frame (`qp`: its average QP, or
    /// with the map the base QP); the encoder follows its rate.
    fn steer_rate(&mut self, qp: u32) -> Result<()> {
        let rate = &self.shared.rate;
        rate.on_frame(self.au.len(), qp);
        let (bps, cap) = (rate.nominal_bps(), rate.cap_bps());
        if bps != 0 && (bps, cap) != (self.encode.encoder_bps, self.encode.vbv_bps) {
            self.encode.encoder.set_bitrate(bps, cap)?;
            self.encode.encoder_bps = bps;
            self.encode.vbv_bps = cap;
        }
        Ok(())
    }
}

/// Whether IDR `sent` (its frame, when it was sent) may still be on its way
/// `hold` after it, to a client whose newest whole frame is `last_good`.
fn idr_in_flight(
    sent: Option<(u32, Instant)>,
    last_good: Option<u32>,
    now: Instant,
    hold: Duration,
) -> bool {
    sent.is_some_and(|(frame, at)| {
        last_good.is_none_or(|g| g < frame) && now.saturating_duration_since(at) < hold
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_idr_is_in_flight_until_the_client_has_it_or_the_hold_ends() {
        let t0 = Instant::now();
        let ms = Duration::from_millis;
        let hold = ms(300);
        assert!(!idr_in_flight(None, Some(5), t0, hold));
        let sent = Some((100, t0));
        // The client has not got it yet.
        assert!(idr_in_flight(sent, Some(80), t0 + ms(200), hold));
        assert!(idr_in_flight(sent, None, t0 + ms(299), hold));
        // It has it: a newer loss is a new one.
        assert!(!idr_in_flight(sent, Some(100), t0 + ms(50), hold));
        assert!(!idr_in_flight(sent, Some(120), t0 + ms(50), hold));
        // Lost on the way: the client repeats, the next request gets one.
        assert!(!idr_in_flight(sent, Some(80), t0 + ms(300), hold));
    }
}
