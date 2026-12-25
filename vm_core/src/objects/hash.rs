use crate::objects::CustomHash;
use crate::{
    Atom, DenseString, ExternalString, Float, GcAlloc, GcSlot, Heap, Object, ProxyObject, Ref, Smi,
    Symbol, Utf8String, Value,
};
use core::sync::atomic::Ordering;

pub struct Hash;

impl Hash {
    /// Hash consistent with Kette `==` for user-space maps; collisions are
    /// resolved by the map.
    #[inline]
    pub fn key(heap: &Heap, value: Value<'_>) -> u32 {
        if let Some(i) = value.to_i64() {
            return Self::mix(i as u64);
        }
        if value.is_nullish(heap) {
            return 0x9e37_79b9;
        }
        let Some(obj) = value.as_heap_object() else {
            return 0;
        };
        let obj = obj.with_map(heap);
        if let Some(base) = obj.cast::<Object>() {
            return base.get_or_create_identity_hash(heap);
        }
        if let Some(f) = obj.cast::<Float>() {
            return number_hash(f.value);
        }
        if let Some(s) = obj.cast::<DenseString>() {
            return Self::mix(s.hash(heap) as u64);
        }
        if let Some(s) = obj.cast::<Utf8String>() {
            return Self::mix(s.hash(heap) as u64);
        }
        if let Some(s) = obj.cast::<ExternalString>() {
            return Self::mix(s.hash(heap) as u64);
        }
        obj.object().custom_hash(heap).unwrap_or(0)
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
}

pub trait IdentityHash {
    fn identity_hash_slot(&self) -> &GcSlot<Smi>;

    #[inline]
    fn get_or_create_identity_hash(&self, _heap: &Heap) -> u32 {
        let existing = self.identity_hash_slot().load_smi_acquire().value();
        if existing != 0 {
            return existing as u32;
        }
        let hash = next_identity_hash();
        match self
            .identity_hash_slot()
            .compare_exchange_smi(Smi::new(0), Smi::new(hash as i64))
        {
            Ok(_) => hash,
            Err(old) => old.value() as u32,
        }
    }
}

macro_rules! impl_identity_hash {
    ($($ty:ty),* $(,)?) => {
        $(impl IdentityHash for $ty {
            #[inline]
            fn identity_hash_slot(&self) -> &GcSlot<Smi> {
                &self.identity_hash
            }
        })*
    };
}

impl_identity_hash!(Object, ProxyObject, Symbol, Atom, Ref);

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
        return Hash::mix((number as i64) as u64);
    }
    Hash::mix(number.to_bits())
}
