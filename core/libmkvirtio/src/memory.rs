// SPDX-License-Identifier: Apache-2.0
//! Memory of an instance, which it may change at any time and take back
//!
//! No reference to it is ever made, except to atomics: it is copied, or
//! accessed through them.

use nix::sys::mman::{madvise, mmap, mmap_anonymous, munmap, MapFlags, MmapAdvise, ProtFlags};
use std::ffi::c_void;
use std::io;
use std::num::NonZeroUsize;
use std::os::fd::BorrowedFd;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicU16, AtomicU32};
use std::sync::Arc;

const READ_WRITE: ProtFlags = ProtFlags::PROT_READ.union(ProtFlags::PROT_WRITE);

pub(crate) struct Mapping {
    ptr: NonNull<c_void>,
    len: NonZeroUsize,
}

// SAFETY: shared memory has no thread, and all accesses are copies or atomic
unsafe impl Send for Mapping {}
unsafe impl Sync for Mapping {}

impl Mapping {
    pub(crate) fn new(fd: BorrowedFd, offset: u64, len: u64) -> io::Result<Arc<Mapping>> {
        let invalid = || io::Error::from_raw_os_error(libc::EINVAL);
        let len = usize::try_from(len)
            .ok()
            .and_then(NonZeroUsize::new)
            .ok_or_else(invalid)?;
        let offset = offset.try_into().map_err(|_| invalid())?;
        // SAFETY: a new mapping, at an address of the kernel's choice
        let ptr = unsafe { mmap(None, len, READ_WRITE, MapFlags::MAP_SHARED, fd, offset)? };
        let mapping = Mapping { ptr, len };
        // Forking a helper would copy the page tables of the whole spawn, and
        // the device stands still for that long
        // SAFETY: the range is the mapping
        unsafe { madvise(ptr, len.get(), MmapAdvise::MADV_DONTFORK)? };
        Ok(Arc::new(mapping))
    }

    /// Put memory of our own in its place. What still uses it goes on, but
    /// nothing gets to the instance any more
    fn revoke(&self) {
        let addr = NonZeroUsize::new(self.ptr.as_ptr() as usize);
        let flags = MapFlags::MAP_PRIVATE | MapFlags::MAP_NORESERVE | MapFlags::MAP_FIXED;
        // SAFETY: it replaces what is ours, at once for all threads
        if let Err(e) = unsafe { mmap_anonymous(addr, self.len, READ_WRITE, flags) } {
            eprintln!("mk-virtio: cannot let go of the instance's memory: {e}");
            std::process::abort();
        }
    }
}

impl Drop for Mapping {
    fn drop(&mut self) {
        // SAFETY: every Buffer in it holds the Arc, so none is left
        let _ = unsafe { munmap(self.ptr, self.len.get()) };
    }
}

/// A range of memory, which stays valid as long as this exists
#[derive(Clone)]
pub struct Buffer {
    ptr: *mut u8,
    len: usize,
    _mapping: Option<Arc<Mapping>>,
}

// SAFETY: as for Mapping
unsafe impl Send for Buffer {}
unsafe impl Sync for Buffer {}

impl Buffer {
    /// # Safety
    /// The memory must be valid, and only be accessed as this module does,
    /// until the buffer and its clones are gone
    #[cfg(any(test, feature = "testing"))]
    pub unsafe fn from_raw(ptr: *mut u8, len: usize) -> Buffer {
        Buffer {
            ptr,
            len,
            _mapping: None,
        }
    }

    #[allow(clippy::len_without_is_empty)]
    pub fn len(&self) -> usize {
        self.len
    }

    /// For libraries that take addresses. They may read and write there, but
    /// must expect that the instance does so at the same time
    pub fn as_ptr(&self) -> *mut u8 {
        self.ptr
    }

    fn at(&self, offset: usize, len: usize) -> *mut u8 {
        assert!(
            offset <= self.len && len <= self.len - offset,
            "outside the buffer"
        );
        self.ptr.wrapping_add(offset)
    }

    /// Append @len bytes at @offset to @to
    pub fn read(&self, offset: usize, len: usize, to: &mut Vec<u8>) {
        let from = self.at(offset, len);
        to.reserve(len);
        // SAFETY: at() has checked the source, and reserve() made room
        unsafe {
            std::ptr::copy_nonoverlapping(from, to.as_mut_ptr().add(to.len()), len);
            to.set_len(to.len() + len);
        }
    }

    pub fn write(&self, offset: usize, data: &[u8]) {
        let to = self.at(offset, data.len());
        // SAFETY: at() has checked the destination
        unsafe { std::ptr::copy_nonoverlapping(data.as_ptr(), to, data.len()) }
    }

    /// One copy, so that what is checked is what is used
    pub(crate) fn read_array<const N: usize>(&self, offset: usize) -> [u8; N] {
        let from = self.at(offset, N);
        // SAFETY: checked by at(), and bytes have no alignment
        unsafe { std::ptr::read_volatile(from.cast()) }
    }

    pub(crate) fn is_aligned(&self, to: usize) -> bool {
        (self.ptr as usize).is_multiple_of(to)
    }

    pub(crate) fn u16_at(&self, offset: usize) -> &AtomicU16 {
        let p = self.at(offset, 2).cast::<u16>();
        assert!(p.is_aligned());
        // SAFETY: valid and aligned, as long as self is
        unsafe { AtomicU16::from_ptr(p) }
    }

    pub(crate) fn u32_at(&self, offset: usize) -> &AtomicU32 {
        let p = self.at(offset, 4).cast::<u32>();
        assert!(p.is_aligned());
        // SAFETY: valid and aligned, as long as self is
        unsafe { AtomicU32::from_ptr(p) }
    }
}

/// Part of the memory of an instance, at the addresses its driver uses
pub(crate) struct Region {
    pub(crate) start: u64,
    pub(crate) len: u64,
    /// Tells apart what comes and goes at one address
    pub(crate) offset: u64,
    mapping: Arc<Mapping>,
}

impl Region {
    pub(crate) fn map(fd: BorrowedFd, start: u64, len: u64, offset: u64) -> io::Result<Region> {
        Ok(Region {
            start,
            len,
            offset,
            mapping: Mapping::new(fd, offset, len)?,
        })
    }

    pub(crate) fn buffer(&self, addr: u64, len: u64) -> Option<Buffer> {
        let at = addr.checked_sub(self.start)?;
        if len == 0 || at.checked_add(len)? > self.len {
            return None;
        }
        Some(Buffer {
            ptr: self
                .mapping
                .ptr
                .as_ptr()
                .cast::<u8>()
                .wrapping_add(at as usize),
            len: len as usize,
            _mapping: Some(self.mapping.clone()),
        })
    }
}

impl Drop for Region {
    fn drop(&mut self) {
        // Without users the mapping goes away with us
        if Arc::strong_count(&self.mapping) > 1 {
            self.mapping.revoke();
        }
    }
}
