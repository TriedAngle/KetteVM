use crate::ffi::memory::{copy_in, copy_out};
use crate::ffi::{CallPlan, FfiError, FfiResult, TypeId, TypeKind};
use crate::objects::CustomCallable;
use crate::{
    AtomicGcSlot, CallTarget, CallableInfoObject, DenseString, EdgeVisitable, FixedArray,
    FixedByteArray, GcAlloc, GcObject, GcSlot, Handle, Header, Heap, HeapRef, Map, Object,
    ObjectVtable, Smi, StringData, Visitor,
};
use core::alloc::Layout;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CValueFlags(u8);

impl CValueFlags {
    pub const NONE: Self = Self(0);
    /// The value owns its external storage and must be freed.
    pub const OWNED: Self = Self(1);
    /// The value was freed.
    pub const DEAD: Self = Self(2);
    /// The value came from a pointer-typed expression, not from storage.
    pub const POINTER: Self = Self(4);

    pub const fn from_bits(bits: u8) -> Self {
        Self(bits)
    }

    pub const fn bits(self) -> u8 {
        self.0
    }

    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    pub const fn without(self, other: Self) -> Self {
        Self(self.0 & !other.0)
    }

    pub const fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }
}

pub struct CValueInit<'a> {
    /// The C type of the bytes this value points at.
    pub ty: Handle<'a, TypeInfo>,
    /// Field accessor map; `None` uses the base `CValue` map.
    pub map: Option<Handle<'a, Map>>,
    pub address: *mut u8,
    pub flags: CValueFlags,
    /// Heap storage that owns the bytes (`FixedByteArray`), when it exists.
    pub storage: Option<Handle<'a, FixedByteArray>>,
    /// The library the address belongs to, when it came from one.
    pub library: Option<Handle<'a, ForeignLibrary>>,
    /// Callable metadata; only function values have it.
    pub callable: Option<Handle<'a, CallableInfoObject>>,
}

/// A typed view over C memory.
///
/// `address` is the absolute address of this view, so `base` needs no
/// offsetting. Bytes are either external (`malloc`'d by the VM or owned by the
/// C side) or owned by the VM heap, in which case `storage` keeps them alive.
#[repr(C)]
pub struct CValue {
    pub base: Object,

    pub ty: GcSlot<TypeInfo>,
    pub address: Smi,
    pub flags: GcSlot<Smi>,
    pub storage: GcSlot<Option<FixedByteArray>>,
    pub library: GcSlot<Option<ForeignLibrary>>,
    pub callable: GcSlot<Option<CallableInfoObject>>,
}

impl CValue {
    pub fn c_type<'a>(&self, heap: &'a Heap) -> HeapRef<'a, TypeInfo> {
        self.ty.get(heap)
    }

    pub fn address(&self) -> *mut u8 {
        self.address.value() as usize as *mut u8
    }

    pub fn flags(&self) -> CValueFlags {
        CValueFlags::from_bits(self.flags.to_smi_unchecked().value() as u8)
    }

    pub fn set_flags(&self, _heap: &Heap, flags: CValueFlags) {
        self.flags.set_smi(Smi::new(flags.bits() as i64));
    }

    pub fn is_null(&self) -> bool {
        self.address().is_null()
    }

    pub fn is_dead(&self) -> bool {
        self.flags().contains(CValueFlags::DEAD)
    }

    pub fn is_live(&self) -> bool {
        !self.is_dead()
    }

    pub fn is_owned(&self) -> bool {
        self.flags().contains(CValueFlags::OWNED)
    }

    /// Whether the value came from a pointer-typed expression.
    pub fn is_pointer(&self) -> bool {
        self.flags().contains(CValueFlags::POINTER)
    }

    /// Mark the value dead; its address is no longer usable.
    pub fn kill(&self, heap: &Heap) {
        let flags = self.flags().union(CValueFlags::DEAD);
        self.set_flags(heap, flags);
    }

    pub fn storage<'a>(&self, heap: &'a Heap) -> Option<HeapRef<'a, FixedByteArray>> {
        self.storage.get(heap)
    }

    pub fn library<'a>(&self, heap: &'a Heap) -> Option<HeapRef<'a, ForeignLibrary>> {
        self.library.get(heap)
    }

    pub fn set_library(&self, heap: &Heap, library: HeapRef<'_, ForeignLibrary>) {
        self.library.set(heap, self, Some(library));
    }

    /// Callable metadata; only function values have it.
    pub fn callable<'a>(&self, heap: &'a Heap) -> Option<HeapRef<'a, CallableInfoObject>> {
        self.callable.get(heap)
    }

    /// Bytes available from [`Self::base`]; unbounded without heap storage.
    pub fn remaining(&self, heap: &Heap) -> usize {
        match self.storage(heap) {
            Some(storage) => storage.len().saturating_sub(
                (self.address() as usize).saturating_sub(storage.as_ptr() as usize),
            ),
            None => usize::MAX,
        }
    }

    pub fn base(&self, heap: &Heap) -> FfiResult<*mut u8> {
        self.check_live(heap)?;
        Ok(self.address())
    }
}

