// SPDX-License-Identifier: GPL-2.0

//! Kernel page allocation and management.

use crate::{
    alloc::{
        AllocError,
        Flags, //
    },
    bindings,
    error::{
        code::*,
        Result, //
    },
    sync::aref::{
        ARef,
        AlwaysRefCounted,
        RefCounted, //
    },
    types::{
        Opaque,
        Ownable,
        Owned, //
    },
    uaccess::UserSliceReader, //
};
use core::{
    pin::Pin,
    ptr::{
        self,
        NonNull, //
    }, //
};

/// A bitwise shift for the page size.
pub const PAGE_SHIFT: usize = bindings::PAGE_SHIFT as usize;

/// The number of bytes in a page.
pub const PAGE_SIZE: usize = bindings::PAGE_SIZE;

/// A bitmask that gives the page containing a given address.
pub const PAGE_MASK: usize = !(PAGE_SIZE - 1);

/// Rounds up to the next multiple of [`PAGE_SIZE`].
///
/// Returns [`None`] on integer overflow.
///
/// # Examples
///
/// ```
/// use kernel::page::{
///     page_align,
///     PAGE_SIZE,
/// };
///
/// // Requested address is already aligned.
/// assert_eq!(page_align(0x0), Some(0x0));
/// assert_eq!(page_align(PAGE_SIZE), Some(PAGE_SIZE));
///
/// // Requested address needs alignment up.
/// assert_eq!(page_align(0x1), Some(PAGE_SIZE));
/// assert_eq!(page_align(PAGE_SIZE + 1), Some(2 * PAGE_SIZE));
///
/// // Requested address causes overflow (returns `None`).
/// let overflow_addr = usize::MAX - (PAGE_SIZE / 2);
/// assert_eq!(page_align(overflow_addr), None);
/// ```
#[inline(always)]
pub const fn page_align(addr: usize) -> Option<usize> {
    let Some(sum) = addr.checked_add(PAGE_SIZE - 1) else {
        return None;
    };
    Some(sum & PAGE_MASK)
}

/// Trait to be implemented by types which provide an [`Iterator`] of [`Page`] references, such as
/// [`VmallocPageIter`](kernel::alloc::allocator::VmallocPageIter).
pub trait AsPageIter {
    /// The [`Iterator`] type, e.g. [`VmallocPageIter`](kernel::alloc::allocator::VmallocPageIter).
    type Iter<'a>: Iterator<Item = &'a Page>
    where
        Self: 'a;

    /// Returns an [`Iterator`] of [`Page`] references over all pages owned by `self`.
    fn page_iter(&mut self) -> Self::Iter<'_>;
}

/// A `struct page`.
///
/// A `Page` is accessed through a shared reference or through an owning [`ARef<Page>`]. The page
/// allocation is freed when the last reference to it is dropped.
///
/// # Invariants
///
/// The `Page` is backed by a valid `struct page` whose allocation is managed by the page
/// reference count.
#[repr(transparent)]
pub struct Page {
    page: Opaque<bindings::page>,
}

// SAFETY: Pages have no logic that relies on them staying on a given thread, so moving them across
// threads is safe.
unsafe impl Send for Page {}

// SAFETY: Pages have no logic that relies on them not being accessed concurrently, so accessing
// them concurrently is safe.
unsafe impl Sync for Page {}

impl Page {
    /// Allocates a new page.
    ///
    /// # Examples
    ///
    /// Allocate memory for a page.
    ///
    /// ```
    /// use kernel::page::Page;
    ///
    /// let page = Page::alloc_page(GFP_KERNEL)?;
    /// # Ok::<(), kernel::alloc::AllocError>(())
    /// ```
    ///
    /// Allocate memory for a page and zero its contents.
    ///
    /// ```
    /// use kernel::page::Page;
    ///
    /// let page = Page::alloc_page(GFP_KERNEL | __GFP_ZERO)?;
    /// # Ok::<(), kernel::alloc::AllocError>(())
    /// ```
    #[inline]
    pub fn alloc_page(flags: Flags) -> Result<ARef<Self>, AllocError> {
        // SAFETY: Depending on the value of `gfp_flags`, this call may sleep. Other than that, it
        // is always safe to call this method.
        let page = unsafe { bindings::alloc_pages(flags.as_raw(), 0) };
        let page = NonNull::new(page).ok_or(AllocError)?;
        // SAFETY: We just successfully allocated a page, so we own the reference count returned
        // by `alloc_pages`, and we transfer that reference to the new `ARef<Page>`. Since `Page`
        // is transparent, we can cast the pointer directly.
        Ok(unsafe { ARef::from_raw(page.cast()) })
    }

