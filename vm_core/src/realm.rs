use crate::{
    EdgeVisitable, Float, GcSlot, Heap, Map, Object, ScriptContextTable, StringRef, Tagged, Value,
    Visitor, bootstrap::smi_slot,
};

/// Per-language roots: the global object, object/array prototypes, literal
/// maps, and primitive trait objects. The heap, shapes, and strings stay
/// shared.
pub struct Realm {
    pub global_object: GcSlot<Object>,
    pub object_prototype: GcSlot<Object>,
    pub array_prototype: GcSlot<Object>,
    /// Traits object every callable object points to.
    pub callable_traits: GcSlot<Object>,
    /// Map that creates callable objects whose prototype is
    /// [`Self::callable_traits`].
    pub callable_map: GcSlot<Map>,
    pub object_initial_map: GcSlot<Map>,
    pub array_map: GcSlot<Map>,
    pub holey_array_map: GcSlot<Map>,
    pub script_context_table: GcSlot<ScriptContextTable>,

    pub smi_traits: GcSlot<Object>,
    pub integer_traits: GcSlot<Object>,
    pub float_traits: GcSlot<Object>,
    pub number_traits: GcSlot<Object>,
    pub string_traits: GcSlot<Object>,
    pub bool_traits: GcSlot<Object>,

    pub smi_identity_map: GcSlot<Map>,
    pub float_identity_map: GcSlot<Map>,
    pub string_identity_map: GcSlot<Map>,
    pub bool_identity_map: GcSlot<Map>,
}

impl Realm {
    pub fn new_uninit() -> Self {
        Self {
            global_object: smi_slot(),
            object_prototype: smi_slot(),
            array_prototype: smi_slot(),
            callable_traits: smi_slot(),
            callable_map: smi_slot(),
            object_initial_map: smi_slot(),
            array_map: smi_slot(),
            holey_array_map: smi_slot(),
            script_context_table: smi_slot(),
            smi_traits: smi_slot(),
            integer_traits: smi_slot(),
            float_traits: smi_slot(),
            number_traits: smi_slot(),
            string_traits: smi_slot(),
            bool_traits: smi_slot(),
            smi_identity_map: smi_slot(),
            float_identity_map: smi_slot(),
            string_identity_map: smi_slot(),
            bool_identity_map: smi_slot(),
        }
    }

    #[inline(always)]
    pub fn primitive_prototype<'a>(
        &self,
        heap: &'a Heap,
        kind: PrimitiveKind,
    ) -> Option<Tagged<'a, Value>> {
        Some(match kind {
            PrimitiveKind::Smi => self.smi_traits.get(heap).erase(),
            PrimitiveKind::Float => self.float_traits.get(heap).erase(),
            PrimitiveKind::String => self.string_traits.get(heap).erase(),
            PrimitiveKind::Bool => self.bool_traits.get(heap).erase(),
        })
    }

    #[inline(always)]
    pub fn primitive_identity_map<'a>(
        &self,
        heap: &'a Heap,
        kind: PrimitiveKind,
    ) -> Tagged<'a, Map> {
        match kind {
            PrimitiveKind::Smi => self.smi_identity_map.get(heap),
            PrimitiveKind::Float => self.float_identity_map.get(heap),
            PrimitiveKind::String => self.string_identity_map.get(heap),
            PrimitiveKind::Bool => self.bool_identity_map.get(heap),
        }
    }
}

// Slots are only mutated during single-threaded runtime setup; the collector
// reaches them from the stop-the-world host root callback, like `WellKnown`.
unsafe impl Send for Realm {}
unsafe impl Sync for Realm {}

impl Default for Realm {
    fn default() -> Self {
        Self::new_uninit()
    }
}

impl EdgeVisitable for Realm {
    fn visit_edges(&self, visitor: &mut dyn Visitor) {
        visitor.visit(self.global_object.as_raw());
        visitor.visit(self.object_prototype.as_raw());
        visitor.visit(self.array_prototype.as_raw());
        visitor.visit(self.callable_traits.as_raw());
        visitor.visit(self.callable_map.as_raw());
        visitor.visit(self.object_initial_map.as_raw());
        visitor.visit(self.array_map.as_raw());
        visitor.visit(self.holey_array_map.as_raw());
        visitor.visit(self.script_context_table.as_raw());
        visitor.visit(self.smi_traits.as_raw());
        visitor.visit(self.integer_traits.as_raw());
        visitor.visit(self.float_traits.as_raw());
        visitor.visit(self.number_traits.as_raw());
        visitor.visit(self.string_traits.as_raw());
        visitor.visit(self.bool_traits.as_raw());
        visitor.visit(self.smi_identity_map.as_raw());
        visitor.visit(self.float_identity_map.as_raw());
        visitor.visit(self.string_identity_map.as_raw());
        visitor.visit(self.bool_identity_map.as_raw());
    }
}

/// Primitive categories whose prototype lookup can be realm-specific.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PrimitiveKind {
    Smi,
    Float,
    String,
    Bool,
}

impl Tagged<'_, Value> {
    #[inline(always)]
    pub fn primitive_kind(self, heap: &Heap) -> Option<PrimitiveKind> {
        if self.is_smi() {
            return Some(PrimitiveKind::Smi);
        }
        if self.get_as::<Float>(heap).is_some() {
            return Some(PrimitiveKind::Float);
        }
        if StringRef::try_from(heap, self).is_some() {
            return Some(PrimitiveKind::String);
        }
        let known = heap.known();
        if self.ptr_eq(known.true_object.get(heap).erase())
            || self.ptr_eq(known.false_object.get(heap).erase())
        {
            return Some(PrimitiveKind::Bool);
        }
        None
    }
}
