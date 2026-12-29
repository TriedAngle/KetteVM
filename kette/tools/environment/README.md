# Kette Environment

Minimal OS-like host. It creates a `Space`, opens a window, and puts the editor
inside it.

```sh
cargo +nightly run --release -p vm --features fast -- kette/tools/environment/main.ktt
```

The environment is intentionally thin: window management, editor hosting, and
event routing live here; the editor itself is a view, not its own `Space`.

The package requires `tool.jit`, so launching the environment also registers the
Kette JIT worker. Until the compiler exists, submitted functions are printed and
rejected by the worker.
