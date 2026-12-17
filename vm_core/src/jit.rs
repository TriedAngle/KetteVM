mod code;
mod tools;

pub use code::{CodeHeap, CodeHeapError, CodeHeapStats};

use crate::{CallableInfoObject, GcSlot, Heap, HeapRef, MaybeWeak, Visitor};
use core::ptr::NonNull;
use core::time::Duration;
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::sync::atomic::{AtomicBool, AtomicPtr, AtomicU8, AtomicU32, Ordering};

pub const JIT_CALL_THRESHOLD: u32 = 10_000;
pub const JIT_LOOP_THRESHOLD: u32 = 100_000;

#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JitEntryState {
    Cold = 0,
    Queued = 1,
    Compiling = 2,
    Compiled = 3,
    Failed = 4,
}

impl JitEntryState {
    const fn from_u8(value: u8) -> Self {
        match value {
            1 => Self::Queued,
            2 => Self::Compiling,
            3 => Self::Compiled,
            4 => Self::Failed,
            _ => Self::Cold,
        }
    }
}

pub struct JitCode {
    entry: *const u8,
    code_start: *const u8,
    code_len: usize,
    token: u32,
}

// Safety: the code buffer and its metadata are immutable after publication.
unsafe impl Send for JitCode {}
unsafe impl Sync for JitCode {}

impl JitCode {
    pub const fn new(entry: *const u8, code_start: *const u8, code_len: usize, token: u32) -> Self {
        Self {
            entry,
            code_start,
            code_len,
            token,
        }
    }

    #[inline(always)]
    pub fn entry_addr(&self) -> *const u8 {
        self.entry
    }

    #[inline(always)]
    pub fn code_start(&self) -> *const u8 {
        self.code_start
    }

    #[inline(always)]
    pub fn code_len(&self) -> usize {
        self.code_len
    }

    #[inline(always)]
    pub fn token(&self) -> u32 {
        self.token
    }
}

#[repr(C)]
pub struct JitEntry {
    token: u32,
    state: AtomicU8,
    code: AtomicPtr<JitCode>,
    calls: AtomicU32,
    loop_hits: AtomicU32,
    /// Weak backlink used only when a counter crosses its threshold.
    info: GcSlot<MaybeWeak<CallableInfoObject>>,
}

// Safety: all fields on `JitEntry` are immutable or atomic; `info` is a VM-owned root cell.
unsafe impl Send for JitEntry {}
unsafe impl Sync for JitEntry {}

impl JitEntry {
    pub fn new(token: u32) -> Self {
        Self {
            token,
            state: AtomicU8::new(JitEntryState::Cold as u8),
            code: AtomicPtr::new(core::ptr::null_mut()),
            calls: AtomicU32::new(0),
            loop_hits: AtomicU32::new(0),
            // Safety: `JitEntry` is visited by `JitState::visit_roots`.
            info: unsafe { GcSlot::new_cleared() },
        }
    }

    #[inline(always)]
    pub fn token(&self) -> u32 {
        self.token
    }

    pub fn attach_info(&self, info: HeapRef<'_, CallableInfoObject>) {
        let weak = info.as_weak();
        self.info
            .as_raw()
            .store_atomic(weak.raw().to_bits(), Ordering::Release);
    }

