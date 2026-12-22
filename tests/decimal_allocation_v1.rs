use kleio::core::common::types::{Decimal, DecimalType};
use std::alloc::{GlobalAlloc, Layout, System};
use std::hint::black_box;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed};

struct Counting;
static ENABLED: AtomicBool = AtomicBool::new(false);
static ALLOCATIONS: AtomicUsize = AtomicUsize::new(0);
static BYTES: AtomicUsize = AtomicUsize::new(0);
#[global_allocator]
static ALLOCATOR: Counting = Counting;
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if ENABLED.load(Relaxed) {
            ALLOCATIONS.fetch_add(1, Relaxed);
            BYTES.fetch_add(layout.size(), Relaxed);
        }
        unsafe { System.alloc(layout) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        if ENABLED.load(Relaxed) {
            ALLOCATIONS.fetch_add(1, Relaxed);
            BYTES.fetch_add(size, Relaxed);
        }
        unsafe { System.realloc(ptr, layout, size) }
    }
}

#[test]
fn exact_numeric_operations_and_bounded_preflight_do_not_heap_allocate() {
    let spec = DecimalType::new(20, 4).unwrap();
    let source = [Some("9999999999999999.9999"); 1024];
    let mut scratch = [None; 1024];
    ALLOCATIONS.store(0, Relaxed);
    BYTES.store(0, Relaxed);
    ENABLED.store(true, Relaxed);
    for _ in 0..10_000 {
        let value = spec.parse_exact(black_box("9999999999999999.9999")).unwrap();
        let adjacent = spec.parse_exact(black_box("9999999999999999.9998")).unwrap();
        black_box(value.cmp(&adjacent));
        black_box(spec.parse_rescaled_exact(black_box("-1.23000")).unwrap());
    }
    spec.preflight_exact_into(black_box(&source), black_box(&mut scratch)).unwrap();
    ENABLED.store(false, Relaxed);
    let count = ALLOCATIONS.load(Relaxed);
    let bytes = BYTES.load(Relaxed);
    eprintln!(
        "allocations={count} bytes={bytes} decimal_size={} nullable_decimal_size={} schema_size={}",
        std::mem::size_of::<Decimal>(),
        std::mem::size_of::<Option<Decimal>>(),
        std::mem::size_of::<DecimalType>()
    );
    assert_eq!((count, bytes), (0, 0));
    assert_eq!(scratch.last().unwrap().unwrap().coefficient(), 99_999_999_999_999_999_999);
}
