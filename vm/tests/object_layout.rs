use bytecode::HandlerKind;
use mark_sweep::{MarkSweep, MarkSweepConfig};
use vm::js_runtime::{JSRuntime, SymbolInit};
use vm::vm_ffi::{
    CValueFlags, CValueInit, FfiState, ForeignLibraryInit, TypeFlags, TypeId, TypeInfoInit,
    TypeKind,
};
use vm::{
    AccessorInfoInit, AccessorPairInit, Atom, AtomicI64ObjectInit, CallableInfoInit, CellInit,
    ClearedWeakArrayInit, CodeInit, ContextInit, DataHandlerInit, DefaultInterpreter, DenseString,
    Dynamic, Encoding, ExternalStringInit, FeedbackVectorInit, FixedArrayInit, FixedByteArrayInit,
    FloatInit, HandlerEntryInit, HandlerTableInit, HeapObject, HeapPtr, HeapRef, LanguageMode,
    MapInit, MapKind, MaybeWeakVal, NameToIndexHashTableInit, NativeIndex, NumberDictionaryInit,
    ObjectInit, PrototypeInfoInit, ProxyInit, RawCell, RefInit, RuntimeId, ScopeInfoInit,
    ScriptContextTableInit, Smi, ThreadId, ThreadKind, ThreadLifecycle,
    ThreadObjectInit, TupleInit, TypedArrayInit, Utf8String, VM, Visitor, VmCore,
    WakePortObjectInit,
};

struct Visited(Vec<usize>);

impl Visitor for Visited {
    fn visit(&mut self, cell: &RawCell) {
        self.0.push(cell as *const RawCell as usize);
    }
}

macro_rules! assert_edges {
    ($label:expr, $raw:expr, [$($cell:expr),* $(,)?]) => {{
        let raw = $raw;
        let object = unsafe { HeapRef::<HeapObject>::from_non_null(HeapPtr::from_ref(raw).cast().as_non_null()) };
        let start = object.raw_addr() as usize;
        let size = object.layout().size();
        let mut visitor = Visited(Vec::new());
        object.visit_edges(&mut visitor);
        let mut actual = visitor.0;
        actual.sort_unstable();
        let mut expected = vec![$($cell.as_raw() as *const RawCell as usize),*];
        expected.sort_unstable();
        assert_eq!(actual, expected, "edge set: {}", $label);
        assert!(
            actual.iter().all(|cell| *cell >= start && *cell < start + size),
            "edge outside layout: {}",
            $label
        );
    }};
}

fn test_vm() -> VM {
    VM::new::<MarkSweep, DefaultInterpreter>(MarkSweepConfig::default())
        .expect("heap")
        .add::<VmCore>()
        .expect("vm core")
        .add::<FfiState>()
        .expect("vm ffi")
        .add::<JSRuntime>()
        .expect("js runtime")
}

