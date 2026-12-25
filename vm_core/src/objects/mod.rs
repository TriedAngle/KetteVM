pub mod array;
pub mod atom;
pub mod atomic;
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
pub mod float;
pub mod hash;
pub mod inline_array;
pub mod map;
pub mod object;
pub mod prototype_info;
pub mod proxy;
pub mod reference;
pub mod script_context;
pub mod string;
pub mod symbol;
pub mod thread;
pub mod transition_array;
pub mod tuple;

pub use array::{
    Array, ClearedWeakArrayInit, FixedArray, FixedArrayInit, HoleArrayInit, HoleWeakArrayInit,
    TypedArrayInit, WeakFixedArray,
};
pub use atom::{Atom, AtomInit};
pub use atomic::{AtomicI64Object, AtomicI64ObjectInit, AtomicRefObject, AtomicRefObjectInit};
pub use byte_array::{FixedByteArray, FixedByteArrayInit};
pub use callable::{
    CallableInfoInit, CallableInfoObject, FunctionData, FunctionDataVal, FunctionKind,
};
pub use cell::{Cell, CellInit};
pub use code::{Code, CodeInit};
pub use context::{
    BindingMode, ContextInit, ContextObject, HandlerEntry, HandlerEntryInit, HandlerTable,
    HandlerTableInit, INFO_GLOBAL, INFO_MODE_MASK, ScopeFlags, ScopeInfo, ScopeInfoInit,
};
pub use data_handler::{DataHandler, DataHandlerInit};
pub use dictionary_name::{NameDictionary, NameDictionaryInit};
pub use dictionary_number::{NumberDictionary, NumberDictionaryInit};
pub use feedback::{CallHit, CallProbe, CallRecord, FeedbackVector, FeedbackVectorInit, SiteRead};
pub use float::{Float, FloatInit};
pub use gc_derive::gc_object;
pub use hash::{Hash, IdentityHash};
pub use inline_array::{Alloc, InlineArray, InlineLen};
pub use map::{
    AccessorInfo, AccessorInfoInit, AccessorPair, AccessorPairInit, ElementsKind, Key, Map,
    MapInit, MapKind, SlotDescriptor, SlotFlags,
};
pub use object::{ArgumentsCreate, CallTarget, Object, ObjectInit};
pub use prototype_info::{PrototypeInfo, PrototypeInfoInit};
pub use proxy::{ProxyInit, ProxyObject};
pub use reference::{Ref, RefInit};
pub use script_context::{
    GlobalLexicalBinding, GlobalLexicalProbe, NameToIndexHashTable, NameToIndexHashTableInit,
    ScriptContextTable, ScriptContextTableInit,
};
pub use string::{
    DenseString, DenseStringInit, Encoding, ExternalString, ExternalStringInit, StringData,
    StringOwn, StringRef, Utf8String, Utf8StringInit,
};
pub use symbol::{Symbol, SymbolInit};
pub use thread::{
    ThreadKind, ThreadLifecycle, ThreadObject, ThreadObjectInit, WakePortObject, WakePortObjectInit,
};
pub use transition_array::TransitionArray;
pub use tuple::{Tuple, TupleInit};

use crate::{
    CloneError, Cloner, Dynamic, EdgeVisitable, GcObject, GcSlot, Handle, HandleScope, HandleSlice,
    Heap, HeapObject, HeapRef, RawValue, Rootable, Value, Visitor, WriteHost,
};
use core::alloc::Layout;
use core::marker::PhantomData;
use core::sync::atomic::{AtomicU8, Ordering};

