pub mod bindings;
mod call;
mod callback;
mod error;
mod library;
pub mod memory;
pub mod objects;
mod platform;
mod ty;
mod values;

pub use call::{CallSlot, ValueRead};
pub use error::{FfiError, FfiResult};
pub use memory::FfiMemory;
pub use objects::{
    CValue, CValueFlags, CValueInit, ForeignLibrary, ForeignLibraryInit, TypeFields, TypeFlags,
    TypeInfo, TypeInfoInit,
};
pub use platform::FfiPlatform;
pub use ty::{Abi, TypeError, TypeId, TypeKind, TypeRegistry};

use libffi::middle::{Cif, Type};
use std::sync::{Mutex, Weak};
use vm_core::{
    AccessorInfoInit, DenseString, EdgeVisitable, FixedArray, FixedArrayInit, GcSlot, Handle,
    HandleScope, Heap, HeapRef, Map, MapInit, MapKind, NativeIndex, Object, Runtime, RuntimeId,
    SetupError, SharedVM, SlotFlags, Smi, VM, Visitor,
};

pub struct FfiTypes {
    slots: [GcSlot<Option<TypeInfo>>; TypeKind::BUILTIN_COUNT],
}

// Safety: populated once during VM setup before sharing, then read-only and GC-visited.
unsafe impl Send for FfiTypes {}
unsafe impl Sync for FfiTypes {}

impl Default for FfiTypes {
    fn default() -> Self {
        Self {
            slots: std::array::from_fn(|_| unsafe { GcSlot::new_none() }),
        }
    }
}

impl FfiTypes {
    pub fn get<'h>(&self, heap: &'h Heap, id: TypeId) -> Option<HeapRef<'h, TypeInfo>> {
        self.slots.get(id.index()).and_then(|slot| slot.get(heap))
    }

    pub fn set(&self, id: TypeId, ty: HeapRef<'_, TypeInfo>) {
        self.slots
            .get(id.index())
            .expect("builtin FFI type id")
            .init_some(ty);
    }
}

impl EdgeVisitable for FfiTypes {
    fn visit_edges(&self, visitor: &mut dyn Visitor) {
        for slot in &self.slots {
            visitor.visit(slot.as_raw());
        }
    }
}

pub struct ClosureEntry {
    pub params: GcSlot<FixedArray<TypeInfo>>,
    pub result: GcSlot<TypeInfo>,
    /// Result bytes to zero before invoking the callback (0 for `void`).
    pub result_size: usize,
    pub callback: GcSlot<Object>,
}

/// Libffi closure userdata; `vm` is weak so leaked entries do not keep the VM alive.
pub struct EntryPtr {
    pub entry: &'static ClosureEntry,
    pub vm: Weak<SharedVM>,
}

struct ClosureSlot {
    entry: &'static ClosureEntry,
    _closure: Box<libffi::middle::Closure<'static>>,
}

// Safety: libffi closures are immutable once created and entries stay valid for the VM lifetime.
unsafe impl Send for ClosureSlot {}
unsafe impl Sync for ClosureSlot {}

pub struct FfiState {
    types: TypeRegistry,
    foreign_library_map: GcSlot<Option<Map>>,
    c_function_map: GcSlot<Option<Map>>,
    c_value_map: GcSlot<Option<Map>>,
    accessors: (NativeIndex, NativeIndex),
    trampoline: NativeIndex,
    leaf_trampoline: NativeIndex,
    enum_value: NativeIndex,
    enum_from_value: NativeIndex,
    closures: Mutex<Vec<ClosureSlot>>,
}

impl Runtime for FfiState {
    const ID: RuntimeId = RuntimeId(3);

    fn setup(vm: &mut VM, state: &mut Self) -> Result<(), SetupError> {
        state.install_bindings(vm)
    }
}

impl FfiState {
    #[inline(always)]
    pub fn of(vm: &VM) -> &Self {
        vm.runtime::<Self>()
    }

    pub fn types(&self) -> &TypeRegistry {
        &self.types
    }

