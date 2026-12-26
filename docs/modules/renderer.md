# spreadsheet-renderer

Works out which rows and columns are visible and where, finds the cell under the pointer, and paints
the grid with [egui](https://docs.rs/egui) shapes. It owns no window and no data: every call receives
the sheet to look at, as a [`SheetView`](../../crates/spreadsheet-core/src/view.rs).

**Used by:** [desktop-app](desktop-app.md). **Uses:** [core](core.md).

## Files

| File | What is in it |
|---|---|
| [`lib.rs`](../../crates/spreadsheet-renderer/src/lib.rs) | What the crate offers. |
| [`controller.rs`](../../crates/spreadsheet-renderer/src/controller.rs) | [`RendererController`](../../crates/spreadsheet-renderer/src/controller.rs): scroll position, zoom, and the calls the window makes. |
| [`geometry.rs`](../../crates/spreadsheet-renderer/src/geometry.rs) | The calculations: visible rows and columns, scrolling, hit testing, column letters. No painting. |
| [`paint.rs`](../../crates/spreadsheet-renderer/src/paint.rs) | Colors, lines, headers, text and the selection. |

## One frame

The window does this in [`grid_ui`](../../crates/desktop-app/src/app/grid.rs):

```rust,ignore
rendering.resize(sheet, width, height, pixels_per_point);  // the grid's size may have changed
rendering.pan_by(sheet, dx, dy);                           // scrolling
let metrics = rendering.prepare_frame(sheet);              // what is visible now
session.plan_visible_region(metrics.region);               // have it loaded
rendering.paint(painter, rect, sheet, &overlay);           // paint what is known
```

Positions passed to [`hit_test_cell`](../../crates/spreadsheet-renderer/src/controller.rs) and
[`hit_test_resize_handle`](../../crates/spreadsheet-renderer/src/controller.rs) are relative to the grid's upper left corner. After a
row or column changed its size, call [`sheet_geometry_changed`](../../crates/spreadsheet-renderer/src/controller.rs).

## How it works

**The scroll position is a cell.** [`ViewportOrigin`](../../crates/spreadsheet-renderer/src/geometry.rs) says "row 1,000,000, 7 points
into it", not "24,000,007 points from the top". So scrolling is as exact at the end of the sheet as at
its beginning.

**The layout.** [`visible_layout`](../../crates/spreadsheet-renderer/src/geometry.rs) starts at that cell and adds up sizes until the
window is full, plus one row and column on each side. Painting, hit testing and the editor all use
the same layout, so they always agree.

**Painting** goes from back to front: backgrounds and lines as one mesh, header labels, cell text,
the selection's border. Lines are rounded to physical pixels, so they are equally sharp everywhere.

**Text** that is too long goes on over empty cells to its right, also when its own column is already
out of view. A number that is too wide becomes `###`, because half a number would be wrong.

## Watch out for

- Sizes from the sheet are not zoomed. [`ZoomedSheet`](../../crates/spreadsheet-renderer/src/controller.rs) multiplies them for the
  geometry; painting text uses the zoom separately.
- Painting must never ask for data. What is not loaded stays blank, and the region sent before has it
  loaded.

## Tests and benchmarks

[`tests/paint.rs`](../../crates/spreadsheet-renderer/tests/paint.rs) paints into a headless egui and looks at the shapes. The geometry tests are
at the end of its file. [`benches/visible_layout.rs`](../../crates/spreadsheet-renderer/benches/visible_layout.rs) measures the layout.
