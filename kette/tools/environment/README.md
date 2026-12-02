# Kette Environment

Minimal OS-like host. It creates a `Space`, opens a window, and puts the editor
inside it.

```sh
cargo +nightly run --release -p vm --features fast -- kette/tools/environment/run.ktt
```

The environment is intentionally thin: window management, editor hosting, and
event routing live here; the editor itself is a view, not its own `Space`.
