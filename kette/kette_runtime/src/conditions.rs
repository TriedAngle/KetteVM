use crate::KetteRuntime;
use kette_compiler::HANDLER_TAG_ABORT;
use vm_core::{
    ActiveRestart, Alloc, Args, Array, Atom, CallInfo, CallableInfoObject, Conditions, DenseString,
    Dynamic, Errors, FixedArray, GcInit, GcSlot, Handle, Header, Heap, HostCtx, IdentityHash, Map,
    Object, RefMode, RefTypes, Result, Smi, ThreadState, VM, Value, VmError, bail, gc_object,
};

#[gc_object(hash)]
pub struct RestartObject {
    pub header: Header,
    pub name: GcSlot<Dynamic>,
    pub report: GcSlot<Dynamic>,
    pub token: Smi,
    pub identity_hash: GcSlot<Smi>,
}

pub struct RestartInit<M: RefTypes> {
    pub map: M::Ref<Map>,
    pub name: M::Ref<Dynamic>,
    pub report: M::Ref<Dynamic>,
    pub token: u64,
}

impl IdentityHash for RestartObject {
    #[inline]
    fn identity_hash_slot(&self) -> &GcSlot<Smi> {
        &self.identity_hash
    }
}

impl<M: RefTypes> GcInit<M> for RestartInit<M> {
    type Target = RestartObject;

    fn init<'h, const YOUNG: bool>(self, dst: &mut Alloc<'_, RestartObject>, heap: &'h Heap)
    where
        M: RefMode<'h>,
    {
        dst.header.map.init_value(M::get(self.map, heap));
        dst.name.init_value(M::get(self.name, heap));
        dst.report.init_value(M::get(self.report, heap));
        dst.token = Smi::new(self.token as i64);
        dst.identity_hash.set_smi(Smi::new(0));
    }
}

pub fn resume<'a>(ctx: HostCtx<'a>, _call: CallInfo<'_>, args: Args) -> Result<Value<'a>> {
    let HostCtx { heap, state, .. } = ctx;
    state.handle_scope(|scope| {
        let value = if args.is_empty() {
            heap.known().null.get_handle(heap, scope).erase()
        } else {
            args.get_handle(heap, 0)
        };
        Err(Conditions::resume(heap, state, value))
    })
}

pub fn abort<'a>(ctx: HostCtx<'a>, _call: CallInfo<'_>, args: Args) -> Result<Value<'a>> {
    let HostCtx { heap, state, .. } = ctx;
    state.handle_scope(|scope| {
        let value = if args.is_empty() {
            heap.known().null.get_handle(heap, scope).erase()
        } else {
            args.get_handle(heap, 0)
        };
        Err(Conditions::unwind_handler(
            heap,
            state,
            HANDLER_TAG_ABORT,
            value,
        ))
    })
}

pub fn unwind_handler<'a>(ctx: HostCtx<'a>, _call: CallInfo<'_>, args: Args) -> Result<Value<'a>> {
    let HostCtx { heap, state, .. } = ctx;
    let tag = Smi::decode(args.get(heap, 0).raw()).map_or(0, |s| s.value() as i32);
    let payload = args.get_handle(heap, 1);
    Err(Conditions::unwind_handler(heap, state, tag, payload))
}

pub fn invoke_restart<'a>(ctx: HostCtx<'a>, _call: CallInfo<'_>, args: Args) -> Result<Value<'a>> {
    let realm = ctx.realm();
    let HostCtx {
        vm, heap, state, ..
    } = ctx;
    state.handle_scope(|scope| {
        let target = args.get_handle(heap, 0);
        let rest: Vec<Value<'_>> = (1..args.len()).map(|i| args.get(heap, i)).collect();
        let staged = scope.stage(&rest);
        let packed =
            scope.handle(Array::from_values_in_realm(heap, scope, realm, staged).erase());
        invoke_restart_target(vm, heap, state, target, packed)
    })
}

pub fn find_restart<'a>(ctx: HostCtx<'a>, _call: CallInfo<'_>, args: Args) -> Result<Value<'a>> {
    let HostCtx {
        vm, heap, state, ..
    } = ctx;
    let kette = vm.runtime::<KetteRuntime>();
    state.handle_scope(|scope| {
        let name = args.get_handle(heap, 0);
        let condition = (args.len() > 1).then(|| args.get_handle(heap, 1));
        let map = kette.known.restart_map.get_handle(heap, scope);
        match lookup_restart(vm, heap, state, name, condition)? {
            Some(restart) => materialize_restart(vm, heap, state, restart, map),
            None => Ok(heap.known().null.get(heap).erase()),
        }
    })
}

