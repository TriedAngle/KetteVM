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
mod helpers;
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
pub use callable::{CallableInfoInit, CallableInfoObject, FunctionKind};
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
pub use feedback::{FeedbackVector, FeedbackVectorInit, SiteRead};
pub use ffi_objects::{
    CValue, CValueFlags, CValueInit, FLAG_VARIADIC, ForeignLibrary, ForeignLibraryInit, TypeFields,
    TypeInfo, TypeInfoInit,
};
pub use float::Float;
pub use hash::key_hash;
pub use helpers::WrapperKind;
pub use map::{
    AccessorInfo, AccessorInfoInit, AccessorPair, ElementsKind, Key, Map, MapInit, MapKind,
    SlotDescriptor, SlotFlags, SlotName,
};
pub use object::{ArgumentsCreate, CallTarget, Object, ObjectInit, ObjectRawInit, ObjectSlotsInit};
pub use prototype_info::PrototypeInfo;
pub use proxy::{ProxyInit, ProxyObject};
pub use range::{Range, RangeInit};
pub use script_context::{
    GlobalLexicalBinding, NameToIndexHashTable, NameToIndexHashTableInit, ScriptContextTable,
    ScriptContextTableInit,
};
pub use string::{
    DenseString, Encoding, ExternalString, ExternalStringInit, StringData, StringOwn, StringRef,
    Utf8String, decode_wtf8, flatten, string_content_hash, string_content_hash_units,
};
pub use symbol::Symbol;
pub use thread::{ThreadKind, ThreadObject, ThreadObjectInit, ThreadStatus};
pub use transition_array::TransitionArray;

use crate::{
    AtomicGcSlot, EdgeVisitable, Heap, ObjectAddr, STRONG_PTR, Tagged, Value, Visitor, WEAK_PTR,
    Word,
};
use core::{alloc::Layout, ptr::NonNull};
use std::sync::atomic::Ordering;

/// A second initialization config whose slots are already anchored as
/// `Tagged` words, so the young bump paths need no handle scope.
pub trait HeapObjectRaw: HeapObject {
    type RawInit<'a>;

    fn layout_for_raw(config: &Self::RawInit<'_>) -> Layout;

    fn init_raw_fields(&mut self, heap: &Heap, config: &Self::RawInit<'_>);
}

pub trait HeapObject: 'static {
    type Init<'a>;

    const KIND: ObjectKind;

    fn matches_kind(kind: ObjectKind) -> bool {
        kind == Self::KIND
    }

    fn layout_for(config: &Self::Init<'_>) -> Layout;

    /// Initialize the fresh object. `heap` is borrowed for the duration
    /// of the call only: no allocation is possible inside.
    fn init(&mut self, heap: &Heap, config: &Self::Init<'_>);

    fn header(&self) -> &Header;

    fn layout(&self) -> Layout;

    fn erase(&self) -> Value
    where
        Self: Sized,
    {
        let addr = self as *const Self as *const Word as Word;
        Value::from_bits(addr | STRONG_PTR)
    }

    fn tagged<'a>(&self, heap: &'a Heap) -> Tagged<'a, Value>
    where
        Self: Sized,
    {
        Tagged::from_ptr(heap, NonNull::from(self)).erase()
    }

    fn erase_weak(&self) -> Value
    where
        Self: Sized,
    {
        let addr = self as *const Self as *const Word as Word;
        Value::from_bits(addr | WEAK_PTR)
    }
}

#[repr(C)]
pub struct Header {
    /// Shared by mutators, the sweeper, and other threads reading a
    /// guarded object: reads and writes use atomic access.
    pub map: AtomicGcSlot<Map>,
}

impl Header {
    #[inline(always)]
    pub fn map<'a>(&self, heap: &'a Heap) -> Tagged<'a, Map> {
        self.map.get(heap)
    }

    /// Replace the map on a live object. Writes are Release, matching the
    /// Acquire reads in [`Header::map`] and the concurrent sweeper's layout
    /// walk (see [`object_layout`]).
    #[inline(always)]
    pub fn set_map(&self, heap: &Heap, host: Tagged<'_, Value>, map: Tagged<'_, Map>) {
        self.map.set(heap, host, map);
    }
}

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
#[repr(u64)]
pub enum ObjectKind {
    BuiltinStart = 0,
    Map = 1,
    FixedArray = 2,
    FixedByteArray = 3,
    DenseString = 4,
    AccessorPair = 5,
    CallableInfo = 6,
    Float = 7,
    Symbol = 8,
    HandlerTable = 9,
    ContextObject = 10,
    ScopeInfo = 11,
    FeedbackVector = 12,
    BuiltinEnd = 13,

