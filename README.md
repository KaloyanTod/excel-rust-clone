# Spreadsheet

This repository contains the first complete vertical slice of a native spreadsheet application:
a sparse sheet model, a custom GPU-rendered virtual grid, and a desktop application with
scrolling, selection, keyboard navigation, and basic cell editing.

## Workspace

- `spreadsheet-core` owns rendering-independent spreadsheet state. Cells and custom dimensions are
  sparse, active-cell movement is bounded, and committed input is parsed as a number only when the
  complete string is a valid `f64`.
- `spreadsheet-renderer` exposes a controller that owns GPU state, viewport state, prepared visible
  layout, hit testing, and frame retry classification. It reads sheets only through the object-safe
  `SheetView` trait and never owns the model.
- `desktop-app` owns the window and sheet and translates current `winit` mouse, logical-key, and IME
  events into controller and model operations.

Dependencies flow in one direction:

```text
spreadsheet-core <- spreadsheet-renderer <- desktop-app
```

The workspace uses Rust edition 2024 and Cargo resolver 3. The graphics stack uses one compatible
`wgpu` 30 dependency shared with glyphon.

See [Renderer controller API](docs/renderer-controller.md) for lifecycle examples and extension
guidance.

## Build and run

Install the latest stable Rust toolchain, then run:

```bash
cargo build --workspace
cargo run -p desktop-app
```

Useful validation commands:

```bash
cargo fmt --all --check
cargo check --workspace
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
```

## Controls

- Click a cell to select it.
- Drag any vertical cell border or column-header divider to resize that column. Drag any horizontal
  cell border or row-header divider to resize that row. The resize cursor is available throughout
  the main grid, and geometry updates continuously during the drag; Escape restores the old size.
- Double-click a cell or press F2 to edit its existing contents. A blinking in-cell caret marks the
  insertion point at the end of the value.
- Use the arrow keys to move the active cell.
- Scroll vertically with the mouse wheel.
- Use a native horizontal wheel/trackpad gesture to scroll horizontally, or hold Shift while
  scrolling vertically.
- Type printable text to replace the selected cell and begin editing.
- While editing, Backspace removes the last character and Escape cancels the edit.
- Press Enter while editing to commit the value and move down one row.
- Press Enter while not editing to move down one row.
- An empty committed editor clears the cell.

## Virtual rendering

The sheet has finite spreadsheet-scale limits of 1,048,576 rows by 16,384 columns, but it does not
allocate cells or GPU objects for that full area. Empty cells consume no entry in the core
`HashMap`. Viewport geometry finds distant rows and columns with bounded searches over cumulative
dimension offsets. Each frame batches rectangles for only the visible range plus one-cell
overscan, and glyphon prepares only visible headers and populated cell text. GPU pipelines,
atlases, and buffers are retained; dynamic buffers grow only when a larger viewport requires it.

## Current limitations

This milestone intentionally has one worksheet, plain cell values, fixed visual styling, and a
minimal append-at-end in-cell editor without caret movement or text selection. Row heights and
column widths can be changed by dragging their borders in either the grid or headers, but there is
no automatic fit command or independent per-cell sizing because spreadsheet cells inherit both
dimensions. It has no Ribbon, menus, formulas, dependency graph, Lua, clipboard support, undo/redo,
merged cells, file-format support, plugins, networking, databases, or printing.

The separation is deliberately narrow rather than speculative: future formula, Lua, and file
format work can extend or feed the graphics-independent model; future Ribbon commands can invoke
model operations from the application layer. The renderer can continue consuming `SheetView`
without knowing how values were calculated, loaded, or commanded.