    #[inline]
    pub fn callable_info<'h>(&self, heap: &'h Heap) -> Option<HeapRef<'h, CallableInfoObject>> {
        self.info.get_acquire(heap).as_strong()
    }

    #[inline(always)]
    pub fn state(&self) -> JitEntryState {
        JitEntryState::from_u8(self.state.load(Ordering::Relaxed))
    }

    #[inline(always)]
    pub fn code(&self) -> Option<NonNull<JitCode>> {
        NonNull::new(self.code.load(Ordering::Acquire))
    }

    fn request(&self) -> bool {
        self.state
            .compare_exchange(
                JitEntryState::Cold as u8,
                JitEntryState::Queued as u8,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_ok()
    }

    fn begin_compile(&self) -> bool {
        self.state
            .compare_exchange(
                JitEntryState::Queued as u8,
                JitEntryState::Compiling as u8,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_ok()
    }

    /// Mark a failed compilation. A later request may retry it.
    pub fn mark_failed(&self) {
        self.state
            .store(JitEntryState::Failed as u8, Ordering::Release);
    }

    fn reset(&self) -> bool {
        if self.state.load(Ordering::Acquire) != JitEntryState::Failed as u8 {
            return false;
        }
        self.code.store(core::ptr::null_mut(), Ordering::Release);
        self.calls.store(0, Ordering::Relaxed);
        self.loop_hits.store(0, Ordering::Relaxed);
        self.state
            .store(JitEntryState::Cold as u8, Ordering::Release);
        true
    }

    /// Publish a fully initialized native code object.
    fn publish(&self, code: NonNull<JitCode>) {
        self.code.store(code.as_ptr(), Ordering::Release);
        self.state
            .store(JitEntryState::Compiled as u8, Ordering::Release);
    }
}

impl Default for JitEntry {
    fn default() -> Self {
        Self::new(0)
    }
}

#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JitRequestReason {
    Call = 0,
    Loop = 1,
}

struct JitRequest {
    token: u32,
    entry: Arc<JitEntry>,
    info: GcSlot<Option<CallableInfoObject>>,
    reason: JitRequestReason,
}

// Safety: `info` is an atomic root slot visited only during STW GC.
unsafe impl Send for JitRequest {}

#[derive(Clone, Copy, Debug)]
pub struct JitBatchItem {
    pub token: u32,
    pub reason: JitRequestReason,
}

pub struct JitInstall {
    pub token: u32,
    pub code: Vec<u8>,
    pub entry_offset: usize,
}

pub struct JitInstallResult {
    pub token: u32,
    pub ok: bool,
    pub message: Option<String>,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct JitStats {
    pub enabled: bool,
    pub pending: usize,
    pub compiling: usize,
    pub cold: usize,
    pub compiled: usize,
    pub failed: usize,
    pub code_pages: usize,
    pub code_mapped: usize,
    pub code_used: usize,
}

/// VM-wide JIT runtime state.
pub struct JitState {
    enabled: AtomicBool,
    registered: AtomicBool,
    entries: Mutex<Vec<Arc<JitEntry>>>,
    requests: Mutex<VecDeque<JitRequest>>,
    compiling: Mutex<Vec<JitRequest>>,
    wakeup: std::sync::Condvar,
    failures: Mutex<Vec<(u32, String)>>,
    code: Mutex<CodeHeap>,
    codes: Mutex<Vec<Box<JitCode>>>,
}

impl Default for JitState {
    fn default() -> Self {
        Self {
            // A build with the `jit` feature enables bookkeeping by default.
            // `--jitless` (or `disable_jit`) opts out at runtime.
            enabled: AtomicBool::new(true),
            registered: AtomicBool::new(false),
            entries: Mutex::new(Vec::new()),
            requests: Mutex::new(VecDeque::new()),
            compiling: Mutex::new(Vec::new()),
            wakeup: std::sync::Condvar::new(),
            failures: Mutex::new(Vec::new()),
            code: Mutex::new(CodeHeap::new()),
            codes: Mutex::new(Vec::new()),
        }
    }
}

impl JitState {
    pub fn disable(&self) {
        self.enabled.store(false, Ordering::Release);
    }

    #[inline(always)]
    pub fn is_enabled(&self) -> bool {
        self.enabled.load(Ordering::Acquire)
    }

    #[inline(always)]
    pub fn is_registered(&self) -> bool {
        self.registered.load(Ordering::Relaxed)
    }

    /// Mark a JIT backend as active. Hotness counters only queue requests
    /// after this succeeds.
    pub fn register(&self) -> bool {
        if !self.is_enabled() {
            return false;
        }
        self.registered.store(true, Ordering::Release);
        true
    }

