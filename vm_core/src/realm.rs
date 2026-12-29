use crate::{
    Float, Heap, HeapRef, Map, Object, ScriptContextTable, StringRef, Value, define_roots,
};

define_roots! {
    /// Per-language roots: the global object, object/array prototypes, literal
    /// maps, and primitive trait objects.
    pub struct Realm {
        pub global_object: Object,
        pub object_prototype: Object,
        pub array_prototype: Object,
        pub callable_traits: Object,
        pub callable_map: Map,
        pub object_initial_map: Map,
        pub shared_object_initial_map: Map,
        pub array_map: Map,
        pub shared_array_map: Map,
        pub holey_array_map: Map,
        pub script_context_table: ScriptContextTable,

        pub smi_traits: Object,
        pub integer_traits: Object,
        pub float_traits: Object,
        pub number_traits: Object,
        pub string_traits: Object,
        pub bool_traits: Object,
        pub null_traits: Object,
        pub undefined_traits: Object,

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
    pub fn primitive_prototype<'h>(
        &self,
        heap: &'h Heap,
        kind: PrimitiveKind,
    ) -> Option<Value<'h>> {
        Some(match kind {
            PrimitiveKind::Smi => self.smi_traits.get(heap).erase(),
            PrimitiveKind::Float => self.float_traits.get(heap).erase(),
            PrimitiveKind::String => self.string_traits.get(heap).erase(),
            PrimitiveKind::Bool => self.bool_traits.get(heap).erase(),
            PrimitiveKind::Null => self.null_traits.get(heap).erase(),
            PrimitiveKind::Undefined => self.undefined_traits.get(heap).erase(),
        })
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

/// Primitive categories whose prototype lookup can be realm-specific.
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