    /// Returns a raw pointer to the page.
    pub fn as_ptr(&self) -> *mut bindings::page {
        self.page.get()
    }

    /// Get the node id containing this page.
    #[inline]
    pub fn nid(&self) -> i32 {
        // SAFETY: Always safe to call with a valid page.
        unsafe { bindings::page_to_nid(self.as_ptr()) }
    }

    /// Create a `&Page` from a raw `struct page` pointer.
    ///
    /// # Safety
    ///
    /// `ptr` must be convertible to a shared reference with a lifetime of `'a`.
    #[inline]
    pub unsafe fn from_raw<'a>(ptr: *const bindings::page) -> &'a Self {
        // INVARIANT: By the function safety requirements, `ptr` refers to a valid `struct page`, so
        // the returned reference upholds the type invariant of `Page`.
        // SAFETY: By function safety requirements, `ptr` is not null and is convertible to a shared
        // reference.
        unsafe { &*ptr.cast() }
    }

    /// Runs a piece of code with this page mapped to an address.
    ///
    /// The page is unmapped when this call returns.
    ///
    /// # Using the raw pointer
    ///
    /// It is up to the caller to use the provided raw pointer correctly. The pointer is valid for
    /// `PAGE_SIZE` bytes and for the duration in which the closure is called. The pointer might
    /// only be mapped on the current thread, and when that is the case, dereferencing it on other
    /// threads is UB. Other than that, the usual rules for dereferencing a raw pointer apply: don't
    /// cause data races, the memory may be uninitialized, and so on.
    ///
    /// If multiple threads map the same page at the same time, then they may reference with
    /// different addresses. However, even if the addresses are different, the underlying memory is
    /// still the same for these purposes (e.g., it's still a data race if they both write to the
    /// same underlying byte at the same time).
    fn with_page_mapped<T>(&self, f: impl FnOnce(*mut u8) -> T) -> T {
        // SAFETY: `page` is valid due to the type invariants on `Page`.
        let mapped_addr = unsafe { bindings::kmap_local_page(self.as_ptr()) };

        let res = f(mapped_addr.cast());

        // This unmaps the page mapped above.
        //
        // SAFETY: Since this API takes the user code as a closure, it can only be used in a manner
        // where the pages are unmapped in reverse order. This is as required by `kunmap_local`.
        //
        // In other words, if this call to `kunmap_local` happens when a different page should be
        // unmapped first, then there must necessarily be a call to `kmap_local_page` other than the
        // call just above in `with_page_mapped` that made that possible. In this case, it is the
        // unsafe block that wraps that other call that is incorrect.
        unsafe { bindings::kunmap_local(mapped_addr) };

        res
    }

