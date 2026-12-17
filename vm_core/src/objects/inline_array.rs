use crate::{EdgeVisitable, GcObject, GcSlot, GcType, Heap, Smi, Visitor, Word, WriteHost};
use core::alloc::Layout;
use core::ops::{Deref, DerefMut};

/// Header stored immediately before the trailing elements of an [`InlineArray`].
pub trait InlineLen {
    fn inline_len(&self) -> usize;
}

impl InlineLen for Smi {
    #[inline(always)]
    fn inline_len(&self) -> usize {
        self.value() as usize
    }
}

/// Variable-length trailing array embedded as the last field of a `#[repr(C)]` GC object.
#[repr(C)]
pub struct InlineArray<T, H: InlineLen = Smi> {
    header: H,
    data: [T; 0],
}

impl<T, H: InlineLen> InlineArray<T, H> {
    #[inline(always)]
    pub fn layout_for<Owner>(len: usize) -> Layout {
        let items = Layout::array::<T>(len).expect("inline array layout");
        let (layout, _) = Layout::new::<Owner>()
            .extend(items)
            .expect("inline array owner layout");
        layout.pad_to_align()
    }

    #[inline(always)]
    pub fn header(&self) -> &H {
        &self.header
    }

    #[inline(always)]
    pub fn len(&self) -> usize {
        self.header.inline_len()
    }

    #[inline(always)]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    #[inline(always)]
    pub fn as_ptr(&self) -> *const T {
        self.data.as_ptr()
    }

    #[inline(always)]
    pub fn as_mut_ptr(&self) -> *mut T {
        self.data.as_ptr() as *mut T
    }

    #[inline(always)]
    pub fn as_slice(&self) -> &[T] {
        // Safety: `Alloc::init_inline_*` proves `header.inline_len()` fits in the allocation.
        unsafe { core::slice::from_raw_parts(self.data.as_ptr(), self.len()) }
    }

    #[inline(always)]
    pub fn get(&self, index: usize) -> Option<&T> {
        self.as_slice().get(index)
    }

    #[inline(always)]
    pub fn at(&self, index: usize) -> &T {
        debug_assert!(index < self.len());
        // Safety: caller guarantees `index < self.len()`.
        unsafe { &*self.data.as_ptr().add(index) }
    }
}

impl<T: GcType> EdgeVisitable for GcSlot<T> {
    #[inline(always)]
    fn visit_edges(&self, visitor: &mut dyn Visitor) {
        visitor.visit(self.as_raw());
    }
}

impl<T: EdgeVisitable, H: InlineLen> EdgeVisitable for InlineArray<T, H> {
    #[inline]
    fn visit_edges(&self, visitor: &mut dyn Visitor) {
        for item in self.as_slice() {
            item.visit_edges(visitor);
        }
    }
}

#[inline(always)]
fn check_tail(base: usize, bytes: usize, tail_addr: usize, tail_bytes: usize) {
    let offset = tail_addr
        .checked_sub(base)
        .expect("inline tail outside allocation");
    let end = offset
        .checked_add(tail_bytes)
        .expect("inline tail size overflow");
    assert!(end <= bytes, "inline tail exceeds allocation");
}

/// Freshly allocated GC object buffer with its proven allocated byte capacity.
pub struct Alloc<'a, Owner> {
    dst: &'a mut Owner,
    bytes: usize,
}

impl<Owner> Deref for Alloc<'_, Owner> {
    type Target = Owner;

    #[inline(always)]
    fn deref(&self) -> &Owner {
        self.dst
    }
}

impl<Owner> DerefMut for Alloc<'_, Owner> {
    #[inline(always)]
    fn deref_mut(&mut self) -> &mut Owner {
        self.dst
    }
}

impl<T: GcObject> WriteHost for &Alloc<'_, T> {
    #[inline(always)]
    fn host_word(&self) -> Word {
        (self.dst as *const T) as Word
    }
}

impl<'a, Owner> Alloc<'a, Owner> {
    /// # Safety
    /// `dst` must point to a freshly allocated object with at least `bytes` valid writable bytes.
    #[inline(always)]
    pub unsafe fn new(dst: &'a mut Owner, bytes: usize) -> Self {
        debug_assert!(bytes >= core::mem::size_of::<Owner>());
        Self { dst, bytes }
    }

    #[inline(always)]
    pub fn init_inline_with<T, H: InlineLen>(
        &mut self,
        field: impl FnOnce(&mut Owner) -> &mut InlineArray<T, H>,
        header: H,
        mut f: impl FnMut(usize) -> T,
    ) {
        let len = header.inline_len();
        let tail_bytes = len
            .checked_mul(core::mem::size_of::<T>())
            .expect("inline tail overflow");
        let base = (self.dst as *const Owner).addr();
        let arr = field(self.dst);
        check_tail(base, self.bytes, arr.data.as_ptr().addr(), tail_bytes);
        arr.header = header;
        let ptr = arr.data.as_mut_ptr();
        for i in 0..len {
            // Safety: `check_tail` proved `len` elements fit in the allocation.
            unsafe { ptr.add(i).write(f(i)) };
        }
    }

