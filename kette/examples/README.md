# Kette examples

- `qsort.ktt`: sorts an array through libc `qsort` with a Kette comparator callback.

  ```sh
  cargo run -- kette/examples/qsort.ktt
  ```

- `threads.ktt`: compares atomic and racy counters across platform threads.

  ```sh
  cargo run -- kette/examples/threads.ktt
  ```

- `user_scheduler.ktt`: runs a userspace scheduler that mounts virtual threads on a platform thread.

  ```sh
  cargo run -- kette/examples/user_scheduler.ktt
  ```

- `mailbox.ktt`: Erlang-style virtual-thread actors communicating through per-thread mailboxes with pattern matching and selective receive.

  ```sh
  cargo run -- kette/examples/mailbox.ktt
  ```

- `actor.ktt`: trait-based actors (`ActorTraits`), crash supervision (`Supervisor`), and `Task.async`/`await`.

  ```sh
  cargo run -- kette/examples/actor.ktt
  ```

- `condition_system.ktt`: `try`/`catch`, non-unwinding `on` handlers (`resume`, `abort`, non-local `return`), `finally`, Smalltalk `defaultAction`, and Common Lisp named `restart`s.

  ```sh
  cargo run -- kette/examples/condition_system.ktt
  ```

- `modules_live.ktt`: demonstrates modules, extensions, and hot reload while preserving identity.

  ```sh
  cargo run -- kette/examples/modules_live.ktt
  ```

- `ui/demo.ktt`: builds a layout tree and prints it with a terminal paint preview.

  ```sh
  cargo run -- kette/examples/ui/demo.ktt
  ```

- `ui/window.ktt`: renders the UI paint list in a GLFW window through tgpu.
  Press `R` to hot-reload `ui/scene.ktt`, `N` to add a third window.

  ```sh
  cargo run -- kette/examples/ui/window.ktt
  ```

- `ui/scene.ktt`: the reloadable UI scene used by `window.ktt` and the live image.

- `ui/stress.ktt`: moves 28 windows from 28 platform threads. Workers publish
  positions through atomics and wake the UI actor with `WakeEvent`; some
  windows follow overlapping circle paths, others bounce, and the separator
  and wobble windows animate their contents. Some separator windows also
  contain a nested horizontal split. It also loads `tool.jit`, so submitted
  hot functions print as `jit submit: <name>`.

  ```sh
  cargo run --release -- kette/examples/ui/stress.ktt
  ```

- `tgpu/particles.ktt`: renders 10,000 GPU particles with tgpu.

  ```sh
  cargo run -- kette/examples/tgpu/particles.ktt
  ```

- `glfw/window_demo.ktt`: opens a GLFW + OpenGL window with a guest key callback.

  ```sh
  cargo run -- kette/examples/glfw/window_demo.ktt
  ```

- `raylib/window_demo.ktt`: opens a raylib window and draws a few frames.

  ```sh
  cargo run -- kette/examples/raylib/window_demo.ktt
  ```

- `raylib/portal_window.ktt`: ports raylib's portal-window example with render-to-texture 3D drawing.

  ```sh
  cargo run -- kette/examples/raylib/portal_window.ktt
  ```

`modules/live_math.ktt` and `modules/live_stats.ktt` are support files loaded by `modules_live.ktt`.

## Live UI image

`kette/tools/kettels/live.ktt` runs the LSP server and the UI in one image:

- the LSP loop runs on a platform thread,
- GLFW/GPU/UI stay on the main thread,
- saving `kette/examples/ui/scene.ktt` reloads the scene,
- `KetteUi.addWindow("Third")` and `KetteUi.close()` can be evaluated from the REPL.

In VS Code:

- `Kette: Start UI Image` uses `kette.uiScript` (default `live.ktt`).
- `Kette: Start Headless Image` goes back to `kette.serverScript` (default `kettels.ktt`).
