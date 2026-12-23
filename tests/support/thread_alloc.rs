//! Calling-thread budgets for synchronous kernels. Worker traffic is excluded.
//! Measure attempted requests and full resize targets, including failures.

use mnemosyne::counting::{measure_attempts, AttemptAllocator};
use std::alloc::System;

#[global_allocator]
static ALLOCATOR: AttemptAllocator<System> = AttemptAllocator::new(System);

/// Includes nested scopes. An unrepresentable total must fail the budget.
pub fn measure<T>(work: impl FnOnce() -> T) -> (T, (usize, usize)) {
    let (value, attempts) = measure_attempts(work);
    let counts = attempts.expect("allocation request total overflowed usize");
    (value, (counts.operations(), counts.requested_bytes))
}

#[test]
fn nested_shrink_charges_the_full_target_once() {
    use std::alloc::{alloc, dealloc, realloc, Layout};
    use std::hint::black_box;

    let large = Layout::from_size_align(64, 8).unwrap();
    let small = Layout::from_size_align(16, 8).unwrap();
    let (inner, outer) = measure(|| {
        // SAFETY: both layouts are nonempty and have the same alignment.
        // A failed resize leaves the original block live.
        unsafe {
            let ptr = black_box(alloc(large));
            assert!(!ptr.is_null());
            ptr.write_volatile(37);
            let (resized, counts) = measure(|| black_box(realloc(ptr, large, small.size())));
            if resized.is_null() {
                dealloc(ptr, large);
                panic!("small test resize failed");
            }
            assert_eq!(resized.read_volatile(), 37);
            dealloc(resized, small);
            counts
        }
    });
    assert_eq!(inner, (1, 16));
    assert_eq!(outer, (2, 80));
}
