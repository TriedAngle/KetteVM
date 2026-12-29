use crate::{
    Alloc, Dynamic, GcInit, GcSlot, Handle, HandleScope, Header, Heap, HeapRef, InlineArray, Key,
    Map, MapKind, Name, RawCell, RawValue, RefMode, RefTypes, SlotName, Smi, Value, gc_object,
};
use core::{alloc::Layout, cmp::Ordering};
use std::borrow::Cow;

/// A String exotic own key (ES 10.4.3.4 StringGetOwnProperty): `length` or
/// an in-range code-unit index. The one-code-unit value is materialized by
/// the caller that has an allocation scope.
#[derive(Copy, Clone)]
pub enum StringOwn {
    Length(usize),
    Index(usize),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Encoding {
    Latin1,
    Utf16,
    Utf8,
}

#[derive(Clone, Copy)]
pub enum StringData<'a> {
    Latin1(&'a [u8]),
    Utf16(&'a [u16]),
}

/// ES WhiteSpace or LineTerminator (7.2, 7.3).
fn is_trim_whitespace(unit: u16) -> bool {
    if (0x2000..=0x200a).contains(&unit) {
        return true;
    }
    matches!(
        unit,
        0x09 | 0x0a
            | 0x0b
            | 0x0c
            | 0x0d
            | 0x20
            | 0xa0
            | 0x1680
            | 0x2028
            | 0x2029
            | 0x202f
            | 0x205f
            | 0x3000
            | 0xfeff
    )
}

fn is_ascii_digit(unit: u16) -> bool {
    (0x30..=0x39).contains(&unit)
}

impl StringData<'_> {
    pub fn len(&self) -> usize {
        match *self {
            StringData::Latin1(b) => b.len(),
            StringData::Utf16(u) => u.len(),
        }
    }

    /// The payload encoding.
    pub fn encoding(&self) -> Encoding {
        match *self {
            StringData::Latin1(_) => Encoding::Latin1,
            StringData::Utf16(_) => Encoding::Utf16,
        }
    }

    pub fn code_unit(&self, i: usize) -> u16 {
        match *self {
            StringData::Latin1(b) => b[i] as u16,
            StringData::Utf16(u) => u[i],
        }
    }

    pub fn is_compressed(&self) -> bool {
        match *self {
            StringData::Latin1(_) => true,
            StringData::Utf16(u) => u.iter().any(|&c| c > 0xFF),
        }
    }

    /// First index that is not ES WhiteSpace or LineTerminator.
    pub fn trim_start_index(&self) -> usize {
        let mut i = 0;
        while i < self.len() && is_trim_whitespace(self.code_unit(i)) {
            i += 1;
        }
        i
    }

    /// End index (exclusive) of the trailing ES WhiteSpace/LineTerminator run.
    pub fn trim_end_index(&self) -> usize {
        let mut end = self.len();
        while end > 0 && is_trim_whitespace(self.code_unit(end - 1)) {
            end -= 1;
        }
        end
    }

    /// End of the longest `StrDecimalLiteral` prefix starting at `from`, or
    /// `None` when no prefix matches (ES 7.1.4.1).
    pub fn decimal_prefix_end(&self, from: usize) -> Option<usize> {
        let mut i = from;
        if i < self.len() && matches!(self.code_unit(i), 0x2b | 0x2d) {
            i += 1;
        }
        if self.starts_with_at(i, b"Infinity") {
            return Some(i + "Infinity".len());
        }
        let int_start = i;
        while i < self.len() && is_ascii_digit(self.code_unit(i)) {
            i += 1;
        }
        let int_digits = i - int_start;
        let mut frac_digits = 0;
        if i < self.len() && self.code_unit(i) == 0x2e {
            i += 1;
            let frac_start = i;
            while i < self.len() && is_ascii_digit(self.code_unit(i)) {
                i += 1;
            }
            frac_digits = i - frac_start;
        }
        if int_digits == 0 && frac_digits == 0 {
            return None;
        }
        if i < self.len() && matches!(self.code_unit(i), 0x45 | 0x65) {
            let mut end = i + 1;
            if end < self.len() && matches!(self.code_unit(end), 0x2b | 0x2d) {
                end += 1;
            }
            let exp_start = end;
            while end < self.len() && is_ascii_digit(self.code_unit(end)) {
                end += 1;
            }
            // an empty exponent is not part of the literal
            if end > exp_start {
                i = end;
            }
        }
        Some(i)
    }

    pub fn starts_with_at(&self, at: usize, prefix: &[u8]) -> bool {
        at + prefix.len() <= self.len()
            && prefix
                .iter()
                .enumerate()
                .all(|(i, &b)| self.code_unit(at + i) == b as u16)
    }

    pub fn write_units(&self, out: &mut Vec<u16>) {
        match *self {
            StringData::Latin1(b) => out.extend(b.iter().map(|&l| l as u16)),
            StringData::Utf16(u) => out.extend_from_slice(u),
        }
    }

    pub fn to_rust_string(&self) -> String {
        match *self {
            StringData::Latin1(b) => b.iter().map(|&l| l as char).collect(),
            StringData::Utf16(u) => String::from_utf16_lossy(u),
        }
    }
}

impl PartialEq for StringData<'_> {
    fn eq(&self, other: &Self) -> bool {
        if self.len() != other.len() {
            return false;
        }
        match (*self, *other) {
            (StringData::Latin1(a), StringData::Latin1(b)) => a == b,
            (StringData::Utf16(a), StringData::Utf16(b)) => a == b,
            (StringData::Latin1(a), StringData::Utf16(b)) => {
                b.iter().zip(a.iter()).all(|(u, l)| *u == *l as u16)
            }
            (StringData::Utf16(a), StringData::Latin1(b)) => {
                a.iter().zip(b.iter()).all(|(u, l)| *u == *l as u16)
            }
        }
    }
}

