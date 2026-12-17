use crate::{
    DenseString, Dynamic, ExternalString, FixedArrayInit, Float, Handle, HandleScope, Heap,
    HeapObject, HeapRef, Map, MapKind, Object, ObjectInit, Result, StringData, StringRef, Symbol,
    ThreadState, Utf8String, VM, Value, VmError, WellKnown, bail,
};

#[derive(Copy, Clone, PartialEq, Eq)]
pub enum WrapperKind {
    Number,
    Boolean,
    String,
}

impl WrapperKind {
    pub fn classify(heap: &Heap, roots: &WellKnown, v: Value<'_>) -> Option<WrapperKind> {
        if v.is_smi() {
            return Some(WrapperKind::Number);
        }
        if v == roots.true_object.get(heap) || v == roots.false_object.get(heap) {
            return Some(WrapperKind::Boolean);
        }
        let obj = v.as_heap_object()?.with_map(heap);
        if obj.cast::<Float>().is_some() {
            Some(WrapperKind::Number)
        } else if obj.cast::<DenseString>().is_some()
            || obj.cast::<Utf8String>().is_some()
            || obj.cast::<ExternalString>().is_some()
        {
            Some(WrapperKind::String)
        } else {
            None
        }
    }

    pub fn wrapper_map<'a>(self, heap: &'a Heap, roots: &'a WellKnown) -> HeapRef<'a, Map> {
        match self {
            WrapperKind::Number => roots.number_wrapper_map.get(heap),
            WrapperKind::Boolean => roots.boolean_wrapper_map.get(heap),
            WrapperKind::String => roots.string_wrapper_map.get(heap),
        }
    }
}

/// ToPrimitive hint (ES 7.1.1).
#[derive(Copy, Clone, PartialEq, Eq)]
pub enum Hint {
    Default,
    Number,
    String,
}

pub struct Convert;

impl<'h> Value<'h> {
    /// Decode a `Smi` or `Float` using a pre-loaded `float_map` (avoids
    /// chasing `map -> kind` on float arithmetic hot paths).
    #[inline(always)]
    pub fn as_number_with_map(self, heap: &Heap, float_map: HeapRef<'_, Map>) -> Option<f64> {
        if let Some(i) = self.to_i64() {
            return Some(i as f64);
        }
        let obj = self.as_heap_object()?;
        if obj.map(heap) == float_map {
            // Safety: `float_map` is exclusively assigned to `Float` objects.
            let f = unsafe { obj.cast_unchecked::<Float>() };
            Some(f.value)
        } else {
            None
        }
    }

    #[inline(always)]
    pub fn as_number(self, heap: &Heap) -> Option<f64> {
        self.as_number_with_map(heap, heap.known().float_map.get(heap))
    }

    #[inline]
    pub fn is_truthy(self, heap: &Heap) -> bool {
        let known = heap.known();
        if let Some(i) = self.to_i64() {
            return i != 0;
        }
        if self == known.false_object.get_value(heap)
            || self == known.undefined.get_value(heap)
            || self == known.null.get_value(heap)
            || self == known.the_hole.get_value(heap)
        {
            return false;
        }
        if self == known.true_object.get_value(heap) {
            return true;
        }
        if let Some(f) = self.get_as::<Float>(heap) {
            let x = f.value;
            return x != 0.0 && !x.is_nan();
        }
        !self.is_empty_string(heap)
    }

    pub fn to_number(self, heap: &Heap) -> Option<f64> {
        let known = heap.known();
        if let Some(i) = self.to_i64() {
            return Some(i as f64);
        }
        if self == known.undefined.get_value(heap) || self == known.the_hole.get_value(heap) {
            return Some(f64::NAN);
        }
        if self == known.null.get_value(heap) {
            return Some(0.0);
        }
        if self == known.false_object.get_value(heap) {
            return Some(0.0);
        }
        if self == known.true_object.get_value(heap) {
            return Some(1.0);
        }
        if let Some(f) = self.get_as::<Float>(heap) {
            return Some(f.value);
        }
        if let Some(s) = StringRef::try_from(heap, self) {
            if let Some(data) = s.data(heap) {
                return Some(Convert::string_to_number(data).unwrap_or(f64::NAN));
            }
            let units = s.to_units(heap);
            return Some(Convert::string_to_number(StringData::Utf16(&units)).unwrap_or(f64::NAN));
        }
        None
    }

