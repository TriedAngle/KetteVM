use vm_core::{
    Alloc, CloneError, Cloner, CustomClone, Dynamic, GcInit, GcSlot, Handle, HandleScope, Header,
    Heap, IdentityHash, Map, RefMode, RefTypes, Smi, gc_object,
};

#[gc_object(hash, clone)]
pub struct Range {
    pub header: Header,
    pub start: Smi,
    pub end: Smi,
    pub current: GcSlot<Smi>,
    pub inclusive: Smi,
    pub identity_hash: GcSlot<Smi>,
}

pub struct RangeInit<M: RefTypes> {
    pub map: M::Ref<Map>,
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
    fn identity_hash_slot(&self) -> &GcSlot<Smi> {
        &self.identity_hash
    }
}

impl CustomClone for Range {
    fn clone_deep<'s>(
        heap: &mut Heap,
        scope: &'s HandleScope<'_>,
        this: Handle<'_, Self>,
        _cloner: &mut Cloner<'s>,
    ) -> Result<Handle<'s, Dynamic>, CloneError> {
        let range = this.get(heap);
        let map = scope.handle(range.header.map(heap));
        let cloned = heap.alloc_handle(
            scope,
            RangeInit {
                map,
                start: range.start(),
                end: range.end(),
                current: range.current(),
                inclusive: range.inclusive(),
            },
        );
        Ok(cloned.erase())
    }
}

impl<M: RefTypes> GcInit<M> for RangeInit<M> {
    type Target = Range;

    fn init<'h, const YOUNG: bool>(self, dst: &mut Alloc<'_, Range>, heap: &'h Heap)
    where
        M: RefMode<'h>,
    {
        dst.header.map.init_value(M::get(self.map, heap));
        dst.start = Smi::new(self.start);
        dst.end = Smi::new(self.end);
        dst.current.set_smi(Smi::new(self.current));
        dst.inclusive = Smi::new(if self.inclusive { 1 } else { 0 });
        dst.identity_hash.set_smi(Smi::new(0));
    }
}
