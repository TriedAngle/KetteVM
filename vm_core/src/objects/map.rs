use crate::{
    Atom, AtomicGcSlot, Cell, DenseString, Dynamic, EdgeVisitable, ExternalString, FixedArray,
    GcAlloc, GcObject, GcSlot, Handle, Header, Heap, HeapObject, HeapRef, MaybeWeak, MaybeWeakVal,
    Name, NativeIndex, Object, ObjectVtable, PrototypeInfo, SlotName, Smi, StringRef, Symbol,
    TransitionArray, Utf8String, Value, Visitor, WeakFixedArray, Word,
};
use core::alloc::Layout;
use core::sync::atomic::Ordering;

#[repr(C)]
pub struct Map {
    pub header: Header,
    /// Object capability flags and atomic dynamic flags.
    pub flags: AtomicGcSlot<Smi>,
    pub vtable: &'static ObjectVtable,
    descriptor_count: u16,
    value_slot_count: u16,
    internal_slot_count: u16,
    /// The prototype(s) for property lookup:
    /// - an object: single parent (JS `[[Prototype]]`)
    /// - a `FixedArray` of objects: multiple parents in priority order
    /// - the hole: no parents (null-proto root)
    pub prototype: AtomicGcSlot<Dynamic>,
    pub prototype_validity_cell: AtomicGcSlot<MaybeWeak<Cell>>,
    /// Shared transition-tree edges: `[name, target]` pairs (RCU-published).
    pub transitions: AtomicGcSlot<Option<WeakFixedArray>>,
    pub pred: AtomicGcSlot<Option<Map>>,
    pub prototype_info: AtomicGcSlot<Option<PrototypeInfo>>,
    pub descriptors: [SlotDescriptor; 0],
}

// Safety: all mutable fields on `Map` are atomic slots; `value_slot_count`,
// `descriptor_count`, `pred`, and `descriptors` are immutable after init.
unsafe impl Send for Map {}
unsafe impl Sync for Map {}

impl Map {
    pub const NO_VALIDITY_CELL_SENTINEL: Smi = Smi::new(0);

    /// Extra slots reserved beyond the parser's property estimate.
    pub const SLACK_MARGIN: usize = 8;

    pub fn layout_for(descriptor_count: usize) -> Layout {
        let descriptors_layout =
            Layout::array::<SlotDescriptor>(descriptor_count).expect("descriptors layout");
        Layout::new::<Self>()
            .extend(descriptors_layout)
            .expect("map layout")
            .0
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
        self.value_slot_count as usize
    }

    #[inline(always)]
    pub fn descriptor_count(&self) -> usize {
        self.descriptor_count as usize
    }

    #[inline(always)]
    pub fn internal_slot_count(&self) -> usize {
        self.internal_slot_count as usize
    }

    #[inline(always)]
    pub fn kind(&self) -> MapKind {
        MapKind::new(self.flags.load_smi_relaxed().value() as u64)
    }

    #[inline(always)]
    pub fn is_prototype(&self) -> bool {
        MapKind::new(self.flags.load_smi_acquire().value() as u64).is_prototype()
    }

    pub fn mark_prototype(&self, heap: &Heap) {
        self.mark_flags(MapKind::PROTOTYPE, heap);
    }

    /// Monotonic union of `flags` into this map.
    pub fn mark_flags(&self, flags: MapKind, _heap: &Heap) {
        if flags == MapKind::NONE {
            return;
        }
        let mut current = self.flags.load_smi_relaxed();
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
        let Some(pairs) = self.prototype.get(heap).get_as::<FixedArray>(heap) else {
            return;
        };
        self.mark_flags(list_parent_flags(heap, pairs), heap);
    }

