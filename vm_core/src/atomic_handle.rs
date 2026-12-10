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
//! - the word is read atomically; the collector rewrites it through the
//!   ordinary `visit` path, which is race-free because every reader is
//!   attached (below) and attached mutators are parked during the
//!   stop-the-world;
//! - dropping the handle unlinks the node (O(1)) and releases the root:
//!   the object becomes collectable.
//!
//! Access discipline: EVERY word read takes a `&Heap` (the anchor that
//! proves the reader is attached — the engine's pervasive invariant).
//! An unattached thread may hold the handle, but cannot read it until
//! it attaches: attached readers are parked while the collector
//! rewrites the slot, so the (non-atomic) rewrite never races a read.
//! That is the same discipline every other root lives under, and it is
//! what keeps this out of the collector's hot path.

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

    /// Visit every live slot.  Plain `visit` is exact here: every
    /// reader of an atomic-handle slot holds a `&Heap` (see
    /// `AtomicHandle`'s docs) and is therefore attached, and attached
    /// mutators are parked while the collector rewrites roots.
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

    /// The current word: an atomic load of a live root slot — always a
    /// valid strong pointer for as long as `self` lives.  The `&Heap`
    /// anchors the read on an attached thread (the engine's pervasive
    /// discipline), so the collector's rewrite of this slot never runs
    /// concurrently with it.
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
        // The node identity only: reading the WORD requires the &Heap
        // anchor (an attached reader), which Debug cannot present.
        f.debug_struct("AtomicHandle")
            .field("node", &self.node.as_ptr())
            .finish()
    }
}
