use mark_sweep::{MarkSweep, MarkSweepConfig};
use vm::{DefaultInterpreter, RawValue, STRONG_PTR, Smi, Thread, VM, Value, WEAK_PTR};

fn test_vm() -> Thread {
    VM::new::<MarkSweep, DefaultInterpreter>(MarkSweepConfig::default())
        .unwrap()
        .attach()
}

mod value {
    use super::*;

    #[test]
    fn bits_roundtrip() {
        for bits in [0, 1, 2, 3, u64::MAX] {
            assert_eq!(RawValue::from_bits(bits).to_bits(), bits);
        }
    }

    #[test]
    fn raw_addr_clears_tag_bits() {
        assert_eq!(RawValue::from_bits(0x1000).raw_addr(), 0x1000);
        assert_eq!(RawValue::from_bits(0x1001).raw_addr(), 0x1000);
        assert_eq!(RawValue::from_bits(0x1002).raw_addr(), 0x1000);
        assert_eq!(RawValue::from_bits(0x1003).raw_addr(), 0x1000);
    }

    #[test]
    fn classification_of_smi() {
        let v = Smi::new(42).encode();
        assert!(v.is_smi());
        assert!(!v.is_ptr());
        assert!(!v.is_strong_ptr());
        assert!(!v.is_weak_ptr());
    }
}

mod smi {
    use super::*;

    #[test]
    fn range_bounds_are_inclusive() {
        assert!(Smi::in_range(Smi::MAX));
        assert!(Smi::in_range(Smi::MIN));
        assert!(!Smi::in_range(Smi::MAX + 1));
        assert!(!Smi::in_range(Smi::MIN - 1));
    }

    #[test]
    fn min_is_negative_of_max_plus_one() {
        // Two's-complement range: exactly one more negative than positive.
        assert_eq!(Smi::MIN, -Smi::MAX - 1);
    }

    #[test]
    fn encode_decode_roundtrip() {
        for n in [0, 1, -1, 42, -42, Smi::MAX, Smi::MIN] {
            let smi = Smi::new(n);
            let decoded = Smi::decode(smi.encode()).unwrap();
            assert_eq!(decoded, smi);
            assert_eq!(decoded.value(), n);
        }
    }

    #[test]
    fn decode_rejects_pointers() {
        let (strong, weak) = (
            RawValue::from_bits(0x1000 | STRONG_PTR),
            RawValue::from_bits(0x1000 | WEAK_PTR),
        );
        assert_eq!(Smi::decode(strong), None);
        assert_eq!(Smi::decode(weak), None);
    }
}

mod debug {
    use super::*;

    #[test]
    fn value_formats_smi() {
        assert_eq!(format!("{:?}", Smi::new(-7).encode()), "RawValue(Smi(-7))");
        assert_eq!(format!("{:?}", Smi::new(0).encode()), "RawValue(Smi(0))");
    }

    #[test]
    fn value_formats_pointers() {
        let (strong, weak) = (
            RawValue::from_bits(0x1000 | STRONG_PTR),
            RawValue::from_bits(0x1000 | WEAK_PTR),
        );
        assert_eq!(format!("{:?}", strong), "RawValue(Strong(0x1000))");
        assert_eq!(format!("{:?}", weak), "RawValue(Weak(0x1000))");
    }

    #[test]
    fn smi_formats_inner_value() {
        assert_eq!(format!("{:?}", Smi::new(42)), "Smi(42)");
    }
}

mod tagged {
    use super::*;

    #[test]
    fn from_smi_roundtrip() {
        let smi = Smi::new(-3);
        let value = smi.into_value();

        assert!(value.is_smi());
        assert!(!value.is_ptr());
        assert_eq!(Smi::decode(value.raw()), Some(smi));
    }

    #[test]
    fn heap_object_classification() {
        let mut thread = test_vm();
        thread.handle_scope(|vm, heap, _, scope| {
            let interned = vm.interner().intern_str(heap, &scope, "x");
            let obj = interned.get(heap);
            let val = obj.erase();

            assert!(val.is_ptr());
            assert!(val.is_strong_ptr());
            assert!(!val.is_smi());
            assert_eq!(val.raw(), obj.raw());
        });
    }

    #[test]
    fn maybe_weak_roundtrip() {
        let mut thread = test_vm();
        thread.handle_scope(|vm, heap, _, scope| {
            let interned = vm.interner().intern_str(heap, &scope, "x");
            let strong = interned.get(heap);

            let weak = strong.as_weak();
            assert!(weak.raw().is_weak_ptr());
            assert!(!weak.raw().is_strong_ptr());
            assert_eq!(weak.raw().raw_addr(), strong.raw().raw_addr());
            assert_eq!(weak.as_strong().unwrap().raw(), strong.raw());

            let maybe = strong.as_maybe_weak();
            assert!(!maybe.is_cleared());
            assert_eq!(maybe.as_strong().unwrap().raw(), strong.raw());
            assert_eq!(maybe.raw(), strong.raw());
        });
    }

    #[test]
    fn erase_and_into_preserve_bits() {
        let smi = Smi::new(7);
        let value = Value::from(smi);

        let erased: RawValue = value.raw();
        assert_eq!(erased, smi.encode());
        assert!(erased.is_smi());
    }

    #[test]
    fn ptr_eq_compares_bits() {
        let a = Smi::new(1).into_value();
        let b = Smi::new(1).into_value();
        let c = Smi::new(2).into_value();

        assert!(a.ptr_eq(b));
        assert!(!a.ptr_eq(c));
    }

    #[test]
    fn debug_formats_value() {
        let value = Smi::new(3).into_value();
        let s = format!("{:?}", value);

        assert!(s.contains("Smi(3)"));
    }
}
