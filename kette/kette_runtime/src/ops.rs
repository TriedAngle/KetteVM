use crate::bit_array::BitArray;
use crate::bitops;
use vm_core::{
    Args, Atom, CallInfo, Dynamic, Float, Handle, HandleScope, Heap, HostCtx, Object, Ref, Result,
    Smi, StringRef, ThreadState, Tuple, Utf8String, VM, Value, VmError, bail,
};

fn string_bytes(heap: &vm_core::Heap, value: Value<'_>) -> Option<Vec<u8>> {
    let string = StringRef::try_from(heap, value)?;
    if let Some(bytes) = string.utf8_bytes(heap) {
        Some(bytes.to_vec())
    } else {
        Some(string.to_rust_string(heap).into_bytes())
    }
}

fn strings_equal(heap: &vm_core::Heap, a: StringRef<'_>, b: StringRef<'_>) -> bool {
    if let (Some(a), Some(b)) = (a.utf8_bytes(heap), b.utf8_bytes(heap)) {
        return a == b;
    }
    a.to_units(heap) == b.to_units(heap)
}

fn number(value: Value<'_>, heap: &vm_core::Heap) -> Option<f64> {
    value.to_number(heap)
}

fn integer(value: Value<'_>, heap: &vm_core::Heap) -> Option<i64> {
    value
        .to_i64()
        .or_else(|| value.to_number(heap).map(|number| number as i64))
}

fn checked<'a>(
    value: i64,
    heap: &'a mut vm_core::Heap,
    state: &'a vm_core::ThreadState,
) -> vm_core::Result<Value<'a>> {
    if Smi::in_range(value) {
        Ok(Smi::new(value).into_value())
    } else {
        bail!(heap, state, VmError::IntegerOverflow)
    }
}

fn boolean<'a>(heap: &'a vm_core::Heap, value: bool) -> Value<'a> {
    if value {
        heap.known().true_object.get(heap).erase()
    } else {
        heap.known().false_object.get(heap).erase()
    }
}

/// Primitive equality with no coercion: nullish matches nullish, numbers
/// compare numerically across Smi/Float, strings by contents, everything
/// else by identity.
pub fn equals(heap: &vm_core::Heap, a: Value<'_>, b: Value<'_>) -> bool {
    if a.is_nullish(heap) && b.is_nullish(heap) {
        return true;
    }
    if let (Some(a), Some(b)) = (a.cast::<BitArray>(heap), b.cast::<BitArray>(heap)) {
        return bitops::equals(heap, a, b);
    }
    if let (Some(a), Some(b)) = (a.cast::<Tuple>(heap), b.cast::<Tuple>(heap)) {
        if a.len() != b.len() {
            return false;
        }
        for i in 0..a.len() {
            if !equals(heap, a.at(heap, i), b.at(heap, i)) {
                return false;
            }
        }
        return true;
    }
    if let (Some(x), Some(y)) = (a.to_i64(), b.to_i64()) {
        return x == y;
    }
    if let (Some(x), Some(y)) = (a.as_number(heap), b.as_number(heap)) {
        return x == y;
    }
    if let (Some(x), Some(y)) = (StringRef::try_from(heap, a), StringRef::try_from(heap, b)) {
        return strings_equal(heap, x, y);
    }
    a == b
}

macro_rules! numeric_binary {
    ($name:ident, $body:expr) => {
        pub fn $name<'a>(
            ctx: HostCtx<'a>,
            call: CallInfo<'_>,
            args: Args,
        ) -> vm_core::Result<Value<'a>> {
            let HostCtx { heap, state, .. } = ctx;
            let (Some(a), Some(b)) = (
                number(call.receiver.get(heap), heap),
                number(args.get(heap, 0), heap),
            ) else {
                bail!(heap, state, VmError::InvalidOperandType)
            };
            let op: fn(f64, f64) -> f64 = $body;
            let result = op(a, b);
            Ok(Float::from_f64(heap, result))
        }
    };
}

