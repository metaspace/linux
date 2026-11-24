// SPDX-License-Identifier: GPL-2.0

//! XArray abstraction.
//!
//! C header: [`include/linux/xarray.h`](srctree/include/linux/xarray.h)

use core::{
    convert::Infallible,
    iter,
    marker::PhantomData,
    ops::{Deref, DerefMut},
    pin::Pin,
    ptr::{null_mut, NonNull},
};
pub use entry::{
    Entry,
    OccupiedEntry,
    VacantEntry, //
};
use kernel::{
    alloc,
    bindings,
    build_assert::build_assert, //
    error::{
        code::*,
        to_result,
        Error,
        Result, //
    },
    ffi::c_void,
    fmt,
    mm::sheaf::{
        KMemCache,
        SBox,
        StaticSheaf, //
    },
    str::{
        CStr,
        CStrExt, //
    },
    sync::LockClassKey,
    types::{
        ForeignOwnable,
        NotThreadSafe,
        Opaque, //
    },
};
use pin_init::{
    init,
    pin_data,
    pin_init,
    pinned_drop,
    Init,
    PinInit, //
};

/// Sheaf of preallocated [`XArray`] nodes.
pub type XArraySheaf<'a> = StaticSheaf<'a, XArrayNode>;

/// Returns a reference to the global XArray node cache.
///
/// This provides access to the kernel's `radix_tree_node_cachep`, which is the
/// slab cache used for allocating internal XArray nodes. This cache can be used
/// to create sheaves for preallocating XArray nodes.
pub fn xarray_kmem_cache() -> &'static KMemCache<XArrayNode> {
    // SAFETY: `radix_tree_node_cachep` is a valid, statically initialized
    // kmem_cache that remains valid for the lifetime of the kernel. The cache
    // is configured for `xa_node` objects which match our `XArrayNode` type.
    unsafe { KMemCache::from_raw(bindings::radix_tree_node_cachep) }
}

/// An preallocated XArray node.
///
/// This represents a single preallocated internal node for an XArray.
///
/// This type is `#[repr(transparent)]` as it is cast to and from pointers to
/// the inner [`bindings::xa_node`].
#[repr(transparent)]
pub struct XArrayNode {
    node: Opaque<bindings::xa_node>,
}

// SAFETY: A preallocated `xa_node` is opaque storage for the C XArray
// implementation, which moves nodes between CPUs freely. It is not tied to
// the thread that allocated it.
unsafe impl Send for XArrayNode {}

impl kernel::mm::sheaf::KMemCacheInit<XArrayNode> for XArrayNode {
    fn init() -> impl Init<Self, Infallible> {
        init!(Self {
            // SAFETY:
            // - This initialization cannot fail and will never return `Err`.
            // - The xa_node does not move during initialization.
            node <- unsafe {
                pin_init::init_from_closure(
                    |place: *mut Opaque<bindings::xa_node>| -> Result<(), Infallible> {
                        bindings::radix_tree_node_ctor(place.cast::<c_void>());
                        Ok(())
                    },
                )
            }
        })
    }
}

/// Creates a [`XArray`] initialiser with the given name and a newly-created lock class.
///
/// It uses the name if one is given, otherwise it generates one based on the file name and line
/// number.
#[macro_export]
macro_rules! new_xarray {
    ($kind:expr $(, $name:literal)? $(,)?) => {
        $crate::xarray::XArray::new(
            $kind, $crate::optional_name!($($name)?), $crate::static_lock_class!())
    };
}
pub use new_xarray;

