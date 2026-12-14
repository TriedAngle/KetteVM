#[cfg(feature = "jit")]
use crate::JitEntry;
use crate::{
    Code, DenseString, EdgeVisitable, FeedbackVector, FixedArray, GcAlloc, GcObject, GcSlot,
    GcType, Handle, HandlerTable, Header, Heap, HeapRef, LanguageMode, Map, Name, NativeIndex,
    ObjectVtable, RawValue, Smi, StrongPayload, Value, Visitor, Word,
};
use core::alloc::Layout;
use core::cell::Cell;
#[cfg(feature = "jit")]
use core::ptr::NonNull;
#[cfg(feature = "jit")]
use core::sync::atomic::{AtomicPtr, Ordering};

/// Packed frame facts and callable flags.
///
/// Layout: `register_count (16) | formal_min (16) | kind (4) | mode (2) |
/// tail_callable (1) | needs_bind_this (1)`. `formal_min` is
/// `formal_parameter_count + 1`; the low 32 bits keep the old descriptor
/// layout used by the inline cache.
#[derive(Clone, Copy)]
#[repr(transparent)]
pub struct CallableFlags(u64);

impl CallableFlags {
    const REGISTER_COUNT_MASK: u64 = 0xffff;
    const FORMAL_MIN_SHIFT: u64 = 16;
    const FORMAL_MIN_MASK: u64 = 0xffff << Self::FORMAL_MIN_SHIFT;
    const KIND_SHIFT: u64 = 32;
    const KIND_MASK: u64 = 0xf << Self::KIND_SHIFT;
    const MODE_SHIFT: u64 = 36;
    const MODE_MASK: u64 = 0x3 << Self::MODE_SHIFT;
    const TAIL_CALLABLE: u64 = 1 << 38;
    const NEEDS_BIND_THIS: u64 = 1 << 39;

    #[inline]
    pub fn new(
        register_count: usize,
        formal_min: usize,
        kind: FunctionKind,
        mode: u8,
        tail_callable: bool,
        needs_bind_this: bool,
    ) -> Self {
        debug_assert!(register_count <= u16::MAX as usize);
        debug_assert!((1..=u16::MAX as usize).contains(&formal_min));
        debug_assert!((kind as u64) <= 0xf);
        debug_assert!(mode <= 0x3);
        Self(
            (register_count as u64 & Self::REGISTER_COUNT_MASK)
                | ((formal_min as u64 & 0xffff) << Self::FORMAL_MIN_SHIFT)
                | ((kind as u64 & 0xf) << Self::KIND_SHIFT)
                | ((mode as u64 & 0x3) << Self::MODE_SHIFT)
                | if tail_callable {
                    Self::TAIL_CALLABLE
                } else {
                    0
                }
                | if needs_bind_this {
                    Self::NEEDS_BIND_THIS
                } else {
                    0
                },
        )
    }

    #[inline]
    pub fn with_formal_min(self, formal_min: usize) -> Self {
        debug_assert!((1..=u16::MAX as usize).contains(&formal_min));
        Self(
            (self.0 & !Self::FORMAL_MIN_MASK)
                | ((formal_min as u64 & 0xffff) << Self::FORMAL_MIN_SHIFT),
        )
    }

    #[inline]
    pub fn with_kind(self, kind: FunctionKind) -> Self {
        debug_assert!((kind as u64) <= 0xf);
        Self((self.0 & !Self::KIND_MASK) | ((kind as u64 & 0xf) << Self::KIND_SHIFT))
    }

    #[inline(always)]
    pub fn register_count(self) -> usize {
        (self.0 & Self::REGISTER_COUNT_MASK) as usize
    }

    #[inline(always)]
    pub fn formal_min(self) -> usize {
        ((self.0 & Self::FORMAL_MIN_MASK) >> Self::FORMAL_MIN_SHIFT) as usize
    }

    #[inline(always)]
    pub fn kind(self) -> FunctionKind {
        FunctionKind::decode(((self.0 & Self::KIND_MASK) >> Self::KIND_SHIFT) as i64)
    }

    #[inline(always)]
    pub fn is_class_constructor(self) -> bool {
        ((self.0 & Self::KIND_MASK) >> Self::KIND_SHIFT)
            >= FunctionKind::BaseClassConstructor as u64
    }

