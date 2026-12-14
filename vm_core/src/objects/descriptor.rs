//! ES property descriptors (`PropertyDescriptor`, `PartialDescriptor`, and
//! `ToPropertyDescriptor` / `FromPropertyDescriptor`).

use crate::{
    BaseObject, Convert, Dynamic, Handle, HandleScope, HandleSlice, Heap, Result, SlotFlags,
    SlotName, ThreadState, VM, VmError, bail,
};

#[derive(Debug, Copy, Clone)]
pub enum PropertyDescriptor<'s> {
    Data {
        value: Handle<'s, Dynamic>,
        writable: bool,
        enumerable: bool,
        configurable: bool,
    },
    Accessor {
        get: Handle<'s, Dynamic>,
        set: Handle<'s, Dynamic>,
        enumerable: bool,
        configurable: bool,
    },
}

impl<'s> PropertyDescriptor<'s> {
    pub const fn data(value: Handle<'s, Dynamic>) -> Self {
        Self::Data {
            value,
            writable: true,
            enumerable: true,
            configurable: true,
        }
    }

    pub const fn method(value: Handle<'s, Dynamic>) -> Self {
        Self::Data {
            value,
            writable: true,
            enumerable: false,
            configurable: true,
        }
    }

    pub const fn non_enumerable(value: Handle<'s, Dynamic>) -> Self {
        Self::Data {
            value,
            writable: false,
            enumerable: false,
            configurable: true,
        }
    }

    pub const fn from_flags(value: Handle<'s, Dynamic>, flags: SlotFlags) -> Self {
        Self::Data {
            value,
            writable: flags.is_writable(),
            enumerable: flags.is_enumerable(),
            configurable: flags.is_configurable(),
        }
    }

    pub const fn is_data_descriptor(&self) -> bool {
        matches!(self, Self::Data { .. })
    }

    pub const fn is_accessor_descriptor(&self) -> bool {
        matches!(self, Self::Accessor { .. })
    }

    pub const fn is_configurable(&self) -> bool {
        match self {
            Self::Data { configurable, .. } | Self::Accessor { configurable, .. } => *configurable,
        }
    }

    pub const fn is_enumerable(&self) -> bool {
        match self {
            Self::Data { enumerable, .. } | Self::Accessor { enumerable, .. } => *enumerable,
        }
    }

    pub const fn is_writable(&self) -> bool {
        matches!(self, Self::Data { writable: true, .. })
    }

    pub const fn flags(self) -> SlotFlags {
        match self {
            Self::Data {
                writable,
                enumerable,
                configurable,
                ..
            } => {
                let mut flags = SlotFlags::VALUE;
                if writable {
                    flags = flags.union(SlotFlags::WRITABLE);
                }
                if enumerable {
                    flags = flags.union(SlotFlags::ENUMERABLE);
                }
                if configurable {
                    flags = flags.union(SlotFlags::CONFIGURABLE);
                }
                flags
            }
            Self::Accessor {
                enumerable,
                configurable,
                ..
            } => {
                let mut flags = SlotFlags::ACCESSOR;
                if enumerable {
                    flags = flags.union(SlotFlags::ENUMERABLE);
                }
                if configurable {
                    flags = flags.union(SlotFlags::CONFIGURABLE);
                }
                flags
            }
        }
    }
}

#[derive(Debug, Default, Clone, Copy)]
pub struct PartialDescriptor<'s> {
    pub value: Option<Handle<'s, Dynamic>>,
    pub get: Option<Handle<'s, Dynamic>>,
    pub set: Option<Handle<'s, Dynamic>>,
    pub writable: Option<bool>,
    pub enumerable: Option<bool>,
    pub configurable: Option<bool>,
}

impl<'s> PartialDescriptor<'s> {
    pub fn value(value: Handle<'s, Dynamic>) -> Self {
        Self {
            value: Some(value),
            ..Self::default()
        }
    }

    pub fn data(value: Handle<'s, Dynamic>) -> Self {
        Self {
            value: Some(value),
            writable: Some(true),
            enumerable: Some(true),
            configurable: Some(true),
            ..Self::default()
        }
    }

    pub fn is_data_descriptor(&self) -> bool {
        self.value.is_some() || self.writable.is_some()
    }

    pub fn is_accessor_descriptor(&self) -> bool {
        self.get.is_some() || self.set.is_some()
    }

    pub fn is_generic_descriptor(&self) -> bool {
        !self.is_data_descriptor() && !self.is_accessor_descriptor()
    }

    pub fn complete_against(
        &self,
        undefined: Handle<'s, Dynamic>,
        current: Option<&PropertyDescriptor<'s>>,
    ) -> PropertyDescriptor<'s> {
        let accessor = self.is_accessor_descriptor()
            || !self.is_data_descriptor()
                && current.is_some_and(|c| matches!(c, PropertyDescriptor::Accessor { .. }));
        if accessor {
            let cur = match current {
                Some(PropertyDescriptor::Accessor { get, set, .. }) => (Some(*get), Some(*set)),
                _ => (None, None),
            };
            PropertyDescriptor::Accessor {
                get: self.get.or(cur.0).unwrap_or(undefined),
                set: self.set.or(cur.1).unwrap_or(undefined),
                enumerable: self
                    .enumerable
                    .or(current.map(PropertyDescriptor::is_enumerable))
                    .unwrap_or(false),
                configurable: self
                    .configurable
                    .or(current.map(PropertyDescriptor::is_configurable))
                    .unwrap_or(false),
            }
        } else {
            let (cur_value, cur_writable) = match current {
                Some(PropertyDescriptor::Data {
                    value, writable, ..
                }) => (Some(*value), Some(*writable)),
                _ => (None, None),
            };
            PropertyDescriptor::Data {
                value: self.value.or(cur_value).unwrap_or(undefined),
                writable: self.writable.or(cur_writable).unwrap_or(false),
                enumerable: self
                    .enumerable
                    .or(current.map(PropertyDescriptor::is_enumerable))
                    .unwrap_or(false),
                configurable: self
                    .configurable
                    .or(current.map(PropertyDescriptor::is_configurable))
                    .unwrap_or(false),
            }
        }
    }
}

