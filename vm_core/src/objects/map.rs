use crate::{
    Alloc, Atom, Cell, DenseString, Dynamic, EdgeVisitable, ExternalString, FixedArray, GcAlloc,
    GcInit, GcSlot, Header, Heap, HeapRef, InlineArray, InlineLen, MaybeWeak, MaybeWeakVal, Name,
    NativeIndex, Object, ObjectVtable, PrototypeInfo, RawValue, RefMode, RefTypes, SlotName, Smi,
    StringRef, TransitionArray, Utf8String, Value, Visitor, WeakFixedArray, WithMap,
    gc_object,
};
use bitflags::bitflags;
use core::alloc::Layout;
use core::sync::atomic::Ordering;

#[repr(C)]
pub struct MapCounts {
    pub descriptor_count: u16,
    pub value_slot_count: u16,
    pub internal_slot_count: u16,
}

impl InlineLen for MapCounts {
    #[inline(always)]
    fn inline_len(&self) -> usize {
        self.descriptor_count as usize
    }
}

#[gc_object(custom_visit, layout = Self::layout_for(self.descriptor_count()))]
pub struct Map {
    pub header: Header,
    /// Object capability flags and atomic dynamic flags.
    pub flags: GcSlot<Smi>,
    pub vtable: &'static ObjectVtable,
    /// The prototype(s) for property lookup:
    /// - an object: single parent (JS `[[Prototype]]`)
    /// - a `FixedArray` of objects: multiple parents in priority order
    /// - the hole: no parents (null-proto root)
    pub prototype: GcSlot<Dynamic>,
    pub prototype_validity_cell: GcSlot<MaybeWeak<Cell>>,
    /// Shared transition-tree edges: `[name, target]` pairs (RCU-published).
    pub transitions: GcSlot<Option<WeakFixedArray>>,
    pub pred: GcSlot<Option<Map>>,
    pub prototype_info: GcSlot<Option<PrototypeInfo>>,
    pub descriptors: InlineArray<SlotDescriptor, MapCounts>,
}

const _: () = assert!(core::mem::size_of::<Map>() == 72);

// Safety: all mutable fields on `Map` are atomic slots; `value_slot_count`,
// `descriptor_count`, `pred`, and `descriptors` are immutable after init.
unsafe impl Send for Map {}
unsafe impl Sync for Map {}

impl Map {
    pub const NO_VALIDITY_CELL_SENTINEL: Smi = Smi::new(0);
    const NO_VALIDITY_CELL: MaybeWeakVal<'static, Cell> =
        unsafe { MaybeWeakVal::from_raw_unchecked(Self::NO_VALIDITY_CELL_SENTINEL.encode()) };

    /// Extra slots reserved beyond the parser's property estimate.
    pub const SLACK_MARGIN: usize = 8;

    #[inline(always)]
    pub fn layout_for(descriptor_count: usize) -> Layout {
        InlineArray::<SlotDescriptor, MapCounts>::layout_for::<Self>(descriptor_count)
    }

