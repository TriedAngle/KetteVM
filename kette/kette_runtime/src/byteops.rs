use vm_core::{
    Args, CallInfo, FixedByteArray, FixedByteArrayInit, HostCtx, Smi, StringRef, Utf8String, Value,
    VmError, bail,
};

fn byte_arg(heap: &vm_core::Heap, args: Args, index: usize) -> Option<u8> {
    let value = args.get(heap, index).to_i64()?;
    u8::try_from(value).ok()
}

fn offset_arg(heap: &vm_core::Heap, args: Args, index: usize) -> Option<usize> {
    let value = args.get(heap, index).to_i64()?;
    usize::try_from(value).ok()
}

fn string_bytes(heap: &vm_core::Heap, value: Value<'_>) -> Option<Vec<u8>> {
    let string = StringRef::try_from(heap, value)?;
    if let Some(bytes) = string.utf8_bytes(heap) {
        Some(bytes.to_vec())
    } else {
        Some(string.to_rust_string(heap).into_bytes())
    }
}

pub fn new<'a>(ctx: HostCtx<'a>, _call: CallInfo<'_>, args: Args) -> vm_core::Result<Value<'a>> {
    let HostCtx { heap, state, .. } = ctx;
    let Some(size) = offset_arg(heap, args, 0) else {
        bail!(heap, state, VmError::InvalidOperandType)
    };
    let bytes = vec![0u8; size];
    Ok(state.handle_scope(|scope| {
        heap.alloc_handle(&scope, FixedByteArrayInit(bytes.as_slice()))
            .get(heap)
            .erase()
    }))
}

pub fn from_text<'a>(
    ctx: HostCtx<'a>,
    _call: CallInfo<'_>,
    args: Args,
) -> vm_core::Result<Value<'a>> {
    let HostCtx { heap, state, .. } = ctx;
    let Some(bytes) = string_bytes(heap, args.get(heap, 0)) else {
        bail!(heap, state, VmError::InvalidOperandType)
    };
    Ok(state.handle_scope(|scope| {
        heap.alloc_handle(&scope, FixedByteArrayInit(bytes.as_slice()))
            .get(heap)
            .erase()
    }))
}

pub fn size<'a>(ctx: HostCtx<'a>, call: CallInfo<'_>, _args: Args) -> vm_core::Result<Value<'a>> {
    let HostCtx { heap, state, .. } = ctx;
    let Some(bytes) = call.receiver.get(heap).get_as::<FixedByteArray>(heap) else {
        bail!(heap, state, VmError::InvalidOperandType)
    };
    Ok(Smi::new(bytes.as_ref().len() as i64).into_value())
}

pub fn get<'a>(ctx: HostCtx<'a>, call: CallInfo<'_>, args: Args) -> vm_core::Result<Value<'a>> {
    let HostCtx { heap, state, .. } = ctx;
    let Some(bytes) = call.receiver.get(heap).get_as::<FixedByteArray>(heap) else {
        bail!(heap, state, VmError::InvalidOperandType)
    };
    let Some(index) = offset_arg(heap, args, 0) else {
        bail!(heap, state, VmError::InvalidOperandType)
    };
    if index >= bytes.as_ref().len() {
        bail!(heap, state, VmError::InvalidOperandType)
    }
    Ok(Smi::new(bytes.as_ref().get(index) as i64).into_value())
}

pub fn set<'a>(ctx: HostCtx<'a>, call: CallInfo<'_>, args: Args) -> vm_core::Result<Value<'a>> {
    let HostCtx { heap, state, .. } = ctx;
    let Some(bytes) = call.receiver.get(heap).get_as::<FixedByteArray>(heap) else {
        bail!(heap, state, VmError::InvalidOperandType)
    };
    let (Some(index), Some(value)) = (offset_arg(heap, args, 0), byte_arg(heap, args, 1)) else {
        bail!(heap, state, VmError::InvalidOperandType)
    };
    if index >= bytes.as_ref().len() {
        bail!(heap, state, VmError::InvalidOperandType)
    }
    bytes.as_ref().set(index, value);
    Ok(Smi::new(value as i64).into_value())
}

pub fn slice<'a>(ctx: HostCtx<'a>, call: CallInfo<'_>, args: Args) -> vm_core::Result<Value<'a>> {
    let HostCtx { heap, state, .. } = ctx;
    let Some(bytes) = call.receiver.get(heap).get_as::<FixedByteArray>(heap) else {
        bail!(heap, state, VmError::InvalidOperandType)
    };
    let (Some(start), Some(end)) = (offset_arg(heap, args, 0), offset_arg(heap, args, 1)) else {
        bail!(heap, state, VmError::InvalidOperandType)
    };
    if end < start || end > bytes.as_ref().len() {
        bail!(heap, state, VmError::InvalidOperandType)
    }
    let copy = bytes.as_ref().as_slice()[start..end].to_vec();
    Ok(state.handle_scope(|scope| {
        heap.alloc_handle(&scope, FixedByteArrayInit(copy.as_slice()))
            .get(heap)
            .erase()
    }))
}

pub fn text<'a>(ctx: HostCtx<'a>, call: CallInfo<'_>, args: Args) -> vm_core::Result<Value<'a>> {
    let HostCtx { heap, state, .. } = ctx;
    let Some(bytes) = call.receiver.get(heap).get_as::<FixedByteArray>(heap) else {
        bail!(heap, state, VmError::InvalidOperandType)
    };
    let (Some(start), Some(end)) = (offset_arg(heap, args, 0), offset_arg(heap, args, 1)) else {
        bail!(heap, state, VmError::InvalidOperandType)
    };
    if end < start || end > bytes.as_ref().len() {
        bail!(heap, state, VmError::InvalidOperandType)
    }
    let copy = bytes.as_ref().as_slice()[start..end].to_vec();
    state.handle_scope(|scope| {
        Ok(match Utf8String::from_bytes(heap, &scope, &copy) {
            Some(text) => text.get(heap).erase(),
            None => bail!(heap, state, VmError::InvalidOperandType),
        })
    })
}

