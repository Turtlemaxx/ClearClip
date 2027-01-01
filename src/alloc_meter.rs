//! Global allocator that counts heap allocations per thread.
//!
//! The count is a plain thread-local increment, so it costs nothing measurable, and it turns the
//! "zero allocations in the hot loop" promise into something the tests and live telemetry can check.
//! It sees Rust allocations only; the GPU driver and Media Foundation manage their own heaps.

use std::{
    alloc::{GlobalAlloc, Layout, System},
    cell::Cell,
};

thread_local!(static COUNT: Cell<u64> = const { Cell::new(0) });

pub struct Meter;

fn bump() {
    let _ = COUNT.try_with(|c| c.set(c.get() + 1));
}

// SAFETY: every call is forwarded unchanged to the system allocator.
unsafe impl GlobalAlloc for Meter {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        bump();
        unsafe { System.alloc(l) }
    }
    unsafe fn alloc_zeroed(&self, l: Layout) -> *mut u8 {
        bump();
        unsafe { System.alloc_zeroed(l) }
    }
    unsafe fn realloc(&self, p: *mut u8, l: Layout, n: usize) -> *mut u8 {
        bump();
        unsafe { System.realloc(p, l, n) }
    }
    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        unsafe { System.dealloc(p, l) }
    }
}

pub fn thread_count() -> u64 {
    COUNT.with(Cell::get)
}