    #[inline(always)]
    pub fn vtable(&self) -> &'static ObjectVtable {
        self.vtable
    }

    #[inline(always)]
    pub fn is_type<T: GcAlloc>(&self) -> bool {
        core::ptr::eq(self.vtable, T::VTABLE)
    }

    #[inline(always)]
    pub fn value_slot_count(&self) -> usize {
        self.descriptors.header().value_slot_count as usize
    }

    #[inline(always)]
    pub fn descriptor_count(&self) -> usize {
        self.descriptors.len()
    }

    #[inline(always)]
    pub fn internal_slot_count(&self) -> usize {
        self.descriptors.header().internal_slot_count as usize
    }

    #[inline(always)]
    pub fn kind(&self) -> MapKind {
        MapKind::new(self.flags.to_smi_unchecked().value() as u64)
    }

    #[inline(always)]
    pub fn is_prototype(&self) -> bool {
        MapKind::new(self.flags.load_smi_acquire().value() as u64).is_prototype()
    }

    pub fn mark_prototype(&self, heap: &Heap) {
        self.mark_flags(MapKind::PROTOTYPE, heap);
    }

    /// Eagerly marks `proto` (or every parent in a multi-parent list) with
    /// `MapKind::PROTOTYPE`. Bootstrap-safe: checks `is_receiver` rather than
    /// well-known oddball handles.
    pub fn mark_prototype_value(heap: &Heap, proto: Value<'_>) {
        let Some(any) = proto.as_heap_object() else {
            return;
        };
        let map = any.map(heap);
        if map.kind().is_receiver() {
            map.mark_prototype(heap);
        } else if let Some(pairs) = any.cast::<FixedArray>(heap) {
            let len = pairs.len();
            let mut i = 1;
            while i < len {
                Self::mark_prototype_value(heap, pairs.at(heap, i));
                i += 2;
            }
        }
    }

    pub fn set_prototype(&self, heap: &Heap, proto: Value<'_>) {
        self.prototype.set_release(heap, self, proto);
        Self::mark_prototype_value(heap, proto);
    }

    /// Monotonic union of `flags` into this map.
    pub fn mark_flags(&self, flags: MapKind, _heap: &Heap) {
        if flags == MapKind::NONE {
            return;
        }
        let mut current = self.flags.to_smi_unchecked();
        loop {
            let kind = MapKind::new(current.value() as u64);
            let new_kind = kind.union(flags);
            if new_kind == kind {
                return;
            }
            match self
                .flags
                .compare_exchange_smi(current, Smi::new(new_kind.bits() as i64))
            {
                Ok(_) => return,
                Err(observed) => current = observed,
            }
        }
    }

    #[inline(always)]
    pub fn is_multi_parent(&self) -> bool {
        self.kind().contains(MapKind::MULTI_PARENT)
    }

    #[inline(always)]
    pub fn is_indexable(&self) -> bool {
        self.kind().contains(MapKind::INDEXABLE)
    }

    pub fn has_callable_parent(&self) -> bool {
        MapKind::new(self.flags.load_smi_acquire().value() as u64)
            .contains(MapKind::CALLABLE_PARENT)
    }

    /// Set inherited flags from the parent-pair list.
    pub fn sync_parent_flags(&self, heap: &Heap) {
        if !self.is_multi_parent() {
            return;
        }
        let Some(pairs) = self.prototype.get_acquire(heap).cast::<FixedArray>(heap) else {
            return;
        };
        self.mark_flags(list_parent_flags(heap, pairs), heap);
    }

    pub fn try_get_prototype_info<'a>(&self, heap: &'a Heap) -> Option<HeapRef<'a, PrototypeInfo>> {
        self.prototype_info.get_acquire(heap)
    }

    pub fn published_validity_cell<'a>(&self, heap: &'a Heap) -> Option<HeapRef<'a, Cell>> {
        self.prototype_validity_cell.get_acquire(heap).as_strong()
    }

    pub fn is_prototype_validity_cell_valid(&self, heap: &Heap) -> bool {
        match self.published_validity_cell(heap) {
            Some(cell) => cell.is_valid(heap),
            None => true,
        }
    }

    pub fn set_validity_cell(&self, heap: &Heap, cell: HeapRef<'_, Cell>) {
        self.prototype_validity_cell
            .set_release(heap, self, cell.as_maybe_weak());
    }

    pub fn set_validity_cell_sentinel(&self, heap: &Heap) {
        self.prototype_validity_cell
            .store(heap, self, Self::NO_VALIDITY_CELL, Ordering::Relaxed);
    }

    #[inline(always)]
    pub fn descriptors(&self) -> &[SlotDescriptor] {
        self.descriptors.as_slice()
    }

    #[inline(always)]
    pub fn descriptor(&self, i: usize) -> &SlotDescriptor {
        self.descriptors.at(i)
    }

    /// Whether the array `length` descriptor is writable.
    pub fn length_writable(&self, heap: &Heap) -> bool {
        let name = heap.known().strings.length.get(heap);
        self.descriptors()
            .iter()
            .find(|d| d.name(heap) == name)
            .is_some_and(|d| d.flags().is_writable())
    }

    pub fn transition_array<'a>(&self, heap: &'a Heap) -> Option<TransitionArray<'a>> {
        self.transitions.get_acquire(heap).map(TransitionArray::new)
    }
}

