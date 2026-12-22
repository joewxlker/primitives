use crate::sync::Mutex;

use std::{
    num::NonZero,
    time::{Duration, Instant},
};

/// A clock abstraction primarily used for injecting mocks during unit testing.
trait Clock {
    /// Returns the elapsed time since the clock's origin as a [`Duration`].
    ///
    /// The origin is implementation-defined and may be the clock's creation time
    /// or a fixed reference point such as [`UNIX_EPOCH`]
    fn elapsed(&self) -> Duration;

    /// Calculates the current window index from the clock's elapsed time, given the `interval` as nanoseconds.
    ///
    /// Window indices are zero-based and relative to the clock's origin
    fn calculate_window(&self, interval: NonZero<u128>) -> u128 {
        let elapsed_nanos = self.elapsed().as_nanos();

        elapsed_nanos / interval
    }
}

/// A monotonic [`Clock`] implementation backed by [`Instant`]
///
/// Measures elapsed time since it's creation
#[derive(Clone, Debug)]
struct MonotonicClock {
    origin: Instant,
}

impl Default for MonotonicClock {
    fn default() -> Self {
        Self {
            origin: Instant::now(),
        }
    }
}

impl Clock for MonotonicClock {
    fn elapsed(&self) -> Duration {
        self.origin.elapsed()
    }
}

/// Holds the state for the [`FixedWindow`] algorithm.
///
/// Owns the [`Clock`] to serialize window calculations with state updates.
struct State<C: Clock> {
    last_recorded_window: u128,
    remaining: u32,
    clock: C,
}

impl<C: Clock> State<C> {
    fn new(clock: C, rate: u32, last_recorded_window: u128) -> Self {
        State {
            last_recorded_window,
            remaining: rate,
            clock,
        }
    }

    /// Calculates the current window.
    ///
    /// See [`Clock::calculate_window`].
    fn current_window(&self, interval: NonZero<u128>) -> u128 {
        self.clock.calculate_window(interval)
    }
}

/// An inner type providing the core [`FixedWindow`] implementation
/// with an injectable clock.
struct Inner<C: Clock> {
    rate: NonZero<u32>,
    interval: NonZero<u128>,
    state: Mutex<State<C>>,
}

impl<C: Clock> Inner<C> {
    fn new(clock: C, rate: NonZero<u32>, interval: Duration) -> Result<Self, Error> {
        let interval = NonZero::new(interval.as_nanos()).ok_or(Error::ZeroInterval)?;
        let last_recorded_window = clock.calculate_window(interval);

        Ok(Self {
            rate,
            interval,
            state: Mutex::new(State::new(clock, rate.get(), last_recorded_window)),
        })
    }

    fn permit(&self, n: NonZero<u32>) -> Result<bool, Error> {
        let (rate, requested) = (self.rate.get(), n.get());

        if requested > rate {
            return Err(Error::RateExceeded { requested, rate });
        }

        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());

        let current = state.current_window(self.interval);
        let previous = state.last_recorded_window;

        if previous > current {
            return Err(Error::ClockRegression { current, previous });
        }

        let remaining_permits = if previous != current {
            rate
        } else {
            state.remaining
        };

        if let Some(remaining) = remaining_permits.checked_sub(requested) {
            // Commit state changes here to allow safe poison recovery.
            state.remaining = remaining;
            state.last_recorded_window = current;

            Ok(true)
        } else {
            Ok(false)
        }
    }

    fn remaining(&self) -> Result<u32, Error> {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());

        let current = state.current_window(self.interval);
        let previous = state.last_recorded_window;

        if previous > current {
            return Err(Error::ClockRegression { current, previous });
        }

        if previous != current {
            Ok(self.rate.get())
        } else {
            Ok(state.remaining)
        }
    }
}

/// A monotonic [`Instant`] backed [`FixedWindow`] rate limiter.
pub struct FixedWindow {
    inner: Inner<MonotonicClock>,
}

impl FixedWindow {
    /// Creates a new [`FixedWindow`] rate limiter.
    ///
    /// # Errors
    ///
    /// Returns an error if `interval` is zero.
    pub fn new(rate: NonZero<u32>, interval: Duration) -> Result<Self, Error> {
        let clock = MonotonicClock::default();
        let inner = Inner::new(clock, rate, interval)?;

        Ok(Self { inner })
    }

