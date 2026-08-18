//! A test that verifies the [`TimerQueue`] with its nodes in the tasks.
//!
//! To run this test, you need to activate the `critical-section/std` and `integrated-timers`
//! features.
//!
//! The queue reaches a node through the waker, so the test brings its own minimal executor: a
//! task is a `static` holding the item the queue asks for, and the two symbols the queue resolves
//! wakers through are defined here rather than by `rtic`.
#![cfg(feature = "integrated-timers")]

use core::{
    future::Future,
    pin::Pin,
    ptr::NonNull,
    sync::atomic::{AtomicBool, AtomicU64, Ordering},
    task::{Context, Poll, RawWaker, RawWakerVTable, Waker},
};

use parking_lot::Mutex;
use rtic_common::timer_item::{TaskRef, TimerItem};
use rtic_time::timer_queue::{TimerQueue, TimerQueueBackend};

/// One task of the fake executor.
struct Task {
    /// The room the queue keeps its node in.
    timer: TimerItem,
    woken: AtomicBool,
}

// SAFETY: the queue only touches an item inside a critical section, which is what an executor
// providing items promises. `rtic` asserts the same thing about its own.
unsafe impl Sync for Task {}

impl Task {
    const fn new() -> Self {
        Self {
            timer: TimerItem::new(),
            woken: AtomicBool::new(false),
        }
    }

    fn waker(&'static self) -> Waker {
        let p: *const Task = self;

        unsafe { Waker::from_raw(RawWaker::new(p.cast(), &VTABLE)) }
    }

    /// Whether the task was woken since this was last called.
    fn take_woken(&self) -> bool {
        self.woken.swap(false, Ordering::AcqRel)
    }
}

static VTABLE: RawWakerVTable = RawWakerVTable::new(clone, wake, wake, drop_waker);

unsafe fn clone(p: *const ()) -> RawWaker {
    RawWaker::new(p, &VTABLE)
}

unsafe fn wake(p: *const ()) {
    let task = unsafe { &*p.cast::<Task>() };
    task.woken.store(true, Ordering::Release);
}

unsafe fn drop_waker(_: *const ()) {}

#[no_mangle]
unsafe extern "Rust" fn __rtic_timer_item_from_waker(
    waker: &Waker,
) -> Option<(&'static TimerItem, TaskRef)> {
    let p = waker.data();
    let task = unsafe { &*p.cast::<Task>() };

    Some((&task.timer, unsafe {
        TaskRef::new(NonNull::new(p.cast_mut()).unwrap())
    }))
}

#[no_mangle]
unsafe extern "Rust" fn __rtic_timer_wake(task: TaskRef) {
    unsafe { wake(task.as_ptr().as_ptr().cast_const()) }
}

static NOW: AtomicU64 = AtomicU64::new(0);
static COMPARE: Mutex<Option<u64>> = Mutex::new(None);
static TIMER_QUEUE: TimerQueue<TestBackend> = TimerQueue::new();

struct TestBackend;

impl TimerQueueBackend for TestBackend {
    type Ticks = u64;

    fn now() -> Self::Ticks {
        NOW.load(Ordering::Acquire)
    }

    fn set_compare(instant: Self::Ticks) {
        *COMPARE.lock() = Some(instant);
    }

    fn clear_compare_flag() {}

    fn pend_interrupt() {
        unsafe { TIMER_QUEUE.on_monotonic_interrupt() }
    }

    fn timer_queue() -> &'static TimerQueue<Self> {
        &TIMER_QUEUE
    }
}

/// Advance to `to`, servicing the timer interrupt at every tick the compare register names.
fn advance_to(to: u64) {
    while NOW.load(Ordering::Acquire) < to {
        NOW.fetch_add(1, Ordering::Release);

        if *COMPARE.lock() == Some(NOW.load(Ordering::Acquire)) {
            unsafe { TIMER_QUEUE.on_monotonic_interrupt() }
        }
    }
}

/// Poll `fut` with `task`'s waker.
fn poll<F: Future>(fut: Pin<&mut F>, task: &'static Task) -> Poll<F::Output> {
    let waker = task.waker();
    fut.poll(&mut Context::from_waker(&waker))
}

static A: Task = Task::new();
static B: Task = Task::new();
static C: Task = Task::new();

#[test]
fn integrated_timer_queue() {
    TIMER_QUEUE.initialize(TestBackend);

    two_tasks_wake_in_deadline_order();
    one_task_keeps_its_earliest_deadline();
    a_dropped_delay_leaves_its_node_queued();
}

fn two_tasks_wake_in_deadline_order() {
    let mut late = core::pin::pin!(TIMER_QUEUE.delay_until(300));
    let mut soon = core::pin::pin!(TIMER_QUEUE.delay_until(100));

    assert!(poll(late.as_mut(), &A).is_pending());
    assert!(poll(soon.as_mut(), &B).is_pending());

    advance_to(100);
    assert!(B.take_woken(), "the earlier deadline did not wake its task");
    assert!(!A.take_woken(), "the later deadline woke early");
    assert!(poll(soon.as_mut(), &B).is_ready());

    advance_to(300);
    assert!(A.take_woken(), "the later deadline did not wake its task");
    assert!(poll(late.as_mut(), &A).is_ready());
}

/// One task has one node, so a second deadline on it either replaces the first or is deferred.
///
/// The regression this pins: a node's link is legitimately null at the tail of the queue, so it
/// cannot serve as the queued flag. Read that way, the tail looks unqueued, and a later deadline
/// overwrites the earlier one and links the node ahead of itself.
fn one_task_keeps_its_earliest_deadline() {
    let start = NOW.load(Ordering::Acquire);
    let (early, late) = (start + 100, start + 300);

    // The only node in the queue, so its link is null.
    let mut first = core::pin::pin!(TIMER_QUEUE.delay_until(early));
    assert!(poll(first.as_mut(), &C).is_pending());

    let mut second = core::pin::pin!(TIMER_QUEUE.delay_until(late));
    assert!(poll(second.as_mut(), &C).is_pending());

    advance_to(early);
    assert!(C.take_woken(), "the earlier deadline was overwritten");
    assert!(poll(first.as_mut(), &C).is_ready());

    // The node is free again, so the deferred deadline queues on the next poll.
    assert!(poll(second.as_mut(), &C).is_pending());

    advance_to(late);
    assert!(C.take_woken(), "the deferred deadline never fired");
    assert!(poll(second.as_mut(), &C).is_ready());
}

/// `Delay` has no `Drop`, so a dropped one is woken once for a deadline nobody waits on.
fn a_dropped_delay_leaves_its_node_queued() {
    let start = NOW.load(Ordering::Acquire);
    let (dropped, kept) = (start + 100, start + 300);

    {
        let mut abandoned = core::pin::pin!(TIMER_QUEUE.delay_until(dropped));
        assert!(poll(abandoned.as_mut(), &A).is_pending());
    }

    advance_to(dropped);
    assert!(A.take_woken(), "the abandoned node did not fire");

    // And the task can schedule again afterwards.
    let mut next = core::pin::pin!(TIMER_QUEUE.delay_until(kept));
    assert!(poll(next.as_mut(), &A).is_pending());

    advance_to(kept);
    assert!(
        A.take_woken(),
        "the task could not schedule after a dropped delay"
    );
    assert!(poll(next.as_mut(), &A).is_ready());
}
