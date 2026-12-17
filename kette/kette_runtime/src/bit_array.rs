use core::alloc::Layout;
use vm_core::{
    CustomHash, GcInit, GcSlot, Hash, Header, Heap, HeapRef, Map, RefMode, RefTypes, Smi, gc_object,
};

/// Immutable bit string: inline bytes or a view into an inline root.
/// Bits are MSB-first.
#[gc_object(crate = vm_core, hash, layout = self.compute_layout())]
pub struct BitArray {
    pub header: Header,
    pub bit_offset: Smi,
    pub bit_len: Smi,
    /// None for inline values, root for views.
    pub origin: GcSlot<Option<BitArray>>,
    pub values: [u8; 0],
}

pub enum BitArrayInit<'a, M: RefTypes> {
    Inline {
        map: M::Ref<Map>,
        bytes: &'a [u8],
        bit_len: usize,
    },
    View {
        map: M::Ref<Map>,
        origin: M::Ref<BitArray>,
        bit_offset: usize,
        bit_len: usize,
    },
}

impl BitArray {
    fn inline_layout(len: usize) -> Layout {
        let values = Layout::array::<u8>(len).expect("bit array layout");
        Layout::new::<Self>()
            .extend(values)
            .expect("bit array layout")
            .0
            .pad_to_align()
    }

    #[inline(always)]
    pub fn bit_len(&self) -> usize {
        self.bit_len.value() as usize
    }

    #[inline(always)]
    pub fn bit_offset(&self) -> usize {
        self.bit_offset.value() as usize
    }

    #[inline(always)]
    pub fn byte_len(&self) -> usize {
        self.bit_len().div_ceil(8)
    }

    #[inline(always)]
    pub fn is_binary(&self) -> bool {
        self.bit_len() % 8 == 0
    }

    #[inline(always)]
    pub fn origin<'a>(&self, heap: &'a Heap) -> Option<HeapRef<'a, BitArray>> {
        self.origin.get(heap)
    }

    /// Inline payload of the root. The slice covers `ceil(bit_len/8)` bytes.
    pub fn root_bytes<'a>(&'a self, heap: &'a Heap) -> &'a [u8] {
        let mut current: &'a BitArray = self;
        while let Some(origin) = current.origin(heap) {
            current = origin.as_ref();
        }
        unsafe { core::slice::from_raw_parts(current.values.as_ptr(), current.byte_len()) }
    }

    #[inline]
    pub fn bit_at(&self, heap: &Heap, index: usize) -> bool {
        let absolute = self.bit_offset() + index;
        let bytes = self.root_bytes(heap);
        let byte = bytes[absolute / 8];
        byte & (0x80 >> (absolute % 8)) != 0
    }

    /// Read up to 64 bits, MSB-first, relative to this value.
    pub fn read_bits(&self, heap: &Heap, start: usize, count: usize) -> u64 {
        debug_assert!(count <= 64);
        let bytes = self.root_bytes(heap);
        let mut value = 0u64;
        let mut index = self.bit_offset() + start;
        for _ in 0..count {
            let bit = bytes[index / 8] & (0x80 >> (index % 8)) != 0;
            value = (value << 1) | bit as u64;
            index += 1;
        }
        value
    }

    /// Copy `count` bits starting at `start` (relative) into fresh bytes.
    pub fn copy_bits(&self, heap: &Heap, start: usize, count: usize) -> Vec<u8> {
        let mut out = vec![0u8; count.div_ceil(8)];
        for index in 0..count {
            if self.bit_at(heap, start + index) {
                out[index / 8] |= 0x80 >> (index % 8);
            }
        }
        out
    }
    /// The inline root this value selects bits from.
    pub fn root<'a>(mut current: HeapRef<'a, Self>, heap: &'a Heap) -> HeapRef<'a, Self> {
        while let Some(origin) = current.origin(heap) {
            current = origin;
        }
        current
    }
    fn compute_layout(&self) -> Layout {
        if self.origin.is_some() {
            Layout::new::<Self>()
        } else {
            Self::inline_layout(self.byte_len())
        }
    }
}

impl CustomHash for BitArray {
    fn custom_hash(&self, heap: &Heap) -> u32 {
        let len = self.bit_len();
        let mut hash = Hash::mix(len as u64 ^ 0x51ed_270b) as u64;
        let mut index = 0;
        while index < len {
            let take = (len - index).min(63);
            let chunk = self.read_bits(heap, index, take);
            hash = Hash::mix(hash ^ chunk ^ index as u64) as u64;
            index += take;
        }
        Hash::mix(hash)
    }
}

impl<M: RefTypes> GcInit<M> for BitArrayInit<'_, M> {
    type Target = BitArray;

    fn layout(&self) -> Layout {
        match self {
            BitArrayInit::Inline { bytes, .. } => BitArray::inline_layout(bytes.len()),
            BitArrayInit::View { .. } => Layout::new::<BitArray>(),
        }
    }

    fn init<'h, const YOUNG: bool>(self, dst: &mut BitArray, heap: &'h Heap)
    where
        M: RefMode<'h>,
    {
        match self {
            BitArrayInit::Inline {
                map,
                bytes,
                bit_len,
            } => {
                dst.header.map.init_value(M::get(map, heap));
                dst.bit_offset = Smi::new(0);
                dst.bit_len = Smi::new(bit_len as i64);
                dst.origin.clear(heap);
                unsafe {
                    core::ptr::copy_nonoverlapping(
                        bytes.as_ptr(),
                        dst.values.as_mut_ptr(),
                        bytes.len(),
                    );
                }
            }
            BitArrayInit::View {
                map,
                origin,
                bit_offset,
                bit_len,
            } => {
                dst.header.map.init_value(M::get(map, heap));
                dst.bit_offset = Smi::new(bit_offset as i64);
                dst.bit_len = Smi::new(bit_len as i64);
                dst.origin
                    .write_init::<YOUNG>(heap, &*dst, Some(M::get(origin, heap)));
            }
        }
    }
}
