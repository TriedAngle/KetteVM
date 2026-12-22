use crate::{Atom, DenseString, Handle, HandleScope, Header, Heap, Map, Object, Symbol};
use core::{cell::UnsafeCell, marker::PhantomData, ops::Deref, ptr::NonNull};

pub use heap_api::{PTR_BIT, STRONG_PTR, TAG_MASK, TAG_SMI, WEAK_BIT, WEAK_PTR, Word};

/// Type-erased storage word inside GC-visited slots, stack frames, and the
/// collector ABI. There is no safe way to dereference a `RawValue` directly;
/// anchored reads produce `Value<'h>`, `HeapRef<'h, T>`, `Name<'h>`, or
/// `MaybeWeakVal<'h, T>`.
#[repr(transparent)]
#[derive(Copy, Clone, PartialEq, Eq)]
pub struct RawValue(Word);

impl RawValue {
    pub const CLEARED: RawValue = RawValue(WEAK_PTR);

    #[inline(always)]
    pub const fn from_bits(bits: Word) -> Self {
        Self(bits)
    }

    #[inline(always)]
    pub const fn to_bits(self) -> Word {
        self.0
    }

    #[inline(always)]
    pub const fn raw_addr(self) -> Word {
        self.0 & !TAG_MASK
    }

    /// Canonical comparison word: clears the weak bit on pointers so strong and
    /// weak references to the same object match, while Smis keep all payload bits.
    #[inline(always)]
    pub const fn raw_address_word(self) -> Word {
        if self.is_ptr() {
            self.0 & !WEAK_BIT
        } else {
            self.0
        }
    }

    #[inline(always)]
    pub const fn is_smi(self) -> bool {
        self.0 & PTR_BIT == TAG_SMI
    }

    #[inline(always)]
    pub const fn is_ptr(self) -> bool {
        self.0 & PTR_BIT != TAG_SMI
    }

    #[inline(always)]
    pub const fn is_strong_ptr(self) -> bool {
        self.0 & TAG_MASK == STRONG_PTR
    }

    #[inline(always)]
    pub const fn is_weak_ptr(self) -> bool {
        self.0 & TAG_MASK == WEAK_PTR
    }

    #[inline(always)]
    pub const fn is_cleared(self) -> bool {
        self.0 == WEAK_PTR
    }

    #[inline(always)]
    pub fn to_i64(self) -> Option<i64> {
        Smi::decode(self).map(|s| s.value())
    }
}

impl core::fmt::Debug for RawValue {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        if self.is_smi() {
            write!(f, "RawValue(Smi({}))", self.to_i64().unwrap())
        } else if self.is_weak_ptr() {
            write!(f, "RawValue(Weak({:#x}))", self.raw_addr())
        } else {
            write!(f, "RawValue(Strong({:#x}))", self.raw_addr())
        }
    }
}

/// 63-bit signed integer. Pointer-free: needs no heap anchor and is `Send + Sync`.
#[repr(transparent)]
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub struct Smi(i64);

impl Smi {
    pub const MAX: i64 = i64::MAX >> 1;
    pub const MIN: i64 = !Self::MAX;

    pub const fn in_range(val: i64) -> bool {
        Self::MIN <= val && val <= Self::MAX
    }

    #[inline(always)]
    pub const fn new(val: i64) -> Self {
        debug_assert!(Self::in_range(val));
        Self(val)
    }

    #[inline(always)]
    pub const fn value(self) -> i64 {
        self.0
    }

    #[inline(always)]
    pub const fn encode(self) -> RawValue {
        RawValue((self.0 as Word) << 1)
    }

    #[inline(always)]
    pub const fn decode(v: RawValue) -> Option<Smi> {
        if v.is_smi() {
            Some(Self((v.to_bits() as i64) >> 1))
        } else {
            None
        }
    }

    /// The `Smi` for an exactly-representable integer `f`, if any (`-0.0`,
    /// non-integral, out-of-range, NaN, and infinities are `None`).
    #[inline(always)]
    pub fn from_f64(f: f64) -> Option<Smi> {
        let r = f as i64;
        if (r as f64) == f && Self::in_range(r) && !(f == 0.0 && f.is_sign_negative()) {
            Some(Self(r))
        } else {
            None
        }
    }

    #[inline(always)]
    pub fn into_value<'h>(self) -> Value<'h> {
        Value::from_smi(self)
    }
}

/// Lifetime-free marker for any dynamic strong VM value (`Value<'h>`).
/// `!Send + !Sync` because a dynamic value may point to a `!Sync` heap object.
pub struct Dynamic(PhantomData<*const ()>);

/// Lifetime-free marker for a maybe-weak slot payload.
/// `Sync` iff `T: Sync`.
pub struct MaybeWeak<T = Dynamic>(PhantomData<T>);