    #[inline]
    pub fn is_primitive(self, heap: &Heap) -> bool {
        let known = heap.known();
        if self.is_smi() {
            return true;
        }
        self == known.undefined.get_value(heap)
            || self == known.null.get_value(heap)
            || self == known.true_object.get_value(heap)
            || self == known.false_object.get_value(heap)
            || self.get_as::<Float>(heap).is_some()
            || StringRef::try_from(heap, self).is_some()
            || self.get_as::<Symbol>(heap).is_some()
    }

    #[inline(always)]
    pub fn is_object(self, heap: &Heap) -> bool {
        let Some(obj) = self.as_heap_object() else {
            return false;
        };
        obj.map(heap).kind().is_receiver()
    }

    #[inline(always)]
    pub fn is_nullish(self, heap: &Heap) -> bool {
        self == heap.known().undefined.get_value(heap) || self == heap.known().null.get_value(heap)
    }

    #[inline]
    pub fn primitive_prototype(self, heap: &'h Heap) -> Option<Value<'h>> {
        let known = heap.known();
        if self.get_as::<Symbol>(heap).is_some() {
            return Some(known.symbol_prototype.get_value(heap));
        }
        Some(match WrapperKind::classify(heap, known, self)? {
            WrapperKind::Number => known.number_prototype.get_value(heap),
            WrapperKind::Boolean => known.boolean_prototype.get_value(heap),
            WrapperKind::String => {
                if self.get_as::<Utf8String>(heap).is_some() {
                    known.utf8_string_map.get(heap).prototype.get_acquire(heap)
                } else {
                    known.string_prototype.get_value(heap)
                }
            }
        })
    }

    pub fn wrapper_value(
        self,
        heap: &'h Heap,
        roots: &WellKnown,
        kind: WrapperKind,
    ) -> Option<Value<'h>> {
        if WrapperKind::classify(heap, roots, self) == Some(kind) {
            return Some(self);
        }
        let obj = self.get_as::<Object>(heap)?;
        let map = obj.map(heap);
        if !map.kind().contains(MapKind::PRIMITIVE_WRAPPER) {
            return None;
        }
        let value = obj.slots(heap).at(heap, 0);
        (WrapperKind::classify(heap, roots, value) == Some(kind)).then_some(value)
    }
}

