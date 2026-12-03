use crate::{
    Atom, AtomicGcSlot, AtomicMaybeWeakGcSlot, AtomicOptionGcSlot, Cell, Compare, DenseString,
    EdgeVisitable, FixedArray, GcSlot, Handle, Header, Heap, HeapObject, MaybeWeak, NativeIndex,
    ObjectKind, OptionGcSlot, PrototypeInfo, Smi, StringRef, Symbol, Tagged, Value, Visitor,
    WeakFixedArray,
};
use core::alloc::Layout;

#[repr(C)]
pub struct Map {
    pub header: Header,
    pub value_slot_count: GcSlot<Smi>,
    pub descriptor_count: GcSlot<Smi>,
    /// Object kind tag, capability flags, and atomic dynamic flags.
    pub flags: AtomicGcSlot<Smi>,
    /// The prototype(s) for property lookup:
    /// - an object: single parent (JS `[[Prototype]]`)
    /// - a `FixedArray` of objects: multiple parents in priority order (Self-style `parent*`)
    /// - the hole: no parents (null-proto root)
    pub prototype: GcSlot,
    pub pred: OptionGcSlot<Map>,
    /// Shared transition-tree edges: `[name, target]` pairs. Published
    /// RCU-style (see [`AtomicOptionGcSlot`]): arrays are immutable after
    /// publication, inserts race-publish a grown copy with a CAS.
    pub transitions: AtomicOptionGcSlot<WeakFixedArray>,
    pub prototype_info: AtomicOptionGcSlot<PrototypeInfo>,
    pub prototype_validity_cell: AtomicMaybeWeakGcSlot<Cell>,
    pub descriptors: [SlotDescriptor; 0],
}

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
    pub fn value_slot_count(&self) -> usize {
        self.value_slot_count.to_smi_unchecked().value() as usize
    }

    #[inline(always)]
    pub fn descriptor_count(&self) -> usize {
        self.descriptor_count.to_smi_unchecked().value() as usize
    }

    pub fn pred<'a>(&self, heap: &'a Heap) -> Option<Tagged<'a, Map>> {
        self.pred.get(heap)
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

    /// Mark this map as using `[]`/`[]=` for indexed access.
    pub fn mark_indexable(&self, heap: &Heap) {
        self.mark_flags(MapKind::INDEXABLE, heap);
    }

    pub fn has_callable_parent(&self) -> bool {
        MapKind::new(self.flags.load_smi_acquire().value() as u64)
            .contains(MapKind::CALLABLE_PARENT)
    }

    /// Mark this map as having a callable ancestor. Monotonic: never cleared.
    pub fn mark_callable_parent(&self, heap: &Heap) {
        self.mark_flags(MapKind::CALLABLE_PARENT, heap);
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

    pub fn try_get_prototype_info<'a>(&self, heap: &'a Heap) -> Option<Tagged<'a, PrototypeInfo>> {
        self.prototype_info.load(heap)
    }

    pub fn published_validity_cell<'a>(&self, heap: &'a Heap) -> Option<Tagged<'a, Cell>> {
        self.prototype_validity_cell.get_acquire(heap).as_strong()
    }

    pub fn is_prototype_validity_cell_valid(&self, heap: &Heap) -> bool {
        match self.published_validity_cell(heap) {
            Some(cell) => cell.is_valid(heap),
            None => true,
        }
    }

    pub fn set_validity_cell(&self, heap: &Heap, cell: Tagged<'_, Cell>) {
        let host = self.tagged(heap);
        self.prototype_validity_cell.set_release(heap, host, cell);
    }

    pub fn set_validity_cell_sentinel(&self, heap: &Heap) {
        let host = self.tagged(heap);
        // Safety: sentinel word; writes are never weak pointers.
        let sentinel = unsafe {
            Tagged::<MaybeWeak<Cell>>::from_maybe_weak_unchecked(
                Map::NO_VALIDITY_CELL_SENTINEL.encode(),
            )
        };
        self.prototype_validity_cell.set(heap, host, sentinel);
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
            .find(|d| d.name(heap).ptr_eq(name))
            .is_some_and(|d| d.flags().is_writable())
    }

    pub fn find_transition<'a>(
        &self,
        heap: &'a Heap,
        name: Tagged<'a, SlotName>,
        flags: SlotFlags,
        pair: Option<(Tagged<'a, Value>, Tagged<'a, Value>)>,
    ) -> Option<Tagged<'a, Map>> {
        let array = self.transitions.load(heap)?;
        let pairs = array.as_slice();
        debug_assert!(
            pairs.len() % 2 == 0,
            "transition pairs are flat [name, map]"
        );
        for entry in pairs.as_chunks::<2>().0 {
            if !entry[0].get(heap).ptr_eq(name.erase()) {
                continue;
            }
            let Some(target) = entry[1].get_strong(heap) else {
                continue;
            };
            let Some(target) = target.get_as::<Map>(heap) else {
                continue;
            };

            let Some(row) = target
                .descriptors()
                .iter()
                .find(|d| d.name(heap).ptr_eq(name) && d.flags() == flags)
            else {
                continue;
            };

            if let Some((get, set)) = pair {
                let matches = row
                    .value
                    .get(heap)
                    .get_as::<AccessorPair>(heap)
                    .is_some_and(|p| {
                        Compare::same_value(heap, get, p.get.get(heap))
                            && Compare::same_value(heap, set, p.set.get(heap))
                    });
                if !matches {
                    continue;
                }
            }
            return Some(target);
        }
        None
    }

    pub fn find_remove_transition<'a>(
        &self,
        heap: &'a Heap,
        name: Tagged<'a, SlotName>,
    ) -> Option<Tagged<'a, Map>> {
        let array = self.transitions.load(heap)?;
        let pairs = array.as_slice();
        debug_assert!(
            pairs.len() % 2 == 0,
            "transition pairs are flat [name, map]"
        );
        for entry in pairs.as_chunks::<2>().0 {
            if !entry[0].get(heap).ptr_eq(name.erase()) {
                continue;
            }
            let Some(target) = entry[1].get_strong(heap) else {
                continue;
            };
            let Some(target) = target.get_as::<Map>(heap) else {
                continue;
            };
            if target.descriptor_count() + 1 == self.descriptor_count()
                && !target
                    .descriptors()
                    .iter()
                    .any(|d| d.name(heap).ptr_eq(name))
            {
                return Some(target);
            }
        }
        None
    }

    fn find_special_transition<'a>(
        &self,
        heap: &'a Heap,
        sentinel: Tagged<'a, Symbol>,
        matches: impl Fn(Tagged<'a, Map>) -> bool,
    ) -> Option<Tagged<'a, Map>> {
        let array = self.transitions.load(heap)?;
        let pairs = array.as_slice();
        for entry in pairs.as_chunks::<2>().0 {
            if !entry[0].get(heap).ptr_eq(sentinel.erase()) {
                continue;
            }
            let Some(target) = entry[1].get_strong(heap) else {
                continue;
            };
            let Some(target) = target.get_as::<Map>(heap) else {
                continue;
            };
            if matches(target) {
                return Some(target);
            }
        }
        None
    }

    pub fn find_prototype_transition<'a>(
        &self,
        heap: &'a Heap,
        proto: Tagged<'a, Value>,
    ) -> Option<Tagged<'a, Map>> {
        let sentinel = heap.known().prototype_transition_symbol.get(heap);
        self.find_special_transition(heap, sentinel, |target| {
            target.prototype.get(heap).ptr_eq(proto)
        })
    }

    pub fn find_holey_transition<'a>(&self, heap: &'a Heap) -> Option<Tagged<'a, Map>> {
        let sentinel = heap.known().holey_transition_symbol.get(heap);
        self.find_special_transition(heap, sentinel, |_| true)
    }

    pub fn find_dictionary_transition<'a>(&self, heap: &'a Heap) -> Option<Tagged<'a, Map>> {
        let sentinel = heap.known().dictionary_transition_symbol.get(heap);
        self.find_special_transition(heap, sentinel, |_| true)
    }
}
/// Inherited map flags from a parent-pair list.
fn list_parent_flags(heap: &Heap, pairs: Tagged<'_, FixedArray>) -> MapKind {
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
    pub kind: MapKind,
    pub value_slot_count: usize,
    pub descriptors: &'a [(Handle<'a, SlotName>, SlotFlags, Handle<'a, Value>)],
    /// the hole = no prototype (null-proto for JS maps).
    /// Handled because `Map` allocation may move the prototype.
    pub prototype: Handle<'a, Value>,
}