/// Lifetime-free marker for a property name (`DenseString`, `Atom`, `Symbol`, or `Smi`).
pub struct SlotName;

/// Common layout contract for every type reachable through a `HeapRef<'h, T>`.
///
/// # Safety
/// Every implementor must be `#[repr(C)]` with [`Header`] at offset 0, and
/// `matches_map` must return `true` only for maps whose objects have a valid
/// runtime layout for `Self`.
pub unsafe trait GcObject: 'static {
    fn matches_map(map: &Map) -> bool;

    fn header(&self) -> &Header;
}

/// The 8-byte common prefix of every GC heap object (`Header` only).
///
/// `HeapRef<'h, HeapObject>` (default `HeapRef<'h>`) is the sound erased
/// reference to any heap object regardless of concrete size. `!Sync` so a
/// `!Sync` object cannot be laundered across threads via upcast + downcast.
#[repr(C)]
pub struct HeapObject {
    pub header: Header,
    _not_sync: PhantomData<UnsafeCell<()>>,
}

impl HeapObject {
    #[inline(always)]
    pub fn map<'h>(&self, heap: &'h Heap) -> HeapRef<'h, Map> {
        self.header.map(heap)
    }
}

unsafe impl GcObject for HeapObject {
    #[inline(always)]
    fn matches_map(_map: &Map) -> bool {
        true
    }

    #[inline(always)]
    fn header(&self) -> &Header {
        &self.header
    }
}

/// Host object identity for write barriers. Only extracts the tagged object
/// address and never produces a `HeapRef`.
pub trait WriteHost {
    fn host_word(&self) -> Word;
}

impl<T: GcObject> WriteHost for &T {
    #[inline(always)]
    fn host_word(&self) -> Word {
        (*self as *const T as Word) | STRONG_PTR
    }
}

impl<T: GcObject> WriteHost for &mut T {
    #[inline(always)]
    fn host_word(&self) -> Word {
        (&**self as *const T as Word) | STRONG_PTR
    }
}

impl<T: GcObject> WriteHost for HeapRef<'_, T> {
    #[inline(always)]
    fn host_word(&self) -> Word {
        self.raw().to_bits()
    }
}

/// An untagged, safepoint-safe reference to a live GC heap object `T`.
///
/// - `Copy`, 1 untagged pointer (no tag-masking on deref).
/// - `!Send + !Sync` (tied to this thread's `&'h Heap` borrow).
/// - Auto-derefs to `&T`.
/// - Cannot be forged from foreign/stack memory in safe code.
/// - `PartialEq` compares pointer identity.
#[repr(transparent)]
pub struct HeapRef<'h, T: GcObject = HeapObject> {
    ptr: NonNull<T>,
    _anchor: PhantomData<(&'h Heap, &'h T)>,
}

impl<'h, T: GcObject> Clone for HeapRef<'h, T> {
    #[inline(always)]
    fn clone(&self) -> Self {
        *self
    }
}
impl<'h, T: GcObject> Copy for HeapRef<'h, T> {}

impl<'h, T: GcObject> core::fmt::Debug for HeapRef<'h, T> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_tuple("HeapRef")
            .field(&core::any::type_name::<T>())
            .field(&self.ptr)
            .finish()
    }
}

impl<'h, T: GcObject> Deref for HeapRef<'h, T> {
    type Target = T;

    #[inline(always)]
    fn deref(&self) -> &T {
        // Safety: anchored to `&'h Heap`, so no GC can move or reclaim `ptr`.
        unsafe { self.ptr.as_ref() }
    }
}

impl<'h, 'b, T: GcObject, U: GcObject> PartialEq<HeapRef<'b, U>> for HeapRef<'h, T> {
    #[inline(always)]
    fn eq(&self, other: &HeapRef<'b, U>) -> bool {
        self.ptr.as_ptr() as usize == other.ptr.as_ptr() as usize
    }
}

impl<'h, T: GcObject> Eq for HeapRef<'h, T> {}

impl<'h, 'b, T: GcObject> PartialEq<Value<'b>> for HeapRef<'h, T> {
    #[inline(always)]
    fn eq(&self, other: &Value<'b>) -> bool {
        self.raw() == other.raw()
    }
}

impl<'h, T: GcObject> PartialEq<RawValue> for HeapRef<'h, T> {
    #[inline(always)]
    fn eq(&self, other: &RawValue) -> bool {
        self.raw() == *other
    }
}

impl<'h, T: GcObject> HeapRef<'h, T> {
    /// # Safety
    /// `ptr` must point to a live `T` in the GC heap, valid for `'h`.
    #[inline(always)]
    pub unsafe fn from_non_null(ptr: NonNull<T>) -> Self {
        Self {
            ptr,
            _anchor: PhantomData,
        }
    }

