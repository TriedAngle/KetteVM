use crate::KetteRuntime;
use crate::range::{Range, RangeInit};
use vm_core::{Args, CallInfo, HostCtx, Smi, ThreadState, Utf8String, VM, Value, VmError, bail};

fn boolean<'a>(heap: &'a vm_core::Heap, value: bool) -> Value<'a> {
    if value {
        heap.known().true_object.get(heap).erase()
    } else {
        heap.known().false_object.get(heap).erase()
    }
}

fn range_arg(heap: &vm_core::Heap, args: Args, index: usize) -> Option<i64> {
    args.get(heap, index).to_i64()
}

fn allocate<'a>(
    vm: &VM,
    heap: &'a mut vm_core::Heap,
    state: &ThreadState,
    start: i64,
    end: i64,
    current: i64,
    inclusive: bool,
) -> Value<'a> {
    state.handle_scope(|scope| {
        let map = vm
            .runtime::<KetteRuntime>()
            .known
            .range_map
            .get_handle(heap, &scope);
        heap.allocate::<Range>(RangeInit {
            map,
            start,
            end,
            current,
            inclusive,
        })
        .erase()
    })
}

pub fn new<'a>(ctx: HostCtx<'a>, _call: CallInfo<'_>, args: Args) -> vm_core::Result<Value<'a>> {
    let HostCtx {
        vm, heap, state, ..
    } = ctx;
    let (Some(start), Some(end)) = (range_arg(heap, args, 0), range_arg(heap, args, 1)) else {
        bail!(heap, state, VmError::InvalidOperandType)
    };
    let inclusive = args.get(heap, 2).is_truthy(heap);
    Ok(allocate(vm, heap, state, start, end, start, inclusive))
}

pub fn inclusive<'a>(
    ctx: HostCtx<'a>,
    _call: CallInfo<'_>,
    args: Args,
) -> vm_core::Result<Value<'a>> {
    let HostCtx {
        vm, heap, state, ..
    } = ctx;
    let (Some(start), Some(end)) = (range_arg(heap, args, 0), range_arg(heap, args, 1)) else {
        bail!(heap, state, VmError::InvalidOperandType)
    };
    Ok(allocate(vm, heap, state, start, end, start, true))
}

pub fn exclusive<'a>(
    ctx: HostCtx<'a>,
    _call: CallInfo<'_>,
    args: Args,
) -> vm_core::Result<Value<'a>> {
    let HostCtx {
        vm, heap, state, ..
    } = ctx;
    let (Some(start), Some(end)) = (range_arg(heap, args, 0), range_arg(heap, args, 1)) else {
        bail!(heap, state, VmError::InvalidOperandType)
    };
    Ok(allocate(vm, heap, state, start, end, start, false))
}

pub fn iterator<'a>(
    ctx: HostCtx<'a>,
    call: CallInfo<'_>,
    _args: Args,
) -> vm_core::Result<Value<'a>> {
    let HostCtx {
        vm, heap, state, ..
    } = ctx;
    let Some(range) = call.receiver.get(heap).get_as::<Range>(heap) else {
        bail!(heap, state, VmError::InvalidOperandType)
    };
    let (start, end, inclusive) = {
        let r = range.as_ref();
        (r.start(), r.end(), r.inclusive())
    };
    Ok(allocate(vm, heap, state, start, end, start, inclusive))
}

pub fn has_next<'a>(
    ctx: HostCtx<'a>,
    call: CallInfo<'_>,
    _args: Args,
) -> vm_core::Result<Value<'a>> {
    let HostCtx { heap, state, .. } = ctx;
    let Some(range) = call.receiver.get(heap).get_as::<Range>(heap) else {
        bail!(heap, state, VmError::InvalidOperandType)
    };
    Ok(boolean(heap, range.as_ref().has_next()))
}