    #[inline]
    pub fn foreign_library_map<'h>(&self, heap: &'h Heap) -> HeapRef<'h, Map> {
        self.foreign_library_map
            .get(heap)
            .expect("FFI maps are installed during setup")
    }

    #[inline]
    pub fn c_function_map<'h>(&self, heap: &'h Heap) -> HeapRef<'h, Map> {
        self.c_function_map
            .get(heap)
            .expect("FFI maps are installed during setup")
    }

    #[inline]
    pub fn c_value_map<'h>(&self, heap: &'h Heap) -> HeapRef<'h, Map> {
        self.c_value_map
            .get(heap)
            .expect("FFI maps are installed during setup")
    }

    #[inline]
    pub fn c_type_map<'h>(&self, heap: &'h Heap) -> HeapRef<'h, Map> {
        self.types.c_type_map(heap)
    }

    #[inline]
    pub fn builtin_type<'h>(&self, heap: &'h Heap, id: TypeId) -> HeapRef<'h, TypeInfo> {
        self.types
            .get(heap, id)
            .expect("C FFI builtins are installed during VM setup")
    }

    pub fn register_closure(
        &self,
        entry: &'static ClosureEntry,
        closure: Box<libffi::middle::Closure<'static>>,
    ) {
        self.closures
            .lock()
            .expect("ffi closures poisoned")
            .push(ClosureSlot {
                entry,
                _closure: closure,
            });
    }

    pub fn set_natives(
        &mut self,
        trampoline: NativeIndex,
        leaf_trampoline: NativeIndex,
        field_get: NativeIndex,
        field_set: NativeIndex,
    ) {
        self.trampoline = trampoline;
        self.leaf_trampoline = leaf_trampoline;
        self.accessors = (field_get, field_set);
    }

    pub fn set_enum_natives(&mut self, value: NativeIndex, from_value: NativeIndex) {
        self.enum_value = value;
        self.enum_from_value = from_value;
    }

    pub fn enum_value(&self) -> NativeIndex {
        self.enum_value
    }

    pub fn enum_from_value(&self) -> NativeIndex {
        self.enum_from_value
    }

    pub fn install(&self, heap: &mut Heap, scope: &HandleScope<'_>) {
        let null = heap.known().null.get_handle(heap, scope).erase();
        let function_prototype = heap
            .known()
            .function_prototype
            .get_handle(heap, scope)
            .erase();

        let foreign_library_map = heap.alloc_handle(
            scope,
            MapInit::for_type::<ForeignLibrary>(MapKind::EXTENDABLE, &[], null),
        );
        self.foreign_library_map
            .init_some(foreign_library_map.get(heap));

        let c_function_map = heap.alloc_handle(
            scope,
            MapInit::for_type::<CValue>(
                MapKind::OBJECT_SUBTYPE
                    .union(MapKind::CALLABLE)
                    .union(MapKind::CUSTOM_CALLABLE),
                &[],
                function_prototype,
            ),
        );
        self.c_function_map.init_some(c_function_map.get(heap));

        let c_type_map = heap.alloc_handle(
            scope,
            MapInit::for_type::<TypeInfo>(MapKind::NONE, &[], null),
        );
        self.types.init_type_map(c_type_map.get(heap));

        let c_value_map = heap.alloc_handle(
            scope,
            MapInit::for_type::<CValue>(MapKind::OBJECT_SUBTYPE, &[], null),
        );
        self.c_value_map.init_some(c_value_map.get(heap));

        for index in 0..TypeKind::BUILTIN_COUNT {
            let kind = TypeKind::from_u8(index as u8);
            let (size, align) = kind.builtin_layout();
            let ty = heap.alloc_handle(
                scope,
                TypeInfoInit {
                    map: c_type_map,
                    kind,
                    id: TypeId::from_i64(index as i64),
                    size,
                    align,
                    flags: TypeFlags::empty(),
                    name: None,
                    pointee: None,
                    element: None,
                    len: 0,
                    fields: None,
                    params: None,
                    result: None,
                    cif: 0,
                },
            );
            self.types
                .set_builtin(TypeId::from_i64(index as i64), ty.get(heap));
        }
    }

    pub fn define_struct<'s>(
        &self,
        vm: &VM,
        heap: &mut Heap,
        scope: &'s HandleScope<'_>,
        name: Option<&str>,
        fields: &[(Option<&str>, Handle<TypeInfo>)],
    ) -> FfiResult<Handle<'s, TypeInfo>> {
        let ty = self.types.define_struct(vm, heap, scope, name, fields)?;
        self.ensure_value_map(heap, scope, &ty);
        Ok(ty)
    }

    fn ensure_value_map(&self, heap: &mut Heap, scope: &HandleScope<'_>, ty: &Handle<TypeInfo>) {
        let (kind, fields, already) = {
            let info = ty.get(heap);
            (
                info.kind(),
                info.fields(heap),
                info.value_map(heap).is_some(),
            )
        };
        if already || !matches!(kind, TypeKind::Struct | TypeKind::Union) {
            return;
        }
        let Some(fields) = fields else { return };
        let (getter, setter) = self.accessors;

        let mut entries: Vec<(Handle<DenseString>, Handle<TypeInfo>, usize)> = Vec::new();
        let mut index = 0;
        while index + 2 < fields.len() {
            let name = fields
                .at(heap, index)
                .get_as::<DenseString>(heap)
                .map(|name| scope.handle(name));
            let field_ty = fields
                .at(heap, index + 1)
                .get_as::<TypeInfo>(heap)
                .map(|ty| scope.handle(ty));
            let offset = fields.at(heap, index + 2).to_i64().unwrap_or(0) as usize;
            if let (Some(name), Some(field_ty)) = (name, field_ty) {
                entries.push((name, field_ty, offset));
            }
            index += 3;
        }

        let mut descriptors = Vec::with_capacity(entries.len());
        for (name, field_ty, offset) in entries {
            let slot_name = {
                let erased = name.get(heap).erase();
                scope.handle(erased.as_name())
            };
            let data = {
                let values = [
                    Smi::new(offset as i64).into_value(),
                    field_ty.get(heap).erase(),
                ];
                let staged = scope.stage(&values);
                heap.alloc_handle(scope, FixedArrayInit::new(staged))
            };
            let info = heap.alloc_handle(
                scope,
                AccessorInfoInit {
                    getter: Some(getter),
                    setter: Some(setter),
                    data: Some(data.erase()),
                },
            );
            descriptors.push((
                slot_name,
                SlotFlags::ACCESSOR
                    .union(SlotFlags::WRITABLE)
                    .union(SlotFlags::ENUMERABLE)
                    .union(SlotFlags::CONFIGURABLE),
                info.erase(),
            ));
        }

        let prototype = {
            let map = self.c_value_map(heap);
            scope.handle(map.prototype.get_acquire(heap))
        };
        let map = heap.alloc_handle(
            scope,
            MapInit::for_type::<CValue>(
                MapKind::OBJECT_SUBTYPE.union(MapKind::EXTENDABLE),
                &descriptors,
                prototype,
            ),
        );
        ty.get(heap).set_value_map(heap, map.get(heap));
    }
}