impl Eq for StringData<'_> {}

impl Ord for StringData<'_> {
    fn cmp(&self, other: &Self) -> Ordering {
        let n = self.len().min(other.len());
        for i in 0..n {
            let (a, b) = (self.code_unit(i), other.code_unit(i));
            if a != b {
                return a.cmp(&b);
            }
        }
        self.len().cmp(&other.len())
    }
}

impl PartialOrd for StringData<'_> {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl StringData<'_> {
    // TODO: decide on a hash algorithm
    pub fn content_hash(self) -> i64 {
        match self {
            StringData::Latin1(bytes) => string_hash_units(bytes.iter().map(|&b| b as u16)),
            StringData::Utf16(units) => string_hash_units(units.iter().copied()),
        }
    }

    /// Content hash for an already-decoded code-unit sequence.
    pub fn hash_units(units: &[u16]) -> i64 {
        string_hash_units(units.iter().copied())
    }
}

fn find_slice<T: Copy + Eq>(haystack: &[T], needle: &[T]) -> Option<usize> {
    let m = needle.len();
    if m == 0 {
        return Some(0);
    }
    if m > haystack.len() {
        return None;
    }
    if m == 1 {
        return haystack.iter().position(|&c| c == needle[0]);
    }
    let mut lps = vec![0usize; m];
    let mut len = 0usize;
    let mut i = 1usize;
    while i < m {
        if needle[i] == needle[len] {
            len += 1;
            lps[i] = len;
            i += 1;
        } else if len != 0 {
            len = lps[len - 1];
        } else {
            i += 1;
        }
    }
    let mut j = 0usize;
    for (idx, &ch) in haystack.iter().enumerate() {
        while j > 0 && ch != needle[j] {
            j = lps[j - 1];
        }
        if ch == needle[j] {
            j += 1;
            if j == m {
                return Some(idx + 1 - m);
            }
        }
    }
    None
}

fn string_hash_units(units: impl IntoIterator<Item = u16>) -> i64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for unit in units {
        h ^= unit as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    let masked = (h & ((1 << 62) - 1)) as i64;
    if masked == 0 { 1 } else { masked }
}

#[gc_object(layout = self.compute_layout())]
pub struct DenseString {
    pub header: Header,
    /// Lazy content hash over code units; Smi 0 = not yet computed.
    pub hash: GcSlot<Smi>,
    /// Length in UTF-16 code units.
    pub length: Smi,
    /// Inline payload: `length` Latin-1 bytes or UTF-16 code units (immutable after init).
    pub data: [u8; 0],
}

impl<'a> Value<'a> {
    /// Whether the value is the empty string (a non-string is not empty).
    #[inline]
    pub fn is_empty_string(self, heap: &Heap) -> bool {
        StringRef::try_from(heap, self).is_some_and(|s| s.is_empty())
    }
}

