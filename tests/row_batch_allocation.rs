#![cfg(not(target_arch = "wasm32"))]

use kleio::core::query::row_batch::RowBatch;
use mnemosyne::counting::{measure, measure_attempts, AttemptAllocator, CountingAllocator};
use std::{alloc::System, hint::black_box};

#[global_allocator]
static ALLOCATOR: AttemptAllocator<CountingAllocator<System>> =
    AttemptAllocator::new(CountingAllocator::new(System));

#[test]
fn checked_row_batch_growth_is_amortized_and_retention_is_bounded() {
    for n in [0_usize, 1, 16, 256, 4096, 100_000] {
        let ((batch, delta), attempts) = measure_attempts(|| {
            measure(|| {
                let mut batch = RowBatch::try_with_shape(0, 2).unwrap();
                for row in 0..n {
                    let value = black_box(row as u64);
                    batch
                        .try_push_bounded_row(2, n, n * 2, [Ok::<_, ()>(value), Ok(value + 1)])
                        .unwrap();
                }
                black_box(batch)
            })
        });
        let attempts = attempts.unwrap();
        assert_eq!(batch.len(), n);
        assert_eq!(batch.cells().len(), n * 2);
        assert_eq!(
            delta.bytes_deallocated, 0,
            "growth should be monotonic at allocator-call boundaries"
        );
        // Net successful requested-live storage, not transient realloc or system RSS.
        let retain = delta.bytes_retained();
        let cap_bytes = n * 2 * size_of::<u64>() + (n + 1) * size_of::<usize>();
        assert_eq!(retain, cap_bytes as isize);
        assert!(attempts.operations() <= 40);
        assert!(attempts.requested_bytes <= cap_bytes * 3);
        let (_, released) = measure(|| drop(batch));
        assert_eq!(released.bytes_retained(), -retain);
        eprintln!("n={n} attempts={} requested_bytes={} allocator_boundary_peak_live={retain} retained_before_drop={retain} retained_after_drop=0", attempts.operations(), attempts.requested_bytes);
    }
    let ((control, delta), attempts) = measure_attempts(|| measure(|| black_box(vec![7_u8; 128])));
    let attempts = attempts.unwrap();
    assert_eq!(
        (attempts.operations(), attempts.requested_bytes, delta.bytes_retained()),
        (1, 128, 128)
    );
    assert_eq!(measure(|| drop(control)).1.bytes_retained(), -128);
}

#[test]
fn admitted_shape_needs_no_allocations_while_appending() {
    const N: usize = 4096;
    let (mut batch, reserved) = measure_attempts(|| RowBatch::try_with_shape(N, 2).unwrap());
    let reserved = reserved.unwrap();
    assert_eq!(reserved.operations(), 2);
    assert_eq!(reserved.requested_bytes, N * 2 * size_of::<u64>() + (N + 1) * size_of::<usize>());
    let ((), appended) = measure_attempts(|| {
        for row in 0..N {
            let value = black_box(row as u64);
            batch.try_push_bounded_row(2, N, N * 2, [Ok::<_, ()>(value), Ok(value + 1)]).unwrap();
        }
    });
    let appended = appended.unwrap();
    assert_eq!((appended.operations(), appended.requested_bytes), (0, 0));
    assert_eq!(&batch[N - 1], &[4095, 4096]);
    eprintln!("preallocated n={N}, reserve_operations={} reserve_requested_bytes={} append_operations=0 append_requested_bytes=0", reserved.operations(), reserved.requested_bytes);
}
