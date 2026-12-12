//! Connect before leaving (`docs/setups.md` section 4): when the viewer moves from host A
//! to host B, B's session starts first and A stays until B's host gives it a screen. A is
//! stopped only then; if B refuses or does not answer, B is stopped and A stays.
//!
//! A host keeps one connection per device, so a move to another screen of the same host
//! cannot keep the old connection: that one stops first.
//!
//! A host still removing a previous extra screen, or still starting the display, refuses
//! for a moment; that display is asked again every [RETRY_DELAY] for up to [RETRY_WINDOW],
//! as the viewer does.

use std::time::Duration;

use ec_client::extender::is_taken;
use ec_core::proto::Fingerprint;

/// How long a refusal that says "try again" is retried.
pub const RETRY_WINDOW: Duration = Duration::from_secs(10);
/// The pause before asking again.
pub const RETRY_DELAY: Duration = Duration::from_secs(1);

/// Whether the host refused only for a moment (a screen still being removed or starting).
pub fn is_retry(reason: &str) -> bool {
    let reason = reason.to_ascii_lowercase();
    reason.contains("still being removed") || reason.contains("still starting")
}

/// How a new session's host answered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Answer {
    /// The host streams the display.
    Ok,
    /// The host refused, with its reason.
    Refused(String),
    /// No answer: the connection failed or timed out.
    Failed(String),
}

/// Starts, waits on and stops sessions. The real one is the controller; tests use a fake.
pub trait Connector {
    type Handle: Copy + Eq + std::fmt::Debug;

    /// Starts a session to the target host showing `display`.
    fn start(&mut self, display: u8) -> Result<Self::Handle, String>;
    /// Waits for the host's first answer.
    fn wait(&mut self, session: Self::Handle) -> Answer;
    fn stop(&mut self, session: Self::Handle);
    /// Waits before asking again.
    fn pause(&mut self, delay: Duration);
}

/// The viewer's line when a station's display is watched by another device.
pub const SHOWN_ELSEWHERE: &str = "Another device is showing this host; choose Mirror to see it too";
/// The line when every extra screen of the host is in use.
pub const NO_FREE_SCREEN: &str = "This host has no free extra screen";

/// What to switch to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Target {
    pub host: Fingerprint,
    /// The displays to try in turn: the virtual displays for Extend, one display otherwise.
    pub candidates: Vec<u8>,
    /// Extend: a display another device has moves on to the next candidate.
    pub extend: bool,
}

