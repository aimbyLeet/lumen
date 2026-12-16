//! The host's monitors in a session: one stream each ). A [`Screen`] is a monitor's capture (source, frame texture, P010
//! converter); it outlives sessions. In a session each shown screen gets a
//! thread of its own: capture → P010 → NVENC → FEC → the session's paced
//! sender, where the streams' datagrams take turns.

mod cursor;
mod layout;
mod rate;
mod screen;
mod worker;

use std::fs::File;
use std::io::BufWriter;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use anyhow::{Result, bail};
use capture::qpmap::QpMapParams;
use nvenc::RateControl;
use transport::{PacedHandle, SeqCounter, wall_clock_us};

pub(crate) use self::cursor::{renumber, send_cursor_shape};
pub(crate) use self::layout::{Spot, desktop_layout};
pub(crate) use self::rate::SessionRate;
pub(crate) use self::screen::{Screen, open_screens};
use self::worker::Worker;
use crate::control::SharedSealer;
use crate::cursor::CursorFeed;

/// What one second of a stream did, for the log and the overlay.
#[derive(Default, Clone)]
pub(crate) struct Window {
    pub(crate) frames: u32,
    /// Frames with a new image from the capture (the rest repeat the last one).
    pub(crate) captured: u32,
    pub(crate) bytes: u64,
    pub(crate) encode_ms: Vec<f64>,
    pub(crate) keyframes: u32,
    pub(crate) recoveries: u32,
    pub(crate) max_frame: usize,
    pub(crate) qp_sum: u64,
    pub(crate) ignored_requests: u32,
    /// Slots without a frame: the pacer's queue was too long (`MAX_QUEUE_DELAY`).
    pub(crate) skipped: u32,
    /// The QP map's delta of moving blocks at the last frame (no map: none),
    /// and the share of moving blocks summed over the frames.
    pub(crate) map_delta: Option<i8>,
    pub(crate) moving_share_sum: f64,
}

impl Window {
    /// A frame of `bytes` went out.
    fn count(&mut self, bytes: usize, keyframe: bool, recovery: bool, qp: u32) {
        self.frames += 1;
        self.bytes += bytes as u64;
        self.keyframes += u32::from(keyframe);
        self.recoveries += u32::from(recovery);
        self.max_frame = self.max_frame.max(bytes);
        self.qp_sum += u64::from(qp);
    }
}

/// What the session tells a stream.
pub(crate) enum Cmd {
    /// An IDR next (the client restarted).
    Idr,
    /// The client lost `frame` of this stream and asks for an IDR.
    Keyframe { frame: u32 },
    /// The client lost `lost`; `last_good` is its newest whole frame.
    Recovery { last_good: u32, lost: u32 },
    /// FEC parity from now on.
    Fec(f64),
    /// Captured and encoded or not (the client does not show this monitor);
    /// shown again: from an IDR.
    Show(bool),
}

/// What every stream of a session shares.
#[derive(Clone)]
pub(crate) struct Shared {
    pub(crate) session: u32,
    pub(crate) seq: SeqCounter,
    pub(crate) sealer: SharedSealer,
    pub(crate) out: PacedHandle,
    pub(crate) cursor: Arc<Mutex<CursorFeed>>,
    pub(crate) rate: Arc<SessionRate>,
    pub(crate) stop: Arc<AtomicBool>,
    /// A stream's monitor changed its mode under it (its capture says so):
    /// the session opens the monitors anew.
    pub(crate) stale: Arc<AtomicBool>,
}

/// How a stream encodes.
pub(crate) struct Setup {
    pub(crate) fps: u32,
    pub(crate) preset: u32,
    pub(crate) rate_control: RateControl,
    /// The QP map for still regions (`--static-qp`).
    pub(crate) static_map: Option<QpMapParams>,
    pub(crate) parity: f64,
    /// The stream's AUs, as encoded (`--dump-stream`).
    pub(crate) dump: Option<BufWriter<File>>,
    /// The first frame's number: a stream started over goes on from its
    /// last one (its old frames may still be on the way: a lower number would
    /// look stale to the client).
    pub(crate) first_frame: u32,
    /// The pacer lane of its datagrams: its stream number, or 0 for all
    /// (`--no-interleave`).
    pub(crate) lane: u8,
    /// Checks (`--sim-stream-hang`): hang in the encode once, this long after the start.
    pub(crate) hang: Option<(Duration, Duration)>,
}

/// Where a stream's thread is in its frame. A user's host stopped giving
/// frames for 16 s (its GPU busy, 2026-12-15) and its session took as long to
/// end; the log did not say where the thread waited.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Stage {
    Starting,
    /// Waiting for the frame's slot and the capture's image.
    Capture,
    Pointer,
    /// BGRA → P010 and the QP map.
    Convert,
    Encode,
    Send,
    /// The client does not show this monitor: waiting for commands.
    Hidden,
    Done,
}