    /// Reference with the full heap-borrow lifetime `'h`.
    #[inline(always)]
    pub fn as_ref(self) -> &'h T {
        unsafe { self.ptr.as_ref() }
    }

    #[inline(always)]
    pub fn raw(self) -> RawValue {
        RawValue::from_bits(self.ptr.as_ptr() as Word | STRONG_PTR)
    }

    #[inline(always)]
    pub fn raw_addr(self) -> Word {
        self.ptr.as_ptr() as Word
    }

    /// Upcast to the 8-byte `HeapObject` header view.
    #[inline(always)]
    pub fn upcast(self) -> HeapRef<'h, HeapObject> {
        HeapRef {
            ptr: self.ptr.cast(),
            _anchor: PhantomData,
        }
    }

    /// Widen to a dynamic `Value<'h>`.
    #[inline(always)]
    pub fn erase(self) -> Value<'h> {
        Value {
            raw: self.raw(),
            _anchor: PhantomData,
        }
    }

    #[inline(always)]
    pub fn ptr_eq<U: GcObject>(self, other: HeapRef<'_, U>) -> bool {
        self.ptr.as_ptr() as usize == other.ptr.as_ptr() as usize
    }

    #[inline(always)]
    pub fn as_maybe_weak(self) -> MaybeWeakVal<'h, T> {
        MaybeWeakVal {
            raw: self.raw(),
            _anchor: PhantomData,
        }
    }

    #[inline(always)]
    pub fn as_weak(self) -> MaybeWeakVal<'h, T> {
        MaybeWeakVal {
            raw: RawValue::from_bits(self.ptr.as_ptr() as Word | WEAK_PTR),
            _anchor: PhantomData,
        }
    }

    #[inline(always)]
    pub fn as_handle<'s>(self, scope: &'s HandleScope<'_>) -> Handle<'s, T> {
        scope.handle(self)
    }

    /// # Safety
    /// Caller guarantees the pointee's runtime layout is valid for `U`.
    #[inline(always)]
    pub unsafe fn cast_unchecked<U: GcObject>(self) -> HeapRef<'h, U> {
        HeapRef {
            ptr: self.ptr.cast(),
            _anchor: PhantomData,
        }
    }
}

impl<'h> HeapRef<'h, HeapObject> {
    #[inline(always)]
    pub fn cast<T: GcObject>(self, heap: &Heap) -> Option<HeapRef<'h, T>> {
        if T::matches_map(self.map(heap).as_ref()) {
            Some(HeapRef {
                ptr: self.ptr.cast(),
                _anchor: PhantomData,
            })
        } else {
            None
        }
    }

    #[inline(always)]
    pub fn is<T: GcObject>(self, heap: &Heap) -> bool {
        T::matches_map(self.map(heap).as_ref())
    }

    /// Pair `self` with its already-loaded `Map` for zero-cost, safe multi-type
    /// dispatch without repeating `map(heap)` loads.
    #[inline(always)]
    pub fn with_map(self, heap: &'h Heap) -> WithMap<'h> {
        WithMap {
            obj: self,
            map: self.map(heap),
        }
    }
}

/// A heap object paired with its proven `Map`. Constructible only via
/// [`HeapRef::with_map`], so `cast::<T>()` is safe with zero extra loads.
#[derive(Copy, Clone)]
pub struct WithMap<'h> {
    obj: HeapRef<'h, HeapObject>,
    map: HeapRef<'h, Map>,
}

impl<'h> WithMap<'h> {
    #[inline(always)]
    pub fn object(self) -> HeapRef<'h, HeapObject> {
        self.obj
    }

    #[inline(always)]
    pub fn map(self) -> HeapRef<'h, Map> {
        self.map
    }

    #[inline(always)]
    pub fn cast<T: GcObject>(self) -> Option<HeapRef<'h, T>> {
        T::matches_map(self.map.as_ref()).then(|| unsafe { self.obj.cast_unchecked::<T>() })
    }
}

/// Anchored dynamic strong VM value: either a `Smi` or a strong `HeapRef<'h, HeapObject>`.
///
/// 8-byte `#[repr(transparent)]` tagged word, `!Send + !Sync`, `Copy`.
#[repr(transparent)]
#[derive(Copy, Clone)]
pub struct Value<'h> {
    raw: RawValue,
    _anchor: PhantomData<&'h Heap>,
}

impl core::fmt::Debug for Value<'_> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_tuple("Value").field(&self.raw).finish()
    }
}

impl<'h, 'b> PartialEq<Value<'b>> for Value<'h> {
    #[inline(always)]
    fn eq(&self, other: &Value<'b>) -> bool {
        self.raw == other.raw
    }
}

impl Eq for Value<'_> {}

