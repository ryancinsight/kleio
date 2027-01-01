//! Allocator-instrumented regression tests for #95 (`bincode_compat` and `PrimaryKeyList`
//! zero-preallocation deserialization, duplicate-key in-place update at capacity, and
//! exact final-chunk sizing).

use kleio::core::common::bincode_compat::{self, Serialize};
use kleio::core::common::types::value::Value;
use kleio::core::indexing::primary_keys::PrimaryKeyList;
use kleio::core::wal::log_record::{ActiveTransactionInfo, DirtyPageInfo};
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::collections::HashMap;

struct CountingAlloc;

thread_local! {
    static COUNTING: Cell<bool> = const { Cell::new(false) };
    static THREAD_BYTES: Cell<usize> = const { Cell::new(0) };
    static THREAD_CALLS: Cell<usize> = const { Cell::new(0) };
}

#[global_allocator]
static GLOBAL: CountingAlloc = CountingAlloc;

unsafe impl GlobalAlloc for CountingAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let _ = COUNTING.try_with(|c| {
            if c.get() {
                let _ = THREAD_BYTES.try_with(|b| b.set(b.get().saturating_add(layout.size())));
                let _ = THREAD_CALLS.try_with(|n| n.set(n.get().saturating_add(1)));
            }
        });
        System.alloc(layout)
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        System.dealloc(ptr, layout)
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let _ = COUNTING.try_with(|c| {
            if c.get() {
                let _ = THREAD_BYTES.try_with(|b| b.set(b.get().saturating_add(new_size)));
                let _ = THREAD_CALLS.try_with(|n| n.set(n.get().saturating_add(1)));
            }
        });
        System.realloc(ptr, layout, new_size)
    }
}

fn measure_allocs<F: FnOnce() -> R, R>(f: F) -> (R, usize, usize) {
    struct ResetGuard;
    impl Drop for ResetGuard {
        fn drop(&mut self) {
            COUNTING.with(|c| c.set(false));
        }
    }
    THREAD_BYTES.with(|b| b.set(0));
    THREAD_CALLS.with(|n| n.set(0));
    COUNTING.with(|c| c.set(true));
    let _guard = ResetGuard;
    let res = f();
    COUNTING.with(|c| c.set(false));
    let bytes = THREAD_BYTES.with(Cell::get);
    let calls = THREAD_CALLS.with(Cell::get);
    (res, bytes, calls)
}