impl Default for FfiState {
    fn default() -> Self {
        Self {
            types: TypeRegistry::new(),
            foreign_library_map: unsafe { GcSlot::new_none() },
            c_function_map: unsafe { GcSlot::new_none() },
            c_value_map: unsafe { GcSlot::new_none() },
            accessors: (NativeIndex(0), NativeIndex(0)),
            trampoline: NativeIndex(0),
            leaf_trampoline: NativeIndex(0),
            enum_value: NativeIndex(0),
            enum_from_value: NativeIndex(0),
            closures: Mutex::new(Vec::new()),
        }
    }
}

impl EdgeVisitable for FfiState {
    fn visit_edges(&self, visitor: &mut dyn Visitor) {
        self.types.visit_edges(visitor);
        visitor.visit(self.foreign_library_map.as_raw());
        visitor.visit(self.c_function_map.as_raw());
        visitor.visit(self.c_value_map.as_raw());
        let closures = self.closures.lock().expect("ffi closures poisoned");
        for slot in closures.iter() {
            visitor.visit(slot.entry.params.as_raw());
            visitor.visit(slot.entry.result.as_raw());
            visitor.visit(slot.entry.callback.as_raw());
        }
    }
}

impl std::fmt::Debug for FfiState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FfiState")
            .field("types", &self.types)
            .finish()
    }
}

