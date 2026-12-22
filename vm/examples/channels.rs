//! Ping-pong between two VM threads running JS and exchanging a custom GC
//! object (`Envelope`) through per-thread mailboxes.
//!
//!     cargo run -p vm --example channels

use std::error::Error;

use mark_sweep::{MarkSweep, MarkSweepConfig};
use vm::{
    Alloc, CloneError, Cloner, CustomClone, DefaultInterpreter, Dynamic, GcInit, GcSlot, Handle,
    HandleScope, Header, Heap, JSRuntime, Map, MapInit, MapKind, RefMode, RefTypes, StringRef,
    ThreadObject, VM, VmCore, gc_object,
};

type DynError = Box<dyn Error + Send + Sync>;

#[gc_object(clone)]
struct Envelope {
    header: Header,
    reply_to: GcSlot<ThreadObject>,
    payload: GcSlot<Dynamic>,
    seq: u32,
}

struct EnvelopeInit<M: RefTypes> {
    map: M::Ref<Map>,
    reply_to: M::Ref<ThreadObject>,
    payload: M::Ref<Dynamic>,
    seq: u32,
}

impl<M: RefTypes> GcInit<M> for EnvelopeInit<M> {
    type Target = Envelope;

    fn init<'h, const YOUNG: bool>(self, dst: &mut Alloc<'_, Envelope>, heap: &'h Heap)
    where
        M: RefMode<'h>,
    {
        dst.header.map.init_value(M::get(self.map, heap));
        dst.reply_to
            .write_init::<YOUNG>(heap, &*dst, M::get(self.reply_to, heap));
        dst.payload
            .write_init::<YOUNG>(heap, &*dst, M::get(self.payload, heap));
        dst.seq = self.seq;
    }
}

impl CustomClone for Envelope {
    fn clone_deep<'s>(
        heap: &mut Heap,
        scope: &'s HandleScope<'_>,
        this: Handle<'_, Self>,
        cloner: &mut Cloner<'s>,
    ) -> Result<Handle<'s, Dynamic>, CloneError> {
        let map = scope.handle(this.get(heap).header.map(heap));
        let reply_to = scope.handle(this.get(heap).reply_to.get(heap));
        let payload = scope.handle(this.get(heap).payload.get(heap));
        let seq = this.get(heap).seq;
        let cloned_payload = cloner.clone_value(heap, scope, payload)?;
        let cloned = heap.alloc_handle(
            scope,
            EnvelopeInit {
                map,
                reply_to,
                payload: cloned_payload,
                seq,
            },
        );
        Ok(cloned.erase())
    }
}

fn main() -> Result<(), DynError> {
    let vm = VM::new::<MarkSweep, DefaultInterpreter>(MarkSweepConfig::default())?
        .add::<VmCore>()?
        .add::<JSRuntime>()?;

    let ponger = vm.spawn(|thread| -> Result<(), DynError> {
        thread.scope(|cx| {
            let respond =
                cx.eval::<JSRuntime>("(function(msg) { return 'pong (' + msg + ')'; })")?;

            let incoming = cx.recv().ok_or("mailbox closed")?;
            let scope = cx.handle_scope();
            let (map, peer, ping, seq) = {
                let heap = cx.heap();
                let env = incoming
                    .get(heap)
                    .cast::<Envelope>(heap)
                    .ok_or("expected Envelope")?;
                (
                    scope.handle(env.header.map(heap)),
                    scope.handle(env.reply_to.get(heap)),
                    scope.handle(env.payload.get(heap)),
                    env.seq,
                )
            };

            let pong = cx.call::<JSRuntime>(respond, &[ping])?;
            let me = cx.current_thread();
            let reply = cx.alloc(EnvelopeInit {
                map,
                reply_to: me,
                payload: pong,
                seq: seq + 1,
            });
            cx.send(peer, reply)?;
            Ok(())
        })
    });

    let ponger_id = ponger.id();
    let pinger = vm.spawn(move |thread| -> Result<(), DynError> {
        thread.scope(|cx| {
            let greet = cx.eval::<JSRuntime>("(function(name) { return 'hello ' + name; })")?;

            let scope = cx.handle_scope();
            let null = cx.heap().known().null.get_handle(cx.heap(), scope).erase();
            let envelope_map = cx.alloc(MapInit::for_type::<Envelope>(MapKind::NONE, &[], null));

            let name = cx.string("world");
            let ping = cx.call::<JSRuntime>(greet, &[name.erase()])?;
            let me = cx.current_thread();
            let request = cx.alloc(EnvelopeInit {
                map: envelope_map,
                reply_to: me,
                payload: ping,
                seq: 1,
            });
            cx.send(ponger_id, request)?;

            let incoming = cx.recv().ok_or("mailbox closed")?;
            let heap = cx.heap();
            let reply = incoming
                .get(heap)
                .cast::<Envelope>(heap)
                .ok_or("expected Envelope")?;
            let text = StringRef::try_from(heap, reply.payload.get(heap))
                .ok_or("expected string")?
                .to_rust_string(heap);
            println!("[#{}] {text}", reply.seq);
            Ok(())
        })
    });

    ponger.join().map_err(|_| "ponger panicked")??;
    pinger.join().map_err(|_| "pinger panicked")??;
    Ok(())
}
