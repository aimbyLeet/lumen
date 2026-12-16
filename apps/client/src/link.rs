//! A link that does not come back. Attempts to open a session (the first
//! one, or one after a loss) go on for [`LINK_WAIT`]; then the video window
//! gives up and tells the hub why: the host does not answer (the tunnel is
//! down), the server does not (no internet), or the server says the host is
//! offline. The hub has the words for the codes.

use signal::{ConnectError, ConnectFailure};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// How long attempts go on before the window gives up.
pub const LINK_WAIT: Duration = Duration::from_secs(15);

/// The host's last `HostStats` (it sends one a second) at most this old: it is there.
const HOST_HEARD: Duration = Duration::from_millis(2500);

/// No picture for a while, and the host still says each second what it does
/// — encoding (almost) nothing: the link is there, the picture is not (a
/// host whose GPU was busy elsewhere, 2026-12-14/15). A new session would not
/// help: its old one cannot end while its stream hangs, and the client took
/// the host for unreachable. The window waits and says so instead. Frames the
/// host encodes that do not come: the path or this side — a reconnection.
pub fn host_gives_no_picture(host: Option<(protocol::HostStats, Instant)>, now: Instant) -> bool {
    host.is_some_and(|(h, at)| now.saturating_duration_since(at) < HOST_HEARD && h.fps_x10 < 10)
}

/// Why the link is gone, as far as the attempts tell.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Loss {
    /// The server answers, the host does not (WireGuard / Tailscale).
    Host,
    /// The server does not answer (this computer's internet).
    Server,
    /// The server answers: the host is not online.
    Offline,
}

impl Loss {
    pub fn code(self) -> &'static str {
        match self {
            Loss::Host => "err_host_unreachable",
            Loss::Server => "err_server_unreachable",
            Loss::Offline => "err_host_offline",
        }
    }

    /// What a failed attempt says about the link; `reached`: the server gave
    /// the session in it. `None`: not the link — the host busy with another
    /// client, its Windows session not on screen, it updating — worth
    /// waiting for, as before.
    pub fn of(e: &anyhow::Error, reached: bool) -> Option<Loss> {
        match e.downcast_ref::<ConnectError>() {
            Some(ConnectError::Refused(ConnectFailure::Offline)) => Some(Loss::Offline),
            Some(ConnectError::Refused(ConnectFailure::Busy | ConnectFailure::Inactive))
            | Some(ConnectError::Version(_)) => None,
            // The server's connection failed, or it refused (refusals that
            // stay are not retried at all: `is_permanent`).
            Some(_) => Some(Loss::Server),
            // After the server: the handshake with the host (`Unreachable`),
            // its socket.
            None if reached => Some(Loss::Host),
            None => Some(Loss::Server),
        }
    }
}

/// Whether the server has given the session in the attempt under way: an
/// attempt still going at the deadline waits for the host if so.
#[derive(Clone, Default)]
pub struct Reached(Arc<AtomicBool>);

impl Reached {
    pub fn set(&self, on: bool) {
        self.0.store(on, Ordering::Relaxed);
    }

    pub fn get(&self) -> bool {
        self.0.load(Ordering::Relaxed)
    }
}

/// The attempts' clock: since when they fail on the link, and what the last
/// failure said.
#[derive(Debug)]
pub struct Patience {
    since: Instant,
    last: Option<Loss>,
}

impl Patience {
    pub fn new(since: Instant) -> Self {
        Patience { since, last: None }
    }

    /// Since when the attempts fail on the link.
    pub fn since(&self) -> Instant {
        self.since
    }

    /// An attempt failed: `Some` — give up now, for this reason. A failure
    /// that is not the link starts the clock over.
    pub fn failed(&mut self, e: &anyhow::Error, reached: bool, now: Instant) -> Option<Loss> {
        let Some(loss) = Loss::of(e, reached) else {
            self.since = now;
            self.last = None;
            return None;
        };
        self.last = Some(loss);
        self.over(now).then_some(loss)
    }

    /// An attempt is still going: `Some` — give up now. It waits for the host
    /// if the server has answered; otherwise the last failure says why (the
    /// server did not answer if there was none).
    pub fn waiting(&self, reached: bool, now: Instant) -> Option<Loss> {
        if !self.over(now) {
            return None;
        }
        Some(if reached {
            Loss::Host
        } else {
            self.last.unwrap_or(Loss::Server)
        })
    }