pub fn copy_from<'a>(
    ctx: HostCtx<'a>,
    call: CallInfo<'_>,
    args: Args,
) -> vm_core::Result<Value<'a>> {
    let HostCtx { heap, state, .. } = ctx;
    let Some(target) = call.receiver.get(heap).get_as::<FixedByteArray>(heap) else {
        bail!(heap, state, VmError::InvalidOperandType)
    };
    let Some(source) = args.get(heap, 1).get_as::<FixedByteArray>(heap) else {
        bail!(heap, state, VmError::InvalidOperandType)
    };
    let (Some(target_offset), Some(source_offset), Some(len)) = (
        offset_arg(heap, args, 0),
        offset_arg(heap, args, 2),
        offset_arg(heap, args, 3),
    ) else {
        bail!(heap, state, VmError::InvalidOperandType)
    };
    let (Some(target_end), Some(source_end)) = (
        target_offset.checked_add(len),
        source_offset.checked_add(len),
    ) else {
        bail!(heap, state, VmError::InvalidOperandType)
    };
    if target_end > target.as_ref().len() || source_end > source.as_ref().len() {
        bail!(heap, state, VmError::InvalidOperandType)
    }
    let dst = target.as_ref().as_cells();
    let src = source.as_ref().as_cells();
    if core::ptr::eq(target.as_ref(), source.as_ref()) && target_offset > source_offset {
        for i in (0..len).rev() {
            dst[target_offset + i].set(src[source_offset + i].get());
        }
    } else {
        for (d, s) in dst[target_offset..target_end]
            .iter()
            .zip(&src[source_offset..source_end])
        {
            d.set(s.get());
        }
    }
    Ok(Smi::new(len as i64).into_value())
}

pub fn copy_within<'a>(
    ctx: HostCtx<'a>,
    call: CallInfo<'_>,
    args: Args,
) -> vm_core::Result<Value<'a>> {
    let HostCtx { heap, state, .. } = ctx;
    let Some(bytes) = call.receiver.get(heap).get_as::<FixedByteArray>(heap) else {
        bail!(heap, state, VmError::InvalidOperandType)
    };
    let (Some(target_offset), Some(source_offset), Some(len)) = (
        offset_arg(heap, args, 0),
        offset_arg(heap, args, 1),
        offset_arg(heap, args, 2),
    ) else {
        bail!(heap, state, VmError::InvalidOperandType)
    };
    let (Some(target_end), Some(source_end)) = (
        target_offset.checked_add(len),
        source_offset.checked_add(len),
    ) else {
        bail!(heap, state, VmError::InvalidOperandType)
    };
    let cells = bytes.as_ref().as_cells();
    if target_end > cells.len() || source_end > cells.len() {
        bail!(heap, state, VmError::InvalidOperandType)
    }
    if target_offset > source_offset {
        for i in (0..len).rev() {
            cells[target_offset + i].set(cells[source_offset + i].get());
        }
    } else {
        for i in 0..len {
            cells[target_offset + i].set(cells[source_offset + i].get());
        }
    }
    Ok(Smi::new(len as i64).into_value())
}

pub fn write_text<'a>(
    ctx: HostCtx<'a>,
    call: CallInfo<'_>,
    args: Args,
) -> vm_core::Result<Value<'a>> {
    let HostCtx { heap, state, .. } = ctx;
    let Some(target) = call.receiver.get(heap).get_as::<FixedByteArray>(heap) else {
        bail!(heap, state, VmError::InvalidOperandType)
    };
    let Some(offset) = offset_arg(heap, args, 0) else {
        bail!(heap, state, VmError::InvalidOperandType)
    };
    let Some(text) = string_bytes(heap, args.get(heap, 1)) else {
        bail!(heap, state, VmError::InvalidOperandType)
    };
    let Some(end) = offset.checked_add(text.len()) else {
        bail!(heap, state, VmError::InvalidOperandType)
    };
    let cells = target.as_ref().as_cells();
    if end > cells.len() {
        bail!(heap, state, VmError::InvalidOperandType)
    }
    for (dst, &byte) in cells[offset..end].iter().zip(&text) {
        dst.set(byte);
    }
    Ok(Smi::new(text.len() as i64).into_value())
}

pub fn fill<'a>(ctx: HostCtx<'a>, call: CallInfo<'_>, args: Args) -> vm_core::Result<Value<'a>> {
    let HostCtx { heap, state, .. } = ctx;
    let Some(bytes) = call.receiver.get(heap).get_as::<FixedByteArray>(heap) else {
        bail!(heap, state, VmError::InvalidOperandType)
    };
    let Some(value) = byte_arg(heap, args, 0) else {
        bail!(heap, state, VmError::InvalidOperandType)
    };
    let start = match offset_arg(heap, args, 1) {
        Some(start) => start,
        None => 0,
    };
    let end = match offset_arg(heap, args, 2) {
        Some(end) => end,
        None => bytes.as_ref().len(),
    };
    if end < start || end > bytes.as_ref().len() {
        bail!(heap, state, VmError::InvalidOperandType)
    }
    let mut index = start;
    while index < end {
        bytes.as_ref().set(index, value);
        index = index + 1;
    }
    Ok(Smi::new((end - start) as i64).into_value())
}