#[derive(Clone, Copy)]
pub enum StringRef<'a> {
    Flat(HeapRef<'a, DenseString>),
    Utf8(HeapRef<'a, Utf8String>),
    External(HeapRef<'a, ExternalString>),
}

impl<'a> StringRef<'a> {
    #[inline]
    pub fn try_from(heap: &'a Heap, value: Value<'a>) -> Option<Self> {
        let obj = value.as_heap_object()?.with_map(heap);
        if let Some(s) = obj.cast::<DenseString>() {
            return Some(Self::Flat(s));
        }
        if let Some(s) = obj.cast::<Utf8String>() {
            return Some(Self::Utf8(s));
        }
        if let Some(s) = obj.cast::<ExternalString>() {
            return Some(Self::External(s));
        }
        None
    }

    pub fn from_receiver(heap: &'a Heap, receiver: Value<'a>) -> Option<Self> {
        if let Some(obj) = receiver.as_object(heap)
            && obj.map(heap).kind().contains(MapKind::PRIMITIVE_WRAPPER)
        {
            return Self::try_from(heap, obj.slots.get(heap).at(heap, 0));
        }
        Self::try_from(heap, receiver)
    }

    pub fn len(&self) -> usize {
        match *self {
            Self::Flat(s) => s.len(),
            Self::Utf8(s) => s.unit_len(),
            Self::External(s) => s.unit_len(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn data(&self, heap: &'a Heap) -> Option<StringData<'a>> {
        match *self {
            Self::Flat(s) => Some(s.as_ref().data(heap)),
            _ => None,
        }
    }

    pub fn code_unit(&self, heap: &'a Heap, i: usize) -> u16 {
        match *self {
            Self::Flat(s) => s.code_unit(heap, i),
            Self::Utf8(s) => s.code_unit(heap, i),
            Self::External(s) => s.code_unit(heap, i),
        }
    }

    pub fn to_units(&self, heap: &'a Heap) -> Vec<u16> {
        match *self {
            Self::Flat(s) => {
                let mut units = Vec::with_capacity(s.len());
                s.data(heap).write_units(&mut units);
                units
            }
            Self::Utf8(s) => s.to_units(heap),
            Self::External(s) => s.to_units(heap),
        }
    }

    pub fn to_rust_string(&self, heap: &'a Heap) -> String {
        match *self {
            Self::Flat(s) => s.to_rust_string(heap),
            Self::Utf8(s) => s.to_rust_string(heap),
            Self::External(s) => s.to_rust_string(heap),
        }
    }

    pub fn content_eq(&self, heap: &'a Heap, other: Self) -> bool {
        match (*self, other) {
            (Self::Flat(a), Self::Flat(b)) => a.content_eq(heap, b),
            _ => self.to_units(heap) == other.to_units(heap),
        }
    }

    pub fn cmp(&self, heap: &'a Heap, other: Self) -> Ordering {
        match (*self, other) {
            (Self::Flat(a), Self::Flat(b)) => a.data(heap).cmp(&b.data(heap)),
            _ => self.to_units(heap).cmp(&other.to_units(heap)),
        }
    }

    /// Canonical array-index form: decimal digits, no leading zero, no
    /// overflow past `u32::MAX`-worthy lengths.
    pub fn canonical_index(&self, heap: &'a Heap) -> Option<usize> {
        let len = self.len();
        if len == 0 || len > 10 {
            return None;
        }
        if self.code_unit(heap, 0) == b'0' as u16 {
            return (len == 1).then_some(0);
        }
        let mut n: usize = 0;
        for i in 0..len {
            let c = self.code_unit(heap, i);
            if !(b'0' as u16..=b'9' as u16).contains(&c) {
                return None;
            }
            n = n.checked_mul(10)?.checked_add((c - b'0' as u16) as usize)?;
        }
        Some(n)
    }

    pub fn utf8_bytes(&self, heap: &'a Heap) -> Option<&'a [u8]> {
        match *self {
            Self::Utf8(s) => Some(s.as_ref().bytes(heap)),
            Self::Flat(s) => match s.as_ref().data(heap) {
                StringData::Latin1(bytes) if bytes.is_ascii() => Some(bytes),
                _ => None,
            },
            Self::External(s) => s.as_ref().utf8_bytes(heap),
        }
    }

    pub fn utf8_cow(&self, heap: &'a Heap) -> Cow<'a, [u8]> {
        match self.utf8_bytes(heap) {
            Some(bytes) => Cow::Borrowed(bytes),
            None => Cow::Owned(self.to_rust_string(heap).into_bytes()),
        }
    }

    pub fn find_bytes(&self, heap: &'a Heap, needle: Self, from: usize) -> Option<usize> {
        let hay = self.utf8_cow(heap);
        if from > hay.len() {
            return None;
        }
        let ned = needle.utf8_cow(heap);
        if ned.is_empty() {
            return Some(from);
        }
        let tail = &hay[from..];
        if let (Ok(h), Ok(n)) = (core::str::from_utf8(tail), core::str::from_utf8(&ned)) {
            return h.find(n).map(|i| from + i);
        }
        find_slice(tail, &ned).map(|i| from + i)
    }

    pub fn starts_with_bytes(&self, heap: &'a Heap, prefix: Self, from: usize) -> bool {
        let hay = self.utf8_cow(heap);
        if from > hay.len() {
            return false;
        }
        let pre = prefix.utf8_cow(heap);
        hay[from..].starts_with(&pre)
    }

    pub fn ends_with_bytes(&self, heap: &'a Heap, suffix: Self, end: usize) -> bool {
        let hay = self.utf8_cow(heap);
        let end = end.min(hay.len());
        let suf = suffix.utf8_cow(heap);
        hay[..end].ends_with(&suf)
    }

    pub fn find_units(&self, heap: &'a Heap, needle: Self, from: usize) -> Option<usize> {
        if from > self.len() {
            return None;
        }
        if needle.is_empty() {
            return Some(from);
        }
        let offset = match (self.data(heap), needle.data(heap)) {
            (Some(StringData::Latin1(h)), Some(StringData::Latin1(n))) => find_slice(&h[from..], n),
            // Compressed DenseString invariant: Utf16 always has a unit > 0xFF.
            (Some(StringData::Latin1(_)), Some(StringData::Utf16(_))) => None,
            (Some(StringData::Utf16(h)), Some(StringData::Utf16(n))) => find_slice(&h[from..], n),
            (Some(StringData::Utf16(h)), Some(StringData::Latin1(n))) => {
                let n_units: Vec<u16> = n.iter().map(|&b| b as u16).collect();
                find_slice(&h[from..], &n_units)
            }
            _ => {
                let h = self.to_units(heap);
                let n = needle.to_units(heap);
                find_slice(&h[from..], &n)
            }
        };
        offset.map(|i| from + i)
    }

    pub fn starts_with_units(&self, heap: &'a Heap, prefix: Self, from: usize) -> bool {
        let n = prefix.len();
        if n == 0 {
            return from <= self.len();
        }
        let Some(end) = from.checked_add(n) else {
            return false;
        };
        if end > self.len() {
            return false;
        }
        match (self.data(heap), prefix.data(heap)) {
            (Some(StringData::Latin1(h)), Some(StringData::Latin1(p))) => &h[from..end] == p,
            (Some(StringData::Latin1(_)), Some(StringData::Utf16(_))) => false,
            (Some(StringData::Utf16(h)), Some(StringData::Utf16(p))) => &h[from..end] == p,
            (Some(StringData::Utf16(h)), Some(StringData::Latin1(p))) => h[from..end]
                .iter()
                .zip(p.iter())
                .all(|(&u, &b)| u == b as u16),
            _ => self.to_units(heap)[from..end] == prefix.to_units(heap),
        }
    }

    pub fn ends_with_units(&self, heap: &'a Heap, suffix: Self, end: usize) -> bool {
        let end = end.min(self.len());
        let n = suffix.len();
        if n > end {
            return false;
        }
        self.starts_with_units(heap, suffix, end - n)
    }

    /// Classify `name` as a String exotic own key (ES 10.4.3.4): `length` or
    /// an in-range code-unit index.
    pub fn own_key(&self, heap: &'a Heap, name: Name<'a>) -> Option<StringOwn> {
        if name == heap.known().strings.length.get(heap) {
            return Some(StringOwn::Length(self.len()));
        }
        if matches!(self, Self::Utf8(_)) {
            return None;
        }
        match name.erase().classify_key(heap) {
            Some(Key::Element(i)) if i < self.len() => Some(StringOwn::Index(i)),
            _ => None,
        }
    }

    pub fn index_element<'x>(
        heap: &'x mut Heap,
        scope: &HandleScope<'_>,
        receiver: Handle<'_, Dynamic>,
        key: Handle<'_, SlotName>,
    ) -> Option<Value<'x>> {
        let unit = {
            let heap: &Heap = heap;
            let Some(Key::Element(i)) = key.get(heap).erase().classify_key(heap) else {
                return None;
            };
            let s = StringRef::from_receiver(heap, receiver.get(heap))?;
            if matches!(s, StringRef::Utf8(_)) {
                return None;
            }
            (i < s.len()).then(|| s.code_unit(heap, i))?
        };
        if (unit as usize) < 256 {
            return Some(heap.known().latin1_chars.get(heap).at(heap, unit as usize));
        }
        Some(
            DenseString::from_units(heap, scope, &[unit])
                .get(heap)
                .erase(),
        )
    }
}

impl DenseString {
    pub fn flatten<'s>(
        heap: &mut Heap,
        scope: &'s HandleScope<'_>,
        value: Handle<'_, Dynamic>,
    ) -> Option<Handle<'s, DenseString>> {
        let units = {
            let heap: &Heap = heap;
            StringRef::try_from(heap, value.get(heap))?.to_units(heap)
        };
        Some(DenseString::from_units(heap, scope, &units))
    }

    /// Decode WTF-8 (UTF-8 plus the 3-byte lone-surrogate pattern) into code units.
    pub fn decode_wtf8(bytes: &[u8]) -> Option<Vec<u16>> {
        let mut units = Vec::with_capacity(bytes.len());
        let mut i = 0;
        while i < bytes.len() {
            let b = bytes[i];
            let (width, mut cp): (usize, u32) = match b {
                0x00..=0x7F => (1, b as u32),
                0xC0..=0xDF => (2, (b & 0x1F) as u32),
                0xE0..=0xEF => (3, (b & 0x0F) as u32),
                0xF0..=0xF7 => (4, (b & 0x07) as u32),
                _ => return None,
            };
            if i + width > bytes.len() {
                return None;
            }
            for &cont in &bytes[i + 1..i + width] {
                if cont & 0xC0 != 0x80 {
                    return None;
                }
                cp = (cp << 6) | (cont & 0x3F) as u32;
            }
            i += width;
            match width {
                // BMP scalar or a lone surrogate half: one code unit as-is
                1..=3 => units.push(cp as u16),
                // supplementary scalar: split into its surrogate pair
                _ => {
                    let v = cp.checked_sub(0x1_0000)?;
                    units.push((0xD800 + (v >> 10)) as u16);
                    units.push((0xDC00 + (v & 0x3FF)) as u16);
                }
            }
        }
        Some(units)
    }

    fn data_ptr(&self) -> *const u8 {
        self.data.as_ptr()
    }

    pub fn encoding(&self, heap: &Heap) -> Encoding {
        if self.header.map(heap).kind().contains(MapKind::LATIN1) {
            Encoding::Latin1
        } else {
            Encoding::Utf16
        }
    }

    pub fn data<'s>(&'s self, heap: &Heap) -> StringData<'s> {
        let ptr = self.data_ptr();
        let len = self.len();
        match self.encoding(heap) {
            Encoding::Latin1 => {
                StringData::Latin1(unsafe { core::slice::from_raw_parts(ptr, len) })
            }
            Encoding::Utf16 => {
                StringData::Utf16(unsafe { core::slice::from_raw_parts(ptr.cast::<u16>(), len) })
            }
            Encoding::Utf8 => unreachable!("dense strings never hold UTF-8"),
        }
    }

    pub fn len(&self) -> usize {
        self.length.value() as usize
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn hash(&self, heap: &Heap) -> i64 {
        match self.cached_hash() {
            Some(h) => h,
            None => {
                let h = self.data(heap).content_hash();
                self.hash.set_smi_release(Smi::new(h));
                h
            }
        }
    }

    fn cached_hash(&self) -> Option<i64> {
        let h = self.hash.to_smi_unchecked().value();
        (h != 0).then_some(h)
    }

    pub fn content_eq(&self, heap: &Heap, other: HeapRef<'_, DenseString>) -> bool {
        if let (Some(a), Some(b)) = (self.cached_hash(), other.cached_hash())
            && a != b
        {
            return false;
        }
        self.data(heap) == other.data(heap)
    }

    pub fn code_unit(&self, heap: &Heap, i: usize) -> u16 {
        debug_assert!(i < self.len());
        match self.encoding(heap) {
            Encoding::Latin1 => unsafe { *self.data_ptr().add(i) as u16 },
            Encoding::Utf16 => unsafe { *self.data_ptr().cast::<u16>().add(i) },
            Encoding::Utf8 => unreachable!("dense strings never hold UTF-8"),
        }
    }

    pub fn to_rust_string(&self, heap: &Heap) -> String {
        self.data(heap).to_rust_string()
    }

    pub fn from_units<'s>(
        heap: &mut Heap,
        scope: &'s HandleScope<'_>,
        units: &[u16],
    ) -> Handle<'s, DenseString> {
        if units.iter().all(|&c| c <= 0xFF) {
            let bytes: Vec<u8> = units.iter().map(|&c| c as u8).collect();
            return Self::from_latin1(heap, scope, &bytes);
        }
        Self::from_data(heap, scope, StringData::Utf16(units))
    }

    pub fn from_latin1<'s>(
        heap: &mut Heap,
        scope: &'s HandleScope<'_>,
        bytes: &[u8],
    ) -> Handle<'s, DenseString> {
        Self::from_data(heap, scope, StringData::Latin1(bytes))
    }

    pub fn from_utf8<'s>(
        heap: &mut Heap,
        scope: &'s HandleScope<'_>,
        s: &str,
    ) -> Handle<'s, DenseString> {
        if s.is_ascii() {
            return Self::from_latin1(heap, scope, s.as_bytes());
        }
        let units: Vec<u16> = s.encode_utf16().collect();
        Self::from_units(heap, scope, &units)
    }

    pub fn from_data<'s>(
        heap: &mut Heap,
        scope: &'s HandleScope<'_>,
        data: StringData<'_>,
    ) -> Handle<'s, DenseString> {
        debug_assert!(
            data.is_compressed(),
            "heap strings are always in the compressed encoding"
        );
        heap.alloc_handle(scope, DenseStringInit { data, hash: 0 })
    }

    fn compute_layout(&self) -> Layout {
        let map_word = RawValue::from_bits(
            self.header
                .map
                .as_raw()
                .load_atomic(core::sync::atomic::Ordering::Acquire),
        );
        let map = unsafe { &*(map_word.raw_addr() as *const Map) };
        let values = if map.kind().contains(MapKind::LATIN1) {
            Layout::array::<u8>(self.len() + 1).expect("string layout")
        } else {
            Layout::array::<u16>(self.len() + 1).expect("string layout")
        };
        Layout::new::<Self>()
            .extend(values)
            .expect("string layout")
            .0
    }

    pub fn concat<'s>(
        heap: &mut Heap,
        scope: &'s HandleScope<'_>,
        a: Handle<'_, Dynamic>,
        b: Handle<'_, Dynamic>,
    ) -> Handle<'s, DenseString> {
        let sa = StringRef::try_from(heap, a.get(heap)).expect("concat operand must be a string");
        let sb = StringRef::try_from(heap, b.get(heap)).expect("concat operand must be a string");
        let mut units = Vec::with_capacity(sa.len() + sb.len());
        let mut push = |s: StringRef<'_>| {
            if let Some(data) = s.data(heap) {
                data.write_units(&mut units);
            } else {
                units.extend(s.to_units(heap));
            }
        };
        push(sa);
        push(sb);
        Self::from_units(heap, scope, &units)
    }
}