/// An array which efficiently maps sparse integer indices to owned objects.
///
/// This is similar to a [`crate::alloc::kvec::Vec<Option<T>>`], but more efficient when there are
/// holes in the index space, and can be efficiently grown.
///
/// # Invariants
///
/// `self.xa` is always an initialized and valid [`bindings::xarray`] whose entries are either
/// `XA_ZERO_ENTRY` or came from `T::into_foreign`.
///
/// # Examples
///
/// ```rust
/// use kernel::alloc::KBox;
/// use kernel::xarray::{new_xarray, AllocKind, XArray};
///
/// let xa: Pin<KBox<XArray<KBox<u32>>>> =
///     KBox::pin_init(new_xarray!(AllocKind::Alloc1), GFP_KERNEL)?;
///
/// let dead = KBox::new(0xdead, GFP_KERNEL)?;
/// let beef = KBox::new(0xbeef, GFP_KERNEL)?;
///
/// let mut guard = xa.lock();
///
/// assert_eq!(guard.get(0), None);
///
/// assert_eq!(guard.store(0, dead, GFP_KERNEL)?.as_deref(), None);
/// assert_eq!(guard.get(0).copied(), Some(0xdead));
///
/// *guard.get_mut(0).unwrap() = 0xffff;
/// assert_eq!(guard.get(0).copied(), Some(0xffff));
///
/// assert_eq!(
///     guard.store(0, beef, GFP_KERNEL)?.as_deref().copied(),
///     Some(0xffff)
/// );
/// assert_eq!(guard.get(0).copied(), Some(0xbeef));
///
/// guard.remove(0);
/// assert_eq!(guard.get(0), None);
///
/// # Ok::<(), Error>(())
/// ```
#[pin_data(PinnedDrop)]
pub struct XArray<T: ForeignOwnable> {
    #[pin]
    xa: Opaque<bindings::xarray>,
    _p: PhantomData<T>,
}

#[pinned_drop]
impl<T: ForeignOwnable> PinnedDrop for XArray<T> {
    fn drop(self: Pin<&mut Self>) {
        self.iter().for_each(|ptr| {
            let ptr = ptr.as_ptr();
            // SAFETY: `ptr` came from `T::into_foreign`.
            //
            // INVARIANT: we own the only reference to the array which is being dropped so the
            // broken invariant is not observable on function exit.
            drop(unsafe { T::from_foreign(ptr) })
        });

        // SAFETY: `self.xa` is always valid by the type invariant.
        unsafe { bindings::xa_destroy(self.xa.get()) };
    }
}

/// Flags passed to [`XArray::new`] to configure the array's allocation tracking behavior.
pub enum AllocKind {
    /// Consider the first element to be at index 0.
    Alloc,
    /// Consider the first element to be at index 1.
    Alloc1,
}

impl<T: ForeignOwnable> XArray<T> {
    /// Creates a new initializer for this type.
    pub fn new(
        kind: AllocKind,
        name: &'static CStr,
        key: Pin<&'static LockClassKey>,
    ) -> impl PinInit<Self> {
        let flags = match kind {
            AllocKind::Alloc => bindings::XA_FLAGS_ALLOC,
            AllocKind::Alloc1 => bindings::XA_FLAGS_ALLOC1,
        };
        pin_init!(Self {
            // SAFETY: `xa` is valid while the closure is called.
            //
            // INVARIANT: `xa` is initialized here to an empty, valid [`bindings::xarray`].
            xa <- Opaque::ffi_init(|xa| unsafe {
                bindings::xa_init_flags_with_key(xa, flags, name.as_char_ptr(), key.as_ptr())
            }),
            _p: PhantomData,
        })
    }

    fn iter(&self) -> impl Iterator<Item = NonNull<c_void>> + '_ {
        let mut index = 0;

        // SAFETY: `self.xa` is always valid by the type invariant.
        Iterator::chain(
            iter::once(unsafe {
                bindings::xa_find(self.xa.get(), &mut index, usize::MAX, bindings::XA_PRESENT)
            }),
            iter::from_fn(move || {
                // SAFETY: `self.xa` is always valid by the type invariant.
                Some(unsafe {
                    bindings::xa_find_after(
                        self.xa.get(),
                        &mut index,
                        usize::MAX,
                        bindings::XA_PRESENT,
                    )
                })
            }),
        )
        .map_while(|ptr| NonNull::new(ptr.cast()))
    }

    /// Attempts to lock the [`XArray`] for exclusive access.
    pub fn try_lock(&self) -> Option<Guard<'_, T>> {
        // SAFETY: `self.xa` is always valid by the type invariant.
        if (unsafe { bindings::xa_trylock(self.xa.get()) } != 0) {
            Some(Guard {
                xa: MutGuard { xa: self },
                _not_send: NotThreadSafe,
            })
        } else {
            None
        }
    }

    /// Locks the [`XArray`] for exclusive access.
    pub fn lock(&self) -> Guard<'_, T> {
        // SAFETY: `self.xa` is always valid by the type invariant.
        unsafe { bindings::xa_lock(self.xa.get()) };
        Guard {
            xa: MutGuard { xa: self },
            _not_send: NotThreadSafe,
        }
    }

    /// TODO
    pub fn access(self: Pin<&mut Self>) -> MutGuard<'_, T> {
        let s = unsafe { self.get_unchecked_mut() };
        MutGuard { xa: s }
    }
}

