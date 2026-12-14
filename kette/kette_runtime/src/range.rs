use core::alloc::Layout;
use vm_core::{
    AtomicGcSlot, EdgeVisitable, GcAlloc, GcObject, GcSlot, Handle, Header, Heap, IdentityHash,
    Map, ObjectVtable, Smi, Visitor,
};

#[repr(C)]
pub struct Range {
    pub header: Header,
    pub start: Smi,
    pub end: Smi,
    pub current: GcSlot<Smi>,
    pub inclusive: Smi,
    pub identity_hash: AtomicGcSlot<Smi>,
}

pub struct RangeInit<'a> {
    pub map: Handle<'a, Map>,
    pub start: i64,
    pub end: i64,
    pub current: i64,
    pub inclusive: bool,
}

impl Range {
    pub fn start(&self) -> i64 {
        self.start.value()
    }

    pub fn end(&self) -> i64 {
        self.end.value()
    }

    pub fn current(&self) -> i64 {
        self.current.to_smi_unchecked().value()
    }

    pub fn inclusive(&self) -> bool {
        self.inclusive.value() != 0
    }

    pub fn step(&self) -> i64 {
        if self.start() <= self.end() { 1 } else { -1 }
    }

    pub fn has_next(&self) -> bool {
        let current = self.current();
        if self.step() > 0 {
            if self.inclusive() {
                current <= self.end()
            } else {
                current < self.end()
            }
        } else if self.inclusive() {
            current >= self.end()
        } else {
            current > self.end()
        }
    }

    pub fn next_value(&self, _heap: &Heap) -> i64 {
        let value = self.current();
        self.current
            .set_smi(Smi::new(value.saturating_add(self.step())));
        value
    }

    pub fn count(&self) -> i64 {
        let distance = (i128::from(self.end()) - i128::from(self.start())).abs();
        let count = if self.inclusive() {
            distance + 1
        } else {
            distance
        };
        count.min(i128::from(i64::MAX)) as i64
    }

    pub fn contains(&self, value: i64) -> bool {
        if self.step() > 0 {
            value >= self.start() && value < self.end() || self.inclusive() && value == self.end()
        } else {
            value <= self.start() && value > self.end() || self.inclusive() && value == self.end()
        }
    }
}

impl IdentityHash for Range {
    #[inline]
    fn identity_hash_slot(&self) -> &AtomicGcSlot<Smi> {
        &self.identity_hash
    }
}

static RANGE_VTABLE: ObjectVtable =
    ObjectVtable::leaf::<Range>("Range", Some(Layout::new::<Range>())).with_hash::<Range>();

unsafe impl GcObject for Range {
    #[inline(always)]
    fn matches_map(map: &Map) -> bool {
        core::ptr::eq(map.vtable(), &RANGE_VTABLE)
    }

    fn header(&self) -> &Header {
        &self.header
    }
}

impl GcAlloc for Range {
    type Init<'a> = RangeInit<'a>;
    const VTABLE: &'static ObjectVtable = &RANGE_VTABLE;

    fn layout_for(_config: &Self::Init<'_>) -> Layout {
        Layout::new::<Self>()
    }

    fn init(&mut self, heap: &Heap, config: &Self::Init<'_>) {
        self.header.map.init_value(config.map.get(heap));
        self.start = Smi::new(config.start);
        self.end = Smi::new(config.end);
        self.current.set_smi(Smi::new(config.current));
        self.inclusive = Smi::new(if config.inclusive { 1 } else { 0 });
        self.identity_hash.store_smi(Smi::new(0));
    }

    fn layout(&self) -> Layout {
        Layout::new::<Self>()
    }
}

impl EdgeVisitable for Range {
    fn visit_edges(&self, visitor: &mut dyn Visitor) {
        visitor.visit_atomic(self.header.map.as_raw());
    }
}