/// Inherited map flags from a parent-pair list.
fn list_parent_flags(heap: &Heap, pairs: HeapRef<'_, FixedArray>) -> MapKind {
    let mut flags = MapKind::NONE;
    let mut i = 1;
    while i < pairs.len() {
        let value = pairs.at(heap, i);
        if value.is_strong_ptr() {
            if let Some(nested) = value.cast::<FixedArray>(heap) {
                flags = flags.union(list_parent_flags(heap, nested));
            } else if let Some(parent) = value.as_heap_object() {
                let map = parent.map(heap);
                if map.kind().is_callable() || map.has_callable_parent() {
                    flags = flags.union(MapKind::CALLABLE_PARENT);
                }
                if map.kind().is_indexable() {
                    flags = flags.union(MapKind::INDEXABLE);
                }
            }
        }
        i += 2;
    }
    flags
}

pub struct MapInit<'a, M: RefTypes> {
    pub vtable: &'static ObjectVtable,
    pub kind: MapKind,
    /// Hidden VM slots reserved at `Object::slots[0..internal_slots]` before
    /// descriptor-backed data properties.
    pub internal_slots: usize,
    pub descriptors: &'a [(M::Ref<SlotName>, SlotFlags, M::Ref<Dynamic>)],
    /// the hole = no prototype (null-proto for JS maps).
    pub prototype: M::Ref<Dynamic>,
}

impl<'a, M: RefTypes> MapInit<'a, M> {
    pub fn object(
        kind: MapKind,
        descriptors: &'a [(M::Ref<SlotName>, SlotFlags, M::Ref<Dynamic>)],
        prototype: M::Ref<Dynamic>,
    ) -> Self {
        Self {
            vtable: Object::VTABLE,
            kind,
            internal_slots: 0,
            descriptors,
            prototype,
        }
    }

    pub fn for_type<T: GcAlloc>(
        kind: MapKind,
        descriptors: &'a [(M::Ref<SlotName>, SlotFlags, M::Ref<Dynamic>)],
        prototype: M::Ref<Dynamic>,
    ) -> Self {
        Self {
            vtable: T::VTABLE,
            kind,
            internal_slots: 0,
            descriptors,
            prototype,
        }
    }

    /// Map for a `Send + Sync` GC type that may be passed by reference across threads.
    pub fn for_shared_type<T: GcAlloc + Send + Sync>(
        kind: MapKind,
        descriptors: &'a [(M::Ref<SlotName>, SlotFlags, M::Ref<Dynamic>)],
        prototype: M::Ref<Dynamic>,
    ) -> Self {
        Self::for_type::<T>(kind.union(MapKind::BY_REF), descriptors, prototype)
    }

    pub fn with_internal_slots(mut self, internal_slots: usize) -> Self {
        self.internal_slots = internal_slots;
        self
    }
}