    #[inline(always)]
    pub fn mode(self) -> u8 {
        ((self.0 & Self::MODE_MASK) >> Self::MODE_SHIFT) as u8
    }

    #[inline(always)]
    pub fn tail_callable(self) -> bool {
        self.0 & Self::TAIL_CALLABLE != 0
    }

    #[inline(always)]
    pub fn needs_bind_this(self) -> bool {
        self.0 & Self::NEEDS_BIND_THIS != 0
    }

    #[inline(always)]
    pub fn raw(self) -> u64 {
        self.0
    }
}

/// `formal_length (16) | expected_slots (16) | source_unit (32)`.
#[derive(Clone, Copy)]
#[repr(transparent)]
pub struct CallableMetadata(u64);

impl CallableMetadata {
    const FORMAL_LENGTH_MASK: u64 = 0xffff;
    const EXPECTED_SLOTS_SHIFT: u64 = 16;
    const EXPECTED_SLOTS_MASK: u64 = 0xffff << Self::EXPECTED_SLOTS_SHIFT;
    const SOURCE_UNIT_SHIFT: u64 = 32;

    #[inline]
    pub fn new(formal_length: usize, expected_slots: usize, source_unit: u32) -> Self {
        debug_assert!(formal_length <= u16::MAX as usize);
        debug_assert!(expected_slots <= u16::MAX as usize);
        Self(
            (formal_length as u64 & 0xffff)
                | ((expected_slots as u64 & 0xffff) << Self::EXPECTED_SLOTS_SHIFT)
                | ((source_unit as u64) << Self::SOURCE_UNIT_SHIFT),
        )
    }

    #[inline]
    pub fn with_formal_length(self, formal_length: usize) -> Self {
        debug_assert!(formal_length <= u16::MAX as usize);
        Self((self.0 & !Self::FORMAL_LENGTH_MASK) | (formal_length as u64 & 0xffff))
    }

    #[inline(always)]
    pub fn formal_length(self) -> usize {
        (self.0 & Self::FORMAL_LENGTH_MASK) as usize
    }

    #[inline(always)]
    pub fn expected_slots(self) -> usize {
        ((self.0 & Self::EXPECTED_SLOTS_MASK) >> Self::EXPECTED_SLOTS_SHIFT) as usize
    }

    #[inline(always)]
    pub fn source_unit(self) -> u32 {
        (self.0 >> Self::SOURCE_UNIT_SHIFT) as u32
    }
}

/// `source_start (32) | source_end (32)`.
#[derive(Clone, Copy)]
#[repr(transparent)]
pub struct CallableSourceSpan(u64);

impl CallableSourceSpan {
    #[inline]
    pub fn new(start: u32, end: u32) -> Self {
        Self(start as u64 | ((end as u64) << 32))
    }

    #[inline(always)]
    pub fn start(self) -> u32 {
        self.0 as u32
    }

    #[inline(always)]
    pub fn end(self) -> u32 {
        (self.0 >> 32) as u32
    }
}

/// Marker for `CallableInfoObject::function_data`: either a `Code` pointer
/// (bytecode function) or a `Smi` native-registry index (native function).
pub struct FunctionData;

#[derive(Clone, Copy)]
pub enum FunctionDataVal<'h> {
    Code(HeapRef<'h, Code>),
    Native(NativeIndex),
}

impl GcType for FunctionData {
    type Anchored<'h> = FunctionDataVal<'h>;

    #[inline(always)]
    unsafe fn decode<'h>(raw: RawValue, heap: &'h Heap) -> FunctionDataVal<'h> {
        if let Some(smi) = Smi::decode(raw) {
            debug_assert!(smi.value() >= 0);
            FunctionDataVal::Native(NativeIndex(smi.value() as usize))
        } else {
            debug_assert!(raw.is_strong_ptr());
            let code = unsafe { <Code as GcType>::decode(raw, heap) };
            debug_assert!(code.upcast().is::<Code>(heap));
            FunctionDataVal::Code(code)
        }
    }

    #[inline(always)]
    fn encode<'h>(val: FunctionDataVal<'h>, _heap: &Heap) -> RawValue {
        match val {
            FunctionDataVal::Code(code) => code.raw(),
            FunctionDataVal::Native(index) => Smi::new(index.0 as i64).encode(),
        }
    }

    #[inline(always)]
    fn barrier_word(raw: RawValue) -> Option<Word> {
        if raw.is_ptr() {
            debug_assert!(raw.is_strong_ptr());
            Some(raw.to_bits())
        } else {
            None
        }
    }
}
impl StrongPayload for FunctionData {}

