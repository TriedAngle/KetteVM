# Kette JIT

The native VM owns the request queue, the executable code heap, W^X
transitions, and publication. This package owns registration, the compiler
pipeline, the worker thread, and its own lifecycle.

## Native bridge

`KetteTools.primitives.jit` is the native queue handle:

- `register()` — mark a JIT active and return the queue handle
- `wake()` — wake threads blocked in `wait`
- `wait(timeoutMs)`
- `nextBatch(max)`
- `installBatch(results)`
- `fail(token, message)` / `retry(token)`
- `describe(functionOrInfo)`
- `requestInfo(token)`
- `opcodeTable()`
- `stats()`

`nextBatch(max)` returns `[token, reason]` entries. `requestInfo(token)` returns
the snapshot for an active compiling request:

```text
[token, reason, name, bytecode, constants, handlers,
 registerCount, formalMin, kind, flags, sourceUnit, sourceStart, sourceEnd,
 tailCallable, feedback]
```

`feedback` is an array of `[stateKind, state, handlerKind, handler]` entries,
one per feedback site. In the poly case, `state` is the copied map/handler
array.

`bytecode` is a `ByteArray`; `constants` is a normal array of materialized
values; `handlers` is a flat `[start, end, handler, ...]` array of Smis.

An install item is:

```text
[token, codeBytes, entryOffset]
```

The code heap rounds the whole batch to the OS page size, copies every function
into that pack, seals it executable, and only then publishes the entries. There
is no fixed 64 KiB reservation: the compiler's submitted code size determines
the pack size.

`opcodeTable()` returns 256 records. Each record starts with
`[valid, name, narrowOperandBytes, wideOperandBytes, readsAcc, writesAcc,
writtenRegister, ...operandKinds]`. Operand kind codes are `0` register, `1`
register-list start, `2` register count, `3` signed immediate, `4` unsigned
immediate, `5` index.

## Driver

`jit.ktt` registers itself when the package is loaded and starts its own
platform worker thread. The worker waits on the native queue, prints submitted
function names for now, and rejects requests until the compiler pipeline exists.

Nothing in `main.rs` knows about the Kette JIT. Loading `tool.jit` is the only
registration step.
