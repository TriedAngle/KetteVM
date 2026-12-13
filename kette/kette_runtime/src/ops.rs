use crate::bitops;
use vm_core::{
    Args, CallInfo, Convert, HostCtx, Smi, StringRef, Tagged, Utf8String, Value, VmError, bail,
};

fn string_bytes(heap: &vm_core::Heap, value: Tagged<'_, Value>) -> Option<Vec<u8>> {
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

fn number(value: Tagged<'_, Value>, heap: &vm_core::Heap) -> Option<f64> {
    value.to_number(heap)
}

fn integer(value: Tagged<'_, Value>, heap: &vm_core::Heap) -> Option<i64> {
    value
        .to_i64()
        .or_else(|| value.to_number(heap).map(|number| number as i64))
}

fn checked<'a>(
    value: i64,
    heap: &'a mut vm_core::Heap,
    state: &'a vm_core::ThreadState,
) -> vm_core::Result<Tagged<'a, Value>> {
    if Smi::in_range(value) {
        Ok(Smi::new(value).into_tagged())
    } else {
        bail!(heap, state, VmError::IntegerOverflow)
    }
}

fn boolean<'a>(heap: &'a vm_core::Heap, value: bool) -> Tagged<'a, Value> {
    if value {
        heap.known().true_object.get(heap).erase()
    } else {
        heap.known().false_object.get(heap).erase()
    }
}

/// Primitive equality with no coercion: nullish matches nullish, numbers
/// compare numerically across Smi/Float, strings by contents, everything
/// else by identity.
fn equals(heap: &vm_core::Heap, a: Tagged<'_, Value>, b: Tagged<'_, Value>) -> bool {
    if a.is_nullish(heap) && b.is_nullish(heap) {
        return true;
    }
    if let (Some(a), Some(b)) = (
        a.get_as::<vm_core::BitArray>(heap),
        b.get_as::<vm_core::BitArray>(heap),
    ) {
        return bitops::equals(heap, a, b);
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
        ) -> vm_core::Result<Tagged<'a, Value>> {
            let HostCtx { heap, state, .. } = ctx;
            let (Some(a), Some(b)) = (
                number(call.receiver.as_tagged(heap), heap),
                number(args.get(heap, 0), heap),
            ) else {
                bail!(heap, state, VmError::InvalidOperandType)
            };
            let op: fn(f64, f64) -> f64 = $body;
            let result = op(a, b);
            Ok(heap.new_number(result))
        }
    };
}

macro_rules! numeric_unary {
    ($name:ident, $body:expr) => {
        pub fn $name<'a>(
            ctx: HostCtx<'a>,
            call: CallInfo<'_>,
            _args: Args,
        ) -> vm_core::Result<Tagged<'a, Value>> {
            let HostCtx { heap, state, .. } = ctx;
            let Some(a) = number(call.receiver.as_tagged(heap), heap) else {
                bail!(heap, state, VmError::InvalidOperandType)
            };
            let op: fn(f64) -> f64 = $body;
            Ok(heap.new_number(op(a)))
        }
    };
}

macro_rules! numeric_integral {
    ($name:ident, $body:expr) => {
        pub fn $name<'a>(
            ctx: HostCtx<'a>,
            call: CallInfo<'_>,
            _args: Args,
        ) -> vm_core::Result<Tagged<'a, Value>> {
            let HostCtx { heap, state, .. } = ctx;
            let receiver = call.receiver.as_tagged(heap);
            let smi = receiver.smi_bits();
            if let Some(bits) = smi {
                return Ok(Tagged::from_smi_bits(bits).erase());
            }
            let Some(a) = number(receiver, heap) else {
                bail!(heap, state, VmError::InvalidOperandType)
            };
            let op: fn(f64) -> f64 = $body;
            Ok(heap.new_number(op(a)))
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
        ) -> vm_core::Result<Tagged<'a, Value>> {
            let HostCtx { heap, state, .. } = ctx;
            let (Some(a), Some(b)) = (
                number(call.receiver.as_tagged(heap), heap),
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
) -> vm_core::Result<Tagged<'a, Value>> {
    let HostCtx { heap, state, .. } = ctx;
    let receiver = call.receiver.as_tagged(heap);
    if args.is_empty() {
        if let Some(i) = receiver.to_i64() {
            return checked(i.checked_neg().unwrap_or(i64::MAX), heap, state);
        }
        let Some(a) = number(receiver, heap) else {
            bail!(heap, state, VmError::InvalidOperandType)
        };
        Ok(heap.new_number(-a))
    } else {
        let (Some(a), Some(b)) = (number(receiver, heap), number(args.get(heap, 0), heap)) else {
            bail!(heap, state, VmError::InvalidOperandType)
        };
        Ok(heap.new_number(a - b))
    }
}

