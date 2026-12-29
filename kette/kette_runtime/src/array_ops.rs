use crate::{KetteRuntime, ops};
use std::cmp::Ordering;
use vm_core::{
    Args, Array, CallInfo, Convert, DenseString, Dynamic, ErasedRuntimeState, Float, Handle,
    HandleScope, Heap, HostCtx, Object, Prototype, Result, Smi, ThreadState, VM, Value, VmError,
    bail,
};

fn array_receiver<'s>(
    heap: &mut Heap,
    state: &ThreadState,
    scope: &'s HandleScope<'_>,
    value: Handle<'_, Dynamic>,
) -> Result<Handle<'s, Object>> {
    let Some(obj) = value.get(heap).cast::<Object>(heap) else {
        bail!(heap, state, VmError::InvalidOperandType);
    };
    if !obj.is_array_exotic(heap) {
        bail!(heap, state, VmError::InvalidOperandType);
    }
    Ok(scope.handle(obj))
}

fn require_mutable(heap: &mut Heap, state: &ThreadState, obj: Handle<'_, Object>) -> Result<()> {
    let map = obj.get(heap).map(heap);
    if map.kind().is_frozen() || !map.length_writable(heap) {
        bail!(heap, state, VmError::CannotSetProperty);
    }
    Ok(())
}

fn resolve_index(raw: Option<f64>, len: usize, default: usize) -> usize {
    let Some(n) = raw else {
        return default;
    };
    if n.is_nan() {
        return 0;
    }
    if n.is_infinite() {
        return if n.is_sign_negative() { 0 } else { len };
    }
    let idx = n.trunc() as i64;
    if idx < 0 {
        (len as i64 + idx).max(0) as usize
    } else {
        (idx as usize).min(len)
    }
}

fn read_element<'h>(heap: &'h Heap, obj: Handle<'_, Object>, index: usize) -> Value<'h> {
    obj.get(heap)
        .element_value(heap, index)
        .unwrap_or_else(|| heap.known().null.get(heap).erase())
}

pub fn is_array<'a>(ctx: HostCtx<'a>, _call: CallInfo<'_>, args: Args) -> Result<Value<'a>> {
    let HostCtx { heap, .. } = ctx;
    let flag = Object::is_array(heap, args.get(heap, 0)).unwrap_or(false);
    Ok(Convert::boolean(heap, flag))
}

pub fn push<'a>(ctx: HostCtx<'a>, call: CallInfo<'_>, args: Args) -> Result<Value<'a>> {
    let HostCtx { heap, state, .. } = ctx;
    state.handle_scope(|scope| {
        let obj = array_receiver(heap, state, &scope, call.receiver)?;
        require_mutable(heap, state, obj)?;
        let mut len = obj.get(heap).length();
        for i in 0..args.len() {
            if len >= u32::MAX as usize {
                bail!(heap, state, VmError::InvalidArrayLength);
            }
            let item = args.get_handle(heap, i);
            let receiver_ref = obj.get(heap);
            if let Some(elements) = receiver_ref.elements_array(heap)
                && len < elements.len()
            {
                elements.set(heap, len, item.get(heap));
                receiver_ref.length.set_smi(Smi::new((len + 1) as i64));
                Prototype::element_mutated(heap, receiver_ref);
            } else {
                Object::store_array_element(heap, &scope, &obj, len, &item);
            }
            len += 1;
        }
        Ok(Float::from_f64(heap, len as f64))
    })
}

pub fn pop<'a>(ctx: HostCtx<'a>, call: CallInfo<'_>, _args: Args) -> Result<Value<'a>> {
    let HostCtx { heap, state, .. } = ctx;
    state.handle_scope(|scope| {
        let obj = array_receiver(heap, state, &scope, call.receiver)?;
        require_mutable(heap, state, obj)?;
        let len = obj.get(heap).length();
        if len == 0 {
            return Ok(heap.known().null.get(heap).erase());
        }
        let last = len - 1;
        let value = scope.handle(read_element(heap, obj, last));
        Object::set_array_length(heap, &scope, &obj, last);
        Ok(value.get(heap))
    })
}