pub struct DenseStringInit<'a> {
    pub data: StringData<'a>,
    pub hash: i64,
}

impl<M> GcInit<M> for DenseStringInit<'_> {
    type Target = DenseString;

    fn layout(&self) -> Layout {
        let values = match self.data {
            StringData::Latin1(b) => Layout::array::<u8>(b.len() + 1).expect("string layout"),
            StringData::Utf16(u) => Layout::array::<u16>(u.len() + 1).expect("string layout"),
        };
        Layout::new::<DenseString>()
            .extend(values)
            .expect("string layout")
            .0
    }

    fn init<'h, const YOUNG: bool>(self, dst: &mut Alloc<'_, DenseString>, heap: &'h Heap)
    where
        M: RefMode<'h>,
    {
        debug_assert!(
            self.data.is_compressed(),
            "heap strings are always in the compressed encoding"
        );
        let map = match self.data.encoding() {
            Encoding::Latin1 => heap.known().dense_latin1_string_map.get(heap),
            Encoding::Utf16 => heap.known().dense_utf16_string_map.get(heap),
            Encoding::Utf8 => unreachable!("dense strings never hold UTF-8"),
        };
        dst.header.map.init_value(map);
        dst.hash.set_smi(Smi::new(self.hash));
        dst.length = Smi::new(self.data.len() as i64);
        match self.data {
            StringData::Latin1(b) => dst.init_tail_bytes(|o| &mut o.data, b, 1),
            StringData::Utf16(u) => {
                // Safety: `u16` has no padding bytes and `u` is a valid initialized slice.
                let bytes = unsafe {
                    core::slice::from_raw_parts(u.as_ptr().cast::<u8>(), core::mem::size_of_val(u))
                };
                dst.init_tail_bytes(|o| &mut o.data, bytes, 2);
            }
        }
    }
}

