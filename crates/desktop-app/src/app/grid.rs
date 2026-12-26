//! The grid: painting, mouse selection, resizing, the in-cell editor, wheel and zoom.

use super::*;

/// Smallest row height or column width a drag can set, in points.
pub(super) const MIN_RESIZABLE_DIMENSION: f32 = 1.0;

/// Gap between a cell's border and the editor drawn over it, in points.
pub(super) const EDITOR_INSET: f32 = 2.0;

/// A row or column separator being dragged. The size always follows from where
/// the drag started, so rounding cannot add up while it moves.
#[derive(Debug, Clone, Copy)]
pub(super) struct ResizeSession {
    handle: ResizeHandle,
    start: egui::Pos2,
    initial_size: f32,
}

impl SpreadsheetApp {
    /// Runs the grid for one frame: scrollbars, resizing, wheel, mouse selection
    /// and keys first, then painting, so the frame shows the result of its input.
    pub(super) fn grid_ui(&mut self, ui: &mut egui::Ui, height: f32) {
        // The grid gets what the two scrollbars leave free.
        let desired = egui::vec2(ui.available_width(), height.max(1.0));
        let (outer_rect, _) = ui.allocate_exact_size(desired, egui::Sense::hover());
        let vertical_width = SCROLLBAR_THICKNESS.min((outer_rect.width() - 1.0).max(0.0));
        let horizontal_height = SCROLLBAR_THICKNESS.min((outer_rect.height() - 1.0).max(0.0));
        let rect = egui::Rect::from_min_max(
            outer_rect.min,
            egui::pos2(
                outer_rect.max.x - vertical_width,
                outer_rect.max.y - horizontal_height,
            ),
        );
        let horizontal_scrollbar_rect = egui::Rect::from_min_max(
            egui::pos2(rect.min.x, rect.max.y),
            egui::pos2(rect.max.x, outer_rect.max.y),
        );
        let vertical_scrollbar_rect = egui::Rect::from_min_max(
            egui::pos2(rect.max.x, rect.min.y),
            egui::pos2(outer_rect.max.x, rect.max.y),
        );
        let mut response = ui.interact(
            rect,
            ui.id().with("spreadsheet_grid"),
            egui::Sense::click_and_drag(),
        );
        if std::mem::take(&mut self.return_focus_to_grid) {
            response.request_focus();
        }
        let _ = self.rendering.resize(
            self.session.sheet(),
            rect.width(),
            rect.height(),
            ui.ctx().pixels_per_point(),
        );
        self.scrollbars_ui(
            ui,
            horizontal_scrollbar_rect,
            vertical_scrollbar_rect,
            outer_rect,
        );

        // Everything below works with points relative to the grid.
        let local = |position: egui::Pos2| position - rect.min;
        let resize_handle = response.hover_pos().and_then(|position| {
            let position = local(position);
            self.rendering
                .hit_test_resize_handle(position.x, position.y)
        });
        let (primary_pressed, primary_down, primary_released, latest_pointer, shift) =
            ui.input(|input| {
                (
                    input.pointer.button_pressed(egui::PointerButton::Primary),
                    input.pointer.button_down(egui::PointerButton::Primary),
                    input.pointer.button_released(egui::PointerButton::Primary),
                    input.pointer.latest_pos(),
                    input.modifiers.shift,
                )
            });
        if self.resize.is_some() && !primary_pressed && !primary_down && !primary_released {
            // Pointer capture can disappear when focus is lost. Do not leave a
            // stale resize session active for the next unrelated click.
            self.resize = None;
            self.resize_press_consumed = false;
        }
        if let Some(handle) = resize_handle.or(self.resize.map(|resize| resize.handle)) {
            response = response.on_hover_cursor(match handle {
                ResizeHandle::Row(_) => egui::CursorIcon::ResizeVertical,
                ResizeHandle::Column(_) => egui::CursorIcon::ResizeHorizontal,
            });
        }

        if response.hovered() && self.resize.is_none() {
            self.wheel(ui);
        }

        // Separators: a press near one starts a drag instead of a selection.
        let accepts_edits = self.session.accepts_edits();
        if primary_pressed
            && accepts_edits
            && self.resize.is_none()
            && let (Some(handle), Some(pointer)) = (resize_handle, latest_pointer)
        {
            let _ = self.session.commit_edit(false);
            let initial_size = match handle {
                ResizeHandle::Row(row) => self.session.sheet().row_height(row),
                ResizeHandle::Column(column) => self.session.sheet().column_width(column),
            };
            self.resize = Some(ResizeSession {
                handle,
                start: pointer,
                initial_size,
            });
            self.resize_press_consumed = true;
        }
        if ui.input(|input| input.key_pressed(egui::Key::Escape))
            && let Some(resize) = self.resize.take()
        {
            self.resize_to(resize.handle, resize.initial_size);
        }
        if let Some(resize) = self.resize
            && primary_down
            && let Some(pointer) = latest_pointer
        {
            let delta = pointer - resize.start;
            let pointer_delta = match resize.handle {
                ResizeHandle::Row(_) => delta.y,
                ResizeHandle::Column(_) => delta.x,
            };
            let size = resized_dimension(resize.initial_size, pointer_delta, self.rendering.zoom());
            self.resize_to(resize.handle, size);
        }
        // Until the button is up again, the mouse belongs to the separator.
        let resizing = self.resize.is_some() || self.resize_press_consumed;

        // Selecting: a press picks a cell, Shift or dragging extends to it.
        if primary_pressed
            && !resizing
            && response.hovered()
            && let Some(pointer) = latest_pointer
        {
            let position = local(pointer);
            if let Some(cell) = self.rendering.hit_test_cell(position.x, position.y) {
                if shift {
                    self.session.extend_selection_to(cell);
                } else {
                    self.session.select(cell);
                }
                self.drag_selecting = true;
                response.request_focus();
            }
        }
        if self.drag_selecting
            && primary_down
            && !primary_pressed
            && let Some(pointer) = latest_pointer
        {
            let position = local(pointer);
            if let Some(cell) = self.rendering.hit_test_cell(position.x, position.y) {
                self.session.extend_selection_to(cell);
            }
        }
        if response.double_clicked() && !resizing {
            self.session.begin_edit(EditTarget::Cell, None);
        }
        if primary_released {
            self.resize = None;
            self.resize_press_consumed = false;
            self.drag_selecting = false;
        }

        // egui moves the focus to a neighbouring widget on arrow keys, such as up
        // to the formula bar, unless the focused widget claims them.
        let arrows = egui::EventFilter {
            horizontal_arrows: true,
            vertical_arrows: true,
            ..Default::default()
        };
        ui.memory_mut(|memory| memory.set_focus_lock_filter(response.id, arrows));
        self.keyboard(ui, response.has_focus());
        self.apply_view_requests();

        // Input is done. Report what is visible now, so its cells get loaded,
        // and paint what is known already.
        let metrics = self.rendering.prepare_frame(self.session.sheet());
        self.session.plan_visible_region(metrics.region);

        let editing_cell = self
            .session
            .editing()
            .filter(|editing| editing.target == EditTarget::Cell)
            .map(|editing| editing.position);
        let overlay = GridOverlay {
            selection: self.session.selection(),
            editing_cell,
        };
        let _ = self
            .rendering
            .paint(&ui.painter_at(rect), rect, self.session.sheet(), &overlay);

        self.cell_editor(ui, rect);
    }