/// Starts `target` and stops the sessions in `old` (with their hosts) once the new session
/// streams. Returns the new session and the display it shows; on an error the old ones keep
/// running, except those on the target host, which stop first.
pub fn switch<C: Connector>(
    connector: &mut C,
    old: Vec<(C::Handle, Fingerprint)>,
    target: &Target,
) -> Result<(C::Handle, u8), String> {
    let (same, old): (Vec<_>, Vec<_>) = old.into_iter().partition(|(_, host)| *host == target.host);
    for (session, _) in same {
        connector.stop(session);
    }
    let mut refusal = None;
    let retries = RETRY_WINDOW.as_millis() / RETRY_DELAY.as_millis();
    'candidates: for &display in &target.candidates {
        let mut retried = 0;
        loop {
            let session = connector.start(display)?;
            match connector.wait(session) {
                Answer::Ok => {
                    for (previous, _) in old {
                        connector.stop(previous);
                    }
                    return Ok((session, display));
                }
                Answer::Refused(reason) if is_taken(&reason) => {
                    connector.stop(session);
                    if !target.extend {
                        return Err(SHOWN_ELSEWHERE.into());
                    }
                    refusal = Some(NO_FREE_SCREEN.to_string());
                    continue 'candidates;
                }
                Answer::Refused(reason) if is_retry(&reason) && retried < retries => {
                    let id = display;
                    tracing::info!("display {id}: {reason}; asking again");
                    connector.stop(session);
                    connector.pause(RETRY_DELAY);
                    retried += 1;
                }
                Answer::Refused(reason) | Answer::Failed(reason) => {
                    connector.stop(session);
                    return Err(reason);
                }
            }
        }
    }
    Err(refusal.unwrap_or_else(|| "the host has no display to show".into()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use ec_core::host::REFUSED_TAKEN;

    const A: Fingerprint = [1; 32];
    const B: Fingerprint = [2; 32];

    /// Handles are display ids; A's session is handle 100. Each display answers from its
    /// list in turn, then Ok.
    #[derive(Default)]
    struct Fake {
        answers: Vec<(u8, Vec<Answer>)>,
        start_fails: bool,
        log: Vec<String>,
    }

    impl Connector for Fake {
        type Handle = u8;

        fn start(&mut self, display: u8) -> Result<u8, String> {
            if self.start_fails {
                return Err("unknown host; pair with it first".into());
            }
            self.log.push(format!("start {display}"));
            Ok(display)
        }

        fn wait(&mut self, session: u8) -> Answer {
            self.log.push(format!("wait {session}"));
            match self.answers.iter_mut().find(|(d, _)| *d == session) {
                Some((_, list)) if !list.is_empty() => list.remove(0),
                _ => Answer::Ok,
            }
        }

        fn stop(&mut self, session: u8) {
            self.log.push(format!("stop {session}"));
        }

        fn pause(&mut self, delay: Duration) {
            self.log.push(format!("pause {}", delay.as_secs()));
        }
    }

    fn to_b(candidates: &[u8], extend: bool) -> Target {
        Target { host: B, candidates: candidates.to_vec(), extend }
    }

    #[test]
    fn the_old_host_stops_only_after_the_new_one_streams() {
        let mut fake = Fake::default();
        assert_eq!(switch(&mut fake, vec![(100, A)], &to_b(&[0], false)), Ok((0, 0)));
        assert_eq!(fake.log, ["start 0", "wait 0", "stop 100"]);
    }

    #[test]
    fn a_refusal_or_no_answer_keeps_the_old_host() {
        for answer in [Answer::Refused("no such display".into()), Answer::Failed("timed out".into())] {
            let mut fake = Fake { answers: vec![(0, vec![answer])], ..Fake::default() };
            assert!(switch(&mut fake, vec![(100, A)], &to_b(&[0], false)).is_err());
            assert_eq!(fake.log, ["start 0", "wait 0", "stop 0"]);
        }
        let mut fake = Fake { start_fails: true, ..Fake::default() };
        assert!(switch(&mut fake, vec![(100, A)], &to_b(&[0], false)).is_err());
        assert!(fake.log.is_empty());
    }

    #[test]
    fn extend_moves_past_taken_screens_and_keeps_the_old_host_when_none_is_free() {
        let taken = || Answer::Refused(REFUSED_TAKEN.into());
        let mut fake = Fake { answers: vec![(16, vec![taken()])], ..Fake::default() };
        assert_eq!(switch(&mut fake, vec![(100, A)], &to_b(&[16, 17], true)), Ok((17, 17)));
        assert_eq!(fake.log, ["start 16", "wait 16", "stop 16", "start 17", "wait 17", "stop 100"]);

        let mut fake = Fake { answers: vec![(16, vec![taken()]), (17, vec![taken()])], ..Fake::default() };
        assert_eq!(switch(&mut fake, vec![(100, A)], &to_b(&[16, 17], true)), Err(NO_FREE_SCREEN.into()));
        assert!(!fake.log.contains(&"stop 100".to_string()));
    }

    #[test]
    fn a_watched_station_display_is_refused_with_the_mirror_hint() {
        let mut fake =
            Fake { answers: vec![(0, vec![Answer::Refused(REFUSED_TAKEN.into())])], ..Fake::default() };
        assert_eq!(switch(&mut fake, vec![(100, A)], &to_b(&[0, 1], false)), Err(SHOWN_ELSEWHERE.into()));
        assert_eq!(fake.log, ["start 0", "wait 0", "stop 0"]);
    }

    #[test]
    fn every_earlier_session_stops_on_success_and_same_host_ones_first() {
        let mut fake = Fake::default();
        assert_eq!(switch(&mut fake, vec![(100, A), (101, B), (102, A)], &to_b(&[0], false)), Ok((0, 0)));
        assert_eq!(fake.log, ["stop 101", "start 0", "wait 0", "stop 100", "stop 102"]);
        let mut fake =
            Fake { answers: vec![(0, vec![Answer::Failed("timed out".into())])], ..Fake::default() };
        assert!(switch(&mut fake, vec![(100, A), (101, B)], &to_b(&[0], false)).is_err());
        assert_eq!(fake.log, ["stop 101", "start 0", "wait 0", "stop 0"]);
    }

    #[test]
    fn a_screen_still_being_removed_is_asked_again_within_the_window() {
        let busy = || Answer::Refused("the previous extender screen is still being removed".into());
        let mut fake = Fake { answers: vec![(16, vec![busy(), busy()])], ..Fake::default() };
        assert_eq!(switch(&mut fake, vec![(100, A)], &to_b(&[16], true)), Ok((16, 16)));
        assert_eq!(
            fake.log,
            [
                "start 16", "wait 16", "stop 16", "pause 1", "start 16", "wait 16", "stop 16", "pause 1",
                "start 16", "wait 16", "stop 100"
            ]
        );
        // Past the window the refusal is the answer, and A stays.
        let mut fake = Fake { answers: vec![(16, (0..12).map(|_| busy()).collect())], ..Fake::default() };
        let refused = switch(&mut fake, vec![(100, A)], &to_b(&[16], true)).unwrap_err();
        assert!(is_retry(&refused));
        assert_eq!(fake.log.iter().filter(|l| *l == "pause 1").count(), 10);
        assert!(!fake.log.contains(&"stop 100".to_string()));
        assert!(is_retry("display is still starting") && !is_retry("no such display"));
    }

    #[test]
    fn the_same_host_stops_first_and_no_old_session_is_fine() {
        let mut fake = Fake::default();
        assert_eq!(switch(&mut fake, vec![(100, B)], &to_b(&[16], true)), Ok((16, 16)));
        assert_eq!(fake.log, ["stop 100", "start 16", "wait 16"]);
        let mut fake = Fake::default();
        assert_eq!(switch(&mut fake, vec![], &to_b(&[0], false)), Ok((0, 0)));
        assert_eq!(fake.log, ["start 0", "wait 0"]);
        let mut fake = Fake::default();
        assert!(switch(&mut fake, vec![], &to_b(&[], true)).is_err());
    }
}
