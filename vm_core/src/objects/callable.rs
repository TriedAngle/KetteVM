#[cfg(feature = "jit")]
use crate::JitEntry;
use crate::{
    Alloc, Code, DenseString, FeedbackVector, FixedArray, GcInit, GcSlot, GcType, Handle,
    HandlerTable, Header, Heap, HeapRef, LanguageMode, Name, NativeIndex, RawValue, RefMode,
    RefTypes, Smi, StrongPayload, Word, gc_object,
};
use core::sync::atomic::{AtomicU64, Ordering};
#[cfg(feature = "jit")]
use core::{ptr::NonNull, sync::atomic::AtomicPtr};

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
        mode: LanguageMode,
        tail_callable: bool,
        needs_bind_this: bool,
    ) -> Self {
        debug_assert!(register_count <= u16::MAX as usize);
        debug_assert!((1..=u16::MAX as usize).contains(&formal_min));
        debug_assert!((kind as u64) <= 0xf);
        Self(
            (register_count as u64 & Self::REGISTER_COUNT_MASK)
                | ((formal_min as u64 & 0xffff) << Self::FORMAL_MIN_SHIFT)
                | ((kind as u64 & 0xf) << Self::KIND_SHIFT)
                | (((mode as u64) & 0x3) << Self::MODE_SHIFT)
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
    pub fn mode(self) -> LanguageMode {
        LanguageMode::from_bits(((self.0 & Self::MODE_MASK) >> Self::MODE_SHIFT) as u8)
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

    #[inline(always)]
    pub fn from_raw(raw: u64) -> Self {
        Self(raw)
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

    #[inline(always)]
    pub fn raw(self) -> u64 {
        self.0
    }

    #[inline(always)]
    pub fn from_raw(raw: u64) -> Self {
        Self(raw)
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

    #[inline(always)]
    pub fn raw(self) -> u64 {
        self.0
    }

    #[inline(always)]
    pub fn from_raw(raw: u64) -> Self {
        Self(raw)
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

#[gc_object]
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
    pub name: GcSlot<Option<DenseString>>,
    /// Frame facts, language mode, kind and tail-callability.
    pub flags: AtomicU64,
    /// JS-visible `length`, constructor slot estimate and source unit.
    pub metadata: AtomicU64,
    /// Definition range in the compile unit.
    pub source_span: AtomicU64,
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

pub enum CallableInfoInit<M: RefTypes> {
    /// A compiled bytecode function.
    Bytecode {
        code: M::Ref<Code>,
        constants: M::Ref<FixedArray>,
        register_count: usize,
        handlers: Option<M::Ref<HandlerTable>>,
        expected_slots: usize,
        mode: LanguageMode,
        tail_callable: bool,
        needs_bind_this: bool,
        source_unit: u32,
        source_span: bytecode::SourceSpan,
    },
    /// A native function backed by the VM's NativeRegistry.
    Native {
        index: NativeIndex,
        mode: LanguageMode,
    },
}

impl<M: RefTypes> GcInit<M> for CallableInfoInit<M> {
    type Target = CallableInfoObject;

    fn init<'h, const YOUNG: bool>(self, dst: &mut Alloc<'_, CallableInfoObject>, heap: &'h Heap)
    where
        M: RefMode<'h>,
    {
        dst.header
            .map
            .init_value(heap.known().callable_map.get(heap));
        let empty = heap.known().empty_fixed_array.get(heap);
        match self {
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
                dst.function_data.write_init::<YOUNG>(
                    heap,
                    &*dst,
                    FunctionDataVal::Code(M::get(code, heap)),
                );
                dst.constants
                    .write_init::<YOUNG>(heap, &*dst, M::get(constants, heap));
                dst.flags.store(
                    CallableFlags::new(
                        register_count,
                        1,
                        FunctionKind::Normal,
                        mode,
                        tail_callable,
                        needs_bind_this,
                    )
                    .raw(),
                    Ordering::Relaxed,
                );
                dst.metadata.store(
                    CallableMetadata::new(0, expected_slots, source_unit).raw(),
                    Ordering::Relaxed,
                );
                dst.source_span.store(
                    CallableSourceSpan::new(source_span.start as u32, source_span.end as u32).raw(),
                    Ordering::Relaxed,
                );
                dst.handlers
                    .write_init::<YOUNG>(heap, &*dst, handlers.map(|h| M::get(h, heap)));
            }
            CallableInfoInit::Native { index, mode } => {
                dst.function_data
                    .write_init::<YOUNG>(heap, &*dst, FunctionDataVal::Native(index));
                dst.constants.write_init::<YOUNG>(heap, &*dst, empty);
                dst.flags.store(
                    CallableFlags::new(0, 1, FunctionKind::Normal, mode, false, false).raw(),
                    Ordering::Relaxed,
                );
                dst.metadata
                    .store(CallableMetadata::new(0, 0, 0).raw(), Ordering::Relaxed);
                dst.source_span
                    .store(CallableSourceSpan::new(0, 0).raw(), Ordering::Relaxed);
                dst.handlers.clear(heap);
            }
        }
        dst.feedback.clear(heap);
        #[cfg(feature = "jit")]
        dst.jit_entry
            .store(core::ptr::null_mut(), Ordering::Relaxed);
        dst.name.clear(heap);
    }
}

impl CallableInfoObject {
    #[inline(always)]
    fn load_flags(&self) -> CallableFlags {
        CallableFlags::from_raw(self.flags.load(Ordering::Acquire))
    }

    #[inline(always)]
    fn load_metadata(&self) -> CallableMetadata {
        CallableMetadata::from_raw(self.metadata.load(Ordering::Acquire))
    }

    #[inline(always)]
    fn load_source_span(&self) -> CallableSourceSpan {
        CallableSourceSpan::from_raw(self.source_span.load(Ordering::Acquire))
    }

    /// The packed frame facts and flags; the low 32 bits keep the old
    /// descriptor layout used by the inline cache.
    #[inline(always)]
    pub fn descriptor(&self) -> u64 {
        self.flags.load(Ordering::Acquire)
    }

    #[inline(always)]
    pub fn register_count(&self) -> usize {
        self.load_flags().register_count()
    }

    #[inline(always)]
    pub fn formal_min(&self) -> usize {
        self.load_flags().formal_min()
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

    /// The packed frame facts for a frame push.
    #[inline(always)]
    pub fn frame_facts(&self) -> (usize, usize) {
        let flags = self.load_flags();
        (flags.register_count(), flags.formal_min())
    }

    #[inline(always)]
    pub fn mode(&self) -> LanguageMode {
        self.load_flags().mode()
    }

    #[inline(always)]
    pub fn tail_callable(&self) -> bool {
        self.load_flags().tail_callable()
    }

    #[inline(always)]
    pub fn needs_bind_this(&self) -> bool {
        self.load_flags().needs_bind_this()
    }

    #[inline(always)]
    pub fn function_kind(&self) -> FunctionKind {
        self.load_flags().kind()
    }

    #[inline(always)]
    pub fn is_class_constructor(&self) -> bool {
        self.load_flags().is_class_constructor()
    }

    #[inline(always)]
    pub fn formal_parameter_count(&self) -> usize {
        self.formal_min().saturating_sub(1)
    }

    #[inline(always)]
    pub fn formal_length(&self) -> usize {
        self.load_metadata().formal_length()
    }

    #[inline(always)]
    pub fn expected_slots(&self) -> usize {
        self.load_metadata().expected_slots()
    }

    #[inline(always)]
    pub fn source_unit(&self) -> u32 {
        self.load_metadata().source_unit()
    }

    #[inline(always)]
    pub fn source_start(&self) -> u32 {
        self.load_source_span().start()
    }

    #[inline(always)]
    pub fn source_end(&self) -> u32 {
        self.load_source_span().end()
    }

    /// Bind a name without changing the function's `length`/`kind`.
    #[inline(always)]
    pub fn set_name(&self, heap: &Heap, name: Option<HeapRef<'_, DenseString>>) {
        self.name.set(heap, self, name);
    }

    pub fn set_metadata_full(
        &self,
        heap: &Heap,
        name: Option<HeapRef<'_, DenseString>>,
        formal_parameter_count: usize,
        formal_length: usize,
        kind: FunctionKind,
    ) {
        self.name.set(heap, self, name);
        let flags = self
            .load_flags()
            .with_formal_min(formal_parameter_count + 1)
            .with_kind(kind);
        self.flags.store(flags.raw(), Ordering::Release);
        let metadata = self.load_metadata().with_formal_length(formal_length);
        self.metadata.store(metadata.raw(), Ordering::Release);
    }

    /// Replace this callable's data and metadata with `other`'s.
    pub fn copy_from(&self, heap: &Heap, other: HeapRef<'_, CallableInfoObject>) {
        self.function_data
            .set(heap, self, other.function_data.get(heap));
        self.constants.set(heap, self, other.constants.get(heap));
        self.handlers.set(heap, self, other.handlers.get(heap));
        self.feedback.set(heap, self, other.feedback.get(heap));
        self.name.set(heap, self, other.name.get(heap));
        self.flags
            .store(other.flags.load(Ordering::Acquire), Ordering::Release);
        self.metadata
            .store(other.metadata.load(Ordering::Acquire), Ordering::Release);
        self.source_span
            .store(other.source_span.load(Ordering::Acquire), Ordering::Release);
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

    pub fn name<'a>(&self, heap: &'a Heap) -> Option<HeapRef<'a, DenseString>> {
        self.name.get(heap)
    }

    /// Decode a constant-pool property name.
    // TODO: this must handle also non constants and non interned strings and symbols
    pub fn constant_slot_name<'a>(&self, heap: &'a Heap, idx: usize) -> Name<'a> {
        let v = self.constants.get(heap).at(heap, idx);
        let name = v
            .cast::<DenseString>(heap)
            .expect("property name constant must be an interned string");
        name.into()
    }
}

#[cfg(feature = "jit")]
impl CallableInfoObject {
    #[inline(always)]
    pub fn jit_entry(&self) -> Option<NonNull<JitEntry>> {
        NonNull::new(self.jit_entry.load(Ordering::Acquire))
    }

    pub fn attach_jit_entry(&self, entry: NonNull<JitEntry>) {
        self.jit_entry.store(entry.as_ptr(), Ordering::Release);
    }
}
