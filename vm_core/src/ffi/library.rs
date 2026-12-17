use crate::ffi::{FfiError, FfiPlatform, FfiResult, FfiState, TypeId};
use crate::{
    CValue, CValueFlags, CValueInit, ForeignLibrary, ForeignLibraryInit, Handle, HandleScope, Heap,
    TypeInfo, VM,
};

impl FfiState {
    /// Load a shared library, or the current process when `path` is `None`.
    pub fn open_library<'s>(
        &self,
        vm: &VM,
        heap: &mut Heap,
        scope: &'s HandleScope<'_>,
        path: Option<&str>,
    ) -> FfiResult<Handle<'s, ForeignLibrary>> {
        let address = FfiPlatform::open(path)? as *mut u8;
        let void = heap
            .known()
            .ffi_types
            .get(heap, TypeId::VOID)
            .expect("C FFI builtins are installed during VM setup");
        let void = scope.handle(void);
        let handle = heap.alloc_handle(
            scope,
            CValueInit {
                ty: void,
                map: None,
                address,
                flags: CValueFlags::NONE,
                storage: None,
                library: None,
                callable: None,
            },
        );
        let path = vm.interner().intern_str(heap, scope, path.unwrap_or(""));
        Ok(heap.alloc_handle(scope, ForeignLibraryInit { handle, path }))
    }

    /// Unload a library. Idempotent.
    pub fn close_library(&self, heap: &Heap, library: &Handle<ForeignLibrary>) -> FfiResult<()> {
        let library = library.get(heap);
        let handle = library.handle(heap);
        if handle.is_dead() {
            return Ok(());
        }
        FfiPlatform::close(handle.address() as usize)?;
        handle.kill(heap);
        Ok(())
    }

    /// Resolve `name` in `library` as a value of the pointer type `ty`.
    ///
    /// `ty` must be a pointer type: `dlsym` returns an untyped address and the
    /// caller supplies the interpretation.
    pub fn library_symbol<'s>(
        &self,
        heap: &mut Heap,
        scope: &'s HandleScope<'_>,
        library: &Handle<ForeignLibrary>,
        name: &str,
        ty: &Handle<TypeInfo>,
    ) -> FfiResult<Handle<'s, CValue>> {
        let lookup = {
            let library = library.get(heap);
            if !library.is_live(heap) {
                return Err(FfiError::LibraryClosed);
            }
            library.handle(heap).address() as usize
        };
        let address = FfiPlatform::symbol(lookup, name)? as *mut u8;
        // `ty` describes the pointer; the value is what it points at.
        let pointee = ty.get(heap).pointee(heap);
        let ty = match pointee {
            Some(pointee) => scope.handle(pointee),
            None => ty.clone(),
        };
        let map = ty.get(heap).value_map(heap).map(|map| scope.handle(map));
        let value = heap.alloc_handle(
            scope,
            CValueInit {
                ty: ty.clone(),
                map,
                address,
                flags: CValueFlags::POINTER,
                storage: None,
                library: None,
                callable: None,
            },
        );
        value.get(heap).set_library(heap, library.get(heap));
        Ok(value)
    }
}
