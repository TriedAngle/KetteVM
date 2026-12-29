//! The well-known roots that only the JS runtime uses.
//!
//! The core [`WellKnown`](vm_core::WellKnown) keeps the heap schema every
//! front end shares; everything here is reachable only from JS builtins, so it
//! lives in the JS runtime's state and is rooted through its `EdgeVisitable`
//! impl.

use crate::symbol::{Symbol, SymbolInit};
use vm_core::{
    DenseString, FixedArray, Handle, HandleScope, Heap, Map, MapInit, MapKind, Object, ObjectInit,
    define_roots, define_well_known_strings,
};

define_roots! {
    pub struct JsKnown {
        /// The intrinsic `eval` function, recognized by direct-eval calls.
        pub eval_function: Object,
        /// The intrinsic `Array` constructor (its `.prototype` is non-writable,
        /// so identity proves the instance map's prototype).
        pub array_constructor: Object,
        /// `%Object.prototype.toString%`, kept even if the property is replaced.
        pub object_to_string: Object,
        /// `%Array.prototype.values%`, the arguments object's `@@iterator`.
        pub array_values: Object,
        /// Map of `Symbol` primitives (`MapKind::SYMBOL | MapKind::BY_REF`).
        pub symbol_map: Map,
        /// `@@toPrimitive`
        pub to_primitive_symbol: Symbol,
        /// `@@iterator`
        pub iterator_symbol: Symbol,
        /// `@@toStringTag`
        pub to_string_tag_symbol: Symbol,
        /// Boxed primitive wrapper maps (`slots[0]` = primitive value).
        pub number_wrapper_map: Map,
        pub boolean_wrapper_map: Map,
        pub string_wrapper_map: Map,
        pub symbol_wrapper_map: Map,
        /// Per-class JS Error instance maps.
        pub error_map: Map,
        pub eval_error_map: Map,
        pub range_error_map: Map,
        pub reference_error_map: Map,
        pub syntax_error_map: Map,
        pub type_error_map: Map,
        pub uri_error_map: Map,
        /// `%Date.prototype%`
        pub date_prototype: Object,
        /// Map of Date instances: one value slot holding epoch milliseconds.
        pub date_instance_map: Map,
        /// Map of array-iterator objects (slots: [iterated array, next index])
        pub array_iterator_map: Map,
        /// `%ArrayIteratorPrototype%` (holds `next`)
        pub array_iterator_prototype: Object,
        /// Map of iterator-result objects `{ value, done }` (w+, e+, c+)
        pub iterator_result_map: Map,
        /// Hidden for-in enumerator: slots [level, keys, index, visited]
        /// (ES 14.7.5.9 EnumerateObjectProperties; unreachable from JS)
        pub for_in_enumerator_map: Map,
        /// `%ThrowTypeError%` (ES 10.2.3).
        pub throw_type_error: Object,
        /// Bound-function maps (`slots` = `[target, boundThis, boundArgs]`).
        pub bound_function_map: Map,
        pub bound_constructor_map: Map,
        /// `[[GlobalSymbolRegistry]]`: `[key, symbol]` pairs.
        pub global_symbol_registry: FixedArray,
    } nested {
        pub strings: JsStrings,
    }
}

impl JsKnown {
    /// Create the values that are not interned names (called once, during
    /// `JSRuntime::setup`, after `realm.object_prototype` is initialized).
    pub fn init(
        &self,
        heap: &mut Heap,
        scope: &HandleScope<'_>,
        object_prototype: Handle<'_, Object>,
    ) {
        self.global_symbol_registry
            .init_value(heap.known().empty_fixed_array.get(heap));
        let hole = heap.known().the_hole.get_handle(heap, scope).erase();
        let symbol_map = heap.alloc_handle(
            scope,
            MapInit::for_shared_type::<Symbol>(MapKind::SYMBOL, &[], hole),
        );
        self.symbol_map.init_value(symbol_map.get(heap));
        for (slot, description) in [
            (&self.to_primitive_symbol, "Symbol.toPrimitive"),
            (&self.iterator_symbol, "Symbol.iterator"),
            (&self.to_string_tag_symbol, "Symbol.toStringTag"),
        ] {
            let description = DenseString::from_utf8(heap, scope, description);
            let symbol = heap.alloc(SymbolInit {
                map: symbol_map,
                description: Some(description),
            });
            slot.init_value(symbol);
        }
        let date_prototype_map = heap.alloc_handle(
            scope,
            MapInit::object(
                MapKind::OBJECT.union(MapKind::EXTENDABLE),
                &[],
                object_prototype.erase(),
            ),
        );
        let date_prototype = heap.alloc_handle(scope, ObjectInit::new(date_prototype_map));
        self.date_prototype.init_value(date_prototype.get(heap));
        let date_prototype_value = scope.handle(date_prototype.get(heap).erase());
        let date_instance_map = heap.alloc_handle(
            scope,
            MapInit::object(
                MapKind::OBJECT
                    .union(MapKind::EXTENDABLE)
                    .union(MapKind::DATE),
                &[],
                date_prototype_value,
            )
            .with_internal_slots(1),
        );
        self.date_instance_map
            .init_value(date_instance_map.get(heap));
    }
}

define_well_known_strings! {
    /// Names only JS builtins look up.
    pub struct JsStrings {
        /// `done`: iterator result objects (ES 7.4.7)
        done => "done",
        /// `join`: `Array.prototype.join` and `toString`
        join => "join",
        /// `toISOString`: `Date.prototype.toJSON`
        to_iso_string => "toISOString",
        /// constructor names looked up by the for-in primitive walk
        number_ctor => "Number",
        boolean_ctor => "Boolean",
        symbol_ctor => "Symbol",
        /// `Proxy.revocable` surface
        proxy => "proxy",
        revocable => "revocable",
        revoke => "revoke",
    }
}
