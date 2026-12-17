use crate::{
    DenseString, DenseStringInit, EdgeVisitable, GcSlot, Handle, HandleScope, Heap, MaybeWeak,
    StringData, Visitor,
};
use std::{collections::HashMap, sync::Mutex};

enum InternKey {
    Latin1(Box<[u8]>),
    Utf16(Box<[u16]>),
}

impl InternKey {
    fn from_data(data: StringData<'_>) -> Self {
        match data {
            StringData::Latin1(b) => InternKey::Latin1(b.into()),
            StringData::Utf16(u) if u.iter().all(|&c| c <= 0xFF) => {
                InternKey::Latin1(u.iter().map(|&c| c as u8).collect())
            }
            StringData::Utf16(u) => InternKey::Utf16(u.into()),
        }
    }

    fn data(&self) -> StringData<'_> {
        match self {
            InternKey::Latin1(b) => StringData::Latin1(b),
            InternKey::Utf16(u) => StringData::Utf16(u),
        }
    }
}

type InternTable = HashMap<i64, Vec<(InternKey, GcSlot<MaybeWeak<DenseString>>)>>;

pub struct StringInterner {
    table: Mutex<InternTable>,
    /// UTF-8 spellings of interned names, mapping to the canonical dense name.
    utf8_names: Mutex<HashMap<i64, Vec<(Box<[u8]>, GcSlot<MaybeWeak<DenseString>>)>>>,
}

impl StringInterner {
    /// # Safety
    /// Caller must ensure `visit_edges` runs on every GC while this interner is live.
    pub unsafe fn new() -> Self {
        Self {
            table: Mutex::new(HashMap::new()),
            utf8_names: Mutex::new(HashMap::new()),
        }
    }

    pub fn intern<'s>(
        &self,
        heap: &mut Heap,
        scope: &'s HandleScope<'_>,
        data: StringData<'_>,
    ) -> Handle<'s, DenseString> {
        let staged: Result<Handle<'s, DenseString>, (InternKey, i64)> = {
            let hash = data.content_hash();
            let mut table = self.table.lock().unwrap();
            match probe_unlocked(heap, scope, &mut table, hash, data) {
                Some(handle) => Ok(handle),
                None => Err((InternKey::from_data(data), hash)),
            }
        };
        match staged {
            Ok(handle) => handle,
            Err((key, hash)) => self.insert_new(heap, scope, key, hash),
        }
    }

    pub fn intern_str<'s>(
        &self,
        heap: &mut Heap,
        scope: &'s HandleScope<'_>,
        s: &str,
    ) -> Handle<'s, DenseString> {
        if s.is_ascii() {
            return self.intern(heap, scope, StringData::Latin1(s.as_bytes()));
        }
        let units: Vec<u16> = s.encode_utf16().collect();
        self.intern(heap, scope, StringData::Utf16(&units))
    }

    pub fn intern_value<'s>(
        &self,
        heap: &mut Heap,
        scope: &'s HandleScope<'_>,
        s: &Handle<'_, DenseString>,
    ) -> Handle<'s, DenseString> {
        let staged: Result<Handle<'s, DenseString>, (InternKey, i64)> = {
            let r = s.get(heap);
            let hash = r.hash(heap);
            let mut table = self.table.lock().unwrap();
            let data = r.data(heap);
            match probe_unlocked(heap, scope, &mut table, hash, data) {
                Some(handle) => Ok(handle),
                None => Err((InternKey::from_data(data), hash)),
            }
        };
        match staged {
            Ok(handle) => handle,
            Err((key, hash)) => self.insert_new(heap, scope, key, hash),
        }
    }

    /// Intern a UTF-8 property name and return the canonical dense name.
    ///
    /// The first lookup converts to UTF-16
    /// later lookups hit the cached mapping without allocating.
    pub fn intern_name_utf8<'s>(
        &self,
        heap: &mut Heap,
        scope: &'s HandleScope<'_>,
        bytes: &[u8],
    ) -> Handle<'s, DenseString> {
        let hash = utf8_name_hash(bytes);
        {
            let mut table = self.utf8_names.lock().unwrap();
            if let Some(bucket) = table.get_mut(&hash) {
                let mut i = 0;
                while i < bucket.len() {
                    if bucket[i].0.as_ref() == bytes {
                        if let Some(found) = bucket[i].1.get_strong(heap) {
                            return found.as_handle(scope);
                        }
                        bucket.swap_remove(i);
                        continue;
                    }
                    i += 1;
                }
            }
        }
        let units: Vec<u16> = DenseString::decode_wtf8(bytes)
            .unwrap_or_else(|| String::from_utf8_lossy(bytes).encode_utf16().collect());
        let handle = self.intern(heap, scope, StringData::Utf16(&units));
        let mut table = self.utf8_names.lock().unwrap();
        let bucket = table.entry(hash).or_default();
        for entry in bucket.iter() {
            if entry.0.as_ref() == bytes {
                if let Some(found) = entry.1.get_strong(heap) {
                    return found.as_handle(scope);
                }
            }
        }
        bucket.push((bytes.into(), unsafe {
            GcSlot::new_strong(handle.get(heap))
        }));
        handle
    }

    fn insert_new<'s>(
        &self,
        heap: &mut Heap,
        scope: &'s HandleScope<'_>,
        key: InternKey,
        hash: i64,
    ) -> Handle<'s, DenseString> {
        let handle = heap.alloc_handle(
            scope,
            DenseStringInit {
                data: key.data(),
                hash,
            },
        );
        let mut table = self.table.lock().unwrap();
        let raced = probe_unlocked(heap, scope, &mut table, hash, key.data());
        match raced {
            Some(existing) => existing,
            None => {
                table
                    .entry(hash)
                    .or_default()
                    .push((key, unsafe { GcSlot::new_strong(handle.get(heap)) }));
                handle
            }
        }
    }
}

fn probe_unlocked<'s>(
    heap: &Heap,
    scope: &'s HandleScope<'_>,
    table: &mut InternTable,
    hash: i64,
    data: StringData<'_>,
) -> Option<Handle<'s, DenseString>> {
    let bucket = table.get_mut(&hash)?;
    let mut i = 0;
    while i < bucket.len() {
        if bucket[i].0.data().eq(&data) {
            if let Some(r) = bucket[i].1.get_strong(heap) {
                return Some(r.as_handle(scope));
            }
            // dead entry: prune and keep scanning
            bucket.swap_remove(i);
            continue;
        }
        i += 1;
    }
    None
}

impl EdgeVisitable for StringInterner {
    fn visit_edges(&self, visitor: &mut dyn Visitor) {
        for bucket in self.table.lock().unwrap().values() {
            for (_, cell) in bucket {
                visitor.visit(cell.as_raw());
            }
        }
        for bucket in self.utf8_names.lock().unwrap().values() {
            for (_, cell) in bucket {
                visitor.visit(cell.as_raw());
            }
        }
    }
}

fn utf8_name_hash(bytes: &[u8]) -> i64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for &byte in bytes {
        h ^= byte as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    let masked = (h & ((1 << 62) - 1)) as i64;
    if masked == 0 { 1 } else { masked }
}