    /// Runs a piece of code with a raw pointer to a slice of this page, with bounds checking.
    ///
    /// If `f` is called, then it will be called with a pointer that points at `off` bytes into the
    /// page, and the pointer will be valid for at least `len` bytes. The pointer is only valid on
    /// this task, as this method uses a local mapping.
    ///
    /// If `off` and `len` refers to a region outside of this page, then this method returns
    /// [`EINVAL`] and does not call `f`.
    ///
    /// # Using the raw pointer
    ///
    /// It is up to the caller to use the provided raw pointer correctly. The pointer is valid for
    /// `len` bytes and for the duration in which the closure is called. The pointer might only be
    /// mapped on the current thread, and when that is the case, dereferencing it on other threads
    /// is UB. Other than that, the usual rules for dereferencing a raw pointer apply: don't cause
    /// data races, the memory may be uninitialized, and so on.
    ///
    /// If multiple threads map the same page at the same time, then they may reference with
    /// different addresses. However, even if the addresses are different, the underlying memory is
    /// still the same for these purposes (e.g., it's still a data race if they both write to the
    /// same underlying byte at the same time).
    pub(crate) fn with_pointer_into_page<T>(
        &self,
        off: usize,
        len: usize,
        f: impl FnOnce(*mut u8) -> Result<T>,
    ) -> Result<T> {
        let bounds_ok = off <= PAGE_SIZE && len <= PAGE_SIZE && (off + len) <= PAGE_SIZE;

        if bounds_ok {
            self.with_page_mapped(move |page_addr| {
                // SAFETY: The `off` integer is at most `PAGE_SIZE`, so this pointer offset will
                // result in a pointer that is in bounds or one off the end of the page.
                f(unsafe { page_addr.add(off) })
            })
        } else {
            Err(EINVAL)
        }
    }

    /// Maps the page and reads from it into the given buffer.
    ///
    /// This method will perform bounds checks on the page offset. If `offset .. offset+len` goes
    /// outside of the page, then this call returns [`EINVAL`].
    ///
    /// # Safety
    ///
    /// * Callers must ensure that `dst` is valid for writing `len` bytes.
    /// * Callers must ensure that this call does not race with a write to the same page that
    ///   overlaps with this read.
    pub unsafe fn read_raw(&self, dst: *mut u8, offset: usize, len: usize) -> Result {
        self.with_pointer_into_page(offset, len, move |src| {
            // SAFETY: If `with_pointer_into_page` calls into this closure, then
            // it has performed a bounds check and guarantees that `src` is
            // valid for `len` bytes.
            //
            // There caller guarantees that there is no data race.
            unsafe { ptr::copy_nonoverlapping(src, dst, len) };
            Ok(())
        })
    }

    /// Maps the page and reads from it into the given memory region using byte-wise atomic memory
    /// operations.
    ///
    /// This method will perform bounds checks on the page offset. If `offset .. offset+len` goes
    /// outside of the page, then this call returns [`EINVAL`].
    ///
    /// This function is guaranteed to perform byte-wise atomic memory writes to `dst`, but it may
    /// perform only normal (non-atomic) memory reads from the [`Page`] `self`. Accordingly, the
    /// safety requirements below ask for byte-wise atomic discipline on `dst` and only for absence
    /// of concurrent writes on the source page.
    ///
    /// # Safety
    ///
    /// Callers must ensure that:
    ///
    /// - `dst` is valid for atomic writes for `len` bytes for the duration of the call.
    /// - This call does not race with a write to the source page that overlaps with this read.
    pub unsafe fn read_bytewise_atomic(&self, dst: *mut u8, offset: usize, len: usize) -> Result {
        self.with_pointer_into_page(offset, len, move |src| {
            // SAFETY:
            // - If `with_pointer_into_page` calls into this closure, then it has performed a
            //   bounds check and guarantees that `src` is valid for `len` bytes.
            // - By function safety requirements `dst` is valid for writes for `len` bytes.
            // - By function safety requirements there are no other writes to `src` during this
            //   call.
            // - By function safety requirements all other access to `dst` during this call are
            //   atomic.
            unsafe { kernel::sync::atomic::atomic_per_byte_memcpy(src, dst, len) };
            Ok(())
        })
    }

    /// Maps the page and writes into it from the given buffer.
    ///
    /// This method will perform bounds checks on the page offset. If `offset .. offset+len` goes
    /// outside of the page, then this call returns [`EINVAL`].
    ///
    /// # Safety
    ///
    /// * Callers must ensure that `src` is valid for reading `len` bytes.
    /// * Callers must ensure that this call does not race with a read or write to the same page
    ///   that overlaps with this write.
    pub unsafe fn write_raw(&self, src: *const u8, offset: usize, len: usize) -> Result {
        self.with_pointer_into_page(offset, len, move |dst| {
            // SAFETY: If `with_pointer_into_page` calls into this closure, then it has performed a
            // bounds check and guarantees that `dst` is valid for `len` bytes.
            //
            // There caller guarantees that there is no data race.
            unsafe { ptr::copy_nonoverlapping(src, dst, len) };
            Ok(())
        })
    }