impl<M: RefTypes> GcInit<M> for MapInit<'_, M> {
    type Target = Map;

    fn layout(&self) -> Layout {
        Map::layout_for(self.descriptors.len())
    }

    fn init<'h, const YOUNG: bool>(self, dst: &mut Alloc<'_, Map>, heap: &'h Heap)
    where
        M: RefMode<'h>,
    {
        // Use raw word so bootstrap can allocate `map_map` before wiring it to itself.
        let map_word =
            RawValue::from_bits(heap.known().map_map.as_raw().load_atomic(Ordering::Relaxed));
        unsafe { dst.header.map.init_raw(map_word) };
        dst.vtable = self.vtable;
        let data_slots = self
            .descriptors
            .iter()
            .filter(|(_, flags, _)| !flags.is_accessor())
            .count();
        let counts = MapCounts {
            descriptor_count: u16::try_from(self.descriptors.len())
                .expect("descriptor_count fits u16"),
            internal_slot_count: u16::try_from(self.internal_slots)
                .expect("internal_slot_count fits u16"),
            value_slot_count: u16::try_from(self.internal_slots + data_slots)
                .expect("value_slot_count fits u16"),
        };
        let prototype = M::get(self.prototype, heap);
        debug_assert_eq!(
            prototype.cast::<FixedArray>(heap).is_some(),
            self.kind.contains(MapKind::MULTI_PARENT),
            "MULTI_PARENT must match the prototype storage"
        );
        dst.flags.set_smi(Smi::new(self.kind.bits() as i64));
        dst.prototype.write_init::<YOUNG>(heap, &*dst, prototype);
        Map::mark_prototype_value(heap, prototype);
        dst.pred.clear(heap);
        dst.transitions.clear(heap);
        let validity_cell = if self.kind.is_receiver() {
            heap.known()
                .invalid_prototype_validity_cell
                .get(heap)
                .as_maybe_weak()
        } else {
            Map::NO_VALIDITY_CELL
        };
        dst.prototype_validity_cell
            .write_init::<YOUNG>(heap, &*dst, validity_cell);
        dst.prototype_info.clear(heap);
        dst.init_inline_with(
            |o| &mut o.descriptors,
            counts,
            |i| {
                // Safety: `SlotDescriptor` lives inside `Map`, and `name`/`value` are initialized below.
                unsafe {
                    SlotDescriptor {
                        name: GcSlot::uninit(),
                        flags: GcSlot::new_smi(Smi::new(self.descriptors[i].1.bits() as i64)),
                        value: GcSlot::uninit(),
                    }
                }
            },
        );
        for (i, (name, _, value)) in self.descriptors.iter().enumerate() {
            let d = dst.descriptor(i);
            d.name.write_init::<YOUNG>(heap, &*dst, M::get(*name, heap));
            d.value
                .write_init::<YOUNG>(heap, &*dst, M::get(*value, heap));
        }
    }
}

impl EdgeVisitable for Map {
    fn visit_edges(&self, visitor: &mut dyn Visitor) {
        visitor.visit(self.header.map.as_raw());
        visitor.visit(self.prototype.as_raw());
        visitor.visit(self.pred.as_raw());
        visitor.visit_map_transitions(self.transitions.as_raw());
        visitor.visit(self.prototype_info.as_raw());
        visitor.visit(self.prototype_validity_cell.as_raw());
        for d in self.descriptors() {
            visitor.visit(d.name.as_raw());
            visitor.visit(d.value.as_raw());
        }
    }
}

/// Indexed elements storage kind.
#[derive(Debug, Copy, Clone, PartialEq, Eq, PartialOrd, Ord)]
#[repr(u8)]
pub enum ElementsKind {
    /// Dense `FixedArray`, no holes.
    Packed = 0,
    /// `FixedArray` with `the_hole` gaps.
    Holey = 1,
    // TODO: unboxed double backing.
    PackedDouble = 2,
    // TODO: unboxed double backing with holes.
    HoleyDouble = 3,
    /// Sparse `NumberDictionary` backing.
    Dictionary = 4,
    /// No indexed properties.
    None = 5,
}

impl ElementsKind {
    #[inline]
    pub const fn is_holey(self) -> bool {
        matches!(self, Self::Holey | Self::HoleyDouble)
    }

    /// Dense `FixedArray` backing: direct indexing, no lookup dispatch.
    #[inline]
    pub const fn is_dense(self) -> bool {
        (self as u8) < Self::Dictionary as u8
    }
}