    /// Allocate a stable entry owned by the VM.
    pub fn new_entry(&self) -> Option<NonNull<JitEntry>> {
        if !self.is_enabled() {
            return None;
        }
        let mut entries = self.entries.lock().unwrap();
        let token = entries.len() as u32;
        let entry = Arc::new(JitEntry::new(token));
        let pointer = NonNull::from(&*entry);
        entries.push(entry);
        Some(pointer)
    }

    #[inline(always)]
    fn entry_ref(&self, entry: NonNull<JitEntry>) -> &JitEntry {
        // Safety: entries are owned by `self.entries` and live until VM teardown.
        unsafe { entry.as_ref() }
    }

    #[inline(always)]
    pub fn compiled_code(&self, entry: NonNull<JitEntry>) -> Option<NonNull<JitCode>> {
        self.entry_ref(entry).code()
    }

    /// Fast call-path check: returns `true` if execution may continue in the
    /// interpreter fast path (no compiled code yet and threshold not crossed),
    /// or `false` to fall back to entering compiled code or queueing compilation.
    #[inline(always)]
    pub fn try_note_call_fast(&self, entry: NonNull<JitEntry>) -> bool {
        if !self.enabled.load(Ordering::Relaxed) || !self.registered.load(Ordering::Relaxed) {
            return true;
        }
        let entry = self.entry_ref(entry);
        if entry.code().is_some() {
            return false;
        }
        if entry.state.load(Ordering::Relaxed) != JitEntryState::Cold as u8 {
            return true;
        }
        entry.calls.fetch_add(1, Ordering::Relaxed).wrapping_add(1) < JIT_CALL_THRESHOLD
    }

    /// Count a call into `entry` and request compilation at the threshold.
    #[inline(always)]
    pub fn note_call(&self, heap: &Heap, entry: NonNull<JitEntry>) {
        if !self.enabled.load(Ordering::Relaxed) || !self.registered.load(Ordering::Relaxed) {
            return;
        }
        let entry = self.entry_ref(entry);
        if entry.state.load(Ordering::Relaxed) != JitEntryState::Cold as u8 {
            return;
        }
        let count = entry.calls.fetch_add(1, Ordering::Relaxed).wrapping_add(1);
        if count >= JIT_CALL_THRESHOLD
            && let Some(info) = entry.callable_info(heap)
        {
            self.request(entry, info, JitRequestReason::Call);
        }
    }

    /// Count `hits` loop backedges and request compilation at the threshold.
    #[inline(always)]
    pub fn note_loop_hits(&self, heap: &Heap, entry: NonNull<JitEntry>, hits: u32) {
        if !self.enabled.load(Ordering::Relaxed) || !self.registered.load(Ordering::Relaxed) {
            return;
        }
        let entry = self.entry_ref(entry);
        if entry.state.load(Ordering::Relaxed) != JitEntryState::Cold as u8 {
            return;
        }
        let count = entry
            .loop_hits
            .fetch_add(hits, Ordering::Relaxed)
            .wrapping_add(hits);
        if count >= JIT_LOOP_THRESHOLD
            && let Some(info) = entry.callable_info(heap)
        {
            self.request(entry, info, JitRequestReason::Loop);
        }
    }

    /// Count a loop backedge and request compilation at the threshold.
    #[inline(always)]
    pub fn note_loop(&self, heap: &Heap, entry: NonNull<JitEntry>) {
        self.note_loop_hits(heap, entry, 1);
    }

    fn request(
        &self,
        entry: &JitEntry,
        info: HeapRef<'_, CallableInfoObject>,
        reason: JitRequestReason,
    ) {
        if !entry.request() {
            return;
        }
        let token = entry.token();
        let entry = {
            let entries = self.entries.lock().unwrap();
            Arc::clone(&entries[token as usize])
        };
        // Safety: `request.info` is visited by `JitState::visit_roots`.
        let info_slot = unsafe { GcSlot::new_some(info) };
        let request = JitRequest {
            token,
            entry,
            info: info_slot,
            reason,
        };
        self.requests.lock().unwrap().push_back(request);
        self.wakeup.notify_all();
    }