pub fn next<'a>(ctx: HostCtx<'a>, call: CallInfo<'_>, _args: Args) -> vm_core::Result<Value<'a>> {
    let HostCtx { heap, state, .. } = ctx;
    let Some(range) = call.receiver.get(heap).get_as::<Range>(heap) else {
        bail!(heap, state, VmError::InvalidOperandType)
    };
    Ok(Smi::new(range.as_ref().next_value(heap)).into_value())
}

pub fn size<'a>(ctx: HostCtx<'a>, call: CallInfo<'_>, _args: Args) -> vm_core::Result<Value<'a>> {
    let HostCtx { heap, state, .. } = ctx;
    let Some(range) = call.receiver.get(heap).get_as::<Range>(heap) else {
        bail!(heap, state, VmError::InvalidOperandType)
    };
    Ok(Smi::new(range.as_ref().count()).into_value())
}

pub fn is_empty<'a>(
    ctx: HostCtx<'a>,
    call: CallInfo<'_>,
    _args: Args,
) -> vm_core::Result<Value<'a>> {
    let HostCtx { heap, state, .. } = ctx;
    let Some(range) = call.receiver.get(heap).get_as::<Range>(heap) else {
        bail!(heap, state, VmError::InvalidOperandType)
    };
    Ok(boolean(heap, !range.as_ref().has_next()))
}

pub fn get<'a>(ctx: HostCtx<'a>, call: CallInfo<'_>, args: Args) -> vm_core::Result<Value<'a>> {
    let HostCtx { heap, state, .. } = ctx;
    let Some(range) = call.receiver.get(heap).get_as::<Range>(heap) else {
        bail!(heap, state, VmError::InvalidOperandType)
    };
    let Some(index) = range_arg(heap, args, 0) else {
        bail!(heap, state, VmError::InvalidOperandType)
    };
    let range = range.as_ref();
    if index < 0 || index >= range.count() {
        bail!(heap, state, VmError::IndexOutOfBounds)
    }
    let value = range.start() + index * range.step();
    Ok(Smi::new(value).into_value())
}

pub fn contains<'a>(
    ctx: HostCtx<'a>,
    call: CallInfo<'_>,
    args: Args,
) -> vm_core::Result<Value<'a>> {
    let HostCtx { heap, state, .. } = ctx;
    let Some(range) = call.receiver.get(heap).get_as::<Range>(heap) else {
        bail!(heap, state, VmError::InvalidOperandType)
    };
    let Some(value) = range_arg(heap, args, 0) else {
        bail!(heap, state, VmError::InvalidOperandType)
    };
    Ok(boolean(heap, range.as_ref().contains(value)))
}

pub fn start<'a>(ctx: HostCtx<'a>, call: CallInfo<'_>, _args: Args) -> vm_core::Result<Value<'a>> {
    let HostCtx { heap, state, .. } = ctx;
    let Some(range) = call.receiver.get(heap).get_as::<Range>(heap) else {
        bail!(heap, state, VmError::InvalidOperandType)
    };
    Ok(Smi::new(range.as_ref().start()).into_value())
}

pub fn end<'a>(ctx: HostCtx<'a>, call: CallInfo<'_>, _args: Args) -> vm_core::Result<Value<'a>> {
    let HostCtx { heap, state, .. } = ctx;
    let Some(range) = call.receiver.get(heap).get_as::<Range>(heap) else {
        bail!(heap, state, VmError::InvalidOperandType)
    };
    Ok(Smi::new(range.as_ref().end()).into_value())
}

pub fn to_string<'a>(
    ctx: HostCtx<'a>,
    call: CallInfo<'_>,
    _args: Args,
) -> vm_core::Result<Value<'a>> {
    let HostCtx { heap, state, .. } = ctx;
    state.handle_scope(|scope| {
        let Some(range) = call.receiver.get(heap).get_as::<Range>(heap) else {
            bail!(heap, state, VmError::InvalidOperandType)
        };
        let range = range.as_ref();
        let separator = if range.inclusive() { "..=" } else { ".." };
        let text = format!("{}{}{}", range.start(), separator, range.end());
        let text = Utf8String::from_str(heap, &scope, &text);
        Ok(text.get(heap).erase())
    })
}
