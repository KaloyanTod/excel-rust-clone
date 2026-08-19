# Infinite Streaming Spreadsheet

This workspace is a native, disk-backed spreadsheet with sparse `u64` coordinates, a bounded
decoded-chunk cache, asynchronous persistence, and a custom WGPU grid embedded in an eframe/egui
application.

## Architecture

- `spreadsheet-core` owns cells, sparse dimensions, chunk addressing, cache policy, streaming
  plans, dirty state, and stale-completion rules. It has no UI or graphics dependencies.
- `spreadsheet-renderer` owns logical viewport/zoom geometry and the custom grid/text GPU resources.
  Its CPU controller builds an owned snapshot of only the visible region; its egui-wgpu callback
  uploads that snapshot and paints into eframe's render pass.
- `spreadsheet-storage` owns codecs and the worker-thread redb backend.
- `desktop-app` owns semantic commands, selection/editing, storage orchestration, view epochs,
  graceful close, and the eframe/egui application shell.

The dependency direction remains rendering-independent at the center:

```text
spreadsheet-core <- spreadsheet-renderer <- desktop-app
       ^                                      |
       +--------- spreadsheet-storage <------+
```

Eframe is the only owner of the native window lifecycle, presentation surface, device, queue,
surface recovery, and presentation. The spreadsheet renderer receives eframe's existing device,
queue, and target format through `egui_wgpu::RenderState`; it creates no second graphics context.

The paint callback consumes an `Arc<PreparedRenderFrame>` containing owned visible vertices and
resolved strings. It never borrows the sheet and performs no disk, database, codec, or blocking
work. Storage completions post results to a standard channel and call
`egui::Context::request_repaint`.

## Build and run

Install the current stable Rust toolchain, then run:

```bash
cargo run -p desktop-app
```

Set `EXCEL_RUST_WORKBOOK` to choose a workbook path. Otherwise `workbook.redb` is used in the
current directory.

Validation commands:

```bash
cargo fmt --all -- --check
cargo check --workspace --all-targets
cargo clippy --workspace --all-targets --all-features -- -D warnings
cargo test --workspace --all-targets
```

## Controls

- Click a cell to select it; use the arrow keys to navigate from anywhere outside an active text
  editor. Enter also moves down while the grid has focus.
- Double-click, press F2, or type printable text to edit with an egui `TextEdit`.
- Enter commits an in-cell edit and moves down; Escape cancels.
- The formula bar edits the same application-owned buffer as the in-cell editor.
- Mouse wheel or touchpad gestures pan the logical viewport; Shift maps vertical scrolling to
  horizontal movement.
- Drag the bottom or right scrollbar thumb to pan horizontally or vertically. The virtual tracks
  rebase after each drag so they can navigate the unbounded sheet without imposing a last row or
  column.
- Ctrl/Cmd plus wheel and the View menu change spreadsheet zoom without scaling application chrome.
- Drag row or column separators to resize model dimensions; Escape restores the size from the
  beginning of the gesture.

The grid is not placed in a finite `ScrollArea`. Panning updates a floating logical viewport, so
positive coordinates remain effectively unbounded without allocating cells or geometry for the
whole sheet.

## Rendering and streaming invariants

1. The core crate imports no eframe, egui, winit, or WGPU APIs.
2. Eframe exclusively owns the surface and presentation lifecycle.
3. Layout always matches the current logical rectangle, spreadsheet zoom, and model geometry.
4. Prepared frames contain visible cells plus bounded overscan, not the workbook.
5. Callback preparation may shape text and upload buffers; callback paint only binds and draws.
6. Storage and codecs never run through a rendering callback.
7. View epochs identify obsolete viewport requests; stale clean data may populate the bounded cache
   but never replaces newer dirty data.
8. Idle operation does not request continuous repainting.
9. No unsafe Rust is used.

See [Renderer controller API](docs/renderer-controller.md) for the CPU/GPU callback lifecycle.

## Current scope

The application intentionally has one worksheet, plain cell values, fixed visual styling, and
minimal chrome. Formulas, formatting persistence, charts, multiple worksheets, import/export,
undo/redo, and a Ribbon are outside this migration.
