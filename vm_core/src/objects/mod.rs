pub mod array;
pub mod atom;
pub mod atomic;
pub mod bit_array;
pub mod byte_array;
pub mod callable;
pub mod cell;
pub mod code;
pub mod context;
pub mod data_handler;
pub mod descriptor;
pub mod dictionary_name;
pub mod dictionary_number;
pub mod feedback;
pub mod ffi_objects;
pub mod float;
pub mod hash;
mod js_array;
pub mod map;
pub mod object;
pub mod prototype_info;
pub mod proxy;
mod range;
pub mod script_context;
pub mod string;
pub mod symbol;
pub mod thread;
pub mod transition_array;

pub use array::{FixedArray, HoleArrayInit, WeakFixedArray, WeakFixedArrayInit};
pub use atom::Atom;
pub use atomic::{AtomicI64Object, AtomicI64ObjectInit, AtomicRefObject, AtomicRefObjectInit};
pub use bit_array::{BitArray, BitArrayInit};
pub use byte_array::FixedByteArray;
pub use callable::{
    CallableInfoInit, CallableInfoObject, FunctionData, FunctionDataVal, FunctionKind,
};
pub use cell::{Cell, CellInit};
pub use code::{Code, CodeInit};
pub use context::{
    ContextInit, ContextObject, HandlerEntry, HandlerEntryInit, HandlerTable, HandlerTableInit,
    INFO_GLOBAL, INFO_MODE_MASK, MODE_CLASS, MODE_CONST, MODE_LET, MODE_VAR, SCOPE_DECLARATION,
    SCOPE_REPL, SCOPE_SCRIPT, ScopeInfo, ScopeInfoInit, info_is_immutable, info_is_lexical,
    info_mode,
};
pub use data_handler::{DataHandler, DataHandlerInit};
pub use dictionary_name::{NameDictionary, NameDictionaryInit};
pub use dictionary_number::{
    DETAILS_ACCESSOR, DETAILS_CONFIGURABLE, DETAILS_DATA, DETAILS_ENUMERABLE, DETAILS_WRITABLE,
    NumberDictionary, NumberDictionaryInit,
};
pub use feedback::{CallHit, CallProbe, CallRecord, FeedbackVector, FeedbackVectorInit, SiteRead};
pub use ffi_objects::{
    CValue, CValueFlags, CValueInit, FLAG_VARIADIC, ForeignLibrary, ForeignLibraryInit, TypeFields,
    TypeInfo, TypeInfoInit,
};
pub use float::Float;
pub use hash::key_hash;
pub use map::{
    AccessorInfo, AccessorInfoInit, AccessorPair, ElementsKind, Key, Map, MapInit, MapKind,
    SlotDescriptor, SlotFlags,
};
pub use object::{ArgumentsCreate, CallTarget, Object, ObjectInit, ObjectRawInit, ObjectSlotsInit};
pub use prototype_info::PrototypeInfo;
pub use proxy::{ProxyInit, ProxyObject};
pub use range::{Range, RangeInit};
pub use script_context::{
    GlobalLexicalBinding, GlobalLexicalProbe, NameToIndexHashTable, NameToIndexHashTableInit,
    ScriptContextTable, ScriptContextTableInit, probe_global_lexical, record_global_lexical,
    store_global_lexical,
};
pub use string::{
    DenseString, Encoding, ExternalString, ExternalStringInit, StringData, StringOwn, StringRef,
    Utf8String, decode_wtf8, flatten, string_content_hash, string_content_hash_units,
};
pub use symbol::Symbol;
pub use thread::{ThreadKind, ThreadObject, ThreadObjectInit, ThreadStatus};
pub use transition_array::TransitionArray;

use crate::{
    AtomicGcSlot, EdgeVisitable, GcObject, Heap, HeapObject, HeapRef, RawValue, Visitor, WriteHost,
};
use core::alloc::Layout;
use core::sync::atomic::{AtomicU8, Ordering};