bitflags! {
    /// Per-map capability and layout bitflags (byte 0: layout/receiver bits,
    /// byte 1: capability flags, byte 2: embedded `ElementsKind`, bit 24+: misc).
    #[derive(Debug, Copy, Clone, PartialEq, Eq)]
    #[repr(transparent)]
    pub struct MapKind: u64 {
        const NONE = 0;

        // Core layout and receiver capability bits (0..7).
        const BIT_RECEIVER = 1 << 0;
        const BIT_OBJECT_LAYOUT = 1 << 1;
        const BIT_ARRAY = 1 << 2;
        const BIT_PROXY = 1 << 3;
        const BIT_ODDBALL = 1 << 4;
        const BIT_CUSTOM_CALLABLE = 1 << 5;
        const BIT_SUBTYPE = 1 << 6;

        /// Receiver with non-`Object` Rust layout (e.g. `AtomicI64Object`, `AtomicRefObject`).
        const RECEIVER = Self::BIT_RECEIVER.bits();
        /// Ordinary JS/Kette `Object` receiver.
        const OBJECT = Self::BIT_RECEIVER.bits() | Self::BIT_OBJECT_LAYOUT.bits();
        /// ECMAScript Array exotic object (`Object` layout + array length semantics).
        const ARRAY = Self::BIT_RECEIVER.bits() | Self::BIT_OBJECT_LAYOUT.bits() | Self::BIT_ARRAY.bits();
        /// ECMAScript Proxy exotic object (`ProxyObject` layout).
        const PROXY = Self::BIT_RECEIVER.bits() | Self::BIT_PROXY.bits();
        /// Sentinel / oddball heap value (`undefined`, `null`, booleans, the hole; `Object` layout, not a receiver).
        const ODDBALL = Self::BIT_OBJECT_LAYOUT.bits() | Self::BIT_ODDBALL.bits();
        /// Subtype with `Object` prefix layout plus extra trailing Rust fields (e.g. `CValue`, `ThreadObject`).
        const OBJECT_SUBTYPE = Self::BIT_RECEIVER.bits() | Self::BIT_OBJECT_LAYOUT.bits() | Self::BIT_SUBTYPE.bits();
        /// Callable that dispatches via `ObjectVtable::call_target` / `callable_info`.
        const CUSTOM_CALLABLE = Self::BIT_CUSTOM_CALLABLE.bits();

        const EXTENDABLE = 1 << 8;
        const CALLABLE = 1 << 9;
        const CONSTRUCTOR = 1 << 10;
        const UTF8 = 1 << 11;
        const PRIMITIVE_WRAPPER = 1 << 12;
        const CLASS_CONSTRUCTOR = 1 << 13;
        const LATIN1 = 1 << 14;
        const PROTOTYPE = 1 << 15;
        /// Embedded 8-bit `ElementsKind` field in bits 16..24.
        const ELEMENTS_BITS = 0xff << 16;
        const PROPERTIES_DICTIONARY = 1 << 24;
        const IMMUTABLE_PROTO = 1 << 25;
        /// Date instances carry a [[DateValue]] in their first value slot.
        const DATE = 1 << 26;
        /// Error instances carry [[ErrorData]] (the `"Error"` builtin tag).
        const ERROR = 1 << 27;
        const BOUND = 1 << 28;
        /// Arguments exotic object: slots[0] is `[[ParameterMap]]`.
        const ARGUMENTS = 1 << 29;
        /// The prototype slot is a Self-style parent-pair list.
        const MULTI_PARENT = 1 << 30;
        /// Some parent in the list is callable (monotonic).
        const CALLABLE_PARENT = 1 << 31;
        /// Normal keyed access `[]` is overridden.
        const INDEXABLE = 1 << 32;
        /// Value may be sent across threads by reference without cloning.
        const BY_REF = 1 << 33;
        /// Frozen object or array: elements, array length, and parent slots are immutable.
        const FROZEN = 1 << 34;
        /// ECMAScript Symbol primitive (concrete type lives in js_runtime).
        const SYMBOL = 1 << 35;

        /// Flags indicating hidden VM internal slots stored in `Object::slots[0..k]`.
        const INTERNAL_SLOTS = Self::CALLABLE.bits()
            | Self::CLASS_CONSTRUCTOR.bits()
            | Self::BOUND.bits()
            | Self::ARGUMENTS.bits()
            | Self::PRIMITIVE_WRAPPER.bits()
            | Self::DATE.bits()
            | Self::ERROR.bits();
    }
}

impl MapKind {
    pub const ELEMENTS_SHIFT: u32 = 16;
    pub const ELEMENTS_MASK: u64 = Self::ELEMENTS_BITS.bits();

    const PLAIN_MASK: u64 = Self::BIT_RECEIVER.bits()
        | Self::BIT_OBJECT_LAYOUT.bits()
        | Self::BIT_ARRAY.bits()
        | Self::BIT_PROXY.bits()
        | Self::BIT_ODDBALL.bits()
        | Self::BIT_SUBTYPE.bits();