/// A lock guard.
///
/// The lock is unlocked when the guard goes out of scope.
///
/// # Temporary lock drops
///
/// Unlike a typical Rust lock guard, holding a `Guard` does not guarantee
/// continuous mutual exclusion for its entire lifetime: [`store`] may drop and
/// reacquire the lock to allocate memory when called with blocking allocation
/// flags. Other threads may lock and modify the array in that window, so a
/// sequence of operations on the guard that spans such a call is not atomic.
///
/// To modify the array without dropping the lock, use the entry API with
/// preallocated memory, see [`entry`] and [`insert_entry`].
///
/// [`store`]: Guard::store
/// [`entry`]: Guard::entry
/// [`insert_entry`]: Guard::insert_entry
#[must_use = "the lock unlocks immediately when the guard is unused"]
pub struct Guard<'a, T: ForeignOwnable> {
    xa: MutGuard<'a, T>,
    _not_send: NotThreadSafe,
}

impl<'a, T: ForeignOwnable> Deref for Guard<'a, T> {
    type Target = MutGuard<'a, T>;

    fn deref(&self) -> &Self::Target {
        &self.xa
    }
}

impl<'a, T: ForeignOwnable> DerefMut for Guard<'a, T> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.xa
    }
}

impl<T: ForeignOwnable> Drop for Guard<'_, T> {
    fn drop(&mut self) {
        // SAFETY:
        // - `self.xa.xa` is always valid by the type invariant.
        // - The caller holds the lock, so it is safe to unlock it.
        unsafe { bindings::xa_unlock(self.xa.xa.xa.get()) };
    }
}

/// The error returned by [`store`](Guard::store).
///
/// Contains the underlying error and the value that was not stored.
pub struct StoreError<T> {
    /// The error that occurred.
    pub error: Error,
    /// The value that was not stored.
    pub value: T,
}

impl<T> fmt::Debug for StoreError<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StoreError")
            .field("error", &self.error)
            .finish()
    }
}

impl<T> From<StoreError<T>> for Error {
    #[inline]
    fn from(value: StoreError<T>) -> Self {
        value.error
    }
}

/// TODO
pub struct MutGuard<'a, T: ForeignOwnable> {
    xa: &'a XArray<T>,
}

impl<'a, T: ForeignOwnable> MutGuard<'a, T> {
    #[inline]
    fn load(&self, index: usize) -> Option<NonNull<c_void>> {
        XArrayState::new(self, index).load()
    }