#[repr(C)]
pub struct CallableInfoObject {
    pub header: Header,
    /// `function_data`: a `Code` for bytecode functions or a `Smi`
    /// native-registry index for native functions.
    pub function_data: GcSlot<FunctionData>,
    pub constants: GcSlot<FixedArray>,
    pub handlers: GcSlot<Option<HandlerTable>>,
    /// Inline-cache state for this function's property-access sites;
    /// the hole while the function has no feedback slots.
    pub feedback: GcSlot<Option<FeedbackVector>>,
    /// Stable JIT publication point; null until the function is compiled.
    /// The entry lives outside the moving heap and is never visited.
    #[cfg(feature = "jit")]
    pub jit_entry: AtomicPtr<JitEntry>,
    pub name: GcSlot,
    /// Frame facts, language mode, kind and tail-callability.
    pub flags: Cell<CallableFlags>,
    /// JS-visible `length`, constructor slot estimate and source unit.
    pub metadata: Cell<CallableMetadata>,
    /// Definition range in the compile unit.
    pub source_span: Cell<CallableSourceSpan>,
}

#[repr(i64)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum FunctionKind {
    #[default]
    Normal,
    Generator,
    Arrow,
    Method,
    Getter,
    Setter,
    BaseClassConstructor,
    DerivedClassConstructor,
    /// synthesized default constructor of a derived class:
    /// `constructor(...args) { super(...args) }`
    DefaultDerivedConstructor,
}

impl FunctionKind {
    pub const fn is_constructible(self) -> bool {
        matches!(
            self,
            Self::Normal
                | Self::BaseClassConstructor
                | Self::DerivedClassConstructor
                | Self::DefaultDerivedConstructor
        )
    }

    pub const fn is_class_constructor(self) -> bool {
        matches!(
            self,
            Self::BaseClassConstructor
                | Self::DerivedClassConstructor
                | Self::DefaultDerivedConstructor
        )
    }

    pub const fn is_derived_class_constructor(self) -> bool {
        matches!(
            self,
            Self::DerivedClassConstructor | Self::DefaultDerivedConstructor
        )
    }

    pub const fn needs_prototype(self) -> bool {
        matches!(self, Self::Normal)
    }

    #[inline]
    pub fn decode(value: i64) -> Self {
        match value {
            x if x == Self::Normal as i64 => Self::Normal,
            x if x == Self::Generator as i64 => Self::Generator,
            x if x == Self::Arrow as i64 => Self::Arrow,
            x if x == Self::Method as i64 => Self::Method,
            x if x == Self::Getter as i64 => Self::Getter,
            x if x == Self::Setter as i64 => Self::Setter,
            x if x == Self::BaseClassConstructor as i64 => Self::BaseClassConstructor,
            x if x == Self::DerivedClassConstructor as i64 => Self::DerivedClassConstructor,
            x if x == Self::DefaultDerivedConstructor as i64 => Self::DefaultDerivedConstructor,
            _ => panic!("invalid function kind"),
        }
    }
}

pub enum CallableInfoInit<'a> {
    /// A compiled bytecode function.
    Bytecode {
        code: Handle<'a, Code>,
        constants: Handle<'a, FixedArray>,
        register_count: usize,
        handlers: Option<Handle<'a, HandlerTable>>,
        expected_slots: usize,
        mode: u8,
        tail_callable: bool,
        needs_bind_this: bool,
        source_unit: u32,
        source_span: bytecode::SourceSpan,
    },
    /// A native function backed by the VM's NativeRegistry.
    Native { index: NativeIndex, mode: u8 },
}

static CALLABLE_INFO_VTABLE: ObjectVtable = ObjectVtable::new::<CallableInfoObject>(
    "CallableInfoObject",
    Some(Layout::new::<CallableInfoObject>()),
);

unsafe impl GcObject for CallableInfoObject {
    #[inline(always)]
    fn matches_map(map: &Map) -> bool {
        core::ptr::eq(map.vtable(), &CALLABLE_INFO_VTABLE)
    }

    fn header(&self) -> &Header {
        &self.header
    }
}