    /// Maps the page and writes into it from the given memory region using byte-wise atomic memory
    /// operations.
    ///
    /// This method will perform bounds checks on the page offset. If `offset .. offset+len` goes
    /// outside of the page, then this call returns [`EINVAL`].
    ///
    /// This function is guaranteed to perform byte-wise atomic memory reads from `src`, but it may
    /// perform only normal (non-atomic) memory writes to the [`Page`] `self`. Accordingly, the
    /// safety requirements below ask for byte-wise atomic discipline on `src` and only for absence
    /// of concurrent reads or writes on the destination page.
    ///
    /// # Safety
    ///
    /// Callers must ensure that:
    ///
    /// - `src` is valid for atomic reads for `len` bytes for the duration of the call.
    /// - This call does not race with a read or write to the destination page that overlaps with
    ///   this write.
    pub unsafe fn write_bytewise_atomic(
        &self,
        src: *const u8,
        offset: usize,
        len: usize,
    ) -> Result {
        self.with_pointer_into_page(offset, len, move |dst| {
            // SAFETY:
            // - By function safety requirements `src` is valid for writes for `len` bytes.
            // - If `with_pointer_into_page` calls into this closure, then it has performed a
            //   bounds check and guarantees that `dst` is valid for `len` bytes.
            // - By function safety requirements there are no other writes to `dst` during this
            //   call.
            // - By function safety requirements all other access to `src` during this call are
            //   atomic.
            unsafe { kernel::sync::atomic::atomic_per_byte_memcpy(src, dst, len) };
            Ok(())
        })
    }

    /// Maps the page and zeroes the given slice.
    ///
    /// This method will perform bounds checks on the page offset. If `offset .. offset+len` goes
    /// outside of the page, then this call returns [`EINVAL`].
    ///
    /// # Safety
    ///
    /// Callers must ensure that this call does not race with a read or write to the same page that
    /// overlaps with this write.
    pub unsafe fn fill_zero_raw(&self, offset: usize, len: usize) -> Result {
        self.with_pointer_into_page(offset, len, move |dst| {
            // SAFETY: If `with_pointer_into_page` calls into this closure, then it has performed a
            // bounds check and guarantees that `dst` is valid for `len` bytes.
            //
            // There caller guarantees that there is no data race.
            unsafe { ptr::write_bytes(dst, 0u8, len) };
            Ok(())
        })
    }

    /// Copies data from userspace into this page.
    ///
    /// This method will perform bounds checks on the page offset. If `offset .. offset+len` goes
    /// outside of the page, then this call returns [`EINVAL`].
    ///
    /// Like the other `UserSliceReader` methods, data races are allowed on the userspace address.
    /// However, they are not allowed on the page you are copying into.
    ///
    /// # Safety
    ///
    /// Callers must ensure that this call does not race with a read or write to the same page that
    /// overlaps with this write.
    pub unsafe fn copy_from_user_slice_raw(
        &self,
        reader: &mut UserSliceReader,
        offset: usize,
        len: usize,
    ) -> Result {
        self.with_pointer_into_page(offset, len, move |dst| {
            // SAFETY: If `with_pointer_into_page` calls into this closure, then it has performed a
            // bounds check and guarantees that `dst` is valid for `len` bytes. Furthermore, we have
            // exclusive access to the slice since the caller guarantees that there are no races.
            reader.read_raw(unsafe { core::slice::from_raw_parts_mut(dst.cast(), len) })
        })
    }
}