#[derive(Clone, Copy, Debug)]
pub enum ParamKind {
    Scalar(TypeKind),
    CharPointer,
    Char16Pointer,
    PointerAny,
    PointerTo(TypeId),
    Aggregate(TypeId),
    Enum(TypeId),
}

#[derive(Clone, Copy, Debug)]
pub struct ParamPlan {
    pub kind: ParamKind,
    /// Scalar slot byte offset in the call buffer (unused for aggregates).
    pub offset: usize,
}

pub struct CallPlan {
    pub cif: Cif,
    pub params: Vec<ParamPlan>,
    pub result_void: bool,
    pub buffer_len: usize,
    pub result_offset: usize,
}

// Safety: a prepared `ffi_cif` is immutable during `ffi_call`.
unsafe impl Send for CallPlan {}
unsafe impl Sync for CallPlan {}

impl CallPlan {
    pub fn new(
        heap: &Heap,
        params: &[Handle<TypeInfo>],
        result: &Handle<TypeInfo>,
        variadic: bool,
    ) -> FfiResult<Self> {
        let mut lowered = Vec::with_capacity(params.len());
        let mut plans = Vec::with_capacity(params.len());
        let mut offset = 0;
        for param in params {
            let ty = param.get(heap);
            lowered.push(lower(heap, ty)?);
            let kind = CallPlan::param_kind(heap, ty)?;
            let slot = match kind {
                ParamKind::Aggregate(_) => 0,
                _ => {
                    let slot = offset;
                    offset += 8;
                    slot
                }
            };
            plans.push(ParamPlan { kind, offset: slot });
        }
        let result_ty = result.get(heap);
        let result_void = result_ty.kind() == TypeKind::Void;
        let (lowered_result, result_offset, buffer_len) = if result_void {
            (Type::void(), offset, offset)
        } else {
            let result_offset = offset.next_multiple_of(16);
            (
                lower(heap, result_ty)?,
                result_offset,
                result_offset + result_ty.size().max(16),
            )
        };
        let cif = build_cif(lowered, params.len(), lowered_result, variadic);
        Ok(Self {
            cif,
            params: plans,
            result_void,
            buffer_len,
            result_offset,
        })
    }
}

impl CallPlan {
    pub fn cif_for_signature(heap: &Heap, signature: HeapRef<'_, TypeInfo>) -> FfiResult<Cif> {
        let params = signature
            .params(heap)
            .ok_or(FfiError::NotAFunction(signature.id()))?;
        let mut lowered = Vec::with_capacity(params.len());
        for index in 0..params.len() {
            lowered.push(lower(heap, params.at(heap, index))?);
        }
        let result = signature
            .result(heap)
            .ok_or(FfiError::NotAFunction(signature.id()))?;
        let lowered_result = if result.kind() == TypeKind::Void {
            Type::void()
        } else {
            lower(heap, result)?
        };
        let variadic = signature.is_variadic();
        Ok(build_cif(lowered, params.len(), lowered_result, variadic))
    }

    /// True if a call may invoke a guest callback (variadics are conservative).
    pub fn signature_may_reenter(heap: &Heap, signature: HeapRef<'_, TypeInfo>) -> bool {
        if signature.is_variadic() {
            return true;
        }
        let Some(params) = signature.params(heap) else {
            return true;
        };
        (0..params.len()).any(|index| type_has_function(heap, params.at(heap, index)))
    }

