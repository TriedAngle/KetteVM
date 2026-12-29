use crate::{
    CValue, CValueFlags, CValueInit, CallPlan, FfiError, FfiMemory, FfiResult, FfiState,
    ForeignLibrary, TypeId, TypeInfo, TypeKind,
};
use vm_core::{
    CallableInfoInit, DenseString, FixedByteArray, FunctionKind, Handle, HandleScope, Heap,
    LanguageMode, Utf8String,
};

impl FfiState {
    pub fn cstring<'s>(
        &self,
        heap: &mut Heap,
        scope: &'s HandleScope<'_>,
        text: &str,
    ) -> FfiResult<Handle<'s, CValue>> {
        if text.contains('\0') {
            return Err(FfiError::EmbeddedNul);
        }
        let char_ty = scope.handle(self.builtin_type(heap, TypeId::CHAR));
        let ty = self.types.array_of(heap, scope, &char_ty, text.len() + 1)?;
        let value = self.value(heap, scope, &ty)?;
        let base = value.get(heap).base(heap)?;
        let mut bytes = Vec::with_capacity(text.len() + 1);
        bytes.extend_from_slice(text.as_bytes());
        bytes.push(0);
        FfiMemory::copy_in(base, &bytes);
        Ok(value)
    }

    pub fn wstring<'s>(
        &self,
        heap: &mut Heap,
        scope: &'s HandleScope<'_>,
        units: &[u16],
    ) -> FfiResult<Handle<'s, CValue>> {
        if units.contains(&0) {
            return Err(FfiError::EmbeddedNul);
        }
        let char_ty = scope.handle(self.builtin_type(heap, TypeId::CHAR16));
        let ty = self
            .types
            .array_of(heap, scope, &char_ty, units.len() + 1)?;
        let value = self.value(heap, scope, &ty)?;
        let base = value.get(heap).base(heap)?;
        let mut bytes = Vec::with_capacity((units.len() + 1) * 2);
        for unit in units {
            bytes.extend_from_slice(&unit.to_ne_bytes());
        }
        bytes.extend_from_slice(&[0, 0]);
        FfiMemory::copy_in(base, &bytes);
        Ok(value)
    }

    pub fn read_c_string<'s>(
        &self,
        heap: &mut Heap,
        scope: &'s HandleScope<'_>,
        address: *const u8,
    ) -> FfiResult<Handle<'s, Utf8String>> {
        if address.is_null() {
            return Err(FfiError::NullPointer);
        }
        let len = FfiMemory::c_str_len(address);
        let mut bytes = vec![0u8; len];
        FfiMemory::copy_out(address, &mut bytes);
        Utf8String::from_bytes(heap, scope, &bytes).ok_or(FfiError::InvalidUtf8)
    }

    pub fn read_c_wstring<'s>(
        &self,
        heap: &mut Heap,
        scope: &'s HandleScope<'_>,
        address: *const u8,
    ) -> FfiResult<Handle<'s, DenseString>> {
        if address.is_null() {
            return Err(FfiError::NullPointer);
        }
        let len = FfiMemory::c_wstr_len(address);
        let mut units = vec![0u16; len];
        for (index, unit) in units.iter_mut().enumerate() {
            let mut bytes = [0u8; 2];
            FfiMemory::copy_out_at(address, index * 2, &mut bytes);
            *unit = u16::from_ne_bytes(bytes);
        }
        Ok(DenseString::from_units(heap, scope, &units))
    }

    pub fn value<'s>(
        &self,
        heap: &mut Heap,
        scope: &'s HandleScope<'_>,
        ty: &Handle<TypeInfo>,
    ) -> FfiResult<Handle<'s, CValue>> {
        let (id, layout, map) = {
            let info = ty.get(heap);
            (info.id(), info.object_layout(), info.value_map(heap))
        };
        let layout = layout.ok_or(FfiError::NotAnObject(id))?;
        if layout.align() > 16 {
            return Err(FfiError::UnsupportedAlignment(layout.align()));
        }
        let address = FfiMemory::alloc_zeroed(layout.size(), layout.align())?;
        let map = scope.handle(map.unwrap_or_else(|| self.c_value_map(heap)));
        Ok(heap.alloc_handle(
            scope,
            CValueInit {
                ty: ty.clone(),
                map,
                address,
                flags: CValueFlags::OWNED,
                storage: None,
                library: None,
                callable: None,
            },
        ))
    }

    /// Borrowed view `delta` bytes into `value`, typed as `ty`.
    pub fn view<'s>(
        &self,
        heap: &mut Heap,
        scope: &'s HandleScope<'_>,
        value: Handle<CValue>,
        ty: Handle<TypeInfo>,
        delta: usize,
    ) -> Handle<'s, CValue> {
        let (address, flags, storage, library, map) = {
            let source = value.get(heap);
            (
                (source.address() as usize).wrapping_add(delta) as *mut u8,
                source.flags().difference(CValueFlags::OWNED),
                source.storage(heap),
                source.library(heap),
                ty.get(heap).value_map(heap),
            )
        };
        let storage = storage.map(|storage| scope.handle(storage));
        let library = library.map(|library| scope.handle(library));
        let map = scope.handle(map.unwrap_or_else(|| self.c_value_map(heap)));
        heap.alloc_handle(
            scope,
            CValueInit {
                ty: ty.clone(),
                map,
                address,
                flags,
                storage,
                library,
                callable: None,
            },
        )
    }

    pub fn value_add<'s>(
        &self,
        heap: &mut Heap,
        scope: &'s HandleScope<'_>,
        value: Handle<'_, CValue>,
        elements: i64,
    ) -> FfiResult<Handle<'s, CValue>> {
        if elements < 0 {
            return Err(FfiError::InvalidArgument("negative pointer offset"));
        }
        let (ty, stride) = {
            let info = value.get(heap).c_type(heap);
            let stride = if info.kind() == TypeKind::Array {
                info.element(heap)
                    .map(|element| element.size())
                    .unwrap_or(1)
            } else {
                info.size()
            };
            (info, stride.max(1))
        };
        let delta = (elements as usize)
            .checked_mul(stride)
            .ok_or(FfiError::AddressOverflow)?;
        let ty = scope.handle(ty);
        Ok(self.view(heap, scope, value, ty, delta))
    }

    pub fn value_cast<'s>(
        &self,
        heap: &mut Heap,
        scope: &'s HandleScope<'_>,
        value: Handle<'_, CValue>,
        ty: Handle<'_, TypeInfo>,
    ) -> Handle<'s, CValue> {
        self.view(heap, scope, value, ty, 0)
    }

    pub fn copy_value<'s>(
        &self,
        heap: &mut Heap,
        scope: &'s HandleScope<'_>,
        value: &Handle<CValue>,
    ) -> FfiResult<Handle<'s, CValue>> {
        if value.get(heap).is_pointer() {
            return Err(FfiError::InvalidArgument(
                "cannot copy a C pointer; read through it first",
            ));
        }
        let ty = {
            let ty = value.get(heap).c_type(heap);
            scope.handle(ty)
        };
        let copy = self.value(heap, scope, &ty)?;
        let (source, size) = {
            let source = value.get(heap).base(heap)?;
            (source, ty.get(heap).size())
        };
        let destination = copy.get(heap).base(heap)?;
        FfiMemory::copy_bytes(source, destination, size);
        Ok(copy)
    }

    pub fn wrap_value<'s>(
        &self,
        heap: &mut Heap,
        scope: &'s HandleScope<'_>,
        ty: &Handle<TypeInfo>,
        value: &Handle<CValue>,
    ) -> FfiResult<Handle<'s, CValue>> {
        let (expected, actual) = {
            let source = value.get(heap);
            (ty.get(heap).id(), source.c_type(heap).id())
        };
        let same = value.get(heap).c_type(heap).ptr_eq(ty.get(heap));
        let void = value.get(heap).c_type(heap).kind() == TypeKind::Void;
        if !same && !void {
            return Err(FfiError::MismatchedType {
                expected,
                found: actual,
            });
        }
        value.get(heap).check_live(heap)?;
        let map = scope.handle(
            ty.get(heap)
                .value_map(heap)
                .unwrap_or_else(|| self.c_value_map(heap)),
        );
        let storage = value.get(heap).storage(heap).map(|s| scope.handle(s));
        let library = value.get(heap).library(heap).map(|l| scope.handle(l));
        Ok(heap.alloc_handle(
            scope,
            CValueInit {
                ty: ty.clone(),
                map,
                address: value.get(heap).address(),
                flags: CValueFlags::NONE,
                storage,
                library,
                callable: None,
            },
        ))
    }

    pub fn wrap_bytes<'s>(
        &self,
        heap: &mut Heap,
        scope: &'s HandleScope<'_>,
        ty: &Handle<TypeInfo>,
        bytes: &Handle<FixedByteArray>,
    ) -> Handle<'s, CValue> {
        let address = bytes.get(heap).as_ptr() as *mut u8;
        let map = scope.handle(
            ty.get(heap)
                .value_map(heap)
                .unwrap_or_else(|| self.c_value_map(heap)),
        );
        heap.alloc_handle(
            scope,
            CValueInit {
                ty: ty.clone(),
                map,
                address,
                flags: CValueFlags::NONE,
                storage: Some(bytes.clone()),
                library: None,
                callable: None,
            },
        )
    }

    pub fn free_value(&self, heap: &Heap, value: &Handle<CValue>) -> FfiResult<()> {
        let value = value.get(heap);
        if value.is_dead() {
            return Ok(());
        }
        if !value.is_owned() {
            return Err(FfiError::NotOwned);
        }
        FfiMemory::free(value.address());
        value.kill(heap);
        Ok(())
    }

    pub fn function<'s>(
        &self,
        heap: &mut Heap,
        scope: &'s HandleScope<'_>,
        signature: &Handle<TypeInfo>,
        target: &Handle<CValue>,
        library: &Handle<ForeignLibrary>,
        blocking: bool,
    ) -> FfiResult<Handle<'s, CValue>> {
        let info = signature.get(heap);
        if info.kind() != TypeKind::Function {
            return Err(FfiError::NotAFunction(info.id()));
        }
        let params = info.params(heap).ok_or(FfiError::NotAFunction(info.id()))?;
        let arity = params.len();
        let trampoline = if blocking {
            self.blocking_trampoline
        } else if CallPlan::signature_may_reenter(heap, info) {
            self.trampoline
        } else {
            self.leaf_trampoline
        };
        let callable = heap.alloc_handle(
            scope,
            CallableInfoInit::Native {
                index: trampoline,
                mode: LanguageMode::Strict,
            },
        );
        callable
            .get(heap)
            .set_metadata_full(heap, None, arity, arity, FunctionKind::Normal);
        let map = scope.handle(self.c_function_map(heap));
        let storage = target.get(heap).storage(heap).map(|s| scope.handle(s));
        Ok(heap.alloc_handle(
            scope,
            CValueInit {
                ty: signature.clone(),
                map,
                address: target.get(heap).address(),
                flags: CValueFlags::NONE,
                storage,
                library: Some(library.clone()),
                callable: Some(callable),
            },
        ))
    }
}
