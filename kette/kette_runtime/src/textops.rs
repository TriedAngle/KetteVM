use std::borrow::Cow;
use vm_core::{
    Args, CallInfo, Convert, DenseString, Errors, FixedByteArrayInit, HostCtx, Smi, StringRef,
    Utf8String, Value, VmError, bail,
};

fn value_bytes<'a>(heap: &'a vm_core::Heap, value: Value<'a>) -> Option<Cow<'a, [u8]>> {
    Some(StringRef::try_from(heap, value)?.utf8_cow(heap))
}

fn index_arg(heap: &vm_core::Heap, args: Args, index: usize) -> Option<usize> {
    usize::try_from(args.get(heap, index).to_i64()?).ok()
}

fn optional_clamped_index(
    heap: &vm_core::Heap,
    args: Args,
    index: usize,
    default: usize,
) -> Option<usize> {
    if index >= args.len() {
        return Some(default);
    }
    let val = args.get(heap, index);
    if val.is_nullish(heap) {
        return Some(default);
    }
    Some(val.to_i64()?.max(0) as usize)
}

pub fn size<'a>(ctx: HostCtx<'a>, call: CallInfo<'_>, _args: Args) -> vm_core::Result<Value<'a>> {
    let HostCtx { heap, state, .. } = ctx;
    let Some(bytes) = value_bytes(heap, call.receiver.get(heap)) else {
        bail!(heap, state, VmError::InvalidOperandType)
    };
    Ok(Smi::new(bytes.len() as i64).into_value())
}

pub fn unit_size<'a>(
    ctx: HostCtx<'a>,
    call: CallInfo<'_>,
    _args: Args,
) -> vm_core::Result<Value<'a>> {
    let HostCtx { heap, state, .. } = ctx;
    let Some(string) = StringRef::try_from(heap, call.receiver.get(heap)) else {
        bail!(heap, state, VmError::InvalidOperandType)
    };
    Ok(Smi::new(string.len() as i64).into_value())
}

pub fn unit_at<'a>(ctx: HostCtx<'a>, call: CallInfo<'_>, args: Args) -> vm_core::Result<Value<'a>> {
    let HostCtx { heap, state, .. } = ctx;
    let Some(string) = StringRef::try_from(heap, call.receiver.get(heap)) else {
        bail!(heap, state, VmError::InvalidOperandType)
    };
    let Some(index) = index_arg(heap, args, 0) else {
        bail!(heap, state, VmError::InvalidOperandType)
    };
    if index >= string.len() {
        bail!(heap, state, VmError::InvalidOperandType)
    }
    let unit = string.code_unit(heap, index);
    Ok(state.handle_scope(|scope| {
        DenseString::from_units(heap, &scope, &[unit])
            .get(heap)
            .erase()
    }))
}

pub fn unit_slice<'a>(
    ctx: HostCtx<'a>,
    call: CallInfo<'_>,
    args: Args,
) -> vm_core::Result<Value<'a>> {
    let HostCtx { heap, state, .. } = ctx;
    let Some(string) = StringRef::try_from(heap, call.receiver.get(heap)) else {
        bail!(heap, state, VmError::InvalidOperandType)
    };
    let (Some(start), Some(end)) = (index_arg(heap, args, 0), index_arg(heap, args, 1)) else {
        bail!(heap, state, VmError::InvalidOperandType)
    };
    if end < start || end > string.len() {
        bail!(heap, state, VmError::InvalidOperandType)
    }
    let units = string.to_units(heap);
    Ok(
        state.handle_scope(|scope| match String::from_utf16(&units[start..end]) {
            Ok(text) => Utf8String::from_str(heap, &scope, &text).get(heap).erase(),
            Err(_) => DenseString::from_units(heap, &scope, &units[start..end])
                .get(heap)
                .erase(),
        }),
    )
}

pub fn byte_at<'a>(ctx: HostCtx<'a>, call: CallInfo<'_>, args: Args) -> vm_core::Result<Value<'a>> {
    let HostCtx { heap, state, .. } = ctx;
    let Some(bytes) = value_bytes(heap, call.receiver.get(heap)) else {
        bail!(heap, state, VmError::InvalidOperandType)
    };
    let Some(index) = index_arg(heap, args, 0) else {
        bail!(heap, state, VmError::InvalidOperandType)
    };
    if index >= bytes.len() {
        bail!(heap, state, VmError::InvalidOperandType)
    }
    Ok(Smi::new(bytes[index] as i64).into_value())
}