#[test]
fn probe_corrupt_bincode_and_primary_key_list_allocations() {
    let huge = 32_000_000u64.to_le_bytes();

    // 1. Direct bincode_compat types on 8-byte corrupt length prefix -> expect small/zero alloc
    // (note: error String formatting may allocate a small message, but NEVER proportional to huge!)
    let (r, b_u8, _) = measure_allocs(|| bincode_compat::deserialize::<_, Vec<u8>>(&mut &huge[..]));
    assert!(r.is_err());
    eprintln!("corrupt Vec<u8> alloc bytes: {b_u8}");

    let (r, b_f32, _) =
        measure_allocs(|| bincode_compat::deserialize::<_, Vec<f32>>(&mut &huge[..]));
    assert!(r.is_err());
    eprintln!("corrupt Vec<f32> alloc bytes: {b_f32}");

    let (r, b_val, _) =
        measure_allocs(|| bincode_compat::deserialize::<_, Vec<Value>>(&mut &huge[..]));
    assert!(r.is_err());
    eprintln!("corrupt Vec<Value> alloc bytes: {b_val}");

    let (r, b_act, _) = measure_allocs(|| {
        bincode_compat::deserialize::<_, Vec<ActiveTransactionInfo>>(&mut &huge[..])
    });
    assert!(r.is_err());
    eprintln!("corrupt Vec<ActiveTransactionInfo> alloc bytes: {b_act}");

    let (r, b_dirty, _) =
        measure_allocs(|| bincode_compat::deserialize::<_, Vec<DirtyPageInfo>>(&mut &huge[..]));
    assert!(r.is_err());
    eprintln!("corrupt Vec<DirtyPageInfo> alloc bytes: {b_dirty}");

    let (r, b_map, _) = measure_allocs(|| {
        bincode_compat::deserialize::<_, HashMap<Vec<u8>, Vec<u8>>>(&mut &huge[..])
    });
    assert!(r.is_err());
    eprintln!("corrupt HashMap alloc bytes: {b_map}");

    // 2. PrimaryKeyList with corrupt outer length (8 bytes)
    let (r, b_pkl_outer, _) =
        measure_allocs(|| bincode_compat::deserialize::<_, PrimaryKeyList>(&mut &huge[..]));
    assert!(r.is_err());
    eprintln!("corrupt PrimaryKeyList outer len alloc bytes: {b_pkl_outer}");

    // 3. PrimaryKeyList with valid outer len=1, corrupt inner pk_len=32 MiB (16 bytes)
    let mut corrupt_pkl_inner = Vec::new();
    corrupt_pkl_inner.extend_from_slice(&1u64.to_le_bytes());
    corrupt_pkl_inner.extend_from_slice(&32_000_000u64.to_le_bytes());
    let (r, b_pkl_inner, _) = measure_allocs(|| {
        bincode_compat::deserialize::<_, PrimaryKeyList>(&mut corrupt_pkl_inner.as_slice())
    });
    assert!(r.is_err());
    eprintln!("corrupt PrimaryKeyList inner pk_len alloc bytes: {b_pkl_inner}");

    // 4. Persisted HashIndex wire format: HashMap<Vec<u8>, PrimaryKeyList> with corrupt inner pk_len
    let mut corrupt_hash_index = Vec::new();
    1u64.serialize(&mut corrupt_hash_index).unwrap();
    b"key1".to_vec().serialize(&mut corrupt_hash_index).unwrap();
    1u64.serialize(&mut corrupt_hash_index).unwrap();
    32_000_000u64.serialize(&mut corrupt_hash_index).unwrap();
    let (r, b_hi, _) = measure_allocs(|| {
        bincode_compat::deserialize::<_, HashMap<Vec<u8>, PrimaryKeyList>>(
            &mut corrupt_hash_index.as_slice(),
        )
    });
    assert!(r.is_err());
    eprintln!("corrupt HashMap<Vec<u8>, PrimaryKeyList> alloc bytes: {b_hi}");

    assert!(b_u8 < 512, "Vec<u8> speculatively allocated {b_u8} bytes");
    assert!(b_f32 < 512, "Vec<f32> speculatively allocated {b_f32} bytes");
    assert!(b_val < 512, "Vec<Value> speculatively allocated {b_val} bytes");
    assert!(b_act < 512, "Vec<ActiveTransactionInfo> speculatively allocated {b_act} bytes");
    assert!(b_dirty < 512, "Vec<DirtyPageInfo> speculatively allocated {b_dirty} bytes");
    assert!(b_map < 512, "HashMap speculatively allocated {b_map} bytes");
    assert!(
        b_pkl_outer < 512,
        "PrimaryKeyList outer len speculatively allocated {b_pkl_outer} bytes"
    );
    assert!(
        b_pkl_inner < 512,
        "PrimaryKeyList inner pk_len speculatively allocated {b_pkl_inner} bytes"
    );
    assert!(b_hi < 512, "HashIndex store speculatively allocated {b_hi} bytes");
}

#[test]
fn probe_hashmap_duplicate_key_at_capacity_no_rehash() {
    let mut encoded = Vec::new();
    // 3 distinct keys fill initial HashMap capacity (3), then 4th entry duplicates k1.
    4u64.serialize(&mut encoded).unwrap();
    for (k, v) in [
        (&b"k1"[..], &b"v1"[..]),
        (&b"k2"[..], &b"v2"[..]),
        (&b"k3"[..], &b"v3"[..]),
        (&b"k1"[..], &b"v1_updated"[..]),
    ] {
        k.to_vec().serialize(&mut encoded).unwrap();
        v.to_vec().serialize(&mut encoded).unwrap();
    }
    let decoded: HashMap<Vec<u8>, Vec<u8>> =
        bincode_compat::deserialize(&mut encoded.as_slice()).unwrap();
    assert_eq!(decoded.len(), 3);
    assert_eq!(decoded.get(b"k1".as_slice()), Some(&b"v1_updated".to_vec()));
    eprintln!("decoded.capacity() = {}", decoded.capacity());
    assert_eq!(decoded.capacity(), 3, "duplicate key at capacity must not trigger rehash/growth");
}