macro_rules! numeric_unary {
    ($name:ident, $body:expr) => {
        pub fn $name<'a>(
            ctx: HostCtx<'a>,
            call: CallInfo<'_>,
            _args: Args,
        ) -> vm_core::Result<Value<'a>> {
            let HostCtx { heap, state, .. } = ctx;
            let Some(a) = number(call.receiver.get(heap), heap) else {
                bail!(heap, state, VmError::InvalidOperandType)
            };
            let op: fn(f64) -> f64 = $body;
            Ok(Float::from_f64(heap, op(a)))
        }
    };
}

macro_rules! numeric_integral {
    ($name:ident, $body:expr) => {
        pub fn $name<'a>(
            ctx: HostCtx<'a>,
            call: CallInfo<'_>,
            _args: Args,
        ) -> vm_core::Result<Value<'a>> {
            let HostCtx { heap, state, .. } = ctx;
            let receiver = call.receiver.get(heap);
            let smi = receiver.smi_bits();
            if let Some(bits) = smi {
                return Ok(Value::from_smi_bits(bits));
            }
            let Some(a) = number(receiver, heap) else {
                bail!(heap, state, VmError::InvalidOperandType)
            };
            let op: fn(f64) -> f64 = $body;
            Ok(Float::from_f64(heap, op(a)))
        }
    };
}

fn round_number(value: f64) -> f64 {
    if value.is_nan() || value.is_infinite() || value == 0.0 {
        value
    } else if (-0.5..0.0).contains(&value) {
        -0.0
    } else {
        (value + 0.5).floor()
    }
}

numeric_unary!(round, round_number);
numeric_unary!(sin, |a| a.sin());
numeric_unary!(cos, |a| a.cos());
numeric_unary!(tan, |a| a.tan());
numeric_unary!(asin, |a| a.asin());
numeric_unary!(acos, |a| a.acos());
numeric_unary!(atan, |a| a.atan());
numeric_unary!(sqrt, |a| a.sqrt());
numeric_unary!(log, |a| a.ln());
numeric_integral!(floor, |a| a.floor());
numeric_integral!(ceil, |a| a.ceil());
numeric_integral!(trunc, |a| a.trunc());
numeric_unary!(abs, |a| a.abs());

numeric_binary!(number_add, |a, b| a + b);
numeric_binary!(number_mul, |a, b| a * b);
numeric_binary!(number_div, |a, b| a / b);
numeric_binary!(number_rem, |a, b| a % b);
numeric_binary!(atan2, |a, b| a.atan2(b));
numeric_binary!(pow, |a, b| a.powf(b));
numeric_binary!(min, |a, b| a.min(b));
numeric_binary!(max, |a, b| a.max(b));

macro_rules! numeric_compare {
    ($name:ident, $body:expr) => {
        pub fn $name<'a>(
            ctx: HostCtx<'a>,
            call: CallInfo<'_>,
            args: Args,
        ) -> vm_core::Result<Value<'a>> {
            let HostCtx { heap, state, .. } = ctx;
            let (Some(a), Some(b)) = (
                number(call.receiver.get(heap), heap),
                number(args.get(heap, 0), heap),
            ) else {
                bail!(heap, state, VmError::InvalidOperandType)
            };
            let op: fn(f64, f64) -> bool = $body;
            Ok(boolean(heap, op(a, b)))
        }
    };
}

numeric_compare!(number_lt, |a, b| a < b);
numeric_compare!(number_lte, |a, b| a <= b);
numeric_compare!(number_gt, |a, b| a > b);
numeric_compare!(number_gte, |a, b| a >= b);

/// `-x` (no argument) and `x - y` share the method name.
pub fn number_sub<'a>(
    ctx: HostCtx<'a>,
    call: CallInfo<'_>,
    args: Args,
) -> vm_core::Result<Value<'a>> {
    let HostCtx { heap, state, .. } = ctx;
    let receiver = call.receiver.get(heap);
    if args.is_empty() {
        if let Some(i) = receiver.to_i64() {
            return checked(i.checked_neg().unwrap_or(i64::MAX), heap, state);
        }
        let Some(a) = number(receiver, heap) else {
            bail!(heap, state, VmError::InvalidOperandType)
        };
        Ok(Float::from_f64(heap, -a))
    } else {
        let (Some(a), Some(b)) = (number(receiver, heap), number(args.get(heap, 0), heap)) else {
            bail!(heap, state, VmError::InvalidOperandType)
        };
        Ok(Float::from_f64(heap, a - b))
    }
}