impl CustomCallable for CValue {
    fn call_target<'h>(this: HeapRef<'h, Self>, heap: &'h Heap) -> Option<CallTarget<'h>> {
        this.callable(heap)
            .and_then(|info| info.native_index(heap))
            .map(CallTarget::Native)
    }

    fn callable_info<'h>(
        this: HeapRef<'h, Self>,
        heap: &'h Heap,
    ) -> Option<HeapRef<'h, CallableInfoObject>> {
        this.callable(heap)
    }
}

static C_VALUE_VTABLE: ObjectVtable =
    ObjectVtable::new::<CValue>("CValue", Some(Layout::new::<CValue>()))
        .with_custom_callable::<CValue>();

unsafe impl GcObject for CValue {
    #[inline(always)]
    fn matches_map(map: &Map) -> bool {
        core::ptr::eq(map.vtable(), &C_VALUE_VTABLE)
    }

    fn header(&self) -> &Header {
        &self.base.header
    }
}

impl GcAlloc for CValue {
    type Init<'a> = CValueInit<'a>;
    const VTABLE: &'static ObjectVtable = &C_VALUE_VTABLE;

    fn layout_for(_config: &Self::Init<'_>) -> Layout {
        Layout::new::<Self>()
    }

    fn init(&mut self, heap: &Heap, config: &Self::Init<'_>) {
        let map = match &config.map {
            Some(map) => map.get(heap),
            None => heap.known().c_value_map.get(heap),
        };
        let empty = heap.known().empty_fixed_array.get(heap);
        self.base.init_raw(heap, map, empty, empty, 0);
        self.ty.set(heap, &*self, config.ty.get(heap));
        self.address = Smi::new(config.address as usize as i64);
        self.flags.set_smi(Smi::new(config.flags.bits() as i64));
        self.storage
            .set(heap, &*self, config.storage.map(|s| s.get(heap)));
        self.library
            .set(heap, &*self, config.library.map(|l| l.get(heap)));
        self.callable
            .set(heap, &*self, config.callable.map(|c| c.get(heap)));
    }

    fn layout(&self) -> Layout {
        Layout::new::<Self>()
    }
}

impl EdgeVisitable for CValue {
    fn visit_edges(&self, visitor: &mut dyn Visitor) {
        self.base.visit_edges(visitor);
        visitor.visit(self.ty.as_raw());
        visitor.visit(self.storage.as_raw());
        visitor.visit(self.library.as_raw());
        visitor.visit(self.callable.as_raw());
    }
}

pub struct ForeignLibraryInit<'a> {
    pub handle: Handle<'a, CValue>,
    pub path: Handle<'a, DenseString>,
}

#[repr(C)]
pub struct ForeignLibrary {
    pub header: Header,
    pub handle: GcSlot<CValue>,
    pub path: GcSlot<DenseString>,
}