    // Internal values and primitives are never property receivers and stay
    // below the receiver range so `is_receiver` matches the spec Object test.
    Cell = 14,
    PrototypeInfo = 15,
    DataHandler = 16,
    /// Sparse-array elements backing store (internal, never a receiver)
    NumberDictionary = 17,
    /// Sparse named-property backing store (internal, never a receiver)
    NameDictionary = 18,
    /// Compiled code: the instruction bytes.
    Code = 19,
    /// Native accessor backing: registry indices for a native getter/setter.
    AccessorInfo = 20,
    /// One loaded script's lexical context and its name index.
    ScriptContextTable = 21,
    /// Internal name -> script-context-index hash table.
    NameToIndexHashTable = 22,
    /// A loaded foreign library: dynamic-loader handle and path.
    ForeignLibrary = 23,
    /// A C type descriptor: kind, layout, related types, call plan.
    TypeInfo = 24,
    /// A Valid UTF-8 string with inline bytes (non-ECma representation).
    Utf8String = 25,
    /// A string whose payload lives in host memory, kept alive by `owner`.
    ExternalString = 26,
    /// A globally interned symbolic name (Kette atom).
    Atom = 27,
    /// An immutable bit string (inline bytes or a view into a root).
    BitArray = 28,
    /// An integer range with an iteration cursor.
    Range = 29,
    /// Sentinel and odd heap values (`undefined`, `null`, booleans, the hole).
    /// Not ECMAScript Objects.
    Oddball = 30,

    // Property receivers. Every kind in this range must either start with the
    // `Object` layout prefix or have an explicitly guarded lookup path.
    /// `elements` points to the well-known `empty_fixed_array`, `len` is 0
    Object = 31,
    /// `elements` points to a `FixedArray`
    Array = 32,
    /// `elements` points to a `FixedByteArray`.
    ByteArray = 33,
    /// `elements` points to a `DenseString`.
    String = 34,
    /// A Proxy exotic object (`ProxyObject`): no own properties, all
    /// internal methods dispatch through handler traps.
    Proxy = 35,
    /// Storage for a C aggregate value (struct, union, array).
    CValue = 36,
    /// A guest `Thread` object; host execution state lives in `VmCore`.
    ThreadObject = 37,
    /// A shared 64-bit atomic cell.
    AtomicI64Object = 38,
    /// A shared atomic reference cell.
    AtomicRefObject = 39,
    ReceiverEnd = 40,
}

impl ObjectKind {
    pub const RECEIVER_START: u64 = ObjectKind::Object as u64;
    pub const RECEIVER_END: u64 = ObjectKind::ReceiverEnd as u64;

    /// Whether values of this kind participate in property lookup.
    #[inline(always)]
    pub const fn is_receiver(self) -> bool {
        (self as u64) >= Self::RECEIVER_START && (self as u64) < Self::RECEIVER_END
    }
}

pub unsafe fn object_kind(addr: ObjectAddr) -> ObjectKind {
    let header = unsafe { &*addr.cast::<Header>().as_ptr() };
    // Safety: GC-callback context — there is no heap borrow to anchor at,
    // so the map word read from the visited header is promoted unsafely.
    // The load is atomic: mutators may still transition live objects' maps
    // while the sweeper walks the chunk.
    let map = header.map.as_raw().load_atomic(Ordering::Acquire);
    unsafe { Tagged::<Map>::from_value_unchecked(Value::from_bits(map)) }
        .kind()
        .kind()
}

