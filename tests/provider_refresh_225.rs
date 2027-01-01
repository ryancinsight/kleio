//! Keep the consumed Tyche stream and Hermes vector contract stable through
//! independently released provider upgrades.
#![cfg(not(target_arch = "wasm32"))]
use kleio::core::vector::similarity::{cosine_similarity, dot_product};
use std::hint::black_box;
use std::time::Instant;
use tyche_core::{Counter, Seed, SplitMix64, UserDomain};

#[path = "support/thread_alloc.rs"]
mod thread_alloc;

#[test]
fn consumed_counter_streams_keep_their_known_answer_bits() {
    // Independent integer Mix13/2^-24/2^-53 reference, including wraparound.
    const VEC: u64 = u64::from_le_bytes(*b"klvec001");
    const HNSW: u64 = u64::from_le_bytes(*b"klhnsw01");
    for (index, draw, vector, hnsw, key, wal) in [
        (0, 0, 0x3f1b76fa, 0x3fd27bfaf2e9e4ee, 0x48dc352ebf690437, 0x0029cd97a32238c5),
        (1, 7, 0x3e57cdf0, 0x3fe75c2f9296d7d7, 0x6feea9abad2c2434, 0x0434d40da8fac531),
        (128, 2048, 0x3f2d78a3, 0x3fd76293ea3815c0, 0xe10e1279dcd91154, 0x850ee395e3cd1989),
        (
            u64::MAX,
            u64::MAX,
            0x3e7e8d14,
            0x3fc9ce6050a36e18,
            0xd651cedafe2b91be,
            0x08a84c7fae5e9c03,
        ),
    ] {
        assert_eq!(
            Counter::<UserDomain<VEC>, SplitMix64>::unit::<f32>(
                Seed::new(0x4B4C_4549_4F56_4543),
                index,
                draw,
            )
            .to_bits(),
            vector
        );
        assert_eq!(
            Counter::<UserDomain<HNSW>, SplitMix64>::open_unit::<f64>(
                Seed::new(0x4B4C_4549_4F48_4E53),
                index,
                draw,
            )
            .to_bits(),
            hnsw
        );
        assert_eq!(
            Counter::<UserDomain<0x4558_4543>, SplitMix64>::word(
                Seed::new(0xaac8_7319_fbc3_1d20),
                index,
                draw,
            ),
            key
        );
        assert_eq!(
            Counter::<UserDomain<0x5741_4C30>, SplitMix64>::word(Seed::new(123456789), index, draw,),
            wal
        );
    }
}

fn vectors(n: usize) -> (Vec<f32>, Vec<f32>) {
    let a = (0..n).map(|i| ((i * 17 % 31) as i32 - 15) as f32 / 16.).collect();
    let b = (0..n).map(|i| ((i * 13 % 29) as i32 - 14) as f32 / 16.).collect();
    (a, b)
}

fn reference(a: &[f32], b: &[f32]) -> (f64, f64) {
    let dot = a.iter().zip(b).map(|(&x, &y)| f64::from(x) * f64::from(y)).sum::<f64>();
    let norm = |values: &[f32]| values.iter().map(|&x| f64::from(x).powi(2)).sum::<f64>();
    (dot, dot / (norm(a) * norm(b)).sqrt())
}

#[test]
fn vector_dispatch_matches_independent_exact_dot_and_f64_cosine() {
    for n in [3, 31, 32, 33, 257, 4097] {
        let (a, b) = vectors(n);
        let (dot, cosine) = reference(&a, &b);
        assert_eq!(f64::from(dot_product(&a, &b).unwrap()), dot);
        assert!((f64::from(cosine_similarity(&a, &b).unwrap()) - cosine).abs() <= 2e-6);
    }
}

#[test]
#[ignore = "paired release vector dispatch measurement"]
fn warmed_vector_dispatch_cost() {
    for (n, iterations) in [(31, 200_000), (257, 100_000), (4097, 10_000)] {
        let (a, b) = vectors(n);
        let (dot, _) = reference(&a, &b);
        assert_eq!(f64::from(dot_product(&a, &b).unwrap()), dot);
        for sample in 0..16 {
            let ((ns, sum), (calls, bytes)) = thread_alloc::measure(|| {
                let start = Instant::now();
                let mut sum = 0.0;
                for _ in 0..iterations {
                    sum += f64::from(black_box(dot_product(black_box(&a), black_box(&b)).unwrap()));
                }
                (start.elapsed().as_nanos(), sum)
            });
            assert_eq!(sum, dot * f64::from(iterations));
            assert_eq!((calls, bytes), (0, 0));
            eprintln!("provider_dot n={n} sample={sample} ns={ns} calls={calls} bytes={bytes}");
        }
    }
}