    #[inline(always)]
    pub fn init_inline_copy<T: Copy>(
        &mut self,
        field: impl FnOnce(&mut Owner) -> &mut InlineArray<T, Smi>,
        src: &[T],
    ) {
        let tail_bytes = core::mem::size_of_val(src);
        let base = (self.dst as *const Owner).addr();
        let arr = field(self.dst);
        check_tail(base, self.bytes, arr.data.as_ptr().addr(), tail_bytes);
        arr.header = Smi::new(src.len() as i64);
        if !src.is_empty() {
            // Safety: `check_tail` proved `src.len()` elements fit in the allocation.
            unsafe {
                core::ptr::copy_nonoverlapping(src.as_ptr(), arr.data.as_mut_ptr(), src.len());
            }
        }
    }

    #[inline(always)]
    pub fn init_inline_copy_nul(
        &mut self,
        field: impl FnOnce(&mut Owner) -> &mut InlineArray<u8, Smi>,
        src: &[u8],
    ) {
        let tail_bytes = src.len().checked_add(1).expect("inline tail overflow");
        let base = (self.dst as *const Owner).addr();
        let arr = field(self.dst);
        check_tail(base, self.bytes, arr.data.as_ptr().addr(), tail_bytes);
        arr.header = Smi::new(src.len() as i64);
        let ptr = arr.data.as_mut_ptr();
        // Safety: `check_tail` proved `src.len() + 1` bytes fit in the allocation.
        unsafe {
            if !src.is_empty() {
                core::ptr::copy_nonoverlapping(src.as_ptr(), ptr, src.len());
            }
            *ptr.add(src.len()) = 0;
        }
    }

    #[inline(always)]
    pub fn init_inline_slots<'h, const YOUNG: bool, T: GcType, H: InlineLen>(
        &mut self,
        heap: &'h Heap,
        field: impl FnOnce(&mut Owner) -> &mut InlineArray<GcSlot<T>, H>,
        header: H,
        mut f: impl FnMut(usize) -> T::Anchored<'h>,
    ) where
        Owner: GcObject,
    {
        let len = header.inline_len();
        let tail_bytes = len
            .checked_mul(core::mem::size_of::<GcSlot<T>>())
            .expect("inline tail overflow");
        let base = (self.dst as *const Owner).addr();
        let arr = field(self.dst);
        check_tail(base, self.bytes, arr.data.as_ptr().addr(), tail_bytes);
        arr.header = header;
        let ptr = arr.data.as_mut_ptr();
        let owner: &Owner = self.dst;
        for i in 0..len {
            let val = f(i);
            if YOUNG {
                let raw = T::encode(val, heap);
                // Safety: `check_tail` proved `len` slots fit; young init needs no barrier.
                unsafe { ptr.add(i).write(GcSlot::from_raw(raw)) };
            } else {
                // Safety: `check_tail` proved `len` slots fit in the allocation.
                let slot = unsafe {
                    let p = ptr.add(i);
                    p.write(GcSlot::uninit());
                    &*p
                };
                slot.set(heap, owner, val);
            }
        }
    }

    #[inline(always)]
    pub fn init_inline_fill<const YOUNG: bool, T: GcType>(
        &mut self,
        heap: &Heap,
        field: impl FnOnce(&mut Owner) -> &mut InlineArray<GcSlot<T>, Smi>,
        len: usize,
        val: T::Anchored<'_>,
    ) where
        Owner: GcObject,
    {
        let tail_bytes = len
            .checked_mul(core::mem::size_of::<GcSlot<T>>())
            .expect("inline tail overflow");
        let base = (self.dst as *const Owner).addr();
        let arr = field(self.dst);
        check_tail(base, self.bytes, arr.data.as_ptr().addr(), tail_bytes);
        arr.header = Smi::new(len as i64);
        let ptr = arr.data.as_mut_ptr();
        if YOUNG {
            let raw = T::encode(val, heap);
            for i in 0..len {
                // Safety: `check_tail` proved `len` slots fit; young init needs no barrier.
                unsafe { ptr.add(i).write(GcSlot::from_raw(raw)) };
            }
        } else {
            let owner: &Owner = self.dst;
            for i in 0..len {
                // Safety: `check_tail` proved `len` slots fit in the allocation.
                let slot = unsafe {
                    let p = ptr.add(i);
                    p.write(GcSlot::uninit());
                    &*p
                };
                slot.set(heap, owner, val);
            }
        }
    }

    #[inline(always)]
    pub fn init_tail_bytes(
        &mut self,
        field: impl FnOnce(&mut Owner) -> &mut [u8; 0],
        bytes: &[u8],
        nul_bytes: usize,
    ) {
        let tail_bytes = bytes
            .len()
            .checked_add(nul_bytes)
            .expect("tail byte overflow");
        let base = (self.dst as *const Owner).addr();
        let ptr = field(self.dst).as_mut_ptr();
        check_tail(base, self.bytes, ptr.addr(), tail_bytes);
        // Safety: `check_tail` proved `bytes.len() + nul_bytes` fit in the allocation.
        unsafe {
            if !bytes.is_empty() {
                core::ptr::copy_nonoverlapping(bytes.as_ptr(), ptr, bytes.len());
            }
            if nul_bytes > 0 {
                core::ptr::write_bytes(ptr.add(bytes.len()), 0, nul_bytes);
            }
        }
    }
}
