//! `AtomicHandle` — a root slot that is not bound to a [`HandleScope`].
//!
//! A plain [`Handle`] is rooted through its owning `ThreadState`'s
//! `HandleData`, which ties it to a scope lifetime the receiving thread
//! cannot know, and its slot is non-atomic (the collector rewrites it
//! while the owner is parked).  An `AtomicHandle` instead owns its slot
//! outright:
//!
//! - the slot lives in a node of a shared, mutex-protected doubly linked
//!   list that is a **permanent root** of the VM, so the handle keeps the
//!   object alive for exactly as long as the handle exists — no scope,
//!   no `ThreadState`, no thread;
//! - no atomics anywhere: every word read presents a `&Heap`, so the
//!   reader is attached, and attached mutators are parked while the
//!   collector rewrites roots — the slot is exactly as race-free as
//!   every other root (HandleData, the stack), which are plain for
//!   the same reason. The `&Heap` requirement does all the work, and
//!   it is the engine-wide invariant: `Heap` is `!Sync` and
//!   per-thread, `Thread` is `!Send`/`!Sync`, so a `&Heap` in safe
//!   code belongs to an attached thread. `Debug` deliberately prints
//!   the node identity only — a word read there could not present the
//!   anchor, and it was the one API that would have needed atomics.

use core::marker::PhantomData;
use core::ptr::NonNull;
use std::sync::{Arc, Mutex};

use crate::{Tagged, VM, Value};
use heap_api::{RawCell, Visitor};

struct Node {
    prev: Option<NonNull<Node>>,
    next: Option<NonNull<Node>>,
    cell: RawCell,
}

/// The shared, permanently-rooted list of atomic-handle slots.
///
/// Mutations (link, unlink) are serialized by `list`; the collector
/// iterates under the same lock, so a node's position and lifetime are
/// stable for the whole visit.  The list is `Arc`-shared between the
/// `SharedVM` (which scans it as a root) and every handle, so handles
/// may outlive the VM: the list then stays alive and unlinked-from
/// normally, it is simply no longer scanned.
pub struct AtomicHandleList {
    list: Mutex<Option<NonNull<Node>>>,
}

// Safety: the list is shared across threads by design (that is its
// purpose).  Node pointers only cross the lock: mutations and the
// collector's traversal are serialized by `list`, and a node is freed
// only by its unique owner after unlinking, when no borrow of the
// handle that owns it can exist.
unsafe impl Send for AtomicHandleList {}
unsafe impl Sync for AtomicHandleList {}

impl Default for AtomicHandleList {
    fn default() -> Self {
        Self::new()
    }
}

impl AtomicHandleList {
    pub const fn new() -> Self {
        Self {
            list: Mutex::new(None),
        }
    }

    /// Visit every live slot: the ordinary plain path.  No atomics are
    /// needed — exactly as for every other root (HandleData slots, the
    /// stack): every reader of the word presents a `&Heap` (an
    /// attached thread), attached mutators are parked while the
    /// collector rewrites roots, and link/unlink are serialized by
    /// this same lock, so the rewrite is never concurrent with any
    /// access.
    pub fn visit(&self, visitor: &mut dyn Visitor) {
        let guard = self.list.lock().unwrap();
        let mut cursor = *guard;
        while let Some(node) = cursor {
            // Safety: nodes are unlinked and freed only under this lock,
            // which the collector holds for the whole visit.
            let node = unsafe { node.as_ref() };
            visitor.visit(&node.cell);
            cursor = node.next;
        }
    }

    fn push(&self, mut node: NonNull<Node>) {
        let mut guard = self.list.lock().unwrap();
        // Safety: the node is fully initialized (the word was stored
        // before linking) and owned by the caller until linked.
        unsafe {
            let head = *guard;
            node.as_mut().next = head;
            node.as_mut().prev = None;
            if let Some(mut head) = head {
                head.as_mut().prev = Some(node);
            }
        }
        *guard = Some(node);
    }