pub unsafe fn object_layout(addr: ObjectAddr) -> Layout {
    let kind = unsafe { object_kind(addr) };
    unsafe {
        match kind {
            ObjectKind::Map => (*addr.cast::<Map>().as_ptr()).layout(),
            ObjectKind::FixedArray => (*addr.cast::<FixedArray>().as_ptr()).layout(),
            ObjectKind::FixedByteArray => (*addr.cast::<FixedByteArray>().as_ptr()).layout(),
            ObjectKind::DenseString => (*addr.cast::<DenseString>().as_ptr()).layout(),
            ObjectKind::Utf8String => (*addr.cast::<Utf8String>().as_ptr()).layout(),
            ObjectKind::ExternalString => (*addr.cast::<ExternalString>().as_ptr()).layout(),
            ObjectKind::AccessorPair => (*addr.cast::<AccessorPair>().as_ptr()).layout(),
            ObjectKind::CallableInfo => (*addr.cast::<CallableInfoObject>().as_ptr()).layout(),
            ObjectKind::Float => (*addr.cast::<Float>().as_ptr()).layout(),
            ObjectKind::Symbol => (*addr.cast::<Symbol>().as_ptr()).layout(),
            ObjectKind::Atom => (*addr.cast::<Atom>().as_ptr()).layout(),
            ObjectKind::BitArray => (*addr.cast::<BitArray>().as_ptr()).layout(),
            ObjectKind::Range => (*addr.cast::<Range>().as_ptr()).layout(),
            ObjectKind::HandlerTable => (*addr.cast::<HandlerTable>().as_ptr()).layout(),
            ObjectKind::ContextObject => (*addr.cast::<ContextObject>().as_ptr()).layout(),
            ObjectKind::ScopeInfo => (*addr.cast::<ScopeInfo>().as_ptr()).layout(),
            ObjectKind::FeedbackVector => (*addr.cast::<FeedbackVector>().as_ptr()).layout(),
            ObjectKind::Cell => (*addr.cast::<Cell>().as_ptr()).layout(),
            ObjectKind::PrototypeInfo => (*addr.cast::<PrototypeInfo>().as_ptr()).layout(),
            ObjectKind::DataHandler => (*addr.cast::<DataHandler>().as_ptr()).layout(),
            ObjectKind::NumberDictionary => (*addr.cast::<NumberDictionary>().as_ptr()).layout(),
            ObjectKind::NameDictionary => (*addr.cast::<NameDictionary>().as_ptr()).layout(),
            ObjectKind::Code => (*addr.cast::<Code>().as_ptr()).layout(),
            ObjectKind::AccessorInfo => (*addr.cast::<AccessorInfo>().as_ptr()).layout(),
            ObjectKind::ScriptContextTable => {
                (*addr.cast::<ScriptContextTable>().as_ptr()).layout()
            }
            ObjectKind::NameToIndexHashTable => {
                (*addr.cast::<NameToIndexHashTable>().as_ptr()).layout()
            }
            ObjectKind::ForeignLibrary => (*addr.cast::<ForeignLibrary>().as_ptr()).layout(),
            ObjectKind::CValue => (*addr.cast::<CValue>().as_ptr()).layout(),
            ObjectKind::TypeInfo => (*addr.cast::<TypeInfo>().as_ptr()).layout(),
            ObjectKind::ThreadObject => (*addr.cast::<ThreadObject>().as_ptr()).layout(),
            ObjectKind::AtomicI64Object => (*addr.cast::<AtomicI64Object>().as_ptr()).layout(),
            ObjectKind::AtomicRefObject => (*addr.cast::<AtomicRefObject>().as_ptr()).layout(),
            ObjectKind::Object
            | ObjectKind::Array
            | ObjectKind::ByteArray
            | ObjectKind::String
            | ObjectKind::Oddball => (*addr.cast::<Object>().as_ptr()).layout(),
            ObjectKind::Proxy => (*addr.cast::<ProxyObject>().as_ptr()).layout(),
            ObjectKind::BuiltinStart | ObjectKind::BuiltinEnd | ObjectKind::ReceiverEnd => {
                unreachable!("sentinel kind in object header")
            }
        }
    }
}