impl HeapObject for Map {
    const KIND: ObjectKind = ObjectKind::Map;
    type Init<'a> = MapInit<'a>;

    fn layout_for(config: &Self::Init<'_>) -> Layout {
        Self::layout_for(config.descriptors.len())
    }

    fn init(&mut self, heap: &Heap, config: &Self::Init<'_>) {
        let host = self.tagged(heap);
        self.header
            .map
            .set(heap, host, heap.known().map_map.get(heap));
        self.value_slot_count
            .init_tagged(Tagged::<Smi>::from(Smi::new(
                config.value_slot_count as i64,
            )));
        self.descriptor_count
            .init_tagged(Tagged::<Smi>::from(Smi::new(
                config.descriptors.len() as i64
            )));
        let prototype = config.prototype.as_tagged(heap);
        debug_assert_eq!(
            prototype.get_as::<FixedArray>(heap).is_some(),
            config.kind.contains(MapKind::MULTI_PARENT),
            "MULTI_PARENT must match the prototype storage"
        );
        self.flags.store_smi(Smi::new(config.kind.bits() as i64));
        self.prototype.set(heap, host, prototype);
        self.pred.clear(heap);
        self.transitions.clear(heap);
        if config.kind.is_receiver() {
            self.prototype_validity_cell.set(
                heap,
                host,
                heap.known().invalid_prototype_validity_cell.get(heap),
            );
        } else {
            // Safety: sentinel word; writes are never weak pointers.
            let sentinel = unsafe {
                Tagged::<MaybeWeak<Cell>>::from_maybe_weak_unchecked(
                    Map::NO_VALIDITY_CELL_SENTINEL.encode(),
                )
            };
            self.prototype_validity_cell.set(heap, host, sentinel);
        }
        self.prototype_info.clear(heap);
        for (i, (name, flags, value)) in config.descriptors.iter().enumerate() {
            let name_word = name.as_tagged(heap);
            let d = self.descriptor(i);
            d.name.set(heap, host, name_word);
            d.flags
                .init_tagged(Tagged::<Smi>::from(Smi::new(flags.bits() as i64)));
            d.value.set(heap, host, value.as_tagged(heap));
        }
    }

