mod common;
use std::{
    alloc::{GlobalAlloc, Layout, System},
    hint::black_box,
    sync::atomic::{AtomicUsize, Ordering::Relaxed},
};

struct Counter;
#[global_allocator]
static ALLOCATOR: Counter = Counter;
static ALLOC: AtomicUsize = AtomicUsize::new(0);
static REALLOC: AtomicUsize = AtomicUsize::new(0);
static FREE: AtomicUsize = AtomicUsize::new(0);
static BYTES: AtomicUsize = AtomicUsize::new(0);
static LIVE: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);

fn record(size: usize) {
    BYTES.fetch_add(size, Relaxed);
    PEAK.fetch_max(LIVE.fetch_add(size, Relaxed) + size, Relaxed);
}

// SAFETY: forward pointers and layouts unchanged to System. Accounting uses
// only non-allocating atomics and updates live bytes on successful calls.
unsafe impl GlobalAlloc for Counter {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let ptr = unsafe { System.alloc(layout) };
        if !ptr.is_null() {
            ALLOC.fetch_add(1, Relaxed);
            record(layout.size());
        }
        ptr
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) };
        FREE.fetch_add(1, Relaxed);
        LIVE.fetch_sub(layout.size(), Relaxed);
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        let ptr = unsafe { System.realloc(ptr, layout, size) };
        if !ptr.is_null() {
            REALLOC.fetch_add(1, Relaxed);
            LIVE.fetch_sub(layout.size(), Relaxed);
            record(size);
        }
        ptr
    }
}

fn measure<T>(key: &str, rows: usize, _: usize, mut op: impl FnMut() -> T) {
    for phase in ["first", "warm"] {
        let start = LIVE.load(Relaxed);
        PEAK.store(start, Relaxed);
        for counter in [&ALLOC, &REALLOC, &FREE, &BYTES] {
            counter.store(0, Relaxed);
        }
        drop(black_box(op()));
        let [a, r, d, b, p, l] =
            [&ALLOC, &REALLOC, &FREE, &BYTES, &PEAK, &LIVE].map(|v| v.load(Relaxed));
        println!(
            "{key},{phase},{a},{r},{d},{b},{},{},{:.4}",
            p - start,
            l as i64 - start as i64,
            a as f64 / rows as f64
        );
    }
}
fn main() {
    println!("fixture,operation,phase,alloc,realloc,dealloc,allocated_bytes,peak_live,retained,alloc_per_row");
    common::run();
}
