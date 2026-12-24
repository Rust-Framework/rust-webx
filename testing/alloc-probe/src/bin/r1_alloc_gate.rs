//! R1 zero-heap-allocation gate for the `RequestContext` scope path.
//!
//! Development harness (never published): a counting `GlobalAlloc` counts every
//! `alloc`/`realloc` in this process. The framework crates forbid `unsafe`; the
//! counting allocator lives only here.
//!
//! ```text
//! cargo run -p alloc-probe --bin r1_alloc_gate
//! ```
//!
//! The measured path is the outermost request scope plus a nested `run` entry
//! and the extension-container `get` lookups. A negative control (inserting a
//! typed value) must allocate, which proves the probe actually counts.

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use webx::RequestContext;

/// `alloc` + `realloc` calls observed by this process.
static ALLOCS: AtomicU64 = AtomicU64::new(0);

struct CountingAlloc;

unsafe impl GlobalAlloc for CountingAlloc {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        ALLOCS.fetch_add(1, Ordering::Relaxed);
        System.alloc(layout)
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        System.dealloc(ptr, layout);
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        ALLOCS.fetch_add(1, Ordering::Relaxed);
        System.realloc(ptr, layout, new_size)
    }
}

#[global_allocator]
static GLOBAL: CountingAlloc = CountingAlloc;

const ITERATIONS: u64 = 1000;

fn main() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("gate runtime");

    runtime.block_on(async {
        // Warm-up: runtime and thread-local initialization happen outside the
        // measured window.
        for _ in 0..50 {
            RequestContext::run(None, async {}).await;
        }

        // Negative control: a real insert must allocate. If the probe were
        // blind, this delta would be zero and the gate below could not trust a
        // zero result.
        let sanity_before = ALLOCS.load(Ordering::Relaxed);
        RequestContext::run(None, async {
            RequestContext::insert(Arc::new(1u64));
            assert!(RequestContext::get::<u64>().is_some());
        })
        .await;
        let sanity_delta = ALLOCS.load(Ordering::Relaxed) - sanity_before;
        assert!(
            sanity_delta > 0,
            "allocation probe is not counting allocations (sanity delta = {sanity_delta})"
        );

        // Measured window: outer scope + nested run + extension `get` lookups.
        let before = ALLOCS.load(Ordering::Relaxed);
        for _ in 0..ITERATIONS {
            RequestContext::run_with_trace_and_baggage(None, None, None, async {
                RequestContext::run(None, async {
                    assert!(RequestContext::get::<u64>().is_none());
                })
                .await;
                assert!(RequestContext::get::<u64>().is_none());
            })
            .await;
        }
        let delta = ALLOCS.load(Ordering::Relaxed) - before;

        // The extension container dies with the outermost entry.
        assert!(
            RequestContext::get::<u64>().is_none(),
            "the extension value must not outlive its scope"
        );

        if delta != 0 {
            let per_iter = delta as f64 / ITERATIONS as f64;
            eprintln!(
                "R1 alloc gate FAILED: {delta} allocations over {ITERATIONS} iterations \
                 ({per_iter:.3} per request)"
            );
            std::process::exit(1);
        }

        println!(
            "R1 alloc gate OK: 0 allocations over {ITERATIONS} iterations (sanity control allocated {sanity_delta})"
        );
    });
}