    const EXOTIC_MASK: u64 =
        Self::PLAIN_MASK | Self::ARGUMENTS.bits() | Self::PRIMITIVE_WRAPPER.bits();

    #[inline(always)]
    pub const fn new(bits: u64) -> Self {
        Self::from_bits_retain(bits)
    }

    #[inline(always)]
    pub const fn is_extendable(self) -> bool {
        self.contains(Self::EXTENDABLE)
    }

    #[inline(always)]
    pub const fn has_object_layout(self) -> bool {
        self.contains(Self::BIT_OBJECT_LAYOUT)
    }

    #[inline(always)]
    pub const fn is_array(self) -> bool {
        self.contains(Self::BIT_ARRAY)
    }

    #[inline(always)]
    pub const fn is_custom_callable(self) -> bool {
        self.contains(Self::BIT_CUSTOM_CALLABLE)
    }

    /// Plain `Object` map (exact `Object` struct, not an Array or subtype).
    #[inline(always)]
    pub const fn is_plain_object(self) -> bool {
        self.bits() & Self::PLAIN_MASK == Self::OBJECT.bits()
    }

    /// Plain `Object` or `Array` map (exact `Object` struct, not a subtype/Proxy/Oddball).
    #[inline(always)]
    pub const fn is_plain_object_or_array(self) -> bool {
        (self.bits() & (Self::PLAIN_MASK & !Self::BIT_ARRAY.bits())) == Self::OBJECT.bits()
    }

    /// Fast check for plain `Object` maps with no exotic MOP hooks.
    #[inline(always)]
    pub const fn is_ordinary_object(self) -> bool {
        self.bits() & Self::EXOTIC_MASK == Self::OBJECT.bits()
    }

    /// Whether values with this map participate in property lookup.
    #[inline(always)]
    pub const fn is_receiver(self) -> bool {
        self.contains(Self::BIT_RECEIVER)
    }

    #[inline(always)]
    pub const fn is_oddball(self) -> bool {
        self.contains(Self::BIT_ODDBALL)
    }

    /// Whether this map is a Proxy.
    #[inline(always)]
    pub const fn is_proxy(self) -> bool {
        self.contains(Self::BIT_PROXY)
    }

    /// The indexed-elements storage kind.
    #[inline(always)]
    pub const fn elements(self) -> ElementsKind {
        match ((self.bits() & Self::ELEMENTS_MASK) >> Self::ELEMENTS_SHIFT) as u8 {
            0 => ElementsKind::Packed,
            1 => ElementsKind::Holey,
            2 => ElementsKind::PackedDouble,
            3 => ElementsKind::HoleyDouble,
            4 => ElementsKind::Dictionary,
            _ => ElementsKind::None,
        }
    }

    #[inline(always)]
    pub const fn with_elements(self, elements: ElementsKind) -> Self {
        Self::from_bits_retain(
            (self.bits() & !Self::ELEMENTS_MASK) | ((elements as u64) << Self::ELEMENTS_SHIFT),
        )
    }

    #[inline(always)]
    pub const fn is_holey(self) -> bool {
        self.elements().is_holey()
    }

    #[inline(always)]
    pub const fn is_dictionary_elements(self) -> bool {
        self.elements() as u8 == ElementsKind::Dictionary as u8
    }

    #[inline(always)]
    pub const fn is_dense_elements(self) -> bool {
        self.elements().is_dense()
    }

    #[inline(always)]
    pub const fn is_properties_dictionary(self) -> bool {
        self.contains(Self::PROPERTIES_DICTIONARY)
    }

    #[inline(always)]
    pub const fn is_prototype(self) -> bool {
        self.contains(Self::PROTOTYPE)
    }

    /// Whether this map carries the immutable-prototype exotic bit.
    #[inline(always)]
    pub const fn is_immutable_prototype(self) -> bool {
        self.contains(Self::IMMUTABLE_PROTO)
    }

    #[inline(always)]
    pub const fn is_callable(self) -> bool {
        self.contains(Self::CALLABLE)
    }