    /// Provides a reference to the element at the given index.
    ///
    /// # Examples
    ///
    /// ```
    /// # use kernel::{prelude::*, xarray::{new_xarray, AllocKind, XArray}};
    /// let xa: Pin<KBox<XArray<KBox<u32>>>> =
    ///     KBox::pin_init(new_xarray!(AllocKind::Alloc1), GFP_KERNEL)?;
    /// let mut guard = xa.lock();
    ///
    /// // Expanding an empty `Alloc1` array stores an internal zero entry at
    /// // index 0. It must not be visible through the API.
    /// guard.store(5, KBox::new(0xcafeu32, GFP_ATOMIC)?, GFP_ATOMIC)?;
    /// assert_eq!(guard.get(0), None);
    /// assert_eq!(guard.find_next(0).map(|(i, v)| (i, *v)), Some((5, 0xcafe)));
    ///
    /// # Ok::<(), kernel::error::Error>(())
    /// ```
    #[inline]
    pub fn get(&self, index: usize) -> Option<T::Borrowed<'_>> {
        let ptr = self.load(index)?;
        // SAFETY: `ptr` came from `T::into_foreign`.
        Some(unsafe { T::borrow(ptr.as_ptr()) })
    }

    /// Provides a mutable reference to the element at the given index.
    #[inline]
    pub fn get_mut(&mut self, index: usize) -> Option<T::BorrowedMut<'_>> {
        let ptr = self.load(index)?;
        // SAFETY: `ptr` came from `T::into_foreign`.
        Some(unsafe { T::borrow_mut(ptr.as_ptr()) })
    }

    /// Gets an entry for the specified index, which can be vacant or occupied.
    ///
    /// # Examples
    ///
    /// ```
    /// # use kernel::{prelude::*, xarray::{new_xarray, AllocKind, XArray, Entry}};
    /// let mut xa: Pin<KBox<XArray<KBox<u32>>>> =
    ///     KBox::pin_init(new_xarray!(AllocKind::Alloc), GFP_KERNEL)?;
    /// let mut guard = xa.lock();
    ///
    /// assert!(guard.get(42).is_none());
    ///
    /// match guard.entry(42) {
    ///     Entry::Vacant(entry) => {
    ///         entry.insert(KBox::new(0x1337u32, GFP_ATOMIC)?, None)?;
    ///     }
    ///     Entry::Occupied(_) => unreachable!("We did not insert an entry yet"),
    /// }
    ///
    /// assert_eq!(guard.get(42), Some(&0x1337));
    ///
    /// # Ok::<(), kernel::error::Error>(())
    /// ```
    pub fn entry<'b>(&'b mut self, index: usize) -> Entry<'a, 'b, T> {
        match self.load(index) {
            None => Entry::Vacant(VacantEntry::new(self, index)),
            Some(ptr) => Entry::Occupied(OccupiedEntry::new(self, index, ptr)),
        }
    }

    fn load_next(&self, index: usize) -> Option<(usize, NonNull<c_void>)> {
        XArrayState::new(self, index).load_next(usize::MAX)
    }

    /// Finds the next element starting from the given index.
    ///
    /// # Examples
    ///
    /// ```
    /// # use kernel::{prelude::*, xarray::{new_xarray, AllocKind, XArray}};
    /// let mut xa: Pin<KBox<XArray<KBox<u32>>>> =
    ///     KBox::pin_init(new_xarray!(AllocKind::Alloc), GFP_KERNEL)?;
    /// let mut guard = xa.lock();
    ///
    /// guard.store(10, KBox::new(10u32, GFP_ATOMIC)?, GFP_ATOMIC)?;
    /// guard.store(20, KBox::new(20u32, GFP_ATOMIC)?, GFP_ATOMIC)?;
    ///
    /// if let Some((found_index, value)) = guard.find_next(11) {
    ///     assert_eq!(found_index, 20);
    ///     assert_eq!(*value, 20);
    /// }
    ///
    /// if let Some((found_index, value)) = guard.find_next(5) {
    ///     assert_eq!(found_index, 10);
    ///     assert_eq!(*value, 10);
    /// }
    ///
    /// # Ok::<(), kernel::error::Error>(())
    /// ```
    pub fn find_next(&self, index: usize) -> Option<(usize, T::Borrowed<'_>)> {
        self.load_next(index)
            // SAFETY: `ptr` came from `T::into_foreign`.
            .map(|(index, ptr)| (index, unsafe { T::borrow(ptr.as_ptr()) }))
    }

    /// Finds the next element starting from the given index, returning a mutable reference.
    ///
    /// # Examples
    ///
    /// ```
    /// # use kernel::{prelude::*, xarray::{new_xarray, AllocKind, XArray}};
    /// let mut xa: Pin<KBox<XArray<KBox<u32>>>> =
    ///     KBox::pin_init(new_xarray!(AllocKind::Alloc), GFP_KERNEL)?;
    /// let mut guard = xa.lock();
    ///
    /// guard.store(10, KBox::new(10u32, GFP_ATOMIC)?, GFP_ATOMIC)?;
    /// guard.store(20, KBox::new(20u32, GFP_ATOMIC)?, GFP_ATOMIC)?;
    ///
    /// if let Some((found_index, mut_value)) = guard.find_next_mut(5) {
    ///     assert_eq!(found_index, 10);
    ///     *mut_value = 0x99;
    /// }
    ///
    /// assert_eq!(guard.get(10).copied(), Some(0x99));
    ///
    /// # Ok::<(), kernel::error::Error>(())
    /// ```
    pub fn find_next_mut(&mut self, index: usize) -> Option<(usize, T::BorrowedMut<'_>)> {
        self.load_next(index)
            // SAFETY: `ptr` came from `T::into_foreign`.
            .map(move |(index, ptr)| (index, unsafe { T::borrow_mut(ptr.as_ptr()) }))
    }

    /// Finds the next occupied entry starting from the given index.
    ///
    /// # Examples
    ///
    /// ```
    /// # use kernel::{prelude::*, xarray::{new_xarray, AllocKind, XArray}};
    /// let mut xa: Pin<KBox<XArray<KBox<u32>>>> =
    ///     KBox::pin_init(new_xarray!(AllocKind::Alloc), GFP_KERNEL)?;
    /// let mut guard = xa.lock();
    ///
    /// guard.store(10, KBox::new(10u32, GFP_ATOMIC)?, GFP_ATOMIC)?;
    /// guard.store(20, KBox::new(20u32, GFP_ATOMIC)?, GFP_ATOMIC)?;
    ///
    /// if let Some(entry) = guard.find_next_entry(5) {
    ///     assert_eq!(entry.index(), 10);
    ///     let value = entry.remove();
    ///     assert_eq!(*value, 10);
    /// }
    ///
    /// assert_eq!(guard.get(10), None);
    ///
    /// # Ok::<(), kernel::error::Error>(())
    /// ```
    pub fn find_next_entry<'b>(&'b mut self, index: usize) -> Option<OccupiedEntry<'a, 'b, T>> {
        let mut state = XArrayState::new(self, index);
        let (_, ptr) = state.load_next(usize::MAX)?;
        Some(OccupiedEntry { state, ptr })
    }

    /// Finds the next occupied entry starting at the given index, wrapping around.
    ///
    /// Searches for an entry starting at `index` up to the maximum index. If no entry
    /// is found, wraps around and searches from index 0 up to `index`.
    ///
    /// # Examples
    ///
    /// ```
    /// # use kernel::{prelude::*, xarray::{new_xarray, AllocKind, XArray}};
    /// let mut xa: Pin<KBox<XArray<KBox<u32>>>> =
    ///     KBox::pin_init(new_xarray!(AllocKind::Alloc), GFP_KERNEL)?;
    /// let mut guard = xa.lock();
    ///
    /// guard.store(100, KBox::new(42u32, GFP_ATOMIC)?, GFP_ATOMIC)?;
    /// let entry = guard.find_next_entry_circular(101);
    /// assert_eq!(entry.map(|e| e.index()), Some(100));
    ///
    /// # Ok::<(), kernel::error::Error>(())
    /// ```
    pub fn find_next_entry_circular<'b>(
        &'b mut self,
        index: usize,
    ) -> Option<OccupiedEntry<'a, 'b, T>> {
        let mut state = XArrayState::new(self, index);

        let (_, ptr) = state.load_next(usize::MAX).or_else(|| {
            state.restart_at(0);
            state.load_next(index)
        })?;

        Some(OccupiedEntry { state, ptr })
    }

    /// Removes and returns the element at the given index.
    pub fn remove(&mut self, index: usize) -> Option<T> {
        // SAFETY:
        // - `self.xa.xa` is always valid by the type invariant.
        // - The caller holds the lock.
        let ptr = unsafe { bindings::__xa_erase(self.xa.xa.get(), index) }.cast();
        // SAFETY:
        // - `ptr` is either NULL or came from `T::into_foreign`.
        // - `&mut self` guarantees that the lifetimes of [`T::Borrowed`] and [`T::BorrowedMut`]
        // borrowed from `self` have ended.
        unsafe { T::try_from_foreign(ptr) }
    }

    /// Stores an element at the given index.
    ///
    /// If `gfp` contains blocking allocation flags, this method may drop the
    /// lock to allocate memory and reacquire it afterwards. Other threads may
    /// lock and modify the array in that window, so callers must not rely on
    /// this method being atomic with respect to other operations on the
    /// guard. To store without dropping the lock, use [`Guard::insert_entry`]
    /// with preallocated memory.
    ///
    /// On success, returns the element which was previously at the given index.
    ///
    /// On failure, returns the element which was attempted to be stored.
    pub fn store(
        &mut self,
        index: usize,
        value: T,
        gfp: alloc::Flags,
    ) -> Result<Option<T>, StoreError<T>> {
        build_assert!(
            T::FOREIGN_ALIGN >= 4,
            "pointers stored in XArray must be 4-byte aligned"
        );
        let new = value.into_foreign();

        let old = {
            let new = new.cast();
            // SAFETY:
            // - `self.xa.xa` is always valid by the type invariant.
            // - The caller holds the lock.
            //
            // INVARIANT: `new` came from `T::into_foreign`.
            unsafe { bindings::__xa_store(self.xa.xa.get(), index, new, gfp.as_raw()) }
        };

        // SAFETY: `__xa_store` returns the old entry at this index on success or `xa_err` if an
        // error happened.
        let errno = unsafe { bindings::xa_err(old) };
        if errno != 0 {
            // SAFETY: `new` came from `T::into_foreign` and `__xa_store` does not take
            // ownership of the value on error.
            let value = unsafe { T::from_foreign(new) };
            Err(StoreError {
                value,
                error: Error::from_errno(errno),
            })
        } else {
            let old = old.cast();
            // SAFETY: `ptr` is either NULL or came from `T::into_foreign`.
            //
            // NB: `XA_ZERO_ENTRY` is never returned by functions belonging to the Normal XArray
            // API; such entries present as `NULL`.
            Ok(unsafe { T::try_from_foreign(old) })
        }
    }

    /// Inserts a value and returns an occupied entry for further operations.
    ///
    /// If a value is already present, the operation fails.
    ///
    /// This method will not drop the XArray lock. If memory allocation is
    /// required for the operation to succeed, the user should supply memory
    /// through the `preload` argument.
    ///
    /// # Examples
    ///
    /// ```
    /// # use kernel::{prelude::*, xarray::{new_xarray, AllocKind, XArray}};
    /// let mut xa: Pin<KBox<XArray<KBox<u32>>>> =
    ///     KBox::pin_init(new_xarray!(AllocKind::Alloc), GFP_KERNEL)?;
    /// let mut guard = xa.lock();
    ///
    /// assert_eq!(guard.get(42), None);
    ///
    /// let value = KBox::new(0x1337u32, GFP_ATOMIC)?;
    /// let entry = guard.insert_entry(42, value, None)?;
    /// let borrowed = entry.into_mut();
    /// assert_eq!(borrowed, &0x1337);
    ///
    /// # Ok::<(), kernel::error::Error>(())
    /// ```
    pub fn insert_entry<'b>(
        &'b mut self,
        index: usize,
        value: T,
        preload: Option<&mut XArraySheaf<'_>>,
    ) -> Result<OccupiedEntry<'a, 'b, T>, StoreError<T>> {
        match self.entry(index) {
            Entry::Vacant(entry) => entry.insert_entry(value, preload),
            Entry::Occupied(_) => Err(StoreError {
                error: EBUSY,
                value,
            }),
        }
    }
}