    /// Attempts to consume a single permit from the current window.
    ///
    /// Returns `true` consuming a permit if sufficient permits are available.
    /// Returns `false` without mutating state otherwise.
    ///
    /// # Examples
    ///
    /// ```
    /// #  #[cfg(not(feature = "loom"))]
    /// # {
    /// use primitives::rate_limit::{FixedWindow, FixedWindowError};
    /// use std::{num::NonZero, time::Duration};
    ///
    /// let interval = Duration::from_secs(60);
    /// let rate = NonZero::<u32>::new(1).unwrap();
    /// let limiter = FixedWindow::new(rate, interval).unwrap();
    ///
    /// // consume first and only permit successfully
    /// assert!(limiter.permit());
    ///
    /// // no more permits
    /// assert!(!limiter.permit());
    /// # }
    /// ```
    pub fn permit(&self) -> bool {
        self.inner
            .permit(NonZero::<u32>::new(1).unwrap())
            .expect("fixed window rate limiter invariants violated")
    }

    /// Attempts to consume `n` permits from the current window.
    ///
    /// Returns `Ok(true)` consuming `n` permits if sufficient permits are available.
    /// Returns `Ok(false)` without mutating state otherwise.
    ///
    /// # Errors
    ///
    /// Returns an error if `n` exceeds the `rate` specified in [`new`](`Self::new`).
    ///
    /// # Examples
    ///
    /// ```
    /// #  #[cfg(not(feature = "loom"))]
    /// # {
    /// use primitives::rate_limit::{FixedWindow, FixedWindowError};
    /// use std::{num::NonZero, time::Duration};
    ///
    /// let interval = Duration::from_secs(60);
    /// let rate = NonZero::<u32>::new(5).unwrap();
    /// let limiter = FixedWindow::new(rate, interval).unwrap();
    ///
    /// // attempt to consume more than the specified rate and fails
    /// let invalid = NonZero::<u32>::new(10).unwrap();
    /// assert!(
    ///     matches!(
    ///         limiter.permit_n(invalid),
    ///         Err(FixedWindowError::RateExceeded {..})
    ///     )
    /// );
    ///
    /// // consumes all remaining permits
    /// let quota = NonZero::<u32>::new(5).unwrap();
    /// assert!(limiter.permit_n(quota).unwrap());
    ///
    /// // no more permits
    /// let limited = NonZero::<u32>::new(1).unwrap();
    /// assert!(!limiter.permit_n(limited).unwrap());
    /// # }
    /// ```
    pub fn permit_n(&self, n: NonZero<u32>) -> Result<bool, Error> {
        self.inner.permit(n)
    }