impl ForeignLibrary {
    pub fn handle<'a>(&self, heap: &'a Heap) -> HeapRef<'a, CValue> {
        self.handle.get(heap)
    }

    pub fn path<'a>(&self, heap: &'a Heap) -> HeapRef<'a, DenseString> {
        self.path.get(heap)
    }

    pub fn is_live(&self, heap: &Heap) -> bool {
        self.handle(heap).is_live()
    }
}

static FOREIGN_LIBRARY_VTABLE: ObjectVtable =
    ObjectVtable::new::<ForeignLibrary>("ForeignLibrary", Some(Layout::new::<ForeignLibrary>()));

unsafe impl GcObject for ForeignLibrary {
    #[inline(always)]
    fn matches_map(map: &Map) -> bool {
        core::ptr::eq(map.vtable(), &FOREIGN_LIBRARY_VTABLE)
    }

    fn header(&self) -> &Header {
        &self.header
    }
}

impl GcAlloc for ForeignLibrary {
    type Init<'a> = ForeignLibraryInit<'a>;
    const VTABLE: &'static ObjectVtable = &FOREIGN_LIBRARY_VTABLE;

    fn layout_for(_config: &Self::Init<'_>) -> Layout {
        Layout::new::<Self>()
    }

    fn init(&mut self, heap: &Heap, config: &Self::Init<'_>) {
        self.header
            .map
            .set(heap, &*self, heap.known().foreign_library_map.get(heap));
        self.handle.set(heap, &*self, config.handle.get(heap));
        self.path.set(heap, &*self, config.path.get(heap));
    }

    fn layout(&self) -> Layout {
        Layout::new::<Self>()
    }
}

impl EdgeVisitable for ForeignLibrary {
    fn visit_edges(&self, visitor: &mut dyn Visitor) {
        visitor.visit_atomic(self.header.map.as_raw());
        visitor.visit(self.handle.as_raw());
        visitor.visit(self.path.as_raw());
    }
}

/// `flags` bit: the function type accepts extra arguments.
pub const FLAG_VARIADIC: u32 = 1 << 0;

pub struct TypeInfoInit<'a> {
    pub kind: TypeKind,
    pub id: TypeId,
    pub size: usize,
    pub align: usize,
    pub flags: u32,
    pub name: Option<Handle<'a, DenseString>>,
    pub pointee: Option<Handle<'a, TypeInfo>>,
    pub element: Option<Handle<'a, TypeInfo>>,
    pub len: usize,
    pub fields: Option<Handle<'a, FixedArray>>,
    pub params: Option<Handle<'a, FixedArray<TypeInfo>>>,
    pub result: Option<Handle<'a, TypeInfo>>,
    /// Leaked `*const CallPlan` for function types.
    pub cif: usize,
}

#[repr(C)]
pub struct TypeInfo {
    pub header: Header,
    pub kind: Smi,
    pub id: Smi,
    pub size: Smi,
    pub align: Smi,
    pub flags: Smi,
    pub cif: Smi,

    pub name: GcSlot<Option<DenseString>>,
    pub pointee: GcSlot<Option<TypeInfo>>,
    pub element: GcSlot<Option<TypeInfo>>,
    pub len: Smi,
    pub fields: GcSlot<Option<FixedArray>>,
    pub params: GcSlot<Option<FixedArray<TypeInfo>>>,
    pub result: GcSlot<Option<TypeInfo>>,
    /// Per-type map for struct/union CValue field accessors.
    pub value_map: AtomicGcSlot<Option<Map>>,
}

/// Iterator over `(name, type)` field pairs. Field storage is
/// `[name, type, offset]` triples; the offset is not exposed here.
pub struct TypeFields<'a> {
    fields: Option<HeapRef<'a, FixedArray>>,
    index: usize,
    heap: &'a Heap,
}

impl<'a> Iterator for TypeFields<'a> {
    type Item = (Option<HeapRef<'a, DenseString>>, HeapRef<'a, TypeInfo>);

    fn next(&mut self) -> Option<Self::Item> {
        let fields = self.fields?;
        loop {
            let index = self.index;
            if index + 2 >= fields.len() {
                return None;
            }
            self.index = index + 3;
            let name = fields.at(self.heap, index).get_as::<DenseString>(self.heap);
            if let Some(ty) = fields
                .at(self.heap, index + 1)
                .get_as::<TypeInfo>(self.heap)
            {
                return Some((name, ty));
            }
        }
    }
}

