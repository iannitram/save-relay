// SPDX-License-Identifier: MIT
// Adapted from iannitram/ACNH-Universal at 5d403cb8: crates/core/src/hub/pair.rs (`Clock`,
// `SystemClock`, `WaitingDevice`, `PairingSession` and its window constants; ACNH #822). See
// NOTICE. Changes here: a refused reservation is a typed `Refused`, not a wire status byte (the
// exchange, the next piece of #433, maps it onto its own wire), and the steps the exchange
// drives are crate-private.
//! A hub's pairing window. The owner turns pairing on, a device asks to pair, both screens show
//! the same six digits, and the owner answers Codes match or Not mine. This is the hub's side of
//! that: the window, the one attempt it holds at a time, and the owner's answer. The exchange
//! itself (the keys and the digits, `hub::pair`) drives it.

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

/// Refused or failed waiting attempts that close pairing on a hub until it is armed again.
pub const MAX_FAILED_ATTEMPTS: u32 = 3;
/// How long pairing stays open on a hub after it is armed. A hub re-arms by itself.
pub const CODE_LIFETIME: Duration = Duration::from_secs(5 * 60);
/// How long one attempt may wait for both Accepts after the digits are shown.
pub const PAIR_WAIT: Duration = Duration::from_secs(2 * 60);

/// The next attempt's id, shared by every window of the process: a hub arms a new window when one
/// closes, and an answer for an attempt of an earlier window must not name one of the new window.
static NEXT_ID: AtomicU64 = AtomicU64::new(1);

/// The time source a pairing session reads. Tests give their own; `SystemClock` is the real one.
pub trait Clock: Send {
    fn now(&self) -> Instant;
}

/// The real clock.
#[derive(Debug, Clone, Copy, Default)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> Instant {
        Instant::now()
    }
}

/// A device waiting on the hub for its owner's answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WaitingDevice {
    /// Which attempt this is, never repeated while the process runs; an answer names it, so it
    /// never lands on a later one.
    pub id: u64,
    /// The name the device gave.
    pub device: String,
    /// The six digits both screens show (leading zeros kept).
    pub digits: String,
}

/// Why the window took no new attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refused {
    /// Another device's attempt holds the window.
    Busy,
    /// Pairing is not open: used up by a success or by `MAX_FAILED_ATTEMPTS` failures, or past
    /// `CODE_LIFETIME`.
    Closed,
}

struct Attempt {
    id: u64,
    device: String,
    digits: String,
    shown: Option<Instant>,
    answer: Option<bool>,
}

/// A hub's pairing window: open for `CODE_LIFETIME` after it is armed, closed by a success or by
/// `MAX_FAILED_ATTEMPTS` failed attempts, and holding at most one attempt. Nothing here is saved:
/// a restart arms a new window.
pub struct PairingSession<C: Clock = SystemClock> {
    made: Instant,
    clock: C,
    failures: u32,
    spent: bool,
    attempt: Option<Attempt>,
}

impl PairingSession<SystemClock> {
    /// A window timed by the system clock, open from now.
    pub fn new() -> PairingSession<SystemClock> {
        PairingSession::with_clock(SystemClock)
    }
}

impl Default for PairingSession<SystemClock> {
    fn default() -> Self {
        Self::new()
    }
}

// The exchange (`hub::pair`) drives `reserve`, `show`, `state` and `finish`.
impl<C: Clock> PairingSession<C> {
    /// A window timed by `clock`, open from now.
    pub fn with_clock(clock: C) -> PairingSession<C> {
        let made = clock.now();
        PairingSession {
            made,
            clock,
            failures: 0,
            spent: false,
            attempt: None,
        }
    }

    /// True while a device can still start pairing, or one is still waiting.
    pub fn is_open(&self) -> bool {
        self.attempt.is_some() || (!self.spent && !self.expired())
    }

    fn expired(&self) -> bool {
        self.clock.now().saturating_duration_since(self.made) >= CODE_LIFETIME
    }

