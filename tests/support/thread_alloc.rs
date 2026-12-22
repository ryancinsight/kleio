//! Strict allocation witness for synchronous, calling-thread-only kernels.
//! Do not use for operations that intentionally allocate via worker threads.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

struct Counting;

thread_local! {
    // Const initialization and a trivially droppable state avoid heap/TLS
    // destructor initialization in the allocator itself.
    static ACTIVE: Cell<Option<(usize, usize)>> = const { Cell::new(None) };
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

fn record(bytes: usize) {
    // Allocations during unrelated thread startup/teardown cannot belong to
    // this measured scope. An unavailable TLS slot must never panic here.
    let _ = ACTIVE.try_with(|slot| {
        if let Some((calls, requested)) = slot.get() {
            // GlobalAlloc must not unwind, even on theoretical counter overflow.
            slot.set(Some((calls.saturating_add(1), requested.saturating_add(bytes))));
        }
    });
}

unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        record(layout.size());
        unsafe { System.alloc(layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        record(layout.size());
        unsafe { System.alloc_zeroed(layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        record(size);
        unsafe { System.realloc(ptr, layout, size) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }
}

struct Scope;

impl Drop for Scope {
    fn drop(&mut self) {
        let _ = ACTIVE.try_with(|slot| slot.set(None));
    }
}

/// Count all alloc, alloc_zeroed and realloc requests on this thread during
/// a synchronous closure; bytes are cumulative requested bytes, not peak.
pub fn measure<T>(work: impl FnOnce() -> T) -> (T, (usize, usize)) {
    let scope = ACTIVE.with(|slot| {
        assert!(slot.get().is_none(), "nested allocation measurement");
        slot.set(Some((0, 0)));
        Scope
    });
    let value = work();
    let counts = ACTIVE.with(|slot| slot.get().expect("active allocation measurement"));
    drop(scope);
    (value, counts)
}