impl TypeInfo {
    pub fn kind(&self) -> TypeKind {
        TypeKind::from_u8(self.kind.value() as u8)
    }

    pub fn id(&self) -> TypeId {
        TypeId::from_i64(self.id.value())
    }

    pub fn size(&self) -> usize {
        self.size.value() as usize
    }

    pub fn align(&self) -> usize {
        self.align.value() as usize
    }

    pub fn flags(&self) -> u32 {
        self.flags.value() as u32
    }

    pub fn object_layout(&self) -> Option<Layout> {
        if self.kind() == TypeKind::Function {
            return None;
        }
        Layout::from_size_align(self.size(), self.align()).ok()
    }

    pub fn is_object(&self) -> bool {
        self.kind() != TypeKind::Function
    }

    pub fn name<'a>(&self, heap: &'a Heap) -> Option<HeapRef<'a, DenseString>> {
        self.name.get(heap)
    }

    pub fn pointee<'a>(&self, heap: &'a Heap) -> Option<HeapRef<'a, TypeInfo>> {
        self.pointee.get(heap)
    }

    pub fn element<'a>(&self, heap: &'a Heap) -> Option<HeapRef<'a, TypeInfo>> {
        self.element.get(heap)
    }

    pub fn len(&self) -> usize {
        self.len.value() as usize
    }

    pub fn fields<'a>(&self, heap: &'a Heap) -> Option<HeapRef<'a, FixedArray>> {
        self.fields.get(heap)
    }

    pub fn field_types<'a>(&self, heap: &'a Heap) -> TypeFields<'a> {
        TypeFields {
            fields: self.fields.get(heap),
            index: 0,
            heap,
        }
    }

    pub fn params<'a>(&self, heap: &'a Heap) -> Option<HeapRef<'a, FixedArray<TypeInfo>>> {
        self.params.get(heap)
    }

    pub fn result<'a>(&self, heap: &'a Heap) -> Option<HeapRef<'a, TypeInfo>> {
        self.result.get(heap)
    }

    pub fn value_map<'a>(&self, heap: &'a Heap) -> Option<HeapRef<'a, Map>> {
        self.value_map.get(heap)
    }

    pub fn set_value_map(&self, heap: &Heap, map: HeapRef<'_, Map>) {
        self.value_map.set(heap, self, Some(map));
    }

    pub fn plan(&self) -> &'static CallPlan {
        let ptr = self.cif.value() as usize;
        debug_assert!(ptr != 0, "function type without a call plan");
        unsafe { &*(ptr as *const CallPlan) }
    }

    pub fn field<'a>(&self, heap: &'a Heap, name: &str) -> Option<(HeapRef<'a, TypeInfo>, usize)> {
        let fields = self.fields(heap)?;
        let mut index = 0;
        while index + 2 < fields.len() {
            let matches = fields
                .at(heap, index)
                .get_as::<DenseString>(heap)
                .is_some_and(|field| name_matches(&field, heap, name));
            if matches {
                let ty = fields
                    .at(heap, index + 1)
                    .get_as::<TypeInfo>(heap)
                    .expect("field type slot");
                let offset = fields.at(heap, index + 2).to_i64().unwrap_or(0) as usize;
                return Some((ty, offset));
            }
            index += 3;
        }
        None
    }

    pub fn field_names(&self, heap: &Heap) -> Vec<Option<String>> {
        self.field_types(heap)
            .map(|(name, _)| name.map(|name| name.to_rust_string(heap)))
            .collect()
    }
}

fn name_matches(name: &DenseString, heap: &Heap, target: &str) -> bool {
    let data = name.data(heap);
    if target.is_ascii() {
        data == StringData::Latin1(target.as_bytes())
    } else {
        data.to_rust_string() == target
    }
}

static TYPE_INFO_VTABLE: ObjectVtable =
    ObjectVtable::new::<TypeInfo>("TypeInfo", Some(Layout::new::<TypeInfo>()));