pub fn compute_restarts<'a>(
    ctx: HostCtx<'a>,
    _call: CallInfo<'_>,
    args: Args,
) -> Result<Value<'a>> {
    let HostCtx {
        vm, heap, state, ..
    } = ctx;
    let kette = vm.runtime::<KetteRuntime>();
    let restarts = Conditions::collect_restarts(heap, state);
    state.handle_scope(|scope| {
        let condition = (!args.is_empty()).then(|| args.get_handle(heap, 0));
        let map = kette.known.restart_map.get_handle(heap, scope);
        let mut items = Vec::new();
        for restart in restarts {
            if restart_matches(vm, heap, state, restart, None, condition)? {
                let obj = materialize_restart(vm, heap, state, restart, map)?;
                items.push(scope.handle(obj));
            }
        }
        let staged = scope.stage_handles(&items);
        let array_map = kette.realm.array_map.get_handle(heap, scope);
        Ok(Array::from_values_with_map(heap, scope, array_map, staged).erase())
    })
}

pub fn restart_name<'a>(ctx: HostCtx<'a>, call: CallInfo<'_>, _args: Args) -> Result<Value<'a>> {
    let HostCtx { heap, state, .. } = ctx;
    let Some(restart) = call.receiver.get(heap).cast::<RestartObject>(heap) else {
        bail!(heap, state, VmError::InvalidOperandType);
    };
    Ok(restart.name.get(heap))
}

pub fn restart_report<'a>(ctx: HostCtx<'a>, call: CallInfo<'_>, _args: Args) -> Result<Value<'a>> {
    let HostCtx { heap, state, .. } = ctx;
    let Some(restart) = call.receiver.get(heap).cast::<RestartObject>(heap) else {
        bail!(heap, state, VmError::InvalidOperandType);
    };
    Ok(restart.report.get(heap))
}

pub fn restart_invoke<'a>(ctx: HostCtx<'a>, call: CallInfo<'_>, args: Args) -> Result<Value<'a>> {
    let realm = ctx.realm();
    let HostCtx {
        vm, heap, state, ..
    } = ctx;
    state.handle_scope(|scope| {
        let rest: Vec<Value<'_>> = (0..args.len()).map(|i| args.get(heap, i)).collect();
        let staged = scope.stage(&rest);
        let packed =
            scope.handle(Array::from_values_in_realm(heap, scope, realm, staged).erase());
        invoke_restart_target(vm, heap, state, call.receiver, packed)
    })
}

pub fn restart_to_string<'a>(
    ctx: HostCtx<'a>,
    call: CallInfo<'_>,
    _args: Args,
) -> Result<Value<'a>> {
    let HostCtx {
        vm, heap, state, ..
    } = ctx;
    state.handle_scope(|scope| {
        let Some(restart) = call.receiver.get(heap).cast::<RestartObject>(heap) else {
            bail!(heap, state, VmError::InvalidOperandType);
        };
        let name_val = restart.name.get(heap);
        let report_val = scope.handle(restart.report.get(heap));
        let name_str = if let Some(atom) = name_val.cast::<Atom>(heap) {
            format!(":{}", atom.name(heap).to_rust_string(heap))
        } else {
            "<unnamed>".to_string()
        };
        let text = if !report_val.get(heap).is_nullish(heap) {
            let r = scope.handle(Object::to_string(vm, heap, state, report_val)?);
            let r_str = r
                .get(heap)
                .cast::<DenseString>(heap)
                .map(|s| s.to_rust_string(heap))
                .unwrap_or_default();
            format!("Restart({name_str}: {r_str})")
        } else {
            format!("Restart({name_str})")
        };
        Ok(DenseString::from_utf8(heap, scope, &text).get(heap).erase())
    })
}

fn invoke_restart_target<'h>(
    vm: &VM,
    heap: &'h mut Heap,
    state: &ThreadState,
    target: Handle<'_, Dynamic>,
    args: Handle<'_, Dynamic>,
) -> Result<Value<'h>> {
    let Some(restart) = lookup_restart(vm, heap, state, target, None)? else {
        let label = restart_label(heap, target.get(heap));
        return Err(Errors::throw_with(
            heap,
            state,
            VmError::NoActiveRestart,
            &label,
        ));
    };
    Err(Conditions::unwind_to_restart(heap, state, restart, args))
}