pub fn immutable_set<'a>(
    ctx: HostCtx<'a>,
    _call: CallInfo<'_>,
    _args: Args,
) -> vm_core::Result<Value<'a>> {
    let HostCtx { heap, state, .. } = ctx;
    Err(Errors::throw_with(
        heap,
        state,
        VmError::InvalidOperandType,
        "text is immutable; edit a TextBuffer instead",
    ))
}

pub fn scalar_count<'a>(
    ctx: HostCtx<'a>,
    call: CallInfo<'_>,
    _args: Args,
) -> vm_core::Result<Value<'a>> {
    let HostCtx { heap, state, .. } = ctx;
    let Some(bytes) = value_bytes(heap, call.receiver.get(heap)) else {
        bail!(heap, state, VmError::InvalidOperandType)
    };
    let count = bytes.iter().filter(|byte| (**byte & 0xC0) != 0x80).count();
    Ok(Smi::new(count as i64).into_value())
}

pub fn line_count<'a>(
    ctx: HostCtx<'a>,
    call: CallInfo<'_>,
    _args: Args,
) -> vm_core::Result<Value<'a>> {
    let HostCtx { heap, state, .. } = ctx;
    let Some(bytes) = value_bytes(heap, call.receiver.get(heap)) else {
        bail!(heap, state, VmError::InvalidOperandType)
    };
    let mut count = 1usize;
    for &byte in bytes.iter() {
        if byte == b'\n' {
            count += 1;
        }
    }
    Ok(Smi::new(count as i64).into_value())
}

pub fn bytes<'a>(ctx: HostCtx<'a>, call: CallInfo<'_>, _args: Args) -> vm_core::Result<Value<'a>> {
    let HostCtx { heap, state, .. } = ctx;
    let Some(bytes) = value_bytes(heap, call.receiver.get(heap)) else {
        bail!(heap, state, VmError::InvalidOperandType)
    };
    let copy = bytes.into_owned();
    Ok(state.handle_scope(|scope| {
        heap.alloc_handle(&scope, FixedByteArrayInit(copy.as_slice()))
            .get(heap)
            .erase()
    }))
}

pub fn byte_slice<'a>(
    ctx: HostCtx<'a>,
    call: CallInfo<'_>,
    args: Args,
) -> vm_core::Result<Value<'a>> {
    let HostCtx { heap, state, .. } = ctx;
    let Some(bytes) = value_bytes(heap, call.receiver.get(heap)) else {
        bail!(heap, state, VmError::InvalidOperandType)
    };
    let (Some(start), Some(end)) = (index_arg(heap, args, 0), index_arg(heap, args, 1)) else {
        bail!(heap, state, VmError::InvalidOperandType)
    };
    if end < start || end > bytes.len() {
        bail!(heap, state, VmError::InvalidOperandType)
    }
    let copy = bytes[start..end].to_vec();
    state.handle_scope(|scope| match Utf8String::from_bytes(heap, &scope, &copy) {
        Some(text) => Ok(text.get(heap).erase()),
        None => Err(Errors::throw_with(
            heap,
            state,
            VmError::InvalidOperandType,
            "byte slice is not on a UTF-8 boundary",
        )),
    })
}

pub fn char_from_scalar<'a>(
    ctx: HostCtx<'a>,
    call: CallInfo<'_>,
    _args: Args,
) -> vm_core::Result<Value<'a>> {
    let HostCtx { heap, state, .. } = ctx;
    let Some(value) = call.receiver.get(heap).to_i64() else {
        bail!(heap, state, VmError::InvalidOperandType)
    };
    let Ok(value) = u32::try_from(value) else {
        bail!(heap, state, VmError::InvalidOperandType)
    };
    let Some(ch) = char::from_u32(value) else {
        bail!(heap, state, VmError::InvalidOperandType)
    };
    let mut buffer = [0u8; 4];
    let text = ch.encode_utf8(&mut buffer);
    Ok(state.handle_scope(|scope| Utf8String::from_str(heap, &scope, text).get(heap).erase()))
}

