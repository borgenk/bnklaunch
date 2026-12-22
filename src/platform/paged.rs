//! An ArrayVec in memory of its own, for the few too large for the stack.
//!
//! A function touches every page of its stack frame on entry, so a megabyte
//! array on the stack costs a megabyte of page faults before the function's
//! first line runs, however few of its slots are ever used. An anonymous mapping
//! is supplied as it is touched, so the capacity nothing reaches costs address
//! space alone. The kernel picks the size of each piece: a page, or up to two
//! megabytes where transparent huge pages are on and the mapping has room.

use core::ops::{Deref, DerefMut};
use core::ptr::NonNull;

use crate::platform::arena::ArrayVec;
use crate::platform::error::{Error, Result};
use crate::platform::syscall;

/// An ArrayVec that lives in its own mapping. Moving one moves a pointer.
pub struct PagedVec<T, const N: usize> {
    ptr: NonNull<ArrayVec<T, N>>,
}

impl<T, const N: usize> PagedVec<T, N> {
    const SIZE: usize = size_of::<ArrayVec<T, N>>();

    /// An empty vector. Fails when the kernel has no address space to give.
    pub fn new() -> Result<Self> {
        const {
            assert!(
                align_of::<ArrayVec<T, N>>() <= 4096,
                "a mapping is aligned to a page"
            )
        };
        // SAFETY: a null hint lets the kernel choose the address, so the mapping
        // replaces nothing, and the result is checked before it is used.
        let ptr = unsafe {
            syscall::mmap(
                core::ptr::null_mut(),
                Self::SIZE,
                syscall::PROT_READ | syscall::PROT_WRITE,
                syscall::MAP_PRIVATE | syscall::MAP_ANONYMOUS,
                -1,
                0,
            )
        };
        if syscall::mmap_failed(ptr) {
            return Err(Error::from_errno(syscall::mmap_errno(ptr)));
        }
        let ptr = NonNull::new(ptr.cast()).ok_or_else(|| Error::msg("mmap returned null"))?;
        // The mapping already holds an empty vector: anonymous pages read as
        // zero, and an ArrayVec is a length beside slots that may hold anything
        // while the length is zero.
        Ok(Self { ptr })
    }
}

impl<T, const N: usize> Deref for PagedVec<T, N> {
    type Target = ArrayVec<T, N>;
    fn deref(&self) -> &ArrayVec<T, N> {
        // SAFETY: the mapping is large enough and aligned for the vector, has
        // held a valid one since new, and lasts until drop. Only self points
        // into it, so the borrow of self covers it.
        unsafe { self.ptr.as_ref() }
    }
}

impl<T, const N: usize> DerefMut for PagedVec<T, N> {
    fn deref_mut(&mut self) -> &mut ArrayVec<T, N> {
        // SAFETY: as for deref, and the borrow of self is exclusive.
        unsafe { self.ptr.as_mut() }
    }
}

impl<T, const N: usize> Drop for PagedVec<T, N> {
    fn drop(&mut self) {
        // SAFETY: drop runs once, so the vector is dropped once, and its mapping,
        // which new made at exactly this size, goes after it.
        unsafe {
            core::ptr::drop_in_place(self.ptr.as_ptr());
            syscall::munmap(self.ptr.as_ptr().cast(), Self::SIZE);
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::dev::faults;
    use crate::platform::paged::*;
    use std::rc::Rc;

    #[test]
    fn starts_empty_and_keeps_what_is_pushed() {
        let mut v: PagedVec<u64, 4096> = PagedVec::new().expect("map");
        assert!(v.is_empty());
        for i in 0..4096 {
            v.push(i).expect("room");
        }
        assert_eq!(v.push(0), Err(0), "the capacity still holds");
        assert!(v.iter().copied().eq(0..4096));
    }

    #[test]
    fn dropping_it_drops_its_elements_once() {
        let probe = Rc::new(());
        let mut v: PagedVec<Rc<()>, 8> = PagedVec::new().expect("map");
        for _ in 0..3 {
            v.push(probe.clone()).expect("room");
        }
        // A move hands over the mapping; only the last owner drops it.
        let moved = v;
        assert_eq!(Rc::strong_count(&probe), 4);
        drop(moved);
        assert_eq!(Rc::strong_count(&probe), 1);
    }

    #[test]
    fn capacity_costs_no_pages_until_it_is_used() {
        const CAP: usize = 16 * 1024 * 1024;
        let before = faults::this_thread();
        let mut v: PagedVec<u8, CAP> = PagedVec::new().expect("map");
        v.push(1).expect("room");
        let faulted = faults::this_thread() - before;
        assert!(faulted < 64, "{faulted} faults for one byte");
    }

    #[test]
    fn a_mapping_the_kernel_refuses_is_an_error() {
        // The whole user address space, which other mappings already share.
        const CAP: usize = (1 << 47) - 8192;
        assert!(PagedVec::<u8, CAP>::new().is_err());
    }
}
