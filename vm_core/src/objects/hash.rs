use crate::{
    Atom, AtomicGcSlot, BitArray, CValue, Heap, Object, ProxyObject, Range, Smi, StringRef, Symbol,
    Tagged, ThreadObject, Value,
};

/// Hash consistent with Kette `==` for user-space maps; collisions are
/// resolved by the map.
#[inline]
pub fn key_hash(heap: &Heap, value: Tagged<'_, Value>) -> u32 {
    if value.is_nullish(heap) {
        return 0x9e37_79b9;
    }
    if let Some(bits) = value.get_as::<BitArray>(heap) {
        let mut hash = mix(bits.as_ref().bit_len() as u64 ^ 0x51ed_270b) as u64;
        let len = bits.as_ref().bit_len();
        let mut index = 0;
        while index < len {
            let take = (len - index).min(63);
            let chunk = bits.as_ref().read_bits(heap, index, take);
            hash = mix(hash ^ chunk ^ index as u64) as u64;
            index += take;
        }
        return mix(hash);
    }
    if let Some(string) = StringRef::try_from(heap, value) {
        return mix(string_hash(heap, string));
    }
    if let Some(number) = value.as_number(heap) {
        return number_hash(number);
    }
    if let Some(object) = value.get_as::<Object>(heap) {
        return object.as_ref().get_or_create_identity_hash(heap);
    }
    if let Some(proxy) = value.get_as::<ProxyObject>(heap) {
        return proxy.as_ref().get_or_create_identity_hash(heap);
    }
    if let Some(symbol) = value.get_as::<Symbol>(heap) {
        return symbol.as_ref().get_or_create_identity_hash(heap);
    }
    if let Some(atom) = value.get_as::<Atom>(heap) {
        return atom.as_ref().get_or_create_identity_hash(heap);
    }
    if let Some(range) = value.get_as::<Range>(heap) {
        return range.as_ref().get_or_create_identity_hash(heap);
    }
    if let Some(cvalue) = value.get_as::<CValue>(heap) {
        return cvalue.as_ref().get_or_create_identity_hash(heap);
    }
    if let Some(thread) = value.get_as::<ThreadObject>(heap) {
        return thread.as_ref().get_or_create_identity_hash(heap);
    }
    0
}

pub trait IdentityHash {
    fn identity_hash_slot(&self) -> &AtomicGcSlot<Smi>;

    #[inline]
    fn get_or_create_identity_hash(&self, heap: &Heap) -> u32 {
        let word = self.identity_hash_slot().load_word(heap);
        if word != 0 {
            return Smi::decode(Value::from_bits(word))
                .map(|smi| smi.value() as u32)
                .unwrap_or(0);
        }
        let hash = next_identity_hash();
        let encoded = Smi::new(hash as i64).into_tagged().raw().to_bits();
        match self.identity_hash_slot().compare_exchange_word(0, encoded) {
            Ok(_) => hash,
            Err(old) => Smi::decode(Value::from_bits(old))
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

impl_identity_hash!(
    Object,
    CValue,
    ThreadObject,
    ProxyObject,
    Symbol,
    Atom,
    Range
);

fn next_identity_hash() -> u32 {
    use core::sync::atomic::{AtomicU64, Ordering};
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

fn string_hash(heap: &Heap, string: StringRef<'_>) -> u64 {
    match string {
        StringRef::Flat(s) => s.hash(heap) as u64,
        StringRef::Utf8(s) => s.hash(heap) as u64,
        StringRef::External(s) => s.hash(heap) as u64,
    }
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
fn mix(mut value: u64) -> u32 {
    value ^= value >> 33;
    value = value.wrapping_mul(0xff51_afd7_ed55_8ccd);
    value ^= value >> 33;
    value = value.wrapping_mul(0xc4ce_b9fe_1a85_ec53);
    value ^= value >> 33;
    (value >> 32) as u32
}
