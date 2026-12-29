//! ES 20.4: Symbol objects.
use crate::{JSRuntime, register_natives};
use vm_core::{
    Alloc, Args, CallInfo, DenseString, Errors, FixedArray, GcInit, GcSlot, Handle, HandleScope,
    Header, Heap, HoleArrayInit, HostCtx, IdentityHash, IsSlotName, Map, MapKind, Object, RefMode,
    RefTypes, Smi, VM, Value, VmError, bail, gc_object,
};

#[gc_object(hash)]
pub struct Symbol {
    pub header: Header,
    pub description: GcSlot<Option<DenseString>>,
    pub identity_hash: GcSlot<Smi>,
}

const _: () = {
    const fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<Symbol>();
};

impl IdentityHash for Symbol {
    #[inline]
    fn identity_hash_slot(&self) -> &GcSlot<Smi> {
        &self.identity_hash
    }
}

impl IsSlotName for Symbol {}

pub struct SymbolInit<M: RefTypes> {
    pub map: M::Ref<Map>,
    pub description: Option<M::Ref<DenseString>>,
}

impl Symbol {
    pub fn description<'a>(&self, heap: &'a Heap) -> Value<'a> {
        match self.description.get(heap) {
            Some(text) => text.erase(),
            None => heap.known().undefined.get(heap).erase(),
        }
    }
}

impl<M: RefTypes> GcInit<M> for SymbolInit<M> {
    type Target = Symbol;

    #[inline]
    fn init<'h, const YOUNG: bool>(self, dst: &mut Alloc<'_, Symbol>, heap: &'h Heap)
    where
        M: RefMode<'h>,
    {
        let map = M::get(self.map, heap);
        let description = self.description.map(|text| M::get(text, heap));
        dst.header.map.init_value(map);
        dst.description
            .write_init::<YOUNG>(heap, &*dst, description);
        dst.identity_hash.set_smi(Smi::new(0));
    }
}

register_natives! {
    symbol -> symbol_constructor,
    symbol_description -> symbol_prototype_description,
    symbol_to_string -> symbol_prototype_to_string,
    symbol_value_of -> symbol_prototype_value_of,
    symbol_to_primitive -> symbol_prototype_to_primitive,
    symbol_for,
    symbol_key_for,
}

/// `Symbol ( [ description ] )`
/// [ES 20.4.1.1](https://tc39.es/ecma262/#sec-symbol-constructor)
/// Creates a new Symbol whose `[[Description]]` is `description` (or
/// `undefined`); `new Symbol()` is a TypeError.
fn symbol_constructor<'a>(
    ctx: HostCtx<'a>,
    call: CallInfo<'_>,
    args: Args,
) -> vm_core::Result<Value<'a>> {
    let HostCtx {
        vm, heap, state, ..
    } = ctx;
    if call.new_target.is_some() {
        bail!(heap, state, VmError::InvalidOperandType);
    }
    state.handle_scope(|scope| -> vm_core::Result<Value<'_>> {
        let description = scope.handle(args.get(heap, 0));
        let symbol_map = vm
            .runtime::<JSRuntime>()
            .known
            .symbol_map
            .get_handle(heap, &scope);
        if description.get(heap) == vm.known().undefined.get(heap).erase() {
            return Ok(heap
                .alloc(SymbolInit {
                    map: symbol_map,
                    description: None,
                })
                .erase());
        }
        let description = scope.handle(Object::to_string(vm, heap, state, description)?);
        let description = scope
            .cast::<DenseString>(heap, description.get(heap))
            .expect("ToString returns a String");
        Ok(heap
            .alloc(SymbolInit {
                map: symbol_map,
                description: Some(description),
            })
            .erase())
    })
}

/// `get Symbol.prototype.description`
/// [ES 20.4.3.2](https://tc39.es/ecma262/#sec-symbol.prototype.description)
/// Returns the `[[Description]]` of the receiver.
fn symbol_prototype_description<'a>(
    ctx: HostCtx<'a>,
    call: CallInfo<'_>,
    _args: Args,
) -> vm_core::Result<Value<'a>> {
    let HostCtx { heap, state, .. } = ctx;
    state.handle_scope(|scope| {
        Ok(
            match this_symbol_value(heap, &scope, call.receiver.get(heap)) {
                Some(symbol) => symbol.get(heap).as_ref().description(heap),
                None => {
                    bail!(heap, state, VmError::IncompatibleSymbolReceiver);
                }
            },
        )
    })
}