    #[inline(always)]
    pub const fn is_constructor(self) -> bool {
        self.contains(Self::CONSTRUCTOR)
    }

    #[inline(always)]
    pub const fn is_indexable(self) -> bool {
        self.contains(Self::INDEXABLE)
    }

    #[inline(always)]
    pub const fn is_class_constructor(self) -> bool {
        self.contains(Self::CLASS_CONSTRUCTOR)
    }

    #[inline(always)]
    pub const fn is_error(self) -> bool {
        self.contains(Self::ERROR)
    }

    #[inline(always)]
    pub const fn has_internal_slots(self) -> bool {
        self.intersects(Self::INTERNAL_SLOTS)
    }

    #[inline(always)]
    pub const fn is_bound(self) -> bool {
        self.contains(Self::BOUND)
    }

    #[inline(always)]
    pub const fn is_arguments(self) -> bool {
        self.contains(Self::ARGUMENTS)
    }

    #[inline(always)]
    pub const fn is_by_ref(self) -> bool {
        self.contains(Self::BY_REF)
    }

    #[inline(always)]
    pub const fn is_frozen(self) -> bool {
        self.contains(Self::FROZEN)
    }

    #[inline(always)]
    pub const fn is_symbol(self) -> bool {
        self.contains(Self::SYMBOL)
    }
}

bitflags! {
    /// Descriptor flags: data slots store a Smi offset, accessors store an `AccessorPair`/`AccessorInfo`.
    #[derive(Debug, Copy, Clone, PartialEq, Eq)]
    pub struct SlotFlags: u64 {
        const ACCESSOR = 1 << 0;
        const WRITABLE = 1 << 1;
        const CONFIGURABLE = 1 << 2;
        const ENUMERABLE = 1 << 3;

        /// Plain data slot: no attributes set.
        const VALUE = 0;
        /// Default data slot: writable, enumerable, configurable.
        const DATA = Self::WRITABLE.bits() | Self::CONFIGURABLE.bits() | Self::ENUMERABLE.bits();
        /// Builtin method slot: writable, non-enumerable, configurable.
        const METHOD = Self::WRITABLE.bits() | Self::CONFIGURABLE.bits();
    }
}

impl SlotFlags {
    #[inline(always)]
    pub const fn new(bits: u64) -> Self {
        Self::from_bits_retain(bits)
    }

    #[inline(always)]
    pub const fn is_accessor(self) -> bool {
        self.contains(Self::ACCESSOR)
    }

    #[inline(always)]
    pub const fn is_writable(self) -> bool {
        self.contains(Self::WRITABLE)
    }

    #[inline(always)]
    pub const fn is_configurable(self) -> bool {
        self.contains(Self::CONFIGURABLE)
    }

    #[inline(always)]
    pub const fn is_enumerable(self) -> bool {
        self.contains(Self::ENUMERABLE)
    }
}

#[repr(C)]
pub struct SlotDescriptor {
    pub name: GcSlot<SlotName>,
    pub flags: GcSlot<Smi>,
    pub value: GcSlot,
}

impl SlotDescriptor {
    pub fn name<'a>(&self, heap: &'a Heap) -> Name<'a> {
        self.name.get(heap)
    }

    pub fn flags(&self) -> SlotFlags {
        SlotFlags::new(self.flags.to_smi_unchecked().value() as u64)
    }

    pub fn offset(&self) -> usize {
        self.value.try_smi().expect("slot offset") as usize
    }
}

/// Classified property key: canonical array index or name.
pub enum Key<'a> {
    Element(usize),
    Name(Name<'a>),
}

