//! Running a future that uses tokio timers inside a canister.
//!
//! `icp_project::operations::deploy` waits for a freshly started canister with
//! `tokio::time::timeout` and `tokio::time::sleep`. Those need two things a
//! canister does not have: a tokio runtime to register the timer with, and
//! something that turns that runtime's time driver once the deadline passes.
//!
//! [`Driven`] supplies both. Every poll of the wrapped future happens inside a
//! current-thread tokio runtime's context, right after that runtime's time
//! driver was given a turn. And because a canister's clock only moves between
//! messages, whenever the future is pending with no canister call in flight —
//! so nothing would ever poll it again — a *tick* is started: a call whose
//! only purpose is to come back in a later round, when the clock has moved.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::task::{Context, Poll};

/// Counts the canister calls one deploy has in flight.
///
/// While the count is above zero a callback is on its way and will poll the
/// future again, so no tick is needed.
#[derive(Clone, Default)]
pub struct InFlight(Arc<AtomicU32>);

impl InFlight {
    /// Marks a call as in flight until the returned guard is dropped.
    pub fn enter(&self) -> InFlightGuard {
        self.0.fetch_add(1, Ordering::Relaxed);
        InFlightGuard(self.0.clone())
    }

    fn any(&self) -> bool {
        self.0.load(Ordering::Relaxed) > 0
    }
}

pub struct InFlightGuard(Arc<AtomicU32>);

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

/// Asserts that a value is only ever touched from one thread.
///
/// A canister has one thread, but the traits of `icp-project` ask for `Send`
/// futures, and a canister call's future is not one.
pub struct Solo<T>(pub T);

// SAFETY: only constructed where there is a single thread (see above).
unsafe impl<T> Send for Solo<T> {}
unsafe impl<T> Sync for Solo<T> {}

impl<F: Future> Future for Solo<F> {
    type Output = F::Output;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<F::Output> {
        // SAFETY: structural pinning of the only field.
        unsafe { self.map_unchecked_mut(|solo| &mut solo.0) }.poll(cx)
    }
}

type Tick = Pin<Box<dyn Future<Output = ()>>>;

/// The wrapped future made no progress for too long with nothing in flight.
#[derive(Debug)]
pub struct Stalled {
    pub seconds: u64,
}

pub struct Driven<F> {
    runtime: tokio::runtime::Runtime,
    inner: Pin<Box<F>>,
    in_flight: InFlight,
    /// Starts a tick: a future that completes in a later round.
    start_tick: Box<dyn Fn() -> Tick>,
    /// Nanoseconds since the epoch.
    now: Box<dyn Fn() -> u64>,
    tick: Option<Tick>,
    /// When the current run of ticks began, if one is running.
    idle_since: Option<u64>,
    /// How long ticks alone may keep the future alive.
    patience_nanos: u64,
}

impl<F: Future> Driven<F> {
    pub fn new(
        inner: F,
        in_flight: InFlight,
        start_tick: impl Fn() -> Tick + 'static,
        now: impl Fn() -> u64 + 'static,
        patience_seconds: u64,
    ) -> Self {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .expect("a current-thread tokio runtime with only timers always builds");
        Self {
            runtime,
            inner: Box::pin(inner),
            in_flight,
            start_tick: Box::new(start_tick),
            now: Box::new(now),
            tick: None,
            idle_since: None,
            patience_nanos: patience_seconds.saturating_mul(1_000_000_000),
        }
    }
}

impl<F: Future> Future for Driven<F> {
    type Output = Result<F::Output, Stalled>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        loop {
            {
                let _context = this.runtime.enter();
                // Yielding once makes the runtime park with a zero timeout,
                // which is what fires the timers whose deadline has passed.
                this.runtime.block_on(tokio::task::yield_now());
                if let Poll::Ready(output) = this.inner.as_mut().poll(cx) {
                    return Poll::Ready(Ok(output));
                }
            }

            if let Some(tick) = &mut this.tick {
                match tick.as_mut().poll(cx) {
                    // Time has moved: give the timers another look.
                    Poll::Ready(()) => {
                        this.tick = None;
                        continue;
                    }
                    Poll::Pending => return Poll::Pending,
                }
            }

            if this.in_flight.any() {
                this.idle_since = None;
                return Poll::Pending;
            }

            let now = (this.now)();
            let since = *this.idle_since.get_or_insert(now);
            if now.saturating_sub(since) > this.patience_nanos {
                return Poll::Ready(Err(Stalled {
                    seconds: this.patience_nanos / 1_000_000_000,
                }));
            }
            this.tick = Some((this.start_tick)());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::task::Waker;
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    fn now() -> u64 {
        SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos() as u64
    }

    /// A stand-in for a round passing: pending once, after a short nap.
    fn tick() -> Tick {
        let mut napped = false;
        Box::pin(std::future::poll_fn(move |cx| {
            if napped {
                return Poll::Ready(());
            }
            napped = true;
            std::thread::sleep(Duration::from_millis(5));
            cx.waker().wake_by_ref();
            Poll::Pending
        }))
    }

    fn run<F: Future>(future: F) -> F::Output {
        let mut future = Box::pin(future);
        let mut cx = Context::from_waker(Waker::noop());
        loop {
            if let Poll::Ready(output) = future.as_mut().poll(&mut cx) {
                return output;
            }
        }
    }

    #[test]
    fn timers_fire_with_nothing_else_to_wake_the_future() {
        let driven = Driven::new(
            async {
                tokio::time::sleep(Duration::from_millis(40)).await;
                tokio::time::timeout(Duration::from_millis(20), std::future::pending::<()>())
                    .await
                    .is_err()
            },
            InFlight::default(),
            tick,
            now,
            5,
        );
        assert!(run(driven).unwrap());
    }

    #[test]
    fn a_future_nothing_will_wake_is_given_up_on() {
        let driven = Driven::new(std::future::pending::<()>(), InFlight::default(), tick, now, 0);
        assert!(run(driven).is_err());
    }
}
