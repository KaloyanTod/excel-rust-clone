# Renderer controller API

`spreadsheet_renderer::RendererController` is the stateful rendering boundary for application
code. It owns the GPU renderer, logical viewport, prepared visible layout, hit testing, and surface
retry classification. It borrows a sheet through `&dyn SheetView` for each operation and never owns
or mutates the workbook.

## Create the controller

Construct it after the window and sheet exist. Keep the application-owned `Arc<Window>` for event
loop operations; the controller retains the same window for the presentation surface.

```rust,ignore
use spreadsheet_renderer::RendererController;

let rendering = RendererController::new(window.clone(), &sheet).await?;
```

The constructor reads the current physical window size and DPI scale, sanitizes the scale factor,
and prepares a coherent initial layout before returning.

## Translate window and pointer events

Window resize and DPI changes must go through `resize` so the GPU surface, logical viewport, scroll
origin, and visible layout change together.

Cancel active resize-drag and click-tracking state before applying a size or DPI change. Drag
origins are logical coordinates and must not survive a coordinate-space change.

```rust,ignore
rendering.resize(&sheet, size.width, size.height, scale_factor);
```

Pointer positions from `winit` are physical pixels. Convert them before hit testing:

```rust,ignore
let (x, y) = rendering.physical_to_logical(position.x, position.y);

if let Some(handle) = rendering.hit_test_resize_handle(x, y) {
    // Begin an application-owned row or column resize gesture.
} else if let Some(cell) = rendering.hit_test_cell(x, y) {
    // Update the application-owned sheet selection.
}
```

Keep wheel-delta interpretation in the application layer, then pan with logical pixels:

```rust,ignore
rendering.pan_by(&sheet, -f64::from(delta.x), -f64::from(delta.y));
```

Use `scale_factor()` when input conversion needs the current sanitized DPI scale.

## Notify geometry mutations

The application still owns sheet mutations. Immediately notify the controller after a successful
row-height or column-width change, or after installing model state that can replace dimensions:

```rust,ignore
if sheet.set_column_width(column, width)? {
    rendering.sheet_geometry_changed(&sheet);
}
```

This hook rebuilds layout even when the visible cell region does not change, because visible row or
column rectangles may still have changed. Cell value edits do not require this hook.

To reveal a selection after navigation or editing, use the semantic operation instead of changing
the viewport directly:

```rust,ignore
rendering.ensure_cell_visible(&sheet, sheet.active_cell());
```

## Prepare and draw a frame

Call `prepare_frame` before storage planning. Its `FrameMetrics` is the only visible-layout state
application code needs. `rows` and `columns` include the renderer's prepared overscan cells.

```rust,ignore
use spreadsheet_renderer::{EditorRenderState, FrameOutcome};

let metrics = rendering.prepare_frame(&sheet);
if planned_region != Some(metrics.region) {
    view_epoch = view_epoch.saturating_add(1);
    planned_region = Some(metrics.region);
}
let (prepare_stats, load_plan) = sheet.plan_region(metrics.region, view_epoch);

// Submit application-owned storage work, then build the optional editor overlay.
let editor = Some(EditorRenderState::new(text, caret_byte_index, caret_visible));

match rendering.draw(&sheet, editor) {
    Ok(FrameOutcome::Complete) => {}
    Ok(FrameOutcome::Retry) => window.request_redraw(),
    Err(error) => {
        tracing::error!(%error, "unrecoverable renderer failure");
        begin_graceful_close();
    }
}
```

Frame results have these application meanings:

| Result | Meaning | Application action |
| --- | --- | --- |
| `Complete` | Frame rendered, drawing was inactive, or the window is occluded | Wait for the next normal event |
| `Retry` | Surface timed out, became outdated, or was recovered after loss | Request another redraw |
| `Err(RenderError)` | Fatal validation, device, text, surface-support, or memory failure | Apply application shutdown policy |

Occlusion is deliberately `Complete`, not `Retry`, so a hidden window cannot create a hot redraw
loop. `prepare_frame` deliberately refreshes layout before storage planning. Do not perform storage,
compression, codec, or blocking work in `draw` or in the renderer crate.

## IME, caret, and semantic queries

Use `visible_cell_rect` for the active cell's IME area and `grid_body_rect` as the fallback location.
Both return logical coordinates. Use `is_drawable` to suspend caret timers while the window is
zero-sized. `metrics` returns the currently prepared region and row/column counts without forcing a
refresh.

## Extending the API

Add a semantic query or operation when a future feature needs renderer information. Keep
`SpreadsheetRenderer`, `Viewport`, and `VisibleLayout` inside the controller for stateful
application flows; do not add raw mutable getters. Pure algorithms in
`spreadsheet_renderer::geometry` remain available for stateless library use and isolated geometry
tests.

Application code remains responsible for the window event loop, sheet and storage ownership,
editor and gesture state, redraw requests, and fatal-error shutdown policy.