impl GcAlloc for CallableInfoObject {
    type Init<'a> = CallableInfoInit<'a>;
    const VTABLE: &'static ObjectVtable = &CALLABLE_INFO_VTABLE;

    fn layout_for(_config: &Self::Init<'_>) -> Layout {
        Layout::new::<Self>()
    }

    fn init(&mut self, heap: &Heap, config: &Self::Init<'_>) {
        self.header
            .map
            .init_value(heap.known().callable_map.get(heap));
        let empty = heap.known().empty_fixed_array.get(heap);
        match config {
            CallableInfoInit::Bytecode {
                code,
                constants,
                register_count,
                handlers,
                expected_slots,
                mode,
                tail_callable,
                needs_bind_this,
                source_unit,
                source_span,
            } => {
                self.function_data
                    .set(heap, &*self, FunctionDataVal::Code(code.get(heap)));
                self.constants.set(heap, &*self, constants.get(heap));
                self.flags.set(CallableFlags::new(
                    *register_count,
                    1,
                    FunctionKind::Normal,
                    *mode,
                    *tail_callable,
                    *needs_bind_this,
                ));
                self.metadata
                    .set(CallableMetadata::new(0, *expected_slots, *source_unit));
                self.source_span.set(CallableSourceSpan::new(
                    source_span.start as u32,
                    source_span.end as u32,
                ));
                self.handlers
                    .set(heap, &*self, handlers.map(|h| h.get(heap)));
            }
            CallableInfoInit::Native { index, mode } => {
                self.function_data
                    .set(heap, &*self, FunctionDataVal::Native(*index));
                self.constants.set(heap, &*self, empty);
                self.flags.set(CallableFlags::new(
                    0,
                    1,
                    FunctionKind::Normal,
                    *mode,
                    false,
                    false,
                ));
                self.metadata.set(CallableMetadata::new(0, 0, 0));
                self.source_span.set(CallableSourceSpan::new(0, 0));
                self.handlers.clear(heap);
            }
        }
        self.feedback.clear(heap);
        #[cfg(feature = "jit")]
        self.jit_entry
            .store(core::ptr::null_mut(), Ordering::Relaxed);
        self.name
            .init_value(heap.known().the_hole.get(heap).erase());
    }

    fn layout(&self) -> Layout {
        Layout::new::<Self>()
    }
}

impl EdgeVisitable for CallableInfoObject {
    fn visit_edges(&self, visitor: &mut dyn Visitor) {
        visitor.visit_atomic(self.header.map.as_raw());
        visitor.visit(self.function_data.as_raw());
        visitor.visit(self.constants.as_raw());
        visitor.visit(self.handlers.as_raw());
        visitor.visit(self.feedback.as_raw());
        visitor.visit(self.name.as_raw());
    }
}

impl CallableInfoObject {
    /// The packed frame facts and flags; the low 32 bits keep the old
    /// descriptor layout used by the inline cache.
    #[inline(always)]
    pub fn descriptor(&self) -> u64 {
        self.flags.get().raw()
    }

    #[inline(always)]
    pub fn register_count(&self) -> usize {
        self.flags.get().register_count()
    }

    #[inline(always)]
    pub fn formal_min(&self) -> usize {
        self.flags.get().formal_min()
    }