    /// The device whose digits the hub shows now, if one waits for the owner's answer.
    pub fn waiting(&self) -> Option<WaitingDevice> {
        self.attempt
            .as_ref()
            .filter(|attempt| attempt.shown.is_some() && attempt.answer.is_none())
            .map(|attempt| WaitingDevice {
                id: attempt.id,
                device: attempt.device.clone(),
                digits: attempt.digits.clone(),
            })
    }

    /// The owner's answer for the waiting attempt `id`: Codes match (`true`) or Not mine
    /// (`false`). The first answer stands. False when no such attempt shows its digits.
    pub fn answer(&mut self, id: u64, accept: bool) -> bool {
        match self.attempt.as_mut() {
            Some(attempt) if attempt.id == id && attempt.shown.is_some() => {
                attempt.answer.get_or_insert(accept);
                true
            }
            _ => false,
        }
    }

    /// Take the one attempt slot for `device`, before any key moves; its id.
    pub(crate) fn reserve(&mut self, device: &str) -> Result<u64, Refused> {
        if self.attempt.is_some() {
            return Err(Refused::Busy);
        }
        if self.spent || self.expired() {
            return Err(Refused::Closed);
        }
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        self.attempt = Some(Attempt {
            id,
            device: device.into(),
            digits: String::new(),
            shown: None,
            answer: None,
        });
        Ok(id)
    }

    /// Attempt `id` shows `digits` now; when that is (its `PAIR_WAIT` starts there).
    pub(crate) fn show(&mut self, id: u64, digits: &str) -> Instant {
        let now = self.clock.now();
        if let Some(attempt) = self.attempt.as_mut().filter(|a| a.id == id) {
            attempt.digits = digits.into();
            attempt.shown = Some(now);
        }
        now
    }

    /// The owner's answer to attempt `id` so far, and the time now.
    pub(crate) fn state(&self, id: u64) -> (Option<bool>, Instant) {
        let answer = self
            .attempt
            .as_ref()
            .filter(|attempt| attempt.id == id)
            .and_then(|attempt| attempt.answer);
        (answer, self.clock.now())
    }