#[gc_object(layout = Self::layout_for(self.byte_len()))]
pub struct Utf8String {
    pub header: Header,
    pub hash: GcSlot<Smi>,
    pub unit_len: Smi,
    pub data: InlineArray<u8>,
}

impl Utf8String {
    pub fn unit_len(&self) -> usize {
        self.unit_len.value() as usize
    }

    pub fn byte_len(&self) -> usize {
        self.data.len()
    }

    pub fn bytes<'s>(&'s self, _heap: &Heap) -> &'s [u8] {
        self.data.as_slice()
    }

    pub fn code_unit(&self, heap: &Heap, i: usize) -> u16 {
        debug_assert!(i < self.unit_len());
        let text = core::str::from_utf8(self.bytes(heap)).expect("Utf8String holds valid UTF-8");
        let mut unit = 0;
        let mut buf = [0u16; 2];
        for ch in text.chars() {
            for &u in ch.encode_utf16(&mut buf).iter() {
                if unit == i {
                    return u;
                }
                unit += 1;
            }
        }
        unreachable!("code unit index out of range")
    }

    pub fn to_units(&self, heap: &Heap) -> Vec<u16> {
        core::str::from_utf8(self.bytes(heap))
            .expect("Utf8String holds valid UTF-8")
            .encode_utf16()
            .collect()
    }

    pub fn to_rust_string(&self, heap: &Heap) -> String {
        core::str::from_utf8(self.bytes(heap))
            .expect("Utf8String holds valid UTF-8")
            .to_string()
    }

    pub fn hash(&self, heap: &Heap) -> i64 {
        let cached = self.hash.to_smi_unchecked().value();
        if cached != 0 {
            return cached;
        }
        let text = core::str::from_utf8(self.bytes(heap)).expect("Utf8String holds valid UTF-8");
        let hash = string_hash_units(text.encode_utf16());
        self.hash.set_smi_release(Smi::new(hash));
        hash
    }

    pub fn layout_for(byte_len: usize) -> Layout {
        InlineArray::<u8>::layout_for::<Self>(byte_len + 1)
    }

    pub fn from_str<'s>(
        heap: &mut Heap,
        scope: &'s HandleScope<'_>,
        text: &str,
    ) -> Handle<'s, Utf8String> {
        heap.alloc_handle(
            scope,
            Utf8StringInit {
                bytes: text.as_bytes(),
                hash: 0,
            },
        )
    }

    pub fn from_bytes<'s>(
        heap: &mut Heap,
        scope: &'s HandleScope<'_>,
        bytes: &[u8],
    ) -> Option<Handle<'s, Utf8String>> {
        core::str::from_utf8(bytes).ok()?;
        Some(heap.alloc_handle(scope, Utf8StringInit { bytes, hash: 0 }))
    }
}