#[test]
fn probe_vec_exact_final_chunk_and_singleton_capacity() {
    // Multi-chunk Vec<u8> (10_000 bytes > 8192 chunk size)
    let payload = vec![0xABu8; 10_000];
    let encoded = bincode_compat::serialize_to_vec(&payload).unwrap();
    let decoded: Vec<u8> = bincode_compat::deserialize(&mut encoded.as_slice()).unwrap();
    assert_eq!(decoded, payload);
    eprintln!("Vec<u8>(10_000) capacity = {}", decoded.capacity());
    assert_eq!(decoded.capacity(), 10_000, "final chunk should not double capacity to 16384");

    // Singleton Vec<f32>
    let single_f32 = vec![1.25f32];
    let encoded_f32 = bincode_compat::serialize_to_vec(&single_f32).unwrap();
    let decoded_f32: Vec<f32> = bincode_compat::deserialize(&mut encoded_f32.as_slice()).unwrap();
    assert_eq!(decoded_f32, single_f32);
    eprintln!("Vec<f32>(1) capacity = {}", decoded_f32.capacity());
    assert_eq!(decoded_f32.capacity(), 1, "singleton Vec<f32> should reserve exact capacity 1");
}

#[test]
fn primary_key_list_retries_interrupted_and_handles_multi_chunk_entries() {
    use std::io::Read;

    struct FlakyReader<'a> {
        data: &'a [u8],
        pos: usize,
        interrupt_next: bool,
    }
    impl Read for FlakyReader<'_> {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            self.interrupt_next = !self.interrupt_next;
            if self.interrupt_next {
                return Err(std::io::Error::new(std::io::ErrorKind::Interrupted, "retry"));
            }
            let rem = &self.data[self.pos..];
            if rem.is_empty() {
                return Ok(0);
            }
            let n = rem.len().min(buf.len()).min(1024);
            buf[..n].copy_from_slice(&rem[..n]);
            self.pos += n;
            Ok(n)
        }
    }

    let mut list = PrimaryKeyList::new();
    let big_key: Vec<u8> = (0..18_000).map(|i| (i % 251) as u8).collect();
    list.push(&big_key);
    list.push(b"");
    list.push(b"tail_pk");

    let encoded = bincode_compat::serialize_to_vec(&list).unwrap();
    let mut reader = FlakyReader { data: &encoded, pos: 0, interrupt_next: false };
    let decoded: PrimaryKeyList = bincode_compat::deserialize(&mut reader).unwrap();
    assert_eq!(decoded, list);
}

#[test]
fn primary_key_list_many_small_keys_avoids_quadratic_reallocation() {
    let mut list = PrimaryKeyList::new();
    for i in 0u64..500 {
        list.push(&i.to_be_bytes());
    }
    let encoded = bincode_compat::serialize_to_vec(&list).unwrap();
    let (decoded, bytes, calls) = measure_allocs(|| {
        bincode_compat::deserialize::<_, PrimaryKeyList>(&mut encoded.as_slice()).unwrap()
    });
    assert_eq!(decoded, list);
    eprintln!("PrimaryKeyList(500 x 8B) deserialize: calls={calls}, bytes={bytes}");
    assert!(
        calls <= 32,
        "deserializing 500 small primary keys should grow geometrically (<= 32 alloc calls), got {calls} calls ({bytes} bytes)"
    );
    assert!(
        bytes <= 32_768,
        "deserializing 4 KiB of primary keys should allocate <= 32 KiB total, got {bytes} bytes ({calls} calls)"
    );
}