// SAFETY: `struct page` is managed by the page reference count. Incrementing it via `get_page()`
// keeps the page alive at least until a matching `put_page()`, which frees the page when the
// count reaches zero. By the type invariant, all `Page` instances are backed by refcounted
// pages.
unsafe impl RefCounted for Page {
    #[inline]
    fn inc_ref(&self) {
        // SAFETY: By the type invariant, `self.as_ptr()` points to a valid `struct page` with a
        // non-zero reference count.
        unsafe { bindings::get_page(self.as_ptr()) };
    }

    #[inline]
    unsafe fn dec_ref(obj: NonNull<Self>) {
        // SAFETY: By the function safety requirements, the caller relinquishes a reference count
        // on the page. Since `Page` is transparent, we can cast the pointer directly.
        unsafe { bindings::put_page(obj.cast().as_ptr()) };
    }
}

// SAFETY: We do not implement `Ownable`, thus it is okay to obtain an `ARef<Page>` from a
// `&Page`.
unsafe impl AlwaysRefCounted for Page {}

/// A page whose data area follows standard Rust aliasing rules.
///
/// [`ExclusivePage`] has the same usage constraints as other Rust types. Thus, it cannot be mapped
/// to user space or shared with devices. This makes it safe to reference the contents of the page
/// while the page is mapped in kernel space.
///
/// Note: [`ExclusivePage`] does not provide access to the underlying [`Page`]. Handing out a
/// `&Page` would allow safe code to obtain an [`ARef<Page>`] to the page, which would violate the
/// invariants of `ExclusivePage`.
///
/// # Invariants
///
/// The data of this page is accessed only through references to [`ExclusivePage`]. While a shared
/// reference to a [`ExclusivePage`] exists, there are no writes to its data. While an exclusive
/// reference exists, there are no other reads or writes of its data.
#[repr(transparent)]
pub struct ExclusivePage(Page);

impl ExclusivePage {
    /// Allocates a new `ExclusivePage`.
    pub fn alloc_page(flags: Flags) -> Result<Owned<Self>, AllocError> {
        // SAFETY: Depending on the value of `gfp_flags`, this call may sleep. Other than that, it
        // is always safe to call this method.
        let page = unsafe { bindings::alloc_pages(flags.as_raw(), 0) };
        let page = NonNull::new(page).ok_or(AllocError)?;

        // INVARIANT: The page was just allocated, so its data is only accessible through the
        // returned `Owned<ExclusivePage>`.
        // SAFETY:
        //  - We just successfully allocated a page, so we hold the only reference to it, and we can
        //    transfer that exclusive ownership to the new `Owned<ExclusivePage>`. Since
        //    `ExclusivePage`
        //    is transparent over `Page`, we can cast the pointer directly.
        //  - The page is never moved out of its allocation, so we can treat it as pinned.
        Ok(unsafe { Owned::from_raw(page.cast()) })
    }

    /// Reads `dst.len()` bytes from the page at byte offset `offset` into `dst`.
    ///
    /// Returns [`EINVAL`] if `offset` plus `dst.len()` extends past the end of the page.
    pub fn read(&self, dst: &mut [u8], offset: usize) -> Result {
        // SAFETY: `dst` is valid for writing `dst.len()` bytes. By the type invariant, there are
        // no writes to the page data while `&self` exists, so this read does not race.
        unsafe { self.0.read_raw(dst.as_mut_ptr(), offset, dst.len()) }
    }

    /// Writes `src.len()` bytes from `src` to the page at byte offset `offset`.
    ///
    /// Returns [`EINVAL`] if `offset` plus `src.len()` extends past the end of the page.
    pub fn write(self: Pin<&mut Self>, src: &[u8], offset: usize) -> Result {
        // SAFETY: `src` is valid for reading `src.len()` bytes. By the type invariant and the
        // exclusivity of this reference, there is no concurrent access to the page data, so this
        // write does not race.
        unsafe { self.0.write_raw(src.as_ptr(), offset, src.len()) }
    }