    fn header(&self) -> &Header {
        &self.header
    }

    fn layout(&self) -> Layout {
        Self::layout_for(self.descriptor_count())
    }
}

impl EdgeVisitable for Map {
    fn visit_edges(&self, visitor: &mut dyn Visitor) {
        visitor.visit(self.header.map.as_raw());
        visitor.visit(self.prototype.as_raw());
        visitor.visit(self.pred.as_raw());
        visitor.visit(self.transitions.as_raw());
        visitor.visit(self.prototype_info.as_raw());
        visitor.visit(self.prototype_validity_cell.as_raw());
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
    pub const KIND_MASK: u64 = 0xff;
    pub const NONE: MapKind = MapKind(0);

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

    pub const MAP: MapKind = MapKind(ObjectKind::Map as u64);
    pub const FIXED_ARRAY: MapKind = MapKind(ObjectKind::FixedArray as u64);
    pub const FIXED_BYTE_ARRAY: MapKind = MapKind(ObjectKind::FixedByteArray as u64);
    pub const DENSE_STRING: MapKind = MapKind(ObjectKind::DenseString as u64);
    pub const UTF8_STRING: MapKind = MapKind(ObjectKind::Utf8String as u64);
    pub const EXTERNAL_STRING: MapKind = MapKind(ObjectKind::ExternalString as u64);
    pub const ACCESSOR_PAIR: MapKind = MapKind(ObjectKind::AccessorPair as u64);
    pub const ACCESSOR_INFO: MapKind = MapKind(ObjectKind::AccessorInfo as u64);
    pub const CALLABLE_INFO: MapKind = MapKind(ObjectKind::CallableInfo as u64);
    pub const FLOAT: MapKind = MapKind(ObjectKind::Float as u64);
    pub const SYMBOL: MapKind = MapKind(ObjectKind::Symbol as u64);
    pub const ATOM: MapKind = MapKind(ObjectKind::Atom as u64);
    pub const HANDLER_TABLE: MapKind = MapKind(ObjectKind::HandlerTable as u64);
    pub const CONTEXT: MapKind = MapKind(ObjectKind::ContextObject as u64);
    pub const SCOPE_INFO: MapKind = MapKind(ObjectKind::ScopeInfo as u64);
    pub const FEEDBACK_VECTOR: MapKind = MapKind(ObjectKind::FeedbackVector as u64);
    pub const OBJECT: MapKind = MapKind(ObjectKind::Object as u64);
    pub const ARRAY: MapKind = MapKind(ObjectKind::Array as u64);
    pub const BYTE_ARRAY: MapKind = MapKind(ObjectKind::ByteArray as u64);
    pub const STRING: MapKind = MapKind(ObjectKind::String as u64);
    pub const PROXY: MapKind = MapKind(ObjectKind::Proxy as u64);
    pub const ODDBALL: MapKind = MapKind(ObjectKind::Oddball as u64);
    pub const CELL: MapKind = MapKind(ObjectKind::Cell as u64);
    pub const PROTOTYPE_INFO: MapKind = MapKind(ObjectKind::PrototypeInfo as u64);
    pub const DATA_HANDLER: MapKind = MapKind(ObjectKind::DataHandler as u64);
    pub const NUMBER_DICTIONARY: MapKind = MapKind(ObjectKind::NumberDictionary as u64);
    pub const NAME_DICTIONARY: MapKind = MapKind(ObjectKind::NameDictionary as u64);
    pub const CODE: MapKind = MapKind(ObjectKind::Code as u64);
    pub const SCRIPT_CONTEXT_TABLE: MapKind = MapKind(ObjectKind::ScriptContextTable as u64);
    pub const NAME_INDEX_TABLE: MapKind = MapKind(ObjectKind::NameToIndexHashTable as u64);
    pub const FOREIGN_LIBRARY: MapKind = MapKind(ObjectKind::ForeignLibrary as u64);
    pub const C_VALUE: MapKind = MapKind(ObjectKind::CValue as u64);
    pub const C_TYPE: MapKind = MapKind(ObjectKind::TypeInfo as u64);
    pub const THREAD_OBJECT: MapKind = MapKind(ObjectKind::ThreadObject as u64);
    pub const ATOMIC_I64: MapKind = MapKind(ObjectKind::AtomicI64Object as u64);
    pub const ATOMIC_REF: MapKind = MapKind(ObjectKind::AtomicRefObject as u64);
    pub const BIT_ARRAY: MapKind = MapKind(ObjectKind::BitArray as u64);
    pub const RANGE: MapKind = MapKind(ObjectKind::Range as u64);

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

    // TODO: consider transmute with debug assert
    #[inline(always)]
    pub const fn kind(self) -> ObjectKind {
        match Self(self.0 & Self::KIND_MASK) {
            Self::MAP => ObjectKind::Map,
            Self::FIXED_ARRAY => ObjectKind::FixedArray,
            Self::FIXED_BYTE_ARRAY => ObjectKind::FixedByteArray,
            Self::DENSE_STRING => ObjectKind::DenseString,
            Self::UTF8_STRING => ObjectKind::Utf8String,
            Self::EXTERNAL_STRING => ObjectKind::ExternalString,
            Self::ACCESSOR_PAIR => ObjectKind::AccessorPair,
            Self::ACCESSOR_INFO => ObjectKind::AccessorInfo,
            Self::CALLABLE_INFO => ObjectKind::CallableInfo,
            Self::FLOAT => ObjectKind::Float,
            Self::SYMBOL => ObjectKind::Symbol,
            Self::ATOM => ObjectKind::Atom,
            Self::HANDLER_TABLE => ObjectKind::HandlerTable,
            Self::CONTEXT => ObjectKind::ContextObject,
            Self::SCOPE_INFO => ObjectKind::ScopeInfo,
            Self::FEEDBACK_VECTOR => ObjectKind::FeedbackVector,
            Self::OBJECT => ObjectKind::Object,
            Self::ARRAY => ObjectKind::Array,
            Self::BYTE_ARRAY => ObjectKind::ByteArray,
            Self::STRING => ObjectKind::String,
            Self::PROXY => ObjectKind::Proxy,
            Self::ODDBALL => ObjectKind::Oddball,
            Self::CELL => ObjectKind::Cell,
            Self::PROTOTYPE_INFO => ObjectKind::PrototypeInfo,
            Self::DATA_HANDLER => ObjectKind::DataHandler,
            Self::NUMBER_DICTIONARY => ObjectKind::NumberDictionary,
            Self::NAME_DICTIONARY => ObjectKind::NameDictionary,
            Self::CODE => ObjectKind::Code,
            Self::SCRIPT_CONTEXT_TABLE => ObjectKind::ScriptContextTable,
            Self::NAME_INDEX_TABLE => ObjectKind::NameToIndexHashTable,
            Self::FOREIGN_LIBRARY => ObjectKind::ForeignLibrary,
            Self::C_VALUE => ObjectKind::CValue,
            Self::C_TYPE => ObjectKind::TypeInfo,
            Self::THREAD_OBJECT => ObjectKind::ThreadObject,
            Self::ATOMIC_I64 => ObjectKind::AtomicI64Object,
            Self::ATOMIC_REF => ObjectKind::AtomicRefObject,
            Self::BIT_ARRAY => ObjectKind::BitArray,
            Self::RANGE => ObjectKind::Range,
            _ => panic!("invalid object kind"),
        }
    }

    #[inline(always)]
    pub const fn is_extendable(self) -> bool {
        self.0 & Self::EXTENDABLE.0 != 0
    }

    pub const fn is_array(self) -> bool {
        self.0 & Self::KIND_MASK == ObjectKind::Array as u64
    }

    /// Whether values with this map participate in property lookup.
    #[inline(always)]
    pub const fn is_receiver(self) -> bool {
        let k = self.0 & Self::KIND_MASK;
        k >= ObjectKind::Object as u64 && k < ObjectKind::ReceiverEnd as u64
    }

    #[inline(always)]
    pub const fn is_oddball(self) -> bool {
        self.0 & Self::KIND_MASK == ObjectKind::Oddball as u64
    }

    /// Whether this map is a Proxy.
    #[inline(always)]
    pub const fn is_proxy(self) -> bool {
        self.0 & Self::KIND_MASK == ObjectKind::Proxy as u64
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

    /// The plain data slot: no flags set.
    pub const VALUE: SlotFlags = SlotFlags(0);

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

    pub const fn without_writable(self) -> Self {
        Self(self.0 & !Self::WRITABLE.0)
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
    pub fn name<'a>(&self, heap: &'a Heap) -> Tagged<'a, SlotName> {
        self.name.get(heap)
    }

    pub fn flags(&self) -> SlotFlags {
        SlotFlags::new(self.flags.to_smi_unchecked().value() as u64)
    }

    pub fn offset(&self) -> usize {
        // the slot holds the Smi offset for data rows
        self.value.try_smi().expect("slot offset") as usize
    }
}

/// A property name: a string (the interner's canonical instance, by
/// Classified property key: canonical array index or name.
pub enum Key<'a> {
    Element(usize),
    Name(Tagged<'a, SlotName>),
}

impl<'a> Tagged<'a, Value> {
    /// Classify an already-coerced property key; out-of-range Smis are
    /// a caller bug (stringified at `to_property_key`).
    #[inline(always)]
    pub fn classify_key(self, heap: &'a Heap) -> Option<Key<'a>> {
        if let Some(v) = self.to_i64() {
            if (0..u32::MAX as i64).contains(&v) {
                return usize::try_from(v).ok().map(Key::Element);
            }
            return None;
        }
        if let Some(s) = StringRef::try_from(heap, self) {
            if let Some(i) = s.canonical_index(heap)
                && i < u32::MAX as usize
            {
                return Some(Key::Element(i));
            }
            return s.flat().map(|flat| Key::Name(flat.into()));
        }
        if let Some(s) = self.get_as::<Symbol>(heap) {
            return Some(Key::Name(s.into()));
        }
        if let Some(atom) = self.get_as::<Atom>(heap) {
            return Some(Key::Name(atom.into()));
        }
        None
    }
}

/// convention — names compare by pointer), a symbol, or a smi index.
#[repr(transparent)]
pub struct SlotName(Value);

impl<'a> Tagged<'a, SlotName> {
    /// The array index when this name is a Smi key in the canonical
    /// index domain (`0..2^32-1`); `None` for string/symbol names and
    /// out-of-range Smis.
    #[inline]
    pub fn as_index(self) -> Option<usize> {
        let v = self.to_i64()?;
        (0..u32::MAX as i64).contains(&v).then_some(v as usize)
    }
}

impl<'a> From<Tagged<'a, DenseString>> for Tagged<'a, SlotName> {
    fn from(string: Tagged<'a, DenseString>) -> Self {
        // Safety: type-level narrowing
        unsafe { string.cast() }
    }
}

impl<'a> From<Tagged<'a, Atom>> for Tagged<'a, SlotName> {
    fn from(atom: Tagged<'a, Atom>) -> Self {
        // Safety: type-level narrowing
        unsafe { atom.cast() }
    }
}