/// `Symbol.prototype.toString ( )`
/// [ES 20.4.3.3](https://tc39.es/ecma262/#sec-symbol.prototype.tostring)
/// Returns `"Symbol(" + description + ")"`.
fn symbol_prototype_to_string<'a>(
    ctx: HostCtx<'a>,
    call: CallInfo<'_>,
    _args: Args,
) -> vm_core::Result<Value<'a>> {
    let HostCtx { heap, state, .. } = ctx;
    state.handle_scope(|scope| {
        let receiver = scope.handle(call.receiver.get(heap));
        let Some(symbol) = this_symbol_value(heap, &scope, receiver.get(heap)) else {
            bail!(heap, state, VmError::IncompatibleSymbolReceiver);
        };
        Ok(descriptive_string(heap, &scope, symbol).get(heap).erase())
    })
}

/// `Symbol.prototype.valueOf ( )`
/// [ES 20.4.3.4](https://tc39.es/ecma262/#sec-symbol.prototype.valueof)
/// Returns the receiver's `[[SymbolData]]`.
fn symbol_prototype_value_of<'a>(
    ctx: HostCtx<'a>,
    call: CallInfo<'_>,
    _args: Args,
) -> vm_core::Result<Value<'a>> {
    let HostCtx { heap, state, .. } = ctx;
    state.handle_scope(
        |scope| match this_symbol_value(heap, &scope, call.receiver.get(heap)) {
            Some(symbol) => Ok(symbol.get(heap).erase()),
            None => Err(Errors::throw(
                heap,
                state,
                VmError::IncompatibleSymbolReceiver,
            )),
        },
    )
}

/// `Symbol.prototype [ %Symbol.toPrimitive% ] ( hint )`
/// [ES 20.4.3.5](https://tc39.es/ecma262/#sec-symbol.prototype-@@toprimitive)
/// Returns the receiver's symbol; `hint` is ignored.
fn symbol_prototype_to_primitive<'a>(
    ctx: HostCtx<'a>,
    call: CallInfo<'_>,
    args: Args,
) -> vm_core::Result<Value<'a>> {
    symbol_prototype_value_of(ctx, call, args)
}

/// `Symbol.for ( key )`
/// [ES 20.4.2.4](https://tc39.es/ecma262/#sec-symbol.for)
/// Returns the registered symbol for `key`, registering a new one on first use.
fn symbol_for<'a>(ctx: HostCtx<'a>, _call: CallInfo<'_>, args: Args) -> vm_core::Result<Value<'a>> {
    let HostCtx {
        vm, heap, state, ..
    } = ctx;
    state.handle_scope(|scope| -> vm_core::Result<Value<'_>> {
        let key = scope.handle(args.get(heap, 0));
        let key = scope.handle(Object::to_string(vm, heap, state, key)?);
        let key = scope
            .cast::<DenseString>(heap, key.get(heap))
            .expect("ToString returns a String");
        let js_known = &vm.runtime::<JSRuntime>().known;
        let table = js_known.global_symbol_registry.get(heap);
        for index in (0..table.len()).step_by(2) {
            let Some(registered) = table.as_ref().at(heap, index).cast::<DenseString>(heap) else {
                continue;
            };
            if registered.as_ref().content_eq(heap, key.get(heap)) {
                return Ok(table.as_ref().at(heap, index + 1));
            }
        }
        let symbol_map = js_known.symbol_map.get_handle(heap, &scope);
        let symbol = heap.alloc_handle(
            &scope,
            SymbolInit {
                map: symbol_map,
                description: Some(key),
            },
        );
        register_symbol(vm, heap, &scope, key, symbol);
        Ok(symbol.get(heap).erase())
    })
}

