# Kette Editor

The editor project. Current state: a scrollable rich-text surface with inline
embeds and hoverable widgets.

Run it through the environment host:

```sh
cargo +nightly run --release -p vm --features fast -- kette/tools/environment/run.ktt
```

`editor.ktt` exports `build(font)`, which returns a `Scroll` node containing a
`RichText` flow. The editor model, text buffer, and live structural mode come
later.