type LayoutFn = unsafe fn(HeapRef<'_, HeapObject>) -> Layout;
type VisitFn = unsafe fn(HeapRef<'_, HeapObject>, &mut dyn Visitor);
type IdentityHashFn = unsafe fn(HeapRef<'_, HeapObject>, &Heap) -> u32;
type CallTargetFn = for<'h> unsafe fn(HeapRef<'h, HeapObject>, &'h Heap) -> Option<CallTarget<'h>>;
type CallableInfoFn =
    for<'h> unsafe fn(HeapRef<'h, HeapObject>, &'h Heap) -> Option<HeapRef<'h, CallableInfoObject>>;

/// Per-type runtime descriptor attached to every [`Map`].
///
/// Replaces any central object-kind enum for GC sizing/tracing, type-safe
/// downcasting, and extensible hooks (`identity_hash`, `call_target`).
/// All raw erased function pointers are private; callers invoke them safely
/// through [`HeapRef<'_, HeapObject>`], whose header map witnesses the type.
#[repr(C)]
pub struct ObjectVtable {
    /// When `None`, the object has no GC edges beyond `header.map` (leaf object:
    /// `visit_edges` visits `header.map` inline with no indirect call).
    visit: Option<VisitFn>,
    /// When `Some`, every instance has this fixed layout (skips the indirect
    /// `layout` call during GC).
    fixed_layout: Option<Layout>,
    layout: LayoutFn,
    pub name: &'static str,
    identity_hash: Option<IdentityHashFn>,
    call_target: Option<CallTargetFn>,
    callable_info: Option<CallableInfoFn>,
    /// Interior-mutable marker so distinct static vtables cannot be merged by
    /// the linker/ICF and retain unique pointer identity.
    _unique: AtomicU8,
}

/// Custom hash hook for non-`Object` heap types (attached via [`ObjectVtable::with_hash`]).
pub trait CustomHash: GcAlloc {
    fn custom_hash(&self, heap: &Heap) -> u32;
}

/// Custom callable hook for `MapKind::CUSTOM_CALLABLE` types (attached via
/// [`ObjectVtable::with_custom_callable`]).
pub trait CustomCallable: GcAlloc + Sized {
    fn call_target<'h>(this: HeapRef<'h, Self>, heap: &'h Heap) -> Option<CallTarget<'h>>;

    fn callable_info<'h>(
        this: HeapRef<'h, Self>,
        heap: &'h Heap,
    ) -> Option<HeapRef<'h, CallableInfoObject>>;
}

impl ObjectVtable {
    pub const fn new<T: GcAlloc>(name: &'static str, fixed_layout: Option<Layout>) -> Self {
        unsafe fn layout_fn<T: GcAlloc>(obj: HeapRef<'_, HeapObject>) -> Layout {
            unsafe { obj.cast_unchecked::<T>() }.layout()
        }
        unsafe fn visit_fn<T: GcAlloc>(obj: HeapRef<'_, HeapObject>, visitor: &mut dyn Visitor) {
            unsafe { obj.cast_unchecked::<T>() }.visit_edges(visitor)
        }
        Self {
            visit: Some(visit_fn::<T>),
            fixed_layout,
            layout: layout_fn::<T>,
            name,
            identity_hash: None,
            call_target: None,
            callable_info: None,
            _unique: AtomicU8::new(0),
        }
    }

    /// Descriptor for a leaf object whose only GC edge is `header.map`.
    pub const fn leaf<T: GcAlloc>(name: &'static str, fixed_layout: Option<Layout>) -> Self {
        let mut vt = Self::new::<T>(name, fixed_layout);
        vt.visit = None;
        vt
    }

    pub const fn with_hash<T: CustomHash>(mut self) -> Self {
        unsafe fn hash_fn<T: CustomHash>(obj: HeapRef<'_, HeapObject>, heap: &Heap) -> u32 {
            unsafe { obj.cast_unchecked::<T>() }.custom_hash(heap)
        }
        self.identity_hash = Some(hash_fn::<T>);
        self
    }

    pub const fn with_custom_callable<T: CustomCallable>(mut self) -> Self {
        unsafe fn call_target_fn<'h, T: CustomCallable>(
            obj: HeapRef<'h, HeapObject>,
            heap: &'h Heap,
        ) -> Option<CallTarget<'h>> {
            T::call_target(unsafe { obj.cast_unchecked::<T>() }, heap)
        }
        unsafe fn callable_info_fn<'h, T: CustomCallable>(
            obj: HeapRef<'h, HeapObject>,
            heap: &'h Heap,
        ) -> Option<HeapRef<'h, CallableInfoObject>> {
            T::callable_info(unsafe { obj.cast_unchecked::<T>() }, heap)
        }
        self.call_target = Some(call_target_fn::<T>);
        self.callable_info = Some(callable_info_fn::<T>);
        self
    }
}