fn lookup_restart(
    vm: &VM,
    heap: &mut Heap,
    state: &ThreadState,
    target: Handle<'_, Dynamic>,
    condition: Option<Handle<'_, Dynamic>>,
) -> Result<Option<ActiveRestart>> {
    let restarts = Conditions::collect_restarts(heap, state);
    if let Some(atom) = target.get(heap).cast::<Atom>(heap) {
        let id = atom.id();
        for restart in restarts {
            if restart_matches(vm, heap, state, restart, Some(id), condition)? {
                return Ok(Some(restart));
            }
        }
        Ok(None)
    } else if let Some(restart) = target.get(heap).cast::<RestartObject>(heap) {
        let token = restart.token.value() as u64;
        Ok(restarts.into_iter().find(|r| r.token() == token))
    } else {
        Ok(None)
    }
}

fn restart_meta_parts<'h>(
    heap: &'h Heap,
    state: &ThreadState,
    restart: ActiveRestart,
) -> (Value<'h>, Option<Value<'h>>, Option<Value<'h>>) {
    let raw = state
        .stack()
        .frame_header(restart.frame_base)
        .constants(heap)
        .at(heap, restart.meta_const);
    if let Some(arr) = raw.cast::<FixedArray>(heap)
        && arr.len() >= 3
    {
        (
            arr.at(heap, 0),
            Some(arr.at(heap, 1)),
            Some(arr.at(heap, 2)),
        )
    } else {
        (raw, None, None)
    }
}

fn restart_matches(
    vm: &VM,
    heap: &mut Heap,
    state: &ThreadState,
    restart: ActiveRestart,
    name_id: Option<u32>,
    condition: Option<Handle<'_, Dynamic>>,
) -> Result<bool> {
    state.handle_scope(|scope| {
        let (name_val, _, test_val) = restart_meta_parts(heap, state, restart);
        if let Some(expected) = name_id
            && name_val
                .cast::<Atom>(heap)
                .is_none_or(|a| a.id() != expected)
        {
            return Ok(false);
        }
        if let Some(cond) = condition
            && !cond.get(heap).is_nullish(heap)
            && let Some(cond_reg) = restart.cond_reg
        {
            let bound = state.stack().reg(heap, restart.frame_base, cond_reg);
            if !bound.is_nullish(heap) && bound.raw() != cond.get(heap).raw() {
                return Ok(false);
            }
        }
        let Some(test_info) = test_val.and_then(|v| v.cast::<CallableInfoObject>(heap)) else {
            return Ok(true);
        };
        let info = scope.handle(test_info);
        let test_fn =
            Conditions::create_frame_closure(heap, state, scope, restart.frame_base, info);
        let undefined = heap.known().undefined.get(heap).erase();
        let cond_arg =
            condition.map_or_else(|| heap.known().null.get(heap).erase(), |c| c.get(heap));
        let args = scope.stage(&[undefined, cond_arg]);
        let res = scope.handle(HostCtx::enter(
            vm,
            state.runtime(vm, heap),
            heap,
            state,
            test_fn,
            args,
            None,
        )?);
        Ok(res.get(heap).is_truthy(heap))
    })
}

fn materialize_restart<'h>(
    vm: &VM,
    heap: &'h mut Heap,
    state: &ThreadState,
    restart: ActiveRestart,
    restart_map: Handle<'_, Map>,
) -> Result<Value<'h>> {
    state.handle_scope(|scope| {
        let (name_raw, report_raw, _) = restart_meta_parts(heap, state, restart);
        let name = scope.handle(name_raw);
        let report = if let Some(info) = report_raw.and_then(|v| v.cast::<CallableInfoObject>(heap))
        {
            let info = scope.handle(info);
            let report_fn =
                Conditions::create_frame_closure(heap, state, scope, restart.frame_base, info);
            let undefined = heap.known().undefined.get(heap).erase();
            let args = scope.stage(&[undefined]);
            scope.handle(HostCtx::enter(
                vm,
                state.runtime(vm, heap),
                heap,
                state,
                report_fn,
                args,
                None,
            )?)
        } else if let Some(v) = report_raw {
            scope.handle(v)
        } else {
            scope.handle(heap.known().null.get(heap).erase())
        };
        Ok(heap
            .alloc(RestartInit {
                map: restart_map,
                name,
                report,
                token: restart.token(),
            })
            .erase())
    })
}

fn restart_label(heap: &Heap, value: Value<'_>) -> String {
    if let Some(atom) = value.cast::<Atom>(heap) {
        format!(":{}", atom.name(heap).to_rust_string(heap))
    } else if let Some(restart) = value.cast::<RestartObject>(heap) {
        if let Some(atom) = restart.name.get(heap).cast::<Atom>(heap) {
            format!(":{}", atom.name(heap).to_rust_string(heap))
        } else {
            "<restart>".to_string()
        }
    } else if let Some(s) = value.cast::<DenseString>(heap) {
        s.to_rust_string(heap)
    } else {
        "<restart>".to_string()
    }
}