/// Internal state for XArray iteration and entry operations.
///
/// `R` is the borrow held on the guard: either `&Guard` for read-only callers
/// or `&mut Guard` for entry-style APIs that need to surrender the borrow back
/// via [`XArrayState::into_guard`].
///
/// # Invariants
///
/// - `state` is always a valid `bindings::xa_state`.
/// - `state.xa` aliases the xarray reachable through `guard`.
pub(crate) struct XArrayState<R> {
    guard: R,
    state: bindings::xa_state,
}

impl<R> Drop for XArrayState<R> {
    fn drop(&mut self) {
        free_xa_alloc(&mut self.state);
    }
}

fn free_xa_alloc(state: &mut bindings::xa_state) {
    if !state.xa_alloc.is_null() {
        // SAFETY:
        // - `xa_alloc` is only set via `SBox::into_ptr()` in `insert()` where
        //   the node comes from an `XArraySheaf` backed by `radix_tree_node_cachep`.
        // - `xa_alloc` points to a valid, initialized `XArrayNode`.
        // - The caller has exclusive ownership of `xa_alloc`, and no other
        //   `SBox` or reference exists for this value.
        drop(unsafe {
            SBox::<XArrayNode>::static_from_ptr(
                bindings::radix_tree_node_cachep,
                state.xa_alloc.cast(),
            )
        });
        state.xa_alloc = null_mut();
    }
}

