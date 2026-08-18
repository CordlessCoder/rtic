//! Per-task storage for an integrated timer queue.
//!
//! A timer queue normally keeps its bookkeeping in the future that is awaiting, which puts a
//! linked-list node and a cloned waker into every `await` site. An *integrated* queue keeps one
//! node per task instead, in memory the executor owns, and reaches it from the waker.
//!
//! The executor provides the memory and the queue decides what to put in it, so neither crate can
//! depend on the other. They meet at two symbols, which the executor defines:
//!
//! ```text
//! #[unsafe(no_mangle)]
//! extern "Rust" fn __rtic_timer_item_from_waker(waker: &Waker)
//!     -> Option<(&'static TimerItem, TaskRef)>
//!
//! #[unsafe(no_mangle)]
//! extern "Rust" fn __rtic_timer_wake(task: TaskRef)
//! ```
//!
//! [`TaskRef`] is how a queue wakes a task without keeping a whole `Waker` per node, which on a
//! 32-bit target is one word instead of two.
//!
//! Enabling one of the `timer-item-size-N-words` features is the queue implementation's job, and
//! how it asks for enough room for its own node type. Without one the item is zero-sized, so an
//! executor that nobody schedules against costs nothing for it.

use core::cell::UnsafeCell;
use core::ptr::NonNull;
use core::task::Waker;

/// A task an integrated timer queue can wake.
///
/// One word, where a `Waker` is two. Opaque: only the executor that handed it out knows what it
/// points at.
#[derive(Copy, Clone, PartialEq, Eq)]
#[repr(transparent)]
pub struct TaskRef(NonNull<()>);

impl TaskRef {
    /// Name a task by the pointer the executor identifies it with.
    ///
    /// # Safety
    ///
    /// Only the executor defining `__rtic_timer_wake` may call this, with a pointer that function
    /// accepts.
    pub const unsafe fn new(task: NonNull<()>) -> Self {
        Self(task)
    }

    /// The pointer this was built from.
    pub const fn as_ptr(self) -> NonNull<()> {
        self.0
    }

    /// Wake the task.
    pub fn wake(self) {
        unsafe extern "Rust" {
            fn __rtic_timer_wake(task: TaskRef);
        }

        unsafe { __rtic_timer_wake(self) }
    }
}

const ITEM_WORDS: usize = if cfg!(feature = "timer-item-size-8-words") {
    8
} else if cfg!(feature = "timer-item-size-6-words") {
    6
} else if cfg!(feature = "timer-item-size-4-words") {
    4
} else {
    0
};

/// Raw storage for one timer queue node, belonging to one task.
///
/// Opaque: the queue implementation reinterprets it through [`TimerItem::as_ref`].
#[repr(align(8))]
pub struct TimerItem {
    // The queue writes through a shared reference, so the storage owns the mutability rather
    // than a cast from `&self` doing it, which would be undefined behaviour.
    data: UnsafeCell<[usize; ITEM_WORDS]>,
}

impl Default for TimerItem {
    fn default() -> Self {
        Self::new()
    }
}

impl TimerItem {
    /// Zero-initialized storage.
    pub const fn new() -> Self {
        Self {
            data: UnsafeCell::new([0; ITEM_WORDS]),
        }
    }

    /// The item belonging to the task this waker wakes, and a reference to that task.
    ///
    /// `None` if the waker did not come from an executor that provides items, which is what a
    /// queue should fall back on rather than reinterpreting a foreign pointer.
    ///
    /// # Safety
    ///
    /// The caller must call this only from a timer queue implementation.
    pub unsafe fn from_waker(waker: &Waker) -> Option<(&'static Self, TaskRef)> {
        unsafe extern "Rust" {
            fn __rtic_timer_item_from_waker(waker: &Waker)
                -> Option<(&'static TimerItem, TaskRef)>;
        }

        unsafe { __rtic_timer_item_from_waker(waker) }
    }

    /// Reinterpret the storage as the queue's own node type.
    ///
    /// Shared rather than mutable, because the walk over a queue and a concurrent schedule can
    /// both hold a reference to one node. Put the mutable state in `Cell`s.
    ///
    /// # Safety
    ///
    /// `T` must be valid when zero-initialized, and one item must be read as one `T` for its
    /// whole life.
    pub unsafe fn as_ref<T>(&self) -> &T {
        const { validate::<T>() };

        unsafe { &*self.data.get().cast::<T>() }
    }
}

const fn validate<T>() {
    assert!(
        size_of::<TimerItem>() >= size_of::<T>(),
        "the timer queue node does not fit in a TimerItem: select a larger timer-item-size-N-words feature"
    );
    assert!(
        align_of::<TimerItem>() >= align_of::<T>(),
        "the timer queue node needs an alignment greater than 8"
    );
}
