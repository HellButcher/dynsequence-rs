#![no_std]
#![doc = include_str!("../README.md")]
#![cfg_attr(feature = "unstable", feature(set_ptr_value, unsize))]

extern crate alloc;

use alloc::alloc::{Allocator, Global, Layout, handle_alloc_error};
use alloc::vec::Vec;
use core::{
    iter::FusedIterator,
    mem,
    ops::{Deref, DerefMut, Index, IndexMut},
    ptr::{self, NonNull},
};

#[cfg(feature = "unstable")]
use core::marker::Unsize;

#[inline]
#[allow(dead_code)]
fn ptr_with_metadata_of<T: ?Sized, U: ?Sized>(ptr: *const T, meta: *const U) -> *const U {
    #[cfg(not(feature = "unstable"))]
    {
        // workaround for missing `with_metadata_of` in stable Rust
        #[repr(C)]
        union PtrMetaHack<U: ?Sized> {
            thin: *const (),
            fat: *const U,
        }
        // initialize the fat pointer (but with wrong provenance)
        let mut tmp = PtrMetaHack {
            fat: meta.with_addr(ptr.addr()),
        };
        // override the thin pointer part (incuding the correct provenance)
        tmp.thin = ptr.cast();
        // return the fat pointer (now with correct provenance)
        // SAFETY: The fat pointer is initialized with the correct metadata and provenance, so it is safe to return it.
        unsafe { tmp.fat }
    }
    #[cfg(feature = "unstable")]
    {
        ptr.with_metadata_of(meta)
    }
}
#[inline]
fn ptr_mut_with_metadata_of<T: ?Sized, U: ?Sized>(ptr: *mut T, meta: *mut U) -> *mut U {
    #[cfg(not(feature = "unstable"))]
    {
        // workaround for missing `with_metadata_of` in stable Rust
        #[repr(C)]
        union PtrMetaHack<U: ?Sized> {
            thin: *mut (),
            fat: *mut U,
        }
        // initialize the fat pointer (but with wrong provenance)
        let mut tmp = PtrMetaHack {
            fat: meta.with_addr(ptr.addr()),
        };
        // override the thin pointer part (incuding the correct provenance)
        tmp.thin = ptr.cast();
        // return the fat pointer (now with correct provenance)
        // SAFETY: The fat pointer is initialized with the correct metadata and provenance, so it is safe to return it.
        unsafe { tmp.fat }
    }
    #[cfg(feature = "unstable")]
    {
        ptr.with_metadata_of(meta)
    }
}
// Append-Only or Clear-All Memory
pub(crate) struct Blocks<A: Allocator = Global> {
    blocks: Vec<(NonNull<[u8]>, Layout), A>,
    alloc: A,
    next_block_offset: usize,
    new_block_size: usize,
}

impl Blocks {
    pub const fn new() -> Self {
        Self::with_blocksize(128)
    }

    /// Constructs a new [`Blocks`] with the given block size using the global allocator.
    pub const fn with_blocksize(block_size: usize) -> Self {
        Self {
            blocks: Vec::new(),
            alloc: Global,
            next_block_offset: 0,
            new_block_size: block_size,
        }
    }
}

impl<A: Allocator> Blocks<A> {
    const MAX_ITEM_SIZE: usize = 2048;
    const MAX_BLOCK_SIZE: usize = i16::MAX as usize;

    /// Constructs a new [`Blocks`] using the given allocator.
    pub fn new_in(alloc: A) -> Self
    where
        A: Clone,
    {
        Self::with_blocksize_in(128, alloc)
    }

    /// Constructs a new [`Blocks`] with the given block size and allocator.
    ///
    /// Note: This is not `const` because `Vec::new_in` is not const on stable Rust.
    pub fn with_blocksize_in(block_size: usize, alloc: A) -> Self
    where
        A: Clone,
    {
        Self {
            blocks: Vec::new_in(alloc.clone()),
            alloc,
            next_block_offset: 0,
            new_block_size: block_size,
        }
    }