    /// Maps the page and reads from it into the given buffer, with byte-wise atomic writes to
    /// the buffer.
    ///
    /// This method will perform bounds checks on the page offset. If `offset .. offset+len` goes
    /// outside of the page, then this call returns [`EINVAL`].
    ///
    /// # Safety
    ///
    /// Callers must ensure that `dst` is valid for atomic writes for `len` bytes for the
    /// duration of the call.
    pub unsafe fn read_bytewise_atomic(&self, dst: *mut u8, offset: usize, len: usize) -> Result {
        // SAFETY:
        // - By the function safety requirements, `dst` is valid for atomic writes for `len`
        //   bytes.
        // - By the type invariant, there are no writes to the page data while `&self` exists, so
        //   this read does not race with a write to the source page.
        unsafe { self.0.read_bytewise_atomic(dst, offset, len) }
    }

    /// Maps the page and writes into it from the given buffer, with byte-wise atomic reads from
    /// the buffer.
    ///
    /// This method will perform bounds checks on the page offset. If `offset .. offset+len` goes
    /// outside of the page, then this call returns [`EINVAL`].
    ///
    /// # Safety
    ///
    /// Callers must ensure that `src` is valid for atomic reads for `len` bytes for the duration
    /// of the call.
    pub unsafe fn write_bytewise_atomic(
        self: Pin<&mut Self>,
        src: *const u8,
        offset: usize,
        len: usize,
    ) -> Result {
        // SAFETY:
        // - By the function safety requirements, `src` is valid for atomic reads for `len`
        //   bytes.
        // - By the type invariant and the exclusivity of this reference, there is no concurrent
        //   access to the page data, so this write does not race.
        unsafe { self.0.write_bytewise_atomic(src, offset, len) }
    }

    /// Copies `len` bytes from this page to `dst` at the specified byte offset.
    ///
    /// Copying starts within both pages at the same offset.
    ///
    /// # Examples
    ///
    /// ```
    /// use kernel::error::code::EINVAL;
    /// use kernel::page::{ExclusivePage, PAGE_SIZE};
    ///
    /// let mut src_page = ExclusivePage::alloc_page(GFP_KERNEL)?;
    /// let mut dst_page = ExclusivePage::alloc_page(GFP_KERNEL)?;
    ///
    /// let data = [0xdeu8, 0xad, 0xbe, 0xef];
    /// src_page.as_pin_mut().write(&data, 0)?;
    ///
    /// assert!(src_page.copy_to_page(dst_page.as_pin_mut(), 0, data.len()).is_ok());
    ///
    /// let mut buf = [0u8; 4];
    /// dst_page.read(&mut buf, 0)?;
    /// assert_eq!(buf, data);
    ///
    /// // A copy that would extend past the end of the page fails with `EINVAL`.
    /// assert_eq!(
    ///     src_page.copy_to_page(dst_page.as_pin_mut(), 0, PAGE_SIZE + 1),
    ///     Err(EINVAL),
    /// );
    /// # Ok::<(), kernel::error::Error>(())
    /// ```
    pub fn copy_to_page(&self, dst: Pin<&mut Self>, offset: usize, len: usize) -> Result {
        self.0.with_pointer_into_page(offset, len, |src| {
            // SAFETY:
            // - If `with_pointer_into_page` calls into this closure, then it has performed a
            //   bounds check and guarantees that `src` is valid for `len` bytes.
            // - By the type invariant and the existence of a shared reference to `self`, there
            //   are no writes to `src` during this call.
            // - By the type invariant and the exclusivity of `dst`, there are no other reads or
            //   writes of `dst`'s data during this call.
            unsafe { dst.0.write_raw(src, offset, len) }
        })
    }
}

impl Ownable for ExclusivePage {
    #[inline]
    unsafe fn release(this: NonNull<Self>) {
        // SAFETY: By the function safety requirements, we have exclusive ownership of the page, and
        // by the type invariant no other references to it exist, so we relinquish the last
        // reference count and the page is freed. Since `ExclusivePage` is transparent over `Page`,
        // we can cast the pointer directly.
        unsafe { bindings::put_page(this.cast().as_ptr()) };
    }
}