    /// Move up to `max` requests to the compiling set.
    pub fn take_batch(&self, max: usize) -> Vec<JitBatchItem> {
        let mut requests = self.requests.lock().unwrap();
        let mut compiling = self.compiling.lock().unwrap();
        let mut batch = Vec::new();
        while batch.len() < max {
            let Some(request) = requests.pop_front() else {
                break;
            };
            if !request.entry.begin_compile() {
                continue;
            }
            batch.push(JitBatchItem {
                token: request.token,
                reason: request.reason,
            });
            compiling.push(request);
        }
        batch
    }

    /// Returns the callable info for a compiling request token.
    pub fn request_info<'h>(
        &self,
        heap: &'h Heap,
        token: u32,
    ) -> Option<HeapRef<'h, CallableInfoObject>> {
        let compiling = self.compiling.lock().unwrap();
        let request = compiling.iter().find(|request| request.token == token)?;
        request.info.get_acquire(heap)
    }

    pub fn wait(&self, timeout: Duration) -> bool {
        let mut requests = self.requests.lock().unwrap();
        if requests.is_empty() {
            let (guard, _) = self.wakeup.wait_timeout(requests, timeout).unwrap();
            requests = guard;
        }
        !requests.is_empty()
    }

    /// Wake a JIT worker blocked in `wait`.
    pub fn wake(&self) {
        self.wakeup.notify_all();
    }

    pub fn entry(&self, token: u32) -> Option<NonNull<JitEntry>> {
        let entries = self.entries.lock().unwrap();
        entries
            .get(token as usize)
            .map(|entry| NonNull::from(&**entry))
    }

    /// Install one compiled batch. Every code page touched by the batch is
    /// sealed before any entry is published.
    pub fn install_batch(&self, installs: Vec<JitInstall>) -> Vec<JitInstallResult> {
        let mut compiling = self.compiling.lock().unwrap();
        let mut results = Vec::with_capacity(installs.len());
        let mut pending = Vec::with_capacity(installs.len());

        for install in installs {
            let Some(request) = compiling
                .iter()
                .find(|request| request.token == install.token)
            else {
                results.push(JitInstallResult {
                    token: install.token,
                    ok: false,
                    message: Some("unknown jit request".to_string()),
                });
                continue;
            };
            if request.entry.state() != JitEntryState::Compiling {
                request.entry.mark_failed();
                results.push(JitInstallResult {
                    token: install.token,
                    ok: false,
                    message: Some("jit request is not compiling".to_string()),
                });
                continue;
            }
            if install.code.is_empty() || install.entry_offset >= install.code.len() {
                request.entry.mark_failed();
                results.push(JitInstallResult {
                    token: install.token,
                    ok: false,
                    message: Some("invalid code or entry offset".to_string()),
                });
                continue;
            }
            pending.push((Arc::clone(&request.entry), install));
        }

        if pending.is_empty() {
            compiling.retain(|r| !results.iter().any(|res| res.token == r.token));
            return results;
        }

        let total = match pending.iter().try_fold(0usize, |total, (_, install)| {
            total.checked_add(install.code.len().checked_next_multiple_of(16)?)
        }) {
            Some(total) => total,
            None => {
                return self.fail_pending(
                    &mut compiling,
                    &mut results,
                    pending,
                    "code batch is too large",
                );
            }
        };

        let mut code = self.code.lock().unwrap();
        let page = match code.reserve(total) {
            Ok(page) => page,
            Err(error) => {
                drop(code);
                return self.fail_pending(
                    &mut compiling,
                    &mut results,
                    pending,
                    &format!("code memory allocation failed: {error:?}"),
                );
            }
        };

        let mut placements = Vec::with_capacity(pending.len());
        for (_, install) in &pending {
            match code.place(page, &install.code, 16) {
                Ok(offset) => {
                    placements.push((offset, offset + install.entry_offset));
                }
                Err(error) => {
                    drop(code);
                    return self.fail_pending(
                        &mut compiling,
                        &mut results,
                        pending,
                        &format!("code placement failed: {error:?}"),
                    );
                }
            }
        }

        if let Err(error) = code.seal(page) {
            drop(code);
            return self.fail_pending(
                &mut compiling,
                &mut results,
                pending,
                &format!("code protection failed: {error:?}"),
            );
        }

        let mut codes = self.codes.lock().unwrap();
        for ((entry, install), (code_offset, entry_offset)) in pending.into_iter().zip(placements) {
            let entry_addr = code.entry(page, entry_offset);
            let code_start = code.entry(page, code_offset);
            let jit_code = Box::new(JitCode::new(
                entry_addr,
                code_start,
                install.code.len(),
                install.token,
            ));
            let pointer = NonNull::from(&*jit_code);
            codes.push(jit_code);
            entry.publish(pointer);
            results.push(JitInstallResult {
                token: install.token,
                ok: true,
                message: None,
            });
        }
        drop(codes);
        drop(code);

        compiling.retain(|r| !results.iter().any(|res| res.token == r.token));
        results
    }

    fn fail_pending(
        &self,
        compiling: &mut Vec<JitRequest>,
        results: &mut Vec<JitInstallResult>,
        pending: Vec<(Arc<JitEntry>, JitInstall)>,
        message: &str,
    ) -> Vec<JitInstallResult> {
        for (entry, install) in pending {
            entry.mark_failed();
            results.push(JitInstallResult {
                token: install.token,
                ok: false,
                message: Some(message.to_string()),
            });
        }
        compiling.retain(|r| !results.iter().any(|res| !res.ok && res.token == r.token));
        core::mem::take(results)
    }

    pub fn fail(&self, token: u32, message: &str) -> bool {
        let mut compiling = self.compiling.lock().unwrap();
        let Some(index) = compiling.iter().position(|request| request.token == token) else {
            return false;
        };
        compiling[index].entry.mark_failed();
        self.failures
            .lock()
            .unwrap()
            .push((token, message.to_string()));
        compiling.remove(index);
        true
    }

    pub fn retry(&self, token: u32) -> bool {
        let entry = {
            let entries = self.entries.lock().unwrap();
            entries.get(token as usize).cloned()
        };
        let Some(entry) = entry else {
            return false;
        };
        if !entry.reset() {
            return false;
        }
        self.failures
            .lock()
            .unwrap()
            .retain(|(failed, _)| *failed != token);
        true
    }

    pub fn stats(&self) -> JitStats {
        let entries = self.entries.lock().unwrap();
        let mut stats = JitStats {
            enabled: self.is_enabled(),
            pending: self.requests.lock().unwrap().len(),
            ..JitStats::default()
        };
        for entry in entries.iter() {
            match entry.state() {
                JitEntryState::Cold | JitEntryState::Queued => stats.cold += 1,
                JitEntryState::Compiling => stats.compiling += 1,
                JitEntryState::Compiled => stats.compiled += 1,
                JitEntryState::Failed => stats.failed += 1,
            }
        }
        let code = self.code.lock().unwrap().stats();
        stats.code_pages = code.pages;
        stats.code_mapped = code.mapped;
        stats.code_used = code.used;
        stats
    }

    pub fn visit_roots(&self, visitor: &mut dyn Visitor) {
        for entry in self.entries.lock().unwrap().iter() {
            visitor.visit(entry.info.as_raw());
        }
        for request in self.requests.lock().unwrap().iter() {
            visitor.visit(request.info.as_raw());
        }
        for request in self.compiling.lock().unwrap().iter() {
            visitor.visit(request.info.as_raw());
        }
    }
}