pub struct Utf8StringInit<'a> {
    pub bytes: &'a [u8],
    pub hash: i64,
}

impl<M> GcInit<M> for Utf8StringInit<'_> {
    type Target = Utf8String;

    fn layout(&self) -> Layout {
        Utf8String::layout_for(self.bytes.len())
    }

    fn init<'h, const YOUNG: bool>(self, dst: &mut Alloc<'_, Utf8String>, heap: &'h Heap)
    where
        M: RefMode<'h>,
    {
        let text = core::str::from_utf8(self.bytes).expect("Utf8String init requires valid UTF-8");
        dst.header
            .map
            .init_value(heap.known().utf8_string_map.get(heap));
        dst.hash.set_smi(Smi::new(self.hash));
        dst.unit_len = Smi::new(text.encode_utf16().count() as i64);
        dst.init_inline_copy_nul(|o| &mut o.data, self.bytes);
    }
}

pub struct ExternalStringInit<M: RefTypes> {
    pub address: usize,
    pub len: usize,
    pub unit_len: usize,
    pub encoding: Encoding,
    pub owner: Option<M::Ref<Dynamic>>,
}

#[gc_object]
pub struct ExternalString {
    pub header: Header,
    pub hash: GcSlot<Smi>,
    pub unit_len: Smi,
    pub len: Smi,
    pub address: RawCell,
    pub owner: GcSlot<Option<Dynamic>>,
}