    pub fn try_get_prototype_info<'a>(&self, heap: &'a Heap) -> Option<HeapRef<'a, PrototypeInfo>> {
        self.prototype_info.get(heap)
    }

    pub fn published_validity_cell<'a>(&self, heap: &'a Heap) -> Option<HeapRef<'a, Cell>> {
        self.prototype_validity_cell.get(heap).as_strong()
    }

    pub fn is_prototype_validity_cell_valid(&self, heap: &Heap) -> bool {
        match self.published_validity_cell(heap) {
            Some(cell) => cell.is_valid(heap),
            None => true,
        }
    }

    pub fn set_validity_cell(&self, heap: &Heap, cell: HeapRef<'_, Cell>) {
        self.prototype_validity_cell
            .set(heap, self, cell.as_maybe_weak());
    }

    pub fn set_validity_cell_sentinel(&self, heap: &Heap) {
        let sentinel = unsafe {
            MaybeWeakVal::<Cell>::from_raw_unchecked(Map::NO_VALIDITY_CELL_SENTINEL.encode())
        };
        self.prototype_validity_cell
            .store(heap, self, sentinel, Ordering::Relaxed);
    }

    fn data_ptr(&self) -> *mut SlotDescriptor {
        self.descriptors.as_ptr() as *mut SlotDescriptor
    }

    #[inline(always)]
    pub fn descriptors(&self) -> &[SlotDescriptor] {
        unsafe { core::slice::from_raw_parts(self.data_ptr(), self.descriptor_count()) }
    }

    #[inline(always)]
    pub fn descriptor(&self, i: usize) -> &SlotDescriptor {
        debug_assert!(i < self.descriptor_count());
        unsafe { &*self.data_ptr().add(i) }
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
        self.transitions.get(heap).map(TransitionArray::new)
    }

    pub fn transition_array_from_word<'a>(
        &self,
        heap: &'a Heap,
        word: Word,
    ) -> Option<TransitionArray<'a>> {
        self.transitions
            .decode(heap, word)
            .map(TransitionArray::new)
    }
}

