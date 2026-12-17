use crate::{
    CValue, CValueFlags, CValueInit, FfiError, FfiPlatform, FfiResult, FfiState, ForeignLibrary,
    ForeignLibraryInit, TypeId, TypeInfo,
};
use vm_core::{Handle, HandleScope, Heap, VM};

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
        let void = scope.handle(self.builtin_type(heap, TypeId::VOID));
        let map = scope.handle(self.c_value_map(heap));
        let handle = heap.alloc_handle(
            scope,
            CValueInit {
                ty: void,
                map,
                address,
                flags: CValueFlags::NONE,
                storage: None,
                library: None,
                callable: None,
            },
        );
        let path = vm.interner().intern_str(heap, scope, path.unwrap_or(""));
        let lib_map = scope.handle(self.foreign_library_map(heap));
        Ok(heap.alloc_handle(
            scope,
            ForeignLibraryInit {
                map: lib_map,
                handle,
                path,
            },
        ))
    }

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

    /// Resolve `name` in `library` using pointer type `ty`.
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
        let map = scope.handle(
            ty.get(heap)
                .value_map(heap)
                .unwrap_or_else(|| self.c_value_map(heap)),
        );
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