/// `Symbol.keyFor ( symbol )`
/// [ES 20.4.2.8](https://tc39.es/ecma262/#sec-symbol.keyfor)
/// Returns the registry key of `symbol`, or `undefined` when it was not
/// created by `Symbol.for`.
fn symbol_key_for<'a>(
    ctx: HostCtx<'a>,
    _call: CallInfo<'_>,
    args: Args,
) -> vm_core::Result<Value<'a>> {
    let HostCtx {
        vm, heap, state, ..
    } = ctx;
    state.handle_scope(|scope| {
        let symbol = scope.handle(args.get(heap, 0));
        let Some(symbol) = symbol.get(heap).cast::<Symbol>(heap) else {
            bail!(heap, state, VmError::InvalidOperandType);
        };
        let table = vm
            .runtime::<JSRuntime>()
            .known
            .global_symbol_registry
            .get(heap);
        for index in (0..table.as_ref().len()).step_by(2) {
            if table.as_ref().at(heap, index + 1) == symbol.erase() {
                return Ok(table.as_ref().at(heap, index));
            }
        }
        Ok(vm.known().undefined.get(heap).erase())
    })
}

/// `SymbolDescriptiveString ( symbol )`
/// [ES 20.4.3.3.1](https://tc39.es/ecma262/#sec-symboldescriptivestring)
/// `"Symbol(" + (description or "") + ")"`.
pub fn descriptive_string<'s>(
    heap: &mut Heap,
    scope: &'s HandleScope<'_>,
    symbol: Handle<'_, Symbol>,
) -> Handle<'s, DenseString> {
    let description = symbol.get(heap).as_ref().description(heap);
    let description = if description == heap.known().undefined.get(heap).erase() {
        heap.known().strings.empty.get(heap).erase()
    } else {
        description
    };
    let text = description
        .cast::<DenseString>(heap)
        .expect("[[Description]] is a String");
    let mut units: Vec<u16> = Vec::with_capacity(text.as_ref().len() + 8);
    units.extend("Symbol(".encode_utf16());
    text.as_ref().data(heap).write_units(&mut units);
    units.push(')' as u16);
    DenseString::from_units(heap, scope, &units)
}

/// `ThisSymbolValue ( arg )`
/// [ES 20.4.3.4.1](https://tc39.es/ecma262/#sec-thissymbolvalue)
/// The primitive itself, or the `[[SymbolData]]` of a Symbol wrapper.
fn this_symbol_value<'s>(
    heap: &Heap,
    scope: &'s HandleScope<'_>,
    value: Value<'_>,
) -> Option<Handle<'s, Symbol>> {
    if let Some(symbol) = value.cast::<Symbol>(heap) {
        return Some(scope.handle(symbol));
    }
    let object = value.as_object(heap)?;
    if !object.map(heap).kind().contains(MapKind::PRIMITIVE_WRAPPER) {
        return None;
    }
    let symbol = object.slots(heap).at(heap, 0).cast::<Symbol>(heap)?;
    Some(scope.handle(symbol))
}

/// Appends `[key, symbol]` to the `[[GlobalSymbolRegistry]]`.
fn register_symbol(
    vm: &VM,
    heap: &mut Heap,
    scope: &HandleScope<'_>,
    key: Handle<'_, DenseString>,
    symbol: Handle<'_, Symbol>,
) {
    let js_known = &vm.runtime::<JSRuntime>().known;
    let length = js_known.global_symbol_registry.get(heap).as_ref().len();
    let table: Handle<'_, FixedArray> = heap.alloc_handle(scope, HoleArrayInit { len: length + 2 });
    // re-read the registry: the allocation above may have moved it
    let registry = js_known.global_symbol_registry.get(heap);
    for index in 0..length {
        table
            .get(heap)
            .as_ref()
            .set(heap, index, registry.as_ref().at(heap, index));
    }
    table
        .get(heap)
        .as_ref()
        .set(heap, length, key.get(heap).erase());
    table
        .get(heap)
        .as_ref()
        .set(heap, length + 1, symbol.get(heap).erase());
    // a root slot is scanned by every collection, so no remembered-set
    // entry is needed for the young table
    js_known.global_symbol_registry.init_value(table.get(heap));
}
