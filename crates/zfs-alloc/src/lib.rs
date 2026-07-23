#![allow(clippy::disallowed_methods, clippy::disallowed_macros)]
//! Fallible allocation for the zfs-rs core crates.
//!
//! The core crates must run in two worlds: userspace (tests, CLI, FUSE) and
//! the kernel module. The only real difference is what happens when an
//! allocation fails. In the kernel, aborting (`handle_alloc_error` -> our
//! panic hook -> `BUG()`) is unacceptable for a read path that can be fed a
//! corrupt or hostile image; a bad block must become an `Err`, not a dead
//! machine.
//!
//! We don't need the kernel's `KVec`: our in-kernel build compiles `alloc`
//! itself (via `-Zbuild-std`) with a global allocator (`kvmalloc`) that
//! returns null on failure. So fallible allocation is just `alloc`'s own
//! stable fallible APIs (`try_reserve`), surfaced here as ergonomic
//! extension traits so call sites read `v.try_push(x)?` instead of
//! `v.push(x)`. The same code, the same types, both worlds — only the
//! allocator underneath differs.
//!
//! Everything here is stable-Rust only (no `allocator_api`), so the core
//! crates build on the userspace stable toolchain and the kernel nightly
//! alike.

#![no_std]

extern crate alloc;

pub use alloc::boxed::Box;
pub use alloc::string::String;
pub use alloc::vec::Vec;

use alloc::collections::TryReserveError;

/// An allocation failed. Carries no detail — the only recovery is to
/// propagate it as an I/O-ish error to the caller.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AllocError;

impl From<TryReserveError> for AllocError {
    fn from(_: TryReserveError) -> Self {
        AllocError
    }
}

impl core::fmt::Display for AllocError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("out of memory")
    }
}

impl core::error::Error for AllocError {}

/// Fallible `Vec` construction and growth.
pub trait TryVec<T>: Sized {
    fn try_with_cap(cap: usize) -> Result<Self, AllocError>;
    fn try_push(&mut self, value: T) -> Result<(), AllocError>;
    fn try_extend_from_slice(&mut self, other: &[T]) -> Result<(), AllocError>
    where
        T: Clone;
    /// Grow to `new_len`, filling new slots with `value`.
    fn try_resize(&mut self, new_len: usize, value: T) -> Result<(), AllocError>
    where
        T: Clone;
}

impl<T> TryVec<T> for Vec<T> {
    fn try_with_cap(cap: usize) -> Result<Self, AllocError> {
        let mut v = Vec::new();
        v.try_reserve(cap)?;
        Ok(v)
    }

    fn try_push(&mut self, value: T) -> Result<(), AllocError> {
        // reserve first so the subsequent push cannot reallocate (and thus
        // cannot abort) on a full buffer.
        self.try_reserve(1)?;
        self.push(value);
        Ok(())
    }

    fn try_extend_from_slice(&mut self, other: &[T]) -> Result<(), AllocError>
    where
        T: Clone,
    {
        self.try_reserve(other.len())?;
        self.extend_from_slice(other);
        Ok(())
    }

    fn try_resize(&mut self, new_len: usize, value: T) -> Result<(), AllocError>
    where
        T: Clone,
    {
        if new_len > self.len() {
            self.try_reserve(new_len - self.len())?;
        }
        self.resize(new_len, value);
        Ok(())
    }
}

/// Fallible `[T] -> Vec<T>`.
pub trait TrySlice<T> {
    fn try_to_vec(&self) -> Result<Vec<T>, AllocError>
    where
        T: Clone;
}

impl<T> TrySlice<T> for [T] {
    fn try_to_vec(&self) -> Result<Vec<T>, AllocError>
    where
        T: Clone,
    {
        let mut v = Vec::try_with_cap(self.len())?;
        v.try_extend_from_slice(self)?;
        Ok(v)
    }
}

/// Fallible `String` growth and construction.
pub trait TryString: Sized {
    fn try_from_str(s: &str) -> Result<Self, AllocError>;
    fn try_push_str(&mut self, s: &str) -> Result<(), AllocError>;
    fn try_push(&mut self, c: char) -> Result<(), AllocError>;
}

impl TryString for String {
    fn try_from_str(s: &str) -> Result<Self, AllocError> {
        let mut out = String::new();
        out.try_reserve(s.len())?;
        out.push_str(s);
        Ok(out)
    }

    fn try_push_str(&mut self, s: &str) -> Result<(), AllocError> {
        self.try_reserve(s.len())?;
        self.push_str(s);
        Ok(())
    }

    fn try_push(&mut self, c: char) -> Result<(), AllocError> {
        self.try_reserve(c.len_utf8())?;
        self.push(c);
        Ok(())
    }
}

/// Fallible collection of an iterator into a `Vec`.
pub trait TryCollect: Iterator + Sized {
    fn try_collect_vec(self) -> Result<Vec<Self::Item>, AllocError> {
        let (lo, _) = self.size_hint();
        let mut v = Vec::try_with_cap(lo)?;
        for item in self {
            v.try_push(item)?;
        }
        Ok(v)
    }
}

