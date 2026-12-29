//! Intrinsic natives the VM owns rather than a front end: global declaration
//! instantiation (ES 9.1.1.4.16, shared by the JS front end and Kette) and
//! the array exotic object's `length` accessor.

#[cfg(feature = "jit")]
use crate::JitState;
use crate::{
    Args, BindingMode, CallInfo, CallableInfoObject, ContextObject, Convert, Dynamic,
    EdgeVisitable, FixedArray, Handle, HandleScope, Heap, HeapRef, HostCtx, INFO_GLOBAL,
    LookupMode, Object, PropertyDescriptor, PropertyLocation, Result, Runtime, RuntimeId,
    ScriptContextTable, SetupError, SlotFlags, Smi, ThreadObject, VM, Value, Visitor, VmError,
    bail, lookup::Hit, lookup::Lookup, tools::KetteTools,
};

fn array_length_get<'h>(ctx: HostCtx<'h>, call: CallInfo<'_>, _args: Args) -> Result<Value<'h>> {
    let HostCtx { heap, state, .. } = ctx;
    let Some(object) = call.receiver.get(heap).cast::<Object>(heap) else {
        bail!(heap, state, VmError::InvalidOperandType);
    };
    if !object.is_array_exotic(heap) {
        bail!(heap, state, VmError::InvalidOperandType);
    }
    Ok(Smi::new(object.length() as i64).into_value())
}

fn array_length_set<'h>(ctx: HostCtx<'h>, call: CallInfo<'_>, args: Args) -> Result<Value<'h>> {
    let HostCtx {
        vm, heap, state, ..
    } = ctx;
    state.handle_scope(|scope| {
        let holder = call.receiver;
        let value = args.get(heap, 0);
        let Some(obj) = holder.get(heap).cast::<Object>(heap) else {
            bail!(heap, state, VmError::InvalidOperandType);
        };
        if !obj.is_array_exotic(heap) {
            bail!(heap, state, VmError::InvalidOperandType);
        }
        let obj = scope.handle(obj);
        let value = scope.handle(value);
        let new_len = Object::anything_to_array_length(vm, heap, state, value)?;
        let length_name = vm.known().strings.length.get(heap);
        let writable = obj
            .get(heap)
            .map(heap)
            .descriptors()
            .iter()
            .find(|d| d.name(heap) == length_name)
            .is_some_and(|d| d.flags().is_writable());
        if !writable && new_len as usize != obj.get(heap).length() {
            return Ok(Convert::boolean(heap, false));
        }
        let shrunk = Object::set_array_length(heap, &scope, &obj, new_len as usize);
        Ok(Convert::boolean(heap, shrunk))
    })
}

#[derive(Default)]
pub struct VmCore;

impl EdgeVisitable for VmCore {
    fn visit_edges(&self, _visitor: &mut dyn Visitor) {}
}

impl Runtime for VmCore {
    const ID: RuntimeId = RuntimeId(0);

    fn setup(vm: &mut VM, _state: &mut Self) -> Result<(), SetupError> {
        let getter = vm.register_native(array_length_get);
        let setter = vm.register_native(array_length_set);
        debug_assert_eq!(setter.0, getter.0 + 1);
        let mut thread = vm.attach();
        thread.handle_scope(|_, heap, _, _| {
            heap.known().array_length_accessor.get(heap).set_natives(
                heap,
                Some(getter),
                Some(setter),
            );
        });
        drop(thread);
        KetteTools::install(vm)?;
        ThreadObject::install(vm)?;
        #[cfg(feature = "jit")]
        JitState::install_tools(vm)?;
        Ok(())
    }
}

// ---- global declarations ----
pub type GlobalDeclarations<'s> = (
    Vec<Handle<'s, Dynamic>>,
    Vec<Handle<'s, Dynamic>>,
    Vec<Handle<'s, CallableInfoObject>>,
);