impl Stage {
    const ALL: [Stage; 8] = [
        Stage::Starting,
        Stage::Capture,
        Stage::Pointer,
        Stage::Convert,
        Stage::Encode,
        Stage::Send,
        Stage::Hidden,
        Stage::Done,
    ];

    /// Waiting here for long is the stream's way (nothing to tell).
    fn idles(self) -> bool {
        matches!(self, Stage::Hidden | Stage::Done)
    }
}

/// A stream's [`Stage`] and since when (wall clock, µs): written by its
/// thread, read by the session's without a lock (a hung thread holds none).
#[derive(Default)]
pub(crate) struct Progress {
    stage: AtomicU8,
    since_us: AtomicU64,
}

impl Progress {
    pub(crate) fn enter(&self, stage: Stage) {
        self.since_us.store(wall_clock_us(), Ordering::Relaxed);
        self.stage.store(stage as u8, Ordering::Relaxed);
    }

    /// The stage and how long it has lasted.
    pub(crate) fn now(&self) -> (Stage, Duration) {
        let stage = Stage::ALL
            .get(usize::from(self.stage.load(Ordering::Relaxed)))
            .copied()
            .unwrap_or(Stage::Starting);
        let since = self.since_us.load(Ordering::Relaxed);
        (
            stage,
            Duration::from_micros(wall_clock_us().saturating_sub(since)),
        )
    }
}

/// A stage this long is a hung stream: the session says so in its log.
pub(crate) const STUCK: Duration = Duration::from_secs(2);

/// What a stream's thread gives back: its screen, how it ended, the number
/// its next frame would have had.
pub(crate) type Ended = (Screen, Result<()>, u32);

/// A stream running on its thread.
pub(crate) struct Stream {
    pub(crate) cmds: Sender<Cmd>,
    pub(crate) win: Arc<Mutex<Window>>,
    pub(crate) progress: Arc<Progress>,
    /// The hang now going on was told (once each).
    stuck_told: bool,
    thread: Option<JoinHandle<Ended>>,
}

impl Stream {
    /// Starts stream `stream` of `screen`; fails if its encoder does not open.
    pub(crate) fn start(stream: u8, screen: Screen, setup: Setup, shared: Shared) -> Result<Self> {
        let (cmds, rx) = mpsc::channel();
        let win = Arc::new(Mutex::new(Window::default()));
        let (ready_tx, ready) = mpsc::channel();
        let w = win.clone();
        let progress = Arc::new(Progress::default());
        progress.enter(Stage::Starting);
        let p = progress.clone();
        let thread = thread::Builder::new()
            .name(format!("stream-{stream}"))
            .spawn(move || {
                let mut screen = screen;
                let worker = match Worker::new(stream, &mut screen, setup, shared, rx, w, p) {
                    Ok(worker) => {
                        let _ = ready_tx.send(Ok(()));
                        worker
                    }
                    Err(e) => {
                        let _ = ready_tx.send(Err(e));
                        return (screen, Ok(()), 0);
                    }
                };
                let (r, next) = worker.run(&mut screen);
                (screen, r, next)
            })?;
        let mut s = Stream {
            cmds,
            win,
            progress,
            stuck_told: false,
            thread: Some(thread),
        };
        match ready.recv() {
            Ok(Ok(())) => Ok(s),
            Ok(Err(e)) => {
                let _ = s.join();
                Err(e)
            }
            Err(_) => {
                let _ = s.join();
                bail!("stream {stream} thread died")
            }
        }
    }

    pub(crate) fn send(&self, cmd: Cmd) {
        let _ = self.cmds.send(cmd);
    }

    /// The thread ended by itself (a failure).
    pub(crate) fn ended(&self) -> bool {
        self.thread.as_ref().is_none_or(JoinHandle::is_finished)
    }

    /// Waits for the thread (the session's `stop` is set); gives the screen back.
    pub(crate) fn join(&mut self) -> Option<Ended> {
        let t = self.thread.take()?;
        Some(
            t.join()
                .unwrap_or_else(|_| panic!("stream thread panicked")),
        )
    }

    /// A line for the log when the stream has hung in a stage for [`STUCK`]
    /// (once per hang): `monitor` is its number for people.
    pub(crate) fn stuck_note(&mut self, monitor: usize) -> Option<String> {
        let (stage, held) = self.progress.now();
        if held < STUCK || stage.idles() {
            self.stuck_told = false;
            return None;
        }
        if std::mem::replace(&mut self.stuck_told, true) {
            return None;
        }
        Some(format!(
            "monitor {monitor}: its stream has been in {stage:?} for {:.1} s{}",
            held.as_secs_f64(),
            desktop::gpu::now()
                .map(|g| format!("; {g}"))
                .unwrap_or_default()
        ))
    }

    /// The last second's numbers, the window started anew.
    pub(crate) fn take_window(&self) -> Window {
        std::mem::take(&mut *self.win.lock().unwrap())
    }
}