impl<'a, R, T> XArrayState<R>
where
    T: ForeignOwnable + 'a,
    R: core::ops::Deref<Target = MutGuard<'a, T>>,
{
    #[inline]
    fn new(guard: R, index: usize) -> Self {
        let xa_ptr = guard.xa.xa.get();
        // INVARIANT: `state` is initialized to a valid `xa_state` whose `xa` field aliases the
        // xarray reachable through `guard`.
        Self {
            guard,
            state: bindings::xa_state {
                xa: xa_ptr,
                xa_index: index,
                xa_shift: 0,
                xa_sibs: 0,
                xa_offset: 0,
                xa_pad: 0,
                xa_node: bindings::XAS_RESTART as *mut bindings::xa_node,
                xa_alloc: null_mut(),
                xa_update: None,
                xa_lru: null_mut(),
            },
        }
    }

    fn load(&mut self) -> Option<NonNull<c_void>> {
        // SAFETY: `self.state` is a valid `xa_state` by the type invariant. By the same
        // invariant, `self.state.xa` aliases the xarray reachable through `self.guard`, whose
        // lock we hold.
        let ptr = unsafe { bindings::xas_load(&raw mut self.state) };

        // Unlike the normal API, `xas_load` does not filter out internal entries. Arrays
        // created with [`AllocKind::Alloc1`] store `XA_ZERO_ENTRY` at index 0 when they are
        // expanded from empty, so convert zero entries to `NULL` like `xa_load` does. Retry
        // entries cannot be observed here because they require concurrent modification of the
        // array, and we hold the lock.
        //
        // SAFETY: `xa_zero_to_null` only inspects the value of `ptr`.
        NonNull::new(unsafe { bindings::xa_zero_to_null(ptr) }.cast())
    }

    fn load_next(&mut self, max: usize) -> Option<(usize, NonNull<c_void>)> {
        loop {
            // SAFETY: `self.state` is a valid `xa_state` by the type invariant. By the same
            // invariant, `self.state.xa` aliases the xarray reachable through `self.guard`,
            // whose lock we hold.
            let ptr = unsafe { bindings::xas_find(&raw mut self.state, max) };
            if ptr.is_null() {
                break None;
            }

            // Unlike the normal API, `xas_find` does not filter out internal entries. Arrays
            // created with [`AllocKind::Alloc1`] store `XA_ZERO_ENTRY` at index 0 when they
            // are expanded from empty. Skip zero entries and continue the search, like the
            // `xas_retry` loop in `xa_find` does. Retry entries cannot be observed here
            // because they require concurrent modification of the array, and we hold the
            // lock.
            //
            // SAFETY: `xa_zero_to_null` only inspects the value of `ptr`.
            if let Some(ptr) = NonNull::new(unsafe { bindings::xa_zero_to_null(ptr) }) {
                break Some((self.state.xa_index, ptr));
            }
        }
    }

    fn status(&self) -> Result {
        // SAFETY: `self.state` is a valid `xa_state` by the type invariant.
        to_result(unsafe { bindings::xas_error(&self.state) })
    }

    /// Resets the state so the next operation walks the tree from the root,
    /// starting at `index`.
    fn restart_at(&mut self, index: usize) {
        self.state.xa_index = index;
        self.state.xa_node = bindings::XAS_RESTART as *mut bindings::xa_node;
    }
}