unsafe impl GcObject for TypeInfo {
    #[inline(always)]
    fn matches_map(map: &Map) -> bool {
        core::ptr::eq(map.vtable(), &TYPE_INFO_VTABLE)
    }

    fn header(&self) -> &Header {
        &self.header
    }
}

impl GcAlloc for TypeInfo {
    type Init<'a> = TypeInfoInit<'a>;
    const VTABLE: &'static ObjectVtable = &TYPE_INFO_VTABLE;

    fn layout_for(_config: &Self::Init<'_>) -> Layout {
        Layout::new::<Self>()
    }

    fn init(&mut self, heap: &Heap, config: &Self::Init<'_>) {
        self.header
            .map
            .init_value(heap.known().c_type_map.get(heap));
        self.kind = Smi::new(config.kind as i64);
        self.id = Smi::new(config.id.as_i64());
        self.size = Smi::new(config.size as i64);
        self.align = Smi::new(config.align as i64);
        self.flags = Smi::new(config.flags as i64);
        self.cif = Smi::new(config.cif as i64);
        self.len = Smi::new(config.len as i64);

        self.name
            .set(heap, &*self, config.name.map(|n| n.get(heap)));
        self.pointee
            .set(heap, &*self, config.pointee.map(|p| p.get(heap)));
        self.element
            .set(heap, &*self, config.element.map(|e| e.get(heap)));
        self.fields
            .set(heap, &*self, config.fields.map(|f| f.get(heap)));
        self.params
            .set(heap, &*self, config.params.map(|p| p.get(heap)));
        self.result
            .set(heap, &*self, config.result.map(|r| r.get(heap)));
        self.value_map.clear(heap);
    }

    fn layout(&self) -> Layout {
        Layout::new::<Self>()
    }
}

impl EdgeVisitable for TypeInfo {
    fn visit_edges(&self, visitor: &mut dyn Visitor) {
        visitor.visit_atomic(self.header.map.as_raw());
        visitor.visit(self.name.as_raw());
        visitor.visit(self.pointee.as_raw());
        visitor.visit(self.element.as_raw());
        visitor.visit(self.fields.as_raw());
        visitor.visit(self.params.as_raw());
        visitor.visit(self.result.as_raw());
        visitor.visit_atomic(self.value_map.as_raw());
    }
}

impl CValue {
    /// A dead value is never usable; a live null value is not
    /// dereferenceable; a value whose library was closed is dead.
    pub fn check_live(&self, heap: &Heap) -> FfiResult<()> {
        if self.is_dead() {
            return Err(FfiError::DeadPointer);
        }
        if self.is_null() {
            return Err(FfiError::NullPointer);
        }
        if let Some(library) = self.library(heap)
            && !library.is_live(heap)
        {
            return Err(FfiError::LibraryClosed);
        }
        Ok(())
    }
}

macro_rules! scalar_accessors {
    ($($read:ident, $write:ident: $ty:ty, $size:literal;)*) => {
        impl CValue {
            $(
                pub fn $read(&self, heap: &Heap) -> FfiResult<$ty> {
                    self.check_live(heap)?;
                    let mut bytes = [0u8; $size];
                    copy_out(self.address(), &mut bytes);
                    Ok(<$ty>::from_ne_bytes(bytes))
                }

                pub fn $write(&self, heap: &Heap, value: $ty) -> FfiResult<()> {
                    self.check_live(heap)?;
                    copy_in(self.address(), &value.to_ne_bytes());
                    Ok(())
                }
            )*
        }
    };
}

scalar_accessors! {
    read_i8, write_i8: i8, 1;
    read_u8, write_u8: u8, 1;
    read_i16, write_i16: i16, 2;
    read_u16, write_u16: u16, 2;
    read_i32, write_i32: i32, 4;
    read_u32, write_u32: u32, 4;
    read_i64, write_i64: i64, 8;
    read_u64, write_u64: u64, 8;
    read_f32, write_f32: f32, 4;
    read_f64, write_f64: f64, 8;
}