impl<I: Iterator> TryCollect for I {}

/// Fallible boxing (`alloc`'s `Box::try_new` is unstable; do it by hand on
/// stable via the raw allocator).
pub fn try_box<T>(value: T) -> Result<Box<T>, AllocError> {
    use core::alloc::Layout;
    let layout = Layout::new::<T>();
    if layout.size() == 0 {
        // ZST: no allocation happens.
        return Ok(Box::new(value));
    }
    // SAFETY: layout has non-zero size; we write a valid T before boxing and
    // hand the allocation straight to Box, matching the global allocator.
    unsafe {
        let ptr = alloc::alloc::alloc(layout) as *mut T;
        if ptr.is_null() {
            return Err(AllocError);
        }
        ptr.write(value);
        Ok(Box::from_raw(ptr))
    }
}

/// A tiny sorted-vector map, used where `BTreeMap` would be but its
/// allocation can't be made fallible. Lookups are `O(log n)`; construction
/// is `try_insert`. Keys are unique (last write wins).
#[derive(Debug, Clone, Default)]
pub struct SortedMap<K: Ord, V> {
    entries: Vec<(K, V)>,
}

impl<K: Ord, V> SortedMap<K, V> {
    pub fn new() -> Self {
        SortedMap { entries: Vec::new() }
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn try_insert(&mut self, key: K, value: V) -> Result<(), AllocError> {
        match self.entries.binary_search_by(|(k, _)| k.cmp(&key)) {
            Ok(i) => self.entries[i].1 = value,
            Err(i) => {
                self.entries.try_reserve(1)?;
                self.entries.insert(i, (key, value));
            }
        }
        Ok(())
    }

    pub fn get<Q>(&self, key: &Q) -> Option<&V>
    where
        K: core::borrow::Borrow<Q>,
        Q: Ord + ?Sized,
    {
        self.entries
            .binary_search_by(|(k, _)| k.borrow().cmp(key))
            .ok()
            .map(|i| &self.entries[i].1)
    }

    pub fn contains_key<Q>(&self, key: &Q) -> bool
    where
        K: core::borrow::Borrow<Q>,
        Q: Ord + ?Sized,
    {
        self.get(key).is_some()
    }

    pub fn iter(&self) -> impl Iterator<Item = (&K, &V)> {
        self.entries.iter().map(|(k, v)| (k, v))
    }
}

/// `vec![...]`, but fallible: yields `Result<Vec<_>, AllocError>`.
#[macro_export]
macro_rules! try_vec {
    ($elem:expr; $n:expr) => {{
        let n = $n;
        // Uses the fallible try_resize so call sites (which deny the
        // infallible Vec::resize) stay clean.
        let mut v = ::core::result::Result::and_then(
            <$crate::Vec<_> as $crate::TryVec<_>>::try_with_cap(n),
            |mut v| {
                <$crate::Vec<_> as $crate::TryVec<_>>::try_resize(&mut v, n, $elem)?;
                ::core::result::Result::Ok(v)
            },
        );
        v
    }};
    ($($x:expr),+ $(,)?) => {{
        (|| -> ::core::result::Result<$crate::Vec<_>, $crate::AllocError> {
            let mut v = $crate::Vec::new();
            $( $crate::TryVec::try_push(&mut v, $x)?; )+
            ::core::result::Result::Ok(v)
        })()
    }};
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vec_and_slice() {
        let mut v: Vec<u32> = Vec::try_with_cap(4).unwrap();
        v.try_push(1).unwrap();
        v.try_extend_from_slice(&[2, 3]).unwrap();
        assert_eq!(v, alloc::vec![1, 2, 3]);
        assert_eq!(v.as_slice().try_to_vec().unwrap(), v);
        let c: Vec<u32> = (0..3).try_collect_vec().unwrap();
        assert_eq!(c, alloc::vec![0, 1, 2]);
    }

    #[test]
    fn try_vec_macro() {
        let a: Vec<u8> = try_vec![0u8; 3].unwrap();
        assert_eq!(a, alloc::vec![0, 0, 0]);
        let b: Vec<u8> = try_vec![1, 2, 3].unwrap();
        assert_eq!(b, alloc::vec![1, 2, 3]);
    }

    #[test]
    fn sorted_map() {
        let mut m: SortedMap<u32, &str> = SortedMap::new();
        m.try_insert(3, "c").unwrap();
        m.try_insert(1, "a").unwrap();
        m.try_insert(1, "A").unwrap(); // overwrite
        assert_eq!(m.get(&1), Some(&"A"));
        assert_eq!(m.get(&3), Some(&"c"));
        assert_eq!(m.get(&2), None);
        let keys: Vec<u32> = m.iter().map(|(k, _)| *k).collect();
        assert_eq!(keys, alloc::vec![1, 3]);
    }

    #[test]
    fn boxing() {
        let b = try_box(42u64).unwrap();
        assert_eq!(*b, 42);
        let z = try_box(()).unwrap();
        assert_eq!(*z, ());
    }
}