impl<'a> From<Tagged<'a, Symbol>> for Tagged<'a, SlotName> {
    fn from(symbol: Tagged<'a, Symbol>) -> Self {
        // Safety: type-level narrowing
        unsafe { symbol.cast() }
    }
}

impl<'a> From<Smi> for Tagged<'a, SlotName> {
    fn from(smi: Smi) -> Self {
        // Safety: Smi words are pointer-free
        unsafe { Tagged::from_value_unchecked(smi.encode()) }
    }
}

#[repr(C)]
pub struct AccessorPair {
    pub header: Header,
    pub get: GcSlot,
    pub set: GcSlot,
}

impl HeapObject for AccessorPair {
    const KIND: ObjectKind = ObjectKind::AccessorPair;
    type Init<'a> = (Handle<'a, Value>, Handle<'a, Value>);

    fn layout_for(_config: &Self::Init<'_>) -> Layout {
        Layout::new::<Self>()
    }

    fn init(&mut self, heap: &Heap, config: &Self::Init<'_>) {
        let host = self.tagged(heap);
        self.header
            .map
            .init(heap.known().accessor_pair_map.get(heap));
        // the config's handles are roots; no allocation runs inside init
        self.get.set(heap, host, config.0.as_tagged(heap));
        self.set.set(heap, host, config.1.as_tagged(heap));
    }

