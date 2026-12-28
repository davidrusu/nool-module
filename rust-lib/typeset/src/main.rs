//! Sets one page, for the process that started it (`nool_typeset::process`).

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering};

use nool_typeset::process::{TOO_MUCH, serve};

/// So much memory it may have.
const MOST: usize = 4 << 30;
static HAS: AtomicUsize = AtomicUsize::new(0);

/// The system's memory, counted: about to have too much, the process ends.
struct Counted;

fn take(more: usize) {
    if HAS.fetch_add(more, Ordering::Relaxed).saturating_add(more) > MOST {
        // SAFETY: it only ends the process, without a word to what else is in it.
        unsafe { libc::_exit(TOO_MUCH) }
    }
}

fn give(back: usize) {
    HAS.fetch_sub(back, Ordering::Relaxed);
}

// SAFETY: all of it is the system's; counting allocates nothing.
unsafe impl GlobalAlloc for Counted {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        take(layout.size());
        unsafe { System.alloc(layout) }
    }
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        take(layout.size());
        unsafe { System.alloc_zeroed(layout) }
    }
    unsafe fn dealloc(&self, at: *mut u8, layout: Layout) {
        give(layout.size());
        unsafe { System.dealloc(at, layout) }
    }
    unsafe fn realloc(&self, at: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        take(size);
        give(layout.size());
        unsafe { System.realloc(at, layout, size) }
    }
}

#[global_allocator]
static MEMORY: Counted = Counted;

fn main() {
    serve()
}
