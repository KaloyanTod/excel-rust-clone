# Renderer controller API

`spreadsheet_renderer::RendererController` owns the logical viewport origin, spreadsheet zoom,
the prepared visible layout, hit testing, and painting. It owns no window, surface, GPU device,
sheet, or storage handle; every method receives the cache-only `SheetView` it needs.

## Frame lifecycle

Create it from the session's sheet:

```rust,ignore
let mut rendering = RendererController::new(session.sheet());
```

Each egui pass allocates a grid rectangle and updates the controller with logical points and the
display scale:

```rust,ignore
rendering.resize(sheet, grid_rect.width(), grid_rect.height(), ui.ctx().pixels_per_point());
```

Pointer coordinates passed to `hit_test_cell`, `hit_test_resize_handle`, and `visible_cell_rect`
are local to this rectangle. Panning is logical viewport movement; no finite egui scroll extent
represents the sheet. `is_at_horizontal_start` and `is_at_vertical_start` let virtual scrollbars
represent the A1 boundary without exposing viewport internals.

`set_zoom(sheet, zoom, anchor)` changes only spreadsheet geometry and keeps `anchor` (normally the
active cell) at the same screen position where viewport bounds permit. After a row-height or
column-width change call `sheet_geometry_changed`; after keyboard navigation call
`ensure_cell_visible`. The desktop shell does both when the session reports
`take_geometry_changed` or `take_reveal`.

## Streaming and painting

The order within a frame is:

```rust,ignore
let metrics = rendering.prepare_frame(session.sheet());
session.plan_visible_region(metrics.region); // submits loads without blocking

let overlay = GridOverlay {
    selection: session.selection(),
    editing_cell, // suppresses grid text under the in-cell editor
};
rendering.paint(&ui.painter_at(grid_rect), grid_rect, session.sheet(), &overlay);
```

`FrameMetrics::region` is the visible region plus bounded overscan. `paint` adds:

1. one pixel-snapped `egui::Mesh` with body, header, and selection backgrounds, grid lines, and
   header borders;
2. header labels and cell text as egui galleys, clipped to their header strip or the grid body;
   numbers align right and show `###` when they do not fit, text aligns left and spills into empty
   neighbors;
3. a second mesh with the selection border.

Text uses `cell_font(zoom)`. In-cell editors should use the same font and offset their text by
`CELL_TEXT_PADDING * zoom` so editing does not change the text's appearance.

egui tessellates and uploads these shapes; the renderer creates no GPU resources and works with
any eframe backend.