    #[inline(always)]
    pub fn function_data<'a>(&self, heap: &'a Heap) -> FunctionDataVal<'a> {
        self.function_data.get(heap)
    }

    /// The native-registry index when this is a native function.
    #[inline(always)]
    pub fn native_index(&self, heap: &Heap) -> Option<NativeIndex> {
        match self.function_data.get(heap) {
            FunctionDataVal::Native(index) => Some(index),
            FunctionDataVal::Code(_) => None,
        }
    }

    /// The instruction stream when this is a bytecode function.
    #[inline(always)]
    pub fn code<'a>(&self, heap: &'a Heap) -> Option<HeapRef<'a, Code>> {
        match self.function_data.get(heap) {
            FunctionDataVal::Code(code) => Some(code),
            FunctionDataVal::Native(_) => None,
        }
    }

    #[cfg(feature = "jit")]
    #[inline(always)]
    pub fn jit_entry(&self) -> Option<NonNull<JitEntry>> {
        NonNull::new(self.jit_entry.load(Ordering::Acquire))
    }

    #[cfg(feature = "jit")]
    pub fn attach_jit_entry(&self, entry: NonNull<JitEntry>) {
        self.jit_entry.store(entry.as_ptr(), Ordering::Release);
    }

    /// The packed frame facts for a frame push.
    #[inline(always)]
    pub fn frame_facts(&self) -> (usize, usize) {
        let flags = self.flags.get();
        (flags.register_count(), flags.formal_min())
    }

    #[inline(always)]
    pub fn mode(&self) -> LanguageMode {
        LanguageMode::from_mode(self.flags.get().mode())
    }

    #[inline(always)]
    pub fn tail_callable(&self) -> bool {
        self.flags.get().tail_callable()
    }

    #[inline(always)]
    pub fn needs_bind_this(&self) -> bool {
        self.flags.get().needs_bind_this()
    }

    #[inline(always)]
    pub fn function_kind(&self) -> FunctionKind {
        self.flags.get().kind()
    }

    #[inline(always)]
    pub fn is_class_constructor(&self) -> bool {
        self.flags.get().is_class_constructor()
    }

    #[inline(always)]
    pub fn formal_parameter_count(&self) -> usize {
        self.formal_min().saturating_sub(1)
    }

    #[inline(always)]
    pub fn formal_length(&self) -> usize {
        self.metadata.get().formal_length()
    }

    #[inline(always)]
    pub fn expected_slots(&self) -> usize {
        self.metadata.get().expected_slots()
    }

    #[inline(always)]
    pub fn source_unit(&self) -> u32 {
        self.metadata.get().source_unit()
    }

    #[inline(always)]
    pub fn source_start(&self) -> u32 {
        self.source_span.get().start()
    }

    #[inline(always)]
    pub fn source_end(&self) -> u32 {
        self.source_span.get().end()
    }

    /// Bind a name without changing the function's `length`/`kind`.
    pub fn set_name(&self, heap: &Heap, name: Option<Value<'_>>) {
        self.name.set(
            heap,
            self,
            name.unwrap_or_else(|| heap.known().the_hole.get(heap).erase()),
        );
    }

    pub fn set_metadata_full(
        &self,
        heap: &Heap,
        name: Option<Value<'_>>,
        formal_parameter_count: usize,
        formal_length: usize,
        kind: FunctionKind,
    ) {
        self.name.set(
            heap,
            self,
            name.unwrap_or_else(|| heap.known().the_hole.get(heap).erase()),
        );
        self.flags.set(
            self.flags
                .get()
                .with_formal_min(formal_parameter_count + 1)
                .with_kind(kind),
        );
        self.metadata
            .set(self.metadata.get().with_formal_length(formal_length));
    }

    /// Replace this callable's data and metadata with `other`'s.
    pub fn copy_from(&self, heap: &Heap, other: HeapRef<'_, CallableInfoObject>) {
        self.function_data
            .set(heap, self, other.function_data.get(heap));
        self.constants.set(heap, self, other.constants.get(heap));
        self.handlers.set(heap, self, other.handlers.get(heap));
        self.feedback.set(heap, self, other.feedback.get(heap));
        self.name.set(heap, self, other.name.get(heap));
        self.flags.set(other.flags.get());
        self.metadata.set(other.metadata.get());
        self.source_span.set(other.source_span.get());
        #[cfg(feature = "jit")]
        self.jit_entry
            .store(core::ptr::null_mut(), Ordering::Relaxed);
    }

    /// Attach the (already allocated) inline-cache state.
    pub fn set_feedback(&self, heap: &Heap, vector: Handle<'_, FeedbackVector>) {
        self.feedback.set(heap, self, Some(vector.get(heap)));
    }

    #[inline(always)]
    pub fn feedback<'a>(&self, heap: &'a Heap) -> Option<HeapRef<'a, FeedbackVector>> {
        self.feedback.get(heap)
    }

    pub fn name<'a>(&self, heap: &'a Heap) -> Option<Value<'a>> {
        self.name
            .get(heap)
            .get_as::<DenseString>(heap)
            .map(|name| name.erase())
    }

    /// Decode a constant-pool property name.
    // TODO: this must handle also non constants and non interned strings and symbols
    pub fn constant_slot_name<'a>(&self, heap: &'a Heap, idx: usize) -> Name<'a> {
        let v = self.constants.get(heap).at(heap, idx);
        let name = v
            .get_as::<DenseString>(heap)
            .expect("property name constant must be an interned string");
        name.into()
    }
}