    /// Until when the attempts may go on.
    pub fn deadline(&self) -> Instant {
        self.since + LINK_WAIT
    }

    fn over(&self, now: Instant) -> bool {
        now >= self.deadline()
    }
}

/// Gives up: the hub learns why (`code|lost` mid-session, `code|connect` for
/// the first session), and the window closes with the error.
pub fn give_up(loss: Loss, lost: bool) -> anyhow::Error {
    let code = format!("{}|{}", loss.code(), if lost { "lost" } else { "connect" });
    crate::status::gave_up(&code);
    anyhow::anyhow!(
        "no connection for {} s, giving up: {code}",
        LINK_WAIT.as_secs()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn refused(r: ConnectFailure) -> anyhow::Error {
        ConnectError::Refused(r).into()
    }

    fn io() -> anyhow::Error {
        ConnectError::Io(std::io::Error::from(std::io::ErrorKind::TimedOut)).into()
    }

    #[test]
    fn a_host_that_answers_and_encodes_nothing_gives_no_picture() {
        let t0 = Instant::now();
        let stats = |fps_x10| protocol::HostStats {
            fps_x10,
            ..Default::default()
        };
        let now = t0 + Duration::from_secs(1);
        assert!(host_gives_no_picture(Some((stats(0), t0)), now));
        assert!(host_gives_no_picture(Some((stats(5), t0)), now));
        // It encodes: its frames do not come — the path or this side.
        assert!(!host_gives_no_picture(Some((stats(600), t0)), now));
        // Not heard from lately, or never.
        assert!(!host_gives_no_picture(
            Some((stats(0), t0)),
            t0 + Duration::from_secs(3)
        ));
        assert!(!host_gives_no_picture(None, now));
    }

    #[test]
    fn what_a_failure_says_about_the_link() {
        assert_eq!(Loss::of(&io(), false), Some(Loss::Server));
        assert_eq!(
            Loss::of(&refused(ConnectFailure::Offline), false),
            Some(Loss::Offline)
        );
        assert_eq!(Loss::of(&refused(ConnectFailure::Busy), false), None);
        assert_eq!(Loss::of(&refused(ConnectFailure::Inactive), false), None);
        assert_eq!(
            Loss::of(&ConnectError::Version("0.9.1".into()).into(), false),
            None
        );
        let handshake = anyhow::anyhow!("no answer from the host");
        assert_eq!(Loss::of(&handshake, true), Some(Loss::Host));
        assert_eq!(Loss::of(&handshake, false), Some(Loss::Server));
    }

    #[test]
    fn gives_up_only_after_the_wait() {
        let t0 = Instant::now();
        let mut p = Patience::new(t0);
        assert_eq!(p.failed(&io(), false, t0 + Duration::from_secs(5)), None);
        assert_eq!(p.waiting(true, t0 + Duration::from_secs(14)), None);
        assert_eq!(p.waiting(true, t0 + LINK_WAIT), Some(Loss::Host));
        // Still in the server's part: the last failure says why.
        assert_eq!(p.waiting(false, t0 + LINK_WAIT), Some(Loss::Server));
        assert_eq!(
            p.failed(&refused(ConnectFailure::Offline), false, t0 + LINK_WAIT),
            Some(Loss::Offline)
        );
    }

    #[test]
    fn no_failure_yet_means_the_server_did_not_answer() {
        let t0 = Instant::now();
        let p = Patience::new(t0);
        assert_eq!(p.waiting(false, t0 + LINK_WAIT), Some(Loss::Server));
    }

    #[test]
    fn a_busy_host_starts_the_clock_over() {
        let t0 = Instant::now();
        let mut p = Patience::new(t0);
        let t1 = t0 + Duration::from_secs(10);
        assert_eq!(p.failed(&refused(ConnectFailure::Busy), false, t1), None);
        assert_eq!(p.since(), t1);
        assert_eq!(p.failed(&io(), false, t0 + LINK_WAIT), None);
        assert_eq!(p.failed(&io(), false, t1 + LINK_WAIT), Some(Loss::Server));
    }
}