    fn next_ptr(&mut self, layout: Layout) -> NonNull<[u8]> {
        let size = layout.size();
        let align = layout.align();
        if let Some((block, block_layout)) = self.blocks.last_mut().copied() {
            let ptr = unsafe { block.cast::<u8>().add(self.next_block_offset) };
            let align_offset = ptr.align_offset(align);
            if let Some(end) = self
                .next_block_offset
                .checked_add(align_offset)
                .and_then(|p| p.checked_add(size))
                && end <= block_layout.size()
            {
                self.next_block_offset = end;
                return ptr.cast_slice(size);
            }
        }
        // allocate a new block
        let block_size = if size > Self::MAX_ITEM_SIZE {
            // use exact size block
            size
        } else {
            // use power-of-2 blocksize (increment)
            let block_size = size.max(self.new_block_size).next_power_of_two();
            if let Some(s) = block_size.checked_mul(2)
                && s <= Self::MAX_BLOCK_SIZE
            {
                self.new_block_size = s;
            }
            block_size
        };

        unsafe {
            let block_layout = Layout::from_size_align_unchecked(block_size, align);
            // Stable `Allocator::allocate_zeroed` returns `NonNull<[u8]>` (fat pointer).
            // We store it alongside the Layout; fat pointers are reconstructed by callers
            // using `ptr_mut_with_metadata_of` when dealing with unsized types.
            let Ok(block) = self.alloc.allocate_zeroed(block_layout) else {
                handle_alloc_error(block_layout);
            };
            self.blocks.push((block, block_layout));
            self.next_block_offset = size;
            // Return thin data pointer. For unsized types, callers reconstruct a fat
            // pointer using `ptr_mut_with_metadata_of` with the source value as metadata.
            // SAFETY: `NonNull<[u8]>`'s data pointer is a valid thin pointer.
            block.cast::<u8>().cast_slice(size)
        }
    }

    /// # Safety
    ///
    /// Behavior is undefined if any of the following conditions are violated:
    ///
    /// * `src` must be valid for reads.
    /// * `src` must be properly aligned.
    /// * `src` must point to a properly initialized value of type `T`.
    /// * `src` must not be used or dropped anymore (use `std::mem::forget`)
    pub unsafe fn push_raw<T: ?Sized>(&mut self, src: *mut T) -> DynBlockRef<'_, T> {
        let layout = unsafe { Layout::for_value_raw(src) };
        let dst = self.next_ptr(layout);
        unsafe {
            dst.cast::<u8>()
                .as_ptr()
                .copy_from_nonoverlapping(src.cast::<u8>(), layout.size());
            let dst = ptr_mut_with_metadata_of(dst.as_ptr(), src);
            DynBlockRef(dst.as_mut_unchecked())
        }
    }

    // #[inline]
    // pub fn push<T>(&mut self, value: T) -> DynBlockRef<'_, T> {
    //     unsafe {
    //         let r = self.push_raw(&value);
    //         mem::forget(value);
    //         r
    //     }
    // }

    pub fn clear_full(&mut self) {
        // Use manual iteration instead of `drain(..)` because `Vec::drain` requires
        // `AllocatorNightly` on stable Rust, which we don't have for custom allocators.
        let len = self.blocks.len();
        for i in 0..len {
            let (block, layout) = self.blocks[i];
            // SAFETY: `NonNull<[u8]>`'s data pointer is a valid `NonNull<u8>`.
            let thin = unsafe { NonNull::new_unchecked(block.as_ptr().cast::<u8>()) };
            unsafe {
                self.alloc.deallocate(thin, layout);
            }
        }
        self.blocks.clear();
    }

    pub fn clear_exept_last_block(&mut self) {
        let Some(last) = self.blocks.pop() else {
            return;
        };
        self.clear_full();
        self.next_block_offset = 0;
        self.blocks.push(last);
    }

    #[inline]
    fn current_block_free_space(&self) -> usize {
        if let Some((_, layout)) = self.blocks.last() {
            layout.size() - self.next_block_offset
        } else {
            0
        }
    }

    pub fn append_dynblocks(&mut self, other: &mut Self) {
        if other.blocks.is_empty() {
            return;
        }
        self.blocks.append(&mut other.blocks);
        self.next_block_offset = other.next_block_offset;
    }
}

