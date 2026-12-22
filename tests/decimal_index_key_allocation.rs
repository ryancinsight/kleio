use kleio::core::common::types::{Decimal, DecimalType};
use kleio::core::indexing::decimal_key::{DecimalIndexComparison, DecimalIndexKeyCodec};
use std::alloc::{GlobalAlloc, Layout, System};
use std::hint::black_box;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed};

struct Counting;
static ENABLED: AtomicBool = AtomicBool::new(false);
static ALLOCS: AtomicUsize = AtomicUsize::new(0);
#[global_allocator]
static ALLOCATOR: Counting = Counting;
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if ENABLED.load(Relaxed) {
            ALLOCS.fetch_add(1, Relaxed);
        }
        unsafe { System.alloc(layout) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        if ENABLED.load(Relaxed) {
            ALLOCS.fetch_add(1, Relaxed);
        }
        unsafe { System.realloc(ptr, layout, size) }
    }
}

#[test]
fn fixed_scale_key_and_range_have_no_heap_allocations() {
    let codec = DecimalIndexKeyCodec::new(DecimalType::new(20, 4).unwrap());
    let value = Decimal::parse_literal("-9999999999999999.9999").unwrap();
    let threshold = Decimal::parse_literal("-9999999999999999.99985").unwrap();
    ALLOCS.store(0, Relaxed);
    ENABLED.store(true, Relaxed);
    let start = std::time::Instant::now();
    let mut checksum = 0_i128;
    for _ in 0..100_000 {
        let key = codec.encode(Some(black_box(value))).unwrap().unwrap();
        let restored = codec.decode(black_box(&key)).unwrap();
        checksum = checksum.checked_add(restored.coefficient()).unwrap();
        black_box(codec.ranges(DecimalIndexComparison::Lt, Some(black_box(threshold))).unwrap());
    }
    let elapsed = start.elapsed();
    ENABLED.store(false, Relaxed);
    assert_eq!(checksum, value.coefficient() * 100_000);
    assert_eq!(ALLOCS.load(Relaxed), 0);
    eprintln!("iterations=100000 allocations=0 elapsed={elapsed:?}");
}