    /// Returns the remaining permits for the current window.
    ///
    /// # Examples
    ///
    /// ```
    /// #  #[cfg(not(feature = "loom"))]
    /// # {
    /// use primitives::rate_limit::{FixedWindow, FixedWindowError};
    /// use std::{num::NonZero, time::Duration};
    ///
    /// let interval = Duration::from_secs(60);
    /// let rate = NonZero::<u32>::new(5).unwrap();
    /// let limiter = FixedWindow::new(rate, interval).unwrap();
    ///
    /// assert_eq!(limiter.remaining(), rate.get());
    /// # }
    /// ```
    pub fn remaining(&self) -> u32 {
        // A monotonic clock cannot produce a window regression.
        self.inner.remaining().unwrap()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Error {
    ClockRegression { current: u128, previous: u128 },
    RateExceeded { requested: u32, rate: u32 },
    ZeroInterval,
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ClockRegression { current, previous } => write!(
                f,
                "clock regression: current_window {current} preceeds previous window {previous}"
            ),
            Self::RateExceeded { requested, rate } => {
                write!(f, "requested permits {requested} exceeds rate {rate}")
            }
            Self::ZeroInterval => f.write_str("interval must be greater than zero"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        None
    }
}

#[cfg(test)]
mod mocks {
    use crate::sync::Mutex;
    use std::sync::Arc;

    use super::*;

    pub(super) struct MockClock {
        time: Mutex<u128>,
    }

    impl Default for MockClock {
        fn default() -> Self {
            Self {
                time: Mutex::new(0),
            }
        }
    }

    impl Clock for Arc<MockClock> {
        fn elapsed(&self) -> Duration {
            Duration::from_nanos_u128(*self.time.lock().unwrap())
        }
    }

    impl MockClock {
        pub fn advance(&self, amount: Duration) {
            let mut time = self.time.lock().unwrap();

            *time += amount.as_nanos();
        }
    }
}

#[cfg(all(not(feature = "loom"), test))]
mod fixed_window_tests {
    use std::sync::Arc;

    use super::mocks::MockClock;
    use super::*;

    fn fixture(
        rate: u32,
        interval: Duration,
    ) -> (Arc<MockClock>, u32, Duration, Inner<Arc<MockClock>>) {
        let clock = Arc::new(MockClock::default());
        let limiter =
            Inner::new(Arc::clone(&clock), NonZero::new(rate).unwrap(), interval).unwrap();

        (clock, rate, interval, limiter)
    }

    #[test]
    fn creation_fails_for_invalid_interval() {
        let clock = Arc::new(MockClock::default());
        let invalid_interval = Duration::from_nanos(0);
        let rate = NonZero::new(5).unwrap();

        let result = Inner::new(clock, rate, invalid_interval);

        assert!(matches!(result, Err(Error::ZeroInterval)))
    }

    #[test]
    fn creation_succeeds_for_valid_interval() {
        let clock = Arc::new(MockClock::default());
        let valid_interval = Duration::from_nanos(1);
        let rate = NonZero::new(5).unwrap();

        let result = Inner::new(clock, rate, valid_interval);

        assert!(matches!(result, Ok(_)))
    }

    #[test]
    fn permits_reset_after_window_expires() {
        let (clock, rate, interval, limiter) = fixture(5, Duration::from_nanos(5));

        assert!(limiter.permit(NonZero::<u32>::new(1).unwrap()).unwrap());

        clock.advance(interval);

        assert_eq!(limiter.remaining().unwrap(), rate);
    }

    #[test]
    fn permit_is_rejected_after_quota_exhaustion() {
        let (_, rate, _, limiter) = fixture(5, Duration::from_nanos(5));

        assert!(limiter.permit(NonZero::<u32>::new(rate).unwrap()).unwrap());

        assert!(!limiter.permit(NonZero::<u32>::new(1).unwrap()).unwrap());
    }

    #[test]
    fn permit_is_rejected_after_quota_exhaustion_tick_before_reset() {
        let (clock, rate, interval, limiter) = fixture(5, Duration::from_nanos(5));

        assert!(limiter.permit(NonZero::<u32>::new(rate).unwrap()).unwrap());

        clock.advance(interval - Duration::from_nanos(1));

        assert!(!limiter.permit(NonZero::<u32>::new(1).unwrap()).unwrap());
    }

    #[test]
    fn permit_n_consumes_n_permits() {
        let (_, _, _, limiter) = fixture(5, Duration::from_nanos(5));
        let n = NonZero::new(3).unwrap();

        assert!(limiter.permit(n).unwrap());

        assert_eq!(limiter.remaining().unwrap(), 2);
    }

    #[test]
    fn permit_consumes_exactly_remaining_permits() {
        let (_, rate, _, limiter) = fixture(5, Duration::from_nanos(5));

        assert!(limiter.permit(NonZero::new(rate).unwrap()).unwrap());

        assert_eq!(limiter.remaining().unwrap(), 0);
    }

    #[test]
    fn permit_n_rejects_n_exceeding_total_permits() {
        let (_, rate, _, limiter) = fixture(5, Duration::from_nanos(5));

        let before = limiter.remaining();

        assert!(matches!(
            limiter.permit(NonZero::new(rate + 5).unwrap()),
            Err(Error::RateExceeded { .. })
        ));

        let after = limiter.remaining();

        assert_eq!(before, after);
    }

    #[test]
    fn permit_n_rejects_n_exceeding_remaining_permits() {
        let (_, _, _, limiter) = fixture(5, Duration::from_nanos(5));

        assert!(limiter.permit(NonZero::new(3).unwrap()).unwrap());

        let before = limiter.remaining();

        assert!(!limiter.permit(NonZero::new(3).unwrap()).unwrap());

        let after = limiter.remaining();

        assert_eq!(before, after);
    }
}

#[cfg(all(feature = "loom", test))]
mod fixed_window_concurrency_tests {
    use std::sync::Arc;

    use super::mocks::MockClock;
    use super::*;

    fn fixture(
        rate: u32,
        interval: Duration,
    ) -> (Arc<MockClock>, u32, Duration, Arc<Inner<Arc<MockClock>>>) {
        let clock = Arc::new(MockClock::default());
        let limiter =
            Inner::new(Arc::clone(&clock), NonZero::new(rate).unwrap(), interval).unwrap();

        (clock, rate, interval, Arc::new(limiter))
    }

    #[test]
    fn ensure_window_calculations_are_serialized_with_state_updates() {
        loom::model(move || {
            let (clock, _, _, limiter) = fixture(2, Duration::from_nanos(1));

            let inner = Arc::clone(&limiter);
            loom::thread::spawn(move || {
                assert!(inner.permit(NonZero::<u32>::new(1).unwrap()).unwrap());
                inner.remaining().unwrap();
            });

            // advances to next window
            clock.advance(Duration::from_nanos(1));

            let inner = Arc::clone(&limiter);
            loom::thread::spawn(move || {
                assert!(inner.permit(NonZero::<u32>::new(1).unwrap()).unwrap());
                inner.remaining().unwrap();
            });
        });
    }
}