macro_rules! integer_binary {
    ($name:ident, $body:expr) => {
        pub fn $name<'a>(
            ctx: HostCtx<'a>,
            call: CallInfo<'_>,
            args: Args,
        ) -> vm_core::Result<Value<'a>> {
            let HostCtx { heap, state, .. } = ctx;
            let a = integer(call.receiver.get(heap), heap);
            let b = integer(args.get(heap, 0), heap);
            let (Some(a), Some(b)) = (a, b) else {
                bail!(heap, state, VmError::InvalidOperandType)
            };
            let op: fn(i64, i64) -> i64 = $body;
            checked(op(a, b), heap, state)
        }
    };
}

integer_binary!(number_band, |a, b| a & b);
integer_binary!(number_bor, |a, b| a | b);
integer_binary!(number_bxor, |a, b| a ^ b);

fn shift_left<'a>(
    value: i64,
    count: i64,
    heap: &'a mut vm_core::Heap,
    state: &'a vm_core::ThreadState,
) -> vm_core::Result<Value<'a>> {
    if count < 0 {
        return shift_right(value, count.saturating_neg(), heap, state);
    }
    if count >= 63 {
        return if value == 0 {
            Ok(Smi::new(0).into_value())
        } else {
            bail!(heap, state, VmError::IntegerOverflow)
        };
    }
    let result = (value as i128) << (count as u32);
    if result < Smi::MIN as i128 || result > Smi::MAX as i128 {
        bail!(heap, state, VmError::IntegerOverflow)
    }
    Ok(Smi::new(result as i64).into_value())
}

fn shift_right<'a>(
    value: i64,
    count: i64,
    heap: &'a mut vm_core::Heap,
    state: &'a vm_core::ThreadState,
) -> vm_core::Result<Value<'a>> {
    if count < 0 {
        return shift_left(value, count.saturating_neg(), heap, state);
    }
    if count >= 64 {
        return Ok(Smi::new(if value < 0 { -1 } else { 0 }).into_value());
    }
    Ok(Smi::new(value >> count).into_value())
}

pub fn number_shift_left<'a>(
    ctx: HostCtx<'a>,
    call: CallInfo<'_>,
    args: Args,
) -> vm_core::Result<Value<'a>> {
    let HostCtx { heap, state, .. } = ctx;
    let (Some(value), Some(count)) = (
        integer(call.receiver.get(heap), heap),
        integer(args.get(heap, 0), heap),
    ) else {
        bail!(heap, state, VmError::InvalidOperandType)
    };
    shift_left(value, count, heap, state)
}

pub fn number_shift_right<'a>(
    ctx: HostCtx<'a>,
    call: CallInfo<'_>,
    args: Args,
) -> vm_core::Result<Value<'a>> {
    let HostCtx { heap, state, .. } = ctx;
    let (Some(value), Some(count)) = (
        integer(call.receiver.get(heap), heap),
        integer(args.get(heap, 0), heap),
    ) else {
        bail!(heap, state, VmError::InvalidOperandType)
    };
    shift_right(value, count, heap, state)
}

pub fn number_bnot<'a>(
    ctx: HostCtx<'a>,
    call: CallInfo<'_>,
    _args: Args,
) -> vm_core::Result<Value<'a>> {
    let HostCtx { heap, state, .. } = ctx;
    match integer(call.receiver.get(heap), heap) {
        Some(value) => Ok(Smi::new(!value).into_value()),
        None => bail!(heap, state, VmError::InvalidOperandType),
    }
}