impl<A: Allocator> Drop for Blocks<A> {
    fn drop(&mut self) {
        self.clear_full();
    }
}

impl<A: Allocator + Clone + Default> Default for Blocks<A> {
    #[inline]
    fn default() -> Self {
        Self::new_in(A::default())
    }
}

#[repr(transparent)]
struct DynBlockRef<'l, T: ?Sized>(&'l mut T);

impl<'l, T: ?Sized> DynBlockRef<'l, T> {
    pub fn into_mut(self) -> &'l mut T {
        let r: *mut T = self.0;
        unsafe {
            mem::forget(self);
            &mut *r
        }
    }

    pub fn as_mut_ptr(&mut self) -> *mut T {
        self.0
    }
}

impl<T: ?Sized> Deref for DynBlockRef<'_, T> {
    type Target = T;
    fn deref(&self) -> &Self::Target {
        self.0
    }
}

impl<T: ?Sized> DerefMut for DynBlockRef<'_, T> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.0
    }
}

impl<T: ?Sized> Drop for DynBlockRef<'_, T> {
    fn drop(&mut self) {
        unsafe { ptr::drop_in_place(self.0) }
    }
}

/// A dynamically-sized sequence of values, backed by variable-size memory blocks.
///
/// This is similar to [`Vec`], but stores each element in its own allocated block,
/// allowing heterogeneous (unsized) elements behind a common super-type.
pub struct DynSequence<T: ?Sized, A: Allocator = Global> {
    ptrs: Vec<*mut T, A>,
    blocks: Blocks<A>,
}

impl<T: ?Sized> DynSequence<T> {
    /// Constructs a new [`DynSequence`] using the global allocator.
    #[must_use]
    pub const fn new() -> Self {
        Self::with_blocksize(128)
    }

    /// Constructs a new [`DynSequence`] with the given block size using the global allocator.
    #[must_use]
    pub const fn with_blocksize(block_size: usize) -> Self {
        Self {
            ptrs: Vec::new(),
            blocks: Blocks::with_blocksize(block_size),
        }
    }
}

impl<T: ?Sized, A: Allocator> DynSequence<T, A> {
    /// Constructs a new [`DynSequence`] using the given allocator.
    pub fn new_in(alloc: A) -> Self
    where
        A: Clone,
    {
        Self::with_blocksize_in(128, alloc)
    }

    /// Constructs a new [`DynSequence`] with the given block size and allocator.
    ///
    /// Note: This is not `const` because `Vec::new_in` is not const on stable Rust.
    pub fn with_blocksize_in(_block_size: usize, alloc: A) -> Self
    where
        A: Clone,
    {
        Self {
            ptrs: Vec::new_in(alloc.clone()),
            blocks: Blocks::new_in(alloc),
        }
    }

    #[inline]
    /// Returns the number of elements in the sequence.
    pub fn len(&self) -> usize {
        self.ptrs.len()
    }

    #[inline]
    /// Returns `true` if the sequence contains no elements.
    pub fn is_empty(&self) -> bool {
        self.ptrs.is_empty()
    }

    fn drop_references(&mut self) {
        if mem::needs_drop::<T>() {
            // Use manual iteration instead of `drain(..)` because `Vec::drain` requires
            // `AllocatorNightly` on stable Rust, which we don't have for custom allocators.
            let len = self.ptrs.len();
            for i in 0..len {
                unsafe {
                    ptr::drop_in_place(self.ptrs[i]);
                }
            }
            self.ptrs.clear();
        } else {
            self.ptrs.clear();
        }
    }

    /// Clears the sequence, dropping all elements and resetting internal state.
    ///
    /// Unlike [`clear_full`][Blocks::clear_full], this preserves the last block
    /// to reuse its memory for future allocations.
    pub fn clear(&mut self) {
        self.drop_references();
        self.blocks.clear_exept_last_block();
    }