/// Inherited map flags from a parent-pair list.
fn list_parent_flags(heap: &Heap, pairs: HeapRef<'_, FixedArray>) -> MapKind {
    let mut flags = MapKind::NONE;
    let mut i = 1;
    while i < pairs.len() {
        let value = pairs.at(heap, i);
        if value.is_strong_ptr() {
            if let Some(nested) = value.get_as::<FixedArray>(heap) {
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

pub struct MapInit<'a> {
    pub vtable: &'static ObjectVtable,
    pub kind: MapKind,
    /// Hidden VM slots reserved at `Object::slots[0..internal_slots]` before
    /// descriptor-backed data properties.
    pub internal_slots: usize,
    pub descriptors: &'a [(Handle<'a, SlotName>, SlotFlags, Handle<'a, Dynamic>)],
    /// the hole = no prototype (null-proto for JS maps).
    pub prototype: Handle<'a, Dynamic>,
}

impl<'a> MapInit<'a> {
    pub fn object(
        kind: MapKind,
        descriptors: &'a [(Handle<'a, SlotName>, SlotFlags, Handle<'a, Dynamic>)],
        prototype: Handle<'a, Dynamic>,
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
        descriptors: &'a [(Handle<'a, SlotName>, SlotFlags, Handle<'a, Dynamic>)],
        prototype: Handle<'a, Dynamic>,
    ) -> Self {
        Self {
            vtable: T::VTABLE,
            kind,
            internal_slots: 0,
            descriptors,
            prototype,
        }
    }

    pub fn with_internal_slots(mut self, internal_slots: usize) -> Self {
        self.internal_slots = internal_slots;
        self
    }
}

static MAP_VTABLE: ObjectVtable = ObjectVtable::new::<Map>("Map", None);

unsafe impl GcObject for Map {
    #[inline(always)]
    fn matches_map(map: &Map) -> bool {
        core::ptr::eq(map.vtable, &MAP_VTABLE)
    }

    fn header(&self) -> &Header {
        &self.header
    }
}

impl GcAlloc for Map {
    type Init<'a> = MapInit<'a>;
    const VTABLE: &'static ObjectVtable = &MAP_VTABLE;

    fn layout_for(config: &Self::Init<'_>) -> Layout {
        Self::layout_for(config.descriptors.len())
    }

    fn init(&mut self, heap: &Heap, config: &Self::Init<'_>) {
        // Use raw word so bootstrap can allocate `map_map` before wiring it to itself.
        self.header.map.init_raw(heap.known().map_map.raw());
        self.vtable = config.vtable;
        let data_slots = config
            .descriptors
            .iter()
            .filter(|(_, flags, _)| !flags.is_accessor())
            .count();
        self.descriptor_count =
            u16::try_from(config.descriptors.len()).expect("descriptor_count fits u16");
        self.internal_slot_count =
            u16::try_from(config.internal_slots).expect("internal_slot_count fits u16");
        self.value_slot_count =
            u16::try_from(config.internal_slots + data_slots).expect("value_slot_count fits u16");
        let prototype = config.prototype.get(heap);
        debug_assert_eq!(
            prototype.get_as::<FixedArray>(heap).is_some(),
            config.kind.contains(MapKind::MULTI_PARENT),
            "MULTI_PARENT must match the prototype storage"
        );
        self.flags.store_smi(Smi::new(config.kind.bits() as i64));
        self.prototype.set(heap, &*self, prototype);
        self.pred.clear(heap);
        self.transitions.clear(heap);
        if config.kind.is_receiver() {
            self.prototype_validity_cell.set_relaxed(
                heap,
                &*self,
                heap.known()
                    .invalid_prototype_validity_cell
                    .get(heap)
                    .as_maybe_weak(),
            );
        } else {
            let sentinel = unsafe {
                MaybeWeakVal::<Cell>::from_raw_unchecked(Map::NO_VALIDITY_CELL_SENTINEL.encode())
            };
            self.prototype_validity_cell
                .set_relaxed(heap, &*self, sentinel);
        }
        self.prototype_info.clear(heap);
        for (i, (name, flags, value)) in config.descriptors.iter().enumerate() {
            let d = self.descriptor(i);
            d.name.set(heap, &*self, name.get(heap));
            d.flags.set_smi(Smi::new(flags.bits() as i64));
            d.value.set(heap, &*self, value.get(heap));
        }
    }

    fn layout(&self) -> Layout {
        Self::layout_for(self.descriptor_count())
    }
}

impl EdgeVisitable for Map {
    fn visit_edges(&self, visitor: &mut dyn Visitor) {
        visitor.visit_atomic(self.header.map.as_raw());
        visitor.visit_atomic(self.prototype.as_raw());
        visitor.visit_atomic(self.pred.as_raw());
        visitor.visit_map_transitions(self.transitions.as_raw());
        visitor.visit_atomic(self.prototype_info.as_raw());
        visitor.visit_atomic(self.prototype_validity_cell.as_raw());
        for d in self.descriptors() {
            visitor.visit(d.name.as_raw());
            visitor.visit(d.value.as_raw());
        }
    }
}

/// The storage kind of an object's indexed elements: what the `elements`
/// slot points at and how element accesses dispatch. Meaningful on every
/// receiver map; ordinary objects leave it at `Packed` until they gain
/// elements.
#[derive(Debug, Copy, Clone, PartialEq, Eq, PartialOrd, Ord)]
#[repr(u8)]
pub enum ElementsKind {
    /// Dense `FixedArray` backing, no holes
    Packed = 0,
    /// `FixedArray` backing with `the_hole` gaps.
    Holey = 1,
    /// TODO: unboxed double backing.
    PackedDouble = 2,
    /// TODO: unboxed double backing with hole gaps.
    HoleyDouble = 3,
    /// Dictionary backing (`NumberDictionary`) for sparse arrays.
    Dictionary = 4,
    /// No indexed properties at all; `elements` is never read.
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

/// Per-map metadata, one word laid out in byte lanes:
///
/// - byte 0 (bits 0..7): the `ObjectKind` instance type
/// - byte 1 (bits 8..15): capability flags (see below)
/// - byte 2 (bits 16..23): the `ElementsKind` storage kind
/// - bit 24: named-properties mode
///
/// Constructor implies callable. Every callable object's slot 0 is its
/// `CallableInfoObject`; native functions carry their registry index in
/// that info's `function_data`.
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
#[repr(transparent)]
pub struct MapKind(u64);

impl MapKind {
    pub const NONE: MapKind = MapKind(0);

    // Core layout and receiver capability bits (0..7).
    const BIT_RECEIVER: u64 = 1 << 0;
    const BIT_OBJECT_LAYOUT: u64 = 1 << 1;
    const BIT_ARRAY: u64 = 1 << 2;
    const BIT_PROXY: u64 = 1 << 3;
    const BIT_ODDBALL: u64 = 1 << 4;
    const BIT_CUSTOM_CALLABLE: u64 = 1 << 5;
    const BIT_SUBTYPE: u64 = 1 << 6;

    /// Receiver with non-`Object` Rust layout (e.g. `AtomicI64Object`, `AtomicRefObject`).
    pub const RECEIVER: MapKind = MapKind(Self::BIT_RECEIVER);
    /// Ordinary JS/Kette `Object` receiver.
    pub const OBJECT: MapKind = MapKind(Self::BIT_RECEIVER | Self::BIT_OBJECT_LAYOUT);
    /// ECMAScript Array exotic object (`Object` layout + array length semantics).
    pub const ARRAY: MapKind =
        MapKind(Self::BIT_RECEIVER | Self::BIT_OBJECT_LAYOUT | Self::BIT_ARRAY);
    /// ECMAScript Proxy exotic object (`ProxyObject` layout).
    pub const PROXY: MapKind = MapKind(Self::BIT_RECEIVER | Self::BIT_PROXY);
    /// Sentinel / oddball heap value (`undefined`, `null`, booleans, the hole; `Object` layout, not a receiver).
    pub const ODDBALL: MapKind = MapKind(Self::BIT_OBJECT_LAYOUT | Self::BIT_ODDBALL);
    /// Subtype with `Object` prefix layout plus extra trailing Rust fields (e.g. `CValue`, `ThreadObject`).
    pub const OBJECT_SUBTYPE: MapKind =
        MapKind(Self::BIT_RECEIVER | Self::BIT_OBJECT_LAYOUT | Self::BIT_SUBTYPE);
    /// Callable that dispatches via `ObjectVtable::call_target` / `callable_info`.
    pub const CUSTOM_CALLABLE: MapKind = MapKind(Self::BIT_CUSTOM_CALLABLE);

    pub const EXTENDABLE: MapKind = MapKind(1 << 8);
    pub const CALLABLE: MapKind = MapKind(1 << 9);
    pub const CONSTRUCTOR: MapKind = MapKind(1 << 10);
    pub const PRIMITIVE_WRAPPER: MapKind = MapKind(1 << 12);
    pub const CLASS_CONSTRUCTOR: MapKind = MapKind(1 << 13);
    /// Date instances carry a [[DateValue]] in their first value slot.
    pub const DATE: MapKind = MapKind(1 << 26);
    /// Error instances carry [[ErrorData]] (the `"Error"` builtin tag).
    pub const ERROR: MapKind = MapKind(1 << 27);
    pub const BOUND: MapKind = MapKind(1 << 28);
    /// Arguments exotic object: slots[0] is `[[ParameterMap]]`.
    pub const ARGUMENTS: MapKind = MapKind(1 << 29);

    /// Flags indicating hidden VM internal slots stored in `Object::slots[0..k]`.
    pub const INTERNAL_SLOTS: MapKind = MapKind(
        Self::CALLABLE.0
            | Self::CLASS_CONSTRUCTOR.0
            | Self::BOUND.0
            | Self::ARGUMENTS.0
            | Self::PRIMITIVE_WRAPPER.0
            | Self::DATE.0
            | Self::ERROR.0,
    );

    pub const UTF8: MapKind = MapKind(1 << 11);
    pub const LATIN1: MapKind = MapKind(1 << 14);
    pub const PROTOTYPE: MapKind = MapKind(1 << 15);

    pub const ELEMENTS_SHIFT: u32 = 16;
    pub const ELEMENTS_MASK: u64 = 0xff << Self::ELEMENTS_SHIFT;
    pub const PROPERTIES_DICTIONARY: MapKind = MapKind(1 << 24);
    pub const IMMUTABLE_PROTO: MapKind = MapKind(1 << 25);
    /// The prototype slot is a Self-style parent-pair list.
    pub const MULTI_PARENT: MapKind = MapKind(1 << 30);
    /// Some parent in the list is callable (monotonic).
    pub const CALLABLE_PARENT: MapKind = MapKind(1 << 31);
    /// normal keyed access [] is overriden
    pub const INDEXABLE: MapKind = MapKind(1 << 32);

    pub const fn new(bits: u64) -> Self {
        Self(bits)
    }

    pub const fn bits(self) -> u64 {
        self.0
    }

    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    pub const fn without(self, other: Self) -> Self {
        Self(self.0 & !other.0)
    }

    pub const fn contains(self, flags: Self) -> bool {
        self.0 & flags.0 == flags.0
    }

    #[inline(always)]
    pub const fn is_extendable(self) -> bool {
        self.0 & Self::EXTENDABLE.0 != 0
    }

    #[inline(always)]
    pub const fn has_object_layout(self) -> bool {
        self.0 & Self::BIT_OBJECT_LAYOUT != 0
    }

    #[inline(always)]
    pub const fn is_array(self) -> bool {
        self.0 & Self::BIT_ARRAY != 0
    }

    #[inline(always)]
    pub const fn is_subtype(self) -> bool {
        self.0 & Self::BIT_SUBTYPE != 0
    }

    #[inline(always)]
    pub const fn is_custom_callable(self) -> bool {
        self.0 & Self::BIT_CUSTOM_CALLABLE != 0
    }

    const PLAIN_MASK: u64 = Self::BIT_RECEIVER
        | Self::BIT_OBJECT_LAYOUT
        | Self::BIT_ARRAY
        | Self::BIT_PROXY
        | Self::BIT_ODDBALL
        | Self::BIT_SUBTYPE;

    const EXOTIC_MASK: u64 = Self::PLAIN_MASK | Self::ARGUMENTS.0 | Self::PRIMITIVE_WRAPPER.0;

    /// Plain `Object` map (exact `Object` struct, not an Array or subtype).
    #[inline(always)]
    pub const fn is_plain_object(self) -> bool {
        self.0 & Self::PLAIN_MASK == Self::OBJECT.0
    }

    /// Plain `Object` or `Array` map (exact `Object` struct, not a subtype/Proxy/Oddball).
    #[inline(always)]
    pub const fn is_plain_object_or_array(self) -> bool {
        (self.0 & (Self::PLAIN_MASK & !Self::BIT_ARRAY)) == Self::OBJECT.0
    }

    /// Fast check for plain `Object` maps with no exotic MOP hooks.
    #[inline(always)]
    pub const fn is_ordinary_object(self) -> bool {
        self.0 & Self::EXOTIC_MASK == Self::OBJECT.0
    }

    /// Whether values with this map participate in property lookup.
    #[inline(always)]
    pub const fn is_receiver(self) -> bool {
        self.0 & Self::BIT_RECEIVER != 0
    }

    #[inline(always)]
    pub const fn is_oddball(self) -> bool {
        self.0 & Self::BIT_ODDBALL != 0
    }

    /// Whether this map is a Proxy.
    #[inline(always)]
    pub const fn is_proxy(self) -> bool {
        self.0 & Self::BIT_PROXY != 0
    }

    /// The indexed-elements storage kind.
    #[inline(always)]
    pub const fn elements(self) -> ElementsKind {
        match ((self.0 & Self::ELEMENTS_MASK) >> Self::ELEMENTS_SHIFT) as u8 {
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
        Self((self.0 & !Self::ELEMENTS_MASK) | ((elements as u64) << Self::ELEMENTS_SHIFT))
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
        self.0 & Self::PROPERTIES_DICTIONARY.0 != 0
    }

    #[inline(always)]
    pub const fn is_prototype(self) -> bool {
        self.0 & Self::PROTOTYPE.0 != 0
    }

    /// Whether this map carries the immutable-prototype exotic bit.
    #[inline(always)]
    pub const fn is_immutable_prototype(self) -> bool {
        self.0 & Self::IMMUTABLE_PROTO.0 != 0
    }

    #[inline(always)]
    pub const fn is_callable(self) -> bool {
        self.0 & Self::CALLABLE.0 != 0
    }

    #[inline(always)]
    pub const fn is_constructor(self) -> bool {
        self.0 & Self::CONSTRUCTOR.0 != 0
    }

    #[inline(always)]
    pub const fn is_indexable(self) -> bool {
        self.0 & Self::INDEXABLE.0 != 0
    }

    #[inline(always)]
    pub const fn is_class_constructor(self) -> bool {
        self.0 & Self::CLASS_CONSTRUCTOR.0 != 0
    }

    #[inline(always)]
    pub const fn is_error(self) -> bool {
        self.0 & Self::ERROR.0 != 0
    }

    #[inline(always)]
    pub const fn has_internal_slots(self) -> bool {
        self.0 & Self::INTERNAL_SLOTS.0 != 0
    }

    #[inline(always)]
    pub const fn is_bound(self) -> bool {
        self.0 & Self::BOUND.0 != 0
    }

    #[inline(always)]
    pub const fn is_arguments(self) -> bool {
        self.0 & Self::ARGUMENTS.0 != 0
    }
}

/// Descriptor flags. Data values live in the object's slots (the descriptor
/// holds a Smi offset); accessors embed an `AccessorPair` or an `AccessorInfo`
/// in the descriptor. Writability is the WRITABLE attribute bit — there is no
/// separate const kind.
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub struct SlotFlags(u64);

impl SlotFlags {
    pub const ACCESSOR: SlotFlags = SlotFlags(1 << 0);
    pub const WRITABLE: SlotFlags = SlotFlags(1 << 1);
    pub const CONFIGURABLE: SlotFlags = SlotFlags(1 << 2);
    pub const ENUMERABLE: SlotFlags = SlotFlags(1 << 3);

    /// Plain data slot: no attributes set.
    pub const VALUE: SlotFlags = SlotFlags(0);
    /// Default data slot: writable, enumerable, configurable.
    pub const DATA: SlotFlags =
        SlotFlags(Self::WRITABLE.0 | Self::CONFIGURABLE.0 | Self::ENUMERABLE.0);
    /// Builtin method slot: writable, non-enumerable, configurable.
    pub const METHOD: SlotFlags = SlotFlags(Self::WRITABLE.0 | Self::CONFIGURABLE.0);

    pub const fn new(bits: u64) -> Self {
        Self(bits)
    }

    pub const fn bits(self) -> u64 {
        self.0
    }

    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    pub const fn is_accessor(self) -> bool {
        self.0 & Self::ACCESSOR.0 != 0
    }

    pub const fn is_writable(self) -> bool {
        self.0 & Self::WRITABLE.0 != 0
    }

    pub const fn is_configurable(self) -> bool {
        self.0 & Self::CONFIGURABLE.0 != 0
    }

    pub const fn is_enumerable(self) -> bool {
        self.0 & Self::ENUMERABLE.0 != 0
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
        let obj = self.as_heap_object()?;
        let vtable = obj.map(heap).vtable();
        if core::ptr::eq(vtable, DenseString::VTABLE) {
            let flat = unsafe { obj.cast_unchecked::<DenseString>() };
            if let Some(i) = StringRef::Flat(flat).canonical_index(heap)
                && i < u32::MAX as usize
            {
                return Some(Key::Element(i));
            }
            return Some(Key::Name(flat.into()));
        }
        classify_non_dense_key(heap, obj, vtable)
    }
}

#[cold]
#[inline(never)]
fn classify_non_dense_key<'a>(
    heap: &'a Heap,
    obj: HeapRef<'a, HeapObject>,
    vtable: &'static ObjectVtable,
) -> Option<Key<'a>> {
    if core::ptr::eq(vtable, Symbol::VTABLE) {
        let s = unsafe { obj.cast_unchecked::<Symbol>() };
        return Some(Key::Name(s.into()));
    }
    if core::ptr::eq(vtable, Atom::VTABLE) {
        let atom = unsafe { obj.cast_unchecked::<Atom>() };
        return Some(Key::Name(atom.into()));
    }
    let s = if core::ptr::eq(vtable, Utf8String::VTABLE) {
        StringRef::Utf8(unsafe { obj.cast_unchecked::<Utf8String>() })
    } else if core::ptr::eq(vtable, ExternalString::VTABLE) {
        StringRef::External(unsafe { obj.cast_unchecked::<ExternalString>() })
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

#[repr(C)]
pub struct AccessorPair {
    pub header: Header,
    pub get: GcSlot,
    pub set: GcSlot,
}

static ACCESSOR_PAIR_VTABLE: ObjectVtable =
    ObjectVtable::new::<AccessorPair>("AccessorPair", Some(Layout::new::<AccessorPair>()));

unsafe impl GcObject for AccessorPair {
    #[inline(always)]
    fn matches_map(map: &Map) -> bool {
        core::ptr::eq(map.vtable, &ACCESSOR_PAIR_VTABLE)
    }

    fn header(&self) -> &Header {
        &self.header
    }
}

impl GcAlloc for AccessorPair {
    type Init<'a> = (Handle<'a, Dynamic>, Handle<'a, Dynamic>);
    const VTABLE: &'static ObjectVtable = &ACCESSOR_PAIR_VTABLE;

    fn layout_for(_config: &Self::Init<'_>) -> Layout {
        Layout::new::<Self>()
    }

    fn init(&mut self, heap: &Heap, config: &Self::Init<'_>) {
        self.header
            .map
            .init_value(heap.known().accessor_pair_map.get(heap));
        self.get.set(heap, &*self, config.0.get(heap));
        self.set.set(heap, &*self, config.1.get(heap));
    }

    fn layout(&self) -> Layout {
        Layout::new::<Self>()
    }
}

impl EdgeVisitable for AccessorPair {
    fn visit_edges(&self, visitor: &mut dyn Visitor) {
        visitor.visit_atomic(self.header.map.as_raw());
        visitor.visit(self.get.as_raw());
        visitor.visit(self.set.as_raw());
    }
}

/// A native accessor declaration backed by runtime-registry indices.
#[repr(C)]
pub struct AccessorInfo {
    pub header: Header,
    pub getter: GcSlot<Smi>,
    pub setter: GcSlot<Smi>,
    pub data: GcSlot<Option<Dynamic>>,
}

pub struct AccessorInfoInit<'a> {
    pub getter: Option<NativeIndex>,
    pub setter: Option<NativeIndex>,
    pub data: Option<Handle<'a, Dynamic>>,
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

static ACCESSOR_INFO_VTABLE: ObjectVtable =
    ObjectVtable::new::<AccessorInfo>("AccessorInfo", Some(Layout::new::<AccessorInfo>()));

unsafe impl GcObject for AccessorInfo {
    #[inline(always)]
    fn matches_map(map: &Map) -> bool {
        core::ptr::eq(map.vtable, &ACCESSOR_INFO_VTABLE)
    }

    fn header(&self) -> &Header {
        &self.header
    }
}

impl GcAlloc for AccessorInfo {
    type Init<'a> = AccessorInfoInit<'a>;
    const VTABLE: &'static ObjectVtable = &ACCESSOR_INFO_VTABLE;

    fn layout_for(_config: &Self::Init<'_>) -> Layout {
        Layout::new::<Self>()
    }

    fn init(&mut self, heap: &Heap, config: &Self::Init<'_>) {
        self.header
            .map
            .init_value(heap.known().accessor_info_map.get(heap));
        self.getter.set_smi(Self::encode(config.getter));
        self.setter.set_smi(Self::encode(config.setter));
        self.data
            .set(heap, &*self, config.data.map(|d| d.get(heap)));
    }

    fn layout(&self) -> Layout {
        Layout::new::<Self>()
    }
}

impl EdgeVisitable for AccessorInfo {
    fn visit_edges(&self, visitor: &mut dyn Visitor) {
        visitor.visit_atomic(self.header.map.as_raw());
        visitor.visit(self.data.as_raw());
    }
}