impl<'a> Value<'a> {
    #[inline(always)]
    pub fn classify_key(self, heap: &'a Heap) -> Option<Key<'a>> {
        if let Some(v) = self.to_i64() {
            if (0..u32::MAX as i64).contains(&v) {
                return usize::try_from(v).ok().map(Key::Element);
            }
            return None;
        }
        let obj = self.as_heap_object()?.with_map(heap);
        if let Some(flat) = obj.cast::<DenseString>() {
            if let Some(i) = StringRef::Flat(flat).canonical_index(heap)
                && i < u32::MAX as usize
            {
                return Some(Key::Element(i));
            }
            return Some(Key::Name(flat.into()));
        }
        classify_non_dense_key(heap, obj)
    }
}

#[cold]
#[inline(never)]
fn classify_non_dense_key<'a>(heap: &'a Heap, obj: WithMap<'a>) -> Option<Key<'a>> {
    if obj.map().kind().is_symbol() {
        return Some(Key::Name(obj.object().erase().as_name()));
    }
    if let Some(atom) = obj.cast::<Atom>() {
        return Some(Key::Name(atom.into()));
    }
    let s = if let Some(u) = obj.cast::<Utf8String>() {
        StringRef::Utf8(u)
    } else if let Some(e) = obj.cast::<ExternalString>() {
        StringRef::External(e)
    } else {
        return None;
    };
    if let Some(i) = s.canonical_index(heap)
        && i < u32::MAX as usize
    {
        return Some(Key::Element(i));
    }
    None
}

#[gc_object]
pub struct AccessorPair {
    pub header: Header,
    pub get: GcSlot,
    pub set: GcSlot,
}

pub struct AccessorPairInit<M: RefTypes> {
    pub get: M::Ref<Dynamic>,
    pub set: M::Ref<Dynamic>,
}

impl<M: RefTypes> GcInit<M> for AccessorPairInit<M> {
    type Target = AccessorPair;

    fn init<'h, const YOUNG: bool>(self, dst: &mut Alloc<'_, AccessorPair>, heap: &'h Heap)
    where
        M: RefMode<'h>,
    {
        dst.header
            .map
            .init_value(heap.known().accessor_pair_map.get(heap));
        dst.get
            .write_init::<YOUNG>(heap, &*dst, M::get(self.get, heap));
        dst.set
            .write_init::<YOUNG>(heap, &*dst, M::get(self.set, heap));
    }
}

/// A native accessor declaration backed by runtime-registry indices.
#[gc_object]
pub struct AccessorInfo {
    pub header: Header,
    pub getter: GcSlot<Smi>,
    pub setter: GcSlot<Smi>,
    pub data: GcSlot<Option<Dynamic>>,
}

pub struct AccessorInfoInit<M: RefTypes> {
    pub getter: Option<NativeIndex>,
    pub setter: Option<NativeIndex>,
    pub data: Option<M::Ref<Dynamic>>,
}

impl AccessorInfo {
    const ABSENT: i64 = -1;

    fn encode(index: Option<NativeIndex>) -> Smi {
        Smi::new(index.map_or(Self::ABSENT, |i| i.0 as i64))
    }

    fn decode(index: Smi) -> Option<NativeIndex> {
        let value = index.value();
        (value >= 0).then_some(NativeIndex(value as usize))
    }

    pub fn getter(&self) -> Option<NativeIndex> {
        Self::decode(self.getter.to_smi())
    }

    pub fn setter(&self) -> Option<NativeIndex> {
        Self::decode(self.setter.to_smi())
    }

    pub fn data<'a>(&self, heap: &'a Heap) -> Option<Value<'a>> {
        self.data.get(heap)
    }

    pub fn set_natives(
        &self,
        _heap: &Heap,
        getter: Option<NativeIndex>,
        setter: Option<NativeIndex>,
    ) {
        self.getter.set_smi(Self::encode(getter));
        self.setter.set_smi(Self::encode(setter));
    }
}

impl<M: RefTypes> GcInit<M> for AccessorInfoInit<M> {
    type Target = AccessorInfo;

    fn init<'h, const YOUNG: bool>(self, dst: &mut Alloc<'_, AccessorInfo>, heap: &'h Heap)
    where
        M: RefMode<'h>,
    {
        dst.header
            .map
            .init_value(heap.known().accessor_info_map.get(heap));
        dst.getter.set_smi(AccessorInfo::encode(self.getter));
        dst.setter.set_smi(AccessorInfo::encode(self.setter));
        dst.data
            .write_init::<YOUNG>(heap, &*dst, self.data.map(|d| M::get(d, heap)));
    }
}