    /// End attempt `id`: a success spends the window; a failure counts, and the
    /// `MAX_FAILED_ATTEMPTS`th closes it.
    pub(crate) fn finish(&mut self, id: u64, succeeded: bool) {
        if self.attempt.as_ref().is_some_and(|a| a.id == id) {
            self.attempt = None;
        }
        if succeeded {
            self.spent = true;
            return;
        }
        self.failures += 1;
        if self.failures >= MAX_FAILED_ATTEMPTS {
            self.spent = true;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    /// A clock the test moves.
    #[derive(Clone)]
    struct FakeClock(Arc<Mutex<Instant>>);

    impl FakeClock {
        fn new() -> FakeClock {
            FakeClock(Arc::new(Mutex::new(Instant::now())))
        }
        fn advance(&self, by: Duration) {
            *self.0.lock().unwrap() += by;
        }
    }

    impl Clock for FakeClock {
        fn now(&self) -> Instant {
            *self.0.lock().unwrap()
        }
    }

    fn session() -> (PairingSession<FakeClock>, FakeClock) {
        let clock = FakeClock::new();
        (PairingSession::with_clock(clock.clone()), clock)
    }

    #[test]
    fn a_new_window_is_open_with_nothing_waiting() {
        let (session, _) = session();
        assert!(session.is_open());
        assert_eq!(session.waiting(), None);
        assert!(PairingSession::new().is_open());
        assert!(PairingSession::default().is_open());
    }

    #[test]
    fn an_attempt_waits_only_once_its_digits_show_and_until_the_owner_answers() {
        let (mut session, _) = session();
        let id = session.reserve("phone").unwrap();
        assert_eq!(session.waiting(), None, "no digits yet");
        assert!(
            !session.answer(id, true),
            "nothing to answer before the digits"
        );
        session.show(id, "012345");
        assert_eq!(
            session.waiting(),
            Some(WaitingDevice {
                id,
                device: "phone".into(),
                digits: "012345".into(),
            })
        );
        assert_eq!(session.state(id).0, None);
        assert!(session.answer(id, true));
        assert_eq!(session.waiting(), None, "answered");
        assert!(
            session.answer(id, false),
            "a second answer is taken but changes nothing"
        );
        assert_eq!(session.state(id).0, Some(true));
    }

    #[test]
    fn a_second_device_is_busy_while_one_holds_the_window() {
        let (mut session, _) = session();
        let first = session.reserve("phone").unwrap();
        assert_eq!(session.reserve("tablet"), Err(Refused::Busy));
        session.finish(first, false);
        let second = session.reserve("tablet").unwrap();
        assert_ne!(first, second, "ids never repeat");
    }

    #[test]
    fn an_answer_for_another_attempt_is_ignored() {
        let (mut session, _) = session();
        assert!(!session.answer(1, true));
        let id = session.reserve("phone").unwrap();
        session.show(id, "111111");
        assert!(!session.answer(id + 1, true));
        assert_eq!(session.state(id).0, None);
        // An attempt that ended takes no answer, and a later one's state never shows it.
        session.finish(id, false);
        assert!(!session.answer(id, true));
        let next = session.reserve("phone").unwrap();
        assert_eq!(session.state(next).0, None);
        assert_eq!(session.state(id).0, None);
    }

    #[test]
    fn a_new_window_never_reuses_an_earlier_windows_id() {
        let (mut old, _) = session();
        let first = old.reserve("phone").unwrap();
        old.finish(first, true);
        let (mut new, _) = session();
        let second = new.reserve("tablet").unwrap();
        new.show(second, "333333");
        assert_ne!(first, second);
        assert!(!new.answer(first, true), "an earlier window's answer");
        assert_eq!(new.state(second).0, None);
    }

    #[test]
    fn a_success_spends_the_window() {
        let (mut session, _) = session();
        let id = session.reserve("phone").unwrap();
        assert!(session.is_open());
        session.finish(id, true);
        assert!(!session.is_open());
        assert_eq!(session.reserve("tablet"), Err(Refused::Closed));
    }

    #[test]
    fn failed_attempts_close_the_window_after_the_limit() {
        let (mut session, _) = session();
        for n in 1..=MAX_FAILED_ATTEMPTS {
            let id = session.reserve("phone").unwrap();
            session.finish(id, false);
            assert_eq!(
                session.is_open(),
                n < MAX_FAILED_ATTEMPTS,
                "after {n} failures"
            );
        }
        assert_eq!(session.reserve("phone"), Err(Refused::Closed));
    }

    #[test]
    fn two_failed_attempts_leave_the_window_open() {
        let (mut session, _) = session();
        for _ in 1..MAX_FAILED_ATTEMPTS {
            let id = session.reserve("phone").unwrap();
            session.finish(id, false);
        }
        assert!(session.is_open());
        let id = session.reserve("phone").unwrap();
        session.finish(id, true);
        assert!(!session.is_open());
    }

    #[test]
    fn the_window_closes_five_minutes_after_it_is_armed() {
        let (mut session, clock) = session();
        clock.advance(CODE_LIFETIME - Duration::from_secs(1));
        assert!(session.is_open());
        clock.advance(Duration::from_secs(1));
        assert!(!session.is_open());
        assert_eq!(session.reserve("phone"), Err(Refused::Closed));
    }

    #[test]
    fn an_attempt_that_started_in_time_keeps_the_window_open_past_its_lifetime() {
        let (mut session, clock) = session();
        let id = session.reserve("phone").unwrap();
        let shown = session.show(id, "999999");
        clock.advance(CODE_LIFETIME);
        assert!(session.is_open(), "the waiting device can still finish");
        assert_eq!(session.state(id).1 - shown, CODE_LIFETIME);
        session.finish(id, false);
        assert!(!session.is_open());
    }

    #[test]
    fn finishing_an_old_attempt_leaves_the_current_one() {
        let (mut session, _) = session();
        let first = session.reserve("phone").unwrap();
        session.finish(first, false);
        let second = session.reserve("tablet").unwrap();
        session.show(second, "222222");
        session.finish(first, false);
        assert_eq!(session.waiting().unwrap().id, second);
    }
}