pub fn shift<'a>(ctx: HostCtx<'a>, call: CallInfo<'_>, _args: Args) -> Result<Value<'a>> {
    let HostCtx { heap, state, .. } = ctx;
    state.handle_scope(|scope| {
        let obj = array_receiver(heap, state, &scope, call.receiver)?;
        require_mutable(heap, state, obj)?;
        let len = obj.get(heap).length();
        if len == 0 {
            return Ok(heap.known().null.get(heap).erase());
        }
        let first = scope.handle(read_element(heap, obj, 0));
        for i in 1..len {
            let item = scope.handle(read_element(heap, obj, i));
            Object::store_array_element(heap, &scope, &obj, i - 1, &item);
        }
        Object::set_array_length(heap, &scope, &obj, len - 1);
        Ok(first.get(heap))
    })
}

pub fn unshift<'a>(ctx: HostCtx<'a>, call: CallInfo<'_>, args: Args) -> Result<Value<'a>> {
    let HostCtx { heap, state, .. } = ctx;
    state.handle_scope(|scope| {
        let obj = array_receiver(heap, state, &scope, call.receiver)?;
        require_mutable(heap, state, obj)?;
        let len = obj.get(heap).length();
        let count = args.len();
        if count > 0 {
            if len.saturating_add(count) > u32::MAX as usize {
                bail!(heap, state, VmError::InvalidArrayLength);
            }
            for i in (0..len).rev() {
                let item = scope.handle(read_element(heap, obj, i));
                Object::store_array_element(heap, &scope, &obj, i + count, &item);
            }
            for i in 0..count {
                let item = args.get_handle(heap, i);
                Object::store_array_element(heap, &scope, &obj, i, &item);
            }
        }
        Ok(Float::from_f64(heap, (len + count) as f64))
    })
}

pub fn slice<'a>(ctx: HostCtx<'a>, call: CallInfo<'_>, args: Args) -> Result<Value<'a>> {
    let HostCtx {
        vm, heap, state, ..
    } = ctx;
    state.handle_scope(|scope| {
        let obj = array_receiver(heap, state, &scope, call.receiver)?;
        let len = obj.get(heap).length();
        let start = resolve_index(
            (args.len() > 0 && !args.get(heap, 0).is_nullish(heap))
                .then(|| args.get(heap, 0).as_number(heap))
                .flatten(),
            len,
            0,
        );
        let end = resolve_index(
            (args.len() > 1 && !args.get(heap, 1).is_nullish(heap))
                .then(|| args.get(heap, 1).as_number(heap))
                .flatten(),
            len,
            len,
        );
        let mut items = Vec::with_capacity(end.saturating_sub(start));
        for i in start..end {
            items.push(scope.handle(read_element(heap, obj, i)));
        }
        let staged = scope.stage_handles(&items);
        let map = vm
            .runtime::<KetteRuntime>()
            .realm
            .array_map
            .get_handle(heap, &scope);
        Ok(Array::from_values_with_map(heap, &scope, map, staged).erase())
    })
}

pub fn concat<'a>(ctx: HostCtx<'a>, call: CallInfo<'_>, args: Args) -> Result<Value<'a>> {
    let HostCtx {
        vm, heap, state, ..
    } = ctx;
    state.handle_scope(|scope| {
        let obj = array_receiver(heap, state, &scope, call.receiver)?;
        let mut items = Vec::with_capacity(obj.get(heap).length());
        for i in 0..obj.get(heap).length() {
            items.push(scope.handle(read_element(heap, obj, i)));
        }
        for i in 0..args.len() {
            let arg = args.get_handle(heap, i);
            if let Some(other) = arg.get(heap).cast::<Object>(heap)
                && other.is_array_exotic(heap)
            {
                let other = scope.handle(other);
                for j in 0..other.get(heap).length() {
                    items.push(scope.handle(read_element(heap, other, j)));
                }
            } else {
                items.push(scope.handle(arg.get(heap)));
            }
        }
        let staged = scope.stage_handles(&items);
        let map = vm
            .runtime::<KetteRuntime>()
            .realm
            .array_map
            .get_handle(heap, &scope);
        Ok(Array::from_values_with_map(heap, &scope, map, staged).erase())
    })
}

