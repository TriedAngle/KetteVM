use crate::objects::CustomHash;
use crate::{
    Atom, AtomicGcSlot, DenseString, ExternalString, Float, GcAlloc, Heap, Object, ProxyObject,
    Range, RawValue, Smi, Symbol, Utf8String, Value,
};
use core::sync::atomic::Ordering;

/// Hash consistent with Kette `==` for user-space maps; collisions are
/// resolved by the map.
#[inline]
pub fn key_hash(heap: &Heap, value: Value<'_>) -> u32 {
    if let Some(i) = value.to_i64() {
        return mix(i as u64);
    }
    if value.is_nullish(heap) {
        return 0x9e37_79b9;
    }
    let Some(obj) = value.as_heap_object() else {
        return 0;
    };
    let map = obj.map(heap);
    if map.kind().has_object_layout() {
        // Safety: `OBJECT_LAYOUT` guarantees the `Object` prefix (includes `Array`, `CValue`, `ThreadObject`, etc.).
        let base = unsafe { obj.cast_unchecked::<Object>() };
        return base.get_or_create_identity_hash(heap);
    }
    let vtable = map.vtable();
    if core::ptr::eq(vtable, Float::VTABLE) {
        let f = unsafe { obj.cast_unchecked::<Float>() };
        return number_hash(f.value);
    }
    if core::ptr::eq(vtable, DenseString::VTABLE) {
        let s = unsafe { obj.cast_unchecked::<DenseString>() };
        return mix(s.hash(heap) as u64);
    }
    if core::ptr::eq(vtable, Utf8String::VTABLE) {
        let s = unsafe { obj.cast_unchecked::<Utf8String>() };
        return mix(s.hash(heap) as u64);
    }
    if core::ptr::eq(vtable, ExternalString::VTABLE) {
        let s = unsafe { obj.cast_unchecked::<ExternalString>() };
        return mix(s.hash(heap) as u64);
    }
    obj.custom_hash(heap).unwrap_or(0)
}

pub trait IdentityHash {
    fn identity_hash_slot(&self) -> &AtomicGcSlot<Smi>;

    #[inline]
    fn get_or_create_identity_hash(&self, _heap: &Heap) -> u32 {
        let word = self.identity_hash_slot().load_word(Ordering::Acquire);
        if word != 0 {
            return Smi::decode(RawValue::from_bits(word))
                .map(|smi| smi.value() as u32)
                .unwrap_or(0);
        }
        let hash = next_identity_hash();
        let encoded = Smi::new(hash as i64).encode().to_bits();
        match self.identity_hash_slot().compare_exchange_word(0, encoded) {
            Ok(_) => hash,
            Err(old) => Smi::decode(RawValue::from_bits(old))
                .map(|smi| smi.value() as u32)
                .unwrap_or(hash),
        }
    }
}

macro_rules! impl_identity_hash {
    ($($ty:ty),* $(,)?) => {
        $(impl IdentityHash for $ty {
            #[inline]
            fn identity_hash_slot(&self) -> &AtomicGcSlot<Smi> {
                &self.identity_hash
            }
        })*
    };
}

impl_identity_hash!(Object, ProxyObject, Symbol, Atom, Range);

impl<T: GcAlloc + IdentityHash> CustomHash for T {
    #[inline]
    fn custom_hash(&self, heap: &Heap) -> u32 {
        self.get_or_create_identity_hash(heap)
    }
}

fn next_identity_hash() -> u32 {
    use core::sync::atomic::AtomicU64;
    static NEXT: AtomicU64 = AtomicU64::new(0x9e37_79b9_7f4a_7c15);
    let mut value = NEXT.fetch_add(0x9e37_79b9_7f4a_7c15, Ordering::Relaxed);
    value ^= value >> 30;
    value = value.wrapping_mul(0xbf58_476d_1ce4_e5b9);
    value ^= value >> 27;
    value = value.wrapping_mul(0x94d0_49bb_1331_11eb);
    value ^= value >> 31;
    let hash = (value as u32) & 0x7fff_ffff;
    if hash == 0 { 1 } else { hash }
}

#[inline]
fn number_hash(number: f64) -> u32 {
    if number.is_nan() {
        return 0x7fc0_0000;
    }
    let number = if number == 0.0 { 0.0 } else { number };
    if number.fract() == 0.0 && number >= i64::MIN as f64 && number <= i64::MAX as f64 {
        return mix((number as i64) as u64);
    }
    mix(number.to_bits())
}

#[inline]
pub fn mix(mut value: u64) -> u32 {
    value ^= value >> 33;
    value = value.wrapping_mul(0xff51_afd7_ed55_8ccd);
    value ^= value >> 33;
    value = value.wrapping_mul(0xc4ce_b9fe_1a85_ec53);
    value ^= value >> 33;
    (value >> 32) as u32
}