    pub fn param_kind(heap: &Heap, ty: HeapRef<'_, TypeInfo>) -> FfiResult<ParamKind> {
        Ok(match ty.kind() {
            TypeKind::Pointer => {
                let pointee = ty.pointee(heap).ok_or(FfiError::UnsupportedType(ty.id()))?;
                match pointee.kind() {
                    TypeKind::Char => ParamKind::CharPointer,
                    TypeKind::Char16 => ParamKind::Char16Pointer,
                    TypeKind::Void => ParamKind::PointerAny,
                    _ => ParamKind::PointerTo(pointee.id()),
                }
            }
            TypeKind::Struct | TypeKind::Union | TypeKind::Array => ParamKind::Aggregate(ty.id()),
            TypeKind::Enum => ParamKind::Enum(ty.id()),
            TypeKind::Void | TypeKind::Function => return Err(FfiError::UnsupportedType(ty.id())),
            kind => ParamKind::Scalar(kind),
        })
    }
}

fn build_cif(lowered: Vec<Type>, fixed: usize, result: Type, variadic: bool) -> Cif {
    if variadic {
        Cif::new_variadic(lowered, fixed, result)
    } else {
        Cif::new(lowered, result)
    }
}

fn type_has_function(heap: &Heap, ty: HeapRef<'_, TypeInfo>) -> bool {
    match ty.kind() {
        TypeKind::Function => true,
        TypeKind::Pointer => ty
            .pointee(heap)
            .is_some_and(|pointee| type_has_function(heap, pointee)),
        TypeKind::Array => ty
            .element(heap)
            .is_some_and(|element| type_has_function(heap, element)),
        TypeKind::Struct | TypeKind::Union => ty
            .field_types(heap)
            .any(|(_, field)| type_has_function(heap, field)),
        _ => false,
    }
}

fn lower(heap: &Heap, ty: HeapRef<'_, TypeInfo>) -> FfiResult<Type> {
    // libffi has no zero-size aggregate ABI.
    if matches!(
        ty.kind(),
        TypeKind::Struct | TypeKind::Union | TypeKind::Array
    ) && ty.size() == 0
    {
        return Err(FfiError::UnsupportedType(ty.id()));
    }
    Ok(match ty.kind() {
        TypeKind::Bool | TypeKind::U8 | TypeKind::Char => Type::u8(),
        TypeKind::I8 => Type::i8(),
        TypeKind::U16 | TypeKind::Char16 => Type::u16(),
        TypeKind::I16 => Type::i16(),
        TypeKind::U32 => Type::u32(),
        TypeKind::I32 => Type::i32(),
        TypeKind::U64 => Type::u64(),
        TypeKind::I64 => Type::i64(),
        TypeKind::F32 => Type::f32(),
        TypeKind::F64 => Type::f64(),
        TypeKind::Pointer => Type::pointer(),
        TypeKind::Struct => {
            let fields = ty.fields(heap).ok_or(FfiError::UnsupportedType(ty.id()))?;
            let mut elements = Vec::with_capacity(fields.len() / 3);
            let mut index = 0;
            while index + 2 < fields.len() {
                let field = fields
                    .at(heap, index + 1)
                    .get_as::<TypeInfo>(heap)
                    .ok_or(FfiError::UnsupportedType(ty.id()))?;
                if field.size() > 0 {
                    elements.push(lower(heap, field)?);
                }
                index += 3;
            }
            Type::structure(elements)
        }
        // libffi has no array node; model fixed arrays as structs of elements.
        TypeKind::Array => {
            let element = ty.element(heap).ok_or(FfiError::UnsupportedType(ty.id()))?;
            let lowered = lower(heap, element)?;
            Type::structure((0..ty.len()).map(|_| lowered.clone()))
        }
        TypeKind::Enum => {
            let base = ty.element(heap).ok_or(FfiError::UnsupportedType(ty.id()))?;
            return lower(heap, base);
        }
        TypeKind::Void | TypeKind::Union | TypeKind::Function => {
            return Err(FfiError::UnsupportedType(ty.id()));
        }
    })
}