#[test]
fn every_object_kind_visits_its_entire_layout() {
    let vm = test_vm();
    let mut thread = vm.attach();
    thread.handle_scope(|vm, heap, _, scope| {
        let null = heap.known().null.get_handle(heap, &scope).erase();
        let undefined = heap.known().undefined.get_handle(heap, &scope).erase();
        let empty_array = heap.known().empty_fixed_array.get_handle(heap, &scope);
        let js = vm.runtime::<JSRuntime>();
        let object_map = js.realm.object_initial_map.get_handle(heap, &scope);
        let array_map = js.realm.array_map.get_handle(heap, &scope);

        let atomic = heap.alloc_handle(&scope, AtomicI64ObjectInit { value: 7 });
        assert_edges!(
            "AtomicI64Object",
            atomic.get(heap).as_ref(),
            [atomic.get(heap).header.map,]
        );

        let wake_port = heap.alloc_handle(
            &scope,
            WakePortObjectInit {
                state: core::ptr::null(),
            },
        );
        assert_edges!(
            "WakePortObject",
            wake_port.get(heap).as_ref(),
            [wake_port.get(heap).header.map,]
        );

        let thread_object = heap.alloc_handle(
            &scope,
            ThreadObjectInit {
                kind: ThreadKind::Platform,
                target: undefined,
                name: undefined,
                lifecycle: ThreadLifecycle::New,
                tid: ThreadId(1),
            },
        );
        {
            let raw = thread_object.get(heap).as_ref();
            assert_edges!(
                "ThreadObject",
                raw,
                [
                    raw.base.header.map,
                    raw.base.slots,
                    raw.base.elements,
                    raw.target,
                    raw.name,
                    raw.outcome,
                    raw.wake_port,
                ]
            );
        }

        let object = heap.alloc_handle(&scope, ObjectInit::new(object_map));
        {
            let raw = object.get(heap).as_ref();
            assert_edges!("Object", raw, [raw.header.map, raw.slots, raw.elements]);
        }
        let array = heap.alloc_handle(&scope, ObjectInit::new(array_map));
        {
            let raw = array.get(heap).as_ref();
            assert_edges!("Array", raw, [raw.header.map, raw.slots, raw.elements]);
        }

        let values = [Smi::new(1).into_value(), Smi::new(2).into_value()];
        let fixed = heap.alloc_handle(&scope, FixedArrayInit::new(scope.stage(&values)));
        {
            let raw = fixed.get(heap).as_ref();
            assert_edges!(
                "FixedArray",
                raw,
                [raw.header.map, raw.element_slot(0), raw.element_slot(1),]
            );
        }

        let tuple = heap.alloc_handle(&scope, TupleInit::new(scope.stage(&values)));
        {
            let raw = tuple.get(heap).as_ref();
            assert_edges!(
                "Tuple",
                raw,
                [raw.header.map, raw.element_slot(0), raw.element_slot(1),]
            );
        }

        let weak_array = heap.alloc_handle(&scope, ClearedWeakArrayInit::<Dynamic>::new(2));
        weak_array
            .get(heap)
            .set(heap, 0, object.get(heap).erase().as_weak());
        weak_array
            .get(heap)
            .set(heap, 1, array.get(heap).erase().as_weak());
        {
            let raw = weak_array.get(heap).as_ref();
            assert_edges!(
                "WeakFixedArray",
                raw,
                [raw.header.map, raw.element_slot(0), raw.element_slot(1),]
            );
        }

        let bytes = heap.alloc_handle(&scope, FixedByteArrayInit(b"bytes"));
        assert_edges!(
            "FixedByteArray",
            bytes.get(heap).as_ref(),
            [bytes.get(heap).header.map,]
        );

        let dense = DenseString::from_utf8(heap, &scope, "dense");
        assert_edges!(
            "DenseString",
            dense.get(heap).as_ref(),
            [dense.get(heap).header.map,]
        );

        let utf8 = Utf8String::from_str(heap, &scope, "utf8");
        assert_edges!(
            "Utf8String",
            utf8.get(heap).as_ref(),
            [utf8.get(heap).header.map,]
        );

        static LATIN1: [u8; 3] = [b'h', b'i', 0];
        let external = heap.alloc_handle(
            &scope,
            ExternalStringInit {
                address: LATIN1.as_ptr() as usize,
                len: 2,
                unit_len: 2,
                encoding: Encoding::Latin1,
                owner: Some(dense.erase()),
            },
        );
        {
            let raw = external.get(heap).as_ref();
            assert_edges!("ExternalString", raw, [raw.header.map, raw.owner]);
        }

        let float = heap.alloc_handle(&scope, FloatInit(1.5));
        assert_edges!(
            "Float",
            float.get(heap).as_ref(),
            [float.get(heap).header.map,]
        );

        let symbol_map = js.known.symbol_map.get_handle(heap, &scope);
        let symbol = heap.alloc_handle(
            &scope,
            SymbolInit {
                map: symbol_map,
                description: Some(dense),
            },
        );
        {
            let raw = symbol.get(heap).as_ref();
            assert_edges!("Symbol", raw, [raw.header.map, raw.description]);
        }

        let atom = Atom::intern_str(heap, &scope, "atom");
        {
            let raw = atom.get(heap).as_ref();
            assert_edges!("Atom", raw, [raw.header.map, raw.name]);
        }

        let reference = heap.alloc_handle(&scope, RefInit);
        {
            let raw = reference.get(heap).as_ref();
            assert_edges!("Ref", raw, [raw.header.map]);
        }

        let cell = heap.alloc_handle(
            &scope,
            CellInit {
                value: MaybeWeakVal::from(Smi::new(0)),
            },
        );
        {
            let raw = cell.get(heap).as_ref();
            assert_edges!("Cell", raw, [raw.header.map, raw.maybe_value]);
        }

        let code = heap.alloc_handle(
            &scope,
            CodeInit {
                runtime: RuntimeId(2),
                bytes: &[0x90],
            },
        );
        {
            let raw = code.get(heap).as_ref();
            assert_edges!("Code", raw, [raw.header.map]);
        }

        let feedback = heap.alloc_handle(&scope, FeedbackVectorInit { length: 2 });
        {
            let raw = feedback.get(heap).as_ref();
            assert_edges!(
                "FeedbackVector",
                raw,
                [raw.header.map, raw.slots.at(0), raw.slots.at(1),]
            );
        }

        let handlers = heap.alloc_handle(
            &scope,
            HandlerTableInit {
                entries: &[HandlerEntryInit {
                    try_start: 0,
                    try_end: 1,
                    handler_pc: 2,
                    kind: HandlerKind::Catch,
                    const_idx: 0,
                    reg: None,
                }],
            },
        );
        assert_edges!(
            "HandlerTable",
            handlers.get(heap).as_ref(),
            [handlers.get(heap).header.map,]
        );

        let pair = heap.alloc_handle(
            &scope,
            AccessorPairInit {
                get: undefined,
                set: undefined,
            },
        );
        {
            let raw = pair.get(heap).as_ref();
            assert_edges!("AccessorPair", raw, [raw.header.map, raw.get, raw.set]);
        }

        let info = heap.alloc_handle(
            &scope,
            AccessorInfoInit {
                getter: Some(NativeIndex(0)),
                setter: Some(NativeIndex(1)),
                data: Some(object.erase()),
            },
        );
        {
            let raw = info.get(heap).as_ref();
            assert_edges!("AccessorInfo", raw, [raw.header.map, raw.data]);
        }

        let prototype_info = heap.alloc_handle(&scope, PrototypeInfoInit);
        {
            let raw = prototype_info.get(heap).as_ref();
            assert_edges!("PrototypeInfo", raw, [raw.header.map, raw.prototype_users]);
        }

        let handler_data = [undefined, object.erase()];
        let validity_cell = heap
            .known()
            .invalid_prototype_validity_cell
            .get_handle(heap, &scope);
        let data_handler = heap.alloc_handle(
            &scope,
            DataHandlerInit {
                smi_handler: Smi::new(1),
                validity_cell: Some(validity_cell),
                data: &handler_data,
            },
        );
        {
            let raw = data_handler.get(heap).as_ref();
            assert_edges!(
                "DataHandler",
                raw,
                [
                    raw.header.map,
                    raw.validity_cell,
                    raw.data_slot(0),
                    raw.data_slot(1),
                ]
            );
        }

        let dictionary = heap.alloc_handle(&scope, NumberDictionaryInit { capacity: 4 });
        {
            let raw = dictionary.get(heap).as_ref();
            let mut expected = vec![raw.header.map.as_raw() as *const RawCell as usize];
            let object = dictionary.get(heap).upcast();
            let start = object.raw_addr() as usize;
            let size = object.layout().size();
            let mut visitor = Visited(Vec::new());
            object.visit_edges(&mut visitor);
            let mut actual = visitor.0;
            actual.sort_unstable();
            for entry in raw.entries.as_slice() {
                expected.push(entry.key.as_raw() as *const RawCell as usize);
                expected.push(entry.value.as_raw() as *const RawCell as usize);
                expected.push(entry.details.as_raw() as *const RawCell as usize);
            }
            expected.sort_unstable();
            assert_eq!(actual, expected, "edge set: NumberDictionary");
            assert!(
                actual
                    .iter()
                    .all(|cell| *cell >= start && *cell < start + size)
            );
        }

        let names = [
            DenseString::from_utf8(heap, &scope, "a"),
            DenseString::from_utf8(heap, &scope, "b"),
        ];
        let scope_info = heap.alloc_handle(
            &scope,
            ScopeInfoInit {
                names: scope.stage_handles(&names),
                infos: &[0, 0],
                flags: 0,
            },
        );
        {
            let raw = scope_info.get(heap).as_ref();
            assert_edges!(
                "ScopeInfo",
                raw,
                [
                    raw.header.map,
                    raw.bindings.at(0).name,
                    raw.bindings.at(1).name,
                ]
            );
        }

        let context = heap.alloc_handle(
            &scope,
            ContextInit {
                outer: None,
                slots: empty_array.clone(),
                scope_info: scope_info.clone(),
            },
        );
        {
            let raw = context.get(heap).as_ref();
            assert_edges!(
                "ContextObject",
                raw,
                [
                    raw.header.map,
                    raw.outer,
                    raw.slots,
                    raw.scope_info,
                    raw.extension,
                ]
            );
        }

        let name_index = heap.alloc_handle(&scope, NameToIndexHashTableInit { capacity: 4 });
        {
            let raw = name_index.get(heap).as_ref();
            let object = name_index.get(heap).upcast();
            let start = object.raw_addr() as usize;
            let size = object.layout().size();
            let mut visitor = Visited(Vec::new());
            object.visit_edges(&mut visitor);
            let mut actual = visitor.0;
            actual.sort_unstable();
            let mut expected = vec![raw.header.map.as_raw() as *const RawCell as usize];
            for i in 0..raw.capacity() {
                let entry = raw.entry(i);
                expected.push(entry.name.as_raw() as *const RawCell as usize);
            }
            expected.sort_unstable();
            assert_eq!(actual, expected, "edge set: NameToIndexHashTable");
            assert!(
                actual
                    .iter()
                    .all(|cell| *cell >= start && *cell < start + size)
            );
        }

        let script_context = heap.alloc_handle(
            &scope,
            ScriptContextTableInit {
                capacity: 2,
                names: name_index.clone(),
            },
        );
        {
            let raw = script_context.get(heap).as_ref();
            let object = script_context.get(heap).upcast();
            let start = object.raw_addr() as usize;
            let size = object.layout().size();
            let mut visitor = Visited(Vec::new());
            object.visit_edges(&mut visitor);
            let mut actual = visitor.0;
            actual.sort_unstable();
            let mut expected = vec![
                raw.header.map.as_raw() as *const RawCell as usize,
                raw.names.as_raw() as *const RawCell as usize,
            ];
            for slot in raw.contexts.as_slice() {
                expected.push(slot.as_raw() as *const RawCell as usize);
            }
            expected.sort_unstable();
            assert_eq!(actual, expected, "edge set: ScriptContextTable");
            assert!(
                actual
                    .iter()
                    .all(|cell| *cell >= start && *cell < start + size)
            );
        }

        let proxy = heap.alloc_handle(
            &scope,
            ProxyInit {
                map: heap.known().proxy_map.get_handle(heap, &scope),
                target: object.erase(),
                handler: array.erase(),
            },
        );
        {
            let raw = proxy.get(heap).as_ref();
            assert_edges!(
                "ProxyObject",
                raw,
                [raw.header.map, raw.target, raw.handler]
            );
        }

        let map = heap.alloc_handle(
            &scope,
            MapInit::object(MapKind::OBJECT.union(MapKind::EXTENDABLE), &[], null),
        );
        {
            let raw = map.get(heap).as_ref();
            assert_edges!(
                "Map",
                raw,
                [
                    raw.header.map,
                    raw.prototype,
                    raw.pred,
                    raw.transitions,
                    raw.prototype_info,
                    raw.prototype_validity_cell,
                ]
            );
        }

        let callable_info = heap.alloc_handle(
            &scope,
            CallableInfoInit::Native {
                index: NativeIndex(0),
                mode: LanguageMode::Sloppy,
            },
        );
        {
            let raw = callable_info.get(heap).as_ref();
            assert_edges!(
                "CallableInfoObject",
                raw,
                [
                    raw.header.map,
                    raw.function_data,
                    raw.constants,
                    raw.handlers,
                    raw.feedback,
                    raw.name,
                ]
            );
        }

        let ffi = FfiState::of(&vm);
        let u8_ty = ffi
            .types()
            .get(heap, TypeId::from_i64(TypeKind::U8 as i64))
            .expect("u8");
        let u8_handle = scope.handle(u8_ty);
        let c_type_map = scope.handle(ffi.c_type_map(heap));
        let c_value_map = scope.handle(ffi.c_value_map(heap));
        let foreign_library_map = scope.handle(ffi.foreign_library_map(heap));
        let type_name = DenseString::from_utf8(heap, &scope, "T");
        let fields = heap.alloc_handle(
            &scope,
            FixedArrayInit::new(scope.stage(&[undefined.get(heap), u8_handle.get(heap).erase()])),
        );
        let params = heap.alloc_handle(&scope, TypedArrayInit::new(&[u8_handle]));
        let type_info = heap.alloc_handle(
            &scope,
            TypeInfoInit {
                map: c_type_map,
                kind: TypeKind::Struct,
                id: TypeId::from_i64(999),
                size: 8,
                align: 8,
                flags: TypeFlags::empty(),
                name: Some(type_name),
                pointee: Some(u8_handle.clone()),
                element: Some(u8_handle.clone()),
                len: 1,
                fields: Some(fields),
                params: Some(params),
                result: Some(u8_handle.clone()),
                cif: 0,
            },
        );
        type_info.get(heap).set_value_map(heap, map.get(heap));
        {
            let raw = type_info.get(heap).as_ref();
            assert_edges!(
                "TypeInfo",
                raw,
                [
                    raw.header.map,
                    raw.name,
                    raw.pointee,
                    raw.element,
                    raw.fields,
                    raw.params,
                    raw.result,
                    raw.value_map,
                ]
            );
        }

        let cvalue = heap.alloc_handle(
            &scope,
            CValueInit {
                ty: type_info.clone(),
                map: c_value_map,
                address: bytes.get(heap).as_ptr() as *mut u8,
                flags: CValueFlags::NONE,
                storage: Some(bytes.clone()),
                library: None,
                callable: None,
            },
        );
        let library_path = DenseString::from_utf8(heap, &scope, "");
        let library = heap.alloc_handle(
            &scope,
            ForeignLibraryInit {
                map: foreign_library_map,
                handle: cvalue.clone(),
                path: library_path,
            },
        );
        {
            let raw = library.get(heap).as_ref();
            assert_edges!(
                "ForeignLibrary",
                raw,
                [raw.header.map, raw.handle, raw.path]
            );
        }

        {
            let raw = cvalue.get(heap).as_ref();
            assert_edges!(
                "CValue",
                raw,
                [
                    raw.base.header.map,
                    raw.base.slots,
                    raw.base.elements,
                    raw.ty,
                    raw.storage,
                    raw.library,
                    raw.callable,
                ]
            );
        }

        let _ = undefined;
    });
}