    /// Inserts a new value into the `DynSequence` at the given index (see `Vec::insert`)
    /// by moving the value behind the pointer and taking ownership.
    ///
    /// # Safety
    ///
    /// Behavior is undefined if any of the following conditions are violated:
    ///
    /// * `src` must be valid for reads.
    /// * `src` must be properly aligned.
    /// * `src` must point to a properly initialized value of type `T`.
    /// * `src` must not be used or dropped anymore (use `std::mem::forget`)
    pub unsafe fn insert_raw(&mut self, index: usize, src: *mut T) -> &mut T {
        let mut r = unsafe { self.blocks.push_raw(src) };
        self.ptrs.insert(index, r.as_mut_ptr());
        r.into_mut()
    }

    /// Adds a new value at the end of the `DynSequence` (see `Vec::push`)
    /// by moving the value behind the pointer and taking ownership.
    ///
    /// # Safety
    ///
    /// Behavior is undefined if any of the following conditions are violated:
    ///
    /// * `src` must be valid for reads.
    /// * `src` must be properly aligned.
    /// * `src` must point to a properly initialized value of type `T`.
    /// * `src` must not be used or dropped anymore (use `std::mem::forget`)
    pub unsafe fn push_raw(&mut self, src: *mut T) -> &mut T {
        let mut r = unsafe { self.blocks.push_raw(src) };
        self.ptrs.push(r.as_mut_ptr());
        r.into_mut()
    }

    #[cfg(feature = "unstable")]
    #[inline]
    pub fn insert<U>(&mut self, index: usize, src: U) -> &mut T
    where
        U: Unsize<T>,
    {
        unsafe {
            let r = self.insert_raw(index, &src);
            mem::forget(src);
            r
        }
    }

    #[cfg(feature = "unstable")]
    #[inline]
    pub fn push<U>(&mut self, src: U) -> &mut T
    where
        U: Unsize<T>,
    {
        unsafe {
            let r = self.push_raw(&src);
            mem::forget(src);
            r
        }
    }

    #[inline]
    /// Returns a reference to the element at the given index, or `None` if out of bounds.
    pub fn get(&self, index: usize) -> Option<&T> {
        let p: *mut T = *self.ptrs.get(index)?;
        unsafe { Some(&*p) }
    }

    #[inline]
    /// Returns a mutable reference to the element at the given index, or `None` if out of bounds.
    pub fn get_mut(&mut self, index: usize) -> Option<&mut T> {
        let p: *mut T = *self.ptrs.get_mut(index)?;
        unsafe { Some(&mut *p) }
    }

    #[inline]
    /// Returns a slice of immutable references to all elements.
    pub fn as_slice(&self) -> &[&T] {
        unsafe { mem::transmute(self.ptrs.as_slice()) }
    }

    #[inline]
    /// Returns a slice of mutable references to all elements.
    pub fn as_mut_slice(&mut self) -> &mut [&mut T] {
        unsafe { mem::transmute(self.ptrs.as_mut_slice()) }
    }

    #[inline]
    /// Returns a slice of immutable references to all elements (for `&mut self` context).
    pub fn as_mut_const_slice(&mut self) -> &mut [&T] {
        unsafe { mem::transmute(self.ptrs.as_mut_slice()) }
    }

    #[inline]
    /// Returns an iterator over immutable references to all elements.
    pub fn iter(&self) -> DynSeqIter<'_, T> {
        self.as_slice().iter().copied()
    }

    #[inline]
    /// Returns a mutable iterator over all elements.
    pub fn iter_mut(&mut self) -> DynSeqIterMut<'_, T> {
        DynSeqIterMut(self.as_mut_slice().iter_mut())
    }

    /// Appends all elements from another [`DynSequence`], consuming it.
    ///
    /// This is more efficient than pushing elements individually because it
    /// moves entire memory blocks instead of copying each element.
    pub fn append_dynsequence(&mut self, other: &mut Self) {
        if other.is_empty() {
            return;
        }
        self.blocks.append_dynblocks(&mut other.blocks);
        self.ptrs.append(&mut other.ptrs);
    }
}