impl<'h, 'b, T: GcObject> PartialEq<HeapRef<'b, T>> for Value<'h> {
    #[inline(always)]
    fn eq(&self, other: &HeapRef<'b, T>) -> bool {
        self.raw == other.raw()
    }
}

impl<'h> PartialEq<RawValue> for Value<'h> {
    #[inline(always)]
    fn eq(&self, other: &RawValue) -> bool {
        self.raw == *other
    }
}

impl<'h> PartialEq<Value<'h>> for RawValue {
    #[inline(always)]
    fn eq(&self, other: &Value<'h>) -> bool {
        *self == other.raw
    }
}

impl<'h> From<Smi> for Value<'h> {
    #[inline(always)]
    fn from(smi: Smi) -> Self {
        Self::from_smi(smi)
    }
}

impl<'h, T: GcObject> From<HeapRef<'h, T>> for Value<'h> {
    #[inline(always)]
    fn from(r: HeapRef<'h, T>) -> Self {
        r.erase()
    }
}

impl<'h> From<Name<'h>> for Value<'h> {
    #[inline(always)]
    fn from(name: Name<'h>) -> Self {
        name.erase()
    }
}

impl<'h> Value<'h> {
    /// # Safety
    /// `raw` must be a Smi or a live strong heap pointer valid for `'h`.
    #[inline(always)]
    pub unsafe fn from_raw_unchecked(raw: RawValue) -> Self {
        debug_assert!(
            !raw.is_weak_ptr(),
            "weak value in strong Value: use MaybeWeakVal"
        );
        Self {
            raw,
            _anchor: PhantomData,
        }
    }

    #[inline(always)]
    pub fn from_smi(smi: Smi) -> Self {
        Self {
            raw: smi.encode(),
            _anchor: PhantomData,
        }
    }

    #[inline(always)]
    pub fn from_smi_bits(bits: i64) -> Self {
        debug_assert_eq!(bits & 1, 0, "Smi encoding must keep tag bit clear");
        Self {
            raw: RawValue::from_bits(bits as Word),
            _anchor: PhantomData,
        }
    }

    #[inline(always)]
    pub fn smi_bits(self) -> Option<i64> {
        if self.raw.is_smi() {
            Some(self.raw.to_bits() as i64)
        } else {
            None
        }
    }

    #[inline(always)]
    pub fn raw(self) -> RawValue {
        self.raw
    }

    #[inline(always)]
    pub const fn raw_addr(self) -> Word {
        self.raw.raw_addr()
    }

    #[inline(always)]
    pub fn is_smi(self) -> bool {
        self.raw.is_smi()
    }

    #[inline(always)]
    pub fn is_ptr(self) -> bool {
        self.raw.is_ptr()
    }

    #[inline(always)]
    pub fn is_strong_ptr(self) -> bool {
        debug_assert!(!self.raw.is_weak_ptr(), "weak pointer in strong value");
        self.raw.is_ptr()
    }

    #[inline(always)]
    pub fn to_i64(self) -> Option<i64> {
        self.raw.to_i64()
    }

    #[inline(always)]
    pub fn as_smi(self) -> Option<Smi> {
        Smi::decode(self.raw)
    }

    /// Sound 8-byte `HeapObject` header view for any strong heap pointer.
    #[inline(always)]
    pub fn as_heap_object(self) -> Option<HeapRef<'h, HeapObject>> {
        if self.raw.is_ptr() {
            debug_assert!(self.raw.is_strong_ptr(), "weak pointer in Value");
            let ptr = unsafe { NonNull::new_unchecked(self.raw.raw_addr() as *mut HeapObject) };
            Some(unsafe { HeapRef::from_non_null(ptr) })
        } else {
            None
        }
    }

    #[inline(always)]
    pub fn cast<T: GcObject>(self, heap: &Heap) -> Option<HeapRef<'h, T>> {
        self.as_heap_object()?.cast::<T>(heap)
    }

    /// # Safety
    /// Caller guarantees `self` is a strong heap pointer whose runtime layout is valid for `T`.
    #[inline(always)]
    pub unsafe fn cast_unchecked<T: GcObject>(self) -> HeapRef<'h, T> {
        debug_assert!(
            self.raw.is_strong_ptr(),
            "cast_unchecked on non-strong pointer"
        );
        let ptr = unsafe { NonNull::new_unchecked(self.raw.raw_addr() as *mut T) };
        unsafe { HeapRef::from_non_null(ptr) }
    }

    #[inline(always)]
    pub fn as_object(self, heap: &Heap) -> Option<HeapRef<'h, Object>> {
        self.cast::<Object>(heap)
    }

    #[inline(always)]
    pub fn as_name(self) -> Name<'h> {
        Name {
            raw: self.raw,
            _anchor: PhantomData,
        }
    }

    #[inline(always)]
    pub fn as_maybe_weak(self) -> MaybeWeakVal<'h, Dynamic> {
        MaybeWeakVal {
            raw: self.raw,
            _anchor: PhantomData,
        }
    }

    #[inline(always)]
    pub fn as_weak(self) -> MaybeWeakVal<'h, Dynamic> {
        debug_assert!(self.raw.is_ptr(), "weak reference to a non-pointer");
        MaybeWeakVal {
            raw: RawValue::from_bits(self.raw.to_bits() | WEAK_PTR),
            _anchor: PhantomData,
        }
    }

    #[inline(always)]
    pub fn ptr_eq(self, other: Value<'_>) -> bool {
        self.raw.raw_address_word() == other.raw.raw_address_word()
    }

    #[inline(always)]
    pub fn as_handle<'s>(self, scope: &'s HandleScope<'_>) -> Handle<'s, Dynamic> {
        scope.handle(self)
    }
}

