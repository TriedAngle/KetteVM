//! ECMAScript value conversion, primitive boxing, and builtin tag helpers.

use crate::JSRuntime;
use crate::known::JsKnown;
use vm_core::{
    DenseString, Dynamic, ExternalString, FixedArrayInit, Float, Handle, HandleScope, Heap,
    HeapObject, HeapRef, Map, MapKind, Object, ObjectInit, Result, ThreadState, Utf8String, VM,
    Value, VmError, WellKnown, bail,
};

#[derive(Copy, Clone, PartialEq, Eq)]
pub enum WrapperKind {
    Number,
    Boolean,
    String,
}

impl WrapperKind {
    pub fn classify(heap: &Heap, roots: &WellKnown, v: Value<'_>) -> Option<WrapperKind> {
        if v.is_smi() {
            return Some(WrapperKind::Number);
        }
        if v == roots.true_object.get(heap) || v == roots.false_object.get(heap) {
            return Some(WrapperKind::Boolean);
        }
        let obj = v.as_heap_object()?.with_map(heap);
        if obj.cast::<Float>().is_some() {
            Some(WrapperKind::Number)
        } else if obj.cast::<DenseString>().is_some()
            || obj.cast::<Utf8String>().is_some()
            || obj.cast::<ExternalString>().is_some()
        {
            Some(WrapperKind::String)
        } else {
            None
        }
    }

    pub fn wrapper_map<'a>(self, heap: &'a Heap, known: &'a JsKnown) -> HeapRef<'a, Map> {
        match self {
            WrapperKind::Number => known.number_wrapper_map.get(heap),
            WrapperKind::Boolean => known.boolean_wrapper_map.get(heap),
            WrapperKind::String => known.string_wrapper_map.get(heap),
        }
    }
}

pub struct JsConvert;

impl JsConvert {
    pub fn wrapper_value<'h>(
        value: Value<'h>,
        heap: &'h Heap,
        roots: &WellKnown,
        kind: WrapperKind,
    ) -> Option<Value<'h>> {
        if WrapperKind::classify(heap, roots, value) == Some(kind) {
            return Some(value);
        }
        let obj = value.cast::<Object>(heap)?;
        let map = obj.map(heap);
        if !map.kind().contains(MapKind::PRIMITIVE_WRAPPER) {
            return None;
        }
        let inner = obj.slots(heap).at(heap, 0);
        (WrapperKind::classify(heap, roots, inner) == Some(kind)).then_some(inner)
    }

    pub fn this_value<'h>(
        vm: &'h VM,
        heap: &'h mut Heap,
        state: &'h ThreadState,
        receiver: Handle<'_, Dynamic>,
    ) -> Result<Value<'h>> {
        state.handle_scope(|scope| {
            let receiver = scope.handle(receiver.get(heap));
            if receiver.get(heap).is_nullish(heap) {
                let global = vm
                    .runtime::<JSRuntime>()
                    .realm
                    .global_object
                    .get_handle(heap, &scope);
                return Ok(global.erase().get(heap));
            }
            if !receiver.get(heap).is_primitive(heap) {
                return Ok(receiver.get(heap));
            }
            let object = Self::to_object(vm, heap, state, &scope, receiver)?;
            Ok(object.erase().get(heap))
        })
    }

    pub fn to_object<'s>(
        vm: &VM,
        heap: &mut Heap,
        state: &ThreadState,
        scope: &'s HandleScope<'_>,
        value: Handle<'_, Dynamic>,
    ) -> Result<Handle<'s, HeapObject>> {
        if value.get(heap).is_nullish(heap) {
            bail!(heap, state, VmError::CannotConvertNullishToObject);
        }
        if !value.get(heap).is_primitive(heap) {
            let obj = value
                .get(heap)
                .as_heap_object()
                .expect("non-primitive values are objects");
            return Ok(scope.handle(obj));
        }
        let known = vm.known();
        let js_known = &vm.runtime::<JSRuntime>().known;
        let map = if let Some(kind) = WrapperKind::classify(heap, known, value.get(heap)) {
            kind.wrapper_map(heap, js_known)
        } else if value.get(heap).is_symbol(heap) {
            js_known.symbol_wrapper_map.get(heap)
        } else {
            // TODO: BigInt and any future primitive wrapper kinds.
            bail!(heap, state, VmError::CannotConvertToObject);
        };
        let map = scope.handle(map);
        let value = scope.handle(value.get(heap));
        let slots = heap.alloc_handle(scope, FixedArrayInit::new(scope.stage(&[value.get(heap)])));
        let object = heap.alloc(ObjectInit::new(map).with_slots(slots));
        Ok(scope.handle(object.upcast()))
    }

    pub fn to_integer_or_infinity(
        vm: &VM,
        heap: &mut Heap,
        state: &ThreadState,
        value: Handle<'_, Dynamic>,
    ) -> Result<f64> {
        let n = Object::to_numeric(vm, heap, state, value)?;
        Ok(if n.is_nan() { 0.0 } else { n.trunc() })
    }

    #[inline(always)]
    pub fn to_absolute_index(
        vm: &VM,
        heap: &mut Heap,
        state: &ThreadState,
        value: Handle<'_, Dynamic>,
        length: u64,
    ) -> Result<f64> {
        let int = Self::to_integer_or_infinity(vm, heap, state, value)?;
        Ok(if int.is_finite() && int < 0.0 {
            length as f64 + int
        } else {
            int
        })
    }

    #[inline(always)]
    pub fn to_clamped_index(
        vm: &VM,
        heap: &mut Heap,
        state: &ThreadState,
        value: Handle<'_, Dynamic>,
        length: u64,
    ) -> Result<f64> {
        let index = Self::to_absolute_index(vm, heap, state, value, length)?;
        Ok(index.clamp(0.0, length as f64))
    }

    /// `Object.prototype.toString` builtinTag (ES 20.1.3.6 steps 6-14).
    pub fn builtin_tag(heap: &Heap, value: Value<'_>) -> Option<&'static str> {
        let Some(object) = value.as_heap_object() else {
            return Some("Object");
        };
        let object = object.with_map(heap);
        let kind = object.map().kind();
        if kind.is_array() {
            return Some("Array");
        }
        if kind.is_proxy() && Object::is_array(heap, value)? {
            return Some("Array");
        }
        if kind.is_arguments() {
            return Some("Arguments");
        }
        if kind.is_callable() {
            return Some("Function");
        }
        if kind.is_error() {
            return Some("Error");
        }
        if kind.contains(MapKind::PRIMITIVE_WRAPPER)
            && let Some(base) = object.cast::<Object>()
        {
            let value = base.slots(heap).at(heap, 0);
            return Some(match WrapperKind::classify(heap, heap.known(), value) {
                Some(WrapperKind::Boolean) => "Boolean",
                Some(WrapperKind::Number) => "Number",
                Some(WrapperKind::String) => "String",
                None => "Object",
            });
        }
        if kind.contains(MapKind::DATE) {
            return Some("Date");
        }
        // TODO: step 13 ("RegExp") once RegExp objects exist.
        Some("Object")
    }
}
