//! The timer queue with its nodes in the tasks.
//!
//! A pending deadline needs somewhere to keep a list link, the instant, and a waker. The other
//! arm keeps them in the future that is awaiting, which puts them in every `await` site and makes
//! that future non-trivially droppable. Here they live in storage the executor keeps per task,
//! reached from the waker, so [`Delay`] is an instant and a reference and needs no `Drop`.
//!
//! Two consequences worth knowing:
//!
//! - One node per task, so a task awaiting two deadlines at once keeps the earlier of the two and
//!   re-schedules the later after it is polled. Correct, at the cost of one extra poll.
//! - A dropped [`Delay`] leaves its node queued, so the task is woken once for a deadline it no
//!   longer waits on. That spurious poll is why no `Drop` is needed.

use super::{Timeout, TimerQueueBackend, TimerQueueTicks};

use core::cell::Cell;
use core::future::Future;
use core::marker::PhantomData;
use core::pin::Pin;
use core::ptr::NonNull;
use core::sync::atomic::{AtomicBool, Ordering};
use core::task::{Poll, Waker};

use rtic_common::timer_item::{TaskRef, TimerItem};

/// One task's node, living in the [`TimerItem`] the executor provides.
///
/// Every field is zero-valid, which is what `TimerItem::as_ref` requires: a null `next` is
/// `None`, a zero instant is a valid tick count, and a null task reference is `None`.
struct Node<Backend: TimerQueueBackend> {
    next: Cell<Option<NonNull<Node<Backend>>>>,
    expires_at: Cell<Backend::Ticks>,
    /// The task to wake, and `Some` exactly while this node is queued.
    ///
    /// The queued flag has to be this rather than `next.is_some()`: the last node in the queue has
    /// no next and would read as unqueued, then be linked ahead of itself with its deadline
    /// replaced by the later one.
    ///
    /// A [`TaskRef`] rather than a `Waker` because it is half the size, which is what keeps the
    /// node to four words.
    task: Cell<Option<TaskRef>>,
}

/// A timer queue for async executors, keeping one node per task.
///
/// # Blocking
///
/// Scheduling a deadline and servicing the timer interrupt both take a global critical section,
/// so they lock the whole system for O(n) in the number of pending deadlines.
pub struct TimerQueue<Backend: TimerQueueBackend> {
    head: Cell<Option<NonNull<Node<Backend>>>>,
    initialized: AtomicBool,
    _p: PhantomData<Backend>,
}

// SAFETY: `head` and every node reachable from it are only touched inside a critical section.
unsafe impl<Backend: TimerQueueBackend> Sync for TimerQueue<Backend> {}

impl<Backend: TimerQueueBackend> Default for TimerQueue<Backend> {
    fn default() -> Self {
        Self::new()
    }
}

impl<Backend: TimerQueueBackend> TimerQueue<Backend> {
    /// Make a new queue.
    pub const fn new() -> Self {
        Self {
            head: Cell::new(None),
            initialized: AtomicBool::new(false),
            _p: PhantomData,
        }
    }

    /// Forwards the `Monotonic::now()` method.
    #[inline(always)]
    pub fn now(&self) -> Backend::Ticks {
        Backend::now()
    }

    /// Takes the initialized monotonic to initialize the TimerQueue.
    pub fn initialize(&self, backend: Backend) {
        self.initialized.store(true, Ordering::SeqCst);

        // Don't run drop on `Backend`
        core::mem::forget(backend);
    }

    /// Queue `waker`'s task to be woken at `at`, and report whether the timer needs re-arming.
    fn schedule_wake(&self, at: Backend::Ticks, waker: &Waker) -> bool {
        // SAFETY: called only from here, and the reference is shared so it cannot alias badly.
        let (item, task) = unsafe { TimerItem::from_waker(waker) }.expect(
            "the integrated timer queue needs a waker from a task that provides a timer item; \
             turn off rtic-time's `integrated-timers` to use it with another executor",
        );

        // SAFETY: `Node` is zero-valid, and this queue reads every item it owns as a `Node`.
        let node: &Node<Backend> = unsafe { item.as_ref() };

        critical_section::with(|_| {
            if node.task.get().is_some() {
                // Already queued. Only an earlier deadline changes anything.
                if node.expires_at.get().is_at_least(at) {
                    node.expires_at.set(at);
                    return true;
                }

                return false;
            }

            node.expires_at.set(at);
            node.task.set(Some(task));
            node.next.set(self.head.replace(Some(NonNull::from(node))));

            true
        })
    }

