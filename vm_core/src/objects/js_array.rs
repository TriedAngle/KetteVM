//! Array exotic object length policy: LengthOfArrayLike, ArraySetLength,
//! and the ToUint32/ToNumber pair ArraySetLength needs.

use crate::{
    Convert, Handle, HandleScope, Heap, Object, ProxyObject, Result, StringRef, Tagged,
    ThreadState, VM, Value, VmError, bail,
};

impl Object {
    /// `IsArray ( argument )`
    /// [ES 7.2.2](https://tc39.es/ecma262/#sec-isarray)
    /// Follows proxy targets; a revoked proxy yields `None`.
    pub fn is_array(heap: &Heap, value: Tagged<'_, Value>) -> Option<bool> {
        let mut value = value;
        loop {
            let Some(object) = value.as_heap_object() else {
                return Some(false);
            };
            let kind = object.map(heap).kind();
            if kind.is_array() {
                return Some(true);
            }
            if !kind.is_proxy() {
                return Some(false);
            }
            // Safety: the map kind proves the concrete ProxyObject layout.
            let proxy = unsafe { value.cast::<ProxyObject>() };
            let (target, handler) = proxy.parts(heap);
            if handler == heap.known().null.get(heap) {
                return None;
            }
            value = target;
        }
    }

    /// LengthOfArrayLike ( obj )
    /// [ES 7.3.18](https://tc39.es/ecma262/#sec-lengthofarraylike)
    /// Reads `length` and applies ToLength; arrays and strings take a fast
    /// path.
    pub fn length_of_array_like<'a>(
        vm: &'a VM,
        heap: &'a mut Heap,
        state: &'a ThreadState,
        scope: &HandleScope<'_>,
        obj: Handle<'_, Value>,
    ) -> Result<u64> {
        if let Some(o) = obj.as_tagged(heap).as_heap_object()
            && o.as_ref().is_array_exotic(heap)
        {
            return Ok(o.as_ref().length() as u64);
        }
        if let Some(s) = StringRef::from_receiver(heap, obj.as_tagged(heap)) {
            return Ok(s.len() as u64);
        }
        // TODO: typed-array fast path once [[TypedArrayName]] exists.
        let length_key = heap.known().strings.length.get_handle(heap, scope).erase();
        let length_value = scope.handle(Self::get_property(
            vm,
            heap,
            state,
            crate::GetRequest::new(obj, length_key),
        )?);
        let length = Self::to_numeric(vm, heap, state, length_value)?;
        Ok(length.clamp(0.0, 9_007_199_254_740_991.0) as u64)
    }

    /// AnythingToArrayLength ( value )
    /// [ES 10.4.2.4](https://tc39.es/ecma262/#sec-arraysetlength)
    /// ToUint32 and ToNumber applied separately, so an object value's
    /// `valueOf` runs twice; unequal results are a RangeError.
    pub fn anything_to_array_length(
        vm: &VM,
        heap: &mut Heap,
        state: &ThreadState,
        value: Handle<'_, Value>,
    ) -> Result<u32> {
        let new_len = Convert::number_to_uint32(Self::to_numeric(vm, heap, state, value)?);
        let number_len = Self::to_numeric(vm, heap, state, value)?;
        if number_len != new_len as f64 {
            bail!(heap, state, VmError::InvalidArrayLength);
        }
        Ok(new_len)
    }
}
