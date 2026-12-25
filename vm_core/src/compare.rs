use crate::{Float, Heap, Smi, StringRef, Tuple, Value, WellKnown};

pub struct Compare;

impl Compare {
    /// Inline fast path for `==` / `===` when at least one operand is not a Smi:
    /// handles `null`/`undefined` and JS objects without allocation or coercion.
    #[inline(always)]
    pub fn try_fast_eq(
        heap: &Heap,
        roots: &WellKnown,
        lhs: Value<'_>,
        rhs: Value<'_>,
        strict: bool,
    ) -> Option<bool> {
        let null = roots.null.get_value(heap);
        let undef = roots.undefined.get_value(heap);
        let lhs_null = lhs == null || lhs == undef;
        let rhs_null = rhs == null || rhs == undef;
        if lhs_null || rhs_null {
            return Some(if strict {
                lhs == rhs
            } else {
                lhs_null && rhs_null
            });
        }
        if lhs.is_object(heap) && (lhs == rhs || strict || rhs.is_object(heap)) {
            return Some(lhs == rhs);
        }
        None
    }

    pub fn is_object_operand(heap: &Heap, v: Value<'_>) -> bool {
        !v.is_primitive(heap)
    }

    pub fn strict_equal<'h>(heap: &'h Heap, x: Value<'h>, y: Value<'h>) -> bool {
        let x_num = x.is_smi() || x.cast::<Float>(heap).is_some();
        let y_num = y.is_smi() || y.cast::<Float>(heap).is_some();
        if x_num || y_num {
            if !x_num || !y_num {
                return false;
            }
            let number_value = |v: Value<'_>| match v.cast::<Float>(heap) {
                Some(f) => f.value,
                None => v.to_i64().unwrap() as f64,
            };
            let a = number_value(x);
            let b = number_value(y);
            if a.is_nan() || b.is_nan() {
                return false;
            }
            return a == b;
        }
        if x == y {
            return true;
        }
        if let (Some(sx), Some(sy)) = (StringRef::try_from(heap, x), StringRef::try_from(heap, y)) {
            return sx.content_eq(heap, sy);
        }
        if let (Some(tx), Some(ty)) = (x.cast::<Tuple>(heap), y.cast::<Tuple>(heap)) {
            if tx.len() != ty.len() {
                return false;
            }
            for i in 0..tx.len() {
                if !Self::strict_equal(heap, tx.at(heap, i), ty.at(heap, i)) {
                    return false;
                }
            }
            return true;
        }
        false
    }

    /// ES IsLooselyEqual (==) for primitives.
    pub fn equal<'h>(heap: &'h Heap, roots: &WellKnown, x: Value<'h>, y: Value<'h>) -> bool {
        let known = roots;
        if Self::strict_equal(heap, x, y) {
            return true;
        }
        let nullish = |v: Value<'_>| v == known.null.get(heap) || v == known.undefined.get(heap);
        if nullish(x) && nullish(y) {
            return true;
        }
        let is_bool =
            |v: Value<'_>| v == known.true_object.get(heap) || v == known.false_object.get(heap);
        let is_str = |v: Value<'_>| StringRef::try_from(heap, v).is_some();
        let is_number = |v: Value<'_>| v.is_smi() || v.cast::<Float>(heap).is_some();
        if is_number(x) && is_str(y) {
            return x.to_number(heap).unwrap() == y.to_number(heap).unwrap();
        }
        if is_str(x) && is_number(y) {
            return x.to_number(heap).unwrap() == y.to_number(heap).unwrap();
        }
        if is_bool(x) {
            let n = Smi::new(if x == known.true_object.get(heap) {
                1
            } else {
                0
            })
            .into_value();
            return Self::equal(heap, roots, n, y);
        }

        if is_bool(y) {
            let n = Smi::new(if y == known.true_object.get(heap) {
                1
            } else {
                0
            })
            .into_value();
            return Self::equal(heap, roots, x, n);
        }

        let is_object =
            |v: Value<'_>| !v.is_smi() && !is_bool(v) && !nullish(v) && !is_str(v) && !is_number(v);
        if is_object(x) || is_object(y) {
            return false;
        }
        false
    }

    /// Relational comparison for two string values: UTF-16 code-unit
    /// order (ES 7.2.13 IsLessThan), encoding-agnostic.
    fn string_cmp<'h>(heap: &'h Heap, x: Value<'h>, y: Value<'h>) -> Option<core::cmp::Ordering> {
        let sx = StringRef::try_from(heap, x)?;
        let sy = StringRef::try_from(heap, y)?;
        Some(sx.cmp(heap, sy))
    }

    pub fn less_than<'h>(heap: &'h Heap, x: Value<'h>, y: Value<'h>) -> Option<bool> {
        if let Some(ord) = Self::string_cmp(heap, x, y) {
            return Some(ord == core::cmp::Ordering::Less);
        }
        let a = x.to_number(heap)?;
        let b = y.to_number(heap)?;
        Some(a < b)
    }

    pub fn less_than_or_equal<'h>(heap: &'h Heap, x: Value<'h>, y: Value<'h>) -> Option<bool> {
        if let Some(ord) = Self::string_cmp(heap, x, y) {
            return Some(ord != core::cmp::Ordering::Greater);
        }
        let a = x.to_number(heap)?;
        let b = y.to_number(heap)?;
        Some(a <= b)
    }

    pub fn greater_than<'h>(heap: &'h Heap, x: Value<'h>, y: Value<'h>) -> Option<bool> {
        if let Some(ord) = Self::string_cmp(heap, x, y) {
            return Some(ord == core::cmp::Ordering::Greater);
        }
        let a = x.to_number(heap)?;
        let b = y.to_number(heap)?;
        Some(a > b)
    }

    pub fn greater_than_or_equal<'h>(heap: &'h Heap, x: Value<'h>, y: Value<'h>) -> Option<bool> {
        if let Some(ord) = Self::string_cmp(heap, x, y) {
            return Some(ord != core::cmp::Ordering::Less);
        }
        let a = x.to_number(heap)?;
        let b = y.to_number(heap)?;
        Some(a >= b)
    }

    /// ES SameValue (Object.is): NaN equals NaN, +0 != -0.
    pub fn same_value<'h>(heap: &'h Heap, x: Value<'h>, y: Value<'h>) -> bool {
        let x_num = x.is_smi() || x.cast::<Float>(heap).is_some();
        let y_num = y.is_smi() || y.cast::<Float>(heap).is_some();
        if x_num && y_num {
            let a = x.as_number(heap).unwrap();
            let b = y.as_number(heap).unwrap();
            if a.is_nan() && b.is_nan() {
                return true;
            }
            if a == 0.0 && b == 0.0 {
                return a.is_sign_positive() == b.is_sign_positive();
            }
            return a == b;
        }
        Self::strict_equal(heap, x, y)
    }

    /// ES SameValueZero: NaN equals NaN, +0 == -0.
    pub fn same_value_zero<'h>(heap: &'h Heap, x: Value<'h>, y: Value<'h>) -> bool {
        if let (Some(a), Some(b)) = (x.as_number(heap), y.as_number(heap))
            && a.is_nan()
            && b.is_nan()
        {
            return true;
        }
        Self::strict_equal(heap, x, y)
    }
}