pub unsafe fn visit_object(addr: ObjectAddr, visitor: &mut dyn Visitor) {
    let kind = unsafe { object_kind(addr) };
    unsafe {
        match kind {
            ObjectKind::Map => (*addr.cast::<Map>().as_ptr()).visit_edges(visitor),
            ObjectKind::FixedArray => (*addr.cast::<FixedArray>().as_ptr()).visit_edges(visitor),
            ObjectKind::FixedByteArray => {
                (*addr.cast::<FixedByteArray>().as_ptr()).visit_edges(visitor)
            }
            ObjectKind::DenseString => (*addr.cast::<DenseString>().as_ptr()).visit_edges(visitor),
            ObjectKind::Utf8String => (*addr.cast::<Utf8String>().as_ptr()).visit_edges(visitor),
            ObjectKind::ExternalString => {
                (*addr.cast::<ExternalString>().as_ptr()).visit_edges(visitor)
            }
            ObjectKind::AccessorPair => {
                (*addr.cast::<AccessorPair>().as_ptr()).visit_edges(visitor)
            }
            ObjectKind::CallableInfo => {
                (*addr.cast::<CallableInfoObject>().as_ptr()).visit_edges(visitor)
            }
            ObjectKind::Float => (*addr.cast::<Float>().as_ptr()).visit_edges(visitor),
            ObjectKind::Symbol => (*addr.cast::<Symbol>().as_ptr()).visit_edges(visitor),
            ObjectKind::Atom => (*addr.cast::<Atom>().as_ptr()).visit_edges(visitor),
            ObjectKind::BitArray => (*addr.cast::<BitArray>().as_ptr()).visit_edges(visitor),
            ObjectKind::Range => (*addr.cast::<Range>().as_ptr()).visit_edges(visitor),
            ObjectKind::HandlerTable => {
                (*addr.cast::<HandlerTable>().as_ptr()).visit_edges(visitor)
            }
            ObjectKind::ContextObject => {
                (*addr.cast::<ContextObject>().as_ptr()).visit_edges(visitor)
            }
            ObjectKind::ScopeInfo => (*addr.cast::<ScopeInfo>().as_ptr()).visit_edges(visitor),
            ObjectKind::FeedbackVector => {
                (*addr.cast::<FeedbackVector>().as_ptr()).visit_edges(visitor)
            }
            ObjectKind::Cell => (*addr.cast::<Cell>().as_ptr()).visit_edges(visitor),
            ObjectKind::PrototypeInfo => {
                (*addr.cast::<PrototypeInfo>().as_ptr()).visit_edges(visitor)
            }
            ObjectKind::DataHandler => (*addr.cast::<DataHandler>().as_ptr()).visit_edges(visitor),
            ObjectKind::NumberDictionary => {
                (*addr.cast::<NumberDictionary>().as_ptr()).visit_edges(visitor)
            }
            ObjectKind::NameDictionary => {
                (*addr.cast::<NameDictionary>().as_ptr()).visit_edges(visitor)
            }
            ObjectKind::Code => (*addr.cast::<Code>().as_ptr()).visit_edges(visitor),
            ObjectKind::AccessorInfo => {
                (*addr.cast::<AccessorInfo>().as_ptr()).visit_edges(visitor)
            }
            ObjectKind::ScriptContextTable => {
                (*addr.cast::<ScriptContextTable>().as_ptr()).visit_edges(visitor)
            }
            ObjectKind::NameToIndexHashTable => {
                (*addr.cast::<NameToIndexHashTable>().as_ptr()).visit_edges(visitor)
            }
            ObjectKind::ForeignLibrary => {
                (*addr.cast::<ForeignLibrary>().as_ptr()).visit_edges(visitor)
            }
            ObjectKind::CValue => (*addr.cast::<CValue>().as_ptr()).visit_edges(visitor),
            ObjectKind::TypeInfo => (*addr.cast::<TypeInfo>().as_ptr()).visit_edges(visitor),
            ObjectKind::ThreadObject => {
                (*addr.cast::<ThreadObject>().as_ptr()).visit_edges(visitor)
            }
            ObjectKind::AtomicI64Object => {
                (*addr.cast::<AtomicI64Object>().as_ptr()).visit_edges(visitor)
            }
            ObjectKind::AtomicRefObject => {
                (*addr.cast::<AtomicRefObject>().as_ptr()).visit_edges(visitor)
            }
            ObjectKind::Object
            | ObjectKind::Array
            | ObjectKind::ByteArray
            | ObjectKind::String
            | ObjectKind::Oddball => (*addr.cast::<Object>().as_ptr()).visit_edges(visitor),
            ObjectKind::Proxy => (*addr.cast::<ProxyObject>().as_ptr()).visit_edges(visitor),
            ObjectKind::BuiltinStart | ObjectKind::BuiltinEnd | ObjectKind::ReceiverEnd => {
                unreachable!("sentinel kind in object header")
            }
        }
    }
}