    /// Wake every task whose deadline has passed, and return the next deadline still pending.
    fn next_expiration(&self, now: Backend::Ticks) -> Option<Backend::Ticks> {
        critical_section::with(|_| {
            let mut next: Option<Backend::Ticks> = None;
            let mut cur = self.head.take();

            while let Some(p) = cur {
                // SAFETY: nodes live in the executors' `static`s and are only linked here.
                let node: &Node<Backend> = unsafe { p.as_ref() };

                cur = node.next.get();
                node.next.set(None);

                let at = node.expires_at.get();
                if now.is_at_least(at) {
                    if let Some(task) = node.task.take() {
                        task.wake();
                    }
                } else {
                    next = Some(match next {
                        Some(soonest) if soonest.is_at_least(at) => at,
                        Some(soonest) => soonest,
                        None => at,
                    });

                    node.next.set(self.head.replace(Some(p)));
                }
            }

            next
        })
    }

    /// Call this in the interrupt handler of the hardware timer supporting the `Monotonic`
    ///
    /// # Safety
    ///
    /// It's always safe to call, but it must only be called from the interrupt of the
    /// monotonic timer for correct operation.
    pub unsafe fn on_monotonic_interrupt(&self) {
        Backend::clear_compare_flag();
        Backend::on_interrupt();

        loop {
            match self.next_expiration(Backend::now()) {
                Some(instant) => {
                    Backend::enable_timer();
                    Backend::set_compare(instant);

                    if Backend::now().is_at_least(instant) {
                        // The time for the next instant passed while handling it,
                        // continue dequeueing
                        continue;
                    }

                    break;
                }
                None => {
                    Backend::disable_timer();

                    break;
                }
            }
        }
    }

    /// Timeout at a specific time.
    pub fn timeout_at<F: Future>(
        &self,
        instant: Backend::Ticks,
        future: F,
    ) -> Timeout<'_, Backend, F> {
        Timeout {
            delay: self.delay_until(instant),
            future,
        }
    }

    /// Timeout after at least a specific duration.
    #[inline]
    pub fn timeout_after<F: Future>(
        &self,
        duration: Backend::Ticks,
        future: F,
    ) -> Timeout<'_, Backend, F> {
        self.timeout_at(self.deadline(duration), future)
    }

    /// Delay for at least some duration of time.
    #[inline]
    pub fn delay(&self, duration: Backend::Ticks) -> Delay<'_, Backend> {
        self.delay_until(self.deadline(duration))
    }

    /// Delay to some specific time instant.
    pub fn delay_until(&self, instant: Backend::Ticks) -> Delay<'_, Backend> {
        if !self.initialized.load(Ordering::Relaxed) {
            panic!(
                "The timer queue is not initialized with a monotonic, you need to run `initialize`"
            );
        }

        Delay {
            instant,
            queue: self,
        }
    }

    /// Wait for one period longer than asked, because by definition timers have an uncertainty
    /// of one period, so waiting for 'at least' needs to compensate for that.
    fn deadline(&self, duration: Backend::Ticks) -> Backend::Ticks {
        let now = Backend::now();
        let mut timeout = now.wrapping_add(duration);

        if now != timeout {
            timeout = timeout.wrapping_add(Backend::Ticks::ONE_TICK);
        }

        timeout
    }
}

/// Future returned by `delay` and `delay_until`.
pub struct Delay<'q, Backend: TimerQueueBackend> {
    instant: Backend::Ticks,
    queue: &'q TimerQueue<Backend>,
}

impl<Backend: TimerQueueBackend> Future for Delay<'_, Backend> {
    type Output = ();

    fn poll(self: Pin<&mut Self>, cx: &mut core::task::Context<'_>) -> Poll<Self::Output> {
        if Backend::now().is_at_least(self.instant) {
            return Poll::Ready(());
        }

        if self.queue.schedule_wake(self.instant, cx.waker()) {
            Backend::pend_interrupt();
        }

        Poll::Pending
    }
}