    /// Draws a text field over the cell being edited, with the same font and text
    /// position as the grid. Enter commits and moves down, Escape cancels.
    pub(super) fn cell_editor(&mut self, ui: &mut egui::Ui, grid: egui::Rect) {
        let Some(editing) = self
            .session
            .editing()
            .filter(|editing| editing.target == EditTarget::Cell)
        else {
            self.focused_editor = None;
            return;
        };
        let Some(cell) = self.rendering.visible_cell_rect(editing.position) else {
            return;
        };
        let zoom = self.rendering.zoom();
        let cell_rect = egui::Rect::from_min_size(
            grid.min + egui::vec2(cell.x + EDITOR_INSET, cell.y + 1.0),
            egui::vec2(
                (cell.width - EDITOR_INSET * 2.0).max(20.0),
                (cell.height - 2.0).max(18.0),
            ),
        )
        .intersect(grid);
        // Align the editor's text with the grid's text: same font, and the
        // margin plus inset equals the renderer's cell padding.
        let margin = (CELL_TEXT_PADDING * zoom - EDITOR_INSET).clamp(0.0, 127.0) as i8;
        let response = ui.put(
            cell_rect,
            egui::TextEdit::singleline(self.session.edit_buffer_mut())
                .frame(egui::Frame::NONE)
                .font(cell_font(zoom))
                .margin(egui::Margin::symmetric(margin, 0))
                .id_salt("cell_editor"),
        );
        if self.focused_editor != Some(editing.position) {
            response.request_focus();
            self.focused_editor = Some(editing.position);
        }
        if ui.input(|input| input.key_pressed(egui::Key::Enter)) {
            let _ = self.session.commit_edit(true);
            self.return_focus_to_grid = true;
        } else if ui.input(|input| input.key_pressed(egui::Key::Escape)) {
            self.session.cancel_edit();
            self.return_focus_to_grid = true;
        }
        self.apply_view_requests();
    }

