# Renderer controller and callback API

`spreadsheet_renderer::RendererController` is a CPU-only boundary. It owns the logical viewport
origin, spreadsheet zoom, prepared visible layout, hit testing, and frame generation. It owns no
window, surface, device, queue, sheet, or storage handle.

## Application lifecycle

Create it from the application-owned prepared sheet view:

```rust,ignore
let mut rendering = RendererController::new(&sheet);
```

Each egui pass allocates a central rectangle and updates the controller with logical points and the
display scale:

```rust,ignore
rendering.resize(
    &sheet,
    grid_rect.width(),
    grid_rect.height(),
    ui.ctx().pixels_per_point(),
);
```

Pointer coordinates passed to `hit_test_cell`, `hit_test_resize_handle`, and
`visible_cell_rect` are local to this rectangle. Panning is logical viewport movement; no finite
egui scroll extent represents the sheet. The desktop app presents rebasing virtual scrollbars that
translate thumb movement into `pan_by` deltas; `is_at_horizontal_start` and
`is_at_vertical_start` let their thumbs represent the A1 boundary without exposing viewport
internals. `set_zoom` changes only spreadsheet geometry and anchors the visible active cell where
viewport bounds permit.

After a row-height or column-width model mutation, call `sheet_geometry_changed`. After keyboard
navigation, call `ensure_cell_visible` rather than mutating viewport internals.

## Streaming and frame preparation

The required order is:

```rust,ignore
let metrics = rendering.prepare_frame(&sheet);
let (_, load_plan) = sheet.plan_region(metrics.region, view_epoch);
// Submit load_plan to the application-owned worker without blocking.

let editing_cell = edit_session.map(|edit| edit.position);
let frame = rendering.build_frame(&sheet, editing_cell);
```

`FrameMetrics::region` is the visible region plus bounded overscan. `build_frame` resolves grid
vertices and text from the cache-only `SheetView` boundary into an owned
`Arc<PreparedRenderFrame>`. Passing the edited cell suppresses its GPU text so the egui editor does
not draw a duplicate value. Frame generations increase monotonically.

## GPU resource registration

Eframe must run with `eframe::Renderer::Wgpu`. During `AppCreator` initialization, register the
spreadsheet resources from eframe's existing render state:

```rust,ignore
let render_state = cc.wgpu_render_state.as_ref().ok_or(init_error)?;
spreadsheet_renderer::install_callback_renderer(render_state);
```

The registration lock is held only while inserting `SpreadsheetGpuRenderer` into
`callback_resources`. The supplied target format is used for both the grid pipeline and glyphon.

Add a callback for the allocated rectangle:

```rust,ignore
ui.painter().add(egui_wgpu::Callback::new_paint_callback(
    grid_rect,
    SpreadsheetPaintCallback::new(
        frame,
        renderer_error_sender.clone(),
        ui.ctx().clone(),
    ),
));
```

Callback `prepare` retrieves persistent GPU resources, uploads the owned vertices, and prepares
glyphon text. Callback `paint` issues grid and text draw calls into the render pass supplied by
egui-wgpu. Missing resources and glyphon errors are sent through the non-blocking error channel;
the callback requests one repaint so `App::logic` can drain the error. The application then
disables the failing callback, preventing an error-driven repaint loop. The callback never locks
application state or accesses storage.

Surface acquisition, resize, lost/outdated recovery, submission, and presentation are exclusively
eframe responsibilities. Do not reintroduce surface retry classifications or a second graphics
device into this crate.
