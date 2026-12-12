use rss_ai_news_observability::{MetricsRecorder, PrometheusMetrics};
use std::{
    alloc::{GlobalAlloc, Layout, System},
    hint::black_box,
    sync::atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed},
    time::Instant,
};

struct CountingAllocator;
#[global_allocator]
static ALLOCATOR: CountingAllocator = CountingAllocator;
static ENABLED: AtomicBool = AtomicBool::new(false);
static ALLOCS: AtomicUsize = AtomicUsize::new(0);
static BYTES: AtomicUsize = AtomicUsize::new(0);

fn track(bytes: usize) {
    if ENABLED.load(Relaxed) {
        ALLOCS.fetch_add(1, Relaxed);
        BYTES.fetch_add(bytes, Relaxed);
    }
}

// All pointer and layout arguments are forwarded unchanged to the same allocator.
unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        track(layout.size());
        unsafe { System.alloc(layout) }
    }
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        track(layout.size());
        unsafe { System.alloc_zeroed(layout) }
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        track(new_size);
        unsafe { System.realloc(ptr, layout, new_size) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) };
    }
}

const UPDATES_PER_SAMPLE: u64 = 10_000;
const ROUNDS: u64 = 7;
const WARMUP_UPDATES: u64 = 1_000;

fn run(metrics: &PrometheusMetrics, key: &'static str, labels: &[(&str, &str)], updates: u64) {
    for _ in 0..updates {
        black_box(metrics).counter_inc(black_box(key), black_box(labels), black_box(1));
    }
}

fn main() {
    let metrics = PrometheusMetrics::new();
    let scenarios: [(&str, &[(&str, &str)]); 3] = [
        ("rss_extract_claimed_total", &[]),
        ("rss_entry_inserted_total", &[("category", "ai")]),
        (
            "rss_feed_fetch_total",
            &[("category", "ai"), ("status", "succeeded")],
        ),
    ];
    for (key, labels) in scenarios {
        run(&metrics, key, labels, WARMUP_UPDATES);
    }
    for round in 0..ROUNDS {
        for offset in 0..3 {
            let (key, labels) = scenarios[((round + offset) % 3) as usize];
            ALLOCS.store(0, Relaxed);
            BYTES.store(0, Relaxed);
            ENABLED.store(true, Relaxed);
            run(&metrics, key, labels, UPDATES_PER_SAMPLE);
            ENABLED.store(false, Relaxed);
            let (allocs, bytes) = (ALLOCS.load(Relaxed), BYTES.load(Relaxed));
            let start = Instant::now();
            run(&metrics, key, labels, UPDATES_PER_SAMPLE);
            let elapsed = start.elapsed();
            println!(
                "{round},{},{allocs},{bytes},{}",
                labels.len(),
                elapsed.as_nanos()
            );
        }
    }
    let expected = (WARMUP_UPDATES + 2 * UPDATES_PER_SAMPLE * ROUNDS).to_string();
    let data = metrics.render();
    for (key, _) in scenarios {
        assert_eq!(
            data.lines()
                .find(|line| line.starts_with(key))
                .unwrap()
                .split_whitespace()
                .last(),
            Some(expected.as_str())
        );
    }
}