    /// Turns wheel and touchpad movement into scrolling. Shift scrolls sideways;
    /// Ctrl, or a pinch, zooms.
    pub(super) fn wheel(&mut self, ui: &egui::Ui) {
        let (scroll, zoom_delta, shift) = ui.input(|input| {
            (
                input.smooth_scroll_delta(),
                input.zoom_delta(),
                input.modifiers.shift,
            )
        });
        if zoom_delta != 1.0 {
            self.set_zoom(self.rendering.zoom() * zoom_delta);
        } else if scroll != egui::Vec2::ZERO {
            let (x, y) = if shift {
                (scroll.x + scroll.y, 0.0)
            } else {
                (scroll.x, scroll.y)
            };
            let _ = self
                .rendering
                .pan_by(self.session.sheet(), f64::from(-x), f64::from(-y));
        }
    }

    /// Zooms the grid and keeps the active cell where it is on the screen.
    pub(super) fn set_zoom(&mut self, zoom: f32) {
        let anchor = self.session.active_cell();
        let _ = self.rendering.set_zoom(self.session.sheet(), zoom, anchor);
    }

    /// Applies a size from a separator drag.
    pub(super) fn resize_to(&mut self, handle: ResizeHandle, size: f32) {
        let _ = match handle {
            ResizeHandle::Row(row) => self.session.set_row_height(row, size),
            ResizeHandle::Column(column) => self.session.set_column_width(column, size),
        };
        self.apply_view_requests();
    }
}

/// The unzoomed size after dragging a separator by `pointer_delta` screen
/// points.
pub(super) fn resized_dimension(initial_size: f32, pointer_delta: f32, zoom: f32) -> f32 {
    let zoom = if zoom.is_finite() && zoom > 0.0 {
        zoom
    } else {
        1.0
    };
    (initial_size + pointer_delta / zoom).max(MIN_RESIZABLE_DIMENSION)
}

#[cfg(test)]
mod tests {

    use super::*;

    #[test]
    fn resize_delta_is_unzoomed_and_clamped_to_a_usable_size() {
        assert_eq!(resized_dimension(24.0, 12.0, 2.0), 30.0);
        assert_eq!(
            resized_dimension(24.0, -100.0, 1.0),
            MIN_RESIZABLE_DIMENSION
        );
        assert_eq!(resized_dimension(24.0, 6.0, f32::NAN), 30.0);
    }
}
