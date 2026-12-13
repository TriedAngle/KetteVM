use vm_core::{
    Args, CallInfo, DenseString, Errors, FixedByteArray, HostCtx, Smi, StringRef, Tagged,
    Utf8String, Value, VmError, bail,
};

fn value_bytes(heap: &vm_core::Heap, value: Tagged<'_, Value>) -> Option<Vec<u8>> {
    let string = StringRef::try_from(heap, value)?;
    if let Some(bytes) = string.utf8_bytes(heap) {
        Some(bytes.to_vec())
    } else {
        Some(string.to_rust_string(heap).into_bytes())
    }
}

fn index_arg(heap: &vm_core::Heap, args: Args, index: usize) -> Option<usize> {
    usize::try_from(args.get(heap, index).to_i64()?).ok()
}

pub fn size<'a>(
    ctx: HostCtx<'a>,
    call: CallInfo<'_>,
    _args: Args,
) -> vm_core::Result<Tagged<'a, Value>> {
    let HostCtx { heap, state, .. } = ctx;
    let Some(bytes) = value_bytes(heap, call.receiver.as_tagged(heap)) else {
        bail!(heap, state, VmError::InvalidOperandType)
    };
    Ok(Smi::new(bytes.len() as i64).into_tagged())
}

pub fn unit_size<'a>(
    ctx: HostCtx<'a>,
    call: CallInfo<'_>,
    _args: Args,
) -> vm_core::Result<Tagged<'a, Value>> {
    let HostCtx { heap, state, .. } = ctx;
    let Some(string) = StringRef::try_from(heap, call.receiver.as_tagged(heap)) else {
        bail!(heap, state, VmError::InvalidOperandType)
    };
    Ok(Smi::new(string.len() as i64).into_tagged())
}

pub fn unit_at<'a>(
    ctx: HostCtx<'a>,
    call: CallInfo<'_>,
    args: Args,
) -> vm_core::Result<Tagged<'a, Value>> {
    let HostCtx { heap, state, .. } = ctx;
    let Some(string) = StringRef::try_from(heap, call.receiver.as_tagged(heap)) else {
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
            .as_tagged(heap)
            .erase()
    }))
}

pub fn unit_slice<'a>(
    ctx: HostCtx<'a>,
    call: CallInfo<'_>,
    args: Args,
) -> vm_core::Result<Tagged<'a, Value>> {
    let HostCtx { heap, state, .. } = ctx;
    let Some(string) = StringRef::try_from(heap, call.receiver.as_tagged(heap)) else {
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
            Ok(text) => Utf8String::from_str(heap, &scope, &text)
                .as_tagged(heap)
                .erase(),
            Err(_) => DenseString::from_units(heap, &scope, &units[start..end])
                .as_tagged(heap)
                .erase(),
        }),
    )
}

pub fn byte_at<'a>(
    ctx: HostCtx<'a>,
    call: CallInfo<'_>,
    args: Args,
) -> vm_core::Result<Tagged<'a, Value>> {
    let HostCtx { heap, state, .. } = ctx;
    let Some(bytes) = value_bytes(heap, call.receiver.as_tagged(heap)) else {
        bail!(heap, state, VmError::InvalidOperandType)
    };
    let Some(index) = index_arg(heap, args, 0) else {
        bail!(heap, state, VmError::InvalidOperandType)
    };
    if index >= bytes.len() {
        bail!(heap, state, VmError::InvalidOperandType)
    }
    Ok(Smi::new(bytes[index] as i64).into_tagged())
}

pub fn immutable_set<'a>(
    ctx: HostCtx<'a>,
    _call: CallInfo<'_>,
    _args: Args,
) -> vm_core::Result<Tagged<'a, Value>> {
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
) -> vm_core::Result<Tagged<'a, Value>> {
    let HostCtx { heap, state, .. } = ctx;
    let Some(bytes) = value_bytes(heap, call.receiver.as_tagged(heap)) else {
        bail!(heap, state, VmError::InvalidOperandType)
    };
    let count = bytes.iter().filter(|byte| (**byte & 0xC0) != 0x80).count();
    Ok(Smi::new(count as i64).into_tagged())
}

pub fn line_count<'a>(
    ctx: HostCtx<'a>,
    call: CallInfo<'_>,
    _args: Args,
) -> vm_core::Result<Tagged<'a, Value>> {
    let HostCtx { heap, state, .. } = ctx;
    let Some(bytes) = value_bytes(heap, call.receiver.as_tagged(heap)) else {
        bail!(heap, state, VmError::InvalidOperandType)
    };
    let mut count = 1usize;
    for byte in bytes {
        if byte == b'\n' {
            count += 1;
        }
    }
    Ok(Smi::new(count as i64).into_tagged())
}

pub fn bytes<'a>(
    ctx: HostCtx<'a>,
    call: CallInfo<'_>,
    _args: Args,
) -> vm_core::Result<Tagged<'a, Value>> {
    let HostCtx { heap, state, .. } = ctx;
    let Some(bytes) = value_bytes(heap, call.receiver.as_tagged(heap)) else {
        bail!(heap, state, VmError::InvalidOperandType)
    };
    Ok(state.handle_scope(|scope| {
        heap.allocate_handle::<FixedByteArray>(bytes.as_slice(), &scope)
            .as_tagged(heap)
            .erase()
    }))
}

pub fn byte_slice<'a>(
    ctx: HostCtx<'a>,
    call: CallInfo<'_>,
    args: Args,
) -> vm_core::Result<Tagged<'a, Value>> {
    let HostCtx { heap, state, .. } = ctx;
    let Some(bytes) = value_bytes(heap, call.receiver.as_tagged(heap)) else {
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
        Some(text) => Ok(text.as_tagged(heap).erase()),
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
) -> vm_core::Result<Tagged<'a, Value>> {
    let HostCtx { heap, state, .. } = ctx;
    let Some(value) = call.receiver.as_tagged(heap).to_i64() else {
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
    Ok(state.handle_scope(|scope| {
        Utf8String::from_str(heap, &scope, text)
            .as_tagged(heap)
            .erase()
    }))
}

pub fn scalar_code_at<'a>(
    ctx: HostCtx<'a>,
    call: CallInfo<'_>,
    args: Args,
) -> vm_core::Result<Tagged<'a, Value>> {
    let HostCtx { heap, state, .. } = ctx;
    let Some(bytes) = value_bytes(heap, call.receiver.as_tagged(heap)) else {
        bail!(heap, state, VmError::InvalidOperandType)
    };
    let Some(index) = index_arg(heap, args, 0) else {
        bail!(heap, state, VmError::InvalidOperandType)
    };
    let text = core::str::from_utf8(&bytes).expect("text bytes are valid UTF-8");
    let Some((_, ch)) = text.char_indices().nth(index) else {
        bail!(heap, state, VmError::InvalidOperandType)
    };
    Ok(Smi::new(ch as i64).into_tagged())
}

pub fn scalar_at<'a>(
    ctx: HostCtx<'a>,
    call: CallInfo<'_>,
    args: Args,
) -> vm_core::Result<Tagged<'a, Value>> {
    let HostCtx { heap, state, .. } = ctx;
    let Some(bytes) = value_bytes(heap, call.receiver.as_tagged(heap)) else {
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
            .as_tagged(heap)
            .erase()
    }))
}