impl<'h> HeapRef<'h, HeapObject> {
    #[inline(always)]
    fn vtable_no_heap(self) -> &'static ObjectVtable {
        let map_word = RawValue::from_bits(self.header.map.as_raw().load_atomic(Ordering::Acquire));
        let map = unsafe { &*(map_word.raw_addr() as *const Map) };
        map.vtable()
    }

    #[inline(always)]
    pub fn layout(self) -> Layout {
        let vtable = self.vtable_no_heap();
        match vtable.fixed_layout {
            Some(layout) => layout,
            None => unsafe { (vtable.layout)(self) },
        }
    }

    #[inline(always)]
    pub fn visit_edges(self, visitor: &mut dyn Visitor) {
        match self.vtable_no_heap().visit {
            Some(visit) => unsafe { visit(self, visitor) },
            None => visitor.visit_atomic(self.header.map.as_raw()),
        }
    }

    #[inline(always)]
    pub fn custom_hash(self, heap: &Heap) -> Option<u32> {
        let hash_fn = self.map(heap).vtable().identity_hash?;
        Some(unsafe { hash_fn(self, heap) })
    }

    #[inline(always)]
    pub fn custom_call_target(self, heap: &'h Heap) -> Option<CallTarget<'h>> {
        let f = self.map(heap).vtable().call_target?;
        unsafe { f(self, heap) }
    }

    #[inline(always)]
    pub fn custom_callable_info(self, heap: &'h Heap) -> Option<HeapRef<'h, CallableInfoObject>> {
        let f = self.map(heap).vtable().callable_info?;
        unsafe { f(self, heap) }
    }
}

/// A second initialization config whose slots are already anchored, so the
/// young bump paths need no handle scope.
pub trait GcAllocRaw: GcAlloc {
    type RawInit<'a>;

    fn layout_for_raw(config: &Self::RawInit<'_>) -> Layout;

    fn init_raw_fields(&mut self, heap: &Heap, config: &Self::RawInit<'_>);
}

pub trait GcAlloc: GcObject + EdgeVisitable {
    type Init<'a>;

    const VTABLE: &'static ObjectVtable;

    fn layout_for(config: &Self::Init<'_>) -> Layout;

    /// Initialize the fresh object. `heap` is borrowed for the duration
    /// of the call only: no allocation is possible inside.
    fn init(&mut self, heap: &Heap, config: &Self::Init<'_>);

    fn layout(&self) -> Layout;
}

#[repr(C)]
pub struct Header {
    /// Shared by mutators, the sweeper, and other threads reading a
    /// guarded object: reads and writes use atomic access.
    pub map: AtomicGcSlot<Map>,
}

impl Header {
    #[inline(always)]
    pub fn map<'a>(&self, heap: &'a Heap) -> HeapRef<'a, Map> {
        self.map.get(heap)
    }

    /// Replace the map on a live object (Release, matching Acquire in `map`
    /// and the concurrent sweeper's layout walk).
    #[inline(always)]
    pub fn set_map(&self, heap: &Heap, host: impl WriteHost, map: HeapRef<'_, Map>) {
        self.map.set(heap, host, map);
    }
}