// Operations that modify the array require exclusive access to the guard, so
// they are only implemented for `XArrayState<&mut Guard>`.
impl<'a, 'b, T: ForeignOwnable> XArrayState<&'b mut MutGuard<'a, T>> {
    /// Stores `new` at the index of this state, returning the previous entry.
    ///
    /// The slot at the index of this state must be occupied. Storing to an
    /// occupied slot is a simple pointer swap that cannot fail, by design of
    /// the xarray data structure.
    fn replace(&mut self, new: *mut c_void) -> *mut c_void {
        // SAFETY: `self.state` is a valid `xa_state` by the type invariant. By the same
        // invariant, `self.state.xa` aliases the xarray reachable through `self.guard`, whose
        // lock we hold.
        let old = unsafe {
            bindings::xas_result(
                &raw mut self.state,
                bindings::xa_zero_to_null(bindings::xas_store(&raw mut self.state, new)),
            )
        };

        // SAFETY: `old` is a valid return value from `xas_result`.
        let errno = unsafe { bindings::xa_err(old) };

        // NOTE: Storing to an occupied slot never fails. This is by design of
        // the xarray data structure. If a slot is occupied, a store is a
        // simple pointer swap.
        debug_assert!(errno == 0);

        old
    }

    fn insert(
        &mut self,
        value: T,
        mut preload: Option<&mut XArraySheaf<'_>>,
    ) -> Result<*mut c_void, StoreError<T>> {
        let new = T::into_foreign(value).cast();

        loop {
            // SAFETY: `self.state` is a valid `xa_state` by the type invariant. By the same
            // invariant, `self.state.xa` aliases the xarray reachable through `self.guard`,
            // whose lock we hold. `new` came from `T::into_foreign`.
            unsafe { bindings::xas_store(&mut self.state, new) };

            // All arrays created by this abstraction have `XA_FLAGS_TRACK_FREE` set, so the
            // free mark must be cleared for a newly occupied index, as `__xa_store` does.
            // This is a no-op if the store above failed.
            //
            // SAFETY: `self.state` is a valid `xa_state` by the type invariant, and we hold
            // the lock on the xarray it refers to.
            unsafe { bindings::xas_clear_mark(&self.state, bindings::XA_FREE_MARK) };

            match self.status() {
                Ok(()) => break Ok(new),
                Err(ENOMEM) => {
                    debug_assert!(self.state.xa_alloc.is_null());
                    let node = match preload.as_mut().map(|sheaf| sheaf.alloc().ok_or(ENOMEM)) {
                        None => break Err(ENOMEM),
                        Some(Err(e)) => break Err(e),
                        Some(Ok(node)) => node,
                    };

                    self.state.xa_alloc = node.into_ptr().cast();

                    // On allocation failure, `xas_store` leaves `XA_ERROR(-ENOMEM)` in
                    // `self.state.xa_node`, which makes further operations on the state fail
                    // immediately without consuming `xa_alloc`. Reset the state so the retry
                    // walks the tree again, as `xas_nomem` does.
                    self.restart_at(self.state.xa_index);
                    continue;
                }
                Err(e) => break Err(e),
            }
        }
        .map_err(|error| {
            // SAFETY: `new` came from `T::into_foreign` and `xas_store` does not take
            // ownership of the value on error.
            let value = unsafe { T::from_foreign(new) };
            StoreError { value, error }
        })
    }

    /// Consumes `self`, releases any preallocated node held in `xa_alloc`, and
    /// returns the inner `&mut Guard`.
    #[inline]
    pub(crate) fn into_guard(self) -> &'b mut MutGuard<'a, T> {
        // Suppress the `Drop` impl so we can move `guard` out by hand.
        let mut this = core::mem::ManuallyDrop::new(self);
        free_xa_alloc(&mut this.state);
        // SAFETY: `ManuallyDrop` prevents `Drop::drop` from running, so this is the only place
        // that consumes `guard`. `state` has no other resources after `free_xa_alloc`.
        unsafe { core::ptr::read(&this.guard) }
    }
}

mod entry;

// SAFETY: `XArray<T>` has no shared mutable state so it is `Send` iff `T` is `Send`.
unsafe impl<T: ForeignOwnable + Send> Send for XArray<T> {}

// SAFETY: `XArray<T>` serialises the interior mutability it provides so it is `Sync` iff `T` is
// `Send`.
unsafe impl<T: ForeignOwnable + Send> Sync for XArray<T> {}
