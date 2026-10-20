//! Bound live Rust allocations before the untrusted parser can grow its heap.
//! Allocator/OS overhead is separately observed by the broker's process budget.
use std::{
    alloc::{GlobalAlloc, Layout, System},
    ptr,
    sync::atomic::{AtomicUsize, Ordering},
};

pub const MAX_HEAP_BYTES: usize = 384 * 1024 * 1024;

pub struct BoundedAllocator {
    used: AtomicUsize,
    maximum: usize,
}

impl BoundedAllocator {
    pub const fn new(maximum: usize) -> Self {
        Self {
            used: AtomicUsize::new(0),
            maximum,
        }
    }

    fn reserve(&self, bytes: usize) -> bool {
        self.used
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |used| {
                used.checked_add(bytes).filter(|next| *next <= self.maximum)
            })
            .is_ok()
    }

    fn release(&self, bytes: usize) {
        self.used.fetch_sub(bytes, Ordering::Relaxed);
    }
}

// SAFETY: Every successful allocation retains exactly its Layout size in the
// atomic budget until deallocation. Failed System operations roll back their
// reservation, and realloc retains the original reservation on failure.
unsafe impl GlobalAlloc for BoundedAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        if !self.reserve(layout.size()) {
            return ptr::null_mut();
        }
        // SAFETY: GlobalAlloc's caller supplied a valid nonzero layout.
        let result = unsafe { System.alloc(layout) };
        if result.is_null() {
            self.release(layout.size());
        }
        result
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        if !self.reserve(layout.size()) {
            return ptr::null_mut();
        }
        // SAFETY: The caller supplied a valid nonzero layout.
        let result = unsafe { System.alloc_zeroed(layout) };
        if result.is_null() {
            self.release(layout.size());
        }
        result
    }

    unsafe fn dealloc(&self, pointer: *mut u8, layout: Layout) {
        // SAFETY: The caller returns a live allocation with its original layout.
        unsafe {
            System.dealloc(pointer, layout);
        }
        self.release(layout.size());
    }

    unsafe fn realloc(&self, pointer: *mut u8, old: Layout, new_size: usize) -> *mut u8 {
        let growth = new_size.saturating_sub(old.size());
        if !self.reserve(growth) {
            return ptr::null_mut();
        }
        // SAFETY: The caller supplies a live allocation, its layout and a valid
        // new size. System preserves the original allocation on failure.
        let result = unsafe { System.realloc(pointer, old, new_size) };
        if result.is_null() {
            self.release(growth);
        } else if new_size < old.size() {
            self.release(old.size() - new_size);
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn growth_refusal_preserves_live_memory_and_shrink_releases_budget() {
        let allocator = BoundedAllocator::new(32);
        let layout = Layout::from_size_align(16, 8).unwrap();
        // SAFETY: This test maintains the allocation layouts through realloc
        // and frees each successful allocation exactly once.
        unsafe {
            let first = allocator.alloc_zeroed(layout);
            assert!(!first.is_null());
            assert_eq!(*first, 0);
            let second = allocator.alloc(layout);
            assert!(!second.is_null());
            assert!(allocator.alloc(layout).is_null());
            assert!(allocator.realloc(first, layout, 24).is_null());
            assert_eq!(allocator.used.load(Ordering::Relaxed), 32);
            let small = allocator.realloc(first, layout, 8);
            assert!(!small.is_null());
            assert_eq!(allocator.used.load(Ordering::Relaxed), 24);
            allocator.dealloc(small, Layout::from_size_align(8, 8).unwrap());
            allocator.dealloc(second, layout);
        }
        assert_eq!(allocator.used.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn reservation_overflow_is_refused_without_changing_accounting() {
        let allocator = BoundedAllocator::new(usize::MAX);
        assert!(allocator.reserve(1));
        assert!(!allocator.reserve(usize::MAX));
        assert_eq!(allocator.used.load(Ordering::Relaxed), 1);
        allocator.release(1);
    }
}