/// Anchored property name (`DenseString`, `Atom`, `Symbol`, or `Smi`).
#[repr(transparent)]
#[derive(Copy, Clone)]
pub struct Name<'h> {
    raw: RawValue,
    _anchor: PhantomData<&'h Heap>,
}

impl core::fmt::Debug for Name<'_> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_tuple("Name").field(&self.raw).finish()
    }
}

impl<'h, 'b> PartialEq<Name<'b>> for Name<'h> {
    #[inline(always)]
    fn eq(&self, other: &Name<'b>) -> bool {
        self.raw == other.raw
    }
}
impl Eq for Name<'_> {}

impl<'h, 'b> PartialEq<Value<'b>> for Name<'h> {
    #[inline(always)]
    fn eq(&self, other: &Value<'b>) -> bool {
        self.raw == other.raw()
    }
}

impl<'h, 'b> PartialEq<Name<'b>> for Value<'h> {
    #[inline(always)]
    fn eq(&self, other: &Name<'b>) -> bool {
        self.raw == other.raw()
    }
}

impl<'h> PartialEq<RawValue> for Name<'h> {
    #[inline(always)]
    fn eq(&self, other: &RawValue) -> bool {
        self.raw == *other
    }
}

impl<'h> From<HeapRef<'h, DenseString>> for Name<'h> {
    #[inline(always)]
    fn from(s: HeapRef<'h, DenseString>) -> Self {
        Self {
            raw: s.raw(),
            _anchor: PhantomData,
        }
    }
}

impl<'h> From<HeapRef<'h, Atom>> for Name<'h> {
    #[inline(always)]
    fn from(a: HeapRef<'h, Atom>) -> Self {
        Self {
            raw: a.raw(),
            _anchor: PhantomData,
        }
    }
}

impl<'h> From<HeapRef<'h, Symbol>> for Name<'h> {
    #[inline(always)]
    fn from(s: HeapRef<'h, Symbol>) -> Self {
        Self {
            raw: s.raw(),
            _anchor: PhantomData,
        }
    }
}

impl<'h> From<Smi> for Name<'h> {
    #[inline(always)]
    fn from(smi: Smi) -> Self {
        Self {
            raw: smi.encode(),
            _anchor: PhantomData,
        }
    }
}

impl<'h> Name<'h> {
    #[inline(always)]
    pub unsafe fn from_raw_unchecked(raw: RawValue) -> Self {
        debug_assert!(!raw.is_weak_ptr(), "weak value in Name");
        Self {
            raw,
            _anchor: PhantomData,
        }
    }

    #[inline(always)]
    pub fn raw(self) -> RawValue {
        self.raw
    }

    #[inline(always)]
    pub const fn raw_addr(self) -> Word {
        self.raw.raw_addr()
    }

    #[inline(always)]
    pub fn erase(self) -> Value<'h> {
        Value {
            raw: self.raw,
            _anchor: PhantomData,
        }
    }

    #[inline(always)]
    pub fn to_i64(self) -> Option<i64> {
        self.raw.to_i64()
    }

    #[inline(always)]
    pub fn is_smi(self) -> bool {
        self.raw.is_smi()
    }

    /// Array index when this name is a Smi in `0..2^32-1`.
    #[inline]
    pub fn as_index(self) -> Option<usize> {
        let v = self.to_i64()?;
        (0..u32::MAX as i64).contains(&v).then_some(v as usize)
    }

    #[inline(always)]
    pub fn cast<T: GcObject>(self, heap: &Heap) -> Option<HeapRef<'h, T>> {
        self.erase().cast::<T>(heap)
    }

    /// # Safety
    /// Caller guarantees `self` is a strong heap pointer whose runtime layout is valid for `T`.
    #[inline(always)]
    pub unsafe fn cast_unchecked<T: GcObject>(self) -> HeapRef<'h, T> {
        unsafe { self.erase().cast_unchecked::<T>() }
    }

    #[inline(always)]
    pub fn as_maybe_weak(self) -> MaybeWeakVal<'h, Dynamic> {
        MaybeWeakVal {
            raw: self.raw,
            _anchor: PhantomData,
        }
    }

    #[inline(always)]
    pub fn as_weak(self) -> MaybeWeakVal<'h, Dynamic> {
        debug_assert!(self.raw.is_ptr(), "weak reference to a non-pointer");
        MaybeWeakVal {
            raw: RawValue::from_bits(self.raw.to_bits() | WEAK_PTR),
            _anchor: PhantomData,
        }
    }

    #[inline(always)]
    pub fn as_handle<'s>(self, scope: &'s HandleScope<'_>) -> Handle<'s, SlotName> {
        scope.handle(self)
    }
}

