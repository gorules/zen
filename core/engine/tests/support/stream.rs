//! BENCH_STREAM=1 measures columns without timing packing or consuming the result.
//! Use BENCH_ALLOC=1 or ZEN_CENSUS=1 in a separate run from the timing pass.
use serde_json::{json, Value};
use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::hint::black_box;
use std::time::Instant;
use zen_engine::ColumnarOutput;

#[derive(Default, Clone, Copy)]
struct Stats {
    allocations: usize,
    allocated: usize,
    live: isize,
    blocks: isize,
    peak: isize,
}

thread_local! {
    static SAMPLE: Cell<Option<Stats>> = const { Cell::new(None) };
}

struct Counting;

impl Counting {
    fn record(old: usize, new: usize) {
        SAMPLE.with(|slot| {
            if let Some(mut s) = slot.get() {
                let delta = new as isize - old as isize;
                s.allocations += usize::from(new != 0);
                s.allocated += delta.max(0) as usize;
                s.live += delta;
                s.blocks += isize::from(old == 0) - isize::from(new == 0);
                s.peak = s.peak.max(s.live);
                slot.set(Some(s));
            }
        });
    }
}

// The matrix runs the kernel on the current thread. Count requested bytes,
// excluding allocator metadata and counting only net growth on reallocation.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        let p = System.alloc(l);
        if !p.is_null() {
            Self::record(0, l.size());
        }
        p
    }
    unsafe fn alloc_zeroed(&self, l: Layout) -> *mut u8 {
        let p = System.alloc_zeroed(l);
        if !p.is_null() {
            Self::record(0, l.size());
        }
        p
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        Self::record(l.size(), 0);
        System.dealloc(p, l);
    }
    unsafe fn realloc(&self, p: *mut u8, l: Layout, n: usize) -> *mut u8 {
        let result = System.realloc(p, l, n);
        if !result.is_null() {
            Self::record(l.size(), n);
        }
        result
    }
}

#[global_allocator]
static GLOBAL: Counting = Counting;

#[allow(dead_code)]
pub fn footprint<T>(run: impl FnOnce() -> T) -> (usize, usize, isize, isize) {
    SAMPLE.set(Some(Stats::default()));
    let value = run();
    let stats = SAMPLE.take().unwrap();
    drop(value);
    (stats.allocations, stats.allocated, stats.live, stats.blocks)
}

pub fn measure<'a>(
    pack: Instant,
    reps: usize,
    mut run: impl FnMut() -> ColumnarOutput<'a>,
) -> Value {
    let packing = pack.elapsed().as_nanos();
    let start = Instant::now();
    let warmup = run();
    let first = start.elapsed().as_nanos();
    let rows = warmup.rows;
    let errors = warmup.errors.iter().flatten().count();
    let paths = warmup.paths();
    drop(warmup);
    let mut samples = Vec::with_capacity(reps);
    for _ in 0..reps.max(1) {
        let start = Instant::now();
        drop(black_box(run()));
        samples.push(start.elapsed().as_nanos());
    }
    samples.sort_unstable();
    let measure = std::env::var_os("BENCH_ALLOC").is_some();
    if measure {
        SAMPLE.set(Some(Stats::default()));
    }
    let out = run();
    let allocation = SAMPLE.take();
    let start = Instant::now();
    for row in 0..rows {
        drop(black_box(out.row(row)));
    }
    let consume = start.elapsed().as_nanos();
    let encode = out.traces().map(|traces| {
        let start = Instant::now();
        let mut buf = String::new();
        black_box(traces.write_all(&mut buf));
        start.elapsed().as_nanos()
    });
    json!({"rows":rows,"errors":errors,"laned":paths.laned,"hosted":paths.hosted,
        "pack_ns":packing, "first_ns":first, "execute_ns":samples[samples.len()/2],
        "consume_ns":consume, "encode_ns":encode, "allocated":allocation.map(|s|s.allocated),
        "peak":allocation.map(|s|s.peak)})
}