impl Convert {
    pub fn this_value<'h>(
        vm: &'h VM,
        heap: &'h mut Heap,
        state: &'h ThreadState,
        receiver: Handle<'_, Dynamic>,
    ) -> Result<Value<'h>> {
        state.handle_scope(|scope| {
            let receiver = scope.handle(receiver.get(heap));
            if receiver.get(heap).is_nullish(heap) {
                let global = vm.known().global_object.get_handle(heap, &scope);
                return Ok(global.erase().get(heap));
            }
            if !receiver.get(heap).is_primitive(heap) {
                return Ok(receiver.get(heap));
            }
            let object = Self::to_object(vm, heap, state, &scope, receiver)?;
            Ok(object.erase().get(heap))
        })
    }

    pub fn to_object<'s>(
        vm: &VM,
        heap: &mut Heap,
        state: &ThreadState,
        scope: &'s HandleScope<'_>,
        value: Handle<'_, Dynamic>,
    ) -> Result<Handle<'s, HeapObject>> {
        if value.get(heap).is_nullish(heap) {
            bail!(heap, state, VmError::CannotConvertNullishToObject);
        }
        if !value.get(heap).is_primitive(heap) {
            let obj = value
                .get(heap)
                .as_heap_object()
                .expect("non-primitive values are objects");
            return Ok(scope.handle(obj));
        }
        let known = vm.known();
        let map = if let Some(kind) = WrapperKind::classify(heap, known, value.get(heap)) {
            kind.wrapper_map(heap, known)
        } else if value.get(heap).get_as::<Symbol>(heap).is_some() {
            known.symbol_wrapper_map.get(heap)
        } else {
            // TODO: BigInt and any future primitive wrapper kinds.
            bail!(heap, state, VmError::CannotConvertToObject);
        };
        let map = scope.handle(map);
        let value = scope.handle(value.get(heap));
        let slots = heap.alloc_handle(scope, FixedArrayInit::new(scope.stage(&[value.get(heap)])));
        let object = heap.alloc(ObjectInit::new(map).with_slots(slots));
        Ok(scope.handle(object.upcast()))
    }

    pub fn to_integer_or_infinity(
        vm: &VM,
        heap: &mut Heap,
        state: &ThreadState,
        value: Handle<'_, Dynamic>,
    ) -> Result<f64> {
        let n = Object::to_numeric(vm, heap, state, value)?;
        Ok(if n.is_nan() { 0.0 } else { n.trunc() })
    }

    #[inline(always)]
    pub fn to_absolute_index(
        vm: &VM,
        heap: &mut Heap,
        state: &ThreadState,
        value: Handle<'_, Dynamic>,
        length: u64,
    ) -> Result<f64> {
        let int = Self::to_integer_or_infinity(vm, heap, state, value)?;
        Ok(if int.is_finite() && int < 0.0 {
            length as f64 + int
        } else {
            int
        })
    }

    #[inline(always)]
    pub fn to_clamped_index(
        vm: &VM,
        heap: &mut Heap,
        state: &ThreadState,
        value: Handle<'_, Dynamic>,
        length: u64,
    ) -> Result<f64> {
        let index = Self::to_absolute_index(vm, heap, state, value, length)?;
        Ok(index.clamp(0.0, length as f64))
    }

    /// ES 7.1.6 ToInt32 applied to a number: truncate, reduce mod 2^32,
    /// map the upper half to negatives. NaN and ±∞ are +0.
    pub fn number_to_int32(n: f64) -> i32 {
        if !n.is_finite() {
            return 0;
        }
        let n = n.trunc().rem_euclid(4_294_967_296.0);
        if n >= 2_147_483_648.0 {
            (n - 4_294_967_296.0) as i32
        } else {
            n as i32
        }
    }

    /// ES 7.1.7 ToUint32 applied to a number. NaN and ±∞ are +0.
    pub fn number_to_uint32(n: f64) -> u32 {
        if !n.is_finite() {
            return 0;
        }
        n.trunc().rem_euclid(4_294_967_296.0) as u32
    }

    /// StringNumericLiteral → f64 (ES 7.1.4.1). `None` means NaN (invalid
    /// numeric content); empty or all-whitespace input is +0.
    fn string_to_number(data: StringData<'_>) -> Option<f64> {
        // ES trims the same whitespace set as before the re-encoding;
        // the numeric grammar itself is pure ASCII
        let unit = |i: usize| data.code_unit(i);
        let lo = data.trim_start_index();
        let hi = data.trim_end_index();
        if lo >= hi {
            return Some(0.0);
        }
        let matches = |lit: &[u8]| data.starts_with_at(lo, lit) && lo + lit.len() == hi;
        if matches(b"Infinity") || matches(b"+Infinity") {
            return Some(f64::INFINITY);
        }
        if matches(b"-Infinity") {
            return Some(f64::NEG_INFINITY);
        }
        if matches(b"NaN") {
            return Some(f64::NAN);
        }
        // NonDecimalIntegerLiteral (ES 7.1.4.1): 0x/0o/0b radix prefixes,
        // no sign allowed before them
        if hi - lo >= 2 && unit(lo) == b'0' as u16 {
            let radix = match unit(lo + 1) as u8 {
                b'x' | b'X' => Some(16),
                b'o' | b'O' => Some(8),
                b'b' | b'B' => Some(2),
                _ => None,
            };
            if let Some(radix) = radix {
                let mut acc = 0.0f64;
                for i in lo + 2..hi {
                    let c = char::from_u32(unit(i) as u32)?;
                    let digit = c.to_digit(radix)?;
                    acc = acc * radix as f64 + digit as f64;
                }
                // "0x" with no digits is NaN (empty digit run)
                return (hi - lo > 2).then_some(acc);
            }
        }
        // The whole trimmed text must be one StrDecimalLiteral; Rust's f64
        // parser is more lenient (`inf`, `nan`), so validate the grammar.
        if data.decimal_prefix_end(lo) != Some(hi) {
            return None;
        }
        // any unit above 0x7F cannot participate in a numeric literal
        let bytes: Vec<u8> = (lo..hi)
            .map(|i| u8::try_from(unit(i)).ok())
            .collect::<Option<Vec<u8>>>()?;
        let text = core::str::from_utf8(&bytes).ok()?;
        text.parse::<f64>().ok()
    }

    #[inline(always)]
    pub fn boolean<'h>(heap: &'h Heap, b: bool) -> Value<'h> {
        let known = heap.known();
        if b {
            known.true_object.get_value(heap)
        } else {
            known.false_object.get_value(heap)
        }
    }

    #[inline]
    pub fn is_primitive(heap: &Heap, v: Value<'_>) -> bool {
        v.is_primitive(heap)
    }

    pub fn to_string<'h>(
        _vm: &VM,
        heap: &'h mut Heap,
        state: &ThreadState,
        scope: &HandleScope<'_>,
        v: Handle<'_, Dynamic>,
    ) -> Result<Value<'h>> {
        if let Some(i) = v.get(heap).to_i64() {
            let s = DenseString::from_utf8(heap, scope, &i.to_string());
            return Ok(s.get(heap).erase());
        }

        if StringRef::try_from(heap, v.get(heap)).is_some() {
            if v.get(heap).get_as::<DenseString>(heap).is_some() {
                return Ok(v.get(heap));
            }
            let flat = DenseString::flatten(heap, scope, v).expect("string value flattens");
            return Ok(flat.get(heap).erase());
        }
        let known = heap.known();
        let val = v.get(heap);
        if val == known.undefined.get(heap) {
            return Ok(known.strings.undefined.get(heap).erase());
        }
        if val == known.null.get(heap) {
            return Ok(known.strings.null.get(heap).erase());
        }
        if val == known.true_object.get(heap) {
            return Ok(known.strings.true_.get(heap).erase());
        }
        if val == known.false_object.get(heap) {
            return Ok(known.strings.false_.get(heap).erase());
        }
        if let Some(f) = v.get(heap).get_as::<Float>(heap) {
            let text = Self::number_to_string(f.value);
            let s = DenseString::from_utf8(heap, scope, &text);
            return Ok(s.get(heap).erase());
        }
        bail!(heap, state, VmError::CannotConvertSymbolToString)
    }

    /// ES 6.1.6.1.20 `Number::toString`. Rust's `Display` for `f64` stays
    /// in fixed notation, while ECMAScript switches to exponential form at
    /// `1e21` and below `1e-6`; `LowerExp` supplies the shortest round-trip
    /// digits, which are then laid out using the spec's `n`/`k` rules.
    pub fn number_to_string(x: f64) -> String {
        if x.is_nan() {
            return "NaN".to_string();
        }
        if x == f64::INFINITY {
            return "Infinity".to_string();
        }
        if x == f64::NEG_INFINITY {
            return "-Infinity".to_string();
        }
        // Both +0 and -0 stringify as "0".
        if x == 0.0 {
            return "0".to_string();
        }

        let negative = x.is_sign_negative();
        let scientific = format!("{:e}", x.abs());
        let (mantissa, exponent) = scientific
            .split_once('e')
            .expect("LowerExp always includes an exponent");
        let exponent: i32 = exponent
            .parse()
            .expect("LowerExp exponent is a base-10 integer");
        let mut digits = String::with_capacity(mantissa.len());
        for c in mantissa.chars() {
            if c != '.' {
                digits.push(c);
            }
        }

        let k = digits.len() as i32;
        let n = exponent + 1;
        let mut out = String::with_capacity(digits.len() + 8);
        if negative {
            out.push('-');
        }
        if k <= n && n <= 21 {
            out.push_str(&digits);
            for _ in 0..(n - k) {
                out.push('0');
            }
        } else if 0 < n && n <= 21 {
            let split = n as usize;
            out.push_str(&digits[..split]);
            out.push('.');
            out.push_str(&digits[split..]);
        } else if -6 < n && n <= 0 {
            out.push_str("0.");
            for _ in 0..(-n) {
                out.push('0');
            }
            out.push_str(&digits);
        } else {
            out.push_str(&digits[..1]);
            if k > 1 {
                out.push('.');
                out.push_str(&digits[1..]);
            }
            out.push('e');
            let exponent = n - 1;
            if exponent >= 0 {
                out.push('+');
            }
            out.push_str(&exponent.to_string());
        }
        out
    }
}