pub fn fill<'a>(ctx: HostCtx<'a>, call: CallInfo<'_>, args: Args) -> Result<Value<'a>> {
    let HostCtx { heap, state, .. } = ctx;
    state.handle_scope(|scope| {
        let obj = array_receiver(heap, state, &scope, call.receiver)?;
        require_mutable(heap, state, obj)?;
        let len = obj.get(heap).length();
        let value = if args.is_empty() {
            heap.known().null.get_handle(heap, &scope).erase()
        } else {
            scope.handle(args.get(heap, 0))
        };
        let start = resolve_index(
            (args.len() > 1 && !args.get(heap, 1).is_nullish(heap))
                .then(|| args.get(heap, 1).as_number(heap))
                .flatten(),
            len,
            0,
        );
        let end = resolve_index(
            (args.len() > 2 && !args.get(heap, 2).is_nullish(heap))
                .then(|| args.get(heap, 2).as_number(heap))
                .flatten(),
            len,
            len,
        );
        for i in start..end {
            Object::store_array_element(heap, &scope, &obj, i, &value);
        }
        Ok(obj.get(heap).erase())
    })
}

pub fn reverse<'a>(ctx: HostCtx<'a>, call: CallInfo<'_>, _args: Args) -> Result<Value<'a>> {
    let HostCtx { heap, state, .. } = ctx;
    state.handle_scope(|scope| {
        let obj = array_receiver(heap, state, &scope, call.receiver)?;
        require_mutable(heap, state, obj)?;
        let len = obj.get(heap).length();
        for i in 0..(len / 2) {
            let j = len - 1 - i;
            let left = scope.handle(read_element(heap, obj, i));
            let right = scope.handle(read_element(heap, obj, j));
            Object::store_array_element(heap, &scope, &obj, i, &right);
            Object::store_array_element(heap, &scope, &obj, j, &left);
        }
        Ok(obj.get(heap).erase())
    })
}

fn join_with<'a>(
    vm: &VM,
    heap: &'a mut Heap,
    state: &ThreadState,
    receiver: Handle<'_, Dynamic>,
    sep: &str,
) -> Result<Value<'a>> {
    state.handle_scope(|scope| {
        let obj = array_receiver(heap, state, &scope, receiver)?;
        let len = obj.get(heap).length();
        let mut out = String::new();
        for i in 0..len {
            if i > 0 {
                out.push_str(sep);
            }
            let item = scope.handle(read_element(heap, obj, i));
            if item.get(heap).is_nullish(heap) {
                continue;
            }
            let text = scope.handle(Object::to_string(vm, heap, state, item)?);
            if let Some(dense) = text.get(heap).cast::<DenseString>(heap) {
                out.push_str(&dense.to_rust_string(heap));
            }
        }
        let result = DenseString::from_utf8(heap, &scope, &out);
        Ok(result.get(heap).erase())
    })
}

pub fn join<'a>(ctx: HostCtx<'a>, call: CallInfo<'_>, args: Args) -> Result<Value<'a>> {
    let HostCtx {
        vm, heap, state, ..
    } = ctx;
    let sep = if args.is_empty() || args.get(heap, 0).is_nullish(heap) {
        ",".to_string()
    } else {
        let sep_arg = args.get_handle(heap, 0);
        state.handle_scope(|scope| -> Result<String> {
            let sep_val = scope.handle(Object::to_string(vm, heap, state, sep_arg)?);
            Ok(sep_val
                .get(heap)
                .cast::<DenseString>(heap)
                .map(|s| s.to_rust_string(heap))
                .unwrap_or_default())
        })?
    };
    join_with(vm, heap, state, call.receiver, &sep)
}

pub fn to_string<'a>(ctx: HostCtx<'a>, call: CallInfo<'_>, _args: Args) -> Result<Value<'a>> {
    let HostCtx {
        vm, heap, state, ..
    } = ctx;
    join_with(vm, heap, state, call.receiver, ",")
}