#[test]
fn json_value_hash_zero_alloc_on_sorted_objects_and_deep_tail_nesting() {
    use kleio::core::types::JsonValue;
    use std::collections::hash_map::DefaultHasher;
    use std::hash::{Hash, Hasher};

    fn hash_of(v: &JsonValue) -> u64 {
        let mut h = DefaultHasher::new();
        v.hash(&mut h);
        h.finish()
    }

    // 1. Scalar, flat array, flat sorted object, and tail-nested objects all hash with 0 heap allocations.
    let flat_obj = JsonValue(serde_json::json!({
        "a": 1,
        "b": "hello",
        "c": true,
        "d": null,
        "e": -0.0,
    }));
    let flat_obj_pos = JsonValue(serde_json::json!({
        "a": 1,
        "b": "hello",
        "c": true,
        "d": null,
        "e": 0.0,
    }));
    let flat_arr = JsonValue(serde_json::json!([1, 2, 3, -0.0, "x", null, false]));
    let tail_nested_neg = JsonValue(serde_json::json!({"a": {"b": [-0.0]}}));
    let tail_nested_pos = JsonValue(serde_json::json!({"a": {"b": [0.0]}}));

    let (h1, b1, c1) = measure_allocs(|| hash_of(&flat_obj));
    let (h2, b2, c2) = measure_allocs(|| hash_of(&flat_obj_pos));
    assert_eq!(h1, h2, "signed zero inside object must hash identically");
    assert_eq!((b1, c1), (0, 0), "flat sorted object hashing must not allocate");
    assert_eq!((b2, c2), (0, 0), "flat sorted object hashing must not allocate");

    let (_, b_arr, c_arr) = measure_allocs(|| hash_of(&flat_arr));
    assert_eq!((b_arr, c_arr), (0, 0), "flat array hashing must not allocate");

    let (ht1, bt1, ct1) = measure_allocs(|| hash_of(&tail_nested_neg));
    let (ht2, bt2, ct2) = measure_allocs(|| hash_of(&tail_nested_pos));
    assert_eq!(ht1, ht2, "tail-nested signed zero must hash identically");
    assert_eq!((bt1, ct1), (0, 0), "tail-nested sorted object/array hashing must not allocate");
    assert_eq!((bt2, ct2), (0, 0), "tail-nested sorted object/array hashing must not allocate");

    // 2. Non-tail nested structure allocates only the frame stack (never a per-object key Vec).
    let wide_nested = JsonValue(serde_json::json!({
        "a": {"x": 1, "y": 2, "z": 3},
        "b": {"p": 4, "q": 5, "r": 6},
        "c": [1, 2, 3],
        "d": {"m": 7, "n": 8},
    }));
    let (_, _, c_wide) = measure_allocs(|| hash_of(&wide_nested));
    assert!(
        c_wide <= 1,
        "depth-2 sorted object tree should allocate at most 1 frame stack buffer, got {c_wide}"
    );

    fn drop_json_iteratively(root: serde_json::Value) {
        let mut stack = vec![root];
        while let Some(node) = stack.pop() {
            match node {
                serde_json::Value::Array(arr) => stack.extend(arr),
                serde_json::Value::Object(map) => {
                    for (_, child) in map {
                        stack.push(child);
                    }
                }
                _ => {}
            }
        }
    }

    // 3. Deeply nested JSON (2,000 levels) hashes iteratively without stack overflow.
    // Dismantle the tree iteratively at the end because serde_json::Value's own Drop
    // is recursive and overflows Windows's 1 MiB debug thread stack at depth 2,000.
    let mut deep_pos = serde_json::json!(0.0);
    let mut deep_neg = serde_json::json!(-0.0);
    for _ in 0..2_000 {
        let mut m1 = serde_json::Map::new();
        m1.insert("k".to_string(), deep_pos);
        deep_pos = serde_json::Value::Object(m1);

        let mut m2 = serde_json::Map::new();
        m2.insert("k".to_string(), deep_neg);
        deep_neg = serde_json::Value::Object(m2);
    }
    let deep_pos = JsonValue(deep_pos);
    let deep_neg = JsonValue(deep_neg);
    let (hd1, bd1, cd1) = measure_allocs(|| hash_of(&deep_pos));
    let (hd2, bd2, cd2) = measure_allocs(|| hash_of(&deep_neg));
    drop_json_iteratively(deep_pos.0);
    drop_json_iteratively(deep_neg.0);
    assert_eq!(hd1, hd2, "deeply nested signed zeros must hash identically");
    assert_eq!(
        (bd1, cd1),
        (0, 0),
        "single-branch deep object chain should tail-optimize with 0 allocs"
    );
    assert_eq!(
        (bd2, cd2),
        (0, 0),
        "single-branch deep object chain should tail-optimize with 0 allocs"
    );
}