    fn unlink(&self, mut node: NonNull<Node>) {
        let mut guard = self.list.lock().unwrap();
        // Safety: the node is linked; the lock makes its neighbors and
        // the head stable for the whole operation.
        unsafe {
            let n = node.as_mut();
            match n.prev {
                Some(mut prev) => prev.as_mut().next = n.next,
                None => *guard = n.next,
            }
            if let Some(mut next) = n.next {
                next.as_mut().prev = n.prev;
            }
            n.prev = None;
            n.next = None;
        }
    }
}

/// A rooted, scope-free slot: `Send` and `Sync`.
///
/// Ownership is unique — the handle owns its slot, and borrows are
/// bounded by the borrow checker, so a node is never freed while
/// referenced.  `Send`/`Sync` need no bounds: the phantom `T` carries
/// no data, and every word access presents a `&Heap` (an attached
/// reader — see the module docs), so nothing crosses threads except
/// the handle's own uniquely-owned node.
///
/// The phantom `T` carries no data — a handle drops a pointer plus a
/// marker.
pub struct AtomicHandle<T = Value> {
    node: NonNull<Node>,
    registry: Arc<AtomicHandleList>,
    _phantom: PhantomData<T>,
}

unsafe impl<T> Send for AtomicHandle<T> {}
unsafe impl<T> Sync for AtomicHandle<T> {}

impl<T> AtomicHandle<T> {
    /// Root `value` in a fresh, permanently-rooted atomic slot.
    pub fn new(vm: &VM, value: Tagged<'_, T>) -> Self {
        debug_assert!(
            !value.raw().is_weak_ptr(),
            "weak value cannot be rooted in an AtomicHandle"
        );
        let node = Box::into_raw(Box::new(Node {
            prev: None,
            next: None,
            cell: unsafe { RawCell::from_word(value.raw().to_bits()) },
        }));
        let node = NonNull::new(node).expect("allocation");
        // Link AFTER the word is stored: once linked, the collector may
        // read the slot at any stop-the-world; the push lock's release
        // pairs with the collector's acquire, publishing the word.
        vm.shared.atomic_handles.push(node);
        Self {
            node,
            registry: Arc::clone(&vm.shared.atomic_handles),
            _phantom: PhantomData,
        }
    }

    /// The current word — a valid strong pointer of the CURRENT epoch.
    /// The `&Heap` anchors the read on an attached thread, which the
    /// stop-the-world parks, so the read is never concurrent with the
    /// collector's rewrite: a plain load is exact, as for every other
    /// root.
    pub fn raw(&self, _heap: &crate::Heap) -> Value {
        // Safety: the node is linked for the whole borrow of `self`.
        let cell = unsafe { &self.node.as_ref().cell };
        Value::from_bits(cell.load())
    }

    /// The anchored view: the `&'a Heap` borrow is the usual no-GC
    /// window during which the promoted word cannot go stale.
    pub fn as_tagged<'a>(&self, heap: &'a crate::Heap) -> Tagged<'a, T> {
        // Safety: handle slots only ever hold strong values, and this
        // slot is permanently rooted, so the word is maintained across
        // every collection; the anchor borrow covers the Tagged's life.
        unsafe { Tagged::from_value_unchecked(self.raw(heap)) }
    }

    /// Drop the type parameter.
    pub fn erase(self) -> AtomicHandle<Value> {
        // Safety: the node stays linked; this only rebuilds the typed
        // shell around it without running Drop on the old one.
        unsafe {
            let node = self.node;
            let registry = core::ptr::read(&self.registry);
            core::mem::forget(self);
            AtomicHandle {
                node,
                registry,
                _phantom: PhantomData,
            }
        }
    }
}

impl<T> Drop for AtomicHandle<T> {
    fn drop(&mut self) {
        // Only the owner can drop, and borrows of `self` have ended, so
        // the node is exclusively ours again: unlink (releasing the
        // root), then free the node.
        self.registry.unlink(self.node);
        // Safety: unlinked exactly once (Drop runs exactly once).
        unsafe { drop(Box::from_raw(self.node.as_ptr())) };
    }
}

impl<T> core::fmt::Debug for AtomicHandle<T> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        // The node identity only: reading the WORD requires the &Heap
        // anchor (an attached reader — see the module docs), which
        // Debug cannot present.
        f.debug_struct("AtomicHandle")
            .field("node", &self.node.as_ptr())
            .finish()
    }
}
