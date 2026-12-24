#![cfg(not(target_arch = "wasm32"))]

use kleio::core::common::types::{Decimal, DecimalType};
use std::hint::black_box;
#[path = "support/thread_alloc.rs"]
mod thread_alloc;
use thread_alloc::measure;

#[test]
fn exact_numeric_operations_and_bounded_preflight_do_not_heap_allocate() {
    let spec = DecimalType::new(20, 4).unwrap();
    let source = [Some("9999999999999999.9999"); 1024];
    let mut scratch = [None; 1024];
    let ((), (count, bytes)) = measure(|| {
        for _ in 0..10_000 {
            let value = spec.parse_exact(black_box("9999999999999999.9999")).unwrap();
            let adjacent = spec.parse_exact(black_box("9999999999999999.9998")).unwrap();
            black_box(value.cmp(&adjacent));
            black_box(spec.parse_rescaled_exact(black_box("-1.23000")).unwrap());
        }
        spec.preflight_exact_into(black_box(&source), black_box(&mut scratch)).unwrap();
    });
    eprintln!(
        "allocations={count} bytes={bytes} decimal_size={} nullable_decimal_size={} schema_size={}",
        std::mem::size_of::<Decimal>(),
        std::mem::size_of::<Option<Decimal>>(),
        std::mem::size_of::<DecimalType>()
    );
    assert_eq!((count, bytes), (0, 0));
    assert_eq!(scratch.last().unwrap().unwrap().coefficient(), 99_999_999_999_999_999_999);
}

#[test]
fn scoped_counter_isolates_other_threads_without_missing_same_thread_allocations() {
    use std::alloc::{alloc, alloc_zeroed, dealloc, realloc, Layout};
    use std::sync::atomic::{
        AtomicU8,
        Ordering::{Acquire, Release},
    };

    // Keep real heap calls visible to the optimizer in release as well.
    fn allocate_128() {
        let layout = Layout::from_size_align(128, 8).unwrap();
        unsafe {
            let ptr = black_box(alloc(layout));
            assert!(!ptr.is_null());
            ptr.write_volatile(42);
            dealloc(ptr, layout);
        }
    }

    // Release either spin waiter on unwind, so an actual regression fails
    // the test rather than leaving a scoped thread waiting forever.
    struct SignalOnDrop<'a>(&'a AtomicU8, u8);
    impl Drop for SignalOnDrop<'_> {
        fn drop(&mut self) {
            self.0.store(self.1, Release);
        }
    }
    let phase = AtomicU8::new(0);
    let spec = DecimalType::new(20, 4).unwrap();
    std::thread::scope(|scope| {
        let _abort = SignalOnDrop(&phase, 4);
        let worker = scope.spawn(|| {
            let _done = SignalOnDrop(&phase, 3);
            phase.store(1, Release);
            loop {
                match phase.load(Acquire) {
                    2 => break,
                    4 => return (0, 0),
                    _ => std::hint::spin_loop(),
                }
            }
            measure(allocate_128).1
        });
        while phase.load(Acquire) != 1 {
            assert_ne!(phase.load(Acquire), 3, "worker exited before handshake");
            std::hint::spin_loop();
        }
        let ((), counts) = measure(|| {
            phase.store(2, Release);
            // Exactly the numeric loop used by the old diagnostic; the
            // worker's allocation occurs before this measured scope exits.
            for _ in 0..10_000 {
                let value = spec.parse_exact(black_box("9999999999999999.9999")).unwrap();
                let adjacent = spec.parse_exact(black_box("9999999999999999.9998")).unwrap();
                black_box(value.cmp(&adjacent));
                black_box(spec.parse_rescaled_exact(black_box("-1.23000")).unwrap());
            }
            while phase.load(Acquire) != 3 {
                std::hint::spin_loop();
            }
        });
        let worker_counts = worker.join().unwrap();
        eprintln!("foreign worker={worker_counts:?}, calling-thread numeric={counts:?}");
        assert_eq!(worker_counts, (1, 128));
        assert_eq!(counts, (0, 0));
    });
    // The identical 128-byte request on the measured thread must be detected.
    let ((), counts) = measure(allocate_128);
    eprintln!("same-thread deliberate request={counts:?}");
    assert_eq!(counts, (1, 128));
    // Explicitly qualify all three allocation paths used by Rust collections.
    let ((), counts) = measure(|| unsafe {
        let small = Layout::from_size_align(16, 8).unwrap();
        let grown = Layout::from_size_align(32, 8).unwrap();
        let zeroed = Layout::from_size_align(64, 8).unwrap();
        let p = black_box(alloc(small));
        assert!(!p.is_null());
        p.write_volatile(7);
        let p = black_box(realloc(p, small, 32));
        assert!(!p.is_null());
        assert_eq!(p.read_volatile(), 7);
        dealloc(p, grown);
        let p = black_box(alloc_zeroed(zeroed));
        assert!(!p.is_null());
        assert_eq!(p.read_volatile(), 0);
        dealloc(p, zeroed);
    });
    eprintln!("same-thread alloc/realloc/zeroed={counts:?}");
    assert_eq!(counts, (3, 112));
}

#[test]
fn scoped_counter_resets_after_unwind() {
    let raised = std::panic::catch_unwind(|| measure(|| panic!("synthetic scoped-counter unwind")));
    assert!(raised.is_err());
    assert_eq!(measure(|| black_box(17)).1, (0, 0));
}