impl<T: ?Sized, A: Allocator> Index<usize> for DynSequence<T, A> {
    type Output = T;
    #[inline]
    fn index(&self, index: usize) -> &Self::Output {
        self.get(index).expect("index out of bounds")
    }
}

impl<T: ?Sized, A: Allocator> IndexMut<usize> for DynSequence<T, A> {
    #[inline]
    fn index_mut(&mut self, index: usize) -> &mut Self::Output {
        self.get_mut(index).expect("index out of bounds")
    }
}

/// An iterator over immutable references to elements in a [`DynSequence`].
pub type DynSeqIter<'l, T> = core::iter::Copied<core::slice::Iter<'l, &'l T>>;
/// A mutable iterator over a [`DynSequence`].
pub struct DynSeqIterMut<'l, T: ?Sized>(core::slice::IterMut<'l, &'l mut T>);

impl<'l, T: ?Sized> Iterator for DynSeqIterMut<'l, T> {
    type Item = &'l mut T;
    #[inline]
    fn next(&mut self) -> Option<&'l mut T> {
        Some(self.0.next()?)
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        self.0.size_hint()
    }

    fn nth(&mut self, n: usize) -> Option<&'l mut T> {
        Some(self.0.nth(n)?)
    }

    fn last(self) -> Option<&'l mut T> {
        Some(self.0.last()?)
    }

    fn count(self) -> usize {
        self.0.count()
    }
}

impl<'l, T: ?Sized> DoubleEndedIterator for DynSeqIterMut<'l, T> {
    #[inline]
    fn next_back(&mut self) -> Option<&'l mut T> {
        Some(self.0.next_back()?)
    }
}

impl<T: ?Sized> ExactSizeIterator for DynSeqIterMut<'_, T> {
    #[inline]
    fn len(&self) -> usize {
        self.0.len()
    }
}

impl<T: ?Sized> FusedIterator for DynSeqIterMut<'_, T> {}

impl<'l, T: ?Sized, A: Allocator> IntoIterator for &'l DynSequence<T, A> {
    type Item = &'l T;
    type IntoIter = DynSeqIter<'l, T>;
    #[inline]
    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

impl<'l, T: ?Sized, A: Allocator> IntoIterator for &'l mut DynSequence<T, A> {
    type Item = &'l mut T;
    type IntoIter = DynSeqIterMut<'l, T>;
    #[inline]
    fn into_iter(self) -> Self::IntoIter {
        self.iter_mut()
    }
}

impl<T: ?Sized, A: Allocator> Drop for DynSequence<T, A> {
    fn drop(&mut self) {
        self.clear();
    }
}

impl<T: ?Sized, A: Allocator + Clone + Default> Default for DynSequence<T, A> {
    #[inline]
    fn default() -> Self {
        Self::new_in(A::default())
    }
}

unsafe impl<T: ?Sized, A: Allocator + Send> Send for DynSequence<T, A> where T: Send {}
unsafe impl<T: ?Sized, A: Allocator + Sync> Sync for DynSequence<T, A> where T: Sync {}

#[doc(hidden)]
pub use ::core::mem::forget as __forget;
#[doc(hidden)]
pub mod __macro_raw_fn {
    #[inline(always)]
    pub unsafe fn push<T: ?Sized, A: core::alloc::Allocator>(
        dst: &mut crate::DynSequence<T, A>,
        raw: *mut T,
    ) {
        unsafe { dst.push_raw(raw) };
    }
    #[inline(always)]
    pub unsafe fn insert<T: ?Sized, A: core::alloc::Allocator>(
        dst: &mut crate::DynSequence<T, A>,
        index: usize,
        raw: *mut T,
    ) {
        unsafe { dst.insert_raw(index, raw) };
    }
}

/// Creates a [`DynSequence`] from inline elements.
///
/// # Examples
/// ```ignore
/// let seq: DynSequence<dyn Any> = dyn_sequence![dyn Any =>
///     123u8,
///     true,
///     "Hello"
/// ];
/// ```
#[macro_export]
macro_rules! dyn_sequence {
    [$t:ty | $r:expr => { $(
        $m:ident ($e:expr ) $(@ $i:expr)?;
    )* } ] => {
        {
            let r: &mut $crate::DynSequence<$t> = $r;
            $(
                #[allow(unsafe_code, forgetting_copy_types, forgetting_references, reason="macro-generated code")]
                unsafe {
                    let mut v = $e;
                    $crate::__macro_raw_fn::$m(r, $($i,)? &mut v);
                    $crate::__forget(v);
                }
            )*
        }
    };
    [$t:ty => $($e:expr),*] => {
        {
            let mut r: $crate::DynSequence::<$t> = $crate::DynSequence::new();
            $(
                #[allow(unsafe_code, forgetting_copy_types, forgetting_references, reason="macro-generated code")]
                unsafe {
                    let mut v = $e;
                    $crate::__macro_raw_fn::push(&mut r, &mut v);
                    $crate::__forget(v);
                }
            )*
            r
        }
    };
}

#[cfg(test)]
mod tests {
    use core::any::Any;