/// Anchored maybe-weak word (weak pointer, strong pointer, Smi, or `CLEARED`).
/// Separate from `Value<'h>` and `HeapRef<'h, T>` so weak values cannot be
/// rooted in a `HandleScope` or stored in a strong `GcSlot` at compile time.
#[repr(transparent)]
pub struct MaybeWeakVal<'h, T = Dynamic> {
    raw: RawValue,
    _anchor: PhantomData<(&'h Heap, fn() -> T)>,
}

impl<'h, T> Clone for MaybeWeakVal<'h, T> {
    #[inline(always)]
    fn clone(&self) -> Self {
        *self
    }
}
impl<'h, T> Copy for MaybeWeakVal<'h, T> {}

impl<'h, T> core::fmt::Debug for MaybeWeakVal<'h, T> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_tuple("MaybeWeakVal")
            .field(&core::any::type_name::<T>())
            .field(&self.raw)
            .finish()
    }
}

impl<'h, 'b, T, U> PartialEq<MaybeWeakVal<'b, U>> for MaybeWeakVal<'h, T> {
    #[inline(always)]
    fn eq(&self, other: &MaybeWeakVal<'b, U>) -> bool {
        self.raw == other.raw
    }
}
impl<T> Eq for MaybeWeakVal<'_, T> {}

impl<'h, T> PartialEq<RawValue> for MaybeWeakVal<'h, T> {
    #[inline(always)]
    fn eq(&self, other: &RawValue) -> bool {
        self.raw == *other
    }
}

impl<'h, 'b, T> PartialEq<Value<'b>> for MaybeWeakVal<'h, T> {
    #[inline(always)]
    fn eq(&self, other: &Value<'b>) -> bool {
        self.raw == other.raw()
    }
}

impl<'h, 'b, T, U: GcObject> PartialEq<HeapRef<'b, U>> for MaybeWeakVal<'h, T> {
    #[inline(always)]
    fn eq(&self, other: &HeapRef<'b, U>) -> bool {
        self.raw == other.raw()
    }
}

impl<'h, T> MaybeWeakVal<'h, T> {
    pub const CLEARED: Self = Self {
        raw: RawValue::CLEARED,
        _anchor: PhantomData,
    };

    #[inline(always)]
    pub const unsafe fn from_raw_unchecked(raw: RawValue) -> Self {
        Self {
            raw,
            _anchor: PhantomData,
        }
    }

    #[inline(always)]
    pub fn raw(self) -> RawValue {
        self.raw
    }

    #[inline(always)]
    pub fn is_cleared(self) -> bool {
        self.raw.is_cleared()
    }

    #[inline(always)]
    pub fn is_smi(self) -> bool {
        self.raw.is_smi()
    }

    #[inline(always)]
    pub fn is_ptr(self) -> bool {
        self.raw.is_ptr()
    }

    #[inline(always)]
    pub fn is_strong_ptr(self) -> bool {
        debug_assert!(!self.raw.is_weak_ptr(), "weak pointer in strong value");
        self.raw.is_ptr()
    }

    #[inline(always)]
    pub fn is_weak_ptr(self) -> bool {
        self.raw.is_weak_ptr()
    }

    #[inline(always)]
    pub fn to_i64(self) -> Option<i64> {
        self.raw.to_i64()
    }

    #[inline(always)]
    pub fn is_weak_ref_to<'b>(self, other: impl Into<Value<'b>>) -> bool {
        self.raw.to_bits() == (other.into().raw().to_bits() | WEAK_PTR)
    }

    #[inline(always)]
    pub fn erase(self) -> MaybeWeakVal<'h, Dynamic> {
        MaybeWeakVal {
            raw: self.raw,
            _anchor: PhantomData,
        }
    }
}

impl<'h> MaybeWeakVal<'h, Smi> {
    #[inline(always)]
    pub fn from_smi(smi: Smi) -> Self {
        Self {
            raw: smi.encode(),
            _anchor: PhantomData,
        }
    }
}

