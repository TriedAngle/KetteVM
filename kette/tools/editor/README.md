# Kette Editor

A scrollable rich-text surface backed by persistent B-tree buffers.

Current state:

- editable text with a caret and selection
- undo / redo
- multiple buffers
- file load and save through a path prompt
- inline embeds and styled text in the buffer model
- `TextInputEvent` / `KeyDownEvent` editing, including IME input

Run it through the environment host:

```sh
cargo +nightly run --release -p vm --features fast -- kette/tools/environment/run.ktt
```

Keys use Command on macOS and Control elsewhere:

- `Cmd/Ctrl+O` open a file
- `Cmd/Ctrl+S` save
- `Cmd/Ctrl+Shift+S` save as
- `Cmd/Ctrl+N` new buffer
- `Cmd/Ctrl+B` next buffer
- `Cmd/Ctrl+W` close buffer (refuses when modified)
- `Cmd/Ctrl+Shift+W` force close buffer
- `Cmd/Ctrl+Z` undo
- `Cmd/Ctrl+Shift+Z` redo
- `Cmd/Ctrl+K` open the keybindings window
- arrows / Home / End move the caret
- Shift extends the selection

The keybindings window is a liquid-glass overlay with a blurred backdrop. It
lists every configurable command. Click a shortcut, press a new
`Cmd/Ctrl + key` combination, or use **Reset defaults**. Escape closes the
window. Bindings are stored in `~/.kette-editor-keybinds.json`.
`Cmd/Ctrl+C` and `Cmd/Ctrl+A` are fixed RichText shortcuts.

The bottom toolbar has **Add red circle**, which inserts an inline embed at the
caret. It is useful for checking embed layout, deletion, and undo/redo.

The document model lives in `buffer.ktt`; the rope lives in
`structures/btree.ktt`. The editor view converts rope pieces into
`RichText` flow items and routes input through `Buffer`.