pub fn value_to_bytes(
    vm: &VM,
    heap: &mut Heap,
    state: &ThreadState,
    scope: &HandleScope<'_>,
    value: Handle<'_, Dynamic>,
) -> Result<Vec<u8>> {
    if let Some(bytes) = string_bytes(heap, value.get(heap)) {
        return Ok(bytes);
    }
    if let Some(atom) = value.get(heap).cast::<Atom>(heap) {
        let mut out = b":".to_vec();
        out.extend_from_slice(atom.name(heap).to_rust_string(heap).as_bytes());
        return Ok(out);
    }
    if value.get(heap).cast::<Ref>(heap).is_some() {
        return Ok(b"<ref>".to_vec());
    }
    if let Some(tuple) = value.get(heap).cast::<Tuple>(heap) {
        let len = tuple.len();
        let mut out = b"(".to_vec();
        for i in 0..len {
            if i > 0 {
                out.extend_from_slice(b", ");
            }
            let elem = scope.handle(value.get(heap).cast::<Tuple>(heap).unwrap().at(heap, i));
            out.extend_from_slice(&value_to_bytes(vm, heap, state, scope, elem)?);
        }
        if len == 1 {
            out.push(b',');
        }
        out.push(b')');
        return Ok(out);
    }
    let text = scope.handle(Object::to_string(vm, heap, state, value)?);
    Ok(string_bytes(heap, text.get(heap)).unwrap_or_default())
}

/// `String + value`: stringifies the right operand and concatenates.
pub fn string_add<'a>(
    ctx: HostCtx<'a>,
    call: CallInfo<'_>,
    args: Args,
) -> vm_core::Result<Value<'a>> {
    let HostCtx {
        vm, heap, state, ..
    } = ctx;
    state.handle_scope(|scope| {
        let mut bytes = value_to_bytes(vm, heap, state, &scope, call.receiver.clone())?;
        let mut right = value_to_bytes(vm, heap, state, &scope, args.get_handle(heap, 0))?;
        bytes.append(&mut right);
        Ok(match Utf8String::from_bytes(heap, &scope, &bytes) {
            Some(text) => text.get(heap).erase(),
            None => Utf8String::from_str(heap, &scope, "").get(heap).erase(),
        })
    })
}

macro_rules! string_compare {
    ($name:ident, $body:expr) => {
        pub fn $name<'a>(
            ctx: HostCtx<'a>,
            call: CallInfo<'_>,
            args: Args,
        ) -> vm_core::Result<Value<'a>> {
            let HostCtx { heap, state, .. } = ctx;
            let a = StringRef::try_from(heap, call.receiver.get(heap));
            let b = StringRef::try_from(heap, args.get(heap, 0));
            let (Some(a), Some(b)) = (a, b) else {
                bail!(heap, state, VmError::InvalidOperandType)
            };
            let op: fn(&str, &str) -> bool = $body;
            let result = match (a.utf8_bytes(heap), b.utf8_bytes(heap)) {
                (Some(x), Some(y)) => match (core::str::from_utf8(x), core::str::from_utf8(y)) {
                    (Ok(x), Ok(y)) => op(x, y),
                    _ => false,
                },
                _ => op(&a.to_rust_string(heap), &b.to_rust_string(heap)),
            };
            Ok(boolean(heap, result))
        }
    };
}

string_compare!(string_lt, |a, b| a < b);
string_compare!(string_lte, |a, b| a <= b);
string_compare!(string_gt, |a, b| a > b);
string_compare!(string_gte, |a, b| a >= b);

pub fn any_eq<'a>(ctx: HostCtx<'a>, call: CallInfo<'_>, args: Args) -> vm_core::Result<Value<'a>> {
    let HostCtx { heap, .. } = ctx;
    Ok(boolean(
        heap,
        equals(heap, call.receiver.get(heap), args.get(heap, 0)),
    ))
}

pub fn any_ne<'a>(ctx: HostCtx<'a>, call: CallInfo<'_>, args: Args) -> vm_core::Result<Value<'a>> {
    let HostCtx { heap, .. } = ctx;
    Ok(boolean(
        heap,
        !equals(heap, call.receiver.get(heap), args.get(heap, 0)),
    ))
}

pub fn any_not<'a>(
    ctx: HostCtx<'a>,
    call: CallInfo<'_>,
    _args: Args,
) -> vm_core::Result<Value<'a>> {
    let HostCtx { heap, .. } = ctx;
    Ok(boolean(heap, !call.receiver.get(heap).is_truthy(heap)))
}