    fn header(&self) -> &Header {
        &self.header
    }

    fn layout(&self) -> Layout {
        Layout::new::<Self>()
    }
}

impl EdgeVisitable for AccessorPair {
    fn visit_edges(&self, visitor: &mut dyn Visitor) {
        visitor.visit(self.header.map.as_raw());
        visitor.visit(self.get.as_raw());
        visitor.visit(self.set.as_raw());
    }
}

/// A native accessor declaration backed by runtime-registry indices.
#[repr(C)]
pub struct AccessorInfo {
    pub header: Header,
    /// Native registry index of the getter; `-1` means absent.
    pub getter: GcSlot<Smi>,
    /// Native registry index of the setter; `-1` means absent.
    pub setter: GcSlot<Smi>,
    /// Opaque per-accessor state handed to the native callback.
    pub data: GcSlot<Value>,
}

pub struct AccessorInfoInit<'a> {
    pub getter: Option<NativeIndex>,
    pub setter: Option<NativeIndex>,
    pub data: Option<Handle<'a, Value>>,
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

    /// The opaque payload attached to this accessor.
    pub fn data<'a>(&self, heap: &'a Heap) -> Option<Tagged<'a, Value>> {
        if self.data.raw() == heap.known().the_hole.raw() {
            return None;
        }
        Some(self.data.get(heap))
    }

    /// Point the accessor at native registry slots (the front end does this
    /// after installing its runtime table).
    pub fn set_natives(
        &self,
        heap: &Heap,
        getter: Option<NativeIndex>,
        setter: Option<NativeIndex>,
    ) {
        let host = self.tagged(heap);
        self.getter.set(heap, host, Self::encode(getter));
        self.setter.set(heap, host, Self::encode(setter));
    }
}

impl HeapObject for AccessorInfo {
    const KIND: ObjectKind = ObjectKind::AccessorInfo;
    type Init<'a> = AccessorInfoInit<'a>;

    fn layout_for(_config: &Self::Init<'_>) -> Layout {
        Layout::new::<Self>()
    }

    fn init(&mut self, heap: &Heap, config: &Self::Init<'_>) {
        let host = self.tagged(heap);
        self.header
            .map
            .init(heap.known().accessor_info_map.get(heap));
        self.getter.set(heap, host, Self::encode(config.getter));
        self.setter.set(heap, host, Self::encode(config.setter));
        match &config.data {
            Some(data) => self.data.set(heap, host, data.as_tagged(heap)),
            None => self
                .data
                .set(heap, host, heap.known().the_hole.get(heap).erase()),
        }
    }

    fn header(&self) -> &Header {
        &self.header
    }

    fn layout(&self) -> Layout {
        Layout::new::<Self>()
    }
}

impl EdgeVisitable for AccessorInfo {
    fn visit_edges(&self, visitor: &mut dyn Visitor) {
        visitor.visit(self.header.map.as_raw());
        visitor.visit(self.data.as_raw());
    }
}