macro_rules! integer_binary {
    ($name:ident, $body:expr) => {
        pub fn $name<'a>(
            ctx: HostCtx<'a>,
            call: CallInfo<'_>,
            args: Args,
        ) -> vm_core::Result<Tagged<'a, Value>> {
            let HostCtx { heap, state, .. } = ctx;
            let a = integer(call.receiver.as_tagged(heap), heap);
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
) -> vm_core::Result<Tagged<'a, Value>> {
    if count < 0 {
        return shift_right(value, count.saturating_neg(), heap, state);
    }
    if count >= 63 {
        return if value == 0 {
            Ok(Smi::new(0).into_tagged())
        } else {
            bail!(heap, state, VmError::IntegerOverflow)
        };
    }
    let result = (value as i128) << (count as u32);
    if result < Smi::MIN as i128 || result > Smi::MAX as i128 {
        bail!(heap, state, VmError::IntegerOverflow)
    }
    Ok(Smi::new(result as i64).into_tagged())
}

fn shift_right<'a>(
    value: i64,
    count: i64,
    heap: &'a mut vm_core::Heap,
    state: &'a vm_core::ThreadState,
) -> vm_core::Result<Tagged<'a, Value>> {
    if count < 0 {
        return shift_left(value, count.saturating_neg(), heap, state);
    }
    if count >= 64 {
        return Ok(Smi::new(if value < 0 { -1 } else { 0 }).into_tagged());
    }
    Ok(Smi::new(value >> count).into_tagged())
}

pub fn number_shift_left<'a>(
    ctx: HostCtx<'a>,
    call: CallInfo<'_>,
    args: Args,
) -> vm_core::Result<Tagged<'a, Value>> {
    let HostCtx { heap, state, .. } = ctx;
    let (Some(value), Some(count)) = (
        integer(call.receiver.as_tagged(heap), heap),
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
) -> vm_core::Result<Tagged<'a, Value>> {
    let HostCtx { heap, state, .. } = ctx;
    let (Some(value), Some(count)) = (
        integer(call.receiver.as_tagged(heap), heap),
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
) -> vm_core::Result<Tagged<'a, Value>> {
    let HostCtx { heap, state, .. } = ctx;
    match integer(call.receiver.as_tagged(heap), heap) {
        Some(value) => Ok(Smi::new(!value).into_tagged()),
        None => bail!(heap, state, VmError::InvalidOperandType),
    }
}

/// `String + value`: stringifies the right operand and concatenates.
pub fn string_add<'a>(
    ctx: HostCtx<'a>,
    call: CallInfo<'_>,
    args: Args,
) -> vm_core::Result<Tagged<'a, Value>> {
    let HostCtx {
        vm, heap, state, ..
    } = ctx;
    state.handle_scope(|scope| {
        let mut bytes = match string_bytes(heap, call.receiver.as_tagged(heap)) {
            Some(bytes) => bytes,
            None => {
                let text = scope.handle(Convert::to_string(
                    vm,
                    heap,
                    state,
                    &scope,
                    call.receiver.clone(),
                )?);
                string_bytes(heap, text.as_tagged(heap)).unwrap_or_default()
            }
        };
        let mut right = match string_bytes(heap, args.get(heap, 0)) {
            Some(bytes) => bytes,
            None => {
                let text = scope.handle(Convert::to_string(
                    vm,
                    heap,
                    state,
                    &scope,
                    args.get_handle(heap, 0),
                )?);
                string_bytes(heap, text.as_tagged(heap)).unwrap_or_default()
            }
        };
        bytes.append(&mut right);
        Ok(match Utf8String::from_bytes(heap, &scope, &bytes) {
            Some(text) => text.as_tagged(heap).erase(),
            None => Utf8String::from_str(heap, &scope, "")
                .as_tagged(heap)
                .erase(),
        })
    })
}

macro_rules! string_compare {
    ($name:ident, $body:expr) => {
        pub fn $name<'a>(
            ctx: HostCtx<'a>,
            call: CallInfo<'_>,
            args: Args,
        ) -> vm_core::Result<Tagged<'a, Value>> {
            let HostCtx { heap, state, .. } = ctx;
            let a = StringRef::try_from(heap, call.receiver.as_tagged(heap));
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

pub fn any_eq<'a>(
    ctx: HostCtx<'a>,
    call: CallInfo<'_>,
    args: Args,
) -> vm_core::Result<Tagged<'a, Value>> {
    let HostCtx { heap, .. } = ctx;
    Ok(boolean(
        heap,
        equals(heap, call.receiver.as_tagged(heap), args.get(heap, 0)),
    ))
}

pub fn any_ne<'a>(
    ctx: HostCtx<'a>,
    call: CallInfo<'_>,
    args: Args,
) -> vm_core::Result<Tagged<'a, Value>> {
    let HostCtx { heap, .. } = ctx;
    Ok(boolean(
        heap,
        !equals(heap, call.receiver.as_tagged(heap), args.get(heap, 0)),
    ))
}

pub fn any_not<'a>(
    ctx: HostCtx<'a>,
    call: CallInfo<'_>,
    _args: Args,
) -> vm_core::Result<Tagged<'a, Value>> {
    let HostCtx { heap, .. } = ctx;
    Ok(boolean(
        heap,
        !call.receiver.as_tagged(heap).is_truthy(heap),
    ))
}