impl<'s> From<&PropertyDescriptor<'s>> for PartialDescriptor<'s> {
    fn from(d: &PropertyDescriptor<'s>) -> Self {
        match *d {
            PropertyDescriptor::Data {
                value,
                writable,
                enumerable,
                configurable,
            } => Self {
                value: Some(value),
                get: None,
                set: None,
                writable: Some(writable),
                enumerable: Some(enumerable),
                configurable: Some(configurable),
            },
            PropertyDescriptor::Accessor {
                get,
                set,
                enumerable,
                configurable,
            } => Self {
                value: None,
                get: Some(get),
                set: Some(set),
                writable: None,
                enumerable: Some(enumerable),
                configurable: Some(configurable),
            },
        }
    }
}

impl BaseObject {
    pub fn to_property_descriptor<'s>(
        vm: &VM,
        heap: &mut Heap,
        state: &ThreadState,
        scope: &'s HandleScope<'_>,
        attrs: Handle<'_, Dynamic>,
    ) -> Result<PartialDescriptor<'s>> {
        if attrs.get(heap).is_primitive(heap) {
            bail!(heap, state, VmError::PropertyDescriptorNotObject);
        }
        let attrs = scope.handle(attrs.get(heap));
        let strings = &heap.known().strings;
        // ES 6.2.6.4 reads the fields in this exact order.
        let names: [Handle<'_, Dynamic>; 6] = [
            scope.handle(strings.enumerable.get(heap).erase()),
            scope.handle(strings.configurable.get(heap).erase()),
            scope.handle(strings.value.get(heap).erase()),
            scope.handle(strings.writable.get(heap).erase()),
            scope.handle(strings.get.get(heap).erase()),
            scope.handle(strings.set.get(heap).erase()),
        ];
        let mut read =
            |name: Handle<'_, Dynamic>| descriptor_field(vm, heap, state, scope, attrs, name);
        let enumerable = read(names[0])?;
        let configurable = read(names[1])?;
        let value = read(names[2])?;
        let writable = read(names[3])?;
        let get = read(names[4])?;
        let set = read(names[5])?;
        let undefined = heap.known().undefined.get(heap).erase();
        for half in [get, set] {
            if let Some(h) = half
                && !h.get(heap).ptr_eq(undefined)
                && !h.get(heap).is_callable(heap)
            {
                bail!(heap, state, VmError::AccessorNotCallable);
            }
        }
        if (get.is_some() || set.is_some()) && (value.is_some() || writable.is_some()) {
            bail!(heap, state, VmError::InvalidPropertyDescriptor);
        }
        Ok(PartialDescriptor {
            value,
            get,
            set,
            writable: writable.map(|v| v.get(heap).is_truthy(heap)),
            enumerable: enumerable.map(|v| v.get(heap).is_truthy(heap)),
            configurable: configurable.map(|v| v.get(heap).is_truthy(heap)),
        })
    }
}

fn descriptor_field<'s>(
    vm: &VM,
    heap: &mut Heap,
    state: &ThreadState,
    scope: &'s HandleScope<'_>,
    attrs: Handle<'_, Dynamic>,
    name: Handle<'_, Dynamic>,
) -> Result<Option<Handle<'s, Dynamic>>> {
    if !BaseObject::has_property(vm, heap, state, attrs, name)? {
        return Ok(None);
    }
    let value = scope.handle(BaseObject::get_property(
        vm,
        heap,
        state,
        crate::GetRequest::new(attrs, name),
    )?);
    Ok(Some(value))
}

impl BaseObject {
    /// FromPropertyDescriptor (ES 6.2.6.4): descriptor object with present fields.
    pub fn from_property_descriptor<'s>(
        heap: &mut Heap,
        scope: &'s HandleScope<'_>,
        partial: &PartialDescriptor<'_>,
    ) -> Result<Handle<'s, Dynamic>> {
        let map = heap.known().object_initial_map.get_handle(heap, scope);
        let obj = heap
            .new_object(scope, map, HandleSlice::EMPTY)
            .as_handle(scope);
        let s = &heap.known().strings;
        let names = [
            scope.handle(s.value.get(heap)),
            scope.handle(s.writable.get(heap)),
            scope.handle(s.get.get(heap)),
            scope.handle(s.set.get(heap)),
            scope.handle(s.enumerable.get(heap)),
            scope.handle(s.configurable.get(heap)),
        ];
        let mut fields: Vec<(Handle<'_, SlotName>, Handle<'_, Dynamic>)> = Vec::new();
        if let Some(v) = partial.value {
            fields.push((names[0], v));
        }
        if let Some(b) = partial.writable {
            fields.push((names[1], scope.handle(Convert::boolean(heap, b))));
        }
        if let Some(v) = partial.get {
            fields.push((names[2], v));
        }
        if let Some(v) = partial.set {
            fields.push((names[3], v));
        }
        if let Some(b) = partial.enumerable {
            fields.push((names[4], scope.handle(Convert::boolean(heap, b))));
        }
        if let Some(b) = partial.configurable {
            fields.push((names[5], scope.handle(Convert::boolean(heap, b))));
        }
        for (name, value) in fields {
            BaseObject::define_own_property_ordinary(
                heap,
                scope,
                obj,
                name,
                PropertyDescriptor::data(value),
            );
        }
        Ok(obj.erase())
    }
}