pub fn includes<'a>(ctx: HostCtx<'a>, call: CallInfo<'_>, args: Args) -> Result<Value<'a>> {
    let HostCtx { heap, state, .. } = ctx;
    state.handle_scope(|scope| {
        let obj = array_receiver(heap, state, &scope, call.receiver)?;
        let target = args.get(heap, 0);
        let len = obj.get(heap).length();
        for i in 0..len {
            let item = read_element(heap, obj, i);
            if ops::equals(heap, item, target) {
                return Ok(Convert::boolean(heap, true));
            }
        }
        Ok(Convert::boolean(heap, false))
    })
}

pub fn for_each<'a>(ctx: HostCtx<'a>, call: CallInfo<'_>, args: Args) -> Result<Value<'a>> {
    let HostCtx {
        vm,
        runtime,
        heap,
        state,
    } = ctx;
    state.handle_scope(|scope| {
        let obj = array_receiver(heap, state, &scope, call.receiver)?;
        let callback = args.get_handle(heap, 0);
        let len = obj.get(heap).length();
        let receiver = heap.known().null.get_handle(heap, &scope).erase();
        for i in 0..len {
            let item = scope.handle(read_element(heap, obj, i));
            let index = scope.handle(Smi::new(i as i64).into_value());
            let call_args = [receiver, item, index, obj.erase()];
            let staged = scope.stage_handles(&call_args);
            HostCtx::enter(vm, runtime, heap, state, callback, staged, None)?;
        }
        Ok(obj.get(heap).erase())
    })
}

fn compare_values(
    vm: &VM,
    runtime: &dyn ErasedRuntimeState,
    heap: &mut Heap,
    state: &ThreadState,
    scope: &HandleScope<'_>,
    compare: Option<Handle<'_, Dynamic>>,
    a: Handle<'_, Dynamic>,
    b: Handle<'_, Dynamic>,
) -> Result<Ordering> {
    if let Some(cmp_fn) = compare {
        let receiver = heap.known().null.get_handle(heap, scope).erase();
        let call_args = [
            receiver,
            scope.handle(a.get(heap)),
            scope.handle(b.get(heap)),
        ];
        let staged = scope.stage_handles(&call_args);
        let result = scope.handle(HostCtx::enter(
            vm, runtime, heap, state, cmp_fn, staged, None,
        )?);
        let ord = match result.get(heap).as_number(heap) {
            Some(n) if n < 0.0 => Ordering::Less,
            Some(n) if n > 0.0 => Ordering::Greater,
            _ => Ordering::Equal,
        };
        return Ok(ord);
    }
    let a_val = scope.handle(Object::to_string(vm, heap, state, a)?);
    let a_str = a_val
        .get(heap)
        .cast::<DenseString>(heap)
        .map(|s| s.to_rust_string(heap))
        .unwrap_or_default();
    let b_val = scope.handle(Object::to_string(vm, heap, state, b)?);
    let b_str = b_val
        .get(heap)
        .cast::<DenseString>(heap)
        .map(|s| s.to_rust_string(heap))
        .unwrap_or_default();
    Ok(a_str.cmp(&b_str))
}

pub fn sort<'a>(ctx: HostCtx<'a>, call: CallInfo<'_>, args: Args) -> Result<Value<'a>> {
    let HostCtx {
        vm,
        runtime,
        heap,
        state,
    } = ctx;
    state.handle_scope(|scope| {
        let obj = array_receiver(heap, state, &scope, call.receiver)?;
        require_mutable(heap, state, obj)?;
        let compare = (!args.is_empty() && !args.get(heap, 0).is_nullish(heap))
            .then(|| args.get_handle(heap, 0));
        let len = obj.get(heap).length();
        if len <= 1 {
            return Ok(obj.get(heap).erase());
        }
        let mut items = Vec::with_capacity(len);
        for i in 0..len {
            items.push(scope.handle(read_element(heap, obj, i)));
        }
        let mut error = None;
        items.sort_by(|a, b| {
            if error.is_some() {
                return Ordering::Equal;
            }
            match compare_values(vm, runtime, heap, state, &scope, compare, *a, *b) {
                Ok(ord) => ord,
                Err(err) => {
                    error = Some(err);
                    Ordering::Equal
                }
            }
        });
        if let Some(err) = error {
            return Err(err);
        }
        for (i, item) in items.iter().enumerate() {
            Object::store_array_element(heap, &scope, &obj, i, item);
        }
        Ok(obj.get(heap).erase())
    })
}
