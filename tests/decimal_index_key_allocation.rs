#![cfg(not(target_arch = "wasm32"))]

use kleio::core::common::types::{Decimal, DecimalType};
use kleio::core::indexing::decimal_key::{DecimalIndexComparison, DecimalIndexKeyCodec};
use std::hint::black_box;
#[path = "support/thread_alloc.rs"]
mod thread_alloc;
use thread_alloc::measure;

#[test]
fn fixed_scale_key_and_range_have_no_heap_allocations() {
    let codec = DecimalIndexKeyCodec::new(DecimalType::new(20, 4).unwrap());
    let value = Decimal::parse_literal("-9999999999999999.9999").unwrap();
    let threshold = Decimal::parse_literal("-9999999999999999.99985").unwrap();
    let ((checksum, elapsed), (allocations, bytes)) = measure(|| {
        let start = std::time::Instant::now();
        let mut checksum = 0_i128;
        for _ in 0..100_000 {
            let key = codec.encode(Some(black_box(value))).unwrap().unwrap();
            let restored = codec.decode(black_box(&key)).unwrap();
            checksum = checksum.checked_add(restored.coefficient()).unwrap();
            black_box(
                codec.ranges(DecimalIndexComparison::Lt, Some(black_box(threshold))).unwrap(),
            );
        }
        let elapsed = start.elapsed();
        (checksum, elapsed)
    });
    assert_eq!(checksum, value.coefficient() * 100_000);
    assert_eq!((allocations, bytes), (0, 0));
    eprintln!("iterations=100000 allocations=0 elapsed={elapsed:?}");
}
