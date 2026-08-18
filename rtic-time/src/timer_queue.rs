//! A generic timer queue for async executors.

use crate::TimeoutError;

use core::future::Future;
use core::pin::Pin;
use core::task::Poll;

mod backend;
mod tick_type;

// One of these defines `TimerQueue` and `Delay`. They differ in where a pending deadline's node
// lives: in the awaiting future, or in storage the executor keeps per task.
#[cfg_attr(
    feature = "integrated-timers",
    path = "timer_queue/queue_integrated.rs"
)]
#[cfg_attr(
    not(feature = "integrated-timers"),
    path = "timer_queue/queue_generic.rs"
)]
mod queue;

pub use backend::TimerQueueBackend;
pub use queue::{Delay, TimerQueue};
pub use tick_type::TimerQueueTicks;

/// Future returned by `timeout` and `timeout_at`.
pub struct Timeout<'q, Backend: TimerQueueBackend, F> {
    delay: Delay<'q, Backend>,
    future: F,
}

impl<Backend: TimerQueueBackend, F: Future> Future for Timeout<'_, Backend, F> {
    type Output = Result<F::Output, TimeoutError>;

    fn poll(self: Pin<&mut Self>, cx: &mut core::task::Context<'_>) -> Poll<Self::Output> {
        let inner = unsafe { self.get_unchecked_mut() };

        {
            let f = unsafe { Pin::new_unchecked(&mut inner.future) };
            if let Poll::Ready(v) = f.poll(cx) {
                return Poll::Ready(Ok(v));
            }
        }

        {
            let d = unsafe { Pin::new_unchecked(&mut inner.delay) };
            if d.poll(cx).is_ready() {
                return Poll::Ready(Err(TimeoutError));
            }
        }

        Poll::Pending
    }
}
