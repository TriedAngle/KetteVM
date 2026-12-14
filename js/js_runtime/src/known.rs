//! The well-known roots that only the JS runtime uses.
//!
//! The core [`WellKnown`](vm_core::WellKnown) keeps the heap schema every
//! front end shares (maps, sentinels, the object prototype); everything here
//! is reachable only from JS builtins, so it lives in the JS runtime's state
//! and is rooted through its `EdgeVisitable` impl.

use vm_core::{
    DenseString, HandleScope, HandleSlice, Heap, Map, MapInit, MapKind, Object, Symbol,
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
        /// `@@iterator`
        pub iterator_symbol: Symbol,
        /// `@@toStringTag`
        pub to_string_tag_symbol: Symbol,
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
    } nested {
        pub strings: JsStrings,
    }
}

impl JsKnown {
    /// Create the values that are not interned names (called once, during
    /// `JSRuntime::setup`; the slots are already reachable through the
    /// runtime state).
    pub fn init(&self, heap: &mut Heap, scope: &HandleScope<'_>) {
        for (slot, description) in [
            (&self.iterator_symbol, "Symbol.iterator"),
            (&self.to_string_tag_symbol, "Symbol.toStringTag"),
        ] {
            let description = DenseString::from_utf8(heap, scope, description);
            let symbol = Symbol::new(heap, scope, Some(description));
            slot.init_value(symbol.get(heap));
        }
        let object_prototype = heap
            .known()
            .object_prototype
            .get_handle(heap, scope)
            .erase();
        let date_prototype_map = heap.allocate_handle::<Map>(
            MapInit::object(
                MapKind::OBJECT.union(MapKind::EXTENDABLE),
                &[],
                object_prototype,
            ),
            scope,
        );
        let date_prototype =
            scope.handle(heap.new_object(scope, date_prototype_map, HandleSlice::EMPTY));
        self.date_prototype.init_value(date_prototype.get(heap));
        let date_prototype_value = scope.handle(date_prototype.get(heap).erase());
        let date_instance_map = heap.allocate_handle::<Map>(
            MapInit::object(
                MapKind::OBJECT
                    .union(MapKind::EXTENDABLE)
                    .union(MapKind::DATE),
                &[],
                date_prototype_value,
            )
            .with_internal_slots(1),
            scope,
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