    use crate::DynSequence;

    #[test]
    fn test_ctor_macro() {
        let seq: DynSequence<dyn Any> = dyn_sequence![dyn Any =>
            123u8,
            true,
            456u16,
            "Hallo Welt!"
        ];

        assert_eq!(
            Some(&123u8),
            seq.get(0).and_then(|a| a.downcast_ref::<u8>())
        );
        assert_eq!(None, seq.get(0).and_then(|a| a.downcast_ref::<u16>()));
        assert_eq!(
            Some(&true),
            seq.get(1).and_then(|a| a.downcast_ref::<bool>())
        );
        assert_eq!(
            Some(&456u16),
            seq.get(2).and_then(|a| a.downcast_ref::<u16>())
        );
        assert_eq!(
            Some(&"Hallo Welt!"),
            seq.get(3).and_then(|a| a.downcast_ref::<&str>())
        );
        assert!(seq.get(4).is_none());
    }

    #[test]
    fn test_placement_macro() {
        let mut seq: DynSequence<dyn Any> = DynSequence::new();
        dyn_sequence![dyn Any | &mut seq => {
            push(123u8);
            push(456u16);
            insert(true) @ 1;
            push("Hallo Welt!");
        }];

        assert_eq!(
            Some(&123u8),
            seq.get(0).and_then(|a| a.downcast_ref::<u8>())
        );
        assert_eq!(None, seq.get(0).and_then(|a| a.downcast_ref::<u16>()));
        assert_eq!(
            Some(&true),
            seq.get(1).and_then(|a| a.downcast_ref::<bool>())
        );
        assert_eq!(
            Some(&456u16),
            seq.get(2).and_then(|a| a.downcast_ref::<u16>())
        );
        assert_eq!(
            Some(&"Hallo Welt!"),
            seq.get(3).and_then(|a| a.downcast_ref::<&str>())
        );
        assert!(seq.get(4).is_none());
    }

    #[cfg(feature = "unstable")]
    #[test]
    fn test_push_insert_unstable() {
        let mut seq: DynSequence<dyn Any> = DynSequence::new();
        seq.push(123u8);
        seq.push(456u16);
        seq.insert(1, true);
        seq.push("Hallo Welt!");

        assert_eq!(
            Some(&123u8),
            seq.get(0).and_then(|a| a.downcast_ref::<u8>())
        );
        assert_eq!(None, seq.get(0).and_then(|a| a.downcast_ref::<u16>()));
        assert_eq!(
            Some(&true),
            seq.get(1).and_then(|a| a.downcast_ref::<bool>())
        );
        assert_eq!(
            Some(&456u16),
            seq.get(2).and_then(|a| a.downcast_ref::<u16>())
        );
        assert_eq!(
            Some(&"Hallo Welt!"),
            seq.get(3).and_then(|a| a.downcast_ref::<&str>())
        );
        assert!(seq.get(4).is_none());
    }
}