pub fn scalar_code_at<'a>(
    ctx: HostCtx<'a>,
    call: CallInfo<'_>,
    args: Args,
) -> vm_core::Result<Value<'a>> {
    let HostCtx { heap, state, .. } = ctx;
    let Some(bytes) = value_bytes(heap, call.receiver.get(heap)) else {
        bail!(heap, state, VmError::InvalidOperandType)
    };
    let Some(index) = index_arg(heap, args, 0) else {
        bail!(heap, state, VmError::InvalidOperandType)
    };
    let text = core::str::from_utf8(&bytes).expect("text bytes are valid UTF-8");
    let Some((_, ch)) = text.char_indices().nth(index) else {
        bail!(heap, state, VmError::InvalidOperandType)
    };
    Ok(Smi::new(ch as i64).into_value())
}

pub fn scalar_at<'a>(
    ctx: HostCtx<'a>,
    call: CallInfo<'_>,
    args: Args,
) -> vm_core::Result<Value<'a>> {
    let HostCtx { heap, state, .. } = ctx;
    let Some(bytes) = value_bytes(heap, call.receiver.get(heap)) else {
        bail!(heap, state, VmError::InvalidOperandType)
    };
    let Some(index) = index_arg(heap, args, 0) else {
        bail!(heap, state, VmError::InvalidOperandType)
    };
    let text = core::str::from_utf8(&bytes).expect("text bytes are valid UTF-8");
    let Some((byte_index, ch)) = text.char_indices().nth(index) else {
        bail!(heap, state, VmError::InvalidOperandType)
    };
    let copy = bytes[byte_index..byte_index + ch.len_utf8()].to_vec();
    Ok(state.handle_scope(|scope| {
        Utf8String::from_bytes(heap, &scope, &copy)
            .expect("scalar slice is valid UTF-8")
            .get(heap)
            .erase()
    }))
}

pub fn find<'a>(ctx: HostCtx<'a>, call: CallInfo<'_>, args: Args) -> vm_core::Result<Value<'a>> {
    let HostCtx { heap, state, .. } = ctx;
    let (Some(haystack), Some(needle), Some(from)) = (
        StringRef::try_from(heap, call.receiver.get(heap)),
        StringRef::try_from(heap, args.get(heap, 0)),
        optional_clamped_index(heap, args, 1, 0),
    ) else {
        bail!(heap, state, VmError::InvalidOperandType)
    };
    Ok(match haystack.find_bytes(heap, needle, from) {
        Some(index) => Smi::new(index as i64).into_value(),
        None => heap.known().null.get(heap).erase(),
    })
}

pub fn includes<'a>(
    ctx: HostCtx<'a>,
    call: CallInfo<'_>,
    args: Args,
) -> vm_core::Result<Value<'a>> {
    let HostCtx { heap, state, .. } = ctx;
    let (Some(haystack), Some(needle), Some(from)) = (
        StringRef::try_from(heap, call.receiver.get(heap)),
        StringRef::try_from(heap, args.get(heap, 0)),
        optional_clamped_index(heap, args, 1, 0),
    ) else {
        bail!(heap, state, VmError::InvalidOperandType)
    };
    Ok(Convert::boolean(
        heap,
        haystack.find_bytes(heap, needle, from).is_some(),
    ))
}

pub fn starts_with<'a>(
    ctx: HostCtx<'a>,
    call: CallInfo<'_>,
    args: Args,
) -> vm_core::Result<Value<'a>> {
    let HostCtx { heap, state, .. } = ctx;
    let (Some(haystack), Some(prefix), Some(from)) = (
        StringRef::try_from(heap, call.receiver.get(heap)),
        StringRef::try_from(heap, args.get(heap, 0)),
        optional_clamped_index(heap, args, 1, 0),
    ) else {
        bail!(heap, state, VmError::InvalidOperandType)
    };
    Ok(Convert::boolean(
        heap,
        haystack.starts_with_bytes(heap, prefix, from),
    ))
}

pub fn ends_with<'a>(
    ctx: HostCtx<'a>,
    call: CallInfo<'_>,
    args: Args,
) -> vm_core::Result<Value<'a>> {
    let HostCtx { heap, state, .. } = ctx;
    let (Some(haystack), Some(suffix), Some(end)) = (
        StringRef::try_from(heap, call.receiver.get(heap)),
        StringRef::try_from(heap, args.get(heap, 0)),
        optional_clamped_index(heap, args, 1, usize::MAX),
    ) else {
        bail!(heap, state, VmError::InvalidOperandType)
    };
    Ok(Convert::boolean(
        heap,
        haystack.ends_with_bytes(heap, suffix, end),
    ))
}