type LayoutFn = unsafe fn(HeapRef<'_, HeapObject>) -> Layout;
type VisitFn = unsafe fn(HeapRef<'_, HeapObject>, &mut dyn Visitor);
type IdentityHashFn = unsafe fn(HeapRef<'_, HeapObject>, &Heap) -> u32;
type CallTargetFn = for<'h> unsafe fn(HeapRef<'h, HeapObject>, &'h Heap) -> Option<CallTarget<'h>>;
type CallableInfoFn =
    for<'h> unsafe fn(HeapRef<'h, HeapObject>, &'h Heap) -> Option<HeapRef<'h, CallableInfoObject>>;
type CloneDeepFn = for<'s> unsafe fn(
    &mut Heap,
    &'s HandleScope<'_>,
    Handle<'_, HeapObject>,
    &mut Cloner<'s>,
) -> core::result::Result<Handle<'s, Dynamic>, CloneError>;

/// Per-type runtime descriptor attached to every [`Map`].
#[repr(C)]
pub struct ObjectVtable {
    visit: VisitFn,
    fixed_layout: Option<Layout>,
    layout: LayoutFn,
    pub name: &'static str,
    identity_hash: Option<IdentityHashFn>,
    call_target: Option<CallTargetFn>,
    callable_info: Option<CallableInfoFn>,
    clone_deep: Option<CloneDeepFn>,
    /// Prevents linker/ICF merging so every vtable has a unique address.
    _unique: AtomicU8,
}

pub trait CustomHash: GcAlloc {
    fn custom_hash(&self, heap: &Heap) -> u32;
}

pub trait CustomCallable: GcAlloc + Sized {
    fn call_target<'h>(this: HeapRef<'h, Self>, heap: &'h Heap) -> Option<CallTarget<'h>>;

    fn callable_info<'h>(
        this: HeapRef<'h, Self>,
        heap: &'h Heap,
    ) -> Option<HeapRef<'h, CallableInfoObject>>;
}

pub trait CustomClone: GcAlloc + Sized {
    fn clone_deep<'s>(
        heap: &mut Heap,
        scope: &'s HandleScope<'_>,
        this: Handle<'_, Self>,
        cloner: &mut Cloner<'s>,
    ) -> core::result::Result<Handle<'s, Dynamic>, CloneError>;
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
            visit: visit_fn::<T>,
            fixed_layout,
            layout: layout_fn::<T>,
            name,
            identity_hash: None,
            call_target: None,
            callable_info: None,
            clone_deep: None,
            _unique: AtomicU8::new(0),
        }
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

    pub const fn with_clone<T: CustomClone>(mut self) -> Self {
        unsafe fn clone_deep_fn<'s, T: CustomClone>(
            heap: &mut Heap,
            scope: &'s HandleScope<'_>,
            obj: Handle<'_, HeapObject>,
            cloner: &mut Cloner<'s>,
        ) -> core::result::Result<Handle<'s, Dynamic>, CloneError> {
            let typed = scope.handle(unsafe { obj.get(heap).cast_unchecked::<T>() });
            T::clone_deep(heap, scope, typed, cloner)
        }
        self.clone_deep = Some(clone_deep_fn::<T>);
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
        unsafe { (self.vtable_no_heap().visit)(self, visitor) }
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

    #[inline(always)]
    pub fn custom_clone_deep(self, heap: &Heap) -> Option<CloneDeepFn> {
        self.map(heap).vtable().clone_deep
    }
}

/// Reference-family types for an object's `Init<M>` struct.
pub trait RefTypes {
    type Ref<T: Rootable>: Copy;
    type Slice: Copy;

    fn slice_len(v: Self::Slice) -> usize;
}

pub trait RefMode<'h>: RefTypes {
    fn get<T: Rootable>(v: Self::Ref<T>, heap: &'h Heap) -> T::Anchored<'h>;
    fn slice_at(v: Self::Slice, heap: &'h Heap, index: usize) -> Value<'h>;
}

pub struct Rooted<'s>(PhantomData<&'s ()>);

impl<'s> RefTypes for Rooted<'s> {
    type Ref<T: Rootable> = Handle<'s, T>;
    type Slice = HandleSlice<'s>;

    #[inline(always)]
    fn slice_len(v: HandleSlice<'s>) -> usize {
        v.len()
    }
}

impl<'s, 'h> RefMode<'h> for Rooted<'s> {
    #[inline(always)]
    fn get<T: Rootable>(v: Handle<'s, T>, heap: &'h Heap) -> T::Anchored<'h> {
        v.get(heap)
    }

    #[inline(always)]
    fn slice_at(v: HandleSlice<'s>, heap: &'h Heap, index: usize) -> Value<'h> {
        v.get(index).expect("slice index in bounds").get(heap)
    }
}

pub struct Direct<'h>(PhantomData<&'h ()>);

impl<'h> RefTypes for Direct<'h> {
    type Ref<T: Rootable> = T::Anchored<'h>;
    type Slice = &'h [Value<'h>];

    #[inline(always)]
    fn slice_len(v: &'h [Value<'h>]) -> usize {
        v.len()
    }
}

impl<'h> RefMode<'h> for Direct<'h> {
    #[inline(always)]
    fn get<T: Rootable>(v: T::Anchored<'h>, _heap: &'h Heap) -> T::Anchored<'h> {
        v
    }

    #[inline(always)]
    fn slice_at(v: &'h [Value<'h>], _heap: &'h Heap, index: usize) -> Value<'h> {
        v[index]
    }
}

pub trait GcAlloc: GcObject + EdgeVisitable {
    const VTABLE: &'static ObjectVtable;
    const FIXED_LAYOUT: Option<Layout>;

    fn layout(&self) -> Layout;
}

/// # Safety
/// Every instance of `Self` must have layout `Layout::new::<Self>()`.
pub unsafe trait FixedLayout: GcAlloc {}

pub trait GcInit<M> {
    type Target: GcAlloc;

    #[inline(always)]
    fn layout(&self) -> Layout {
        const { Self::Target::FIXED_LAYOUT.expect("variable-size GcInit must override layout") }
    }

    /// Initialize `dst`; omits generational barriers when `YOUNG` is true.
    fn init<'h, const YOUNG: bool>(self, dst: &mut Alloc<'_, Self::Target>, heap: &'h Heap)
    where
        M: RefMode<'h>;
}

#[repr(C)]
pub struct Header {
    pub map: GcSlot<Map>,
}

impl Header {
    #[inline(always)]
    pub fn map<'a>(&self, heap: &'a Heap) -> HeapRef<'a, Map> {
        self.map.get_acquire(heap)
    }

    #[inline(always)]
    pub fn set_map(&self, heap: &Heap, host: impl WriteHost, map: HeapRef<'_, Map>) {
        self.map.set_release(heap, host, map);
    }
}
