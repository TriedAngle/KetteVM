use crate::{
    Dynamic, FixedArray, Float, FunctionKind, Heap, HeapRef, Map, Object, ScriptContextTable,
    StringRef, Value, define_roots,
};

define_roots! {
    /// Per-language roots: global object, object/array prototypes,
    /// closure/literal maps, error maps, and shared-primitive traits.
    pub struct Realm {
        pub global_object: Object,
        pub object_prototype: Object,
        pub array_prototype: Object,
        pub callable_traits: Object,
        pub callable_map: Map,
        pub constructor_map: Map,
        pub class_constructor_map: Map,
        pub object_initial_map: Map,
        pub shared_object_initial_map: Map,
        pub array_map: Map,
        pub shared_array_map: Map,
        pub holey_array_map: Map,
        pub script_context_table: ScriptContextTable,
        /// Per-`ErrorKind` maps (`[Error, Eval, Range, Reference, Syntax, Type, Uri]`).
        pub error_maps: FixedArray,

        pub smi_traits: Object,
        pub integer_traits: Object,
        pub float_traits: Object,
        pub number_traits: Object,
        pub string_traits: Object,
        pub bool_traits: Object,
        pub null_traits: Dynamic,
        pub undefined_traits: Dynamic,

        pub smi_identity_map: Map,
        pub float_identity_map: Map,
        pub string_identity_map: Map,
        pub bool_identity_map: Map,
        pub null_identity_map: Map,
        pub undefined_identity_map: Map,
    }
}

impl Realm {
    #[inline(always)]
    pub fn closure_map<'h>(&self, heap: &'h Heap, kind: FunctionKind) -> HeapRef<'h, Map> {
        if kind.is_class_constructor() {
            self.class_constructor_map.get(heap)
        } else if kind.is_constructible() {
            self.constructor_map.get(heap)
        } else {
            self.callable_map.get(heap)
        }
    }

    #[inline(always)]
    pub fn primitive_prototype<'h>(
        &self,
        heap: &'h Heap,
        kind: PrimitiveKind,
    ) -> Option<Value<'h>> {
        let value = match kind {
            PrimitiveKind::Smi => return Some(self.smi_traits.get(heap).erase()),
            PrimitiveKind::Float => return Some(self.float_traits.get(heap).erase()),
            PrimitiveKind::String => return Some(self.string_traits.get(heap).erase()),
            PrimitiveKind::Bool => return Some(self.bool_traits.get(heap).erase()),
            PrimitiveKind::Null => self.null_traits.get(heap),
            PrimitiveKind::Undefined => self.undefined_traits.get(heap),
        };
        (value != heap.known().the_hole.get(heap)).then_some(value)
    }

    #[inline(always)]
    pub fn primitive_identity_map<'h>(
        &self,
        heap: &'h Heap,
        kind: PrimitiveKind,
    ) -> HeapRef<'h, Map> {
        match kind {
            PrimitiveKind::Smi => self.smi_identity_map.get(heap),
            PrimitiveKind::Float => self.float_identity_map.get(heap),
            PrimitiveKind::String => self.string_identity_map.get(heap),
            PrimitiveKind::Bool => self.bool_identity_map.get(heap),
            PrimitiveKind::Null => self.null_identity_map.get(heap),
            PrimitiveKind::Undefined => self.undefined_identity_map.get(heap),
        }
    }
}

/// Shared VM primitive categories whose prototype lookup is realm-specific.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PrimitiveKind {
    Smi,
    Float,
    String,
    Bool,
    Null,
    Undefined,
}

impl Value<'_> {
    #[inline(always)]
    pub fn primitive_kind(self, heap: &Heap) -> Option<PrimitiveKind> {
        if self.is_smi() {
            return Some(PrimitiveKind::Smi);
        }
        if self.cast::<Float>(heap).is_some() {
            return Some(PrimitiveKind::Float);
        }
        if StringRef::try_from(heap, self).is_some() {
            return Some(PrimitiveKind::String);
        }
        let known = heap.known();
        if self == known.true_object.get(heap) || self == known.false_object.get(heap) {
            return Some(PrimitiveKind::Bool);
        }
        if self == known.null.get(heap) {
            return Some(PrimitiveKind::Null);
        }
        if self == known.undefined.get(heap) {
            return Some(PrimitiveKind::Undefined);
        }
        None
    }
}