impl VmCore {
    pub fn read_global_declarations<'s>(
        heap: &Heap,
        scope: &'s HandleScope<'_>,
        meta: HeapRef<'_, FixedArray>,
    ) -> Option<GlobalDeclarations<'s>> {
        let var_count = meta.at(heap, 0).to_i64().unwrap_or(0).max(0) as usize;
        let mut pos = 1;
        let mut vars = Vec::with_capacity(var_count);
        for _ in 0..var_count {
            vars.push(scope.handle(meta.at(heap, pos)));
            pos += 1;
        }
        let func_count = meta.at(heap, pos).to_i64().unwrap_or(0).max(0) as usize;
        pos += 1;
        let mut funcs = Vec::with_capacity(func_count);
        for _ in 0..func_count {
            funcs.push(scope.handle(meta.at(heap, pos)));
            pos += 1;
        }
        let mut infos = Vec::with_capacity(func_count);
        for _ in 0..func_count {
            let info = scope.cast::<CallableInfoObject>(heap, meta.at(heap, pos))?;
            infos.push(info);
            pos += 1;
        }
        Some((vars, funcs, infos))
    }

    pub fn global_property_flags_in(
        heap: &Heap,
        _scope: &HandleScope<'_>,
        global: Handle<'_, Dynamic>,
        name: Handle<'_, Dynamic>,
    ) -> Option<SlotFlags> {
        match Lookup::find_value(heap, global.get(heap), name.get(heap), LookupMode::Own) {
            Hit::Property(p) if matches!(p.location, PropertyLocation::MapSlot { .. }) => {
                Some(p.flags)
            }
            _ => None,
        }
    }

    pub fn can_declare_global_var_in(
        heap: &Heap,
        scope: &HandleScope<'_>,
        global: Handle<'_, Dynamic>,
        name: Handle<'_, Dynamic>,
    ) -> bool {
        if Self::global_property_flags_in(heap, scope, global, name).is_some() {
            return true;
        }
        global
            .get(heap)
            .as_heap_object()
            .is_some_and(|object| object.map(heap).kind().is_extendable())
    }

    pub fn can_declare_global_function_in(
        heap: &Heap,
        scope: &HandleScope<'_>,
        global: Handle<'_, Dynamic>,
        name: Handle<'_, Dynamic>,
    ) -> bool {
        let Some(flags) = Self::global_property_flags_in(heap, scope, global, name) else {
            return global
                .get(heap)
                .as_heap_object()
                .is_some_and(|object| object.map(heap).kind().is_extendable());
        };
        flags.is_configurable()
            || (!flags.is_accessor() && flags.is_writable() && flags.is_enumerable())
    }

    pub fn create_global_var_binding_in(
        heap: &mut Heap,
        scope: &HandleScope<'_>,
        global: Handle<'_, Dynamic>,
        name: Handle<'_, Dynamic>,
        deletable: bool,
    ) -> bool {
        if Self::global_property_flags_in(heap, scope, global, name).is_some() {
            return true;
        }
        let Some(global) = scope.cast::<Object>(heap, global.get(heap)) else {
            return false;
        };
        if !global.get(heap).map(heap).kind().is_extendable() {
            return false;
        }
        let key = scope.handle(name.get(heap).as_name());
        let value = heap.known().undefined.get_handle(heap, scope).erase();
        Object::define_own_property_ordinary(
            heap,
            scope,
            global,
            key,
            PropertyDescriptor::Data {
                value,
                writable: true,
                enumerable: true,
                configurable: deletable,
            },
        )
    }

    pub fn create_global_function_binding_in(
        heap: &mut Heap,
        scope: &HandleScope<'_>,
        global: Handle<'_, Dynamic>,
        name: Handle<'_, Dynamic>,
        value: Handle<'_, Dynamic>,
        deletable: bool,
    ) -> bool {
        let Some(global) = scope.cast::<Object>(heap, global.get(heap)) else {
            return false;
        };
        let global_value = scope.handle(global.get(heap).erase());
        let flags = Self::global_property_flags_in(heap, scope, global_value, name);
        let desc = match flags {
            Some(flags) if !flags.is_configurable() => PropertyDescriptor::Data {
                value,
                writable: flags.is_writable(),
                enumerable: flags.is_enumerable(),
                configurable: false,
            },
            _ => PropertyDescriptor::Data {
                value,
                writable: true,
                enumerable: true,
                configurable: deletable,
            },
        };
        let key = scope.handle(name.get(heap).as_name());
        Object::define_own_property_ordinary(heap, scope, global, key, desc)
    }

    pub fn declare_globals<'h>(
        ctx: HostCtx<'h>,
        _call: CallInfo<'_>,
        args: Args,
    ) -> Result<Value<'h>> {
        let realm = ctx.realm();
        let HostCtx {
            vm, heap, state, ..
        } = ctx;
        let declarations = args.get_handle(heap, 0);
        state.handle_scope(|scope| {
            let Some(meta) = scope.cast::<FixedArray>(heap, declarations.get(heap)) else {
                bail!(heap, state, VmError::InvalidOperandType);
            };
            let Some((vars, func_names, func_infos)) =
                Self::read_global_declarations(heap, &scope, meta.get(heap))
            else {
                bail!(heap, state, VmError::InvalidGlobalDeclarations);
            };

            let Some(context_value) = state.current_context(heap) else {
                unreachable!("no active frame");
            };
            let Some(context) = scope.cast::<ContextObject>(heap, context_value) else {
                unreachable!("frame context is not a context");
            };
            let lexical: Vec<(Handle<'_, Dynamic>, i64)> = {
                let scope_info = context.get(heap).scope_info.get(heap);
                (0..scope_info.local_count())
                    .filter(|&i| {
                        let info = scope_info.info(i);
                        BindingMode::from_info(info).is_lexical() && info & INFO_GLOBAL != 0
                    })
                    .map(|i| {
                        (
                            scope.handle(scope_info.name(heap, i).erase()),
                            scope_info.info(i),
                        )
                    })
                    .collect()
            };
            let realm = realm.expect("declare_globals requires an active realm");
            let global = realm.global_object.get_handle(heap, &scope);
            let global_value = global.erase();
            let table = realm.script_context_table.get_handle(heap, &scope);
            let repl_entry = context.get(heap).scope_info.get(heap).is_repl_context();

            for (name, mode) in &lexical {
                if let Some(found) = table.get(heap).lookup(heap, name.get(heap)) {
                    let existing = table
                        .get(heap)
                        .context(heap, found.context_index)
                        .scope_info
                        .get(heap);
                    let old_mode = BindingMode::from_info(found.info);
                    let new_mode = BindingMode::from_info(*mode);
                    let same_mode = old_mode == new_mode
                        || (old_mode == BindingMode::Let && new_mode == BindingMode::Class)
                        || (old_mode == BindingMode::Class && new_mode == BindingMode::Let);
                    let same_repl_mode = repl_entry
                        && existing.is_repl_context()
                        && same_mode
                        && new_mode.is_lexical();
                    if !same_repl_mode {
                        bail!(heap, state, VmError::InvalidDeclaration);
                    }
                }
                if Self::global_property_flags_in(heap, &scope, global_value, *name)
                    .is_some_and(|flags| !flags.is_configurable())
                {
                    bail!(heap, state, VmError::InvalidDeclaration);
                }
            }
            for name in vars.iter().chain(func_names.iter()) {
                if table.get(heap).lookup(heap, name.get(heap)).is_some() {
                    bail!(heap, state, VmError::InvalidDeclaration);
                }
            }
            for name in &func_names {
                if !Self::can_declare_global_function_in(heap, &scope, global_value, *name) {
                    bail!(heap, state, VmError::InvalidOperandType);
                }
            }
            for name in &vars {
                if !Self::can_declare_global_var_in(heap, &scope, global_value, *name) {
                    bail!(heap, state, VmError::InvalidOperandType);
                }
            }

            if !lexical.is_empty() {
                let table = ScriptContextTable::add(heap, &scope, table, context);
                realm.script_context_table.init_value(table.get(heap));
            }

            for (name, info) in func_names.iter().zip(func_infos.iter()) {
                let value = Object::create_closure(heap, &scope, realm, *info, context);
                let value = scope.handle(value.erase());
                if !Self::create_global_function_binding_in(
                    heap,
                    &scope,
                    global_value,
                    *name,
                    value,
                    false,
                ) {
                    bail!(heap, state, VmError::InvalidGlobalDeclaration);
                }
            }
            for name in &vars {
                if !Self::create_global_var_binding_in(heap, &scope, global_value, *name, false) {
                    bail!(heap, state, VmError::InvalidGlobalDeclaration);
                }
            }
            Ok(vm.known().undefined.get(heap).erase())
        })
    }
}
