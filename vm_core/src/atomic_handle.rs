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
//! - the word is accessed with atomics on BOTH sides — the mutator's
//!   loads/stores, and the registry's visit, which snapshots the slot
//!   atomically, lets the collector rewrite a private scratch cell,
//!   and writes the result back with one atomic store — so an atomic
//!   load never data-races the rewrite, even from a thread the
//!   safepoint does not know about;
//! - dropping the handle unlinks the node (O(1)) and releases the root:
//!   the object becomes collectable.
//!
//! Two different properties, deliberately split:
//!
//! - **race-freedom** comes from atomic-on-both-sides (above);
//! - **dereference-staleness** is what the `&Heap` anchor buys: a load
//!   racing a rewrite can still return the OLD word — race-free, but
//!   the pre-evacuation address is dangling once the collection
//!   finishes. `as_tagged` therefore takes the anchor (an attached
//!   reader is parked during the stop-the-world, so it never observes
//!   the transitional word); `raw(heap)` likewise returns a word
//!   anchored to the current epoch.
//!
//! (the collector's plain `visit` path is untouched — no protocol
//! change, no per-visitor variants).

use core::marker::PhantomData;
use core::ptr::NonNull;
use std::sync::atomic::Ordering;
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

    /// Visit every live slot, with the atomicity living HERE — the
    /// collector is untouched: the word is snapshotted with an atomic
    /// load, the visitor rewrites a private stack cell (a plain visit
    /// on our own memory), and the result goes back with ONE atomic
    /// store.  A concurrent reader therefore only ever observes the
    /// old or the new word — never a torn or mid-rewrite value, and
    /// never a mixed-atomicity access: both sides of the shared cell
    /// are atomic.
    pub fn visit(&self, visitor: &mut dyn Visitor) {
        let guard = self.list.lock().unwrap();
        let mut cursor = *guard;
        while let Some(node) = cursor {
            // Safety: nodes are unlinked and freed only under this lock,
            // which the collector holds for the whole visit.
            let node = unsafe { node.as_ref() };
            let word = node.cell.load_atomic(Ordering::Acquire);
            // Safety: the snapshot is a strong, GC-valid root value.
            let scratch: RawCell = unsafe { RawCell::from_word(word) };
            visitor.visit(&scratch);
            let visited = scratch.load();
            if visited != word {
                node.cell.store_atomic(visited, Ordering::Release);
            }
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

/// A rooted, scope-free, atomic slot: `Send` and `Sync`.
///
/// Ownership is unique — the handle owns its slot, and borrows are
/// bounded by the borrow checker, so a node is never freed while
/// referenced.  `Send`: the node pointer and the registry `Arc` are
/// plain shared state, and the word is atomic on both sides.  `Sync`:
/// concurrent `raw()` loads are atomic loads of a word the collector
/// rewrites atomically.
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

    /// The current word: an atomic load of a live root slot — a valid
    /// strong pointer of the CURRENT epoch (the `&Heap` anchors the
    /// read on an attached thread, which the stop-the-world parks, so
    /// the transitional word of an in-flight rewrite is never
    /// observed).
    pub fn raw(&self, _heap: &crate::Heap) -> Value {
        // Safety: the node is linked for the whole borrow of `self`.
        let cell = unsafe { &self.node.as_ref().cell };
        Value::from_bits(cell.load_atomic(Ordering::Acquire))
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
        // A word-level peek: atomic on both sides, so never a data
        // race; an epoch snapshot (may be one rewrite behind) — inert
        // data, never dereferenced here.
        let cell = unsafe { &self.node.as_ref().cell };
        f.debug_struct("AtomicHandle")
            .field("word", &cell.load_atomic(Ordering::Acquire))
            .finish()
    }
}