impl<'h> From<Smi> for MaybeWeakVal<'h, Smi> {
    #[inline(always)]
    fn from(smi: Smi) -> Self {
        Self::from_smi(smi)
    }
}

impl<'h> From<Smi> for MaybeWeakVal<'h, Dynamic> {
    #[inline(always)]
    fn from(smi: Smi) -> Self {
        Self {
            raw: smi.encode(),
            _anchor: PhantomData,
        }
    }
}

impl<'h, T: GcObject> From<HeapRef<'h, T>> for MaybeWeakVal<'h, T> {
    #[inline(always)]
    fn from(r: HeapRef<'h, T>) -> Self {
        r.as_maybe_weak()
    }
}

impl<'h, T: GcObject> MaybeWeakVal<'h, T> {
    /// Strong view of a live pointer; `None` for cleared or non-pointer words.
    #[inline(always)]
    pub fn as_strong(self) -> Option<HeapRef<'h, T>> {
        if !self.raw.is_ptr() || self.raw.is_cleared() {
            return None;
        }
        let ptr = unsafe { NonNull::new_unchecked(self.raw.raw_addr() as *mut T) };
        Some(unsafe { HeapRef::from_non_null(ptr) })
    }
}

impl<'h> MaybeWeakVal<'h, Dynamic> {
    /// Strong view of a live pointer; `None` for cleared or non-pointer words.
    #[inline(always)]
    pub fn as_strong(self) -> Option<Value<'h>> {
        if !self.raw.is_ptr() || self.raw.is_cleared() {
            return None;
        }
        Some(unsafe {
            Value::from_raw_unchecked(RawValue::from_bits(self.raw.raw_addr() | STRONG_PTR))
        })
    }
}

/// Bridges a lifetime-free slot/handle marker `T` to its anchored type `Anchored<'h>`.
pub trait GcType: Sized + 'static {
    type Anchored<'h>: Copy;

    /// # Safety
    /// `raw` must be a valid word of type `Self` loaded under `heap`.
    unsafe fn decode<'h>(raw: RawValue, heap: &'h Heap) -> Self::Anchored<'h>;

    fn encode<'h>(val: Self::Anchored<'h>, heap: &Heap) -> RawValue;

    #[inline(always)]
    fn barrier_word(raw: RawValue) -> Option<Word> {
        (raw.is_ptr() && !raw.is_cleared()).then_some(raw.to_bits())
    }
}

/// Non-optional, non-weak slot payloads (prevents nested `Option<Option<T>>`).
pub trait StrongPayload: GcType {
    const IS_PTR_ONLY: bool = false;
}

/// Types allowed in strong roots (`Handle`, `GlobalHandle`). Not implemented
/// for `MaybeWeak<T>` or `Option<T>`.
pub trait Rootable: GcType {}

/// Reverse mapping from anchored values (`HeapRef<'h, T>`, `Value<'h>`, `Name<'h>`,
/// `Smi`) to their `Rootable` marker — enables zero-turbofish, heap-free rooting.
pub trait IntoRoot {
    type Marker: Rootable;
    fn into_raw_root(self) -> RawValue;
}

impl<'h, T: GcObject> IntoRoot for HeapRef<'h, T> {
    type Marker = T;

    #[inline(always)]
    fn into_raw_root(self) -> RawValue {
        self.raw()
    }
}

impl<'h> IntoRoot for Value<'h> {
    type Marker = Dynamic;

    #[inline(always)]
    fn into_raw_root(self) -> RawValue {
        self.raw()
    }
}

impl<'h> IntoRoot for Name<'h> {
    type Marker = SlotName;

    #[inline(always)]
    fn into_raw_root(self) -> RawValue {
        self.raw()
    }
}

impl IntoRoot for Smi {
    type Marker = Smi;

    #[inline(always)]
    fn into_raw_root(self) -> RawValue {
        self.encode()
    }
}

impl GcType for Dynamic {
    type Anchored<'h> = Value<'h>;

    #[inline(always)]
    unsafe fn decode<'h>(raw: RawValue, _heap: &'h Heap) -> Value<'h> {
        unsafe { Value::from_raw_unchecked(raw) }
    }

    #[inline(always)]
    fn encode<'h>(val: Value<'h>, _heap: &Heap) -> RawValue {
        val.raw()
    }

    #[inline(always)]
    fn barrier_word(raw: RawValue) -> Option<Word> {
        if raw.is_ptr() {
            debug_assert!(raw.is_strong_ptr());
            Some(raw.to_bits())
        } else {
            None
        }
    }
}
impl StrongPayload for Dynamic {}
impl Rootable for Dynamic {}

impl GcType for Smi {
    type Anchored<'h> = Smi;