impl ExternalString {
    pub fn unit_len(&self) -> usize {
        self.unit_len.value() as usize
    }

    pub fn len(&self) -> usize {
        self.len.value() as usize
    }

    pub fn address(&self, _heap: &Heap) -> usize {
        self.address.load() as usize
    }

    pub fn encoding(&self, heap: &Heap) -> Encoding {
        let kind = self.header.map(heap).kind();
        if kind.contains(MapKind::LATIN1) {
            Encoding::Latin1
        } else if kind.contains(MapKind::UTF8) {
            Encoding::Utf8
        } else {
            Encoding::Utf16
        }
    }

    /// The Latin-1/UTF-8 payload bytes, excluding the terminator.
    pub fn bytes<'s>(&'s self, heap: &Heap) -> &'s [u8] {
        let len = self.len();
        if len == 0 {
            return &[];
        }
        let address = self.address(heap);
        debug_assert!(address != 0, "external string without storage");
        // Safety: the owner keeps `address` live and the C string is
        // NUL-terminated; `len` was measured when the string was created.
        unsafe { core::slice::from_raw_parts(address as *const u8, len) }
    }

    /// The UTF-16 payload, excluding the terminator.
    pub fn units<'s>(&'s self, heap: &Heap) -> &'s [u16] {
        let len = self.len();
        if len == 0 {
            return &[];
        }
        let address = self.address(heap);
        debug_assert!(address != 0, "external string without storage");
        // Safety: same invariant as `bytes`; UTF-16 payloads are aligned.
        unsafe { core::slice::from_raw_parts(address as *const u16, len) }
    }

    pub fn code_unit(&self, heap: &Heap, i: usize) -> u16 {
        debug_assert!(i < self.unit_len());
        match self.encoding(heap) {
            Encoding::Latin1 => self.bytes(heap)[i] as u16,
            Encoding::Utf16 => self.units(heap)[i],
            Encoding::Utf8 => {
                let text = core::str::from_utf8(self.bytes(heap))
                    .expect("external UTF-8 string holds valid UTF-8");
                let mut unit = 0;
                let mut buf = [0u16; 2];
                for ch in text.chars() {
                    for &u in ch.encode_utf16(&mut buf).iter() {
                        if unit == i {
                            return u;
                        }
                        unit += 1;
                    }
                }
                unreachable!("code unit index out of range")
            }
        }
    }

    pub fn to_units(&self, heap: &Heap) -> Vec<u16> {
        match self.encoding(heap) {
            Encoding::Latin1 => self.bytes(heap).iter().map(|&b| b as u16).collect(),
            Encoding::Utf16 => self.units(heap).to_vec(),
            Encoding::Utf8 => core::str::from_utf8(self.bytes(heap))
                .expect("external UTF-8 string holds valid UTF-8")
                .encode_utf16()
                .collect(),
        }
    }

    pub fn to_rust_string(&self, heap: &Heap) -> String {
        match self.encoding(heap) {
            Encoding::Latin1 => self.bytes(heap).iter().map(|&b| b as char).collect(),
            Encoding::Utf16 => String::from_utf16_lossy(self.units(heap)),
            Encoding::Utf8 => String::from_utf8_lossy(self.bytes(heap)).into_owned(),
        }
    }

    /// Payload bytes when the encoding is UTF-8 or ASCII-only Latin-1.
    pub fn utf8_bytes<'s>(&'s self, heap: &Heap) -> Option<&'s [u8]> {
        match self.encoding(heap) {
            Encoding::Utf8 => Some(self.bytes(heap)),
            Encoding::Latin1 => {
                let bytes = self.bytes(heap);
                bytes.is_ascii().then_some(bytes)
            }
            Encoding::Utf16 => None,
        }
    }

    pub fn hash(&self, heap: &Heap) -> i64 {
        let cached = self.hash.to_smi_unchecked().value();
        if cached != 0 {
            return cached;
        }
        let hash = StringData::hash_units(&self.to_units(heap));
        self.hash.set_smi_release(Smi::new(hash));
        hash
    }
}

impl<M: RefTypes> GcInit<M> for ExternalStringInit<M> {
    type Target = ExternalString;

    fn init<'h, const YOUNG: bool>(self, dst: &mut Alloc<'_, ExternalString>, heap: &'h Heap)
    where
        M: RefMode<'h>,
    {
        let map = match self.encoding {
            Encoding::Latin1 => heap.known().external_latin1_string_map.get(heap),
            Encoding::Utf16 => heap.known().external_utf16_string_map.get(heap),
            Encoding::Utf8 => heap.known().external_utf8_string_map.get(heap),
        };
        dst.header.map.init_value(map);
        dst.hash.set_smi(Smi::new(0));
        dst.unit_len = Smi::new(self.unit_len as i64);
        dst.len = Smi::new(self.len as i64);
        dst.address.store_raw(self.address as u64);
        dst.owner
            .write_init::<YOUNG>(heap, &*dst, self.owner.map(|v| M::get(v, heap)));
    }
}