    #[inline(always)]
    unsafe fn decode<'h>(raw: RawValue, _heap: &'h Heap) -> Smi {
        debug_assert!(raw.is_smi(), "GcSlot<Smi> invariant violated: {raw:?}");
        Smi::new((raw.to_bits() as i64) >> 1)
    }

    #[inline(always)]
    fn encode<'h>(val: Smi, _heap: &Heap) -> RawValue {
        val.encode()
    }

    #[inline(always)]
    fn barrier_word(_raw: RawValue) -> Option<Word> {
        None
    }
}
impl StrongPayload for Smi {}
impl Rootable for Smi {}

impl GcType for SlotName {
    type Anchored<'h> = Name<'h>;

    #[inline(always)]
    unsafe fn decode<'h>(raw: RawValue, _heap: &'h Heap) -> Name<'h> {
        unsafe { Name::from_raw_unchecked(raw) }
    }

    #[inline(always)]
    fn encode<'h>(val: Name<'h>, _heap: &Heap) -> RawValue {
        val.raw()
    }

    #[inline(always)]
    fn barrier_word(raw: RawValue) -> Option<Word> {
        if raw.is_ptr() {
            debug_assert!(raw.is_strong_ptr());
            Some(raw.to_bits())
        } else {
            None
        }
    }
}
impl StrongPayload for SlotName {}
impl Rootable for SlotName {}

impl<T: GcObject> GcType for T {
    type Anchored<'h> = HeapRef<'h, T>;

    #[inline(always)]
    unsafe fn decode<'h>(raw: RawValue, _heap: &'h Heap) -> HeapRef<'h, T> {
        debug_assert!(
            raw.is_strong_ptr(),
            "non-strong pointer in typed GcSlot<{}>: {raw:?}",
            core::any::type_name::<T>()
        );
        let ptr = unsafe { NonNull::new_unchecked(raw.raw_addr() as *mut T) };
        unsafe { HeapRef::from_non_null(ptr) }
    }

    #[inline(always)]
    fn encode<'h>(val: HeapRef<'h, T>, _heap: &Heap) -> RawValue {
        val.raw()
    }

    #[inline(always)]
    fn barrier_word(raw: RawValue) -> Option<Word> {
        debug_assert!(raw.is_strong_ptr());
        Some(raw.to_bits())
    }
}
impl<T: GcObject> StrongPayload for T {
    const IS_PTR_ONLY: bool = true;
}
impl<T: GcObject> Rootable for T {}

impl<T: StrongPayload> GcType for Option<T> {
    type Anchored<'h> = Option<T::Anchored<'h>>;

    #[inline(always)]
    unsafe fn decode<'h>(raw: RawValue, heap: &'h Heap) -> Option<T::Anchored<'h>> {
        if T::IS_PTR_ONLY {
            if !raw.is_ptr() {
                return None;
            }
            debug_assert!(raw.is_strong_ptr(), "weak pointer in Option<GcObject>");
            debug_assert!(raw != heap.known().the_hole.get_value(heap).raw());
        } else if raw == heap.known().the_hole.get_value(heap).raw() {
            return None;
        }
        Some(unsafe { T::decode(raw, heap) })
    }

    #[inline(always)]
    fn encode<'h>(val: Option<T::Anchored<'h>>, heap: &Heap) -> RawValue {
        match val {
            Some(v) => T::encode(v, heap),
            None if T::IS_PTR_ONLY => RawValue::from_bits(0),
            None => heap.known().the_hole.get_value(heap).raw(),
        }
    }

    #[inline(always)]
    fn barrier_word(raw: RawValue) -> Option<Word> {
        if raw.is_ptr() {
            debug_assert!(raw.is_strong_ptr());
            Some(raw.to_bits())
        } else {
            None
        }
    }
}

impl<T: StrongPayload> GcType for MaybeWeak<T> {
    type Anchored<'h> = MaybeWeakVal<'h, T>;

    #[inline(always)]
    unsafe fn decode<'h>(raw: RawValue, _heap: &'h Heap) -> MaybeWeakVal<'h, T> {
        unsafe { MaybeWeakVal::from_raw_unchecked(raw) }
    }

    #[inline(always)]
    fn encode<'h>(val: MaybeWeakVal<'h, T>, _heap: &Heap) -> RawValue {
        val.raw()
    }
}

/// Re-anchor a `Value` lifetime to `heap`'s borrow.
#[macro_export]
macro_rules! extend_lifetime {
    ($heap:expr, $value:expr) => {{
        struct __ExtendLifetime<'b> {
            value: $crate::Value<'b>,
            _heap: &'b $crate::Heap,
        }
        let __value = $value;
        let __raw = __value.raw();
        let __extended = __ExtendLifetime {
            // Safety: `__value` was live, so no GC happened since it was read.
            value: unsafe { $crate::Value::from_raw_unchecked(__raw) },
            _heap: $heap,
        };
        __extended.value
    }};
}
